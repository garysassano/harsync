//! Pure read-only MCP sync planner: desired-state ownership state machine,
//! conflict detection, per-entry resolutions and parked entries.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::Serialize;
use serde_json::Value;

use crate::config::Config;
use crate::harnesses;
use crate::lockfile::{EffectiveMcpServer, LockfileSet, resolve_effective_mcp_servers};
use crate::mcp::render::{
    RenderedEntry, canonical_value_hash, managed_entry_hash, merge_with_unmanaged_fields,
    pi_server_key, render_entry,
};
use crate::mcp::{NativeDoc, NativeEdits, NativeEntry, parse_native};
use crate::paths::same_path;
use crate::resolve::{EnvNotice, Resolution, ResolvedTarget};
use crate::state::{McpOwnershipRecord, State, mcp_entry_key};
use crate::{Code, Coded};

/// Explicit per-entry conflict resolution action (`--resolve <target>:<name>=adopt|replace`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolveAction {
    /// Claim ownership of an identical unmanaged entry without rewriting it.
    Adopt,
    /// Overwrite a conflicting or hand-edited native entry with desired state.
    Replace,
}

/// Parsed per-entry conflict resolution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResolutionSpec {
    /// Target name (harness or profile).
    pub target: String,
    /// MCP server name.
    pub name: String,
    /// Resolution action.
    pub action: ResolveAction,
}

impl ResolutionSpec {
    /// Parses `<target>:<name>=adopt|replace`.
    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        let (lhs, rhs) = raw.split_once('=').ok_or_else(|| {
            Coded::new(
                Code::ConfigInvalid,
                format!("invalid --resolve '{raw}': expected <target>:<name>=adopt|replace"),
            )
        })?;
        let (target, name) = lhs.split_once(':').ok_or_else(|| {
            Coded::new(
                Code::ConfigInvalid,
                format!("invalid --resolve '{raw}': expected <target>:<name>=adopt|replace"),
            )
        })?;
        let action = match rhs.trim() {
            "adopt" => ResolveAction::Adopt,
            "replace" => ResolveAction::Replace,
            other => {
                return Err(anyhow::Error::new(Coded::new(
                    Code::ConfigInvalid,
                    format!("invalid --resolve action '{other}': expected 'adopt' or 'replace'"),
                )));
            }
        };
        Ok(Self {
            target: target.trim().to_string(),
            name: name.trim().to_string(),
            action,
        })
    }
}

/// Planned action for one `(target, server)` MCP entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum McpChangeKind {
    /// Add a new server entry to the native file.
    Add,
    /// Update an owned server entry (or migrate OpenCode v1 -> v2).
    Update,
    /// Remove an owned server entry that is no longer configured for this target.
    Remove,
    /// Implicitly claim ownership of an already-identical unmanaged entry.
    Adopt,
    /// Entry already matches desired state and ownership.
    Unchanged,
    /// Entry cannot be written without an explicit per-entry `--resolve`.
    Conflict,
}

/// Planned change record for one MCP server on one target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct McpEntryPlan {
    /// Target name (harness or profile).
    pub target: String,
    /// Canonical harness name.
    pub agent: String,
    /// Native config file path.
    pub path: PathBuf,
    /// MCP server name.
    pub name: String,
    /// Planned action kind.
    pub kind: McpChangeKind,
    /// Human-readable reason or conflict detail (never contains secret values).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// True when migrating an OpenCode v1 top-level `mcp.<name>` entry to `mcp.servers.<name>`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub migrates_legacy: bool,
}

/// Notice for an owned MCP entry whose native path no longer resolves under the
/// current home or declared profiles (left untouched on disk and in `state.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ParkedNotice {
    /// Target recorded in ownership ledger.
    pub target: String,
    /// Server name.
    pub name: String,
    /// Native file path that was parked untouched.
    pub path: PathBuf,
    /// Diagnostic explanation (includes undeclared env-var redirect hint when relevant).
    pub reason: String,
}

