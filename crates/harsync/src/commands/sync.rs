//! `init`, `apply`, `diff` and `status`.

use std::path::Path;
use std::process::ExitCode;

use harsync_core::engine::{SyncOptions, build_status, plan_sync, render_starter_config, run_sync};
use harsync_core::files::{Access, atomic_write};
use harsync_core::instructions::InstructionAction;
use harsync_core::mcp::plan::{McpChangeKind, McpEntryPlan, ResolutionSpec};
use harsync_core::skills::SkillEntryAction;
use harsync_core::{Code, Coded, Env};
use serde::Serialize;

use super::Session;
use crate::VERSION;
use crate::cli::{Cli, Scope};
use crate::output::{out, outln, print_json, print_notices, print_parked};

pub fn init(args: &Cli, write: bool, force: bool) -> anyhow::Result<ExitCode> {
    let env = Env::from_process()?;
    let starter = render_starter_config(&env, VERSION);
    let target_path = env.config_path(args.config.as_deref());

    if write {
        if target_path.exists() && !force {
            return Err(anyhow::Error::new(
                Coded::new(
                    Code::Conflict,
                    format!(
                        "{} already exists; pass --force to overwrite",
                        target_path.display()
                    ),
                )
                .with("path", target_path.display().to_string()),
            ));
        }
        atomic_write(&target_path, starter.toml.as_bytes(), Access::Shared)?;
        if args.json {
            #[derive(Serialize)]
            struct InitWritten {
                written: bool,
                path: String,
                detected_harnesses: Vec<String>,
            }
            print_json(&InitWritten {
                written: true,
                path: target_path.display().to_string(),
                detected_harnesses: starter.detected_harnesses,
            })?;
        } else {
            outln!("Wrote {}", target_path.display());
            if !starter.detected_harnesses.is_empty() {
                outln!(
                    "Detected harnesses: {}",
                    starter.detected_harnesses.join(", ")
                );
            }
            outln!("Next: review the file and run `harsync apply --dry-run`.");
        }
    } else if args.json {
        print_json(&starter)?;
    } else {
        out!("{}", starter.toml);
    }
    Ok(ExitCode::SUCCESS)
}

pub fn apply(
    args: &Cli,
    dry_run: bool,
    only: Option<Scope>,
    raw_resolutions: &[String],
    force: bool,
) -> anyhow::Result<ExitCode> {
    let Session { env, cfg, store } = Session::load(args)?;

    let resolutions: Vec<ResolutionSpec> = raw_resolutions
        .iter()
        .map(|raw| ResolutionSpec::parse(raw))
        .collect::<anyhow::Result<_>>()?;

    let opts = SyncOptions {
        dry_run,
        only: only.map(Into::into),
        resolutions,
        force,
    };

    let report = run_sync(&cfg, &store, &env, &opts)?;

    if args.json {
        print_json(&report)?;
    } else {
        let prefix = if report.dry_run { "Dry run" } else { "Applied" };
        let mut lines = Vec::new();
        if let Some(s) = &report.skills {
            lines.push(format!(
                "  skills: {} linked, {} relinked, {} pruned, {} unchanged{}",
                s.linked,
                s.relinked,
                s.pruned,
                s.unchanged,
                if s.skipped_conflicts > 0 {
                    format!(", {} conflict(s)", s.skipped_conflicts)
                } else {
                    String::new()
                }
            ));
        }
        if let Some(i) = &report.instructions {
            let mut summary = format!(
                "  instructions: {} linked, {} backed up & linked, {} restored, {} unchanged",
                i.linked, i.replaced_with_backup, i.restored, i.unchanged
            );
            if i.disabled > 0 {
                summary.push_str(&format!(", {} disabled in config", i.disabled));
            }
            if i.skipped > 0 {
                summary.push_str(&format!(
                    ", {} skipped (a directory is in the way; see `harsync diff`)",
                    i.skipped
                ));
            }
            if i.pointer_files > 0 {
                summary.push_str(&format!(
                    " ({} with a pointer file, because Windows did not permit a symlink)",
                    i.pointer_files
                ));
            }
            lines.push(summary);
        }
        if let Some(m) = &report.mcp {
            let mut summary = format!(
                "  mcp: {} added, {} updated, {} removed, {} adopted, {} unchanged",
                m.added, m.updated, m.removed, m.adopted, m.unchanged
            );
            if !m.backup_ids.is_empty() {
                summary.push_str(&format!(" (backups: {})", m.backup_ids.join(", ")));
            }
            lines.push(summary);
        }
        outln!("{prefix}:");
        for line in lines {
            outln!("{line}");
        }
        print_notices(&report.notices);
        print_parked(&report.parked);
    }
    Ok(ExitCode::SUCCESS)
}

