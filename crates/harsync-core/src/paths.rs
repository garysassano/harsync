//! Path expansion, boundary-safe `~/` folding, canonical path comparison, and
//! an explicit process-environment snapshot for deterministic resolution.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use anyhow::Context;
use sha2::{Digest, Sha256};

/// Explicit environment snapshot used by path and harness resolution.
///
/// Passing an [`Env`] instead of reading ambient process variables makes every
/// core operation deterministic and keeps tests completely isolated from host
/// variables such as `CLAUDE_CONFIG_DIR` or `XDG_CONFIG_HOME`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Env {
    /// User home directory.
    pub home: PathBuf,
    /// Relevant environment variables (non-empty string values).
    pub vars: BTreeMap<String, String>,
}

/// Environment variables consulted by `harsync` and supported harnesses.
pub const TRACKED_ENV_VARS: &[&str] = &[
    "HARSYNC_CONFIG",
    "HARSYNC_STATE_DIR",
    "XDG_CONFIG_HOME",
    "XDG_STATE_HOME",
    "CLAUDE_CONFIG_DIR",
    "CODEX_HOME",
    "OPENCODE_CONFIG_DIR",
    "OPENCODE_DISABLE_CLAUDE_CODE_SKILLS",
    "OPENCODE_DISABLE_CLAUDE_CODE",
    "OPENCODE_DISABLE_EXTERNAL_SKILLS",
    "PI_CODING_AGENT_DIR",
    "DSH_HOME",
    "DSH_AGENTS_HOME",
];

impl Env {
    /// Captures the current process's home directory and tracked variables.
    pub fn from_process() -> anyhow::Result<Self> {
        let home = process_home_dir().context("could not determine home directory")?;
        let mut vars = BTreeMap::new();
        for &key in TRACKED_ENV_VARS {
            if let Ok(val) = std::env::var(key) {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    vars.insert(key.to_string(), trimmed.to_string());
                }
            }
        }
        Ok(Self { home, vars })
    }

    /// Creates an isolated environment rooted at `home` with no variables set.
    pub fn isolated(home: impl Into<PathBuf>) -> Self {
        Self {
            home: home.into(),
            vars: BTreeMap::new(),
        }
    }

    /// Sets an environment variable in this snapshot (builder helper).
    pub fn with_var(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.vars.insert(key.into(), value.into());
        self
    }

    /// Returns a trimmed, non-empty variable value if present.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.vars
            .get(key)
            .map(String::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
    }

    /// Returns an absolute path from `key` (ignoring relative values, per XDG rules).
    pub fn absolute_dir(&self, key: &str) -> Option<PathBuf> {
        let raw = self.get(key)?;
        let path = expand_home(raw, &self.home);
        path.is_absolute().then_some(path)
    }

    /// Expands a path of the harness registry, which starts with `~/` or, for
    /// harnesses that follow the XDG rules, with `$XDG_CONFIG_HOME/`.
    pub fn native_path(&self, raw: &str) -> PathBuf {
        match raw.strip_prefix("$XDG_CONFIG_HOME/") {
            Some(rest) => self
                .absolute_dir("XDG_CONFIG_HOME")
                .unwrap_or_else(|| self.home.join(".config"))
                .join(rest),
            None => expand_home(raw, &self.home),
        }
    }

    /// Returns whether an environment boolean flag is truthy (`true`, `yes`, `on`, `1`, `y`).
    pub fn is_truthy(&self, key: &str) -> bool {
        self.get(key).is_some_and(env_truthy)
    }

    /// Resolves the `harsync` config file path (`explicit` > `$HARSYNC_CONFIG` >
    /// absolute `$XDG_CONFIG_HOME/harsync/config.toml` > `~/.config/harsync/config.toml`).
    pub fn config_path(&self, explicit: Option<&Path>) -> PathBuf {
        if let Some(path) = explicit {
            return expand_home_path(path, &self.home);
        }
        if let Some(raw) = self.get("HARSYNC_CONFIG") {
            return expand_home(raw, &self.home);
        }
        if let Some(xdg) = self.absolute_dir("XDG_CONFIG_HOME") {
            return xdg.join("harsync").join("config.toml");
        }
        self.home
            .join(".config")
            .join("harsync")
            .join("config.toml")
    }

    /// Resolves the `harsync` state directory (`$HARSYNC_STATE_DIR` >
    /// absolute `$XDG_STATE_HOME/harsync` > `~/.local/state/harsync`).
    pub fn state_dir(&self) -> PathBuf {
        if let Some(raw) = self.get("HARSYNC_STATE_DIR") {
            return expand_home(raw, &self.home);
        }
        if let Some(xdg) = self.absolute_dir("XDG_STATE_HOME") {
            return xdg.join("harsync");
        }
        self.home.join(".local").join("state").join("harsync")
    }
}

/// Evaluates harness boolean env-var strings (`true`, `yes`, `on`, `1`, `y`).
pub fn env_truthy(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "true" | "yes" | "on" | "1" | "y"
    )
}

