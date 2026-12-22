//! Agent Plugins specification (`https://agent-plugins.org/schemas/1.x/plugin.schema.json`)
//! bundle discovery, selection fingerprinting, desired-state planning, and
//! safe unpacking/updating/removal.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::{BundleConfig, Config, EnvValue, McpServerConfig, McpTransport};
use crate::lockfile::{LockedBundle, LockfileSet};
use crate::mcp::render::canonical_value_hash;
use crate::paths::{Env, canonical_or_clean, expand_home, lexical_clean, sha256_hex};
use crate::state::{BundleRecord, State};
use crate::{Code, Coded};

/// Marketplace catalog locations searched in priority order.
const MARKETPLACE_CATALOGS: &[&str] = &[
    ".agents/plugins/marketplace.json",
    ".claude-plugin/marketplace.json",
    ".cursor-plugin/marketplace.json",
    ".omp-plugin/marketplace.json",
    ".antigravity-plugin/marketplace.json",
    ".github/plugin/marketplace.json",
    ".plugin/marketplace.json",
    "marketplace.json",
];

/// Non-portable root directories inside a plugin reported as skipped.
const SKIPPED_PLUGIN_DIRS: &[&str] = &["hooks", "commands", "agents", "rules"];

/// Discovered skill item inside an Agent Plugins package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BundleSkillItem {
    /// Skill folder name.
    pub name: String,
    /// Optional description parsed from `SKILL.md` frontmatter.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Absolute path inside the acquired source checkout.
    #[serde(skip)]
    pub source_dir: PathBuf,
}

/// Discovered portable MCP server inside a plugin's root `mcp.json`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BundleMcpItem {
    /// MCP server name.
    pub name: String,
    /// Portable server configuration (targets filled in from bundle config).
    #[serde(skip)]
    pub server: McpServerConfig,
}

/// Non-portable or invalid component recorded during plugin inspection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SkippedItem {
    /// Component kind (`skill`, `mcp`, `extension`, `hooks`, etc.).
    pub kind: String,
    /// Component name.
    pub name: String,
    /// Reason it was skipped.
    pub reason: String,
}

/// Metadata and portable contents of one discovered Agent Plugins package.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PluginInfo {
    /// Plugin name from `plugin.json` (or catalog fallback when problematic).
    pub name: String,
    /// Plugin version from `plugin.json`.
    #[serde(default)]
    pub version: String,
    /// Relative path inside the acquired repository (`"."` for repo root).
    pub path: String,
    /// Discovered portable skills.
    pub skills: Vec<BundleSkillItem>,
    /// Discovered portable MCP servers from root `mcp.json`.
    pub mcps: Vec<BundleMcpItem>,
    /// Non-portable components or rejected items.
    pub skipped: Vec<SkippedItem>,
    /// Non-empty when the plugin failed Agent Plugins spec validation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}

/// Result of discovering plugins in a source repository or directory.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BundleDiscovery {
    /// Source string as supplied.
    pub source: String,
    /// Resolved Git HEAD commit SHA (empty for non-git local directories).
    pub commit: String,
    /// Discovered plugins.
    pub plugins: Vec<PluginInfo>,
    /// Non-fatal warnings encountered during discovery.
    pub warnings: Vec<String>,
}

/// Planned or applied status for a single skill or MCP item inside a bundle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BundleItemAction {
    /// Newly installed item.
    Install,
    /// Updated existing owned item.
    Update,
    /// Removed deselected or upstream-deleted item.
    Remove,
    /// Already equal to desired state.
    UpToDate,
    /// Locally hand-edited item protected from overwrite/removal (unless `--force`).
    Modified,
}

/// Summary of one bundle item change (never carries raw MCP server values).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BundleItemReport {
    /// Item kind (`skill` or `mcp`).
    pub kind: &'static str,
    /// Skill relative path or MCP server name.
    pub name: String,
    /// Action taken or planned.
    pub action: BundleItemAction,
    /// Optional detail (for MCP updates: changed field names only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Result of checking or updating a single configured bundle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BundleCheckReport {
    /// Bundle name in `config.toml`.
    pub name: String,
    /// Resolved upstream commit SHA.
    pub commit: String,
    /// Plugin version.
    pub version: String,
    /// True when the fast path skipped fetching because commit, drift, and
    /// selection fingerprint were all unchanged.
    pub skipped_fetch: bool,
    /// Per-item planned/applied actions.
    pub items: Vec<BundleItemReport>,
    /// Upstream skills added since last check (for `include`-mode bundles).
    pub new_skills: Vec<String>,
    /// Upstream MCP servers added since last check (for `include`-mode bundles).
    pub new_mcps: Vec<String>,
}

/// Acquires a bundle source (local dir, `owner/repo`, HTTPS Git URL, or GitHub
/// `/tree/<ref>/<subdir>`) and discovers Agent Plugins packages inside it.
///
/// Never walks or hashes files outside root `plugin.json`, marketplace catalogs,
/// or individual plugin directories.
pub fn discover_source(
    source: &str,
    git_ref: Option<&str>,
    env: &Env,
) -> anyhow::Result<BundleDiscovery> {
    let acquired = acquire_source(source, git_ref, env)?;
    let (plugins, warnings) = discover_plugins(&acquired.scan_root)?;
    Ok(BundleDiscovery {
        source: source.to_string(),
        commit: acquired.commit,
        plugins,
        warnings,
    })
}

/// Computes the deterministic SHA-256 fingerprint of every selection input on
/// `bundle` (`source`, `plugin`, `path`, `rev`, `into`, `skills`, `exclude_skills`,
/// `mcp`, `exclude_mcp`, `targets`, `exclude_targets`, `overrides`).
pub fn selection_fingerprint(bundle: &BundleConfig) -> String {
    let payload = json!({
        "source": bundle.source,
        "plugin": bundle.plugin,
        "path": bundle.path,
        "rev": bundle.rev,
        "into": bundle.into,
        "skills": bundle.skills,
        "exclude_skills": bundle.exclude_skills,
        "mcp": bundle.mcp,
        "exclude_mcp": bundle.exclude_mcp,
        "targets": bundle.targets,
        "exclude_targets": bundle.exclude_targets,
        "overrides": bundle.overrides,
    });
    canonical_value_hash(&payload)
}

/// Computes the canonical SHA-256 hash of a portable [`McpServerConfig`].
pub fn hash_mcp_server(server: &McpServerConfig) -> String {
    let val = serde_json::to_value(server).unwrap_or(Value::Null);
    canonical_value_hash(&val)
}

/// Describes which top-level fields changed between two [`McpServerConfig`]
/// structs without printing any command, args, URL, env, or header values.
pub fn describe_mcp_config_diff(old: &McpServerConfig, new: &McpServerConfig) -> String {
    let old_val = serde_json::to_value(old).unwrap_or(Value::Null);
    let new_val = serde_json::to_value(new).unwrap_or(Value::Null);
    let (Some(o_map), Some(n_map)) = (old_val.as_object(), new_val.as_object()) else {
        return "configuration updated".to_string();
    };

    let mut keys = BTreeSet::new();
    keys.extend(o_map.keys().cloned());
    keys.extend(n_map.keys().cloned());

    let mut changed = Vec::new();
    for k in keys {
        if o_map.get(&k) != n_map.get(&k) {
            changed.push(k);
        }
    }

    if changed.is_empty() {
        "configuration updated".to_string()
    } else {
        format!("changed: {}", changed.join(", "))
    }
}

/// Decides whether `check` or `update` can take the fast path without fetching
/// the remote Git repository.
///
/// Every input that affects the unpacked result must be unchanged: remote HEAD
/// matches recorded commit, no missing or locally drifted items, no pinned ref,
/// not a local directory or GitHub `/tree/` URL, AND `prev.selection` equals
/// [`selection_fingerprint`].
#[allow(clippy::too_many_arguments)]
pub fn can_skip_fetch(
    bundle: &BundleConfig,
    prev: &BundleRecord,
    remote_head: Option<&str>,
    has_missing_item: bool,
    has_local_drift: bool,
    pinned_ref: Option<&str>,
    is_local_dir: bool,
) -> bool {
    if has_missing_item
        || has_local_drift
        || pinned_ref.is_some_and(|r| !r.is_empty())
        || prev.commit.is_empty()
        || is_local_dir
        || is_github_tree_url(&bundle.source)
    {
        return false;
    }
    if prev.selection.is_empty() || prev.selection != selection_fingerprint(bundle) {
        return false;
    }
    remote_head.is_some_and(|head| !head.is_empty() && head == prev.commit)
}

