//! harsync leaves the permissions of files and directories it does not own alone.
#![cfg(unix)]

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use common::{assert_leads_to, harsync_cmd};

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn restoring_instructions_and_writing_a_lockfile_keep_permissions() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let tree = home.join("git-acme");
    let pack = tmp.path().join("pack");
    let claude = home.join(".claude");
    for dir in [
        &tree,
        &claude,
        &home.join(".agents/skills"),
        &pack.join("skills/s1"),
    ] {
        fs::create_dir_all(dir).unwrap();
    }
    fs::write(pack.join("skills/s1/SKILL.md"), "---\nname: s1\n---\n").unwrap();
    fs::write(
        pack.join("plugin.json"),
        r#"{"$schema":"https://agent-plugins.org/schemas/1.0.0/plugin.schema.json","name":"pack"}"#,
    )
    .unwrap();
    fs::write(home.join(".agents/AGENTS.md"), "# Global\n").unwrap();
    let claude_md = claude.join("CLAUDE.md");
    fs::write(&claude_md, "# Mine\n").unwrap();
    set_mode(&claude_md, 0o644);
    set_mode(&claude, 0o755);
    set_mode(&tree, 0o755);

    let config = tree.join("config.toml");
    let write_config = |claude_on: bool| {
        fs::write(
            &config,
            format!(
                "[skills]\nsource = \"~/.agents/skills\"\n\n[instructions]\nsource = \"~/.agents/AGENTS.md\"\n\n[harnesses]\nclaude = {claude_on}\n\n[bundles.pack]\nsource = {:?}\nskills = [\"*\"]\n",
                pack.display().to_string()
            ),
        )
        .unwrap();
    };
    let run = |args: &[&str]| {
        let out = harsync_cmd()
            .args(args)
            .env("HOME", &home)
            .env("HARSYNC_CONFIG", &config)
            .env("HARSYNC_STATE_DIR", tmp.path().join("state"))
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };

    write_config(true);
    run(&["bundle", "update"]);
    assert_eq!(mode(&tree), 0o755);
    assert!(tree.join("harsync.lock").is_file());
    run(&["apply"]);
    assert_leads_to(&claude_md, &home.join(".agents/AGENTS.md"));

    write_config(false);
    run(&["apply"]);
    assert_eq!(fs::read_to_string(&claude_md).unwrap(), "# Mine\n");
    assert_eq!(mode(&claude_md), 0o644);
    assert_eq!(mode(&claude), 0o755);
    assert_eq!(mode(&tmp.path().join("state")), 0o700);
}
