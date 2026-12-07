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
    "CLAW_CONFIG_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "XDG_CACHE_HOME",
    "GIT_CONFIG_GLOBAL",
    "HARSYNC_CONFIG",
    "HARSYNC_STATE_DIR",
];

fn harsync_cmd() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_harsync"));
    for var in HOST_HOME_VARS {
        cmd.env_remove(var);
    }
    cmd
}

/// Recursively collects every entry name (files, symlinks, dirs) beneath `root`.
fn walk_entries(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(root) else {
        return out;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        out.push(p.clone());
        if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
            out.extend(walk_entries(&p));
        }
    }
    out
}

/// Asserts that `dir` contains zero hidden/temp/manifest/parked leftover artifacts
/// (such as `.metadata.json`, `.skillshare-manifest.json`, `.trash`, `.harsync-replaced-*`,
/// `*.harsync-tmp-*`, or broken symlinks).
fn assert_no_leftover_artifacts(dir: &Path) {
    for path in walk_entries(dir) {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        assert!(
            !name.contains("harsync-tmp")
                && !name.contains(".harsync-replaced-")
                && !name.contains(".tmp-")
                && !name.contains("manifest")
                && name != ".metadata.json"
                && name != ".trash",
            "unexpected leftover artifact in {}: {}",
            dir.display(),
            path.display()
        );
        if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
            assert!(
                fs::metadata(&path).is_ok(),
                "dangling symlink left behind in {}: {}",
                dir.display(),
                path.display()
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn full_lifecycle_leaves_zero_leftovers_in_sources_harnesses_and_state() {
    let base = std::env::temp_dir().join(format!(
        "harsync-no-leftovers-lifecycle-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&base);
    let home = base.join("home");
    let state_dir = base.join("state");
    let cfg_dir = base.join("config");
    let cfg_path = cfg_dir.join("config.toml");
    let lock_path = cfg_dir.join("harsync.lock");
    let plugin_bundle = base.join("plugin-bundle");
    let plain_bundle = base.join("plain-bundle");

    fs::create_dir_all(&cfg_dir).unwrap();
    fs::create_dir_all(home.join(".agents/skills/user-keep")).unwrap();
    fs::write(
        home.join(".agents/skills/user-keep/SKILL.md"),
        "---\nname: user-keep\n---\n# Keep\n",
    )
    .unwrap();
    fs::create_dir_all(home.join(".agents/skills/user-remove")).unwrap();
    fs::write(
        home.join(".agents/skills/user-remove/SKILL.md"),
        "---\nname: user-remove\n---\n# Remove\n",
    )
    .unwrap();
    fs::write(home.join(".agents/AGENTS.md"), "# Global Instructions\n").unwrap();

    // Seed an existing instruction file in codex so restore-on-detach is verified too.
    fs::create_dir_all(home.join(".codex")).unwrap();
    fs::write(home.join(".codex/AGENTS.md"), "# Original Codex\n").unwrap();

    // Seed an existing OpenCode JSONC file with comment and unrelated setting.
    fs::create_dir_all(home.join(".config/opencode")).unwrap();
    fs::write(
        home.join(".config/opencode/opencode.jsonc"),
        "// Keep this comment\n{\n  \"theme\": \"dark\"\n}\n",
    )
    .unwrap();

    // Seed Bundle 1: Agent Plugins bundle with a skill + MCP server.
    fs::create_dir_all(plugin_bundle.join("skills/pack-skill")).unwrap();
    fs::write(
        plugin_bundle.join("plugin.json"),
        r#"{"$schema":"https://agent-plugins.org/schemas/1.0.0/plugin.schema.json","name":"pack-a","version":"1.0.0"}"#,
    )
    .unwrap();
    fs::write(
        plugin_bundle.join("skills/pack-skill/SKILL.md"),
        "---\nname: pack-skill\n---\n# Pack Skill\n",
    )
    .unwrap();
    fs::write(
        plugin_bundle.join("mcp.json"),
        r#"{"mcpServers":{"pack-srv":{"command":"/bin/sh","args":["-c","true"]}}}"#,
    )
    .unwrap();

    // Seed Bundle 2: Plain skills directory bundle (nested into subdir).
    fs::create_dir_all(plain_bundle.join("skills/extra-skill")).unwrap();
    fs::write(
        plain_bundle.join("skills/extra-skill/SKILL.md"),
        "---\nname: extra-skill\n---\n# Extra Skill\n",
    )
    .unwrap();

    let initial_cfg = format!(
        r#"[skills]
source = "~/.agents/skills"

[instructions]
source = "~/.agents/AGENTS.md"

[harnesses]
claude = true
codex = true
opencode = true
antigravity = true
kiro = true
pi = true
omp = {{ instructions = false }}
claude-work = {{ agent = "claude", config_dir = "~/.claude-work" }}

[mcp.user-srv]
command = "/bin/sh"
args = ["-c", "true"]

[bundles.pack-a]
source = {:?}
skills = ["*"]
mcp = ["*"]

[bundles.plain-b]
source = {:?}
path = "skills"
into = "vendor"
skills = ["extra-skill"]
"#,
        plugin_bundle.display().to_string(),
        plain_bundle.display().to_string(),
    );
    fs::write(&cfg_path, &initial_cfg).unwrap();

    let run = |args: &[&str]| {
        harsync_cmd()
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("HARSYNC_CONFIG", &cfg_path)
            .env("HARSYNC_STATE_DIR", &state_dir)
            .args(args)
            .output()
            .expect("run harsync")
    };

    // 1. Unpack bundles and sync across all 8 harnesses.
    let up = run(&["bundle", "update", "--json"]);
    assert!(
        up.status.success(),
        "bundle update failed: {}",
        String::from_utf8_lossy(&up.stderr)
    );
    let apply = run(&["apply", "--json"]);
    assert!(
        apply.status.success(),
        "apply failed: {}",
        String::from_utf8_lossy(&apply.stderr)
    );

    assert!(home.join(".agents/skills/pack-skill/SKILL.md").is_file());
    assert!(
        home.join(".agents/skills/vendor/extra-skill/SKILL.md")
            .is_file()
    );
    assert!(lock_path.is_file());
    assert!(home.join(".claude/skills/pack-skill").is_symlink());
    assert!(home.join(".kiro/skills/pack-skill").is_symlink());
    assert!(!state_dir.join("pending.json").exists());

    // Zero hidden/manifest/temp leftovers anywhere in source skills or harness dirs.
    for dir in [
        home.join(".agents/skills"),
        home.join(".claude/skills"),
        home.join(".claude-work/skills"),
        home.join(".kiro/skills"),
        home.join(".codex"),
        home.join(".config/opencode"),
        home.join(".gemini/config"),
        home.join(".pi/agent"),
        home.join(".omp/agent"),
    ] {
        assert_no_leftover_artifacts(&dir);
    }

    // 2. Remove everything progressively:
    //    - Delete `user-remove` from ~/.agents/skills
    //    - Edit config.toml to drop BOTH bundles (`pack-a` and `plain-b`), drop `[mcp.user-srv]`,
    //      disable `instructions` on codex, disable `kiro = false`, and remove profile `claude-work`.
    fs::remove_dir_all(home.join(".agents/skills/user-remove")).unwrap();
    let trimmed_cfg = r#"[skills]
source = "~/.agents/skills"

[instructions]
source = "~/.agents/AGENTS.md"

[harnesses]
claude = true
codex = { instructions = false }
opencode = true
antigravity = true
kiro = false
pi = true
omp = { instructions = false }
"#;
    fs::write(&cfg_path, trimmed_cfg).unwrap();

    // Remove `pack-a` explicitly AFTER removing it from config.toml (tests lockfile cleanup
    // even when config.toml no longer lists the bundle).
    let rm_a = run(&["bundle", "remove", "pack-a", "--json"]);
    assert!(
        rm_a.status.success(),
        "bundle remove pack-a failed: {}",
        String::from_utf8_lossy(&rm_a.stderr)
    );

    // Run `bundle prune` to clean up the remaining orphan `plain-b`.
    let prune = run(&["bundle", "prune", "--json"]);
    assert!(
        prune.status.success(),
        "bundle prune failed: {}",
        String::from_utf8_lossy(&prune.stderr)
    );

    // Verify `harsync diff` reports the pending MCP/skill/instruction removals before apply.
    let pre_diff = run(&["diff", "--json"]);
    assert!(pre_diff.status.success());
    let pre_diff_json: serde_json::Value = serde_json::from_slice(&pre_diff.stdout).unwrap();
    assert_eq!(pre_diff_json["has_changes"], true);

    // Run `apply` to prune skill symlinks, remove MCP entries (including removed profile `claude-work`),
    // and detach/restore instructions.
    let apply2 = run(&["apply", "--json"]);
    assert!(
        apply2.status.success(),
        "second apply failed: {}",
        String::from_utf8_lossy(&apply2.stderr)
    );

    // 3. Verify ZERO leftovers everywhere.
    // Unpacked bundle skills and empty `vendor/` parent dir are completely gone.
    assert!(!home.join(".agents/skills/pack-skill").exists());
    assert!(!home.join(".agents/skills/vendor/extra-skill").exists());
    assert!(
        !home.join(".agents/skills/vendor").exists(),
        "empty parent dir `vendor` was left behind"
    );
    assert!(
        !lock_path.exists(),
        "harsync.lock should be removed once all bundles are gone"
    );

    // Source skills dir holds ONLY `user-keep`.
    let source_names: Vec<String> = fs::read_dir(home.join(".agents/skills"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(source_names, vec!["user-keep"]);

    // Removed harness (`kiro`) had all its managed skill symlinks and instruction symlink pruned.
    let kiro_skills: Vec<String> = fs::read_dir(home.join(".kiro/skills"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        kiro_skills.is_empty(),
        "kiro skills left behind: {kiro_skills:?}"
    );
    assert!(
        fs::symlink_metadata(home.join(".kiro/steering/AGENTS.md")).is_err(),
        "kiro instruction symlink should be removed"
    );

    // Removed profile (`claude-work`) had all its managed skill symlinks and instruction symlink pruned.
    let work_skills: Vec<String> = fs::read_dir(home.join(".claude-work/skills"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        work_skills.is_empty(),
        "claude-work skills left behind: {work_skills:?}"
    );
    assert!(
        fs::symlink_metadata(home.join(".claude-work/CLAUDE.md")).is_err(),
        "claude-work instruction symlink should be removed"
    );

    // Codex original instruction file was restored verbatim (not a symlink).
    assert!(
        !fs::symlink_metadata(home.join(".codex/AGENTS.md"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        fs::read_to_string(home.join(".codex/AGENTS.md")).unwrap(),
        "# Original Codex\n"
    );

    // Claude skills dir holds ONLY `user-keep`.
    let claude_skills: Vec<String> = fs::read_dir(home.join(".claude/skills"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(claude_skills, vec!["user-keep"]);

    // MCP servers removed from native configs while preserving user comments/settings.
    for (label, path) in [
        ("claude", home.join(".claude.json")),
        ("claude-work", home.join(".claude-work/.claude.json")),
        ("codex", home.join(".codex/config.toml")),
        ("opencode", home.join(".config/opencode/opencode.jsonc")),
        ("antigravity", home.join(".gemini/config/mcp_config.json")),
        ("kiro", home.join(".kiro/settings/mcp.json")),
        ("pi", home.join(".pi/agent/mcp.json")),
        ("omp", home.join(".omp/agent/mcp.json")),
    ] {
        let content = fs::read_to_string(&path).unwrap_or_default();
        assert!(
            !content.contains("user-srv") && !content.contains("pack-srv"),
            "leftover MCP server in {label} ({}):\n{content}",
            path.display()
        );
    }
    let oc = fs::read_to_string(home.join(".config/opencode/opencode.jsonc")).unwrap();
    assert!(oc.contains("// Keep this comment"));
    assert!(oc.contains("\"theme\": \"dark\""));

    // No temp/manifest/dangling symlink leftovers in any managed directory.
    for dir in [
        home.join(".agents/skills"),
        home.join(".claude/skills"),
        home.join(".claude-work/skills"),
        home.join(".kiro/skills"),
        home.join(".codex"),
        home.join(".config/opencode"),
        home.join(".gemini/config"),
        home.join(".pi/agent"),
        home.join(".omp/agent"),
        cfg_dir.clone(),
    ] {
        assert_no_leftover_artifacts(&dir);
    }

    // State directory has no pending journal, no temp files, and clean state.json.
    assert!(!state_dir.join("pending.json").exists());
    for entry in walk_entries(&state_dir) {
        let name = entry
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        assert!(
            !name.contains(".tmp-"),
            "temp file left in state dir: {}",
            entry.display()
        );
    }
    let state_json: serde_json::Value =
        serde_json::from_slice(&fs::read(state_dir.join("state.json")).unwrap()).unwrap();
    assert!(
        state_json
            .get("bundles")
            .and_then(|v| v.as_object())
            .is_none_or(|m| m.is_empty()),
        "stale bundles left in state.json: {state_json}"
    );
    assert!(
        state_json
            .get("mcp")
            .and_then(|v| v.as_object())
            .is_none_or(|m| m.is_empty()),
        "stale mcp entries left in state.json: {state_json}"
    );
    assert!(
        state_json["skills"].get("kiro").is_none()
            && state_json["skills"].get("claude-work").is_none(),
        "stale skills maps left in state.json: {state_json}"
    );
    assert!(
        state_json["instructions"].get("codex").is_none()
            && state_json["instructions"].get("kiro").is_none()
            && state_json["instructions"].get("claude-work").is_none(),
        "stale instructions entries left in state.json: {state_json}"
    );

    // Doctor is 100% clean (0 errors, 0 warnings) and diff has no changes.
    let doctor = run(&["doctor", "--json"]);
    assert!(
        doctor.status.success(),
        "doctor failed: {}",
        String::from_utf8_lossy(&doctor.stdout)
    );
    let doc_json: serde_json::Value = serde_json::from_slice(&doctor.stdout).unwrap();
    assert_eq!(doc_json["ok"], true, "doctor: {doc_json}");
    assert_eq!(doc_json["errors"], 0, "doctor: {doc_json}");
    assert_eq!(doc_json["warnings"], 0, "doctor: {doc_json}");

    let diff = run(&["diff", "--json"]);
    assert!(diff.status.success());
    let diff_json: serde_json::Value = serde_json::from_slice(&diff.stdout).unwrap();
    assert_eq!(diff_json["has_changes"], false, "diff: {diff_json}");

    let _ = fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn doctor_warns_on_orphan_bundle_and_bundle_prune_cleans_it_up() {
    let base = std::env::temp_dir().join(format!("harsync-orphan-bundle-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let home = base.join("home");
    let state_dir = base.join("state");
    let cfg_dir = base.join("config");
    let cfg_path = cfg_dir.join("config.toml");
    let lock_path = cfg_dir.join("harsync.lock");
    let bundle_dir = base.join("bundle");

    fs::create_dir_all(&cfg_dir).unwrap();
    fs::create_dir_all(home.join(".agents/skills")).unwrap();
    fs::create_dir_all(bundle_dir.join("skills/orphan-skill")).unwrap();
    fs::write(
        bundle_dir.join("skills/orphan-skill/SKILL.md"),
        "---\nname: orphan-skill\n---\n# Orphan\n",
    )
    .unwrap();

    fs::write(
        &cfg_path,
        format!(
            r#"[skills]
source = "~/.agents/skills"

[harnesses]
claude = true

[bundles.temp-pack]
source = {:?}
path = "skills"
skills = ["orphan-skill"]
"#,
            bundle_dir.display().to_string()
        ),
    )
    .unwrap();

    let run = |args: &[&str]| {
        harsync_cmd()
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("HARSYNC_CONFIG", &cfg_path)
            .env("HARSYNC_STATE_DIR", &state_dir)
            .args(args)
            .output()
            .expect("run harsync")
    };

    assert!(run(&["bundle", "update"]).status.success());
    assert!(run(&["apply"]).status.success());
    assert!(home.join(".agents/skills/orphan-skill/SKILL.md").is_file());
    assert!(lock_path.is_file());

    // Delete the bundle from config.toml directly.
    fs::write(
        &cfg_path,
        r#"[skills]
source = "~/.agents/skills"

[harnesses]
claude = true
"#,
    )
    .unwrap();

    // Doctor must flag the orphaned bundle instead of silently passing.
    let doc1 = run(&["doctor", "--json"]);
    assert!(doc1.status.success());
    let doc1_json: serde_json::Value = serde_json::from_slice(&doc1.stdout).unwrap();
    assert!(
        doc1_json["warnings"].as_u64().unwrap_or(0) >= 1,
        "expected doctor warning for orphan bundle: {doc1_json}"
    );
    let findings = doc1_json["findings"].as_array().unwrap();
    assert!(
        findings
            .iter()
            .any(|f| f["area"] == "bundles" && f["target"] == "temp-pack"),
        "expected bundles finding for temp-pack: {doc1_json}"
    );

    // Dry-run bundle prune previews removal without mutating disk.
    let dry = run(&["bundle", "prune", "--dry-run", "--json"]);
    assert!(dry.status.success());
    assert!(home.join(".agents/skills/orphan-skill/SKILL.md").is_file());
    assert!(lock_path.is_file());

    // `bundle update` does NOT silently delete orphaned bundles.
    let up_noop = run(&["bundle", "update", "--json"]);
    assert!(up_noop.status.success());
    assert!(home.join(".agents/skills/orphan-skill/SKILL.md").is_file());
    assert!(lock_path.is_file());

    // Real bundle prune + apply removes skill, lockfile, state, and symlink.
    let pruned = run(&["bundle", "prune", "--json"]);
    assert!(pruned.status.success());
    let ap = run(&["apply", "--json"]);
    assert!(ap.status.success());

    assert!(!home.join(".agents/skills/orphan-skill").exists());
    assert!(!lock_path.exists());
    assert!(!home.join(".claude/skills/orphan-skill").exists());

    let doc2 = run(&["doctor", "--json"]);
    let doc2_json: serde_json::Value = serde_json::from_slice(&doc2.stdout).unwrap();
    assert_eq!(doc2_json["ok"], true, "doctor after prune: {doc2_json}");
    assert_eq!(doc2_json["warnings"], 0, "doctor after prune: {doc2_json}");

    let _ = fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn cross_scope_orphan_lockfile_prune_preserves_active_scope_bundle() {
    let base = std::env::temp_dir().join(format!("harsync-cross-scope-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let home = base.join("home");
    let state_dir = base.join("state");
    let root_dir = base.join("root-cfg");
    let scope_dir = base.join("client-scope");
    let root_cfg = root_dir.join("config.toml");
    let root_lock = root_dir.join("harsync.lock");
    let scope_cfg = scope_dir.join("harsync.toml");
    let scope_lock = scope_dir.join("harsync.lock");
    let bundle_dir = base.join("shared-bundle");

    fs::create_dir_all(&root_dir).unwrap();
    fs::create_dir_all(&scope_dir).unwrap();
    fs::create_dir_all(home.join(".agents/skills")).unwrap();
    fs::create_dir_all(scope_dir.join("skills")).unwrap();
    fs::create_dir_all(bundle_dir.join("skills/shared-skill")).unwrap();
    fs::write(
        bundle_dir.join("skills/shared-skill/SKILL.md"),
        "---\nname: shared-skill\n---\n# Shared\n",
    )
    .unwrap();

    // Step 1: Root declares `[bundles.shared-pack]` and unpacks/locks it.
    fs::write(
        &root_cfg,
        format!(
            r#"[skills]
source = "~/.agents/skills"

[harnesses]
claude = true

[bundles.shared-pack]
source = {:?}
path = "skills"
skills = ["shared-skill"]
"#,
            bundle_dir.display().to_string()
        ),
    )
    .unwrap();

    let run = |args: &[&str]| {
        harsync_cmd()
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("HARSYNC_CONFIG", &root_cfg)
            .env("HARSYNC_STATE_DIR", &state_dir)
            .args(args)
            .output()
            .expect("run harsync")
    };

    assert!(run(&["bundle", "update"]).status.success());
    assert!(root_lock.is_file());

    // Step 2: Move `[bundles.shared-pack]` out of root into a client scope (leaving
    // a stale `shared-pack` entry in `root_lock`), then update the client scope's bundle.
    fs::write(
        &scope_cfg,
        format!(
            r#"[skills]
source = {:?}

[harnesses]
claude-client = {{ agent = "claude", config_dir = "~/.claude-client" }}

[bundles.shared-pack]
source = {:?}
path = "skills"
skills = ["shared-skill"]
"#,
            scope_dir.join("skills").display().to_string(),
            bundle_dir.display().to_string(),
        ),
    )
    .unwrap();
    fs::write(
        &root_cfg,
        format!(
            r#"[include]
scopes = [{:?}]

[skills]
source = "~/.agents/skills"

[harnesses]
claude = true
"#,
            scope_cfg.display().to_string(),
        ),
    )
    .unwrap();

    let up_scope = run(&["bundle", "update"]);
    assert!(
        up_scope.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&up_scope.stderr)
    );
    assert!(root_lock.is_file(), "stale root lockfile still present");
    assert!(scope_lock.is_file(), "active scope lockfile created");
    assert!(scope_dir.join("skills/shared-skill/SKILL.md").is_file());

    // Step 3: `bundle prune` must remove ONLY the stale entry in root_lock and
    // leave the active client scope's lockfile and unpacked skill untouched!
    let prune = run(&["bundle", "prune", "--json"]);
    assert!(
        prune.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&prune.stderr)
    );
    assert!(
        !root_lock.exists(),
        "stale root harsync.lock should be removed"
    );
    assert!(
        scope_lock.is_file(),
        "active client scope harsync.lock must survive"
    );
    let scope_lock_text = fs::read_to_string(&scope_lock).unwrap();
    assert!(scope_lock_text.contains("[bundles.shared-pack]"));
    assert!(scope_dir.join("skills/shared-skill/SKILL.md").is_file());

    let _ = fs::remove_dir_all(&base);
}
