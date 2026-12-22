//! Pure read-only MCP sync planner: desired-state ownership state machine,
//! conflict detection, per-entry resolutions, parked entries, and optimistic
//! section-digest revisions.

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
    canonical_value_hash, managed_entry_hash, merge_with_unmanaged_fields, pi_server_key,
    render_entry,
};
use crate::mcp::{NativeDoc, NativeEdits, NativeEntry, parse_native};
use crate::paths::{same_path, sha256_hex};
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
    /// Target name (harness or account).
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
    /// Target name (harness or account).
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
/// current home or declared accounts (left untouched on disk and in `state.json`).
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

    /// Returns true if this file updates `state.mcp` (even without writing the native file, e.g. Adopt).
    pub fn updates_state(&self) -> bool {
        !self.next_ownership.is_empty()
    }
}

/// Complete read-only MCP sync plan.
#[derive(Debug, Clone, PartialEq)]
pub struct McpPlan {
    /// Per-entry summaries across all targeted harnesses.
    pub changes: Vec<McpEntryPlan>,
    /// Per-file write plans.
    pub files: Vec<McpFilePlan>,
    /// Owned entries parked because their home/account no longer resolves.
    pub parked: Vec<ParkedNotice>,
    /// Optimistic revision digest across all planned native server sections.
    pub revision: String,
}

impl McpPlan {
    /// Returns true if any entry has a conflict that blocks apply.
    pub fn has_conflicts(&self) -> bool {
        self.changes
            .iter()
            .any(|c| c.kind == McpChangeKind::Conflict)
    }