/// Plans (and optionally applies when `!dry_run`) updates for a single declared
/// bundle against `config`, `locks`, and `state`.
///
/// `config` is never mutated: unpacked skills are written under `[skills].source`
/// and resolved MCP definitions + skill digests are written to the bundle's
/// sibling `harsync.lock`.
#[allow(clippy::too_many_arguments)]
pub fn sync_bundle(
    name: &str,
    bundle: &BundleConfig,
    config: &Config,
    locks: &mut LockfileSet,
    state: &mut State,
    env: &Env,
    dry_run: bool,
    force: bool,
) -> anyhow::Result<BundleCheckReport> {
    let scope_id = config.bundle_scope(name);
    let skills_root = config
        .skills_for_scope(scope_id)
        .map(|s| expand_home(&s.source, &env.home));

    let prev = state.bundles.get(name).cloned();
    let prev_lock = locks.get_bundle(config, name).cloned();
    let is_local = is_local_directory_source(&bundle.source, env);

    // Check fast path when we already have state, lockfile, and a remote repo.
    if let (Some(prev_rec), Some(prev_locked)) = (&prev, &prev_lock) {
        let (has_missing, has_drift) =
            detect_local_bundle_drift(prev_rec, prev_locked, skills_root.as_deref());
        let remote_head = if !is_local && !is_github_tree_url(&bundle.source) {
            git_ls_remote_head(&remote_git_url(&bundle.source))
                .ok()
                .flatten()
        } else {
            None
        };
        if can_skip_fetch(
            bundle,
            prev_rec,
            remote_head.as_deref(),
            has_missing,
            has_drift,
            bundle.rev.as_deref(),
            is_local,
        ) {
            return Ok(BundleCheckReport {
                name: name.to_string(),
                commit: prev_rec.commit.clone(),
                version: prev_rec.version.clone(),
                skipped_fetch: true,
                items: Vec::new(),
                new_skills: Vec::new(),
                new_mcps: Vec::new(),
            });
        }
    }

    let acquired = acquire_source(&bundle.source, bundle.rev.as_deref(), env)?;
    let (plugin, locked_plugin, locked_path) = if let Some(rel_path) = bundle.path.as_deref() {
        let info = inspect_plain_skills_dir(name, &acquired.scan_root, rel_path)?;
        let p = info.path.clone();
        (info, String::new(), Some(p))
    } else {
        let (plugins, _) = discover_plugins(&acquired.scan_root)?;
        let plugin_name = bundle.plugin.as_deref().unwrap_or(name);
        let found = plugins
            .into_iter()
            .find(|p| p.name == plugin_name)
            .ok_or_else(|| {
                Coded::new(
                    Code::ConfigInvalid,
                    format!(
                        "bundles.{name}: plugin '{plugin_name}' not found in {}",
                        bundle.source
                    ),
                )
            })?;
        if let Some(problem) = &found.problem {
            return Err(anyhow::Error::new(Coded::new(
                Code::ConfigInvalid,
                format!("bundles.{name}: plugin '{plugin_name}' is invalid: {problem}"),
            )));
        }
        (found, plugin_name.to_string(), None)
    };
    let plugin = &plugin;

    // Validate explicit selection lists against plugin items and skipped items.
    let selected_skills = select_bundle_skills(name, bundle, plugin)?;
    let selected_mcps = select_bundle_mcps(name, bundle, plugin)?;

    let known_skills: Vec<String> = plugin.skills.iter().map(|s| s.name.clone()).collect();
    let known_mcps: Vec<String> = plugin.mcps.iter().map(|m| m.name.clone()).collect();

    let (new_skills, new_mcps) = match &prev {
        Some(prev_rec) => (
            find_new_items(
                &known_skills,
                &prev_rec.known_skills,
                !bundle.skills.is_empty() && !bundle.selects_all_skills(),
            ),
            find_new_items(
                &known_mcps,
                &prev_rec.known_mcps,
                !bundle.mcp.is_empty() && !bundle.selects_all_mcp(),
            ),
        ),
        None => (Vec::new(), Vec::new()),
    };

    let mut report_items = Vec::new();
    let mut next_skills_state: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut next_mcps_state: BTreeMap<String, String> = BTreeMap::new();
    let mut next_locked_mcps: BTreeMap<String, McpServerConfig> = BTreeMap::new();

    // --- Plan & apply skills ---
    let mut selected_skill_rel_paths = BTreeSet::new();
    if !selected_skills.is_empty() {
        let root = skills_root.as_ref().ok_or_else(|| {
            Coded::new(
                Code::ConfigInvalid,
                format!(
                    "bundles.{name}: bundle selects skills, but [skills].source is not configured for this scope"
                ),
            )
        })?;

        for skill in &selected_skills {
            let rel_path = match &bundle.into {
                Some(into) => format!("{into}/{}", skill.name),
                None => skill.name.clone(),
            };
            selected_skill_rel_paths.insert(rel_path.clone());
            let dest_dir = root.join(&rel_path);
            let want_hashes = compute_dir_file_hashes(&skill.source_dir)?;

            let prev_hashes = prev.as_ref().and_then(|p| p.skills.get(&rel_path));

            if !dest_dir.exists() {
                report_items.push(BundleItemReport {
                    kind: "skill",
                    name: rel_path.clone(),
                    action: BundleItemAction::Install,
                    detail: None,
                });
                if !dry_run {
                    copy_skill_dir(&skill.source_dir, &dest_dir)?;
                }
                next_skills_state.insert(rel_path, want_hashes);
            } else {
                let cur_hashes = compute_dir_file_hashes(&dest_dir)?;
                if file_hashes_equal(&cur_hashes, &want_hashes) {
                    report_items.push(BundleItemReport {
                        kind: "skill",
                        name: rel_path.clone(),
                        action: BundleItemAction::UpToDate,
                        detail: None,
                    });
                    next_skills_state.insert(rel_path, want_hashes);
                } else if let Some(prev_h) = prev_hashes
                    && !file_hashes_equal(&cur_hashes, prev_h)
                    && !force
                {
                    report_items.push(BundleItemReport {
                        kind: "skill",
                        name: rel_path.clone(),
                        action: BundleItemAction::Modified,
                        detail: Some("locally modified; pass --force to overwrite".into()),
                    });
                    next_skills_state.insert(rel_path, prev_h.clone());
                } else {
                    report_items.push(BundleItemReport {
                        kind: "skill",
                        name: rel_path.clone(),
                        action: BundleItemAction::Update,
                        detail: None,
                    });
                    if !dry_run {
                        fs::remove_dir_all(&dest_dir)?;
                        copy_skill_dir(&skill.source_dir, &dest_dir)?;
                    }
                    next_skills_state.insert(rel_path, want_hashes);
                }
            }
        }
    }

    // Prune previously owned skills that were deselected or removed upstream.
    if let (Some(prev_rec), Some(root)) = (&prev, &skills_root) {
        for (old_rel, prev_h) in &prev_rec.skills {
            if selected_skill_rel_paths.contains(old_rel) {
                continue;
            }
            let dest_dir = root.join(old_rel);
            if !dest_dir.exists() {
                continue;
            }
            let cur_hashes = compute_dir_file_hashes(&dest_dir)?;
            if !file_hashes_equal(&cur_hashes, prev_h) && !force {
                report_items.push(BundleItemReport {
                    kind: "skill",
                    name: old_rel.clone(),
                    action: BundleItemAction::Modified,
                    detail: Some("deselected but locally modified; kept on disk".into()),
                });
                next_skills_state.insert(old_rel.clone(), prev_h.clone());
            } else {
                report_items.push(BundleItemReport {
                    kind: "skill",
                    name: old_rel.clone(),
                    action: BundleItemAction::Remove,
                    detail: None,
                });
                if !dry_run {
                    fs::remove_dir_all(&dest_dir)?;
                    prune_empty_parents(dest_dir.parent(), root);
                }
            }
        }
    }

    // --- Plan & lock MCP servers (stored in sibling harsync.lock, never rewriting config.toml) ---
    let mut selected_mcp_names = BTreeSet::new();
    for mcp_item in &selected_mcps {
        if config.mcp.contains_key(&mcp_item.name) {
            return Err(anyhow::Error::new(
                Coded::new(
                    Code::ConfigInvalid,
                    format!(
                        "bundles.{name}: MCP server '{}' collides with user [mcp.{}]; remove one or exclude it from bundles.{name}",
                        mcp_item.name, mcp_item.name
                    ),
                )
                .with("bundle", name)
                .with("server", mcp_item.name.as_str()),
            ));
        }

        selected_mcp_names.insert(mcp_item.name.clone());
        let desired = mcp_item.server.clone();
        let want_hash = hash_mcp_server(&desired);
        let prev_locked_srv = prev_lock.as_ref().and_then(|l| l.mcp.get(&mcp_item.name));

        match prev_locked_srv {
            None => {
                report_items.push(BundleItemReport {
                    kind: "mcp",
                    name: mcp_item.name.clone(),
                    action: BundleItemAction::Install,
                    detail: None,
                });
            }
            Some(old_srv) => {
                if hash_mcp_server(old_srv) == want_hash {
                    report_items.push(BundleItemReport {
                        kind: "mcp",
                        name: mcp_item.name.clone(),
                        action: BundleItemAction::UpToDate,
                        detail: None,
                    });
                } else {
                    let detail = describe_mcp_config_diff(old_srv, &desired);
                    report_items.push(BundleItemReport {
                        kind: "mcp",
                        name: mcp_item.name.clone(),
                        action: BundleItemAction::Update,
                        detail: Some(detail),
                    });
                }
            }
        }
        next_mcps_state.insert(mcp_item.name.clone(), want_hash);
        next_locked_mcps.insert(mcp_item.name.clone(), desired);
    }

    // Report deselected or upstream-removed MCP servers from the previous lock.
    if let Some(prev_locked) = &prev_lock {
        for old_name in prev_locked.mcp.keys() {
            if !selected_mcp_names.contains(old_name) {
                report_items.push(BundleItemReport {
                    kind: "mcp",
                    name: old_name.clone(),
                    action: BundleItemAction::Remove,
                    detail: None,
                });
            }
        }
    }

    if !dry_run {
        let fp = selection_fingerprint(bundle);
        locks.set_bundle(
            config,
            name,
            LockedBundle {
                source: bundle.source.clone(),
                plugin: locked_plugin,
                path: locked_path,
                rev: bundle.rev.clone(),
                commit: acquired.commit.clone(),
                version: plugin.version.clone(),
                selection: fp.clone(),
                skills: next_skills_state.clone(),
                mcp: next_locked_mcps,
            },
        );
        state.bundles.insert(
            name.to_string(),
            BundleRecord {
                commit: acquired.commit.clone(),
                version: plugin.version.clone(),
                plugin_path: plugin.path.clone(),
                known_skills,
                known_mcps,
                skills: next_skills_state,
                mcps: next_mcps_state,
                selection: fp,
            },
        );
    }

    Ok(BundleCheckReport {
        name: name.to_string(),
        commit: acquired.commit,
        version: plugin.version.clone(),
        skipped_fetch: false,
        items: report_items,
        new_skills,
        new_mcps,
    })
}