pub fn diff(args: &Cli, only: Option<Scope>) -> anyhow::Result<ExitCode> {
    let Session { env, cfg, store } = Session::load(args)?;
    let plan = plan_sync(&cfg, &store, &env, only.map(Into::into), &[])?;
    let report = plan.to_diff_report(false);
    if args.json {
        print_json(&report)?;
        return Ok(ExitCode::SUCCESS);
    }

    let mut lines = Vec::new();
    for target in report.skills.iter().flat_map(|plan| &plan.targets) {
        lines.extend(
            target
                .entries
                .iter()
                .filter_map(|entry| skill_line(&target.target, entry)),
        );
    }
    if let Some(plan) = &report.instructions {
        lines.extend(
            plan.actions
                .iter()
                .filter_map(|action| instruction_line(&plan.source_file, action)),
        );
    }
    lines.extend(report.mcp_changes.iter().filter_map(mcp_line));

    if lines.is_empty() {
        lines.push("No changes.".to_string());
    }
    for line in lines {
        outln!("{line}");
    }
    print_notices(&report.notices);
    print_parked(&report.parked);
    Ok(ExitCode::SUCCESS)
}

fn skill_line(target: &str, entry: &SkillEntryAction) -> Option<String> {
    Some(match entry {
        SkillEntryAction::Link { name, source_path } => {
            format!("+ skill {target}:{name} -> {}", source_path.display())
        }
        SkillEntryAction::Relink { name, source_path } => {
            format!("~ skill {target}:{name} -> {}", source_path.display())
        }
        SkillEntryAction::Prune { name, reason } => format!("- skill {target}:{name} ({reason})"),
        SkillEntryAction::ConflictLocal { name, reason, .. } => {
            format!("! skill {target}:{name} conflict: {reason}")
        }
        SkillEntryAction::Unchanged { .. }
        | SkillEntryAction::KeepLocal { .. }
        | SkillEntryAction::KeepForeignBroken { .. } => return None,
    })
}

/// Whether Windows permits a symlink shows only when harsync tries to create one.
const POINTER_NOTE: &str = if cfg!(windows) {
    "; a pointer file if Windows does not permit a symlink"
} else {
    ""
};

fn instruction_line(source: &Path, action: &InstructionAction) -> Option<String> {
    let (sign, target, path, note) = match action {
        InstructionAction::Link {
            target,
            target_path,
        } => (
            '+',
            target,
            target_path,
            format!("source {}{POINTER_NOTE}", source.display()),
        ),
        InstructionAction::Repoint {
            target,
            target_path,
        } => (
            '~',
            target,
            target_path,
            "pointer file is out of date".to_string(),
        ),
        InstructionAction::BackupAndLink {
            target,
            target_path,
            ..
        } => (
            '~',
            target,
            target_path,
            format!("backup existing, then link{POINTER_NOTE}"),
        ),
        InstructionAction::DriftBackupAndLink {
            target,
            target_path,
            ..
        } => (
            '~',
            target,
            target_path,
            format!("drifted: backup and re-link{POINTER_NOTE}"),
        ),
        InstructionAction::Restore {
            target,
            target_path,
        } => (
            '-',
            target,
            target_path,
            "restore pre-attach origin".to_string(),
        ),
        InstructionAction::SkipDirectory {
            target,
            target_path,
        } => {
            return Some(format!(
                "! instructions {target} skipped: directory at {}",
                target_path.display()
            ));
        }
        InstructionAction::Disabled { .. } | InstructionAction::Unchanged { .. } => return None,
    };
    Some(format!(
        "{sign} instructions {target} -> {} ({note})",
        path.display()
    ))
}