/// Per-file edit bundle prepared by [`plan_mcp`] for atomic application.
#[derive(Debug, Clone, PartialEq)]
pub struct McpFilePlan {
    /// Target name.
    pub target: String,
    /// Canonical harness name.
    pub agent: String,
    /// Native file path.
    pub path: PathBuf,
    /// Digest of `native.entries` at preview time (unrelated settings excluded).
    pub expected_section_digest: String,
    /// Surgical edits to apply to this file.
    pub edits: NativeEdits,
    /// Entries before the edit (for entry-level backups).
    pub before_entries: BTreeMap<String, Option<NativeEntry>>,
    /// Ownership updates to commit to `state.mcp` after this file writes.
    pub next_ownership: BTreeMap<String, Option<McpOwnershipRecord>>,
}

impl McpFilePlan {
    /// Returns true if this file requires a native disk write.
    pub fn writes_file(&self) -> bool {
        !self.edits.entries.is_empty() || !self.edits.remove_legacy.is_empty()
    }
}

/// Complete read-only MCP sync plan.
#[derive(Debug, Clone, PartialEq)]
pub struct McpPlan {
    /// Per-entry summaries across all targeted harnesses.
    pub changes: Vec<McpEntryPlan>,
    /// Per-file write plans.
    pub files: Vec<McpFilePlan>,
    /// Owned entries parked because their home or profile no longer resolves.
    pub parked: Vec<ParkedNotice>,
}

impl McpPlan {
    /// Returns true if any entry has a conflict that blocks apply.
    pub fn has_conflicts(&self) -> bool {
        self.changes
            .iter()
            .any(|c| c.kind == McpChangeKind::Conflict)
    }

    /// Fails with [`Code::Conflict`], naming every conflicting entry, unless this
    /// plan can be applied.
    pub fn ensure_no_conflicts(&self) -> anyhow::Result<()> {
        let conflicting: Vec<String> = self
            .changes
            .iter()
            .filter(|c| c.kind == McpChangeKind::Conflict)
            .map(|c| format!("{}:{}", c.target, c.name))
            .collect();
        if conflicting.is_empty() {
            return Ok(());
        }
        Err(anyhow::Error::new(
            Coded::new(
                Code::Conflict,
                format!(
                    "MCP sync blocked by conflict(s): {}; inspect `harsync diff` and pass --resolve <target>:<name>=replace",
                    conflicting.join(", ")
                ),
            )
            .with("conflicts", conflicting),
        ))
    }
}

/// Computes the section-only digest of `doc.entries` (plus OpenCode legacy
/// entries) so unrelated client settings written between preview and apply do
/// not invalidate the plan.
pub fn section_digest(doc: &NativeDoc) -> String {
    let entries_val: serde_json::Map<String, Value> = doc
        .entries
        .iter()
        .map(|(k, v)| {
            (
                k.clone(),
                Value::Object(v.iter().map(|(ek, ev)| (ek.clone(), ev.clone())).collect()),
            )
        })
        .collect();
    let legacy_val: serde_json::Map<String, Value> = doc
        .legacy_entries
        .iter()
        .map(|(k, v)| {
            (
                k.clone(),
                Value::Object(v.iter().map(|(ek, ev)| (ek.clone(), ev.clone())).collect()),
            )
        })
        .collect();
    let payload = serde_json::json!({
        "entries": entries_val,
        "legacy": legacy_val,
    });
    canonical_value_hash(&payload)
}

/// Builds a pure read-only [`McpPlan`] from config, resolution, state, and optional
/// per-entry conflict resolutions.
pub fn plan_mcp(
    config: &Config,
    resolution: &Resolution,
    state: &State,
    resolutions: &[ResolutionSpec],
) -> anyhow::Result<McpPlan> {
    let locks = LockfileSet::load_for_config(config)?;
    let servers = resolve_effective_mcp_servers(config, &locks)?;
    plan_mcp_with_servers(config, &servers, resolution, state, resolutions)
}