/// Removes a bundle's unmodified unpacked skills and clears its lockfile and
/// state records without mutating `config.toml`.
pub fn remove_bundle(
    name: &str,
    config: &Config,
    locks: &mut LockfileSet,
    state: &mut State,
    env: &Env,
    force: bool,
) -> anyhow::Result<Vec<BundleItemReport>> {
    remove_bundle_inner(name, config, locks, state, env, false, force)
}

/// Plans (and removes when `!dry_run`) any bundles still present in `state` or
/// `locks` that are no longer declared in their owning config file.
///
/// Lockfile orphans are pruned strictly from the lockfile that no longer
/// declares them, so an active bundle of the same name in another scope's
/// lockfile is never touched.
pub fn prune_removed_bundles(
    config: &Config,
    locks: &mut LockfileSet,
    state: &mut State,
    env: &Env,
    dry_run: bool,
    force: bool,
) -> anyhow::Result<Vec<BundleCheckReport>> {
    let lock_orphans = locks.orphan_bundles(config);
    let mut reports = Vec::new();
    let mut handled_state_names: BTreeSet<String> = BTreeSet::new();

    for (lock_path, name) in lock_orphans {
        let is_active_elsewhere = config.bundles.contains_key(&name);
        let locked_entry = locks
            .files
            .get(&lock_path)
            .and_then(|lf| lf.bundles.get(&name))
            .cloned();
        let commit = locked_entry
            .as_ref()
            .map(|l| l.commit.clone())
            .unwrap_or_default();
        let version = locked_entry
            .as_ref()
            .map(|l| l.version.clone())
            .unwrap_or_default();

        if is_active_elsewhere {
            // Stale lockfile entry in a different lockfile while another scope
            // actively declares a bundle of the same name: clean ONLY the stale
            // lockfile entry without touching the active scope's unpacked skills
            // or state record.
            let mut items = Vec::new();
            if let Some(locked) = &locked_entry {
                for rel_path in locked.skills.keys() {
                    items.push(BundleItemReport {
                        kind: "skill",
                        name: rel_path.clone(),
                        action: BundleItemAction::Remove,
                        detail: Some(format!("stale lockfile entry in {}", lock_path.display())),
                    });
                }
                for mcp_name in locked.mcp.keys() {
                    items.push(BundleItemReport {
                        kind: "mcp",
                        name: mcp_name.clone(),
                        action: BundleItemAction::Remove,
                        detail: Some(format!("stale lockfile entry in {}", lock_path.display())),
                    });
                }
            }
            if !dry_run {
                locks.remove_bundle_at(&lock_path, &name);
            }
            reports.push(BundleCheckReport {
                name,
                commit,
                version,
                skipped_fetch: false,
                items,
                new_skills: Vec::new(),
                new_mcps: Vec::new(),
            });
        } else {
            handled_state_names.insert(name.clone());
            let items = remove_bundle_inner(&name, config, locks, state, env, dry_run, force)?;
            reports.push(BundleCheckReport {
                name,
                commit,
                version,
                skipped_fetch: false,
                items,
                new_skills: Vec::new(),
                new_mcps: Vec::new(),
            });
        }
    }

    let remaining_state_orphans: Vec<String> = state
        .bundles
        .keys()
        .filter(|name| {
            !config.bundles.contains_key(name.as_str())
                && !handled_state_names.contains(name.as_str())
        })
        .cloned()
        .collect();
    for name in remaining_state_orphans {
        let commit = state
            .bundles
            .get(&name)
            .map(|r| r.commit.clone())
            .unwrap_or_default();
        let version = state
            .bundles
            .get(&name)
            .map(|r| r.version.clone())
            .unwrap_or_default();
        let items = remove_bundle_inner(&name, config, locks, state, env, dry_run, force)?;
        reports.push(BundleCheckReport {
            name,
            commit,
            version,
            skipped_fetch: false,
            items,
            new_skills: Vec::new(),
            new_mcps: Vec::new(),
        });
    }

    Ok(reports)
}

fn remove_bundle_inner(
    name: &str,
    config: &Config,
    locks: &mut LockfileSet,
    state: &mut State,
    env: &Env,
    dry_run: bool,
    force: bool,
) -> anyhow::Result<Vec<BundleItemReport>> {
    let mut items = Vec::new();
    let scope_id = config.bundle_scope(name);
    let mut candidate_roots: Vec<PathBuf> = Vec::new();
    if let Some(s) = config.skills_for_scope(scope_id) {
        candidate_roots.push(expand_home(&s.source, &env.home));
    }
    for s in config.provenance.scope_skills.values() {
        let p = expand_home(&s.source, &env.home);
        if !candidate_roots.contains(&p) {
            candidate_roots.push(p);
        }
    }

    let skill_hashes: BTreeMap<String, BTreeMap<String, String>> = state
        .bundles
        .get(name)
        .map(|r| r.skills.clone())
        .or_else(|| locks.get_bundle(config, name).map(|l| l.skills.clone()))
        .unwrap_or_default();

    for (rel_path, prev_h) in &skill_hashes {
        let Some((root, dest)) = candidate_roots
            .iter()
            .map(|r| (r, r.join(rel_path)))
            .find(|(_, d)| d.exists())
        else {
            continue;
        };
        let cur_h = compute_dir_file_hashes(&dest)?;
        if !file_hashes_equal(&cur_h, prev_h) && !force {
            items.push(BundleItemReport {
                kind: "skill",
                name: rel_path.clone(),
                action: BundleItemAction::Modified,
                detail: Some("locally modified; detached and kept on disk".into()),
            });
        } else {
            if !dry_run {
                fs::remove_dir_all(&dest)?;
                prune_empty_parents(dest.parent(), root);
            }
            items.push(BundleItemReport {
                kind: "skill",
                name: rel_path.clone(),
                action: BundleItemAction::Remove,
                detail: None,
            });
        }
    }

    if let Some(locked) = locks.get_bundle(config, name).cloned() {
        for mcp_name in locked.mcp.keys() {
            items.push(BundleItemReport {
                kind: "mcp",
                name: mcp_name.clone(),
                action: BundleItemAction::Remove,
                detail: None,
            });
        }
    }

    if !dry_run {
        locks.remove_bundle(config, name);
        state.bundles.remove(name);
    }
    Ok(items)
}

