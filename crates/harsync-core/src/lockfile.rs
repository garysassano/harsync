//! Tracked per-config-file bundle lockfile (`harsync.lock`).
//!
//! Each lockfile lives next to the config file that declares the bundle
//! (`~/.config/harsync/harsync.lock` for the root config, or
//! `~/git-<client>/harsync.lock` beside a per-tree scope file). Keeping
//! resolved bundle commits, skill digests, and resolved MCP server definitions
//! in `harsync.lock` lets `config.toml` remain 100% human-owned while making
//! upstream MCP changes reviewable in version control.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::config::{BundleConfig, BundleMcpOverride, Config, McpServerConfig, ROOT_SCOPE};
use crate::files::{Access, atomic_write};
use crate::paths::lexical_clean;
use crate::{Code, Coded};

/// Current `harsync.lock` schema version.
pub const LOCKFILE_VERSION: u32 = 1;

/// Tracked bundle lockfile (`harsync.lock`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lockfile {
    /// Lockfile format version (always [`LOCKFILE_VERSION`]).
    #[serde(default = "default_version")]
    pub version: u32,
    /// Resolved bundles keyed by bundle name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub bundles: BTreeMap<String, LockedBundle>,
}

fn default_version() -> u32 {
    LOCKFILE_VERSION
}

impl Default for Lockfile {
    fn default() -> Self {
        Self {
            version: LOCKFILE_VERSION,
            bundles: BTreeMap::new(),
        }
    }
}

/// Locked upstream state for one declared bundle.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockedBundle {
    /// Source string as declared in config.
    pub source: String,
    /// Resolved plugin name inside the source (empty for plain skills directory bundles).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub plugin: String,
    /// Relative path inside the source for plain skills directory bundles (`path`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Optional requested Git ref (`rev`) when locked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev: Option<String>,
    /// Resolved Git commit SHA (empty for non-git local directories).
    #[serde(default)]
    pub commit: String,
    /// Plugin version from `plugin.json` (empty for plain skills directory bundles).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub version: String,
    /// Selection fingerprint when locked.
    #[serde(default)]
    pub selection: String,
    /// Relative unpacked skill directory -> (`rel_file_path` -> SHA-256 hex digest).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub skills: BTreeMap<String, BTreeMap<String, String>>,
    /// Resolved portable MCP server definitions supplied by this bundle.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub mcp: BTreeMap<String, McpServerConfig>,
}

impl Lockfile {
    /// Returns the lockfile path sibling to `config_file` (`<dir>/harsync.lock`).
    pub fn path_for_config(config_file: &Path) -> PathBuf {
        let dir = config_file
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        lexical_clean(&dir.join("harsync.lock"))
    }

    /// Loads `path`, returning an empty [`Lockfile`] if the file does not exist.
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let raw = match fs::read_to_string(path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => {
                return Err(err).with_context(|| format!("reading lockfile {}", path.display()));
            }
        };
        let lock: Self = toml::from_str(&raw).map_err(|err| {
            Coded::wrap(
                Code::ConfigInvalid,
                format!("corrupt lockfile {}: {err}", path.display()),
                err.into(),
            )
            .with("path", path.display().to_string())
        })?;
        if lock.version != LOCKFILE_VERSION {
            return Err(anyhow::Error::new(
                Coded::new(
                    Code::ConfigInvalid,
                    format!(
                        "unsupported lockfile version {} in {} (expected {LOCKFILE_VERSION})",
                        lock.version,
                        path.display()
                    ),
                )
                .with("path", path.display().to_string()),
            ));
        }
        // These become paths below the skills root, and the file may come from a
        // repository, so an entry must not lead anywhere else.
        for (name, bundle) in &lock.bundles {
            if let Some(rel) = bundle.skills.keys().find(|rel| !is_plain_relative(rel)) {
                return Err(anyhow::Error::new(
                    Coded::new(
                        Code::ConfigInvalid,
                        format!(
                            "lockfile {}: bundle '{name}' has unsafe skill path '{rel}'",
                            path.display()
                        ),
                    )
                    .with("path", path.display().to_string()),
                ));
            }
        }
        Ok(lock)
    }

    /// Saves this lockfile atomically to `path` (or removes `path` if empty).
    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        if self.bundles.is_empty() {
            match fs::remove_file(path) {
                Ok(()) => return Ok(()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(err) => {
                    return Err(err)
                        .with_context(|| format!("removing empty lockfile {}", path.display()));
                }
            }
        }
        let header =
            "# Managed by harsync bundle update. Track this file alongside config.toml.\n\n";
        let body = toml::to_string_pretty(self).context("serializing harsync.lock")?;
        let rendered = format!("{header}{body}");
        if fs::read(path).is_ok_and(|current| current == rendered.as_bytes()) {
            return Ok(());
        }
        atomic_write(path, rendered.as_bytes(), Access::Shared)
    }
}

