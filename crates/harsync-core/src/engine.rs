//! Top-level orchestration engine for `harsync`: Plan -> Validate -> Apply
//! across skills, global instructions, and MCP servers, plus read-only status
//! summaries, portable `mcp.json` export, and starter config generation.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::Serialize;
use serde_json::{Map, Value};

use crate::config::{Config, EnvValue, McpTransport, schema_directive};
use crate::harnesses;
use crate::instructions::{
    InstructionAction, InstructionsApplyReport, InstructionsPlan, apply_instructions,
    plan_instructions,
};
use crate::mcp::apply::{McpApplyReport, apply_mcp};
use crate::mcp::plan::{
    McpChangeKind, McpEntryPlan, McpPlan, ParkedNotice, ResolutionSpec, plan_mcp,
};
use crate::mcp::render::validate_server_for_client;
use crate::paths::{Env, expand_home, fold_home};
use crate::resolve::{EnvNotice, Resolution, resolve_targets};
use crate::skills::{SkillEntryAction, SkillsApplyReport, SkillsPlan, apply_skills, plan_skills};
use crate::state::{State, StateStore};
use crate::{Code, Coded};

/// Resource subset filter for `sync` and `diff`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceScope {
    /// Skill symlinks only.
    Skills,
    /// Global instruction files only.
    Instructions,
    /// Native MCP server configurations only.
    Mcp,
}

impl ResourceScope {
    fn includes_skills(only: Option<Self>) -> bool {
        matches!(only, None | Some(Self::Skills))
    }

    fn includes_instructions(only: Option<Self>) -> bool {
        matches!(only, None | Some(Self::Instructions))
    }

    fn includes_mcp(only: Option<Self>) -> bool {
        matches!(only, None | Some(Self::Mcp))
    }
}

/// Options controlling [`run_sync`].
#[derive(Debug, Default, Clone)]
pub struct SyncOptions {
    /// Preview changes without acquiring the write lock or mutating files.
    pub dry_run: bool,
    /// Optional single-resource filter.
    pub only: Option<ResourceScope>,
    /// Explicit per-entry MCP conflict resolutions (`--resolve <target>:<name>=adopt|replace`).
    pub resolutions: Vec<ResolutionSpec>,
    /// Overwrite local skill entries when conflicting.
    pub force: bool,
}

/// Complete read-only sync plan across selected resources.
#[derive(Debug, Clone)]
pub struct SyncPlan {
    /// Resolved target paths and environment notices.
    pub resolution: Resolution,
    /// Planned skill link operations, if in scope and configured.
    pub skills: Option<SkillsPlan>,
    /// Planned global instruction operations, if in scope and configured.
    pub instructions: Option<InstructionsPlan>,
    /// Planned MCP server operations, if in scope.
    pub mcp: Option<McpPlan>,
}

impl SyncPlan {
    /// Returns true if applying this plan (with `force`) would mutate any native files.
    pub fn has_changes(&self, force: bool) -> bool {
        let skills_changed = self
            .skills
            .as_ref()
            .is_some_and(|p| p.targets.iter().any(|t| t.has_changes(force)));
        let instr_changed = self
            .instructions
            .as_ref()
            .is_some_and(InstructionsPlan::has_changes);
        let mcp_changed = self.mcp.as_ref().is_some_and(|p| {
            p.changes.iter().any(|c| {
                matches!(
                    c.kind,
                    McpChangeKind::Add | McpChangeKind::Update | McpChangeKind::Remove
                )
            })
        });
        skills_changed || instr_changed || mcp_changed
    }

    /// Returns true if any MCP entry has an unresolved conflict.
    pub fn has_conflicts(&self) -> bool {
        self.mcp.as_ref().is_some_and(McpPlan::has_conflicts)
    }

