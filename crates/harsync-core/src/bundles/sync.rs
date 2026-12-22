//! Planning and applying bundle updates, removals and leftovers.
//!
//! An update plans every requested bundle before it writes anything, so a
//! conflict or a broken declaration in one leaves all of them untouched.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::source::{AcquiredSource, BundleSource};
use super::tree::{
    FileHashes, SkillTree, compute_dir_file_hashes, exists, file_hashes_equal, remove_installed,
};
use super::{
    BundleCheckReport, BundleItemAction, BundleItemReport, PluginInfo, describe_mcp_config_diff,
    discover_plugins, hash_mcp_server, inspect_plain_skills_dir, select_bundle_mcps,
    select_bundle_skills, selection_fingerprint,
};
use crate::config::{BundleConfig, Config, McpServerConfig};
use crate::lockfile::{LockedBundle, LockfileSet, resolve_effective_mcp_servers};
use crate::paths::{Env, expand_home, lexical_clean, same_path};
use crate::state::{BundleRecord, State};
use crate::{Code, Coded};

/// What an update of one bundle will do.
struct BundlePlan {
    report: BundleCheckReport,
    /// `None` when the bundle is already up to date.
    change: Option<BundleChange>,
}

struct BundleChange {
    /// Where every selected skill goes, changed or not.
    destinations: Vec<PathBuf>,
    installs: Vec<(PathBuf, SkillTree)>,
    /// Skill directory and the skills root above it.
    removals: Vec<(PathBuf, PathBuf)>,
    locked: LockedBundle,
    record: BundleRecord,
    /// Keeps the checkout that `installs` copies from.
    _source: AcquiredSource,
}

/// Plans, and unless `dry_run` applies, updates for the declared bundles in
/// `names`, or for all of them when it is empty.
///
/// Skills are unpacked under `[skills].source`; resolved MCP definitions and
/// skill digests go to `locks`. `locks` and `state` change in memory only, and
/// only for bundles that were fully applied, so the caller should save both even
/// when this returns an error.
pub fn update_bundles(
    names: &[String],
    config: &Config,
    locks: &mut LockfileSet,
    state: &mut State,
    env: &Env,
    dry_run: bool,
    force: bool,
) -> anyhow::Result<Vec<BundleCheckReport>> {
    if let Some(unknown) = names.iter().find(|n| !config.bundles.contains_key(*n)) {
        return Err(anyhow::Error::new(
            Coded::new(Code::ConfigInvalid, format!("unknown bundle '{unknown}'"))
                .with("bundle", unknown.as_str()),
        ));
    }

    let mut plans = Vec::new();
    for (name, bundle) in &config.bundles {
        if names.is_empty() || names.contains(name) {
            plans.push(plan_bundle(name, bundle, config, locks, state, env, force)?);
        }
    }
    check_shared_destinations(&plans, config, state, env)?;

    // An MCP server supplied twice would block every later `harsync apply`.
    let mut candidate = locks.clone();
    for plan in &plans {
        if let Some(change) = &plan.change {
            candidate.set_bundle(config, &plan.report.name, change.locked.clone());
        }
    }
    resolve_effective_mcp_servers(config, &candidate)?;

    let mut reports = Vec::new();
    for BundlePlan { report, change } in plans {
        if let Some(change) = change
            && !dry_run
        {
            for (dest, tree) in &change.installs {
                tree.install(dest)?;
            }
            for (dest, root) in &change.removals {
                remove_installed(dest, root)?;
            }
            locks.set_bundle(config, &report.name, change.locked);
            state.bundles.insert(report.name.clone(), change.record);
        }
        reports.push(report);
    }
    Ok(reports)
}