/// Builds a pure read-only [`McpPlan`] from pre-resolved effective MCP servers.
pub fn plan_mcp_with_servers(
    config: &Config,
    servers: &BTreeMap<String, EffectiveMcpServer>,
    resolution: &Resolution,
    state: &State,
    resolutions: &[ResolutionSpec],
) -> anyhow::Result<McpPlan> {
    let mut res_map: BTreeMap<(String, String), ResolveAction> = BTreeMap::new();
    for spec in resolutions {
        let target_key = resolution
            .get(&spec.target)
            .map(|r| r.name.clone())
            .unwrap_or_else(|| spec.target.clone());
        res_map.insert((target_key, spec.name.clone()), spec.action);
    }
    let mut used_resolutions: BTreeSet<(String, String)> = BTreeSet::new();

    // 1. Group desired rendered servers by resolved target.
    let mut desired_by_target: BTreeMap<String, BTreeMap<String, RenderedEntry>> = BTreeMap::new();
    let mut pi_keys_by_target: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();

    for (server_name, eff) in servers {
        let server = &eff.server;
        let effective_targets = config.effective_mcp_targets_in_scope(
            &eff.scope_id,
            server.targets.as_deref(),
            &server.exclude_targets,
        );
        for raw_target in &effective_targets {
            let target = resolution.get(raw_target).ok_or_else(|| {
                Coded::new(
                    Code::HarnessNotFound,
                    format!("mcp.{server_name}.targets: unknown target '{raw_target}'"),
                )
            })?;
            if !target.mcp_enabled || target.mcp_file.is_none() {
                continue;
            }

            // Enforce Pi `-`/`_` collision guard per target.
            if target.agent == "pi" {
                let norm = pi_server_key(server_name);
                let seen = pi_keys_by_target.entry(target.name.clone()).or_default();
                if let Some(other) = seen.insert(norm, server_name.clone())
                    && other != *server_name
                {
                    return Err(anyhow::Error::new(Coded::new(
                        Code::ConfigInvalid,
                        format!(
                            "mcp.{server_name}: collides with '{other}' in Pi ('-' and '_' are equivalent)"
                        ),
                    )));
                }
            }

            let rendered = render_entry(&target.agent, server_name, server)?;
            desired_by_target
                .entry(target.name.clone())
                .or_default()
                .insert(server_name.clone(), rendered);
        }
    }

    // 2. Sort recorded entries by where they live: in a current target's file,
    //    in a file harsync should leave (the harness was disabled or removed, or
    //    its profile moved), or in one that only this shell's environment hides,
    //    which stays parked.
    let mut owned_by_target: BTreeMap<String, BTreeMap<String, McpOwnershipRecord>> =
        BTreeMap::new();
    let mut detached: BTreeMap<(String, PathBuf), DetachedFile> = BTreeMap::new();
    let mut parked = Vec::new();

    for rec in state.mcp.values() {
        let path = PathBuf::from(&rec.path);
        if let Some(target) = find_target_for_mcp_path(resolution, &path) {
            owned_by_target
                .entry(target.name.clone())
                .or_default()
                .insert(rec.name.clone(), rec.clone());
            continue;
        }
        let left_by_config = match resolution.get(&rec.target) {
            Some(target) => target.is_profile,
            None => resolution.undeclared_redirect(&rec.target).is_none(),
        };
        match infer_detached_agent(rec, config) {
            Some(spec) if left_by_config => {
                detached
                    .entry((rec.target.clone(), path))
                    .or_insert_with(|| DetachedFile {
                        agent: spec.name,
                        owned: BTreeMap::new(),
                    })
                    .owned
                    .insert(rec.name.clone(), rec.clone());
            }
            _ => parked.push(ParkedNotice {
                target: rec.target.clone(),
                name: rec.name.clone(),
                reason: build_parked_reason(rec, resolution),
                path,
            }),
        }
    }

    // 3. Plan every file that has desired servers or recorded entries.
    let mut changes = Vec::new();
    let mut files = Vec::new();
    let mut plan_file = |target: &str,
                         agent: &str,
                         path: &Path,
                         desired: &BTreeMap<String, RenderedEntry>,
                         owned: &BTreeMap<String, McpOwnershipRecord>|
     -> anyhow::Result<()> {
        let native = parse_native(agent, &read_regular_or_empty(path)?)?;
        let mut file = McpFilePlan {
            target: target.to_string(),
            agent: agent.to_string(),
            path: path.to_path_buf(),
            expected_section_digest: section_digest(&native),
            edits: NativeEdits::default(),
            before_entries: BTreeMap::new(),
            next_ownership: BTreeMap::new(),
        };
        let names: BTreeSet<&String> = desired.keys().chain(owned.keys()).collect();
        for name in names {
            let resolution_key = (target.to_string(), name.clone());
            let explicit = res_map.get(&resolution_key).copied();
            if explicit.is_some() {
                used_resolutions.insert(resolution_key);
            }
            let decision = decide_entry(
                target,
                agent,
                name,
                desired.get(name),
                owned.get(name),
                native.entries.get(name),
                native.legacy_entries.get(name),
                explicit == Some(ResolveAction::Replace),
            );
            changes.push(file.record(name, desired.get(name), decision));
        }
        files.push(file);
        Ok(())
    };

    let nothing_desired = BTreeMap::new();
    let nothing_owned = BTreeMap::new();
    for target in resolution.targets.values() {
        let desired = desired_by_target.get(&target.name);
        let owned = owned_by_target.get(&target.name);
        if desired.is_none() && owned.is_none() {
            continue;
        }
        let path = target
            .mcp_file
            .as_deref()
            .context("target missing MCP file path")?;
        plan_file(
            &target.name,
            &target.agent,
            path,
            desired.unwrap_or(&nothing_desired),
            owned.unwrap_or(&nothing_owned),
        )?;
    }
    for ((target, path), file) in &detached {
        plan_file(target, file.agent, path, &nothing_desired, &file.owned)?;
    }

    // Reject any `--resolve` that did not match a planned `(target, server)` pair.
    for (target, name) in res_map.keys() {
        if !used_resolutions.contains(&(target.clone(), name.clone())) {
            return Err(anyhow::Error::new(Coded::new(
                Code::ConfigInvalid,
                format!("--resolve {target}:{name} did not match any planned MCP entry"),
            )));
        }
    }

    Ok(McpPlan {
        changes,
        files,
        parked,
    })
}