    /// Returns a JSON-serializable summary of this plan for `harsync diff --json`.
    pub fn to_diff_report(&self, force: bool) -> DiffReport {
        let mcp_changes = self
            .mcp
            .as_ref()
            .map(|p| p.changes.clone())
            .unwrap_or_default();
        let parked = self
            .mcp
            .as_ref()
            .map(|p| p.parked.clone())
            .unwrap_or_default();
        DiffReport {
            has_changes: self.has_changes(force),
            has_conflicts: self.has_conflicts(),
            notices: self.resolution.notices.clone(),
            skills: self.skills.clone(),
            instructions: self.instructions.clone(),
            mcp_changes,
            parked,
        }
    }
}

/// Serializable diff report for `harsync diff --json`.
#[derive(Debug, Clone, Serialize)]
pub struct DiffReport {
    /// Whether any filesystem changes are pending.
    pub has_changes: bool,
    /// Whether any MCP conflict blocks apply without `--resolve`.
    pub has_conflicts: bool,
    /// Environment-variable shadowing or redirect notices.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notices: Vec<EnvNotice>,
    /// Planned skill operations.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skills: Option<SkillsPlan>,
    /// Planned instruction operations.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<InstructionsPlan>,
    /// Planned MCP entry changes.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub mcp_changes: Vec<McpEntryPlan>,
    /// Parked MCP entries left untouched on disk.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub parked: Vec<ParkedNotice>,
}

/// Summary report returned by [`run_sync`].
#[derive(Debug, Clone, Serialize)]
pub struct SyncApplyReport {
    /// True when executed with `--dry-run` (no files were written).
    pub dry_run: bool,
    /// Skill sync summary, if in scope.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skills: Option<SkillsApplyReport>,
    /// Global instruction sync summary, if in scope.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<InstructionsApplyReport>,
    /// MCP server sync summary, if in scope.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp: Option<McpApplyReport>,
    /// Environment notices detected during target resolution.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notices: Vec<EnvNotice>,
    /// Parked MCP entries left untouched on disk.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub parked: Vec<ParkedNotice>,
}

/// Builds a strictly read-only [`SyncPlan`] across the requested scope.
pub fn plan_sync(
    config: &Config,
    store: &StateStore,
    env: &Env,
    only: Option<ResourceScope>,
    resolutions: &[ResolutionSpec],
) -> anyhow::Result<SyncPlan> {
    let state = store.load_readonly()?;
    plan_sync_with_state(config, store, &state, env, only, resolutions)
}

fn plan_sync_with_state(
    config: &Config,
    store: &StateStore,
    state: &State,
    env: &Env,
    only: Option<ResourceScope>,
    resolutions: &[ResolutionSpec],
) -> anyhow::Result<SyncPlan> {
    let resolution = resolve_targets(config, env)?;
    let backups_root = store.root().join("backups");

    let skills = if ResourceScope::includes_skills(only) {
        plan_skills(config, &resolution, state, env)?
    } else {
        None
    };

    let instructions = if ResourceScope::includes_instructions(only) {
        plan_instructions(config, &resolution, state, &backups_root, env)?
    } else {
        None
    };

    let mcp = if ResourceScope::includes_mcp(only) {
        Some(plan_mcp(config, &resolution, state, resolutions)?)
    } else {
        None
    };

    Ok(SyncPlan {
        resolution,
        skills,
        instructions,
        mcp,
    })
}