fn plan_bundle(
    name: &str,
    bundle: &BundleConfig,
    config: &Config,
    locks: &LockfileSet,
    state: &State,
    env: &Env,
    force: bool,
) -> anyhow::Result<BundlePlan> {
    let root = skills_root(config, name, env);
    let prev = state.bundles.get(name);
    let prev_lock = locks.get_bundle(config, name);
    let source = BundleSource::parse(&bundle.source, bundle.rev.as_deref(), env)?;

    if let (Some(prev), Some(prev_lock)) = (prev, prev_lock)
        && prev.selection == selection_fingerprint(bundle)
        && !prev.commit.is_empty()
        && is_intact(prev, prev_lock, root.as_deref())
        && source.upstream_commit().as_ref() == Some(&prev.commit)
    {
        return Ok(BundlePlan {
            report: BundleCheckReport {
                name: name.to_string(),
                commit: prev.commit.clone(),
                version: prev.version.clone(),
                skipped_fetch: true,
                items: Vec::new(),
                new_skills: Vec::new(),
                new_mcps: Vec::new(),
            },
            change: None,
        });
    }

    let acquired = source.acquire()?;
    let plugin = find_plugin(name, bundle, &acquired.scan_root)?;
    let selected_skills = select_bundle_skills(name, bundle, &plugin)?;
    let selected_mcps = select_bundle_mcps(name, bundle, &plugin)?;

    // The lockfile vouches for skills on a machine that has no state yet.
    let mut owned: BTreeMap<&String, &FileHashes> = BTreeMap::new();
    owned.extend(prev_lock.iter().flat_map(|l| &l.skills));
    owned.extend(prev.iter().flat_map(|p| &p.skills));

    let mut items = Vec::new();
    let mut destinations = Vec::new();
    let mut installs = Vec::new();
    let mut removals = Vec::new();
    let mut skills: BTreeMap<String, FileHashes> = BTreeMap::new();

    if !selected_skills.is_empty() && root.is_none() {
        return Err(anyhow::Error::new(Coded::new(
            Code::ConfigInvalid,
            format!(
                "bundles.{name}: bundle selects skills, but [skills].source is not configured for this scope"
            ),
        )));
    }
    if let Some(root) = &root {
        for skill in &selected_skills {
            let rel = match &bundle.into {
                Some(into) => join_relative(into, &skill.name),
                None => skill.name.clone(),
            };
            let dest = root.join(&rel);
            if exists(&dest) && same_path(&dest, &skill.source_dir) {
                return Err(anyhow::Error::new(
                    Coded::new(
                        Code::ConfigInvalid,
                        format!(
                            "bundles.{name}: skill '{rel}' would be installed onto its own source {}",
                            dest.display()
                        ),
                    )
                    .with("bundle", name),
                ));
            }
            let tree = SkillTree::read(&skill.source_dir)?;
            let on_disk = exists(&dest)
                .then(|| compute_dir_file_hashes(&dest))
                .transpose()?;

            let (action, detail) = match (&on_disk, owned.get(&rel)) {
                (None, _) => (BundleItemAction::Install, None),
                (Some(current), _) if file_hashes_equal(current, &tree.hashes) => {
                    (BundleItemAction::UpToDate, None)
                }
                (Some(_), _) if force => (BundleItemAction::Update, None),
                (Some(current), Some(recorded)) if file_hashes_equal(current, recorded) => {
                    (BundleItemAction::Update, None)
                }
                (Some(_), Some(_)) => (
                    BundleItemAction::Modified,
                    Some("locally modified; pass --force to overwrite".to_string()),
                ),
                (Some(_), None) => {
                    return Err(anyhow::Error::new(
                        Coded::new(
                            Code::Conflict,
                            format!(
                                "bundles.{name}: {} already exists and was not installed by this bundle; move it, exclude the skill, or pass --force to replace it",
                                dest.display()
                            ),
                        )
                        .with("bundle", name)
                        .with("path", dest.display().to_string()),
                    ));
                }
            };
            let recorded = match (action, owned.get(&rel)) {
                (BundleItemAction::Modified, Some(recorded)) => (*recorded).clone(),
                _ => tree.hashes.clone(),
            };
            skills.insert(rel.clone(), recorded);
            destinations.push(dest.clone());
            if matches!(action, BundleItemAction::Install | BundleItemAction::Update) {
                installs.push((dest, tree));
            }
            items.push(skill_item(&rel, action, detail));
        }

        // Skills that were deselected or removed upstream.
        for (rel, recorded) in owned {
            let dest = root.join(rel);
            if skills.contains_key(rel) || !exists(&dest) {
                continue;
            }
            if force || file_hashes_equal(&compute_dir_file_hashes(&dest)?, recorded) {
                items.push(skill_item(rel, BundleItemAction::Remove, None));
                removals.push((dest, root.clone()));
            } else {
                items.push(skill_item(
                    rel,
                    BundleItemAction::Modified,
                    Some("deselected but locally modified; kept on disk".into()),
                ));
                skills.insert(rel.clone(), recorded.clone());
            }
        }
    }

    let old_mcps = prev_lock.map(|l| &l.mcp);
    let mut mcp: BTreeMap<String, McpServerConfig> = BTreeMap::new();
    for item in selected_mcps {
        let old = old_mcps.and_then(|m| m.get(&item.name));
        let (action, detail) = match old {
            None => (BundleItemAction::Install, None),
            Some(old) if hash_mcp_server(old) == hash_mcp_server(&item.server) => {
                (BundleItemAction::UpToDate, None)
            }
            Some(old) => (
                BundleItemAction::Update,
                Some(describe_mcp_config_diff(old, &item.server)),
            ),
        };
        items.push(mcp_item(&item.name, action, detail));
        mcp.insert(item.name, item.server);
    }
    for old_name in old_mcps.into_iter().flat_map(BTreeMap::keys) {
        if !mcp.contains_key(old_name) {
            items.push(mcp_item(old_name, BundleItemAction::Remove, None));
        }
    }

    let known_skills: Vec<String> = plugin.skills.iter().map(|s| s.name.clone()).collect();
    let known_mcps: Vec<String> = plugin.mcps.iter().map(|m| m.name.clone()).collect();
    let (new_skills, new_mcps) = match prev {
        Some(prev) => (
            unseen(&known_skills, &prev.known_skills, &bundle.skills),
            unseen(&known_mcps, &prev.known_mcps, &bundle.mcp),
        ),
        None => (Vec::new(), Vec::new()),
    };

    let selection = selection_fingerprint(bundle);
    let is_plain = bundle.path.is_some();
    Ok(BundlePlan {
        report: BundleCheckReport {
            name: name.to_string(),
            commit: acquired.commit.clone(),
            version: plugin.version.clone(),
            skipped_fetch: false,
            items,
            new_skills,
            new_mcps,
        },
        change: Some(BundleChange {
            destinations,
            installs,
            removals,
            locked: LockedBundle {
                source: bundle.source.clone(),
                plugin: if is_plain {
                    String::new()
                } else {
                    plugin.name.clone()
                },
                path: is_plain.then(|| plugin.path.clone()),
                rev: bundle.rev.clone(),
                commit: acquired.commit.clone(),
                version: plugin.version.clone(),
                selection: selection.clone(),
                skills: skills.clone(),
                mcp: mcp.clone(),
            },
            record: BundleRecord {
                commit: acquired.commit.clone(),
                version: plugin.version.clone(),
                plugin_path: plugin.path.clone(),
                known_skills,
                known_mcps,
                skills,
                mcps: mcp
                    .iter()
                    .map(|(name, server)| (name.clone(), hash_mcp_server(server)))
                    .collect(),
                selection,
            },
            _source: acquired,
        }),
    })
}

