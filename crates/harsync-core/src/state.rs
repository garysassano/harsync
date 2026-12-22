//! Unified state store (`state.json`), disposable cache (`cache.json`),
//! non-blocking process lock (`operation.lock`), and crash-safe write journal
//! (`pending.json`).

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::paths::sha256_hex;
use crate::{Code, Coded};

/// Current on-disk state schema version.
pub const STATE_VERSION: u32 = 1;
/// Current on-disk cache schema version.
pub const CACHE_VERSION: u32 = 1;

/// Single durable state document per scope (`~/.local/state/harsync/state.json`),
/// loaded once and saved once per mutating run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    /// Schema version (currently `1`).
    pub version: u32,
    /// Owned skill symlinks keyed by target name -> skill link name -> logical source path.
    #[serde(default)]
    pub skills: BTreeMap<String, BTreeMap<String, SkillLinkRecord>>,
    /// Owned global instruction links keyed by target name.
    #[serde(default)]
    pub instructions: BTreeMap<String, InstructionRecord>,
    /// Owned native MCP server entries keyed by `mcp_entry_key(path, name)`.
    #[serde(default)]
    pub mcp: BTreeMap<String, McpOwnershipRecord>,
    /// Pinned MCP tool definition hashes keyed by server name -> tool name -> SHA-256.
    #[serde(default)]
    pub tool_pins: BTreeMap<String, BTreeMap<String, String>>,
    /// Provenance of each pinned MCP server (`"user"` or `"bundle:<name>"`).
    /// When provenance changes, existing `tool_pins` for that server are reset.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub mcp_provenance: BTreeMap<String, String>,
    /// Unpacked Agent Plugins bundle states keyed by bundle name.
    #[serde(default)]
    pub bundles: BTreeMap<String, BundleRecord>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            version: STATE_VERSION,
            skills: BTreeMap::new(),
            instructions: BTreeMap::new(),
            mcp: BTreeMap::new(),
            tool_pins: BTreeMap::new(),
            mcp_provenance: BTreeMap::new(),
            bundles: BTreeMap::new(),
        }
    }
}

impl State {
    /// Resets `tool_pins` for any server whose provenance changed (`user` <-> `bundle:<name>`).
    /// Returns true if any pin or provenance entry changed.
    pub fn reconcile_mcp_provenance(
        &mut self,
        servers: &BTreeMap<String, crate::lockfile::EffectiveMcpServer>,
    ) -> bool {
        let mut changed = false;
        for (name, eff) in servers {
            match self.mcp_provenance.get(name) {
                Some(prev) if prev == &eff.provenance => {}
                Some(_) => {
                    self.tool_pins.remove(name);
                    self.mcp_provenance
                        .insert(name.clone(), eff.provenance.clone());
                    changed = true;
                }
                None => {
                    self.mcp_provenance
                        .insert(name.clone(), eff.provenance.clone());
                    changed = true;
                }
            }
        }
        changed
    }
}

/// Ownership record for one synced skill symlink inside a target directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillLinkRecord {
    /// Logical source skill path (`<skills.source>/<name>`).
    pub source_path: String,
    /// Destination symlink path inside the target skills directory.
    pub target_path: String,
}

/// Ownership record for one synced global instruction file link.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstructionRecord {
    /// Source instruction file path.
    pub source_path: String,
    /// Destination instruction file path.
    pub target_path: String,
}

/// Ownership record for one managed MCP entry inside a native harness config file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpOwnershipRecord {
    /// Target name (built-in harness or account name).
    pub target: String,
    /// Canonical built-in agent format (e.g. `"claude"`), recorded so removed
    /// custom profiles can still be pruned cleanly.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub agent: String,
    /// Absolute path to the native MCP config file.
    pub path: String,
    /// Server name inside the native MCP file.
    pub name: String,
    /// Canonical SHA-256 of the last managed fields written by `harsync`.
    pub hash: String,
    /// Section key path where this entry was written (for example `["mcp", "servers"]`).
    #[serde(default)]
    pub section: Vec<String>,
    /// SHA-256 hashes of per-agent extra `options` written by `harsync`.
    #[serde(default)]
    pub option_hashes: BTreeMap<String, String>,
}

