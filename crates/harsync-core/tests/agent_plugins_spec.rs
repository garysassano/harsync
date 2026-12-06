//! Conformance tests for Agent Plugins (`agent-plugins.org`) bundle discovery,
//! portable component filtering, containment checks, and plain skills directory
//! bundles (`path`).

use std::fs;

use harsync_core::bundles::{discover_source, remove_bundle, sync_bundle};
use harsync_core::config::{Config, McpTransport};
use harsync_core::lockfile::{LockfileSet, resolve_effective_mcp_servers};
use harsync_core::paths::Env;
use harsync_core::state::State;

#[test]
fn agent_plugins_root_manifest_discovers_skills_remote_mcp_and_skips_vendor_extensions() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let repo = tmp.path().join("single-plugin-repo");
    fs::create_dir_all(repo.join("skills/deploy-helper")).unwrap();
    fs::create_dir_all(repo.join("commands")).unwrap();
    fs::write(
        repo.join("plugin.json"),
        r#"{
  "$schema": "https://agent-plugins.org/schemas/1.0/plugin.schema.json",
  "name": "single-pack",
  "version": "1.2.3",
  "extensions": {
    "com.vendor.proprietary": { "enabled": true }
  }
}"#,
    )
    .unwrap();
    fs::write(
        repo.join("skills/deploy-helper/SKILL.md"),
        "---\nname: deploy-helper\ndescription: Helps deploy services\n---\n",
    )
    .unwrap();
    fs::write(repo.join("commands/slash.md"), "# non-portable command").unwrap();
    // Vendor `.mcp.json` must be ignored; only root `mcp.json` is part of the spec.
    fs::write(
        repo.join(".mcp.json"),
        r#"{"mcpServers": {"vendor-only": {"command": "echo"}}}"#,
    )
    .unwrap();
    fs::write(
        repo.join("mcp.json"),
        r#"{
  "mcpServers": {
    "remote-docs": {
      "url": "https://docs.example.com/mcp",
      "headers": { "X-Api-Key": "${DOCS_KEY}" }
    }
  }
}"#,
    )
    .unwrap();

    let env = Env::isolated(&home);
    let disc = discover_source(&repo.display().to_string(), None, &env).unwrap();
    assert_eq!(disc.plugins.len(), 1);
    let p = &disc.plugins[0];
    assert_eq!(p.name, "single-pack");
    assert_eq!(p.version, "1.2.3");
    assert_eq!(p.skills.len(), 1);
    assert_eq!(p.skills[0].name, "deploy-helper");
    assert_eq!(p.mcps.len(), 1);
    assert_eq!(p.mcps[0].name, "remote-docs");
    assert!(
        p.skipped
            .iter()
            .any(|s| s.kind == "extension" && s.name == "com.vendor.proprietary")
    );
    assert!(p.skipped.iter().any(|s| s.kind == "commands"));

    let cfg_path = home.join(".config/harsync/config.toml");
    fs::create_dir_all(cfg_path.parent().unwrap()).unwrap();
    fs::write(
        &cfg_path,
        format!(
            r#"
[skills]
source = "~/.agents/skills"

[harnesses]
claude = true

[bundles.single-pack]
source = {:?}
skills = ["*"]
mcp = ["remote-docs"]
"#,
            repo.display().to_string()
        ),
    )
    .unwrap();

    let (cfg, _) = Config::load(&cfg_path).unwrap();
    let mut locks = LockfileSet::load_for_config(&cfg).unwrap();
    let mut state = State::default();

    sync_bundle(
        "single-pack",
        &cfg.bundles["single-pack"],
        &cfg,
        &mut locks,
        &mut state,
        &env,
        false,
        false,
    )
    .unwrap();
    locks.save_all().unwrap();

    assert!(home.join(".agents/skills/deploy-helper/SKILL.md").is_file());
    let effective = resolve_effective_mcp_servers(&cfg, &locks).unwrap();
    assert_eq!(effective.len(), 1);
    let srv = &effective["remote-docs"].server;
    assert_eq!(srv.transport, Some(McpTransport::StreamableHttp));
    assert_eq!(srv.url.as_deref(), Some("https://docs.example.com/mcp"));
}

#[cfg(unix)]
#[test]
fn agent_plugins_rejects_skill_symlink_escaping_repository_root() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let outside = tmp.path().join("outside-secret-skill");
    fs::create_dir_all(&outside).unwrap();
    fs::write(
        outside.join("SKILL.md"),
        "---\nname: outside\ndescription: Outside\n---\n",
    )
    .unwrap();

    let repo = tmp.path().join("plugin-repo");
    fs::create_dir_all(repo.join("plugins/sec/skills/safe")).unwrap();
    fs::write(
        repo.join("plugins/sec/plugin.json"),
        r#"{"$schema": "https://agent-plugins.org/schemas/1.0/plugin.schema.json", "name": "sec", "version": "1.0.0"}"#,
    )
    .unwrap();
    fs::write(
        repo.join("plugins/sec/skills/safe/SKILL.md"),
        "---\nname: safe\ndescription: Safe skill\n---\n",
    )
    .unwrap();
    symlink(&outside, repo.join("plugins/sec/skills/escaped")).unwrap();

    let env = Env::isolated(&home);
    let disc = discover_source(&repo.display().to_string(), None, &env).unwrap();
    let p = &disc.plugins[0];
    assert_eq!(p.skills.len(), 1);
    assert_eq!(p.skills[0].name, "safe");
    assert!(
        p.skipped
            .iter()
            .any(|s| s.kind == "skill" && s.name == "escaped"),
        "escaping symlink must be skipped, got: {:?}",
        p.skipped
    );
}

#[test]
fn plain_directory_bundle_supports_direct_single_skill_path() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join("skills/specialized/budget-helper")).unwrap();
    fs::write(
        repo.join("skills/specialized/budget-helper/SKILL.md"),
        "---\nname: budget-helper\ndescription: Budget helper\n---\n",
    )
    .unwrap();

    let cfg_path = home.join(".config/harsync/config.toml");
    fs::create_dir_all(cfg_path.parent().unwrap()).unwrap();
    fs::write(
        &cfg_path,
        format!(
            r#"
[skills]
source = "~/.agents/skills"

[harnesses]
claude = true

[bundles.budget]
source = {:?}
path = "skills/specialized/budget-helper"
skills = ["budget-helper"]
"#,
            repo.display().to_string()
        ),
    )
    .unwrap();

    let env = Env::isolated(&home);
    let (cfg, _) = Config::load(&cfg_path).unwrap();
    let mut locks = LockfileSet::load_for_config(&cfg).unwrap();
    let mut state = State::default();

    let report = sync_bundle(
        "budget",
        &cfg.bundles["budget"],
        &cfg,
        &mut locks,
        &mut state,
        &env,
        false,
        false,
    )
    .unwrap();
    assert_eq!(report.items.len(), 1);
    assert!(home.join(".agents/skills/budget-helper/SKILL.md").is_file());

    remove_bundle("budget", &cfg, &mut locks, &mut state, &env, false).unwrap();
    assert!(!home.join(".agents/skills/budget-helper").exists());
}

#[test]
fn agent_plugins_rejects_plugin_json_without_spec_schema() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let repo = tmp.path().join("non-spec-repo");
    fs::create_dir_all(&repo).unwrap();
    fs::write(
        repo.join("plugin.json"),
        r#"{"name": "not-agent-plugins", "version": "1.0.0"}"#,
    )
    .unwrap();

    let env = Env::isolated(&home);
    assert!(discover_source(&repo.display().to_string(), None, &env).is_err());
}
