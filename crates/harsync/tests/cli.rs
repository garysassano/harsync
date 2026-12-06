use std::process::Command;

/// Host environment variables that can redirect harness, git or XDG paths away
/// from a test's temporary HOME. Cleared on every CLI test invocation.
const HOST_HOME_VARS: &[&str] = &[
    "CLAUDE_CONFIG_DIR",
    "CODEX_HOME",
    "COPILOT_HOME",
    "GROK_HOME",
    "HERMES_HOME",
    "OPENCODE_CONFIG",
    "OPENCODE_CONFIG_CONTENT",
    "OPENCODE_CONFIG_DIR",
    "PI_CODING_AGENT_DIR",
    "PI_CONFIG_DIR",
    "PI_CONFIG_FILES",
    "PI_PROFILE",
    "OMP_PROFILE",
    "OMO_CODING_AGENT_DIR",
    "SENPI_CODING_AGENT_DIR",
    "OPENCLAW_CONFIG_PATH",
    "OPENCLAW_HOME",
    "OPENCLAW_PROFILE",
    "OPENCLAW_STATE_DIR",
    "CLINE_DIR",
    "CLINE_DATA_DIR",
    "CLINE_MCP_SETTINGS_PATH",
    "GLAB_CONFIG_DIR",
    "DSH_HOME",
    "CLAW_CONFIG_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "XDG_CACHE_HOME",
    "GIT_CONFIG_GLOBAL",
    "HARSYNC_CONFIG",
];

fn harsync_cmd() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_harsync"));
    for var in HOST_HOME_VARS {
        cmd.env_remove(var);
    }
    cmd
}

#[test]
fn harnesses_json_lists_all_seven_built_ins() {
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
    assert_eq!(arr.len(), 7);
}

#[test]
fn config_check_validates_config_and_reports_structured_errors() {
    let dir = std::env::temp_dir().join(format!("harsync-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let ok_path = dir.join("ok.toml");
    std::fs::write(
        &ok_path,
        r#"#:schema https://raw.githubusercontent.com/garysassano/harsync/v0.1.0/schema/config.schema.json

[skills]
source = "~/.agents/skills"

[harnesses.claude]
[harnesses.antigravity]
[harnesses.kiro]
"#,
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
        r#"#:schema https://raw.githubusercontent.com/garysassano/harsync/v0.1.0/schema/config.schema.json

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