fn detect_local_bundle_drift(
    prev: &BundleRecord,
    prev_lock: &LockedBundle,
    skills_root: Option<&Path>,
) -> (bool, bool) {
    let mut missing = false;
    let mut drift = false;

    if let Some(root) = skills_root {
        for (rel, expected_hashes) in &prev.skills {
            let dir = root.join(rel);
            if !dir.exists() {
                missing = true;
            } else if compute_dir_file_hashes(&dir)
                .ok()
                .is_none_or(|cur| !file_hashes_equal(&cur, expected_hashes))
            {
                drift = true;
            }
        }
    }

    if prev_lock
        .skills
        .values()
        .flat_map(BTreeMap::values)
        .any(|digest| !digest.starts_with("sha256:"))
    {
        drift = true;
    }

    for (mcp_name, expected_hash) in &prev.mcps {
        match prev_lock.mcp.get(mcp_name) {
            None => missing = true,
            Some(srv) => {
                if &hash_mcp_server(srv) != expected_hash {
                    drift = true;
                }
            }
        }
    }

    (missing, drift)
}

fn find_new_items(current: &[String], known: &[String], explicit_list: bool) -> Vec<String> {
    if !explicit_list {
        return Vec::new();
    }
    let known_set: BTreeSet<&str> = known.iter().map(String::as_str).collect();
    current
        .iter()
        .filter(|item| !known_set.contains(item.as_str()))
        .cloned()
        .collect()
}

fn select_bundle_skills(
    bundle_name: &str,
    bundle: &BundleConfig,
    plugin: &PluginInfo,
) -> anyhow::Result<Vec<BundleSkillItem>> {
    if bundle.skills.is_empty() {
        return Ok(Vec::new());
    }
    if bundle.selects_all_skills() {
        let ex: BTreeSet<&str> = bundle.exclude_skills.iter().map(String::as_str).collect();
        return Ok(plugin
            .skills
            .iter()
            .filter(|s| !ex.contains(s.name.as_str()))
            .cloned()
            .collect());
    }
    let mut out = Vec::new();
    for name in &bundle.skills {
        if let Some(item) = plugin.skills.iter().find(|s| &s.name == name) {
            out.push(item.clone());
        } else if let Some(skipped) = plugin
            .skipped
            .iter()
            .find(|s| s.kind == "skill" && &s.name == name)
        {
            return Err(anyhow::Error::new(Coded::new(
                Code::ConfigInvalid,
                format!(
                    "bundles.{bundle_name}.skills: skill '{name}' is not portable: {}",
                    skipped.reason
                ),
            )));
        } else {
            return Err(anyhow::Error::new(Coded::new(
                Code::ConfigInvalid,
                format!(
                    "bundles.{bundle_name}.skills: skill '{name}' not found in plugin '{}'",
                    plugin.name
                ),
            )));
        }
    }
    Ok(out)
}

fn select_bundle_mcps(
    bundle_name: &str,
    bundle: &BundleConfig,
    plugin: &PluginInfo,
) -> anyhow::Result<Vec<BundleMcpItem>> {
    if bundle.mcp.is_empty() {
        return Ok(Vec::new());
    }
    if bundle.selects_all_mcp() {
        let ex: BTreeSet<&str> = bundle.exclude_mcp.iter().map(String::as_str).collect();
        return Ok(plugin
            .mcps
            .iter()
            .filter(|m| !ex.contains(m.name.as_str()))
            .cloned()
            .collect());
    }
    let mut out = Vec::new();
    for name in &bundle.mcp {
        if let Some(item) = plugin.mcps.iter().find(|m| &m.name == name) {
            out.push(item.clone());
        } else if let Some(skipped) = plugin
            .skipped
            .iter()
            .find(|s| s.kind == "mcp" && &s.name == name)
        {
            return Err(anyhow::Error::new(Coded::new(
                Code::ConfigInvalid,
                format!(
                    "bundles.{bundle_name}.mcp: MCP server '{name}' is not portable: {}",
                    skipped.reason
                ),
            )));
        } else {
            return Err(anyhow::Error::new(Coded::new(
                Code::ConfigInvalid,
                format!(
                    "bundles.{bundle_name}.mcp: MCP server '{name}' not found in plugin '{}'",
                    plugin.name
                ),
            )));
        }
    }
    Ok(out)
}

// --- Source acquisition ---

struct AcquiredSource {
    _temp: Option<TempDirGuard>,
    scan_root: PathBuf,
    commit: String,
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn is_local_directory_source(source: &str, env: &Env) -> bool {
    let p = expand_home(source, &env.home);
    p.is_dir()
}

fn is_github_tree_url(source: &str) -> bool {
    source.starts_with("https://github.com/") && source.contains("/tree/")
}

fn remote_git_url(source: &str) -> String {
    if source.starts_with("https://") || source.starts_with("http://") || source.starts_with("git@")
    {
        source.to_string()
    } else if source.split('/').count() == 2 && !source.contains(':') {
        format!("https://github.com/{source}.git")
    } else {
        source.to_string()
    }
}

fn validate_git_ref(r: &str) -> anyhow::Result<()> {
    if r.starts_with('-') || r.chars().any(|c| c == '\0' || c.is_whitespace()) {
        return Err(anyhow::Error::new(Coded::new(
            Code::ConfigInvalid,
            format!("unsafe git ref '{r}'"),
        )));
    }
    Ok(())
}

fn acquire_source(
    source: &str,
    git_ref: Option<&str>,
    env: &Env,
) -> anyhow::Result<AcquiredSource> {
    if let Some(r) = git_ref
        && !r.is_empty()
    {
        validate_git_ref(r)?;
    }

    let local_path = expand_home(source, &env.home);
    if local_path.is_dir() {
        if git_ref.is_some_and(|r| !r.is_empty()) {
            return Err(anyhow::Error::new(Coded::new(
                Code::ConfigInvalid,
                "cannot specify --ref for a local directory source",
            )));
        }
        let canon = canonical_or_clean(&local_path);
        let commit = git_rev_parse_head(&canon).unwrap_or_default();
        return Ok(AcquiredSource {
            _temp: None,
            scan_root: canon,
            commit,
        });
    }

    let (clone_url, effective_ref, subdir) = parse_remote_source(source, git_ref)?;
    let temp_root = make_temp_dir("harsync-bundle")?;

    let mut clone = Command::new("git");
    clone.args([
        "-c",
        "core.hooksPath=/dev/null",
        "clone",
        "--depth",
        "1",
        &clone_url,
        temp_root.to_str().context("non-utf8 temp path")?,
    ]);
    let status = clone
        .status()
        .with_context(|| format!("running git clone for {clone_url}"))?;
    if !status.success() {
        return Err(anyhow::Error::new(Coded::new(
            Code::Other,
            format!("git clone failed for {clone_url}"),
        )));
    }

    if let Some(r) = effective_ref {
        validate_git_ref(&r)?;
        let fetch_ok = Command::new("git")
            .current_dir(&temp_root)
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "fetch",
                "--depth",
                "1",
                "origin",
                &r,
            ])
            .status()
            .is_ok_and(|s| s.success());
        if !fetch_ok {
            return Err(anyhow::Error::new(Coded::new(
                Code::Other,
                format!("git fetch failed for ref '{r}'"),
            )));
        }
        let co_ok = Command::new("git")
            .current_dir(&temp_root)
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "checkout",
                "--detach",
                "FETCH_HEAD",
            ])
            .status()
            .is_ok_and(|s| s.success());
        if !co_ok {
            return Err(anyhow::Error::new(Coded::new(
                Code::Other,
                format!("git checkout failed for ref '{r}'"),
            )));
        }
    }

    let commit = git_rev_parse_head(&temp_root).unwrap_or_default();
    let scan_root = match subdir {
        Some(sub) => {
            let joined = temp_root.join(sub);
            ensure_inside_root(&temp_root, &joined)?;
            joined
        }
        None => temp_root.clone(),
    };

    Ok(AcquiredSource {
        _temp: Some(TempDirGuard(temp_root)),
        scan_root,
        commit,
    })
}

fn parse_remote_source(
    source: &str,
    explicit_ref: Option<&str>,
) -> anyhow::Result<(String, Option<String>, Option<String>)> {
    if let Some(rest) = source.strip_prefix("https://github.com/")
        && let Some((repo_part, tree_rest)) = rest.split_once("/tree/")
    {
        let mut parts = tree_rest.splitn(2, '/');
        let tree_ref = parts.next().unwrap_or("").to_string();
        let subdir = parts.next().filter(|s| !s.is_empty()).map(str::to_string);
        let url = format!("https://github.com/{repo_part}.git");
        let chosen_ref = explicit_ref
            .filter(|r| !r.is_empty())
            .map(str::to_string)
            .or(Some(tree_ref));
        return Ok((url, chosen_ref, subdir));
    }

    Ok((
        remote_git_url(source),
        explicit_ref.filter(|r| !r.is_empty()).map(str::to_string),
        None,
    ))
}

