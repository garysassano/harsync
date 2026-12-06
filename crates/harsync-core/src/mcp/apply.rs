//! Crash-safe MCP apply and backup restore with optimistic section-digest
//! verification, refresh-on-apply, entry-level backups, and `pending.json`
//! journal recovery.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use anyhow::Context;
use serde::Serialize;

use crate::mcp::backups::{read_backup, write_backup};
use crate::mcp::plan::{McpChangeKind, McpPlan, read_regular_or_empty, section_digest};
use crate::mcp::{NativeEdits, edit_native, parse_native};
use crate::paths::sha256_hex;
use crate::state::{OperationLock, PendingJournal, State, StateStore, mcp_entry_key};
use crate::{Code, Coded};

/// Summary of applying an [`McpPlan`].
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct McpApplyReport {
    /// Entries added.
    pub added: usize,
    /// Entries updated or migrated.
    pub updated: usize,
    /// Entries removed.
    pub removed: usize,
    /// Unmanaged entries adopted without rewriting native files.
    pub adopted: usize,
    /// Entries already unchanged.
    pub unchanged: usize,
    /// Backup IDs recorded for modified files.
    pub backup_ids: Vec<String>,
}

/// Applies a validated [`McpPlan`] under an active [`OperationLock`].
///
/// Refuses to write if `plan` contains unresolved conflicts. For every file
/// with mutations, re-reads the file from disk, verifies its server-section
/// digest (allowing unrelated client settings like UI preferences to survive),
/// writes an entry-level backup, writes `pending.json`, atomically writes the
/// native file, updates `state.json`, and clears `pending.json`.
pub fn apply_mcp(
    plan: &McpPlan,
    store: &StateStore,
    lock: &OperationLock,
    state: &mut State,
) -> anyhow::Result<McpApplyReport> {
    if plan.has_conflicts() {
        let conflicting: Vec<String> = plan
            .changes
            .iter()
            .filter(|c| c.kind == McpChangeKind::Conflict)
            .map(|c| format!("{}:{}", c.target, c.name))
            .collect();
        return Err(anyhow::Error::new(
            Coded::new(
                Code::Conflict,
                format!(
                    "MCP sync blocked by conflict(s): {}; inspect `harsync diff` and pass --resolve <target>:<name>=replace",
                    conflicting.join(", ")
                ),
            )
            .with("conflicts", conflicting),
        ));
    }

    let mut report = McpApplyReport::default();
    for change in &plan.changes {
        match change.kind {
            McpChangeKind::Add => report.added += 1,
            McpChangeKind::Update => report.updated += 1,
            McpChangeKind::Remove => report.removed += 1,
            McpChangeKind::Adopt => report.adopted += 1,
            McpChangeKind::Unchanged => report.unchanged += 1,
            McpChangeKind::Conflict => {}
        }
    }

    let backups_root = store.root().join("backups");

    for file_plan in &plan.files {
        if !file_plan.writes_file() {
            // Adopt / clean-up only: update in-memory state.
            for (key, rec) in &file_plan.next_ownership {
                match rec {
                    Some(r) => {
                        state.mcp.insert(key.clone(), r.clone());
                    }
                    None => {
                        state.mcp.remove(key);
                    }
                }
            }
            continue;
        }

        // Refresh from disk and check section digest so concurrent non-MCP
        // edits survive while concurrent MCP edits fail with RevisionMismatch.
        let before_raw = read_regular_or_empty(&file_plan.path)?;
        let before_existed = file_plan.path.exists();
        let fresh_native = parse_native(&file_plan.agent, &before_raw)?;
        let fresh_digest = section_digest(&fresh_native);
        if fresh_digest != file_plan.expected_section_digest {
            return Err(anyhow::Error::new(
                Coded::new(
                    Code::RevisionMismatch,
                    format!(
                        "MCP servers in {} changed since preview; run preview again",
                        file_plan.path.display()
                    ),
                )
                .with("path", file_plan.path.display().to_string()),
            ));
        }

        let after_raw = edit_native(&file_plan.agent, &before_raw, &file_plan.edits)?;

        // Collect previous ownership records for backup.
        let mut ownership_before = BTreeMap::new();
        for name in file_plan.edits.entries.keys() {
            let key = mcp_entry_key(&file_plan.path, name);
            ownership_before.insert(name.clone(), state.mcp.get(&key).cloned());
        }

        let backup_id = write_backup(
            &backups_root,
            &file_plan.target,
            &file_plan.agent,
            &file_plan.path,
            file_plan.before_entries.clone(),
            file_plan.edits.entries.clone(),
            ownership_before,
        )?;
        report.backup_ids.push(backup_id);

        // Compute the post-write state snapshot for the crash-recovery journal.
        let mut next_state = state.clone();
        for (key, rec) in &file_plan.next_ownership {
            match rec {
                Some(r) => {
                    next_state.mcp.insert(key.clone(), r.clone());
                }
                None => {
                    next_state.mcp.remove(key);
                }
            }
        }

        let journal = PendingJournal {
            path: file_plan.path.display().to_string(),
            before_digest: if before_existed {
                sha256_hex(before_raw.as_bytes())
            } else {
                String::new()
            },
            after_digest: sha256_hex(after_raw.as_bytes()),
            before_existed,
            next_state: next_state.clone(),
        };
        store.write_pending(lock, &journal)?;

        if let Err(err) = atomic_write_preserving_mode(&file_plan.path, after_raw.as_bytes()) {
            let _ = store.clear_pending(lock);
            return Err(err);
        }

        *state = next_state;
        store.save_state(lock, state)?;
        store.clear_pending(lock)?;
    }

    // Persist any adopt-only state updates if no file write saved state yet.
    if report.adopted > 0 {
        store.save_state(lock, state)?;
    }

    Ok(report)
}