/// Durable state for one unpacked Agent Plugins bundle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleRecord {
    /// Resolved Git commit SHA (or empty for non-git local directories).
    #[serde(default)]
    pub commit: String,
    /// Plugin version from `plugin.json`.
    #[serde(default)]
    pub version: String,
    /// Relative path to the plugin inside the source repository.
    #[serde(default)]
    pub plugin_path: String,
    /// All skill names known in the plugin at the last check/update.
    #[serde(default)]
    pub known_skills: Vec<String>,
    /// All portable MCP server names known in the plugin at the last check/update.
    #[serde(default)]
    pub known_mcps: Vec<String>,
    /// Owned unpacked skills keyed by relative path inside `skills.source` -> file hash map.
    #[serde(default)]
    pub skills: BTreeMap<String, BTreeMap<String, String>>,
    /// Owned unpacked MCP servers keyed by server name -> canonical server SHA-256.
    #[serde(default)]
    pub mcps: BTreeMap<String, String>,
    /// SHA-256 fingerprint of all selection inputs (`source`, `plugin`, `into`, `skills`, `mcp`).
    #[serde(default)]
    pub selection: String,
}

/// Disposable cache document (`~/.local/state/harsync/cache.json`).
///
/// Unlike [`State`], a corrupt cache is discarded and rebuilt on the next run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cache {
    /// Schema version (currently `1`).
    pub version: u32,
    /// Measured MCP tool token estimates keyed by server name.
    #[serde(default)]
    pub tool_costs: BTreeMap<String, ToolCostEntry>,
}

impl Default for Cache {
    fn default() -> Self {
        Self {
            version: CACHE_VERSION,
            tool_costs: BTreeMap::new(),
        }
    }
}

/// Cached token count estimate for one MCP server's tool definitions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCostEntry {
    /// Number of tools reported by `tools/list`.
    pub tools: usize,
    /// Estimated total definition tokens.
    pub tokens: usize,
    /// RFC 3339 timestamp of the last live probe.
    pub checked_at: String,
}

/// Crash-recovery journal written before mutating a native file (`pending.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingJournal {
    /// Native file path about to be atomically replaced.
    pub path: String,
    /// SHA-256 of the file before the write (empty when the file did not exist).
    pub before_digest: String,
    /// SHA-256 of the file contents being written.
    pub after_digest: String,
    /// Whether the native file existed before this write.
    pub before_existed: bool,
    /// Full state snapshot that should become `state.json` if `after_digest` landed.
    pub next_state: State,
}

/// Computes the stable ownership key for an MCP entry (`sha256(path + "\0" + name)`).
pub fn mcp_entry_key(path: &Path, name: &str) -> String {
    let mut input = path.to_string_lossy().into_owned();
    input.push('\0');
    input.push_str(name);
    sha256_hex(input.as_bytes())
}

/// Exclusive process lock guard backed by `operation.lock`.
#[derive(Debug)]
pub struct OperationLock {
    _file: File,
}

/// File-backed manager for `state.json`, `cache.json`, `pending.json`, and `operation.lock`.
#[derive(Debug, Clone)]
pub struct StateStore {
    root: PathBuf,
}

impl StateStore {
    /// Creates a store rooted at `root` (typically `~/.local/state/harsync`).
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Returns the store root directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Path to `state.json`.
    pub fn state_path(&self) -> PathBuf {
        self.root.join("state.json")
    }

    /// Path to `cache.json`.
    pub fn cache_path(&self) -> PathBuf {
        self.root.join("cache.json")
    }

    /// Path to `pending.json`.
    pub fn pending_path(&self) -> PathBuf {
        self.root.join("pending.json")
    }

    /// Path to `operation.lock`.
    pub fn lock_path(&self) -> PathBuf {
        self.root.join("operation.lock")
    }

    /// Acquires a non-blocking exclusive lock on `operation.lock`.
    ///
    /// Fails immediately with [`Code::Locked`] if another `harsync` process holds it.
    pub fn try_lock(&self) -> anyhow::Result<OperationLock> {
        ensure_private_dir(&self.root)?;
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(self.lock_path())
            .with_context(|| format!("opening {}", self.lock_path().display()))?;

        match file.try_lock() {
            Ok(()) => Ok(OperationLock { _file: file }),
            Err(fs::TryLockError::WouldBlock) => Err(anyhow::Error::new(Coded::new(
                Code::Locked,
                "another harsync operation is running; retry when it completes",
            ))),
            Err(fs::TryLockError::Error(err)) => {
                Err(err).with_context(|| format!("locking {}", self.lock_path().display()))
            }
        }
    }

    /// Loads `state.json` read-only, transparently projecting any completed
    /// `pending.json` journal in memory without writing to disk.
    ///
    /// Fails closed if `state.json` or `pending.json` is corrupt.
    pub fn load_readonly(&self) -> anyhow::Result<State> {
        if let Some(pending) = self.read_pending()?
            && file_matches_digest(Path::new(&pending.path), &pending.after_digest)?
        {
            return Ok(pending.next_state);
        }
        self.read_state_file()
    }