fn git_rev_parse_head(dir: &Path) -> Option<String> {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!sha.is_empty()).then_some(sha)
}

fn git_ls_remote_head(url: &str) -> anyhow::Result<Option<String>> {
    let out = Command::new("git")
        .args(["-c", "core.hooksPath=/dev/null", "ls-remote", url, "HEAD"])
        .output()
        .with_context(|| format!("running git ls-remote {url}"))?;
    if !out.status.success() {
        return Ok(None);
    }
    let line = String::from_utf8_lossy(&out.stdout);
    Ok(line
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().next())
        .map(str::to_string))
}

fn make_temp_dir(prefix: &str) -> anyhow::Result<PathBuf> {
    let base = std::env::temp_dir();
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    for attempt in 0..64u32 {
        let candidate = base.join(format!("{prefix}-{pid}-{nanos}-{attempt}"));
        if fs::create_dir(&candidate).is_ok() {
            return Ok(candidate);
        }
    }
    anyhow::bail!("could not create temporary bundle directory")
}

// --- Agent Plugins spec discovery ---

#[derive(Deserialize)]
struct PluginManifest {
    #[serde(rename = "$schema")]
    schema: Option<String>,
    name: Option<String>,
    #[serde(default)]
    version: String,
    #[serde(default)]
    extensions: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
struct MarketplaceCatalog {
    #[serde(default)]
    plugins: Vec<MarketplaceEntry>,
}

#[derive(Deserialize)]
struct MarketplaceEntry {
    name: Option<String>,
    source: Option<Value>,
}

fn discover_plugins(root: &Path) -> anyhow::Result<(Vec<PluginInfo>, Vec<String>)> {
    let mut warnings = Vec::new();
    let mut by_name: BTreeMap<String, PluginInfo> = BTreeMap::new();

    // 1. Root plugin.json.
    let root_manifest = root.join("plugin.json");
    if root_manifest.exists() {
        let info = inspect_plugin_dir(root, root, ".")?;
        if info.problem.is_none() {
            return Ok((vec![info], warnings));
        }
        if let Some(p) = info.problem {
            warnings.push(format!("root plugin.json skipped: {p}"));
        }
    }

    // 2. Marketplace catalogs in priority order.
    for rel_catalog in MARKETPLACE_CATALOGS {
        let catalog_path = root.join(rel_catalog);
        let Ok(lmeta) = fs::symlink_metadata(&catalog_path) else {
            continue;
        };
        if !lmeta.file_type().is_file() {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&catalog_path) else {
            continue;
        };
        let Ok(catalog) = serde_json::from_str::<MarketplaceCatalog>(&raw) else {
            continue;
        };

        for entry in catalog.plugins {
            let fallback_name = entry.name.clone().unwrap_or_default();
            let Some(source_val) = entry.source.as_ref() else {
                continue;
            };
            match parse_catalog_source_path(source_val) {
                CatalogSource::Relative(rel_path) => {
                    let plugin_dir = root.join(&rel_path);
                    if ensure_inside_root(root, &plugin_dir).is_err() {
                        continue;
                    }
                    let mut info = inspect_plugin_dir(root, &plugin_dir, &rel_path)?;
                    if info.name.is_empty() {
                        info.name = fallback_name;
                    }
                    if !info.name.is_empty() {
                        insert_plugin_dedup(&mut by_name, info);
                    }
                }
                CatalogSource::External => {
                    if !fallback_name.is_empty() {
                        insert_plugin_dedup(
                            &mut by_name,
                            PluginInfo {
                                name: fallback_name,
                                version: String::new(),
                                path: String::new(),
                                skills: Vec::new(),
                                mcps: Vec::new(),
                                skipped: Vec::new(),
                                problem: Some(
                                    "uses an external source; pass its Git repository directly"
                                        .into(),
                                ),
                            },
                        );
                    }
                }
                CatalogSource::Invalid => {}
            }
        }
    }

    // 3. Fallback scan: plugins/*/plugin.json.
    let plugins_dir = root.join("plugins");
    if plugins_dir.is_dir()
        && let Ok(entries) = fs::read_dir(&plugins_dir)
    {
        let mut dirs: Vec<_> = entries.filter_map(Result::ok).collect();
        dirs.sort_by_key(|e| e.file_name());
        for entry in dirs {
            let sub = entry.path();
            let manifest = sub.join("plugin.json");
            if fs::symlink_metadata(&manifest).is_ok_and(|m| m.file_type().is_file()) {
                let rel = format!("plugins/{}", entry.file_name().to_string_lossy());
                if ensure_inside_root(root, &sub).is_ok() {
                    let info = inspect_plugin_dir(root, &sub, &rel)?;
                    if !info.name.is_empty() {
                        insert_plugin_dedup(&mut by_name, info);
                    }
                }
            }
        }
    }

    if by_name.is_empty() {
        return Err(anyhow::Error::new(Coded::new(
            Code::ConfigInvalid,
            "no Agent Plugins packages found in source",
        )));
    }

    Ok((by_name.into_values().collect(), warnings))
}

fn insert_plugin_dedup(map: &mut BTreeMap<String, PluginInfo>, candidate: PluginInfo) {
    match map.get(&candidate.name) {
        Some(existing) if existing.problem.is_none() => {}
        _ => {
            map.insert(candidate.name.clone(), candidate);
        }
    }
}

enum CatalogSource {
    Relative(String),
    External,
    Invalid,
}

fn parse_catalog_source_path(val: &Value) -> CatalogSource {
    if let Some(s) = val.as_str() {
        if s.starts_with("http://") || s.starts_with("https://") || s.starts_with("git@") {
            return CatalogSource::External;
        }
        return CatalogSource::Relative(s.trim_start_matches("./").to_string());
    }
    if let Some(obj) = val.as_object() {
        if obj.get("source").and_then(Value::as_str) == Some("local")
            && let Some(p) = obj.get("path").and_then(Value::as_str)
        {
            return CatalogSource::Relative(p.trim_start_matches("./").to_string());
        }
        if let Some(u) = obj.get("url").and_then(Value::as_str) {
            if let Some(rel) = u.strip_prefix("./") {
                return CatalogSource::Relative(rel.to_string());
            }
            return CatalogSource::External;
        }
    }
    CatalogSource::Invalid
}

fn inspect_plain_skills_dir(
    bundle_name: &str,
    root: &Path,
    rel_path: &str,
) -> anyhow::Result<PluginInfo> {
    let clean_rel = rel_path
        .trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .trim_end_matches('/')
        .to_string();
    let dir = if clean_rel.is_empty() || clean_rel == "." {
        root.to_path_buf()
    } else {
        root.join(&clean_rel)
    };
    if !dir.is_dir() {
        return Err(anyhow::Error::new(Coded::new(
            Code::ConfigInvalid,
            format!("bundles.{bundle_name}: skills directory '{rel_path}' not found in repository"),
        )));
    }
    ensure_inside_root(root, &dir)?;

    let mut skills = Vec::new();
    let mut skipped = Vec::new();

    // Direct single-skill directory (`path` itself contains SKILL.md).
    let direct_skill_md = dir.join("SKILL.md");
    if fs::symlink_metadata(&direct_skill_md).is_ok_and(|m| m.file_type().is_file()) {
        let sname = dir
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty())
            .ok_or_else(|| {
                Coded::new(
                    Code::ConfigInvalid,
                    format!(
                        "bundles.{bundle_name}: cannot infer skill name from path '{rel_path}'"
                    ),
                )
            })?
            .to_string();
        skills.push(BundleSkillItem {
            name: sname,
            description: parse_frontmatter_field(&direct_skill_md, "description"),
            source_dir: dir,
        });
    } else {
        let mut children: Vec<_> = fs::read_dir(&dir)
            .with_context(|| format!("reading {}", dir.display()))?
            .filter_map(Result::ok)
            .collect();
        children.sort_by_key(|e| e.file_name());
        for child in children {
            let sname = child.file_name().to_string_lossy().into_owned();
            if sname.starts_with('.') {
                continue;
            }
            let sdir = child.path();
            if ensure_inside_root(&dir, &sdir).is_err() || ensure_inside_root(root, &sdir).is_err()
            {
                skipped.push(SkippedItem {
                    kind: "skill".into(),
                    name: sname,
                    reason: "skill path escapes repository root".into(),
                });
                continue;
            }
            let skill_md = sdir.join("SKILL.md");
            if fs::symlink_metadata(&skill_md).is_ok_and(|m| m.file_type().is_file()) {
                skills.push(BundleSkillItem {
                    name: sname,
                    description: parse_frontmatter_field(&skill_md, "description"),
                    source_dir: sdir,
                });
            }
        }
    }

