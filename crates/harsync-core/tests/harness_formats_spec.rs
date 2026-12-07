//! Conformance tests for all eight built-in harness native config formats,
//! comment/unmanaged-field preservation, OpenCode v1 -> `mcp.servers` migration
//! with bundle `options.<harness>` overrides, and `schema/config.schema.json`.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use harsync_core::config::{Config, McpServerConfig};
use harsync_core::engine::{SyncOptions, plan_sync, run_sync};
use harsync_core::lockfile::{LockedBundle, Lockfile};
use harsync_core::paths::Env;
use harsync_core::state::StateStore;
use serde_json::Value;

#[test]
fn all_eight_harnesses_render_preserve_comments_and_round_trip_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let state_dir = tmp.path().join("state");

    // Pre-populate Codex TOML with comments and an unmanaged server.
    fs::create_dir_all(home.join(".codex")).unwrap();
    fs::write(
        home.join(".codex/config.toml"),
        "# Codex user preferences\nmodel = \"o3\"\n\n# Keep disabled server\n[mcp_servers.unmanaged]\ncommand = \"echo\"\nenabled = false\n",
    )
    .unwrap();

    // Pre-populate OpenCode JSONC with comments, an unmanaged v2 server, and a legacy v1 entry matching our bundle server.
    fs::create_dir_all(home.join(".config/opencode")).unwrap();
    fs::write(
        home.join(".config/opencode/opencode.jsonc"),
        r#"{
  // Keep user comment
  "lsp": true,
  "mcp": {
    "pack-srv": {
      "type": "local",
      "command": ["uvx", "example-pack==1.0.0"]
    },
    "servers": {
      "unmanaged-oc": {
        "type": "local",
        "command": ["npx", "-y", "other@1.0.0"],
        "disabled": true
      }
    }
  }
}
"#,
    )
    .unwrap();

    // Pre-populate DSH cordis.patch.yml with comments, `!!js`, and an unmanaged MCP server.
    fs::create_dir_all(home.join(".dsh")).unwrap();
    fs::write(
        home.join(".dsh/cordis.patch.yml"),
        "# Keep DSH user patch\n- id: sandbox-policy\n  config:\n    workspaceRoot: !!js process.cwd()\n\n- insert:\n    # Keep unmanaged DSH MCP\n    - id: memory-local\n      name: '@deepseek-ai/dsh-mcp-client'\n      config:\n        serverName: unmanaged-dsh\n        transport: stdio\n        command: engram\n        cwd: !!js process.cwd()\n",
    )
    .unwrap();

    // Write v0.2 config + sibling harsync.lock with a bundle override setting OpenCode `protocol`.
    let cfg_path = home.join(".config/harsync/config.toml");
    fs::create_dir_all(cfg_path.parent().unwrap()).unwrap();
    fs::write(
        &cfg_path,
        r#"
[harnesses]
claude = true
codex = true
opencode = true
antigravity = true
kiro = true
pi = true
omp = true
dsh = true

[mcp.remote-api]
url = "https://mcp.example.com/v1"
bearer_token_env = "EXAMPLE_TOKEN"
exclude_targets = ["antigravity", "kiro"]

[mcp.env-srv]
command = "npx"
args = ["-y", "@example/env-mcp@1.0.0"]
pass_env = ["PACK_KEY"]
exclude_targets = ["antigravity"]

[bundles.example-pack]
source = "owner/example-pack"
mcp = ["pack-srv"]

[bundles.example-pack.overrides.pack-srv]
options.opencode = { protocol = "2026-07-28" }
options.dsh = { startupTimeoutMs = 15000 }
"#,
    )
    .unwrap();

    let mut lf = Lockfile::default();
    let mut mcps = BTreeMap::new();
    mcps.insert(
        "pack-srv".to_string(),
        McpServerConfig {
            command: Some("uvx".into()),
            args: vec!["example-pack==1.0.0".into()],
            ..Default::default()
        },
    );
    lf.bundles.insert(
        "example-pack".to_string(),
        LockedBundle {
            source: "owner/example-pack".into(),
            plugin: "example-pack".into(),
            path: None,
            rev: None,
            commit: "deadbeef".into(),
            version: "1.0.0".into(),
            selection: "fp".into(),
            skills: BTreeMap::new(),
            mcp: mcps,
        },
    );
    lf.save(&Lockfile::path_for_config(&cfg_path)).unwrap();

    let env = Env::isolated(&home);
    let store = StateStore::new(state_dir);
    let (cfg, _) = Config::load(&cfg_path).unwrap();

    let apply_report = run_sync(&cfg, &store, &env, &SyncOptions::default()).unwrap();
    assert!(apply_report.mcp.is_some());

    // 1. Codex preserves comments, unmanaged server, uses `env_vars` and `bearer_token_env_var`.
    let codex_raw = fs::read_to_string(home.join(".codex/config.toml")).unwrap();
    assert!(codex_raw.contains("# Codex user preferences"));
    assert!(codex_raw.contains("# Keep disabled server"));
    assert!(codex_raw.contains("[mcp_servers.unmanaged]"));
    assert!(codex_raw.contains("env_vars = [\"PACK_KEY\"]"));
    assert!(codex_raw.contains("bearer_token_env_var = \"EXAMPLE_TOKEN\""));

    // 2. OpenCode preserves comment & unmanaged server, migrates `pack-srv` into `mcp.servers`,
    //    applies `options.opencode = { protocol = "2026-07-28" }`, and renders `{env:VAR}`.
    let oc_raw = fs::read_to_string(home.join(".config/opencode/opencode.jsonc")).unwrap();
    assert!(oc_raw.contains("// Keep user comment"));
    assert!(oc_raw.contains("\"unmanaged-oc\""));
    assert!(oc_raw.contains("\"protocol\": \"2026-07-28\""));
    assert!(oc_raw.contains("{env:PACK_KEY}"));
    assert!(oc_raw.contains("Bearer {env:EXAMPLE_TOKEN}"));

    // 3. Claude, Antigravity, Kiro, Pi, and OMP all received valid JSON `mcpServers`.
    for rel in [
        ".claude.json",
        ".gemini/config/mcp_config.json",
        ".kiro/settings/mcp.json",
        ".pi/agent/mcp.json",
        ".omp/agent/mcp.json",
    ] {
        let raw = fs::read_to_string(home.join(rel)).unwrap();
        let val: Value = serde_json::from_str(&raw).unwrap_or_else(|e| panic!("{rel}: {e}"));
        let servers = val["mcpServers"].as_object().expect("mcpServers object");
        assert!(
            servers.contains_key("pack-srv"),
            "missing pack-srv in {rel}"
        );
        if rel == ".kiro/settings/mcp.json" || rel == ".gemini/config/mcp_config.json" {
            assert!(!servers.contains_key("remote-api"));
        } else {
            assert!(
                servers.contains_key("remote-api"),
                "missing remote-api in {rel}"
            );
        }
    }

    // 4. DSH preserves comments, `!!js`, and unmanaged server, applies `options.dsh`,
    //    and renders `${credential:VAR}` with `expandTemplates: true` + `inject: [credentials]`.
    let dsh_raw = fs::read_to_string(home.join(".dsh/cordis.patch.yml")).unwrap();
    assert!(dsh_raw.contains("# Keep DSH user patch"));
    assert!(dsh_raw.contains("workspaceRoot: !!js process.cwd()"));
    assert!(dsh_raw.contains("# Keep unmanaged DSH MCP"));
    assert!(dsh_raw.contains("cwd: !!js process.cwd()"));
    assert!(dsh_raw.contains("serverName: unmanaged-dsh"));
    assert!(dsh_raw.contains("serverName: pack-srv"));
    assert!(dsh_raw.contains("startupTimeoutMs: 15000"));
    assert!(dsh_raw.contains("${credential:PACK_KEY}"));
    assert!(dsh_raw.contains("Bearer ${credential:EXAMPLE_TOKEN}"));
    assert!(dsh_raw.contains("expandTemplates: true"));
    assert!(dsh_raw.contains("- credentials"));

    // 5. Second diff is completely clean (zero drift).
    let diff2 = plan_sync(&cfg, &store, &env, None, &[]).unwrap();
    assert!(
        !diff2.has_changes(false),
        "expected zero drift after apply, got: {:?}",
        diff2.mcp
    );
}