fn is_plain_relative(path: &str) -> bool {
    !path.is_empty()
        && Path::new(&path.replace('\\', "/"))
            .components()
            .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
}

/// Collection of lockfiles loaded alongside the root config and any scope files.
#[derive(Debug, Default, Clone)]
pub struct LockfileSet {
    /// Lockfile path -> loaded [`Lockfile`].
    pub files: BTreeMap<PathBuf, Lockfile>,
}

impl LockfileSet {
    /// Loads all lockfiles relevant to `config`, including existing sibling
    /// `harsync.lock` files for the root config, layers, and scopes so orphaned
    /// bundles removed from `config.toml` are still discovered and cleaned up.
    pub fn load_for_config(config: &Config) -> anyhow::Result<Self> {
        let mut set = Self::default();
        for bundle_name in config.bundles.keys() {
            let lock_path = lockfile_path_for_bundle(config, bundle_name);
            if let std::collections::btree_map::Entry::Vacant(e) = set.files.entry(lock_path) {
                let lock = Lockfile::load(e.key())?;
                e.insert(lock);
            }
        }

        let mut candidate_configs: Vec<&Path> = Vec::new();
        if !config.provenance.root_path.as_os_str().is_empty() {
            candidate_configs.push(config.provenance.root_path.as_path());
        }
        for p in &config.provenance.loaded_layers {
            candidate_configs.push(p.as_path());
        }
        for p in &config.provenance.loaded_scopes {
            candidate_configs.push(p.as_path());
        }
        for cfg_file in candidate_configs {
            let lock_path = Lockfile::path_for_config(cfg_file);
            if !set.files.contains_key(&lock_path) && lock_path.exists() {
                let lock = Lockfile::load(&lock_path)?;
                set.files.insert(lock_path, lock);
            }
        }
        Ok(set)
    }

    /// Returns `(lockfile_path, bundle_name)` for every locked bundle entry that
    /// is no longer declared by the config file owning that lockfile.
    ///
    /// A bundle declared in a different scope's config file is NOT considered an
    /// orphan in that scope's lockfile, even if another lockfile holds a stale
    /// entry with the same name.
    pub fn orphan_bundles(&self, config: &Config) -> Vec<(PathBuf, String)> {
        let mut out = Vec::new();
        for (lock_path, lock) in &self.files {
            for name in lock.bundles.keys() {
                let active_path = active_lockfile_path_for_bundle(config, name);
                if active_path.as_deref() != Some(lock_path.as_path()) {
                    out.push((lock_path.clone(), name.clone()));
                }
            }
        }
        out
    }

    /// Removes a specific bundle entry from a single lockfile path in memory.
    pub fn remove_bundle_at(&mut self, lock_path: &Path, bundle_name: &str) {
        if let Some(lf) = self.files.get_mut(lock_path) {
            lf.bundles.remove(bundle_name);
        }
    }

    /// Returns the locked entry for `bundle_name` in its declaring lockfile, or
    /// in an orphaned lockfile only when `bundle_name` is no longer declared in
    /// `config.bundles`.
    pub fn get_bundle(&self, config: &Config, bundle_name: &str) -> Option<&LockedBundle> {
        if config.bundles.contains_key(bundle_name) {
            let lock_path = lockfile_path_for_bundle(config, bundle_name);
            return self
                .files
                .get(&lock_path)
                .and_then(|lf| lf.bundles.get(bundle_name));
        }
        let lock_path = lockfile_path_for_bundle(config, bundle_name);
        self.files
            .get(&lock_path)
            .and_then(|lf| lf.bundles.get(bundle_name))
            .or_else(|| {
                self.files
                    .values()
                    .find_map(|lf| lf.bundles.get(bundle_name))
            })
    }

    /// Inserts or updates a locked bundle entry in memory.
    pub fn set_bundle(&mut self, config: &Config, bundle_name: &str, entry: LockedBundle) {
        let lock_path = lockfile_path_for_bundle(config, bundle_name);
        self.files
            .entry(lock_path)
            .or_default()
            .bundles
            .insert(bundle_name.to_string(), entry);
    }