    /// Returns true if applying this plan will mutate any native file or state record.
    pub fn has_changes(&self) -> bool {
        self.files
            .iter()
            .any(|f| f.writes_file() || f.updates_state())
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
    let mut desired_by_target: BTreeMap<
        String,
        BTreeMap<String, crate::mcp::render::RenderedEntry>,
    > = BTreeMap::new();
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

    // 2. Partition existing ledger records into active (path resolves to a current
    //    target), detached (harness disabled or removed from [harnesses] without an
    //    env redirect, whose owned entries should be pruned cleanly), or parked
    //    (home redirected by an undeclared env var, or unknown removed profile).
    let mut owned_by_target: BTreeMap<String, BTreeMap<String, McpOwnershipRecord>> =
        BTreeMap::new();
    let mut detached_targets: BTreeMap<String, ResolvedTarget> = BTreeMap::new();
    let mut parked = Vec::new();

    for rec in state.mcp.values() {
        let rec_path = Path::new(&rec.path);
        let matching_target = find_target_for_mcp_path(resolution, rec_path);
        if let Some(target) = matching_target {
            owned_by_target
                .entry(target.name.clone())
                .or_default()
                .insert(rec.name.clone(), rec.clone());
        } else if !resolution.targets.contains_key(&rec.target)
            && resolution.undeclared_redirect(&rec.target).is_none()
            && let Some(spec) = infer_detached_agent(rec, config)
        {
            detached_targets
                .entry(rec.target.clone())
                .or_insert_with(|| ResolvedTarget {
                    name: rec.target.clone(),
                    agent: spec.name.to_string(),
                    scope_id: crate::config::ROOT_SCOPE.to_string(),
                    is_profile: false,
                    config_dir: None,
                    skills_dir: PathBuf::new(),
                    skills_enabled: false,
                    skills_auto_scanned: false,
                    scan_paths: Vec::new(),
                    instructions_file: None,
                    instructions_enabled: false,
                    mcp_file: Some(rec_path.to_path_buf()),
                    mcp_enabled: false,
                    mcp_format: spec.mcp.map(|m| m.format),
                });
            owned_by_target
                .entry(rec.target.clone())
                .or_default()
                .insert(rec.name.clone(), rec.clone());
        } else {
            let reason = build_parked_reason(rec, resolution);
            parked.push(ParkedNotice {
                target: rec.target.clone(),
                name: rec.name.clone(),
                path: PathBuf::from(&rec.path),
                reason,
            });
        }
    }

    // 3. Plan every target that either has desired servers or owned entries to prune.
    let mut all_targets = BTreeSet::new();
    all_targets.extend(desired_by_target.keys().cloned());
    all_targets.extend(owned_by_target.keys().cloned());

    let mut changes = Vec::new();
    let mut files = Vec::new();
    let mut rev_input = String::new();

    for target_name in all_targets {
        let target = resolution
            .get(&target_name)
            .or_else(|| detached_targets.get(&target_name))
            .context("resolved target missing during MCP planning")?;
        let mcp_path = target
            .mcp_file
            .as_ref()
            .context("target missing MCP file path")?;

        let raw = read_regular_or_empty(mcp_path)?;
        let native = parse_native(&target.agent, &raw)?;
        let digest = section_digest(&native);
        rev_input.push_str(&format!(
            "{}:{}:{digest}\n",
            target.name,
            mcp_path.display()
        ));

        let desired_map = desired_by_target.get(&target.name);
        let owned_map = owned_by_target.get(&target.name);

        let mut server_names = BTreeSet::new();
        if let Some(d) = desired_map {
            server_names.extend(d.keys().cloned());
        }
        if let Some(o) = owned_map {
            server_names.extend(o.keys().cloned());
        }

        let mut file_plan = McpFilePlan {
            target: target.name.clone(),
            agent: target.agent.clone(),
            path: mcp_path.clone(),
            expected_section_digest: digest,
            edits: NativeEdits::default(),
            before_entries: BTreeMap::new(),
            next_ownership: BTreeMap::new(),
        };

        let section_vec: Vec<String> = harnesses::find(&target.agent)
            .and_then(|s| s.mcp)
            .map(|m| m.key_path.iter().map(|s| (*s).to_string()).collect())
            .unwrap_or_default();

        for server_name in server_names {
            let want_rendered = desired_map.and_then(|m| m.get(&server_name));
            let owned = owned_map.and_then(|m| m.get(&server_name));
            let current = native.entries.get(&server_name);
            let legacy = native.legacy_entries.get(&server_name);
            let resolution_key = (target.name.clone(), server_name.clone());
            let explicit_res = res_map.get(&resolution_key).copied();
            if explicit_res.is_some() {
                used_resolutions.insert(resolution_key);
            }

            let entry_key = mcp_entry_key(mcp_path, &server_name);
            let plan_entry = plan_single_entry(
                target,
                mcp_path,
                &server_name,
                want_rendered,
                owned,
                current,
                legacy,
                explicit_res,
                &section_vec,
                &entry_key,
                &mut file_plan,
            );
            changes.push(plan_entry);
        }

        files.push(file_plan);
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

    let revision = sha256_hex(rev_input.as_bytes());
    Ok(McpPlan {
        changes,
        files,
        parked,
        revision,
    })
}

#[allow(clippy::too_many_arguments)]
fn plan_single_entry(
    target: &ResolvedTarget,
    mcp_path: &Path,
    name: &str,
    want_rendered: Option<&crate::mcp::render::RenderedEntry>,
    owned: Option<&McpOwnershipRecord>,
    current: Option<&NativeEntry>,
    legacy: Option<&NativeEntry>,
    explicit_res: Option<ResolveAction>,
    section: &[String],
    entry_key: &str,
    file_plan: &mut McpFilePlan,
) -> McpEntryPlan {
    let agent = target.agent.as_str();
    let is_owned = owned.is_some();

    // Case 1: Removal (desired is None, owned is Some).
    let Some(want) = want_rendered else {
        if current.is_none() {
            // Already absent on disk: clean up ledger quietly.
            file_plan.next_ownership.insert(entry_key.to_string(), None);
            return McpEntryPlan {
                target: target.name.clone(),
                agent: target.agent.clone(),
                path: mcp_path.to_path_buf(),
                name: name.to_string(),
                kind: McpChangeKind::Unchanged,
                reason: None,
                migrates_legacy: false,
            };
        }
        let cur = current.unwrap();
        let cur_hash = managed_entry_hash(agent, cur);
        if let Some(rec) = owned
            && cur_hash != rec.hash
            && explicit_res != Some(ResolveAction::Replace)
        {
            return McpEntryPlan {
                target: target.name.clone(),
                agent: target.agent.clone(),
                path: mcp_path.to_path_buf(),
                name: name.to_string(),
                kind: McpChangeKind::Conflict,
                reason: Some(format!(
                    "native entry was hand-edited; use --resolve {}:{name}=replace to remove it",
                    target.name
                )),
                migrates_legacy: false,
            };
        }
        file_plan
            .before_entries
            .insert(name.to_string(), Some(cur.clone()));
        file_plan.edits.entries.insert(name.to_string(), None);
        file_plan.next_ownership.insert(entry_key.to_string(), None);
        return McpEntryPlan {
            target: target.name.clone(),
            agent: target.agent.clone(),
            path: mcp_path.to_path_buf(),
            name: name.to_string(),
            kind: McpChangeKind::Remove,
            reason: None,
            migrates_legacy: false,
        };
    };

    let want_hash = managed_entry_hash(agent, &want.entry);

    // Case 2: OpenCode v2 migration when entry is absent in `mcp.servers` but
    // exists in legacy top-level `mcp.<name>`.
    if agent == "opencode"
        && current.is_none()
        && let Some(leg) = legacy
    {
        let leg_hash = managed_entry_hash(agent, leg);
        let can_migrate = leg_hash == want_hash
            || owned.is_some_and(|r| r.hash == leg_hash)
            || explicit_res == Some(ResolveAction::Replace);
        if can_migrate {
            let merged =
                merge_with_unmanaged_fields(agent, Some(leg), &want.entry, &BTreeSet::new());
            file_plan.before_entries.insert(name.to_string(), None);
            file_plan
                .edits
                .entries
                .insert(name.to_string(), Some(merged));
            file_plan.edits.remove_legacy.push(name.to_string());
            file_plan.next_ownership.insert(
                entry_key.to_string(),
                Some(McpOwnershipRecord {
                    target: target.name.clone(),
                    agent: target.agent.clone(),
                    path: mcp_path.display().to_string(),
                    name: name.to_string(),
                    hash: want_hash,
                    section: section.to_vec(),
                    option_hashes: want.option_hashes.clone(),
                }),
            );
            return McpEntryPlan {
                target: target.name.clone(),
                agent: target.agent.clone(),
                path: mcp_path.to_path_buf(),
                name: name.to_string(),
                kind: McpChangeKind::Update,
                reason: Some("migrating legacy OpenCode v1 mcp entry into mcp.servers".into()),
                migrates_legacy: true,
            };
        }
        return McpEntryPlan {
            target: target.name.clone(),
            agent: target.agent.clone(),
            path: mcp_path.to_path_buf(),
            name: name.to_string(),
            kind: McpChangeKind::Conflict,
            reason: Some(format!(
                "legacy OpenCode v1 entry mcp.{name} differs from desired config; use --resolve {}:{name}=replace to migrate it",
                target.name
            )),
            migrates_legacy: false,
        };
    }

    // Case 3: Absent on disk -> Add.
    let Some(cur) = current else {
        file_plan.before_entries.insert(name.to_string(), None);
        file_plan
            .edits
            .entries
            .insert(name.to_string(), Some(want.entry.clone()));
        file_plan.next_ownership.insert(
            entry_key.to_string(),
            Some(McpOwnershipRecord {
                target: target.name.clone(),
                agent: target.agent.clone(),
                path: mcp_path.display().to_string(),
                name: name.to_string(),
                hash: want_hash,
                section: section.to_vec(),
                option_hashes: want.option_hashes.clone(),
            }),
        );
        return McpEntryPlan {
            target: target.name.clone(),
            agent: target.agent.clone(),
            path: mcp_path.to_path_buf(),
            name: name.to_string(),
            kind: McpChangeKind::Add,
            reason: None,
            migrates_legacy: false,
        };
    };

    // Case 4: Present on disk. First check dropped extra options for conflicts/pruning.
    let mut prune_options = BTreeSet::new();
    if let Some(rec) = owned {
        for (opt_key, prev_opt_hash) in &rec.option_hashes {
            if !want.option_hashes.contains_key(opt_key)
                && let Some(cur_opt_val) = cur.get(opt_key)
            {
                let cur_opt_hash = canonical_value_hash(cur_opt_val);
                if &cur_opt_hash != prev_opt_hash && explicit_res != Some(ResolveAction::Replace) {
                    return McpEntryPlan {
                        target: target.name.clone(),
                        agent: target.agent.clone(),
                        path: mcp_path.to_path_buf(),
                        name: name.to_string(),
                        kind: McpChangeKind::Conflict,
                        reason: Some(format!(
                            "agent option '{opt_key}' was edited natively after being dropped from config; use --resolve {}:{name}=replace",
                            target.name
                        )),
                        migrates_legacy: false,
                    };
                }
                prune_options.insert(opt_key.clone());
            }
        }
    }

    // Check whether desired extra options need writing on disk.
    let options_need_write = want.option_hashes.iter().any(|(opt_key, want_opt_hash)| {
        cur.get(opt_key).map(canonical_value_hash).as_deref() != Some(want_opt_hash.as_str())
    });

    let cur_hash = managed_entry_hash(agent, cur);

    // Desired-state check FIRST: if current managed fields already equal desired!
    if cur_hash == want_hash {
        let needs_rewrite = options_need_write || !prune_options.is_empty();
        if is_owned && !needs_rewrite {
            // Refresh stored hash/agent if it differed (converged after external pull/edit).
            if owned.is_some_and(|r| {
                r.hash != want_hash
                    || r.option_hashes != want.option_hashes
                    || r.agent != target.agent
            }) {
                file_plan.next_ownership.insert(
                    entry_key.to_string(),
                    Some(McpOwnershipRecord {
                        target: target.name.clone(),
                        agent: target.agent.clone(),
                        path: mcp_path.display().to_string(),
                        name: name.to_string(),
                        hash: want_hash,
                        section: section.to_vec(),
                        option_hashes: want.option_hashes.clone(),
                    }),
                );
            }
            return McpEntryPlan {
                target: target.name.clone(),
                agent: target.agent.clone(),
                path: mcp_path.to_path_buf(),
                name: name.to_string(),
                kind: McpChangeKind::Unchanged,
                reason: None,
                migrates_legacy: false,
            };
        }

        if !is_owned && !needs_rewrite {
            // Implicitly adopt identical unmanaged entry without rewriting native file.
            file_plan.next_ownership.insert(
                entry_key.to_string(),
                Some(McpOwnershipRecord {
                    target: target.name.clone(),
                    agent: target.agent.clone(),
                    path: mcp_path.display().to_string(),
                    name: name.to_string(),
                    hash: want_hash,
                    section: section.to_vec(),
                    option_hashes: want.option_hashes.clone(),
                }),
            );
            return McpEntryPlan {
                target: target.name.clone(),
                agent: target.agent.clone(),
                path: mcp_path.to_path_buf(),
                name: name.to_string(),
                kind: McpChangeKind::Adopt,
                reason: Some("identical unmanaged entry will be adopted".into()),
                migrates_legacy: false,
            };
        }

        // Managed fields match, but extra options need writing or pruning.
        let merged = merge_with_unmanaged_fields(agent, Some(cur), &want.entry, &prune_options);
        file_plan
            .before_entries
            .insert(name.to_string(), Some(cur.clone()));
        file_plan
            .edits
            .entries
            .insert(name.to_string(), Some(merged));
        file_plan.next_ownership.insert(
            entry_key.to_string(),
            Some(McpOwnershipRecord {
                target: target.name.clone(),
                agent: target.agent.clone(),
                path: mcp_path.display().to_string(),
                name: name.to_string(),
                hash: want_hash,
                section: section.to_vec(),
                option_hashes: want.option_hashes.clone(),
            }),
        );
        return McpEntryPlan {
            target: target.name.clone(),
            agent: target.agent.clone(),
            path: mcp_path.to_path_buf(),
            name: name.to_string(),
            kind: McpChangeKind::Update,
            reason: None,
            migrates_legacy: false,
        };
    }

    // Managed fields differ: distinguish clean update vs hand edit vs unmanaged collision.
    if let Some(rec) = owned {
        if cur_hash != rec.hash && explicit_res != Some(ResolveAction::Replace) {
            return McpEntryPlan {
                target: target.name.clone(),
                agent: target.agent.clone(),
                path: mcp_path.to_path_buf(),
                name: name.to_string(),
                kind: McpChangeKind::Conflict,
                reason: Some(format!(
                    "native entry was hand-edited; use --resolve {}:{name}=replace to overwrite it",
                    target.name
                )),
                migrates_legacy: false,
            };
        }
    } else if explicit_res != Some(ResolveAction::Replace) {
        return McpEntryPlan {
            target: target.name.clone(),
            agent: target.agent.clone(),
            path: mcp_path.to_path_buf(),
            name: name.to_string(),
            kind: McpChangeKind::Conflict,
            reason: Some(format!(
                "existing unmanaged entry differs from desired config; use --resolve {}:{name}=replace to take it over",
                target.name
            )),
            migrates_legacy: false,
        };
    }

    let merged = merge_with_unmanaged_fields(agent, Some(cur), &want.entry, &prune_options);
    file_plan
        .before_entries
        .insert(name.to_string(), Some(cur.clone()));
    file_plan
        .edits
        .entries
        .insert(name.to_string(), Some(merged));
    file_plan.next_ownership.insert(
        entry_key.to_string(),
        Some(McpOwnershipRecord {
            target: target.name.clone(),
            agent: target.agent.clone(),
            path: mcp_path.display().to_string(),
            name: name.to_string(),
            hash: want_hash,
            section: section.to_vec(),
            option_hashes: want.option_hashes.clone(),
        }),
    );

    McpEntryPlan {
        target: target.name.clone(),
        agent: target.agent.clone(),
        path: mcp_path.to_path_buf(),
        name: name.to_string(),
        kind: McpChangeKind::Update,
        reason: None,
        migrates_legacy: false,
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
    "parked untouched: target home or account is no longer active in this environment".to_string()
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