/// Restores a previously recorded entry-level MCP backup by ID.
///
/// Refuses with [`Code::Conflict`] if any backed-up entry on disk has been
/// modified since the backup was created, so newer edits are never overwritten.
/// Creates a new backup before reverting.
pub fn restore_mcp_backup(
    id: &str,
    store: &StateStore,
    lock: &OperationLock,
    state: &mut State,
) -> anyhow::Result<String> {
    let backups_root = store.root().join("backups");
    let backup = read_backup(&backups_root, id)?;
    let path = Path::new(&backup.path);

    let current_raw = read_regular_or_empty(path)?;
    let current_native = parse_native(&backup.agent, &current_raw)?;

    let mut edits = NativeEdits::default();
    let mut new_before = BTreeMap::new();
    let mut new_ownership_before = BTreeMap::new();

    for (name, expected_after) in &backup.after {
        let live = current_native.entries.get(name);
        if live != expected_after.as_ref() {
            return Err(anyhow::Error::new(Coded::new(
                Code::Conflict,
                format!(
                    "cannot restore backup '{id}': entry '{name}' in {} changed after this backup was created",
                    path.display()
                ),
            )));
        }
        let restore_val = backup.before.get(name).cloned().unwrap_or(None);
        new_before.insert(name.clone(), live.cloned());
        edits.entries.insert(name.clone(), restore_val);
        let key = mcp_entry_key(path, name);
        new_ownership_before.insert(name.clone(), state.mcp.get(&key).cloned());
    }

    let reverted_raw = edit_native(&backup.agent, &current_raw, &edits)?;

    // Record a new backup of the pre-restore state.
    let new_backup_id = write_backup(
        &backups_root,
        &backup.target,
        &backup.agent,
        path,
        new_before,
        edits.entries.clone(),
        new_ownership_before,
    )?;

    let mut next_state = state.clone();
    for (name, prev_rec) in &backup.ownership_before {
        let key = mcp_entry_key(path, name);
        match prev_rec {
            Some(r) => {
                next_state.mcp.insert(key, r.clone());
            }
            None => {
                next_state.mcp.remove(&key);
            }
        }
    }

    let before_existed = path.exists();
    let journal = PendingJournal {
        path: path.display().to_string(),
        before_digest: if before_existed {
            sha256_hex(current_raw.as_bytes())
        } else {
            String::new()
        },
        after_digest: sha256_hex(reverted_raw.as_bytes()),
        before_existed,
        next_state: next_state.clone(),
    };
    store.write_pending(lock, &journal)?;

    if let Err(err) = atomic_write_preserving_mode(path, reverted_raw.as_bytes()) {
        let _ = store.clear_pending(lock);
        return Err(err);
    }

    *state = next_state;
    store.save_state(lock, state)?;
    store.clear_pending(lock)?;

    Ok(new_backup_id)
}