fn mcp_line(change: &McpEntryPlan) -> Option<String> {
    let entry = format!("{}:{}", change.target, change.name);
    let detail = change
        .reason
        .as_deref()
        .map(|reason| format!(" ({reason})"))
        .unwrap_or_default();
    Some(match change.kind {
        McpChangeKind::Add => format!("+ mcp {entry}{detail}"),
        McpChangeKind::Update if change.migrates_legacy => {
            format!("~ mcp {entry} [migrate legacy]{detail}")
        }
        McpChangeKind::Update => format!("~ mcp {entry}{detail}"),
        McpChangeKind::Remove => format!("- mcp {entry}{detail}"),
        McpChangeKind::Adopt => format!("= mcp {entry} (adopt existing entry)"),
        McpChangeKind::Conflict => format!("! mcp {entry} conflict{detail}"),
        McpChangeKind::Unchanged => return None,
    })
}

pub fn status(args: &Cli) -> anyhow::Result<ExitCode> {
    let Session { env, cfg, store } = Session::load(args)?;

    let report = build_status(&cfg, &store, &env)?;

    if args.json {
        print_json(&report)?;
        return Ok(ExitCode::SUCCESS);
    }

    let rows: Vec<(String, &str, &str, &str)> = report
        .harnesses
        .iter()
        .map(|row| {
            let label = if row.is_profile {
                format!("{} ({})", row.name, row.agent)
            } else {
                row.name.clone()
            };
            (
                label,
                row.skills.as_str(),
                row.instructions.as_str(),
                row.mcp.as_str(),
            )
        })
        .collect();

    let w_harness = width("HARNESS", rows.iter().map(|r| r.0.as_str()));
    let w_skills = width("SKILLS", rows.iter().map(|r| r.1));
    let w_instr = width("INSTRUCTIONS", rows.iter().map(|r| r.2));

    outln!(
        "{:<w_harness$}{:<w_skills$}{:<w_instr$}MCP",
        "HARNESS",
        "SKILLS",
        "INSTRUCTIONS"
    );
    for (label, skills, instr, mcp) in &rows {
        outln!("{label:<w_harness$}{skills:<w_skills$}{instr:<w_instr$}{mcp}");
    }

    if !report.mcp_servers.is_empty() {
        let total_tokens: usize = report
            .mcp_servers
            .iter()
            .filter_map(|s| s.cached_tokens)
            .sum();
        outln!();
        if total_tokens > 0 {
            outln!(
                "MCP servers ({}, ~{} tokens cached):",
                report.mcp_servers.len(),
                total_tokens
            );
        } else {
            outln!("MCP servers ({}):", report.mcp_servers.len());
        }
        let w_name = width(
            "            ",
            report.mcp_servers.iter().map(|s| s.name.as_str()),
        );
        for srv in &report.mcp_servers {
            let prov = if srv.provenance == "user" {
                String::new()
            } else {
                format!(" [{}]", srv.provenance)
            };
            let cost = match (srv.cached_tools, srv.cached_tokens) {
                (Some(tools), Some(tokens)) => format!(" [{tools} tools, ~{tokens} tokens]"),
                _ => String::new(),
            };
            outln!(
                "  {:<w_name$}{:<17}targets={}{}{}",
                srv.name,
                srv.transport,
                srv.targets.join(","),
                prov,
                cost
            );
        }
    }

    if !report.bundles.is_empty() {
        outln!();
        outln!("Bundles ({}):", report.bundles.len());
        for b in &report.bundles {
            let rev = b
                .commit
                .as_deref()
                .map(|c| &c[..c.len().min(8)])
                .unwrap_or("not installed");
            outln!(
                "  {:<18} rev={:<13} skills={} mcp={}",
                b.name,
                rev,
                b.skills,
                b.mcps
            );
        }
    }

    print_notices(&report.notices);
    print_parked(&report.parked);

    Ok(ExitCode::SUCCESS)
}

/// Width of a column that fits its heading and every value, plus a gap.
fn width<'a>(heading: &str, values: impl Iterator<Item = &'a str>) -> usize {
    values
        .map(str::len)
        .fold(heading.len(), |widest, len| widest.max(len))
        + 2
}