    /// Removes `bundle_name` from its declaring lockfile, or from orphaned
    /// lockfiles only (never touching a lockfile whose config still declares
    /// `bundle_name`).
    pub fn remove_bundle(&mut self, config: &Config, bundle_name: &str) {
        if let Some(active_path) = active_lockfile_path_for_bundle(config, bundle_name) {
            if let Some(lf) = self.files.get_mut(&active_path) {
                lf.bundles.remove(bundle_name);
            }
            return;
        }
        for lf in self.files.values_mut() {
            lf.bundles.remove(bundle_name);
        }
    }

    /// Saves all lockfiles in this set to disk.
    pub fn save_all(&self) -> anyhow::Result<()> {
        for (path, lock) in &self.files {
            lock.save(path)?;
        }
        Ok(())
    }
}

/// Returns the `harsync.lock` path associated with `bundle_name` when declared
/// in `config.bundles`, or `None` if no active config file declares it.
pub fn active_lockfile_path_for_bundle(config: &Config, bundle_name: &str) -> Option<PathBuf> {
    if !config.bundles.contains_key(bundle_name) {
        return None;
    }
    Some(lockfile_path_for_bundle(config, bundle_name))
}

/// Returns the `harsync.lock` path associated with `bundle_name`.
pub fn lockfile_path_for_bundle(config: &Config, bundle_name: &str) -> PathBuf {
    let declaring_file = config
        .provenance
        .bundle_file
        .get(bundle_name)
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(&config.provenance.root_path);
    Lockfile::path_for_config(declaring_file)
}

/// An effective MCP server ready for rendering, planning, or live probing,
/// carrying its provenance (`user` or `bundle:<name>`) and owning scope ID.
#[derive(Debug, Clone, PartialEq)]
pub struct EffectiveMcpServer {
    /// Server name.
    pub name: String,
    /// Owning scope ID (`ROOT_SCOPE` or scope file path).
    pub scope_id: String,
    /// Source provenance (`"user"` or `"bundle:<bundle_name>"`).
    pub provenance: String,
    /// Merged server configuration (including bundle-level routing and overrides).
    pub server: McpServerConfig,
}

/// Merges user-declared `[mcp.<name>]` servers with locked bundle MCP servers
/// (applying bundle targets and `[bundles.<b>.overrides.<srv>]`).
///
/// Fails closed if two sources (e.g. a user `[mcp.x]` and a bundle, or two
/// bundles) supply the same MCP server name.
pub fn resolve_effective_mcp_servers(
    config: &Config,
    locks: &LockfileSet,
) -> anyhow::Result<BTreeMap<String, EffectiveMcpServer>> {
    let mut out: BTreeMap<String, EffectiveMcpServer> = BTreeMap::new();

    for (name, server) in &config.mcp {
        out.insert(
            name.clone(),
            EffectiveMcpServer {
                name: name.clone(),
                scope_id: config.mcp_scope(name).to_string(),
                provenance: "user".to_string(),
                server: server.clone(),
            },
        );
    }

    for (bundle_name, bcfg) in &config.bundles {
        let Some(locked) = locks.get_bundle(config, bundle_name) else {
            continue;
        };
        let scope_id = config.bundle_scope(bundle_name).to_string();
        for (srv_name, locked_srv) in &locked.mcp {
            if !bcfg.selects_mcp(srv_name) {
                continue;
            }
            let provenance = format!("bundle:{bundle_name}");
            if let Some(existing) = out.get(srv_name) {
                return Err(anyhow::Error::new(
                    Coded::new(
                        Code::ConfigInvalid,
                        format!(
                            "MCP server '{srv_name}' is declared by both {} and {provenance}; remove one or exclude '{srv_name}' from bundles.{bundle_name}",
                            existing.provenance
                        ),
                    )
                    .with("server", srv_name.as_str()),
                ));
            }
            let merged =
                apply_bundle_routing_and_override(locked_srv, bcfg, bcfg.overrides.get(srv_name));
            out.insert(
                srv_name.clone(),
                EffectiveMcpServer {
                    name: srv_name.clone(),
                    scope_id: scope_id.clone(),
                    provenance,
                    server: merged,
                },
            );
        }
    }

    Ok(out)
}