/// A native file harsync no longer syncs but still has entries in.
struct DetachedFile {
    agent: &'static str,
    owned: BTreeMap<String, McpOwnershipRecord>,
}

/// What to do with one MCP entry in one native file.
enum Decision {
    /// Already as desired. `refresh` rewrites an out-of-date ownership record.
    Keep { refresh: bool },
    /// Identical but unrecorded: take ownership without touching the file.
    Adopt,
    /// Write the entry, over `before` if there is one.
    Write {
        entry: NativeEntry,
        before: Option<NativeEntry>,
        /// Move it out of OpenCode's v1 layout.
        migrates_legacy: bool,
    },
    /// Delete the entry.
    Remove { before: NativeEntry },
    /// Recorded, but no longer wanted nor in the file: drop the record.
    Forget,
    /// Needs `--resolve`; the text says why.
    Conflict(String),
}

/// Decides from the desired state and the native file; the ownership record only
/// tells a hand edit from an outdated entry.
#[allow(clippy::too_many_arguments)]
fn decide_entry(
    target: &str,
    agent: &str,
    name: &str,
    want: Option<&RenderedEntry>,
    owned: Option<&McpOwnershipRecord>,
    current: Option<&NativeEntry>,
    legacy: Option<&NativeEntry>,
    replace: bool,
) -> Decision {
    let resolve = format!("--resolve {target}:{name}=replace");
    let hand_edited =
        |entry: &NativeEntry| owned.is_some_and(|rec| managed_entry_hash(agent, entry) != rec.hash);

    let Some(want) = want else {
        return match current {
            None => Decision::Forget,
            Some(current) if hand_edited(current) && !replace => Decision::Conflict(format!(
                "native entry was hand-edited; use {resolve} to remove it"
            )),
            Some(current) => Decision::Remove {
                before: current.clone(),
            },
        };
    };
    let want_hash = managed_entry_hash(agent, &want.entry);

    let Some(current) = current else {
        // OpenCode v1 kept entries directly under `mcp`.
        let Some(legacy) = legacy.filter(|_| agent == "opencode") else {
            return Decision::Write {
                entry: want.entry.clone(),
                before: None,
                migrates_legacy: false,
            };
        };
        let is_ours = managed_entry_hash(agent, legacy) == want_hash
            || (owned.is_some() && !hand_edited(legacy));
        if !is_ours && !replace {
            return Decision::Conflict(format!(
                "legacy OpenCode v1 entry mcp.{name} differs from desired config; use {resolve} to migrate it"
            ));
        }
        return Decision::Write {
            entry: merge_with_unmanaged_fields(agent, Some(legacy), &want.entry, &BTreeSet::new()),
            before: Some(legacy.clone()),
            migrates_legacy: true,
        };
    };

    // Options that config used to set and no longer does.
    let mut dropped_options = BTreeSet::new();
    for (key, recorded) in owned.iter().flat_map(|rec| &rec.option_hashes) {
        if want.option_hashes.contains_key(key) {
            continue;
        }
        let Some(value) = current.get(key) else {
            continue;
        };
        if &canonical_value_hash(value) != recorded && !replace {
            return Decision::Conflict(format!(
                "agent option '{key}' was edited natively after being dropped from config; use {resolve}"
            ));
        }
        dropped_options.insert(key.clone());
    }
    let options_differ = want
        .option_hashes
        .iter()
        .any(|(key, hash)| current.get(key).map(canonical_value_hash).as_ref() != Some(hash));

    let same = managed_entry_hash(agent, current) == want_hash;
    if same && !options_differ && dropped_options.is_empty() {
        return match owned {
            None => Decision::Adopt,
            Some(rec) => Decision::Keep {
                refresh: rec.hash != want_hash
                    || rec.option_hashes != want.option_hashes
                    || rec.agent != agent,
            },
        };
    }
    if !same && !replace {
        if owned.is_none() {
            return Decision::Conflict(format!(
                "existing unmanaged entry differs from desired config; use {resolve} to take it over"
            ));
        }
        if hand_edited(current) {
            return Decision::Conflict(format!(
                "native entry was hand-edited; use {resolve} to overwrite it"
            ));
        }
    }
    Decision::Write {
        entry: merge_with_unmanaged_fields(agent, Some(current), &want.entry, &dropped_options),
        before: Some(current.clone()),
        migrates_legacy: false,
    }
}