/// Runs Plan -> Validate -> Apply across selected scopes (or previews when `opts.dry_run`).
pub fn run_sync(
    config: &Config,
    store: &StateStore,
    env: &Env,
    opts: &SyncOptions,
) -> anyhow::Result<SyncApplyReport> {
    if opts.dry_run {
        let plan = plan_sync(config, store, env, opts.only, &opts.resolutions)?;
        return Ok(project_dry_run_report(&plan, opts.force));
    }

    let lock = store.try_lock()?;
    let mut state = store.recover_and_load(&lock)?;
    let plan = plan_sync_with_state(config, store, &state, env, opts.only, &opts.resolutions)?;

    // Validate before mutating anything so MCP conflicts fail cleanly without partial writes.
    if let Some(mcp_plan) = &plan.mcp
        && mcp_plan.has_conflicts()
    {
        let conflicting: Vec<String> = mcp_plan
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

    let backups_root = store.root().join("backups");

    let skills_report = match &plan.skills {
        Some(skills_plan) => Some(apply_skills(skills_plan, &mut state, opts.force)?),
        None => None,
    };

    let instructions_report = match &plan.instructions {
        Some(instr_plan) => Some(apply_instructions(instr_plan, &mut state, &backups_root)?),
        None => None,
    };

    let mcp_report = match &plan.mcp {
        Some(mcp_plan) => Some(apply_mcp(mcp_plan, store, &lock, &mut state)?),
        None => None,
    };

    store.save_state(&lock, &state)?;

    let parked = plan.mcp.map(|p| p.parked).unwrap_or_default();

    Ok(SyncApplyReport {
        dry_run: false,
        skills: skills_report,
        instructions: instructions_report,
        mcp: mcp_report,
        notices: plan.resolution.notices,
        parked,
    })
}

fn project_dry_run_report(plan: &SyncPlan, force: bool) -> SyncApplyReport {
    let skills = plan.skills.as_ref().map(|sp| {
        let mut r = SkillsApplyReport::default();
        for target in &sp.targets {
            if target.disabled {
                continue;
            }
            for entry in &target.entries {
                match entry {
                    SkillEntryAction::Link { .. } => r.linked += 1,
                    SkillEntryAction::Relink { .. } => r.relinked += 1,
                    SkillEntryAction::Prune { .. } => r.pruned += 1,
                    SkillEntryAction::Unchanged { .. } => r.unchanged += 1,
                    SkillEntryAction::ConflictLocal { .. } => {
                        if force {
                            r.relinked += 1;
                        } else {
                            r.skipped_conflicts += 1;
                        }
                    }
                    SkillEntryAction::KeepLocal { .. }
                    | SkillEntryAction::KeepForeignBroken { .. } => {}
                }
            }
        }
        r
    });

    let instructions = plan.instructions.as_ref().map(|ip| {
        let mut r = InstructionsApplyReport::default();
        for action in &ip.actions {
            match action {
                InstructionAction::Link { .. } => r.linked += 1,
                InstructionAction::BackupAndLink { .. }
                | InstructionAction::DriftBackupAndLink { .. } => r.replaced_with_backup += 1,
                InstructionAction::Restore { .. } => r.restored += 1,
                InstructionAction::Unchanged { .. } => r.unchanged += 1,
                InstructionAction::Disabled { .. } | InstructionAction::SkipDirectory { .. } => {
                    r.skipped += 1;
                }
            }
        }
        r
    });

    let mcp = plan.mcp.as_ref().map(|mp| {
        let mut r = McpApplyReport::default();
        for change in &mp.changes {
            match change.kind {
                McpChangeKind::Add => r.added += 1,
                McpChangeKind::Update => r.updated += 1,
                McpChangeKind::Remove => r.removed += 1,
                McpChangeKind::Adopt => r.adopted += 1,
                McpChangeKind::Unchanged => r.unchanged += 1,
                McpChangeKind::Conflict => {}
            }
        }
        r
    });

    let parked = plan
        .mcp
        .as_ref()
        .map(|p| p.parked.clone())
        .unwrap_or_default();

    SyncApplyReport {
        dry_run: true,
        skills,
        instructions,
        mcp,
        notices: plan.resolution.notices.clone(),
        parked,
    }
}

/// One harness row in the `harsync status` matrix.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HarnessStatusRow {
    /// Declared harness or profile name.
    pub name: String,
    /// Built-in agent kind.
    pub agent: String,
    /// True when this entry is an additional profile (`agent` + `config_dir`).
    pub is_profile: bool,
    /// Concise skills status (e.g. `auto-scanned`, `5 synced`, `3 synced (+2 pending)`).
    pub skills: String,
    /// Concise instructions status (e.g. `synced`, `pending`, `drifted`, `disabled`).
    pub instructions: String,
    /// Concise MCP status (e.g. `2 synced`, `1 synced (+1 pending)`, `1 conflict`).
    pub mcp: String,
}