#[test]
fn published_config_schema_matches_draft07_structure_and_rejects_unknown_fields() {
    let schema_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../schema/config.schema.json");
    let raw = fs::read_to_string(&schema_path).unwrap();
    let schema: Value = serde_json::from_str(&raw).unwrap();

    assert_eq!(
        schema["$schema"].as_str(),
        Some("http://json-schema.org/draft-07/schema#")
    );
    let props = schema["properties"].as_object().unwrap();
    for key in [
        "settings",
        "include",
        "skills",
        "instructions",
        "harnesses",
        "mcp",
        "bundles",
    ] {
        assert!(
            props.contains_key(key),
            "published schema missing top-level property '{key}'"
        );
    }

    // Verify new v0.2/v0.3 fields are present in schema definitions.
    let defs = schema["definitions"].as_object().unwrap();
    assert!(defs["BundleConfig"]["properties"]["path"].is_object());
    assert!(defs["BundleMcpOverride"]["properties"]["options"].is_object());

    // Verify [harnesses] accepts boolean true/false, inline table, and subtable.
    let valid_cfg = Config::parse(
        r#"
[harnesses]
claude = true
codex = false
antigravity = { skills = true }

[harnesses.claude-work]
agent = "claude"
config_dir = "~/.claude-work"
skills = false
"#,
    )
    .unwrap();
    assert!(valid_cfg.harnesses.contains_key("claude"));
    assert!(valid_cfg.harnesses.contains_key("claude-work"));

    // Verify deny_unknown_fields across top-level, harness, mcp, bundle, and override tables.
    for bad in [
        "bogus_top = 1\n",
        "[harnesses.claude]\nbogus = true\n",
        "[mcp.docs]\ncommand = \"npx\"\nbogus = 1\n",
        "[bundles.pack]\nsource = \"o/r\"\nbogus = 1\n",
        "[bundles.pack]\nsource = \"o/r\"\nmcp = [\"s\"]\n[bundles.pack.overrides.s]\nbogus = 1\n",
    ] {
        assert!(
            Config::parse(bad).is_err(),
            "expected unknown field error for: {bad}"
        );
    }
}