    Ok(PluginInfo {
        name: bundle_name.to_string(),
        version: String::new(),
        path: if clean_rel.is_empty() {
            ".".to_string()
        } else {
            clean_rel
        },
        skills,
        mcps: Vec::new(),
        skipped,
        problem: None,
    })
}

fn inspect_plugin_dir(root: &Path, dir: &Path, rel_path: &str) -> anyhow::Result<PluginInfo> {
    let manifest_path = dir.join("plugin.json");
    let lmeta = match fs::symlink_metadata(&manifest_path) {
        Ok(m) if m.file_type().is_file() => m,
        _ => {
            return Ok(PluginInfo {
                name: dir
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_string(),
                version: String::new(),
                path: rel_path.to_string(),
                skills: Vec::new(),
                mcps: Vec::new(),
                skipped: Vec::new(),
                problem: Some("no Agent Plugins root plugin.json manifest".into()),
            });
        }
    };
    let _ = lmeta;
    let raw = fs::read_to_string(&manifest_path)
        .with_context(|| format!("reading {}", manifest_path.display()))?;
    let manifest: PluginManifest = match serde_json::from_str(&raw) {
        Ok(m) => m,
        Err(err) => {
            return Ok(PluginInfo {
                name: String::new(),
                version: String::new(),
                path: rel_path.to_string(),
                skills: Vec::new(),
                mcps: Vec::new(),
                skipped: Vec::new(),
                problem: Some(format!("invalid plugin.json: {err}")),
            });
        }
    };

    let schema_ok = manifest
        .schema
        .as_deref()
        .is_some_and(is_agent_plugins_schema);
    if !schema_ok {
        return Ok(PluginInfo {
            name: manifest.name.unwrap_or_default(),
            version: manifest.version,
            path: rel_path.to_string(),
            skills: Vec::new(),
            mcps: Vec::new(),
            skipped: Vec::new(),
            problem: Some("plugin.json $schema does not match Agent Plugins 1.x spec".into()),
        });
    }

    let name = manifest.name.unwrap_or_default();
    if !is_valid_plugin_name(&name) {
        return Ok(PluginInfo {
            name,
            version: manifest.version,
            path: rel_path.to_string(),
            skills: Vec::new(),
            mcps: Vec::new(),
            skipped: Vec::new(),
            problem: Some("plugin.json has invalid name".into()),
        });
    }

    let mut skills = Vec::new();
    let mut mcps = Vec::new();
    let mut skipped = Vec::new();

    // Skills under `<plugin>/skills/<name>/SKILL.md`.
    let skills_dir = dir.join("skills");
    if skills_dir.is_dir()
        && let Ok(entries) = fs::read_dir(&skills_dir)
    {
        let mut children: Vec<_> = entries.filter_map(Result::ok).collect();
        children.sort_by_key(|e| e.file_name());
        for child in children {
            let sname = child.file_name().to_string_lossy().into_owned();
            if sname.starts_with('.') {
                continue;
            }
            let sdir = child.path();
            if ensure_inside_root(dir, &sdir).is_err() || ensure_inside_root(root, &sdir).is_err() {
                skipped.push(SkippedItem {
                    kind: "skill".into(),
                    name: sname,
                    reason: "skill path escapes plugin root".into(),
                });
                continue;
            }
            let skill_md = sdir.join("SKILL.md");
            if fs::symlink_metadata(&skill_md).is_ok_and(|m| m.file_type().is_file()) {
                skills.push(BundleSkillItem {
                    name: sname,
                    description: parse_frontmatter_field(&skill_md, "description"),
                    source_dir: sdir,
                });
            }
        }
    }

    // Root `mcp.json` ONLY (explicitly ignore vendor `.mcp.json`).
    let mcp_path = dir.join("mcp.json");
    if fs::symlink_metadata(&mcp_path).is_ok_and(|m| m.file_type().is_file()) {
        parse_plugin_mcp_json(&mcp_path, &mut mcps, &mut skipped)?;
    }

    // Record non-portable extensions and code-bearing directories.
    for ext_name in manifest.extensions.keys() {
        skipped.push(SkippedItem {
            kind: "extension".into(),
            name: ext_name.clone(),
            reason: "vendor extension is not portable".into(),
        });
    }
    for &skip_dir in SKIPPED_PLUGIN_DIRS {
        if dir.join(skip_dir).is_dir() {
            skipped.push(SkippedItem {
                kind: skip_dir.into(),
                name: skip_dir.into(),
                reason: "non-portable plugin component".into(),
            });
        }
    }

    Ok(PluginInfo {
        name,
        version: manifest.version,
        path: rel_path.to_string(),
        skills,
        mcps,
        skipped,
        problem: None,
    })
}

fn parse_plugin_mcp_json(
    path: &Path,
    out: &mut Vec<BundleMcpItem>,
    skipped: &mut Vec<SkippedItem>,
) -> anyhow::Result<()> {
    let raw = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let val: Value =
        serde_json::from_str(&raw).with_context(|| format!("parsing {}", path.display()))?;
    let Some(servers) = val.get("mcpServers").and_then(Value::as_object) else {
        return Ok(());
    };

    let mut names: Vec<&String> = servers.keys().collect();
    names.sort();

    for name in names {
        let entry = &servers[name];
        let raw_entry = serde_json::to_string(entry).unwrap_or_default();
        if raw_entry.contains("${PLUGIN_ROOT}") || raw_entry.contains("${PLUGIN_DATA}") {
            skipped.push(SkippedItem {
                kind: "mcp".into(),
                name: name.clone(),
                reason: "references non-portable ${PLUGIN_ROOT} or ${PLUGIN_DATA}".into(),
            });
            continue;
        }
        let Some(obj) = entry.as_object() else {
            skipped.push(SkippedItem {
                kind: "mcp".into(),
                name: name.clone(),
                reason: "server definition must be a JSON object".into(),
            });
            continue;
        };

        let raw_type = obj.get("type").and_then(Value::as_str);
        let transport = match raw_type {
            None | Some("stdio") if obj.contains_key("command") => McpTransport::Stdio,
            Some("http") | Some("streamable-http") if obj.contains_key("url") => {
                McpTransport::StreamableHttp
            }
            None if obj.contains_key("url") => McpTransport::StreamableHttp,
            Some("sse") => {
                skipped.push(SkippedItem {
                    kind: "mcp".into(),
                    name: name.clone(),
                    reason: "legacy sse transport is not portable".into(),
                });
                continue;
            }
            other => {
                skipped.push(SkippedItem {
                    kind: "mcp".into(),
                    name: name.clone(),
                    reason: format!("unsupported transport {other:?}"),
                });
                continue;
            }
        };

        let command = obj
            .get("command")
            .and_then(Value::as_str)
            .map(str::to_string);
        if let Some(cmd) = command.as_deref()
            && (cmd.starts_with("./") || cmd.starts_with("../"))
        {
            skipped.push(SkippedItem {
                kind: "mcp".into(),
                name: name.clone(),
                reason: "relative command path is not portable".into(),
            });
            continue;
        }

        let args: Vec<String> = obj
            .get("args")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();

        let env = parse_plugin_kv_map(obj.get("env"));
        let mut headers = parse_plugin_kv_map(obj.get("headers"));
        let mut bearer_token_env = None;

        // Promote `headers.Authorization: "Bearer ${VAR}"` -> `bearer_token_env`.
        if let Some(EnvValue::Literal(auth)) = headers.get("Authorization").cloned()
            && let Some(rest) = auth.strip_prefix("Bearer ")
            && let Some(var) = extract_plugin_env_var(rest)
        {
            bearer_token_env = Some(var);
            headers.remove("Authorization");
        }

        let url = obj.get("url").and_then(Value::as_str).map(str::to_string);

        out.push(BundleMcpItem {
            name: name.clone(),
            server: McpServerConfig {
                transport: Some(transport),
                command,
                args,
                pass_env: Vec::new(),
                env,
                url,
                headers,
                bearer_token_env,
                targets: None,
                exclude_targets: Vec::new(),
                options: BTreeMap::new(),
            },
        });
    }

    Ok(())
}