/// Summary row for a configured MCP server in `harsync status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct McpServerStatusRow {
    /// Server name.
    pub name: String,
    /// Transport (`stdio` or `streamable-http`).
    pub transport: String,
    /// Effective harness targets.
    pub targets: Vec<String>,
    /// Cached tool count from last `harsync mcp check --live`, if available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_tools: Option<usize>,
    /// Cached token cost estimate from last `harsync mcp check --live`, if available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_tokens: Option<usize>,
}

/// Summary row for a declared bundle in `harsync status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BundleStatusRow {
    /// Bundle name.
    pub name: String,
    /// Upstream source string.
    pub source: String,
    /// Installed commit SHA (shortened in text view), if installed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// Number of unpacked skills tracked in state.
    pub skills: usize,
    /// Number of unpacked MCP servers tracked in state.
    pub mcps: usize,
}

/// Complete read-only `harsync status` report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StatusReport {
    /// Discovered skills count in `[skills].source`.
    pub skills_source_count: usize,
    /// Per-harness status matrix rows.
    pub harnesses: Vec<HarnessStatusRow>,
    /// Configured MCP servers with cached tool/token stats.
    pub mcp_servers: Vec<McpServerStatusRow>,
    /// Declared bundles and installed state.
    pub bundles: Vec<BundleStatusRow>,
    /// Environment notices.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notices: Vec<EnvNotice>,
    /// Parked MCP entries.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub parked: Vec<ParkedNotice>,
}