/// Applies bundle-level routing (`targets`/`exclude_targets`) and any
/// `[bundles.<b>.overrides.<srv>]` on top of a locked bundle MCP server.
pub fn apply_bundle_routing_and_override(
    base: &McpServerConfig,
    bundle: &BundleConfig,
    override_cfg: Option<&BundleMcpOverride>,
) -> McpServerConfig {
    let mut srv = base.clone();

    if let Some(ov) = override_cfg {
        if ov.targets.is_some() {
            srv.targets = ov.targets.clone();
            srv.exclude_targets.clear();
        } else if !ov.exclude_targets.is_empty() {
            srv.targets = None;
            srv.exclude_targets = ov.exclude_targets.clone();
        } else {
            srv.targets = bundle.targets.clone();
            srv.exclude_targets = bundle.exclude_targets.clone();
        }
        for var in &ov.pass_env {
            if !srv.pass_env.contains(var) {
                srv.pass_env.push(var.clone());
            }
        }
        for (k, v) in &ov.env {
            srv.env.insert(k.clone(), v.clone());
        }
        for (k, v) in &ov.headers {
            srv.headers.insert(k.clone(), v.clone());
        }
        if let Some(tok) = &ov.bearer_token_env {
            srv.bearer_token_env = Some(tok.clone());
        }
        for (agent, opt_map) in &ov.options {
            let entry = srv.options.entry(agent.clone()).or_default();
            for (k, v) in opt_map {
                entry.insert(k.clone(), v.clone());
            }
        }
    } else {
        srv.targets = bundle.targets.clone();
        srv.exclude_targets = bundle.exclude_targets.clone();
    }

    srv
}

/// Helper returning effective MCP servers using an empty lockfile set when only
/// user-declared `[mcp.*]` entries are needed (e.g. unit tests without bundles).
pub fn user_only_mcp_servers(config: &Config) -> BTreeMap<String, EffectiveMcpServer> {
    config
        .mcp
        .iter()
        .map(|(name, server)| {
            (
                name.clone(),
                EffectiveMcpServer {
                    name: name.clone(),
                    scope_id: config
                        .provenance
                        .mcp_scope
                        .get(name)
                        .cloned()
                        .unwrap_or_else(|| ROOT_SCOPE.to_string()),
                    provenance: "user".to_string(),
                    server: server.clone(),
                },
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lockfile_roundtrip_and_collision_detection() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_path = tmp.path().join("config.toml");
        fs::write(
            &cfg_path,
            r#"
[harnesses]
claude = true
pi = true

[bundles.pack]
source = "owner/repo"
mcp = ["docs"]

[bundles.pack.overrides.docs]
exclude_targets = ["pi"]
pass_env = ["DOCS_KEY"]
options.opencode = { protocol = "2026-07-28" }
"#,
        )
        .unwrap();

        let (cfg, _) = Config::load(&cfg_path).unwrap();
        let lock_path = Lockfile::path_for_config(&cfg_path);

        let mut lf = Lockfile::default();
        let mut mcps = BTreeMap::new();
        mcps.insert(
            "docs".to_string(),
            McpServerConfig {
                command: Some("uvx".into()),
                args: vec!["docs-mcp==1.0.0".into()],
                ..Default::default()
            },
        );
        lf.bundles.insert(
            "pack".to_string(),
            LockedBundle {
                source: "owner/repo".into(),
                plugin: "pack".into(),
                path: None,
                rev: None,
                commit: "abc1234".into(),
                version: "1.0.0".into(),
                selection: "fp".into(),
                skills: BTreeMap::new(),
                mcp: mcps,
            },
        );
        lf.save(&lock_path).unwrap();

        let loaded = LockfileSet::load_for_config(&cfg).unwrap();
        let effective = resolve_effective_mcp_servers(&cfg, &loaded).unwrap();
        assert_eq!(effective.len(), 1);
        assert_eq!(effective["docs"].provenance, "bundle:pack");
        assert_eq!(effective["docs"].server.exclude_targets, vec!["pi"]);
        assert_eq!(effective["docs"].server.pass_env, vec!["DOCS_KEY"]);
        assert_eq!(
            effective["docs"].server.options["opencode"]["protocol"],
            serde_json::json!("2026-07-28")
        );

        // Collision with user [mcp.docs] fails closed.
        let mut colliding = cfg.clone();
        colliding.mcp.insert(
            "docs".into(),
            McpServerConfig {
                command: Some("npx".into()),
                ..Default::default()
            },
        );
        let err = resolve_effective_mcp_servers(&colliding, &loaded).unwrap_err();
        assert_eq!(crate::classify(&err).0, Code::ConfigInvalid);
        assert!(format!("{err:#}").contains("bundle:pack"));
    }

    #[test]
    fn a_lockfile_cannot_name_skills_outside_the_skills_root() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("harsync.lock");
        for (rel, ok) in [("tools/a", true), ("../../a", false), ("/a", false)] {
            fs::write(
                &path,
                format!(
                    "version = 1\n[bundles.x]\nsource = \"o/r\"\n[bundles.x.skills.\"{rel}\"]\n"
                ),
            )
            .unwrap();
            assert_eq!(Lockfile::load(&path).is_ok(), ok, "{rel}");
        }
    }
}
