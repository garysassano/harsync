//! Strictly read-only, signal-only health and environment diagnostics for
//! `harsync doctor`.

use std::path::Path;

use serde::Serialize;

use crate::bundles::{compute_dir_file_hashes, hash_mcp_server, selection_fingerprint};
use crate::config::{Config, SchemaHeaderStatus, check_schema_header};
use crate::engine::plan_sync;
use crate::instructions::InstructionAction;
use crate::mcp::live::{FindingLevel, check_mcp_static};
use crate::paths::{Env, expand_home};
use crate::resolve::EnvNotice;
use crate::skills::{SkillEntryAction, SourceWarning};
use crate::state::StateStore;

/// Severity level for a [`DoctorFinding`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DoctorSeverity {
    /// Informational note (e.g. pending sync or intentional profile env shadowing).
    Info,
    /// Actionable warning that does not block sync.
    Warning,
    /// Error that must be fixed before sync or MCP servers will work properly.
    Error,
}

/// One diagnostic finding emitted by [`run_doctor`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DoctorFinding {
    /// Finding severity.
    pub severity: DoctorSeverity,
    /// Subsystem area (`config`, `env`, `state`, `skills`, `instructions`, `mcp`, `bundles`).
    pub area: String,
    /// Optional target, server, or bundle name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Actionable human-readable diagnostic message.
    pub message: String,
}

/// Aggregated read-only report returned by [`run_doctor`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DoctorReport {
    /// True when `errors == 0`.
    pub ok: bool,
    /// Number of error findings.
    pub errors: usize,
    /// Number of warning findings.
    pub warnings: usize,
    /// Number of informational findings.
    pub infos: usize,
    /// Signal-only list of findings (empty when everything is healthy and in sync).
    pub findings: Vec<DoctorFinding>,
}

impl DoctorReport {
    fn from_findings(findings: Vec<DoctorFinding>) -> Self {
        let mut errors = 0;
        let mut warnings = 0;
        let mut infos = 0;
        for f in &findings {
            match f.severity {
                DoctorSeverity::Error => errors += 1,
                DoctorSeverity::Warning => warnings += 1,
                DoctorSeverity::Info => infos += 1,
            }
        }
        Self {
            ok: errors == 0,
            errors,
            warnings,
            infos,
            findings,
        }
    }
}