/// Expands a leading `~`, `~/...`, or `~\...` against `home`.
pub fn expand_home(raw: &str, home: &Path) -> PathBuf {
    if raw == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

/// Expands a [`Path`] if it begins with `~`.
pub fn expand_home_path(path: &Path, home: &Path) -> PathBuf {
    match path.to_str() {
        Some(raw) => expand_home(raw, home),
        None => path.to_path_buf(),
    }
}

/// Folds `path` under `home` back to `~` or `~/...` on strict path boundaries.
///
/// Paths already starting with `~` are returned unchanged, and sibling prefixes
/// such as `/home/alice2` are never folded against `/home/alice`.
pub fn fold_home(path: &Path, home: &Path) -> String {
    let raw = path.to_string_lossy();
    if raw.is_empty() || raw.starts_with('~') {
        return raw.into_owned();
    }
    let clean_path = lexical_clean(path);
    let clean_home = lexical_clean(home);
    if clean_home.as_os_str().is_empty() {
        return raw.into_owned();
    }

    if paths_equal_lexical(&clean_path, &clean_home) {
        return "~".to_string();
    }

    if let Some(rel) = strip_home_prefix(&clean_path, &clean_home) {
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        return format!("~/{rel_str}");
    }

    raw.into_owned()
}

/// Folds a string path under `home` back to `~/` when applicable.
pub fn fold_home_str(raw: &str, home: &Path) -> String {
    if raw.is_empty() || raw.starts_with('~') {
        return raw.to_string();
    }
    fold_home(Path::new(raw), home)
}

/// Lexically normalizes `.` and redundant separators without touching the filesystem.
pub fn lexical_clean(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(component.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Resolves symlinks for the existing prefix of `path` and appends any missing suffix.
pub fn canonical_or_clean(path: &Path) -> PathBuf {
    let cleaned = lexical_clean(path);
    if let Ok(canon) = std::fs::canonicalize(&cleaned) {
        return canon;
    }
    let mut suffix = Vec::new();
    let mut cur = cleaned.as_path();
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            suffix.push(name.to_os_string());
        }
        if let Ok(canon) = std::fs::canonicalize(parent) {
            let mut result = canon;
            for part in suffix.into_iter().rev() {
                result.push(part);
            }
            return result;
        }
        cur = parent;
    }
    cleaned
}

/// Returns whether two paths refer to the same filesystem location, accounting
/// for symlinks and case-insensitive filesystems where possible.
pub fn same_path(a: &Path, b: &Path) -> bool {
    let ca = canonical_or_clean(a);
    let cb = canonical_or_clean(b);
    paths_equal_lexical(&ca, &cb) || same_file_identity(&ca, &cb)
}

#[cfg(unix)]
fn same_file_identity(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(ma), Ok(mb)) => ma.dev() == mb.dev() && ma.ino() == mb.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn same_file_identity(_a: &Path, _b: &Path) -> bool {
    false
}

/// Computes lowercase hex SHA-256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn process_home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE").map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME").map(PathBuf::from)
    }
}

fn paths_equal_lexical(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        a.to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

fn strip_home_prefix(path: &Path, home: &Path) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let p_comps: Vec<_> = path.components().collect();
        let h_comps: Vec<_> = home.components().collect();
        if p_comps.len() <= h_comps.len() {
            return None;
        }
        for (pc, hc) in p_comps.iter().zip(h_comps.iter()) {
            if !pc
                .as_os_str()
                .to_string_lossy()
                .eq_ignore_ascii_case(&hc.as_os_str().to_string_lossy())
            {
                return None;
            }
        }
        let mut rel = PathBuf::new();
        for c in &p_comps[h_comps.len()..] {
            rel.push(c.as_os_str());
        }
        Some(rel)
    }
    #[cfg(not(windows))]
    {
        path.strip_prefix(home).ok().map(Path::to_path_buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fold_home_respects_strict_directory_boundaries() {
        let home = Path::new("/home/alice");
        assert_eq!(fold_home(Path::new("/home/alice"), home), "~");
        assert_eq!(
            fold_home(Path::new("/home/alice/.agents/skills"), home),
            "~/.agents/skills"
        );
        assert_eq!(
            fold_home(Path::new("/home/alice2/.agents/skills"), home),
            "/home/alice2/.agents/skills"
        );
        assert_eq!(fold_home_str("~/.claude/skills", home), "~/.claude/skills");
        assert_eq!(fold_home_str("", home), "");
    }

    #[test]
    fn env_ignores_relative_xdg_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let xdg_cfg = tmp.path().join("xdg-config");
        let xdg_state = tmp.path().join("xdg-state");

        let env = Env::isolated(&home)
            .with_var("XDG_CONFIG_HOME", "relative/config")
            .with_var("XDG_STATE_HOME", "relative/state");
        assert_eq!(
            env.config_path(None),
            home.join(".config").join("harsync").join("config.toml")
        );
        assert_eq!(
            env.state_dir(),
            home.join(".local").join("state").join("harsync")
        );

        let abs = Env::isolated(&home)
            .with_var("XDG_CONFIG_HOME", xdg_cfg.to_str().unwrap())
            .with_var("XDG_STATE_HOME", xdg_state.to_str().unwrap());
        assert_eq!(
            abs.config_path(None),
            xdg_cfg.join("harsync").join("config.toml")
        );
        assert_eq!(abs.state_dir(), xdg_state.join("harsync"));
    }

    #[cfg(unix)]
    #[test]
    fn same_path_resolves_symlinks_and_missing_children() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        let link = dir.path().join("link");
        std::fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        assert!(same_path(&real, &link));
        assert!(same_path(
            &real.join("future.json"),
            &link.join("future.json")
        ));
    }
}