fn parse_plugin_kv_map(val: Option<&Value>) -> BTreeMap<String, EnvValue> {
    let mut map = BTreeMap::new();
    let Some(obj) = val.and_then(Value::as_object) else {
        return map;
    };
    for (k, v) in obj {
        if let Some(s) = v.as_str() {
            if let Some(var) = extract_plugin_env_var(s) {
                map.insert(k.clone(), EnvValue::FromEnv { from_env: var });
            } else {
                map.insert(k.clone(), EnvValue::Literal(s.to_string()));
            }
        }
    }
    map
}

fn extract_plugin_env_var(raw: &str) -> Option<String> {
    let inner = raw
        .strip_prefix("${env:")
        .and_then(|r| r.strip_suffix('}'))
        .or_else(|| raw.strip_prefix("${").and_then(|r| r.strip_suffix('}')))?;
    let valid = !inner.is_empty() && inner.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    valid.then(|| inner.to_string())
}

fn is_agent_plugins_schema(schema: &str) -> bool {
    schema.starts_with("https://agent-plugins.org/schemas/1.")
        && schema.ends_with("/plugin.schema.json")
}

fn is_valid_plugin_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn ensure_inside_root(root: &Path, candidate: &Path) -> anyhow::Result<()> {
    let canon_root = canonical_or_clean(root);
    let canon_cand = canonical_or_clean(candidate);
    if canon_cand == canon_root || canon_cand.starts_with(&canon_root) {
        return Ok(());
    }
    Err(anyhow::Error::new(Coded::new(
        Code::Conflict,
        format!(
            "path {} escapes root {}",
            candidate.display(),
            root.display()
        ),
    )))
}

/// Safely copies a skill directory while rejecting symlinks that escape the
/// skill root, `.git` directories, and special files.
fn copy_skill_dir(src_root: &Path, dest_root: &Path) -> anyhow::Result<()> {
    ensure_inside_root(src_root, src_root)?;
    copy_dir_recursive(src_root, src_root, dest_root)
}

fn copy_dir_recursive(root: &Path, cur_src: &Path, cur_dest: &Path) -> anyhow::Result<()> {
    fs::create_dir_all(cur_dest).with_context(|| format!("creating {}", cur_dest.display()))?;
    for entry in fs::read_dir(cur_src).with_context(|| format!("reading {}", cur_src.display()))? {
        let entry = entry?;
        let name = entry.file_name();
        if name == ".git" {
            continue;
        }
        let src_path = entry.path();
        let dest_path = cur_dest.join(&name);
        let lmeta = fs::symlink_metadata(&src_path)?;
        if lmeta.file_type().is_symlink() {
            ensure_inside_root(root, &src_path)?;
            let target_meta = fs::metadata(&src_path)?;
            if target_meta.is_file() {
                fs::copy(&src_path, &dest_path)?;
            } else if target_meta.is_dir() {
                copy_dir_recursive(root, &src_path, &dest_path)?;
            }
        } else if lmeta.file_type().is_dir() {
            copy_dir_recursive(root, &src_path, &dest_path)?;
        } else if lmeta.file_type().is_file() {
            fs::copy(&src_path, &dest_path)?;
        }
    }
    Ok(())
}

/// Computes deterministic per-file SHA-256 hashes inside a skill directory.
pub fn compute_dir_file_hashes(root: &Path) -> anyhow::Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    collect_hashes(root, root, &mut out)?;
    Ok(out)
}

fn collect_hashes(
    root: &Path,
    cur: &Path,
    out: &mut BTreeMap<String, String>,
) -> anyhow::Result<()> {
    let mut entries: Vec<_> = fs::read_dir(cur)?.filter_map(Result::ok).collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        if entry.file_name() == ".git" {
            continue;
        }
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_dir() {
            collect_hashes(root, &path, out)?;
        } else if meta.file_type().is_file() {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            let bytes = fs::read(&path)?;
            out.insert(rel, format!("sha256:{}", sha256_hex(&bytes)));
        }
    }
    Ok(())
}

/// Compares two per-file hash maps while ignoring an optional `sha256:` prefix
/// so legacy unprefixed records compare equal to prefixed `sha256:` digests.
fn file_hashes_equal(a: &BTreeMap<String, String>, b: &BTreeMap<String, String>) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().all(|(k, va)| {
        b.get(k).is_some_and(|vb| {
            va.strip_prefix("sha256:").unwrap_or(va) == vb.strip_prefix("sha256:").unwrap_or(vb)
        })
    })
}

fn prune_empty_parents(mut dir: Option<&Path>, stop_at: &Path) {
    let stop = lexical_clean(stop_at);
    while let Some(d) = dir {
        let clean = lexical_clean(d);
        if clean == stop || !clean.starts_with(&stop) {
            break;
        }
        if fs::remove_dir(&clean).is_err() {
            break;
        }
        dir = d.parent();
    }
}

