//! Helpers shared by the CLI integration tests.

use std::fs;
use std::path::{Path, PathBuf};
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
    "DSH_AGENTS_HOME",
    "CLAW_CONFIG_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "XDG_CACHE_HOME",
    "GIT_CONFIG_GLOBAL",
    "HARSYNC_CONFIG",
    "HARSYNC_STATE_DIR",
];

/// Returns a `harsync` command with every host harness, XDG, git and harsync
/// home variable cleared, so a test can never touch real user configs.
pub fn harsync_cmd() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_harsync"));
    for var in HOST_HOME_VARS {
        cmd.env_remove(var);
    }
    cmd
}

/// Asserts that the instructions file at `path` leads to `source`: through a symlink or,
/// where Windows does not permit one, through a pointer file.
pub fn assert_leads_to(path: &Path, source: &Path) {
    if path.is_symlink() {
        assert_eq!(
            fs::canonicalize(path).unwrap(),
            fs::canonicalize(source).unwrap()
        );
        return;
    }
    let content = fs::read_to_string(path).unwrap();
    let source: PathBuf = source.components().collect();
    let marker = format!(
        "<!-- Managed by harsync: points to {} -->\n",
        source.display()
    );
    assert!(
        cfg!(windows) && content.starts_with(&marker),
        "{}: {content}",
        path.display()
    );
}