fn find_plugin(name: &str, bundle: &BundleConfig, scan_root: &Path) -> anyhow::Result<PluginInfo> {
    if let Some(rel_path) = bundle.path.as_deref() {
        return inspect_plain_skills_dir(name, scan_root, rel_path);
    }
    let wanted = bundle.plugin.as_deref().unwrap_or(name);
    let (plugins, _) = discover_plugins(scan_root)?;
    let plugin = plugins
        .into_iter()
        .find(|p| p.name == wanted)
        .ok_or_else(|| {
            Coded::new(
                Code::ConfigInvalid,
                format!(
                    "bundles.{name}: plugin '{wanted}' not found in {}",
                    bundle.source
                ),
            )
        })?;
    match &plugin.problem {
        Some(problem) => Err(anyhow::Error::new(Coded::new(
            Code::ConfigInvalid,
            format!("bundles.{name}: plugin '{wanted}' is invalid: {problem}"),
        ))),
        None => Ok(plugin),
    }
}

/// Refuses two bundles that would keep overwriting the same skill.
fn check_shared_destinations(
    plans: &[BundlePlan],
    config: &Config,
    state: &State,
    env: &Env,
) -> anyhow::Result<()> {
    let mut claimed: BTreeMap<PathBuf, &str> = BTreeMap::new();
    // Bundles this run does not re-plan keep what they installed.
    for name in config.bundles.keys() {
        let replanned = plans
            .iter()
            .any(|p| p.change.is_some() && &p.report.name == name);
        if let Some(record) = state.bundles.get(name)
            && let Some(root) = skills_root(config, name, env)
            && !replanned
        {
            claimed.extend(
                record
                    .skills
                    .keys()
                    .map(|rel| (root.join(rel), name.as_str())),
            );
        }
    }
    for plan in plans {
        let name = plan.report.name.as_str();
        for dest in plan.change.iter().flat_map(|c| &c.destinations) {
            if let Some(other) = claimed.insert(dest.clone(), name) {
                return Err(anyhow::Error::new(
                    Coded::new(
                        Code::Conflict,
                        format!(
                            "bundles '{other}' and '{name}' both install {}; exclude the skill from one of them or set `into`",
                            dest.display()
                        ),
                    )
                    .with("path", dest.display().to_string()),
                ));
            }
        }
    }
    Ok(())
}