/// Builds a strictly read-only [`StatusReport`] across all declared harnesses.
pub fn build_status(
    config: &Config,
    store: &StateStore,
    env: &Env,
) -> anyhow::Result<StatusReport> {
    let state = store.load_readonly()?;
    let cache = store.load_cache();
    let plan = plan_sync_with_state(config, store, &state, env, None, &[])?;

    let skills_source_count = plan
        .skills
        .as_ref()
        .map_or(0, |sp| sp.discovery.skills.len());

    let mut skills_by_target: BTreeMap<String, String> = BTreeMap::new();
    if let Some(sp) = &plan.skills {
        for tp in &sp.targets {
            if tp.disabled {
                let is_auto = plan
                    .resolution
                    .get(&tp.target)
                    .is_some_and(|r| r.skills_auto_scanned);
                skills_by_target.insert(
                    tp.target.clone(),
                    if is_auto {
                        "auto-scanned".to_string()
                    } else {
                        "disabled".to_string()
                    },
                );
                continue;
            }
            let mut synced = 0usize;
            let mut pending = 0usize;
            let mut conflicts = 0usize;
            for entry in &tp.entries {
                match entry {
                    SkillEntryAction::Unchanged { .. } => synced += 1,
                    SkillEntryAction::Link { .. }
                    | SkillEntryAction::Relink { .. }
                    | SkillEntryAction::Prune { .. } => pending += 1,
                    SkillEntryAction::ConflictLocal { .. } => conflicts += 1,
                    SkillEntryAction::KeepLocal { .. }
                    | SkillEntryAction::KeepForeignBroken { .. } => {}
                }
            }
            let label = format_count_status(synced, pending, conflicts);
            skills_by_target.insert(tp.target.clone(), label);
        }
    }

    let mut instr_by_target: BTreeMap<String, String> = BTreeMap::new();
    if let Some(ip) = &plan.instructions {
        for action in &ip.actions {
            match action {
                InstructionAction::Disabled { target } => {
                    instr_by_target.insert(target.clone(), "disabled".into());
                }
                InstructionAction::Unchanged { target, .. } => {
                    instr_by_target.insert(target.clone(), "synced".into());
                }
                InstructionAction::Link { target, .. }
                | InstructionAction::BackupAndLink { target, .. } => {
                    instr_by_target.insert(target.clone(), "pending".into());
                }
                InstructionAction::DriftBackupAndLink { target, .. } => {
                    instr_by_target.insert(target.clone(), "drifted".into());
                }
                InstructionAction::SkipDirectory { target, .. } => {
                    instr_by_target.insert(target.clone(), "blocked (dir)".into());
                }
                InstructionAction::Restore { target, .. } => {
                    instr_by_target.insert(target.clone(), "restore pending".into());
                }
            }
        }
    }

    let mut mcp_counts: BTreeMap<String, (usize, usize, usize)> = BTreeMap::new();
    if let Some(mp) = &plan.mcp {
        for change in &mp.changes {
            let entry = mcp_counts.entry(change.target.clone()).or_default();
            match change.kind {
                McpChangeKind::Unchanged | McpChangeKind::Adopt => entry.0 += 1,
                McpChangeKind::Add | McpChangeKind::Update | McpChangeKind::Remove => entry.1 += 1,
                McpChangeKind::Conflict => entry.2 += 1,
            }
        }
    }

    let mut harness_rows = Vec::new();
    for target in plan.resolution.targets.values() {
        let skills_str = if config.skills.is_none() {
            "-".to_string()
        } else if let Some(s) = skills_by_target.get(&target.name) {
            s.clone()
        } else if target.skills_auto_scanned {
            "auto-scanned".to_string()
        } else if !target.skills_enabled {
            "disabled".to_string()
        } else {
            "0 synced".to_string()
        };

        let instr_str = if config.instructions.is_none() {
            "-".to_string()
        } else if target.instructions_file.is_none() {
            "unsupported".to_string()
        } else if !target.instructions_enabled {
            "disabled".to_string()
        } else {
            instr_by_target
                .get(&target.name)
                .cloned()
                .unwrap_or_else(|| "synced".to_string())
        };

        let mcp_str = if target.mcp_file.is_none() {
            "unsupported".to_string()
        } else if !target.mcp_enabled {
            "disabled".to_string()
        } else if let Some(&(synced, pending, conflicts)) = mcp_counts.get(&target.name) {
            format_count_status(synced, pending, conflicts)
        } else {
            "0 synced".to_string()
        };

        harness_rows.push(HarnessStatusRow {
            name: target.name.clone(),
            agent: target.agent.clone(),
            is_profile: target.is_profile,
            skills: skills_str,
            instructions: instr_str,
            mcp: mcp_str,
        });
    }

    let mut mcp_servers = Vec::new();
    if let Some(mcp_cfg) = &config.mcp {
        for (name, server) in &mcp_cfg.servers {
            let transport = match server.transport {
                Some(McpTransport::StreamableHttp) => "streamable-http",
                Some(McpTransport::Stdio) => "stdio",
                None => {
                    if server.url.is_some() {
                        "streamable-http"
                    } else {
                        "stdio"
                    }
                }
            };
            let targets =
                config.effective_mcp_targets(server.targets.as_deref(), &server.exclude_targets);
            let cached = cache.tool_costs.get(name);
            mcp_servers.push(McpServerStatusRow {
                name: name.clone(),
                transport: transport.to_string(),
                targets,
                cached_tools: cached.map(|c| c.tools),
                cached_tokens: cached.map(|c| c.tokens),
            });
        }
    }

    let mut bundles = Vec::new();
    for (name, bcfg) in &config.bundles {
        let rec = state.bundles.get(name);
        bundles.push(BundleStatusRow {
            name: name.clone(),
            source: bcfg.source.clone(),
            commit: rec.map(|r| r.commit.clone()).filter(|c| !c.is_empty()),
            skills: rec.map_or(0, |r| r.skills.len()),
            mcps: rec.map_or(0, |r| r.mcps.len()),
        });
    }

    let parked = plan.mcp.map(|p| p.parked).unwrap_or_default();

    Ok(StatusReport {
        skills_source_count,
        harnesses: harness_rows,
        mcp_servers,
        bundles,
        notices: plan.resolution.notices,
        parked,
    })
}

fn format_count_status(synced: usize, pending: usize, conflicts: usize) -> String {
    let mut parts = vec![format!("{synced} synced")];
    if pending > 0 {
        parts.push(format!("{pending} pending"));
    }
    if conflicts > 0 {
        parts.push(format!("{conflicts} conflict"));
    }
    parts.join(", ")
}