impl McpFilePlan {
    /// Adds `decision` to this file's edits and returns its summary.
    fn record(
        &mut self,
        name: &str,
        want: Option<&RenderedEntry>,
        decision: Decision,
    ) -> McpEntryPlan {
        let mut takes_ownership = false;
        let mut drops_ownership = false;
        let mut legacy = false;
        let mut reason = None;
        let kind = match decision {
            Decision::Keep { refresh } => {
                takes_ownership = refresh;
                McpChangeKind::Unchanged
            }
            Decision::Adopt => {
                takes_ownership = true;
                reason = Some("identical unmanaged entry will be adopted".to_string());
                McpChangeKind::Adopt
            }
            Decision::Write {
                entry,
                before,
                migrates_legacy,
            } => {
                takes_ownership = true;
                let kind = if before.is_some() {
                    McpChangeKind::Update
                } else {
                    McpChangeKind::Add
                };
                if migrates_legacy {
                    legacy = true;
                    reason =
                        Some("migrating legacy OpenCode v1 mcp entry into mcp.servers".to_string());
                    self.edits.remove_legacy.push(name.to_string());
                }
                self.before_entries.insert(name.to_string(), before);
                self.edits.entries.insert(name.to_string(), Some(entry));
                kind
            }
            Decision::Remove { before } => {
                drops_ownership = true;
                self.before_entries.insert(name.to_string(), Some(before));
                self.edits.entries.insert(name.to_string(), None);
                McpChangeKind::Remove
            }
            Decision::Forget => {
                drops_ownership = true;
                McpChangeKind::Unchanged
            }
            Decision::Conflict(why) => {
                reason = Some(why);
                McpChangeKind::Conflict
            }
        };

        let key = mcp_entry_key(&self.path, name);
        if drops_ownership {
            self.next_ownership.insert(key, None);
        } else if takes_ownership && let Some(want) = want {
            let section = harnesses::find(&self.agent)
                .and_then(|spec| spec.mcp)
                .map(|mcp| {
                    mcp.key_path
                        .iter()
                        .map(|part| (*part).to_string())
                        .collect()
                })
                .unwrap_or_default();
            self.next_ownership.insert(
                key,
                Some(McpOwnershipRecord {
                    target: self.target.clone(),
                    agent: self.agent.clone(),
                    path: self.path.display().to_string(),
                    name: name.to_string(),
                    hash: managed_entry_hash(&self.agent, &want.entry),
                    section,
                    option_hashes: want.option_hashes.clone(),
                }),
            );
        }

        McpEntryPlan {
            target: self.target.clone(),
            agent: self.agent.clone(),
            path: self.path.clone(),
            name: name.to_string(),
            kind,
            reason,
            migrates_legacy: legacy,
        }
    }
}