    /// Recovers any leftover `pending.json` journal under an active [`OperationLock`]
    /// and returns the resulting current [`State`].
    pub fn recover_and_load(&self, _lock: &OperationLock) -> anyhow::Result<State> {
        if let Some(pending) = self.read_pending()? {
            if file_matches_digest(Path::new(&pending.path), &pending.after_digest)? {
                self.save_state_inner(&pending.next_state)?;
            }
            let _ = fs::remove_file(self.pending_path());
        }
        self.read_state_file()
    }

    /// Writes `pending.json` before an atomic native-file mutation.
    pub fn write_pending(
        &self,
        _lock: &OperationLock,
        journal: &PendingJournal,
    ) -> anyhow::Result<()> {
        let bytes = serialize_pretty_json(journal)?;
        atomic_write_private(&self.pending_path(), &bytes)
    }

    /// Clears `pending.json` after a write completes or aborts before mutating the target.
    pub fn clear_pending(&self, _lock: &OperationLock) -> anyhow::Result<()> {
        match fs::remove_file(self.pending_path()) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => {
                Err(err).with_context(|| format!("removing {}", self.pending_path().display()))
            }
        }
    }

    /// Atomically saves `state.json` (mode `0600` on Unix) under an active [`OperationLock`].
    pub fn save_state(&self, _lock: &OperationLock, state: &State) -> anyhow::Result<()> {
        self.save_state_inner(state)
    }

    /// Loads disposable `cache.json`, treating missing or corrupt files as empty.
    pub fn load_cache(&self) -> Cache {
        let Ok(raw) = fs::read_to_string(self.cache_path()) else {
            return Cache::default();
        };
        match serde_json::from_str::<Cache>(&raw) {
            Ok(cache) if cache.version == CACHE_VERSION => cache,
            _ => Cache::default(),
        }
    }

    /// Atomically writes `cache.json` under an active [`OperationLock`].
    pub fn save_cache(&self, _lock: &OperationLock, cache: &Cache) -> anyhow::Result<()> {
        let bytes = serialize_pretty_json(cache)?;
        atomic_write_private(&self.cache_path(), &bytes)
    }

    fn read_state_file(&self) -> anyhow::Result<State> {
        let path = self.state_path();
        let raw = match fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(State::default()),
            Err(err) => return Err(err).with_context(|| format!("reading {}", path.display())),
        };
        let state: State = serde_json::from_str(&raw).map_err(|err| {
            anyhow::Error::new(
                Coded::wrap(
                    Code::ConfigInvalid,
                    format!(
                        "corrupt state file {}; inspect or move it aside before retrying",
                        path.display()
                    ),
                    err.into(),
                )
                .with("path", path.display().to_string()),
            )
        })?;
        if state.version != STATE_VERSION {
            return Err(anyhow::Error::new(
                Coded::new(
                    Code::ConfigInvalid,
                    format!(
                        "unsupported state version {} in {} (expected {STATE_VERSION})",
                        state.version,
                        path.display()
                    ),
                )
                .with("path", path.display().to_string()),
            ));
        }
        Ok(state)
    }

    fn read_pending(&self) -> anyhow::Result<Option<PendingJournal>> {
        let path = self.pending_path();
        let raw = match fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err).with_context(|| format!("reading {}", path.display())),
        };
        let journal: PendingJournal = serde_json::from_str(&raw).map_err(|err| {
            anyhow::Error::new(
                Coded::wrap(
                    Code::ConfigInvalid,
                    format!("corrupt recovery journal {}", path.display()),
                    err.into(),
                )
                .with("path", path.display().to_string()),
            )
        })?;
        Ok(Some(journal))
    }

    fn save_state_inner(&self, state: &State) -> anyhow::Result<()> {
        let bytes = serialize_pretty_json(state)?;
        atomic_write_private(&self.state_path(), &bytes)
    }
}

fn file_matches_digest(path: &Path, expected: &str) -> anyhow::Result<bool> {
    match fs::read(path) {
        Ok(bytes) => Ok(sha256_hex(&bytes) == expected),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err).with_context(|| format!("reading {}", path.display())),
    }
}

fn serialize_pretty_json<T: Serialize>(value: &T) -> anyhow::Result<Vec<u8>> {
    let mut out = serde_json::to_vec_pretty(value)?;
    out.push(b'\n');
    Ok(out)
}

fn ensure_private_dir(dir: &Path) -> anyhow::Result<()> {
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("setting permissions on {}", dir.display()))?;
    }
    Ok(())
}

