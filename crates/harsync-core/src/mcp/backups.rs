//! Bounded entry-level MCP backups and restore metadata.
//!
//! Backups store only the entries touched by a sync (never unrelated settings
//! or sibling servers), keep up to 20 backups per native file, and skip
//! damaged backup files during listing.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::files::{Access, atomic_write};
use crate::mcp::NativeEntry;
use crate::paths::sha256_hex;
use crate::state::McpOwnershipRecord;
use crate::{Code, Coded};

/// Maximum number of entry-level backups retained per native MCP file.
pub const MAX_BACKUPS_PER_FILE: usize = 20;

/// Full entry-level backup record stored at `<state_dir>/backups/mcp/<id>.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpBackupRecord {
    /// Backup identifier (`<unix_nanos>-<path_hash_8>`).
    pub id: String,
    /// Target name (harness or account).
    pub target: String,
    /// Canonical harness name.
    pub agent: String,
    /// Absolute path to the native MCP config file.
    pub path: String,
    /// Unix timestamp in seconds when the backup was recorded.
    pub created_unix_secs: u64,
    /// Entry values before the write (`None` means the entry did not exist).
    pub before: BTreeMap<String, Option<NativeEntry>>,
    /// Entry values after the write (`None` means the entry was removed).
    pub after: BTreeMap<String, Option<NativeEntry>>,
    /// Ownership records for those entries before the write.
    #[serde(default)]
    pub ownership_before: BTreeMap<String, Option<McpOwnershipRecord>>,
}

/// Redacted summary of one server change inside a backup (names only, no values).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BackupServerSummary {
    /// MCP server name.
    pub name: String,
    /// Kind of change recorded (`added`, `changed`, or `removed`).
    pub change: &'static str,
}

/// Redacted metadata returned by [`list_backups`] (never includes connection values).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct McpBackupInfo {
    /// Backup identifier.
    pub id: String,
    /// Target name.
    pub target: String,
    /// Native file path.
    pub path: String,
    /// Unix timestamp in seconds.
    pub created_unix_secs: u64,
    /// Changed server names and change kinds.
    pub servers: Vec<BackupServerSummary>,
}

/// Validates a backup ID (`<digits>-<8 lowercase hex chars>`).
pub fn is_valid_backup_id(id: &str) -> bool {
    let Some((ts, suffix)) = id.split_once('-') else {
        return false;
    };
    !ts.is_empty()
        && ts.bytes().all(|b| b.is_ascii_digit())
        && suffix.len() == 8
        && suffix
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn path_suffix(path: &Path) -> String {
    sha256_hex(path.to_string_lossy().as_bytes())[..8].to_string()
}

fn mcp_backups_dir(backups_root: &Path) -> PathBuf {
    backups_root.join("mcp")
}

/// Writes an entry-level backup and prunes older backups for the same native
/// file beyond [`MAX_BACKUPS_PER_FILE`].
pub fn write_backup(
    backups_root: &Path,
    target: &str,
    agent: &str,
    path: &Path,
    before: BTreeMap<String, Option<NativeEntry>>,
    after: BTreeMap<String, Option<NativeEntry>>,
    ownership_before: BTreeMap<String, Option<McpOwnershipRecord>>,
) -> anyhow::Result<String> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let suffix = path_suffix(path);
    let id = format!("{:020}-{suffix}", now.as_nanos());

    let record = McpBackupRecord {
        id: id.clone(),
        target: target.to_string(),
        agent: agent.to_string(),
        path: path.display().to_string(),
        created_unix_secs: now.as_secs(),
        before,
        after,
        ownership_before,
    };

    let dir = mcp_backups_dir(backups_root);
    let file_path = dir.join(format!("{id}.json"));
    let mut bytes = serde_json::to_vec_pretty(&record)?;
    bytes.push(b'\n');
    atomic_write(&file_path, &bytes, Access::Private)?;

    prune_backups_for_suffix(&dir, &suffix)?;
    Ok(id)
}

/// Lists all readable MCP backups (newest first), skipping damaged JSON files.
pub fn list_backups(backups_root: &Path) -> anyhow::Result<Vec<McpBackupInfo>> {
    let dir = mcp_backups_dir(backups_root);
    if !dir.exists() {
        return Ok(Vec::new());
    }

    let mut entries: Vec<PathBuf> = fs::read_dir(&dir)
        .with_context(|| format!("reading {}", dir.display()))?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .collect();
    entries.sort();
    entries.reverse();

    let mut out = Vec::new();
    for path in entries {
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(record) = serde_json::from_str::<McpBackupRecord>(&raw) else {
            continue;
        };
        let mut servers = Vec::new();
        for (name, after_val) in &record.after {
            let before_val = record.before.get(name).and_then(Option::as_ref);
            let change = match (before_val, after_val) {
                (None, Some(_)) => "added",
                (Some(_), None) => "removed",
                _ => "changed",
            };
            servers.push(BackupServerSummary {
                name: name.clone(),
                change,
            });
        }
        out.push(McpBackupInfo {
            id: record.id,
            target: record.target,
            path: record.path,
            created_unix_secs: record.created_unix_secs,
            servers,
        });
    }

    Ok(out)
}

/// Reads a single backup record by validated ID.
pub fn read_backup(backups_root: &Path, id: &str) -> anyhow::Result<McpBackupRecord> {
    if !is_valid_backup_id(id) {
        return Err(anyhow::Error::new(Coded::new(
            Code::ConfigInvalid,
            format!("invalid backup id '{id}'"),
        )));
    }
    let path = mcp_backups_dir(backups_root).join(format!("{id}.json"));
    let raw = fs::read_to_string(&path).map_err(|err| {
        anyhow::Error::new(
            Coded::wrap(
                Code::ConfigInvalid,
                format!("backup '{id}' not found"),
                err.into(),
            )
            .with("id", id),
        )
    })?;
    serde_json::from_str(&raw).map_err(|err| {
        anyhow::Error::new(Coded::wrap(
            Code::ConfigInvalid,
            format!("corrupt backup '{id}'"),
            err.into(),
        ))
    })
}

fn prune_backups_for_suffix(dir: &Path, suffix: &str) -> anyhow::Result<()> {
    let ending = format!("-{suffix}.json");
    let mut matching: Vec<PathBuf> = fs::read_dir(dir)?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(&ending))
        })
        .collect();
    matching.sort();
    while matching.len() > MAX_BACKUPS_PER_FILE {
        let oldest = matching.remove(0);
        let _ = fs::remove_file(oldest);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn backups_are_bounded_per_file_and_skip_damaged_files() {
        let tmp = tempfile::tempdir().unwrap();
        let target_path = tmp.path().join(".claude.json");

        for i in 0..25 {
            let mut after = BTreeMap::new();
            let mut e = NativeEntry::new();
            e.insert("command".into(), json!(format!("cmd-{i}")));
            after.insert("demo".into(), Some(e));
            let mut before = BTreeMap::new();
            before.insert("demo".into(), None);
            write_backup(
                tmp.path(),
                "claude",
                "claude",
                &target_path,
                before,
                after,
                BTreeMap::new(),
            )
            .unwrap();
        }

        // Drop a damaged JSON file alongside valid backups.
        fs::write(
            tmp.path()
                .join("mcp")
                .join("00000000000000000001-deadbeef.json"),
            "{bad",
        )
        .unwrap();

        let listed = list_backups(tmp.path()).unwrap();
        assert_eq!(listed.len(), MAX_BACKUPS_PER_FILE);
        assert_eq!(listed[0].servers[0].name, "demo");
        assert_eq!(listed[0].servers[0].change, "added");
    }
}