fn infer_detached_agent(
    rec: &McpOwnershipRecord,
    config: &Config,
) -> Option<&'static harnesses::HarnessSpec> {
    if !rec.agent.is_empty()
        && let Some(spec) = harnesses::find(&rec.agent)
    {
        return Some(spec);
    }
    if let Some(spec) = harnesses::find(&rec.target) {
        return Some(spec);
    }
    config
        .harnesses
        .get(&rec.target)
        .and_then(|entry| entry.as_config())
        .and_then(|cfg| cfg.agent)
        .and_then(|a| harnesses::find(&a))
}

fn find_target_for_mcp_path<'a>(
    resolution: &'a Resolution,
    path: &Path,
) -> Option<&'a ResolvedTarget> {
    resolution
        .targets
        .values()
        .find(|t| t.mcp_file.as_deref().is_some_and(|p| same_path(p, path)))
}

fn build_parked_reason(rec: &McpOwnershipRecord, resolution: &Resolution) -> String {
    if let Some(EnvNotice::UndeclaredRedirect {
        env_var,
        agent,
        redirected_path,
        default_path,
        hint,
    }) = resolution.undeclared_redirect(&rec.target)
        && same_path(Path::new(&rec.path), default_path)
    {
        return format!(
            "parked untouched: {env_var} is set in this shell, so '{agent}' syncs {} instead; {hint}",
            redirected_path.display()
        );
    }
    "parked untouched: target home or profile is no longer active in this environment".to_string()
}

/// Reads a native MCP file, refusing symlinks and directories (`lstat`), and
/// returning an empty string if the file does not exist yet.
pub(crate) fn read_regular_or_empty(path: &Path) -> anyhow::Result<String> {
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(err) => Err(err).with_context(|| format!("inspecting {}", path.display())),
        Ok(meta) => {
            if !meta.file_type().is_file() {
                return Err(anyhow::Error::new(Coded::new(
                    Code::Conflict,
                    format!(
                        "refusing to read/write non-regular MCP config file {}",
                        path.display()
                    ),
                )));
            }
            fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))
        }
    }
}