/// Atomically writes `bytes` to `path` with mode `0600` (on Unix), refusing to
/// overwrite a symlink or directory.
pub fn atomic_write_private(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    if let Ok(meta) = fs::symlink_metadata(path)
        && !meta.file_type().is_file()
    {
        return Err(anyhow::Error::new(Coded::new(
            Code::Conflict,
            format!("refusing to overwrite non-regular file {}", path.display()),
        )));
    }

    let parent = path
        .parent()
        .with_context(|| format!("path {} has no parent directory", path.display()))?;
    ensure_private_dir(parent)?;

    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("state");
    let pid = std::process::id();
    let mut tmp_path = None;
    let mut tmp_file = None;
    for attempt in 0..64u32 {
        let candidate = parent.join(format!(".{file_name}.tmp-{pid}-{attempt}"));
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

    let tmp_path = tmp_path.context("could not allocate temporary file")?;
    let mut file = tmp_file.expect("file opened");

    let write_res = (|| -> anyhow::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        drop(file);
        let _ = fs::remove_file(&tmp_path);
        return Err(err).with_context(|| format!("writing temp file {}", tmp_path.display()));
    }
    drop(file);

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err).with_context(|| format!("renaming temp file to {}", path.display()));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_roundtrip_and_corrupt_state_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::new(dir.path());
        assert_eq!(store.load_readonly().unwrap(), State::default());

        let lock = store.try_lock().unwrap();
        let mut state = State::default();
        state.tool_pins.insert(
            "docs".into(),
            BTreeMap::from([("search_docs".into(), "abc123".into())]),
        );
        store.save_state(&lock, &state).unwrap();
        drop(lock);

        assert_eq!(store.load_readonly().unwrap(), state);

        // Corrupt state.json must fail closed instead of resetting silently.
        fs::write(store.state_path(), "{ not valid json").unwrap();
        let err = store.load_readonly().unwrap_err();
        assert_eq!(crate::classify(&err).0, Code::ConfigInvalid);
    }

    #[test]
    fn cache_treats_corrupt_file_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::new(dir.path());
        fs::write(store.cache_path(), "broken").unwrap();
        assert_eq!(store.load_cache(), Cache::default());
    }

    #[test]
    fn non_blocking_lock_rejects_second_holder() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::new(dir.path());
        let first = store.try_lock().unwrap();
        let err = store.try_lock().unwrap_err();
        assert_eq!(crate::classify(&err).0, Code::Locked);
        drop(first);
        let _second = store.try_lock().unwrap();
    }

    #[test]
    fn pending_journal_projects_on_readonly_and_recovers_under_lock() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::new(dir.path().join("state"));
        let native_file = dir.path().join("mcp.json");
        let after_bytes = b"{\"mcpServers\":{\"docs\":{}}}\n";
        fs::write(&native_file, after_bytes).unwrap();

        let mut next = State::default();
        let key = mcp_entry_key(&native_file, "docs");
        next.mcp.insert(
            key.clone(),
            McpOwnershipRecord {
                target: "claude".into(),
                agent: "claude".into(),
                path: native_file.display().to_string(),
                name: "docs".into(),
                hash: "deadbeef".into(),
                section: vec!["mcpServers".into()],
                option_hashes: BTreeMap::new(),
            },
        );

        let lock = store.try_lock().unwrap();
        store
            .write_pending(
                &lock,
                &PendingJournal {
                    path: native_file.display().to_string(),
                    before_digest: String::new(),
                    after_digest: sha256_hex(after_bytes),
                    before_existed: false,
                    next_state: next.clone(),
                },
            )
            .unwrap();
        drop(lock);

        // Read-only load sees next_state without mutating disk.
        assert_eq!(store.load_readonly().unwrap(), next);
        assert!(store.pending_path().exists());
        assert!(!store.state_path().exists());

        // Locked recovery commits next_state and removes pending.json.
        let lock = store.try_lock().unwrap();
        let recovered = store.recover_and_load(&lock).unwrap();
        assert_eq!(recovered, next);
        assert!(store.state_path().exists());
        assert!(!store.pending_path().exists());
        drop(lock);
    }

    #[test]
    fn pending_journal_discards_aborted_write() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::new(dir.path().join("state"));
        let native_file = dir.path().join("mcp.json");
        fs::write(&native_file, b"{}\n").unwrap();

        let mut next = State::default();
        next.tool_pins
            .insert("docs".into(), BTreeMap::from([("t".into(), "h".into())]));

        let lock = store.try_lock().unwrap();
        store
            .write_pending(
                &lock,
                &PendingJournal {
                    path: native_file.display().to_string(),
                    before_digest: sha256_hex(b"{}\n"),
                    after_digest: sha256_hex(b"{\"different\":true}\n"),
                    before_existed: true,
                    next_state: next,
                },
            )
            .unwrap();

        let recovered = store.recover_and_load(&lock).unwrap();
        assert_eq!(recovered, State::default());
        assert!(!store.pending_path().exists());
    }
}