/// Runs read-only health and environment diagnostics across config, state,
/// skills, instructions, MCP servers, and bundles.
pub fn run_doctor(
    config_path: &Path,
    store: &StateStore,
    env: &Env,
    version: &str,
) -> anyhow::Result<DoctorReport> {
    let mut findings = Vec::new();

    // 1. Pending crash-recovery journal check (strictly read-only).
    if store.root().join("pending.json").exists() {
        findings.push(DoctorFinding {
            severity: DoctorSeverity::Warning,
            area: "state".into(),
            target: None,
            message: "incomplete MCP write journal (pending.json) present; next `harsync sync` will recover it".into(),
        });
    }

    // 2. Config load & #:schema directive.
    let (config, raw) = match Config::load(config_path) {
        Ok(pair) => pair,
        Err(err) => {
            findings.push(DoctorFinding {
                severity: DoctorSeverity::Error,
                area: "config".into(),
                target: None,
                message: format!("{err:#}"),
            });
            return Ok(DoctorReport::from_findings(findings));
        }
    };

    match check_schema_header(&raw, version) {
        SchemaHeaderStatus::Current => {}
        SchemaHeaderStatus::Missing { suggested } => {
            findings.push(DoctorFinding {
                severity: DoctorSeverity::Info,
                area: "config".into(),
                target: None,
                message: format!("missing schema directive on line 1; add `{suggested}`"),
            });
        }
        SchemaHeaderStatus::Outdated { suggested, .. } => {
            findings.push(DoctorFinding {
                severity: DoctorSeverity::Info,
                area: "config".into(),
                target: None,
                message: format!("outdated schema directive; update line 1 to `{suggested}`"),
            });
        }
    }

    // 3. Load state read-only and compute full sync plan.
    let state = match store.load_readonly() {
        Ok(s) => s,
        Err(err) => {
            findings.push(DoctorFinding {
                severity: DoctorSeverity::Error,
                area: "state".into(),
                target: None,
                message: format!("{err:#}"),
            });
            return Ok(DoctorReport::from_findings(findings));
        }
    };

    let plan = match plan_sync(&config, store, env, None, &[]) {
        Ok(p) => p,
        Err(err) => {
            findings.push(DoctorFinding {
                severity: DoctorSeverity::Error,
                area: "resolve".into(),
                target: None,
                message: format!("{err:#}"),
            });
            return Ok(DoctorReport::from_findings(findings));
        }
    };

    // 4. Environment notices (profile shadowing & undeclared redirects).
    for notice in &plan.resolution.notices {
        match notice {
            EnvNotice::ShadowedByProfile {
                env_var,
                agent,
                profile,
                default_path,
            } => {
                findings.push(DoctorFinding {
                    severity: DoctorSeverity::Info,
                    area: "env".into(),
                    target: Some(agent.clone()),
                    message: format!(
                        "{env_var} points at declared profile '{profile}'; '{agent}' continues syncing {}",
                        default_path.display()
                    ),
                });
            }
            EnvNotice::UndeclaredRedirect {
                env_var,
                agent,
                redirected_path,
                default_path,
                hint,
            } => {
                findings.push(DoctorFinding {
                    severity: DoctorSeverity::Warning,
                    area: "env".into(),
                    target: Some(agent.clone()),
                    message: format!(
                        "{env_var} redirects '{agent}' to {} instead of {}; {hint}",
                        redirected_path.display(),
                        default_path.display()
                    ),
                });
            }
        }
    }

    // 5. Skills diagnostics.
    if let Some(sp) = &plan.skills {
        if !sp.discovery.source_dir.is_dir() {
            findings.push(DoctorFinding {
                severity: DoctorSeverity::Warning,
                area: "skills".into(),
                target: None,
                message: format!(
                    "skills source directory does not exist: {}",
                    sp.discovery.source_dir.display()
                ),
            });
        }
        for warn in &sp.discovery.warnings {
            let (sev, msg) = match warn {
                SourceWarning::UnavailableSourceLink { name, reason } => (
                    DoctorSeverity::Warning,
                    format!("source symlink '{name}' is unavailable: {reason}"),
                ),
                SourceWarning::RefusedSourceLink { name, reason } => (
                    DoctorSeverity::Warning,
                    format!("source symlink '{name}' refused: {reason}"),
                ),
                SourceWarning::EmptySkillDir { name } => (
                    DoctorSeverity::Warning,
                    format!("skill directory '{name}' has no SKILL.md"),
                ),
            };
            findings.push(DoctorFinding {
                severity: sev,
                area: "skills".into(),
                target: None,
                message: msg,
            });
        }
        for overlap in &sp.overlaps {
            findings.push(DoctorFinding {
                severity: DoctorSeverity::Warning,
                area: "skills".into(),
                target: Some(overlap.target.clone()),
                message: format!(
                    "overlaps '{}' at {}: {}",
                    overlap.other_target,
                    overlap.path.display(),
                    overlap.reason
                ),
            });
        }
        for col in &sp.name_collisions {
            findings.push(DoctorFinding {
                severity: DoctorSeverity::Warning,
                area: "skills".into(),
                target: None,
                message: format!(
                    "duplicate SKILL.md frontmatter name '{}' in skills: {}",
                    col.frontmatter_name,
                    col.skills.join(", ")
                ),
            });
        }
        for tp in &sp.targets {
            if tp.disabled {
                continue;
            }
            let mut pending = 0usize;
            for entry in &tp.entries {
                match entry {
                    SkillEntryAction::Link { .. }
                    | SkillEntryAction::Relink { .. }
                    | SkillEntryAction::Prune { .. } => pending += 1,
                    SkillEntryAction::ConflictLocal { name, reason, .. } => {
                        findings.push(DoctorFinding {
                            severity: DoctorSeverity::Warning,
                            area: "skills".into(),
                            target: Some(tp.target.clone()),
                            message: format!(
                                "local conflict on skill '{name}': {reason} (use `harsync sync --force` to overwrite)"
                            ),
                        });
                    }
                    SkillEntryAction::Unchanged { .. }
                    | SkillEntryAction::KeepLocal { .. }
                    | SkillEntryAction::KeepForeignBroken { .. } => {}
                }
            }
            if pending > 0 {
                findings.push(DoctorFinding {
                    severity: DoctorSeverity::Info,
                    area: "skills".into(),
                    target: Some(tp.target.clone()),
                    message: format!("{pending} skill change(s) pending; run `harsync sync`"),
                });
            }
        }
    }

    // 6. Instructions diagnostics.
    if let Some(ip) = &plan.instructions {
        if config.instructions.is_some() && !ip.source_file.is_file() {
            findings.push(DoctorFinding {
                severity: DoctorSeverity::Warning,
                area: "instructions".into(),
                target: None,
                message: format!(
                    "instructions source file does not exist: {}",
                    ip.source_file.display()
                ),
            });
        }
        for action in &ip.actions {
            match action {
                InstructionAction::SkipDirectory {
                    target,
                    target_path,
                } => {
                    findings.push(DoctorFinding {
                        severity: DoctorSeverity::Warning,
                        area: "instructions".into(),
                        target: Some(target.clone()),
                        message: format!(
                            "directory blocks instruction file at {}",
                            target_path.display()
                        ),
                    });
                }
                InstructionAction::DriftBackupAndLink {
                    target,
                    target_path,
                    ..
                } => {
                    findings.push(DoctorFinding {
                        severity: DoctorSeverity::Warning,
                        area: "instructions".into(),
                        target: Some(target.clone()),
                        message: format!(
                            "instruction link drifted at {}; run `harsync sync` to back up and re-link",
                            target_path.display()
                        ),
                    });
                }
                InstructionAction::Link { target, .. }
                | InstructionAction::BackupAndLink { target, .. } => {
                    findings.push(DoctorFinding {
                        severity: DoctorSeverity::Info,
                        area: "instructions".into(),
                        target: Some(target.clone()),
                        message: "global instructions not linked yet; run `harsync sync`".into(),
                    });
                }
                InstructionAction::Restore { target, .. } => {
                    findings.push(DoctorFinding {
                        severity: DoctorSeverity::Info,
                        area: "instructions".into(),
                        target: Some(target.clone()),
                        message: "removed instruction target awaiting restore; run `harsync sync`"
                            .into(),
                    });
                }
                InstructionAction::Disabled { .. } | InstructionAction::Unchanged { .. } => {}
            }
        }
    }

    // 7. MCP static checks + parked entries.
    let mcp_check = check_mcp_static(&config, &plan.resolution, &state, env, &[])?;
    for srv in &mcp_check.servers {
        for f in &srv.findings {
            let sev = match f.level {
                FindingLevel::Info => DoctorSeverity::Info,
                FindingLevel::Warning => DoctorSeverity::Warning,
                FindingLevel::Error => DoctorSeverity::Error,
            };
            let label = match &f.target {
                Some(t) => format!("{}:{t}", srv.name),
                None => srv.name.clone(),
            };
            findings.push(DoctorFinding {
                severity: sev,
                area: "mcp".into(),
                target: Some(label),
                message: f.message.clone(),
            });
        }
    }
    if let Some(mp) = &plan.mcp {
        for parked in &mp.parked {
            findings.push(DoctorFinding {
                severity: DoctorSeverity::Warning,
                area: "mcp".into(),
                target: Some(format!("{}:{}", parked.target, parked.name)),
                message: format!(
                    "parked untouched at {}: {}",
                    parked.path.display(),
                    parked.reason
                ),
            });
        }
    }

    // 8. Bundles local state & drift checks (strictly offline/read-only).
    let skills_root = config
        .skills
        .as_ref()
        .map(|s| expand_home(&s.source, &env.home));
    for (name, bcfg) in &config.bundles {
        let Some(rec) = state.bundles.get(name) else {
            findings.push(DoctorFinding {
                severity: DoctorSeverity::Info,
                area: "bundles".into(),
                target: Some(name.clone()),
                message: "bundle declared but not unpacked yet; run `harsync bundle update`".into(),
            });
            continue;
        };
        if !rec.selection.is_empty() && rec.selection != selection_fingerprint(bcfg) {
            findings.push(DoctorFinding {
                severity: DoctorSeverity::Warning,
                area: "bundles".into(),
                target: Some(name.clone()),
                message: "bundle selection changed in config.toml; run `harsync bundle update`"
                    .into(),
            });
        }
        if let Some(root) = &skills_root {
            for (rel_path, recorded_hashes) in &rec.skills {
                let dest = root.join(rel_path);
                if !dest.exists() {
                    findings.push(DoctorFinding {
                        severity: DoctorSeverity::Warning,
                        area: "bundles".into(),
                        target: Some(name.clone()),
                        message: format!(
                            "unpacked skill '{rel_path}' missing from {}; run `harsync bundle update`",
                            root.display()
                        ),
                    });
                } else if let Ok(cur_hashes) = compute_dir_file_hashes(&dest)
                    && &cur_hashes != recorded_hashes
                {
                    findings.push(DoctorFinding {
                        severity: DoctorSeverity::Warning,
                        area: "bundles".into(),
                        target: Some(name.clone()),
                        message: format!("unpacked skill '{rel_path}' has local modifications"),
                    });
                }
            }
        }
        for (mcp_name, recorded_hash) in &rec.mcps {
            match config.mcp.as_ref().and_then(|m| m.servers.get(mcp_name)) {
                None => {
                    findings.push(DoctorFinding {
                        severity: DoctorSeverity::Warning,
                        area: "bundles".into(),
                        target: Some(name.clone()),
                        message: format!(
                            "bundle MCP server '{mcp_name}' is missing from [mcp.servers]"
                        ),
                    });
                }
                Some(srv) if &hash_mcp_server(srv) != recorded_hash => {
                    findings.push(DoctorFinding {
                        severity: DoctorSeverity::Warning,
                        area: "bundles".into(),
                        target: Some(name.clone()),
                        message: format!(
                            "bundle MCP server '{mcp_name}' has local modifications in config.toml"
                        ),
                    });
                }
                Some(_) => {}
            }
        }
    }

    Ok(DoctorReport::from_findings(findings))
}