/// Returns whether everything the last update installed is still there unchanged.
fn is_intact(prev: &BundleRecord, prev_lock: &LockedBundle, root: Option<&Path>) -> bool {
    let skills_intact = root.is_none_or(|root| {
        prev.skills.iter().all(|(rel, recorded)| {
            compute_dir_file_hashes(&root.join(rel))
                .is_ok_and(|current| file_hashes_equal(&current, recorded))
        })
    });
    // Lockfiles written before digests had a prefix are rewritten once.
    let lock_current = prev_lock
        .skills
        .values()
        .flat_map(BTreeMap::values)
        .all(|digest| digest.starts_with("sha256:"));
    let mcps_intact = prev.mcps.iter().all(|(name, hash)| {
        prev_lock
            .mcp
            .get(name)
            .is_some_and(|server| &hash_mcp_server(server) == hash)
    });
    skills_intact && lock_current && mcps_intact
}

/// Upstream items the last update did not know of, for bundles that list what
/// they want by name.
fn unseen(current: &[String], known: &[String], selected: &[String]) -> Vec<String> {
    if selected.is_empty() || selected.iter().any(|s| s == "*") {
        return Vec::new();
    }
    current
        .iter()
        .filter(|item| !known.contains(item))
        .cloned()
        .collect()
}

fn skills_root(config: &Config, bundle: &str, env: &Env) -> Option<PathBuf> {
    config
        .skills_for_scope(config.bundle_scope(bundle))
        .map(|s| lexical_clean(&expand_home(&s.source, &env.home)))
}

/// Joins with forward slashes, dropping `.` and doubled separators, so a skill
/// keeps one name in the lockfile and state however `into` is spelled.
fn join_relative(dir: &str, name: &str) -> String {
    let dir = dir.trim().replace('\\', "/");
    dir.split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .chain([name])
        .collect::<Vec<_>>()
        .join("/")
}

fn skill_item(name: &str, action: BundleItemAction, detail: Option<String>) -> BundleItemReport {
    BundleItemReport {
        kind: "skill",
        name: name.to_string(),
        action,
        detail,
    }
}

