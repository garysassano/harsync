mod common;

use common::{assert_leads_to, harsync_cmd};

/// A command that exists on every machine the tests run on.
const SHELL: &str = if cfg!(windows) { "cmd" } else { "/bin/sh" };

#[test]
fn harnesses_json_lists_all_eight_built_ins() {
    let out = harsync_cmd()
        .args(["harnesses", "--json"])
        .output()
        .expect("run harsync harnesses");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let list: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid JSON output");
    let arr = list.as_array().expect("JSON array");
    assert_eq!(arr.len(), 8);
    assert!(arr.iter().any(|h| h["name"] == "dsh"));
}

#[test]
fn config_check_validates_config_and_reports_structured_errors() {
    let dir = std::env::temp_dir().join(format!("harsync-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let ok_path = dir.join("ok.toml");
    std::fs::write(
        &ok_path,
        concat!(
            "#:schema https://raw.githubusercontent.com/garysassano/harsync/v",
            env!("CARGO_PKG_VERSION"),
            "/schema/config.schema.json\n",
            r#"

[skills]
source = "~/.agents/skills"

[harnesses.claude]
[harnesses.antigravity]
[harnesses.kiro]
"#
        ),
    )
    .unwrap();

    let out = harsync_cmd()
        .args([
            "--config",
            ok_path.to_str().unwrap(),
            "--json",
            "config",
            "check",
        ])
        .output()
        .expect("run config check");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["schema_header"], "current");

    let bad_path = dir.join("bad.toml");
    std::fs::write(
        &bad_path,
        r#"
[harnesses.unknown-harness]
"#,
    )
    .unwrap();

    let bad = harsync_cmd()
        .args(["--config", bad_path.to_str().unwrap(), "config", "check"])
        .output()
        .expect("run bad config check");
    assert!(!bad.status.success());
    let stderr = String::from_utf8_lossy(&bad.stderr);
    let last = stderr.lines().last().unwrap_or("");
    let json_str = last
        .strip_prefix("harsync-error: ")
        .expect("structured harsync-error line on stderr");
    let err_json: serde_json::Value = serde_json::from_str(json_str).unwrap();
    assert_eq!(err_json["code"], "harness_not_found");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn config_check_reports_profile_shadowing_and_undeclared_redirect() {
    let base = std::env::temp_dir().join(format!("harsync-env-test-{}", std::process::id()));
    let home = base.join("home");
    let work = home.join(".claude-work");
    let stray = home.join(".claude-stray");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&stray).unwrap();

    let cfg_path = base.join("config.toml");
    std::fs::write(
        &cfg_path,
        r#"#:schema https://raw.githubusercontent.com/garysassano/harsync/v0.3.0/schema/config.schema.json

[harnesses.claude]
[harnesses.claude-work]
agent = "claude"
config_dir = "~/.claude-work"
skills = false
instructions = false
"#,
    )
    .unwrap();

    // Declared profile shadowing -> shadowed_by_profile notice.
    let shadowed = harsync_cmd()
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("CLAUDE_CONFIG_DIR", &work)
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "--json",
            "config",
            "check",
        ])
        .output()
        .expect("run shadowed config check");
    assert!(
        shadowed.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&shadowed.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&shadowed.stdout).unwrap();
    assert_eq!(parsed["notices"][0]["kind"], "shadowed_by_profile");
    assert_eq!(parsed["notices"][0]["profile"], "claude-work");

    // Undeclared directory -> undeclared_redirect notice.
    let redirected = harsync_cmd()
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("CLAUDE_CONFIG_DIR", &stray)
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "--json",
            "config",
            "check",
        ])
        .output()
        .expect("run redirected config check");
    assert!(redirected.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&redirected.stdout).unwrap();
    assert_eq!(parsed["notices"][0]["kind"], "undeclared_redirect");

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn init_generates_and_writes_starter_config_and_refuses_overwrite_without_force() {
    let base = std::env::temp_dir().join(format!("harsync-init-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let home = base.join("home");
    std::fs::create_dir_all(home.join(".claude")).unwrap();
    std::fs::create_dir_all(home.join(".codex")).unwrap();
    std::fs::create_dir_all(home.join(".agents/skills")).unwrap();
    std::fs::write(home.join(".agents/AGENTS.md"), "# Global\n").unwrap();

    let cfg_path = home.join(".config/harsync/config.toml");

    // 1. Write starter config.
    let write_out = harsync_cmd()
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .args(["init", "--write", "--json"])
        .output()
        .expect("run init --write");
    assert!(
        write_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&write_out.stderr)
    );
    assert!(cfg_path.is_file());
    let written_json: serde_json::Value = serde_json::from_slice(&write_out.stdout).unwrap();
    assert_eq!(written_json["written"], true);

    // 2. Generated config passes `harsync config check`.
    let check_out = harsync_cmd()
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .args(["config", "check", "--json"])
        .output()
        .expect("run config check on generated config");
    assert!(
        check_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&check_out.stderr)
    );
    let check_json: serde_json::Value = serde_json::from_slice(&check_out.stdout).unwrap();
    assert_eq!(check_json["ok"], true);
    assert_eq!(check_json["schema_header"], "current");

    // 3. Second --write without --force fails with conflict.
    let dup = harsync_cmd()
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .args(["init", "--write"])
        .output()
        .expect("run duplicate init --write");
    assert!(!dup.status.success());
    let stderr = String::from_utf8_lossy(&dup.stderr);
    assert!(stderr.contains("\"code\":\"conflict\""), "stderr: {stderr}");

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn end_to_end_sync_diff_status_doctor_export_backups_and_bundles() {
    let base = std::env::temp_dir().join(format!("harsync-e2e-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let home = base.join("home");
    let state_dir = base.join("state");
    let bundle_dir = base.join("local-bundle");

    // Seed global skills & instructions.
    std::fs::create_dir_all(home.join(".agents/skills/my-skill")).unwrap();
    std::fs::write(
        home.join(".agents/skills/my-skill/SKILL.md"),
        "---\nname: my-skill\n---\n# My Skill\n",
    )
    .unwrap();
    std::fs::write(home.join(".agents/AGENTS.md"), "# Global Instructions\n").unwrap();

    // Seed an existing OpenCode JSONC file with a comment to confirm preservation.
    std::fs::create_dir_all(home.join(".config/opencode")).unwrap();
    std::fs::write(
        home.join(".config/opencode/opencode.jsonc"),
        "// Keep this comment\n{\n  \"theme\": \"dark\"\n}\n",
    )
    .unwrap();

    // Seed a local Agent Plugins bundle.
    std::fs::create_dir_all(bundle_dir.join("skills/bundled-skill")).unwrap();
    std::fs::write(
        bundle_dir.join("plugin.json"),
        r#"{"$schema":"https://agent-plugins.org/schemas/1.0.0/plugin.schema.json","name":"demo-pack","version":"1.0.0"}"#,
    )
    .unwrap();
    std::fs::write(
        bundle_dir.join("skills/bundled-skill/SKILL.md"),
        "---\nname: bundled-skill\n---\n# Bundled\n",
    )
    .unwrap();
    std::fs::write(
        bundle_dir.join("mcp.json"),
        format!(r#"{{"mcpServers":{{"pack-srv":{{"command":"{SHELL}"}}}}}}"#),
    )
    .unwrap();

    let cfg_path = base.join("config.toml");
    let raw_config = format!(
        r#"#:schema https://raw.githubusercontent.com/garysassano/harsync/v0.3.0/schema/config.schema.json

# User comment stays 100% human-owned across bundle updates
[skills]
source = "~/.agents/skills"

[instructions]
source = "~/.agents/AGENTS.md"

[harnesses]
claude = true
codex = true
opencode = true
claude-work = {{ agent = "claude", config_dir = "~/.claude-work" }}

[mcp.docs]
command = "{SHELL}"
pass_env = ["DOCS_API_KEY"]

[bundles.demo-pack]
source = {:?}
skills = ["*"]
mcp = ["*"]
"#,
        bundle_dir.display().to_string()
    );
    std::fs::write(&cfg_path, &raw_config).unwrap();

    let run = |args: &[&str], extra_env: &[(&str, &str)]| {
        let mut cmd = harsync_cmd();
        cmd.env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("HARSYNC_CONFIG", &cfg_path)
            .env("HARSYNC_STATE_DIR", &state_dir)
            .env("DOCS_API_KEY", "test-key-value")
            // Prove plain `claude` stays on ~/.claude even when CLAUDE_CONFIG_DIR points at profile!
            .env("CLAUDE_CONFIG_DIR", home.join(".claude-work"));
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.args(args).output().expect("run harsync")
    };

    // 1. Discover local bundle.
    let disc = run(
        &["bundle", "discover", bundle_dir.to_str().unwrap(), "--json"],
        &[],
    );
    assert!(
        disc.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&disc.stderr)
    );
    let disc_json: serde_json::Value = serde_json::from_slice(&disc.stdout).unwrap();
    assert_eq!(disc_json["plugins"][0]["name"], "demo-pack");

    // 2. Update bundle (unpacks skill + writes sibling harsync.lock; config.toml is untouched!).
    let b_up = run(&["bundle", "update", "--json"], &[]);
    assert!(
        b_up.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&b_up.stderr)
    );
    assert!(home.join(".agents/skills/bundled-skill/SKILL.md").is_file());
    assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), raw_config);
    let lock_path = base.join("harsync.lock");
    let lock_text = std::fs::read_to_string(&lock_path).expect("harsync.lock created");
    assert!(lock_text.contains("[bundles.demo-pack.mcp.pack-srv]"));

    // 3. Dry-run sync leaves native targets untouched.
    let dry = run(&["apply", "--dry-run", "--json"], &[]);
    assert!(
        dry.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&dry.stderr)
    );
    assert!(!home.join(".claude/skills/my-skill").exists());

    // 4. Real sync links skills, instructions, and MCP configs across all harnesses + profile.
    let sync = run(&["apply", "--json"], &[]);
    assert!(
        sync.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&sync.stderr)
    );
    assert!(home.join(".claude/skills/my-skill").is_symlink());
    assert!(home.join(".claude/skills/bundled-skill").is_symlink());
    assert!(home.join(".claude-work/skills/my-skill").is_symlink());
    // Codex natively scans ~/.agents/skills so harsync auto-skips redundant links.
    assert!(!home.join(".codex/skills/my-skill").exists());
    for file in [
        ".claude/CLAUDE.md",
        ".claude-work/CLAUDE.md",
        ".codex/AGENTS.md",
    ] {
        assert_leads_to(&home.join(file), &home.join(".agents/AGENTS.md"));
    }

    // OpenCode JSONC comment survived!
    let oc = std::fs::read_to_string(home.join(".config/opencode/opencode.jsonc")).unwrap();
    assert!(oc.contains("// Keep this comment"));
    assert!(oc.contains("{env:DOCS_API_KEY}"));

    // 5. Diff reports zero changes after sync.
    let diff = run(&["diff", "--json"], &[]);
    assert!(diff.status.success());
    let diff_json: serde_json::Value = serde_json::from_slice(&diff.stdout).unwrap();
    assert_eq!(diff_json["has_changes"], false);

    // 6. Status shows auto-scanned for codex and synced counts for claude + profile.
    let status = run(&["status", "--json"], &[]);
    assert!(status.status.success());
    let status_json: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    let harnesses = status_json["harnesses"].as_array().unwrap();
    let codex_row = harnesses.iter().find(|h| h["name"] == "codex").unwrap();
    assert_eq!(codex_row["skills"], "auto-scanned");

    // 7. Doctor passes cleanly with zero errors.
    let doctor = run(&["doctor", "--json"], &[]);
    assert!(
        doctor.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&doctor.stdout),
        String::from_utf8_lossy(&doctor.stderr)
    );
    let doc_json: serde_json::Value = serde_json::from_slice(&doctor.stdout).unwrap();
    assert_eq!(doc_json["ok"], true);
    assert_eq!(doc_json["errors"], 0);

    // 8. MCP export outputs standard portable mcp.json with ${VAR} refs, and mcp import round-trips it!
    let export = run(&["mcp", "export", "docs"], &[]);
    assert!(export.status.success());
    let exp_json: serde_json::Value = serde_json::from_slice(&export.stdout).unwrap();
    assert_eq!(
        exp_json["mcpServers"]["docs"]["env"]["DOCS_API_KEY"],
        "${DOCS_API_KEY}"
    );
    let mcp_json_path = base.join("exported.mcp.json");
    std::fs::write(&mcp_json_path, &export.stdout).unwrap();
    let import = run(&["mcp", "import", mcp_json_path.to_str().unwrap()], &[]);
    assert!(
        import.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&import.stderr)
    );
    let imported_toml = String::from_utf8_lossy(&import.stdout);
    assert!(imported_toml.contains("[mcp.docs]"));
    assert!(imported_toml.contains("pass_env = [\"DOCS_API_KEY\"]"));

    // 9. MCP backups list & restore works.
    let backups = run(&["mcp", "backups", "list", "--json"], &[]);
    assert!(backups.status.success());
    let bk_json: serde_json::Value = serde_json::from_slice(&backups.stdout).unwrap();
    let first_id = bk_json[0]["id"].as_str().expect("at least one MCP backup");
    let restore = run(&["mcp", "backups", "restore", first_id, "--json"], &[]);
    assert!(
        restore.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&restore.stderr)
    );

    // 10. Remove bundle cleans up unpacked skill + harsync.lock while leaving config.toml untouched.
    let rm = run(&["bundle", "remove", "demo-pack", "--json"], &[]);
    assert!(
        rm.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&rm.stderr)
    );
    assert!(!home.join(".agents/skills/bundled-skill").exists());
    assert!(!lock_path.exists());
    assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), raw_config);

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn include_layers_and_scopes_isolate_client_resources_from_personal_harnesses() {
    let base = std::env::temp_dir().join(format!("harsync-scopes-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let home = base.join("home");
    let state_dir = base.join("state");
    let cfg_dir = home.join(".config/harsync");
    let acme_dir = home.join("git-acme");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::create_dir_all(&acme_dir).unwrap();
    std::fs::create_dir_all(home.join(".agents/skills/personal-skill")).unwrap();
    std::fs::write(
        home.join(".agents/skills/personal-skill/SKILL.md"),
        "---\nname: personal-skill\n---\n",
    )
    .unwrap();
    std::fs::write(home.join(".agents/AGENTS.md"), "# Personal\n").unwrap();
    std::fs::write(acme_dir.join("AGENTS.md"), "# Acme Client\n").unwrap();

    let root_cfg = cfg_dir.join("config.toml");
    std::fs::write(
        &root_cfg,
        format!(
            r#"#:schema https://raw.githubusercontent.com/garysassano/harsync/v0.3.0/schema/config.schema.json

[include]
layers = ["local.toml"]
scopes = ["~/git-*/harsync.toml"]

[skills]
source = "~/.agents/skills"

[instructions]
source = "~/.agents/AGENTS.md"

[harnesses]
claude = true
kiro = true

[mcp.personal-srv]
command = "{SHELL}"
"#
        ),
    )
    .unwrap();

    // Per-machine layer disables kiro.
    std::fs::write(
        cfg_dir.join("local.toml"),
        r#"
[harnesses]
kiro = false
"#,
    )
    .unwrap();

    // Per-tree client scope adds claude-acme, its own instructions, and an untargeted client MCP.
    std::fs::write(
        acme_dir.join("harsync.toml"),
        format!(
            r#"
[harnesses]
claude-acme = {{ agent = "claude", config_dir = "~/.claude-acme" }}

[instructions]
source = "~/git-acme/AGENTS.md"

[mcp.acme-srv]
command = "{SHELL}"
"#
        ),
    )
    .unwrap();

    let sync = harsync_cmd()
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("HARSYNC_CONFIG", &root_cfg)
        .env("HARSYNC_STATE_DIR", &state_dir)
        .args(["apply", "--json"])
        .output()
        .expect("run scoped sync");
    assert!(
        sync.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&sync.stderr)
    );

    // Kiro was disabled by local.toml layer.
    assert!(!home.join(".kiro").exists());

    // Personal claude got personal skill, personal AGENTS.md, and ONLY personal-srv.
    assert!(home.join(".claude/skills/personal-skill").is_symlink());
    assert_leads_to(
        &home.join(".claude/CLAUDE.md"),
        &home.join(".agents/AGENTS.md"),
    );
    let claude_mcp = std::fs::read_to_string(home.join(".claude.json")).unwrap();
    assert!(claude_mcp.contains("personal-srv"));
    assert!(!claude_mcp.contains("acme-srv"));

    // Client claude-acme did NOT receive personal skill or personal-srv, and GOT acme AGENTS.md + acme-srv!
    assert!(!home.join(".claude-acme/skills/personal-skill").exists());
    assert_leads_to(
        &home.join(".claude-acme/CLAUDE.md"),
        &acme_dir.join("AGENTS.md"),
    );
    let acme_mcp = std::fs::read_to_string(home.join(".claude-acme/.claude.json")).unwrap();
    assert!(acme_mcp.contains("acme-srv"));
    assert!(!acme_mcp.contains("personal-srv"));

    // Doctor reports loaded layers & scopes cleanly.
    let doc = harsync_cmd()
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("HARSYNC_CONFIG", &root_cfg)
        .env("HARSYNC_STATE_DIR", &state_dir)
        .args(["doctor", "--json"])
        .output()
        .expect("run scoped doctor");
    assert!(doc.status.success());
    let doc_json: serde_json::Value = serde_json::from_slice(&doc.stdout).unwrap();
    assert_eq!(doc_json["ok"], true);
    assert_eq!(doc_json["loaded_layers"].as_array().unwrap().len(), 1);
    assert_eq!(doc_json["loaded_scopes"].as_array().unwrap().len(), 1);

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn apply_reports_instruction_targets_disabled_in_config_apart_from_skipped_ones() {
    let base = std::env::temp_dir().join(format!(
        "harsync-instr-disabled-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&base);
    let home = base.join("home");
    std::fs::create_dir_all(home.join(".agents")).unwrap();
    std::fs::write(home.join(".agents/AGENTS.md"), "# Global Instructions\n").unwrap();
    let cfg_path = base.join("config.toml");
    std::fs::write(
        &cfg_path,
        r#"[instructions]
source = "~/.agents/AGENTS.md"

[harnesses]
claude = true
codex = { instructions = false }
"#,
    )
    .unwrap();

    let out = harsync_cmd()
        .args(["apply", "--only", "instructions"])
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("HARSYNC_CONFIG", &cfg_path)
        .env("HARSYNC_STATE_DIR", base.join("state"))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout.contains(
            "1 linked, 0 backed up & linked, 0 restored, 0 unchanged, 1 disabled in config"
        ),
        "{stdout}"
    );
    assert!(!stdout.contains("skipped"), "{stdout}");

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn dry_run_reports_the_same_mcp_conflict_as_a_real_run() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(home.join(".agents/skills/one")).unwrap();
    std::fs::write(home.join(".agents/skills/one/SKILL.md"), "one").unwrap();
    std::fs::write(
        home.join(".claude.json"),
        r#"{"mcpServers":{"docs":{"command":"mine"}}}"#,
    )
    .unwrap();
    let config = tmp.path().join("config.toml");
    std::fs::write(
        &config,
        "[skills]\nsource = \"~/.agents/skills\"\n[harnesses]\nclaude = true\n[mcp.docs]\ncommand = \"theirs\"\n",
    )
    .unwrap();
    for args in [&["apply", "--dry-run"][..], &["apply"][..]] {
        let out = harsync_cmd()
            .args(args)
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("HARSYNC_CONFIG", &config)
            .env("HARSYNC_STATE_DIR", tmp.path().join("state"))
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{args:?}");
        assert!(stderr.contains("claude:docs"), "{args:?}: {stderr}");
        assert!(!home.join(".claude/skills").exists(), "{args:?}");
    }
}

#[test]
fn output_to_a_closed_pipe_is_not_an_error() {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let out = harsync_cmd()
        .arg("harnesses")
        .stdout(writer)
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stderr), "");
}