fn atomic_write_preserving_mode(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let existing_perm = match fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.file_type().is_file() {
                return Err(anyhow::Error::new(Coded::new(
                    Code::Conflict,
                    format!("refusing to overwrite non-regular file {}", path.display()),
                )));
            }
            Some(meta.permissions())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(err).with_context(|| format!("inspecting {}", path.display())),
    };

    let parent = path
        .parent()
        .with_context(|| format!("path {} has no parent directory", path.display()))?;
    fs::create_dir_all(parent)
        .with_context(|| format!("creating parent directory {}", parent.display()))?;

    let base = path.file_name().and_then(|n| n.to_str()).unwrap_or("mcp");
    let pid = std::process::id();
    let mut tmp_path = None;
    let mut tmp_file = None;
    for attempt in 0..64u32 {
        let candidate = parent.join(format!(".{base}.harsync-tmp-{pid}-{attempt}"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&candidate) {
            Ok(file) => {
                tmp_path = Some(candidate);
                tmp_file = Some(file);
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("creating temp file {}", candidate.display()));
            }
        }
    }

    let tmp_path = tmp_path.context("could not allocate temporary MCP file")?;
    let mut file = tmp_file.expect("file opened");

    let write_res = (|| -> anyhow::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        drop(file);
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    drop(file);

    if let Some(perm) = existing_perm {
        let _ = fs::set_permissions(&tmp_path, perm);
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err).with_context(|| format!("renaming temp file to {}", path.display()));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Config;
    use crate::mcp::plan::{ResolutionSpec, plan_mcp};
    use crate::paths::Env;
    use crate::resolve::resolve_targets;

    #[test]
    fn full_lifecycle_add_adopt_conflict_resolve_concurrent_prefs_park_and_restore() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let store = StateStore::new(tmp.path().join("state"));
        fs::create_dir_all(&home).unwrap();

        // Seed OpenCode v1 top-level entry + Claude unrelated setting.
        let oc_path = home.join(".config/opencode/opencode.jsonc");
        fs::create_dir_all(oc_path.parent().unwrap()).unwrap();
        fs::write(
            &oc_path,
            r#"{
  // User comment
  "mcp": {
    "aws-mcp": {
      "type": "local",
      "command": ["uvx", "mcp-proxy-for-aws-cli==2.0.0"],
      "protocol": "legacy"
    }
  }
}
"#,
        )
        .unwrap();

        let claude_path = home.join(".claude.json");
        fs::write(&claude_path, "{\n  \"theme\": \"dark\"\n}\n").unwrap();

        let cfg = Config::parse(
            r#"
[mcp.servers.aws-mcp]
transport = "stdio"
command = "uvx"
args = ["mcp-proxy-for-aws-cli==2.0.0"]
targets = ["claude", "codex", "opencode"]
"#,
        )
        .unwrap();
        let env = Env::isolated(&home);
        let res = resolve_targets(&cfg, &env).unwrap();
        let mut state = State::default();

        // Preview, then simulate Claude writing an unrelated UI preference before Apply!
        let plan = plan_mcp(&cfg, &res, &state, &[]).unwrap();
        assert!(!plan.has_conflicts());
        assert!(
            plan.changes
                .iter()
                .any(|c| c.target == "opencode" && c.migrates_legacy)
        );

        fs::write(
            &claude_path,
            "{\n  \"theme\": \"light\",\n  \"lastSession\": 42\n}\n",
        )
        .unwrap();

        let lock = store.try_lock().unwrap();
        let rep = apply_mcp(&plan, &store, &lock, &mut state).unwrap();
        assert_eq!(rep.added, 2); // claude + codex
        assert_eq!(rep.updated, 1); // opencode v1 -> v2 migration
        assert_eq!(rep.backup_ids.len(), 3);

        // Unrelated Claude preference written between preview & apply survived!
        let claude_after = fs::read_to_string(&claude_path).unwrap();
        assert!(claude_after.contains("\"lastSession\": 42"));
        assert!(claude_after.contains("\"aws-mcp\""));

        // OpenCode migrated to mcp.servers, removed legacy mcp.aws-mcp, AND kept `protocol: legacy` and comment!
        let oc_after = fs::read_to_string(&oc_path).unwrap();
        assert!(oc_after.contains("// User comment"));
        let oc_parsed = parse_native("opencode", &oc_after).unwrap();
        assert!(oc_parsed.legacy_entries.is_empty());
        assert_eq!(
            oc_parsed.entries["aws-mcp"]["protocol"],
            serde_json::json!("legacy")
        );

        // Hand-edit Claude's aws-mcp -> plan detects Conflict until explicit --resolve!
        let hand_edited = claude_after.replace("mcp-proxy-for-aws-cli==2.0.0", "custom==9.9.9");
        fs::write(&claude_path, hand_edited).unwrap();
        let conflict_plan = plan_mcp(&cfg, &res, &state, &[]).unwrap();
        assert!(conflict_plan.has_conflicts());
        assert!(apply_mcp(&conflict_plan, &store, &lock, &mut state).is_err());

        // Resolve with --resolve claude:aws-mcp=replace -> succeeds!
        let resolved_plan = plan_mcp(
            &cfg,
            &res,
            &state,
            &[ResolutionSpec::parse("claude:aws-mcp=replace").unwrap()],
        )
        .unwrap();
        assert!(!resolved_plan.has_conflicts());
        let rep2 = apply_mcp(&resolved_plan, &store, &lock, &mut state).unwrap();
        assert_eq!(rep2.updated, 1);

        // Restore that last backup -> reverts claude to custom==9.9.9 while keeping lastSession!
        let backup_id = &rep2.backup_ids[0];
        restore_mcp_backup(backup_id, &store, &lock, &mut state).unwrap();
        let reverted = fs::read_to_string(&claude_path).unwrap();
        assert!(reverted.contains("custom==9.9.9"));
        assert!(reverted.contains("\"lastSession\": 42"));

        // Undeclared CLAUDE_CONFIG_DIR parks default ~/.claude.json entry instead of pruning it!
        let stray = home.join(".claude-stray");
        fs::create_dir_all(&stray).unwrap();
        let stray_env = Env::isolated(&home).with_var("CLAUDE_CONFIG_DIR", stray.to_str().unwrap());
        let stray_res = resolve_targets(&cfg, &stray_env).unwrap();
        let parked_plan = plan_mcp(&cfg, &stray_res, &state, &[]).unwrap();
        assert_eq!(parked_plan.parked.len(), 1);
        assert!(parked_plan.parked[0].reason.contains("CLAUDE_CONFIG_DIR"));
    }
}