fn mcp_item(name: &str, action: BundleItemAction, detail: Option<String>) -> BundleItemReport {
    BundleItemReport {
        kind: "mcp",
        name: name.to_string(),
        action,
        detail,
    }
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
    let mut reports = Vec::new();
    let mut handled: BTreeSet<String> = BTreeSet::new();

    for (lock_path, name) in locks.orphan_bundles(config) {
        let locked = locks
            .files
            .get(&lock_path)
            .and_then(|file| file.bundles.get(&name))
            .cloned()
            .unwrap_or_default();
        let items = if config.bundles.contains_key(&name) {
            // Another scope still declares a bundle of this name, so its skills
            // and state record stay; only this lockfile's entry is stale.
            let detail = Some(format!("stale lockfile entry in {}", lock_path.display()));
            let items = locked
                .skills
                .keys()
                .map(|rel| skill_item(rel, BundleItemAction::Remove, detail.clone()))
                .chain(
                    locked
                        .mcp
                        .keys()
                        .map(|srv| mcp_item(srv, BundleItemAction::Remove, detail.clone())),
                )
                .collect();
            if !dry_run {
                locks.remove_bundle_at(&lock_path, &name);
            }
            items
        } else {
            if !handled.insert(name.clone()) {
                continue;
            }
            remove_bundle_inner(&name, config, locks, state, env, dry_run, force)?
        };
        reports.push(removal_report(name, locked.commit, locked.version, items));
    }

    let state_orphans: Vec<(String, BundleRecord)> = state
        .bundles
        .iter()
        .filter(|(name, _)| !config.bundles.contains_key(*name) && !handled.contains(*name))
        .map(|(name, record)| (name.clone(), record.clone()))
        .collect();
    for (name, record) in state_orphans {
        let items = remove_bundle_inner(&name, config, locks, state, env, dry_run, force)?;
        reports.push(removal_report(name, record.commit, record.version, items));
    }
    Ok(reports)
}

fn removal_report(
    name: String,
    commit: String,
    version: String,
    items: Vec<BundleItemReport>,
) -> BundleCheckReport {
    BundleCheckReport {
        name,
        commit,
        version,
        skipped_fetch: false,
        items,
        new_skills: Vec::new(),
        new_mcps: Vec::new(),
    }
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
    // An undeclared bundle no longer says which scope it belonged to, so look
    // through every skills root.
    let mut roots: Vec<PathBuf> = skills_root(config, name, env).into_iter().collect();
    for skills in config.provenance.scope_skills.values() {
        let root = lexical_clean(&expand_home(&skills.source, &env.home));
        if !roots.contains(&root) {
            roots.push(root);
        }
    }

    let locked = locks.get_bundle(config, name).cloned().unwrap_or_default();
    let mut owned = locked.skills;
    if let Some(record) = state.bundles.get(name) {
        owned.extend(record.skills.clone());
    }

    let mut items = Vec::new();
    for (rel, recorded) in &owned {
        let mut found = Vec::new();
        for root in &roots {
            let dest = root.join(rel);
            if exists(&dest) {
                let unmodified = file_hashes_equal(&compute_dir_file_hashes(&dest)?, recorded);
                found.push((dest, root, unmodified));
            }
        }
        // Prefer the copy that is recognizably this bundle's.
        found.sort_by_key(|(_, _, unmodified)| !unmodified);
        let Some((dest, root, unmodified)) = found.into_iter().next() else {
            continue;
        };
        if !unmodified && !force {
            items.push(skill_item(
                rel,
                BundleItemAction::Modified,
                Some("locally modified; detached and kept on disk".into()),
            ));
            continue;
        }
        if !dry_run {
            remove_installed(&dest, root)?;
        }
        items.push(skill_item(rel, BundleItemAction::Remove, None));
    }
    for server in locked.mcp.keys() {
        items.push(mcp_item(server, BundleItemAction::Remove, None));
    }

    if !dry_run {
        locks.remove_bundle(config, name);
        state.bundles.remove(name);
    }
    Ok(items)
}