/// Exports configured MCP servers in standard portable `mcp.json` format
/// (`{"mcpServers": { ... }}`), compatible with Agent Plugins, `mcpfs`, and
/// generic MCP clients.
///
/// Environment references are rendered as `${VAR}` and never expanded to live
/// secret values; plaintext secrets in sensitive keys are rejected.
pub fn export_portable_mcp_json(config: &Config, only_names: &[String]) -> anyhow::Result<Value> {
    let mut servers_map = Map::new();
    let Some(mcp_cfg) = &config.mcp else {
        if let Some(first) = only_names.first() {
            return Err(anyhow::Error::new(
                Coded::new(Code::ConfigInvalid, format!("unknown MCP server '{first}'"))
                    .with("server", first.as_str()),
            ));
        }
        return Ok(serde_json::json!({ "mcpServers": servers_map }));
    };

    for requested in only_names {
        if !mcp_cfg.servers.contains_key(requested) {
            return Err(anyhow::Error::new(
                Coded::new(
                    Code::ConfigInvalid,
                    format!("unknown MCP server '{requested}'"),
                )
                .with("server", requested.as_str()),
            ));
        }
    }

    for (name, server) in &mcp_cfg.servers {
        if !only_names.is_empty() && !only_names.contains(name) {
            continue;
        }
        // Reject plaintext secrets in sensitive env/header keys.
        validate_server_for_client("claude", name, server)?;

        let mut entry = Map::new();
        if let Some(cmd) = &server.command {
            entry.insert("command".into(), Value::String(cmd.clone()));
            if !server.args.is_empty() {
                entry.insert(
                    "args".into(),
                    Value::Array(server.args.iter().cloned().map(Value::String).collect()),
                );
            }
            if !server.env.is_empty() {
                let mut env_obj = Map::new();
                for (k, v) in &server.env {
                    let rendered = match v {
                        EnvValue::Literal(s) => s.clone(),
                        EnvValue::FromEnv { from_env } => format!("${{{from_env}}}"),
                    };
                    env_obj.insert(k.clone(), Value::String(rendered));
                }
                entry.insert("env".into(), Value::Object(env_obj));
            }
        } else if let Some(url) = &server.url {
            entry.insert("type".into(), Value::String("http".into()));
            entry.insert("url".into(), Value::String(url.clone()));
            let mut headers_obj = Map::new();
            for (k, v) in &server.headers {
                let rendered = match v {
                    EnvValue::Literal(s) => s.clone(),
                    EnvValue::FromEnv { from_env } => format!("${{{from_env}}}"),
                };
                headers_obj.insert(k.clone(), Value::String(rendered));
            }
            if let Some(var) = &server.bearer_token_env {
                headers_obj.insert(
                    "Authorization".into(),
                    Value::String(format!("Bearer ${{{var}}}")),
                );
            }
            if !headers_obj.is_empty() {
                entry.insert("headers".into(), Value::Object(headers_obj));
            }
        }
        servers_map.insert(name.clone(), Value::Object(entry));
    }

    Ok(serde_json::json!({ "mcpServers": servers_map }))
}

/// Starter configuration generated by `harsync init`.
#[derive(Debug, Clone, Serialize)]
pub struct StarterConfig {
    /// Built-in harnesses detected on this machine.
    pub detected_harnesses: Vec<String>,
    /// Whether `~/.agents/skills` already exists on disk.
    pub has_skills_dir: bool,
    /// Whether `~/.agents/AGENTS.md` already exists on disk.
    pub has_instructions_file: bool,
    /// Default target config path for `--write`.
    pub default_path: PathBuf,
    /// Rendered TOML configuration text.
    pub toml: String,
}