fn parse_frontmatter_field(skill_md: &Path, key: &str) -> Option<String> {
    let content = fs::read_to_string(skill_md).ok()?;
    let mut lines = content.lines();
    if lines.next()?.trim() != "---" {
        return None;
    }
    let prefix = format!("{key}:");
    for line in lines {
        let trimmed = line.trim();
        if trimmed == "---" {
            break;
        }
        if let Some(rest) = trimmed.strip_prefix(&prefix) {
            let value = rest.trim().trim_matches('"').trim_matches('\'');
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_plugin_repo(root: &Path) {
        // Marketplace catalog pointing to starter and vendor-only.
        fs::create_dir_all(root.join(".claude-plugin")).unwrap();
        fs::write(
            root.join(".claude-plugin/marketplace.json"),
            r#"{
  "plugins": [
    {"name": "starter", "source": "./plugins/starter"},
    {"name": "vendor-only", "source": "./plugins/vendor-only"}
  ]
}"#,
        )
        .unwrap();

        // Valid Agent Plugins spec package.
        let p = root.join("plugins/starter");
        fs::create_dir_all(p.join("skills/code-review")).unwrap();
        fs::create_dir_all(p.join("skills/release-notes")).unwrap();
        fs::write(
            p.join("plugin.json"),
            r#"{
  "$schema": "https://agent-plugins.org/schemas/1.0/plugin.schema.json",
  "name": "starter",
  "version": "1.4.0"
}"#,
        )
        .unwrap();
        fs::write(
            p.join("skills/code-review/SKILL.md"),
            "---\nname: code-review\ndescription: Review\n---\n# Review\n",
        )
        .unwrap();
        fs::write(
            p.join("skills/release-notes/SKILL.md"),
            "---\nname: release-notes\ndescription: Notes\n---\n# Notes\n",
        )
        .unwrap();
        fs::write(
            p.join("mcp.json"),
            r#"{
  "mcpServers": {
    "docs": {
      "type": "stdio",
      "command": "npx",
      "args": ["-y", "@example/docs-mcp@1.0.0"]
    },
    "unportable": {
      "type": "stdio",
      "command": "${PLUGIN_ROOT}/bin/server"
    }
  }
}"#,
        )
        .unwrap();
        // Vendor .mcp.json must be ignored!
        fs::write(
            p.join(".mcp.json"),
            r#"{"mcpServers": {"vendor-only-mcp": {"command": "nope"}}}"#,
        )
        .unwrap();

        // Vendor-only plugin without root plugin.json.
        let v = root.join("plugins/vendor-only/.claude-plugin");
        fs::create_dir_all(&v).unwrap();
        fs::write(v.join("plugin.json"), r#"{"name": "vendor-only"}"#).unwrap();
    }

    #[test]
    fn discover_agent_plugins_spec_only_and_ignores_content_outside_plugins() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        make_plugin_repo(&repo);

        // Unrelated symlink escaping repo root must NOT fail discovery.
        #[cfg(unix)]
        {
            let outside = tmp.path().join("outside-docs");
            fs::create_dir_all(&outside).unwrap();
            std::os::unix::fs::symlink(&outside, repo.join("docs-link")).unwrap();
        }

        let disc =
            discover_source(repo.to_str().unwrap(), None, &Env::isolated(tmp.path())).unwrap();
        let starter = disc.plugins.iter().find(|p| p.name == "starter").unwrap();
        assert!(starter.problem.is_none());
        assert_eq!(starter.skills.len(), 2);
        assert_eq!(starter.mcps.len(), 1);
        assert_eq!(starter.mcps[0].name, "docs");
        assert!(
            starter
                .skipped
                .iter()
                .any(|s| s.kind == "mcp" && s.name == "unportable")
        );

        let vendor = disc
            .plugins
            .iter()
            .find(|p| p.name == "vendor-only")
            .unwrap();
        assert!(vendor.problem.is_some());
    }

    #[test]
    fn can_skip_fetch_requires_unchanged_selection_fingerprint() {
        let cfg = Config::parse(
            r#"
[bundles.starter]
source = "https://github.com/example/agent-plugins.git"
plugin = "starter"
skills = ["code-review"]
"#,
        )
        .unwrap();
        let bundle = &cfg.bundles["starter"];
        let prev = BundleRecord {
            commit: "abc123".into(),
            version: "1.4.0".into(),
            plugin_path: "plugins/starter".into(),
            known_skills: vec!["code-review".into()],
            known_mcps: vec![],
            skills: BTreeMap::new(),
            mcps: BTreeMap::new(),
            selection: selection_fingerprint(bundle),
        };

        assert!(can_skip_fetch(
            bundle,
            &prev,
            Some("abc123"),
            false,
            false,
            None,
            false
        ));

        // Adding a skill to skills invalidates the fast path.
        let mut edited = bundle.clone();
        edited.skills = vec!["code-review".into(), "release-notes".into()];
        assert!(!can_skip_fetch(
            &edited,
            &prev,
            Some("abc123"),
            false,
            false,
            None,
            false
        ));

        // Empty selection fingerprint also forces a full check.
        let mut legacy = prev.clone();
        legacy.selection.clear();
        assert!(!can_skip_fetch(
            bundle,
            &legacy,
            Some("abc123"),
            false,
            false,
            None,
            false
        ));
    }

    #[test]
    fn bundle_locks_mcp_definitions_without_mutating_config_and_rejects_user_collision() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join(".agents/skills")).unwrap();
        make_plugin_repo(&repo);

        let repo_str = repo.to_string_lossy().replace('\\', "/");
        let cfg = Config::parse(&format!(
            r#"
[skills]
source = "~/.agents/skills"

[harnesses]
claude = true
pi = true

[bundles.starter]
source = "{repo_str}"
plugin = "starter"
skills = ["code-review"]
mcp = ["docs"]
targets = ["claude"]
"#
        ))
        .unwrap();
        let env = Env::isolated(&home);
        let mut locks = LockfileSet::default();
        let mut state = State::default();

        // First unpack installs code-review and locks docs into LockfileSet (never touching cfg.mcp).
        let bundle = cfg.bundles["starter"].clone();
        let r1 = sync_bundle(
            "starter", &bundle, &cfg, &mut locks, &mut state, &env, false, false,
        )
        .unwrap();
        assert!(
            r1.items
                .iter()
                .all(|i| i.action == BundleItemAction::Install)
        );
        assert!(cfg.mcp.is_empty());
        assert!(
            locks
                .get_bundle(&cfg, "starter")
                .unwrap()
                .mcp
                .contains_key("docs")
        );

        // Second run sees both items UpToDate.
        let r2 = sync_bundle(
            "starter", &bundle, &cfg, &mut locks, &mut state, &env, false, false,
        )
        .unwrap();
        assert!(
            r2.items
                .iter()
                .all(|i| i.action == BundleItemAction::UpToDate)
        );

        // User declaring [mcp.docs] collides cleanly with bundle MCP.
        let mut colliding = cfg.clone();
        colliding.mcp.insert(
            "docs".into(),
            McpServerConfig {
                command: Some("npx".into()),
                ..Default::default()
            },
        );
        let err = sync_bundle(
            "starter", &bundle, &colliding, &mut locks, &mut state, &env, true, false,
        )
        .unwrap_err();
        assert_eq!(crate::classify(&err).0, Code::ConfigInvalid);
    }

    #[test]
    fn wildcard_skills_auto_installs_new_upstream_skills_and_rejects_unportable_mcp() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join(".agents/skills")).unwrap();
        make_plugin_repo(&repo);

        let repo_str = repo.to_string_lossy().replace('\\', "/");
        let cfg = Config::parse(&format!(
            r#"
[skills]
source = "~/.agents/skills"

[harnesses]
claude = true

[bundles.starter]
source = "{repo_str}"
plugin = "starter"
skills = ["*"]
"#
        ))
        .unwrap();
        let env = Env::isolated(&home);
        let mut locks = LockfileSet::default();
        let mut state = State::default();

        let b = cfg.bundles["starter"].clone();
        sync_bundle(
            "starter", &b, &cfg, &mut locks, &mut state, &env, false, false,
        )
        .unwrap();
        assert!(home.join(".agents/skills/code-review/SKILL.md").is_file());
        assert!(home.join(".agents/skills/release-notes/SKILL.md").is_file());

        // Upstream adds a 3rd skill -> skills = ["*"] auto-installs it!
        fs::create_dir_all(repo.join("plugins/starter/skills/changelog")).unwrap();
        fs::write(
            repo.join("plugins/starter/skills/changelog/SKILL.md"),
            "---\nname: changelog\n---\n",
        )
        .unwrap();
        sync_bundle(
            "starter", &b, &cfg, &mut locks, &mut state, &env, false, false,
        )
        .unwrap();
        assert!(home.join(".agents/skills/changelog/SKILL.md").is_file());

        // Explicitly including unportable `${PLUGIN_ROOT}` MCP server fails cleanly.
        let mut bad_bundle = b;
        bad_bundle.mcp = vec!["unportable".into()];
        bad_bundle.targets = Some(vec!["claude".into()]);
        assert!(
            sync_bundle(
                "starter",
                &bad_bundle,
                &cfg,
                &mut locks,
                &mut state,
                &env,
                true,
                false
            )
            .is_err()
        );
    }

    #[test]
    fn dir_file_hashes_use_sha256_prefix_and_compare_equal_to_legacy_unprefixed() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("skill");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("troubleshooting-credentials.md"), "example doc").unwrap();

        let hashes = compute_dir_file_hashes(&dir).unwrap();
        let digest = &hashes["troubleshooting-credentials.md"];
        assert!(
            digest.starts_with("sha256:"),
            "expected sha256: prefix, got {digest}"
        );

        let mut legacy = BTreeMap::new();
        legacy.insert(
            "troubleshooting-credentials.md".to_string(),
            digest.strip_prefix("sha256:").unwrap().to_string(),
        );
        assert!(file_hashes_equal(&hashes, &legacy));
    }

    #[test]
    fn plain_skills_directory_bundle_unpacks_locks_and_removes_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("skills-repo");
        fs::create_dir_all(repo.join("skills/specialized/cost-estimator")).unwrap();
        fs::write(
            repo.join("skills/specialized/cost-estimator/SKILL.md"),
            "---\nname: cost-estimator\ndescription: Estimate cloud costs\n---\n",
        )
        .unwrap();
        fs::create_dir_all(repo.join("skills/specialized/other-skill")).unwrap();
        fs::write(
            repo.join("skills/specialized/other-skill/SKILL.md"),
            "---\nname: other-skill\ndescription: Other\n---\n",
        )
        .unwrap();

        let cfg_path = home.join(".config/harsync/config.toml");
        fs::create_dir_all(cfg_path.parent().unwrap()).unwrap();
        fs::write(
            &cfg_path,
            format!(
                r#"
[skills]
source = "~/.agents/skills"

[harnesses]
claude = true

[bundles.pricing]
source = {:?}
path = "skills/specialized"
skills = ["cost-estimator"]
"#,
                repo.display().to_string()
            ),
        )
        .unwrap();

        let env = Env::isolated(&home);
        let (cfg, _) = Config::load(&cfg_path).unwrap();
        let mut locks = LockfileSet::load_for_config(&cfg).unwrap();
        let mut state = State::default();

        let report = sync_bundle(
            "pricing",
            &cfg.bundles["pricing"],
            &cfg,
            &mut locks,
            &mut state,
            &env,
            false,
            false,
        )
        .unwrap();
        assert_eq!(report.items.len(), 1);
        assert_eq!(report.items[0].name, "cost-estimator");
        assert!(
            home.join(".agents/skills/cost-estimator/SKILL.md")
                .is_file()
        );
        assert!(!home.join(".agents/skills/other-skill").exists());

        let locked = locks.get_bundle(&cfg, "pricing").unwrap();
        assert!(locked.plugin.is_empty());
        assert_eq!(locked.path.as_deref(), Some("skills/specialized"));
        assert!(
            locked.skills["cost-estimator"]["SKILL.md"].starts_with("sha256:"),
            "expected sha256: prefix in lockfile"
        );

        // Save lockfile and verify round-trip omits empty plugin/version keys.
        locks.save_all().unwrap();
        let lock_raw = fs::read_to_string(home.join(".config/harsync/harsync.lock")).unwrap();
        assert!(lock_raw.contains("path = \"skills/specialized\""));
        assert!(!lock_raw.contains("plugin ="));

        let removed = remove_bundle("pricing", &cfg, &mut locks, &mut state, &env, false).unwrap();
        assert_eq!(removed.len(), 1);
        assert!(!home.join(".agents/skills/cost-estimator").exists());
    }
}