/// Detects installed harnesses on this machine and renders a clean starter `config.toml`.
pub fn render_starter_config(env: &Env, version: &str) -> StarterConfig {
    let mut detected = Vec::new();
    for spec in harnesses::built_in() {
        let root_dir = if let Some(cfg_dir) = spec.config_dir {
            expand_home(cfg_dir, &env.home)
        } else {
            let skills_path = expand_home(spec.skills_dir, &env.home);
            skills_path.parent().unwrap_or(&skills_path).to_path_buf()
        };
        if root_dir.exists() {
            detected.push(spec.name.to_string());
        }
    }

    let skills_path = env.home.join(".agents").join("skills");
    let instr_path = env.home.join(".agents").join("AGENTS.md");
    let has_skills_dir = skills_path.is_dir();
    let has_instructions_file = instr_path.is_file();

    let mut out = String::new();
    out.push_str(&schema_directive(version));
    out.push('\n');
    out.push('\n');

    out.push_str("[skills]\n");
    out.push_str(&format!(
        "source = {:?}\n",
        fold_home(&skills_path, &env.home)
    ));
    out.push('\n');

    if has_instructions_file {
        out.push_str("[instructions]\n");
        out.push_str(&format!(
            "source = {:?}\n",
            fold_home(&instr_path, &env.home)
        ));
        out.push('\n');
    } else {
        out.push_str("# [instructions]\n");
        out.push_str("# source = \"~/.agents/AGENTS.md\"\n\n");
    }

    if detected.is_empty() {
        out.push_str("# Enable the harnesses you use:\n");
        out.push_str("[harnesses.claude]\n");
        out.push_str("[harnesses.codex]\n");
    } else {
        for name in &detected {
            out.push_str(&format!("[harnesses.{name}]\n"));
        }
    }

    out.push_str(
        "\n# Extra profile example (for mise/direnv per-directory CLAUDE_CONFIG_DIR):\n\
         # [harnesses.claude-work]\n\
         # agent = \"claude\"\n\
         # config_dir = \"~/.claude-work\"\n\
         \n\
         # MCP server example (targets all MCP-enabled harnesses by default):\n\
         # [mcp.servers.docs]\n\
         # command = \"npx\"\n\
         # args = [\"-y\", \"@example/docs-mcp@1.0.0\"]\n",
    );

    StarterConfig {
        detected_harnesses: detected,
        has_skills_dir,
        has_instructions_file,
        default_path: env.config_path(None),
        toml: out,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_portable_mcp_json_uses_env_refs_and_rejects_plaintext_secrets() {
        let cfg = Config::parse(
            r#"
[harnesses.claude]

[mcp.servers.docs]
command = "npx"
args = ["-y", "@example/docs-mcp@1.0.0"]
env = { LOG_LEVEL = "info", API_KEY = { from_env = "DOCS_API_KEY" } }

[mcp.servers.remote]
transport = "streamable-http"
url = "https://mcp.example.com/v1"
bearer_token_env = "REMOTE_TOKEN"
"#,
        )
        .unwrap();

        let exported = export_portable_mcp_json(&cfg, &[]).unwrap();
        assert_eq!(exported["mcpServers"]["docs"]["command"], "npx");
        assert_eq!(
            exported["mcpServers"]["docs"]["env"]["API_KEY"],
            "${DOCS_API_KEY}"
        );
        assert_eq!(
            exported["mcpServers"]["remote"]["headers"]["Authorization"],
            "Bearer ${REMOTE_TOKEN}"
        );

        let filtered = export_portable_mcp_json(&cfg, &["docs".into()]).unwrap();
        assert!(filtered["mcpServers"]["docs"].is_object());
        assert!(filtered["mcpServers"].get("remote").is_none());
    }

    #[test]
    fn starter_config_detects_installed_harnesses_and_parses_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".claude")).unwrap();
        std::fs::create_dir_all(tmp.path().join(".codex")).unwrap();
        std::fs::create_dir_all(tmp.path().join(".agents/skills")).unwrap();
        std::fs::write(tmp.path().join(".agents/AGENTS.md"), "# Global\n").unwrap();

        let env = Env::isolated(tmp.path());
        let starter = render_starter_config(&env, "0.1.0");
        assert!(starter.detected_harnesses.contains(&"claude".to_string()));
        assert!(starter.detected_harnesses.contains(&"codex".to_string()));
        assert!(starter.has_skills_dir);
        assert!(starter.has_instructions_file);

        let parsed = Config::parse(&starter.toml).unwrap();
        assert!(parsed.harnesses.contains_key("claude"));
        assert!(parsed.harnesses.contains_key("codex"));
    }
}
