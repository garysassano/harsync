//! Command-line entrypoint for `harsync`.

pub mod cli;

use std::fs;
use std::io::Read;
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::Context;
use clap::Parser;
use harsync_core::bundles::{
    BundleCheckReport, BundleItemAction, BundleItemReport, discover_source, prune_removed_bundles,
    remove_bundle, sync_bundle,
};
use harsync_core::config::{self, SchemaHeaderStatus};
use harsync_core::doctor::{DoctorSeverity, run_doctor};
use harsync_core::engine::{
    SyncOptions, build_status, export_portable_mcp_json, import_portable_mcp_json, plan_sync,
    render_starter_config, run_sync,
};
use harsync_core::instructions::InstructionAction;
use harsync_core::lockfile::{LockfileSet, resolve_effective_mcp_servers};
use harsync_core::mcp::apply::restore_mcp_backup;
use harsync_core::mcp::backups::list_backups;
use harsync_core::mcp::live::{
    CheckOptions, DEFAULT_LIVE_TIMEOUT, FindingLevel, check_mcp_servers, check_mcp_static,
};
use harsync_core::mcp::plan::{McpChangeKind, ParkedNotice, ResolutionSpec};
use harsync_core::skills::SkillEntryAction;
use harsync_core::state::atomic_write_private;
use harsync_core::{Code, Coded, Config, Env, EnvNotice, StateStore, harnesses, resolve_targets};
use serde::Serialize;

use crate::cli::{BackupsCommand, BundleCommand, Cli, Command, ConfigCommand, McpCommand, Scope};

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Runs the `harsync` command-line program.
pub fn main() -> ExitCode {
    init_tracing();
    let args = Cli::parse();
    match run(&args) {
        Ok(code) => code,
        Err(err) => {
            report_error(&err);
            ExitCode::FAILURE
        }
    }
}

fn init_tracing() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .without_time()
        .try_init();
}

fn run(args: &Cli) -> anyhow::Result<ExitCode> {
    match &args.command {
        Command::Init { write, force } => cmd_init(args, *write, *force),
        Command::Apply {
            dry_run,
            only,
            resolutions,
            force,
        } => cmd_apply(args, *dry_run, *only, resolutions, *force),
        Command::Diff { only } => cmd_diff(args, *only),
        Command::Status => cmd_status(args),
        Command::Doctor => cmd_doctor(args),
        Command::Harnesses => cmd_harnesses(args),
        Command::Mcp { command } => match command {
            McpCommand::Check {
                live,
                accept_tools,
                timeout,
                names,
            } => cmd_mcp_check(args, *live, *accept_tools, *timeout, names),
            McpCommand::Export { names } => cmd_mcp_export(args, names),
            McpCommand::Import { path } => cmd_mcp_import(path),
            McpCommand::Backups { command } => match command {
                BackupsCommand::List => cmd_mcp_backups_list(args),
                BackupsCommand::Restore { id } => cmd_mcp_backups_restore(args, id),
            },
        },
        Command::Bundle { command } => match command {
            BundleCommand::Discover { source, r#ref } => {
                cmd_bundle_discover(args, source, r#ref.as_deref())
            }
            BundleCommand::Check { names } => cmd_bundle_update(args, true, false, names),
            BundleCommand::Update {
                dry_run,
                force,
                names,
            } => cmd_bundle_update(args, *dry_run, *force, names),
            BundleCommand::Remove { force, name } => cmd_bundle_remove(args, *force, name),
            BundleCommand::Prune { dry_run, force } => cmd_bundle_prune(args, *dry_run, *force),
        },
        Command::Config {
            command: ConfigCommand::Check,
        } => cmd_config_check(args),
    }
}

fn cmd_init(args: &Cli, write: bool, force: bool) -> anyhow::Result<ExitCode> {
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
        if let Some(parent) = target_path.parent() {
            fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        }
        atomic_write_private(&target_path, starter.toml.as_bytes())?;
        if args.json {
            #[derive(Serialize)]
            struct InitWritten {
                written: bool,
                path: String,
                detected_harnesses: Vec<String>,
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&InitWritten {
                    written: true,
                    path: target_path.display().to_string(),
                    detected_harnesses: starter.detected_harnesses,
                })?
            );
        } else {
            println!("Wrote {}", target_path.display());
            if !starter.detected_harnesses.is_empty() {
                println!(
                    "Detected harnesses: {}",
                    starter.detected_harnesses.join(", ")
                );
            }
            println!("Next: review the file and run `harsync apply --dry-run`.");
        }
    } else if args.json {
        println!("{}", serde_json::to_string_pretty(&starter)?);
    } else {
        print!("{}", starter.toml);
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_apply(
    args: &Cli,
    dry_run: bool,
    only: Option<Scope>,
    raw_resolutions: &[String],
    force: bool,
) -> anyhow::Result<ExitCode> {
    let env = Env::from_process()?;
    let path = env.config_path(args.config.as_deref());
    let (cfg, _) = Config::load_with_includes(&path, &env)?;
    let store = StateStore::new(env.state_dir());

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
        println!("{}", serde_json::to_string_pretty(&report)?);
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
        println!("{prefix}:");
        for line in lines {
            println!("{line}");
        }
        print_notices(&report.notices);
        print_parked(&report.parked);
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_diff(args: &Cli, only: Option<Scope>) -> anyhow::Result<ExitCode> {
    let env = Env::from_process()?;
    let path = env.config_path(args.config.as_deref());
    let (cfg, _) = Config::load_with_includes(&path, &env)?;
    let store = StateStore::new(env.state_dir());

    let plan = plan_sync(&cfg, &store, &env, only.map(Into::into), &[])?;
    let report = plan.to_diff_report(false);

    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(ExitCode::SUCCESS);
    }

    let mut printed = false;

    if let Some(sp) = &report.skills {
        for tp in &sp.targets {
            if tp.disabled && tp.entries.is_empty() {
                continue;
            }
            for entry in &tp.entries {
                match entry {
                    SkillEntryAction::Link { name, source_path } => {
                        println!(
                            "+ skill {}:{} -> {}",
                            tp.target,
                            name,
                            source_path.display()
                        );
                        printed = true;
                    }
                    SkillEntryAction::Relink { name, source_path } => {
                        println!(
                            "~ skill {}:{} -> {}",
                            tp.target,
                            name,
                            source_path.display()
                        );
                        printed = true;
                    }
                    SkillEntryAction::Prune { name, reason } => {
                        println!("- skill {}:{} ({reason})", tp.target, name);
                        printed = true;
                    }
                    SkillEntryAction::ConflictLocal { name, reason, .. } => {
                        println!("! skill {}:{} conflict: {reason}", tp.target, name);
                        printed = true;
                    }
                    SkillEntryAction::Unchanged { .. }
                    | SkillEntryAction::KeepLocal { .. }
                    | SkillEntryAction::KeepForeignBroken { .. } => {}
                }
            }
        }
    }

    if let Some(ip) = &report.instructions {
        for action in &ip.actions {
            match action {
                InstructionAction::Link {
                    target,
                    target_path,
                } => {
                    println!(
                        "+ instructions {target} -> {} (source {})",
                        target_path.display(),
                        ip.source_file.display()
                    );
                    printed = true;
                }
                InstructionAction::BackupAndLink {
                    target,
                    target_path,
                    ..
                } => {
                    println!(
                        "~ instructions {target} -> {} (backup existing, then link)",
                        target_path.display()
                    );
                    printed = true;
                }
                InstructionAction::DriftBackupAndLink {
                    target,
                    target_path,
                    ..
                } => {
                    println!(
                        "~ instructions {target} -> {} (drifted: backup and re-link)",
                        target_path.display()
                    );
                    printed = true;
                }
                InstructionAction::Restore {
                    target,
                    target_path,
                } => {
                    println!(
                        "- instructions {target} -> {} (restore pre-attach origin)",
                        target_path.display()
                    );
                    printed = true;
                }
                InstructionAction::SkipDirectory {
                    target,
                    target_path,
                } => {
                    println!(
                        "! instructions {target} skipped: directory at {}",
                        target_path.display()
                    );
                    printed = true;
                }
                InstructionAction::Disabled { .. } | InstructionAction::Unchanged { .. } => {}
            }
        }
    }

    for change in &report.mcp_changes {
        let detail = change
            .reason
            .as_deref()
            .map(|r| format!(" ({r})"))
            .unwrap_or_default();
        match change.kind {
            McpChangeKind::Add => {
                println!("+ mcp {}:{}{detail}", change.target, change.name);
                printed = true;
            }
            McpChangeKind::Update => {
                let mig = if change.migrates_legacy {
                    " [migrate legacy]"
                } else {
                    ""
                };
                println!("~ mcp {}:{}{mig}{detail}", change.target, change.name);
                printed = true;
            }
            McpChangeKind::Remove => {
                println!("- mcp {}:{}{detail}", change.target, change.name);
                printed = true;
            }
            McpChangeKind::Adopt => {
                println!(
                    "= mcp {}:{} (adopt existing entry)",
                    change.target, change.name
                );
                printed = true;
            }
            McpChangeKind::Conflict => {
                println!("! mcp {}:{} conflict{detail}", change.target, change.name);
                printed = true;
            }
            McpChangeKind::Unchanged => {}
        }
    }

    if !printed {
        println!("No changes.");
    }
    print_notices(&report.notices);
    print_parked(&report.parked);

    Ok(ExitCode::SUCCESS)
}

fn cmd_status(args: &Cli) -> anyhow::Result<ExitCode> {
    let env = Env::from_process()?;
    let path = env.config_path(args.config.as_deref());
    let (cfg, _) = Config::load_with_includes(&path, &env)?;
    let store = StateStore::new(env.state_dir());

    let report = build_status(&cfg, &store, &env)?;

    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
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

    let w_harness = rows
        .iter()
        .map(|r| r.0.len())
        .max()
        .unwrap_or(0)
        .max("HARNESS".len())
        + 2;
    let w_skills = rows
        .iter()
        .map(|r| r.1.len())
        .max()
        .unwrap_or(0)
        .max("SKILLS".len())
        + 2;
    let w_instr = rows
        .iter()
        .map(|r| r.2.len())
        .max()
        .unwrap_or(0)
        .max("INSTRUCTIONS".len())
        + 2;

    println!(
        "{:<w_harness$}{:<w_skills$}{:<w_instr$}MCP",
        "HARNESS", "SKILLS", "INSTRUCTIONS"
    );
    for (label, skills, instr, mcp) in &rows {
        println!("{label:<w_harness$}{skills:<w_skills$}{instr:<w_instr$}{mcp}");
    }

    if !report.mcp_servers.is_empty() {
        let total_tokens: usize = report
            .mcp_servers
            .iter()
            .filter_map(|s| s.cached_tokens)
            .sum();
        println!();
        if total_tokens > 0 {
            println!(
                "MCP servers ({}, ~{} tokens cached):",
                report.mcp_servers.len(),
                total_tokens
            );
        } else {
            println!("MCP servers ({}):", report.mcp_servers.len());
        }
        let w_name = report
            .mcp_servers
            .iter()
            .map(|s| s.name.len())
            .max()
            .unwrap_or(0)
            .max(12)
            + 2;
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
            println!(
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
        println!();
        println!("Bundles ({}):", report.bundles.len());
        for b in &report.bundles {
            let rev = b
                .commit
                .as_deref()
                .map(|c| &c[..c.len().min(8)])
                .unwrap_or("not installed");
            println!(
                "  {:<18} rev={:<13} skills={} mcp={}",
                b.name, rev, b.skills, b.mcps
            );
        }
    }

    print_notices(&report.notices);
    print_parked(&report.parked);

    Ok(ExitCode::SUCCESS)
}

fn cmd_doctor(args: &Cli) -> anyhow::Result<ExitCode> {
    let env = Env::from_process()?;
    let path = env.config_path(args.config.as_deref());
    let store = StateStore::new(env.state_dir());

    let report = run_doctor(&path, &store, &env, VERSION)?;

    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        if !report.loaded_layers.is_empty() {
            println!("Layers: {}", report.loaded_layers.join(", "));
        }
        if !report.loaded_scopes.is_empty() {
            println!("Scopes: {}", report.loaded_scopes.join(", "));
        }
        if report.findings.is_empty() {
            println!("OK (0 errors, 0 warnings)");
        } else {
            for f in &report.findings {
                let tag = match f.severity {
                    DoctorSeverity::Error => "error",
                    DoctorSeverity::Warning => "warn ",
                    DoctorSeverity::Info => "info ",
                };
                match &f.target {
                    Some(target) => println!("[{tag}] {} ({target}): {}", f.area, f.message),
                    None => println!("[{tag}] {}: {}", f.area, f.message),
                }
            }
            println!(
                "Summary: {} error(s), {} warning(s), {} info",
                report.errors, report.warnings, report.infos
            );
        }
    }

    Ok(if report.ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn cmd_mcp_check(
    args: &Cli,
    live: bool,
    accept_tools: bool,
    timeout_secs: Option<u64>,
    names: &[String],
) -> anyhow::Result<ExitCode> {
    if accept_tools && !live {
        return Err(anyhow::Error::new(Coded::new(
            Code::ConfigInvalid,
            "`--accept-tools` requires `--live`",
        )));
    }

    let env = Env::from_process()?;
    let path = env.config_path(args.config.as_deref());
    let (cfg, _) = Config::load_with_includes(&path, &env)?;
    let resolution = resolve_targets(&cfg, &env)?;
    let store = StateStore::new(env.state_dir());

    let effective_timeout = timeout_secs
        .or_else(|| cfg.settings.as_ref().and_then(|s| s.live_timeout_secs))
        .map(|s| Duration::from_secs(s.max(1)))
        .unwrap_or(DEFAULT_LIVE_TIMEOUT);

    let report = if live {
        let mut state = store.load_readonly()?;
        let mut cache = store.load_cache();
        let opts = CheckOptions {
            live: true,
            accept_tools,
            timeout: effective_timeout,
            names: names.to_vec(),
            client_version: VERSION.to_string(),
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("creating async runtime for live MCP probes")?;
        let rep = rt.block_on(check_mcp_servers(
            &cfg,
            &resolution,
            &mut state,
            &mut cache,
            &env,
            &opts,
        ))?;

        if rep.pins_changed || rep.cache_changed {
            let lock = store.try_lock()?;
            if rep.pins_changed {
                let mut locked_state = store.recover_and_load(&lock)?;
                locked_state.tool_pins = state.tool_pins;
                locked_state.mcp_provenance = state.mcp_provenance;
                store.save_state(&lock, &locked_state)?;
            }
            if rep.cache_changed {
                let _ = store.save_cache(&lock, &cache);
            }
        }
        rep
    } else {
        let state = store.load_readonly()?;
        check_mcp_static(&cfg, &resolution, &state, &env, names)?
    };

    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else if report.servers.is_empty() {
        println!("No MCP servers configured.");
    } else {
        for srv in &report.servers {
            let status = if srv.ok { "OK" } else { "FAIL" };
            let live_suffix = match &srv.live {
                Some(l) if !l.protocol_version.is_empty() => format!(
                    " (protocol {}, {} tools, ~{} tokens)",
                    l.protocol_version,
                    l.tool_names.len(),
                    l.tool_tokens
                ),
                Some(l) if l.auth_metadata.is_some() => " (401 auth required)".to_string(),
                _ => String::new(),
            };
            println!("[{status}] {}{live_suffix}", srv.name);
            for f in &srv.findings {
                let tag = match f.level {
                    FindingLevel::Info => "info",
                    FindingLevel::Warning => "warn",
                    FindingLevel::Error => "error",
                };
                match &f.target {
                    Some(t) => println!("  [{tag}] ({}/{t}) {}", f.check, f.message),
                    None => println!("  [{tag}] ({}) {}", f.check, f.message),
                }
            }
        }
    }

    Ok(if report.ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn cmd_mcp_export(args: &Cli, names: &[String]) -> anyhow::Result<ExitCode> {
    let env = Env::from_process()?;
    let path = env.config_path(args.config.as_deref());
    let (cfg, _) = Config::load_with_includes(&path, &env)?;
    let exported = export_portable_mcp_json(&cfg, names)?;
    println!("{}", serde_json::to_string_pretty(&exported)?);
    Ok(ExitCode::SUCCESS)
}

fn cmd_mcp_import(path: &Path) -> anyhow::Result<ExitCode> {
    let raw = if path.as_os_str() == "-" {
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .context("reading mcp.json from stdin")?;
        buf
    } else {
        fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?
    };
    let toml_out = import_portable_mcp_json(&raw)?;
    print!("{toml_out}");
    Ok(ExitCode::SUCCESS)
}

fn cmd_mcp_backups_list(args: &Cli) -> anyhow::Result<ExitCode> {
    let env = Env::from_process()?;
    let store = StateStore::new(env.state_dir());
    let backups = list_backups(&store.root().join("backups"))?;

    if args.json {
        println!("{}", serde_json::to_string_pretty(&backups)?);
    } else if backups.is_empty() {
        println!("No MCP backups recorded.");
    } else {
        for b in &backups {
            let names: Vec<&str> = b.servers.iter().map(|s| s.name.as_str()).collect();
            println!("{}  {}  {}  [{}]", b.id, b.target, b.path, names.join(", "));
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_mcp_backups_restore(args: &Cli, id: &str) -> anyhow::Result<ExitCode> {
    let env = Env::from_process()?;
    let store = StateStore::new(env.state_dir());
    let lock = store.try_lock()?;
    let mut state = store.recover_and_load(&lock)?;
    let restored_path = restore_mcp_backup(id, &store, &lock, &mut state)?;
    store.save_state(&lock, &state)?;

    if args.json {
        #[derive(Serialize)]
        struct RestoreOutput {
            id: String,
            path: String,
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&RestoreOutput {
                id: id.to_string(),
                path: restored_path,
            })?
        );
    } else {
        println!("Restored backup {id} to {restored_path}");
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_bundle_discover(
    args: &Cli,
    source: &str,
    git_ref: Option<&str>,
) -> anyhow::Result<ExitCode> {
    let env = Env::from_process()?;
    let discovery = discover_source(source, git_ref, &env)?;

    if args.json {
        println!("{}", serde_json::to_string_pretty(&discovery)?);
    } else {
        if !discovery.commit.is_empty() {
            println!(
                "Source: {} ({})",
                discovery.source,
                &discovery.commit[..discovery.commit.len().min(8)]
            );
        } else {
            println!("Source: {}", discovery.source);
        }
        if discovery.plugins.is_empty() {
            println!("No Agent Plugins packages found.");
        }
        for plugin in &discovery.plugins {
            let ver = if plugin.version.is_empty() {
                String::new()
            } else {
                format!(" v{}", plugin.version)
            };
            println!("  {}{ver} ({})", plugin.name, plugin.path);
            if let Some(prob) = &plugin.problem {
                println!("    problem: {prob}");
            }
            if !plugin.skills.is_empty() {
                let names: Vec<&str> = plugin.skills.iter().map(|s| s.name.as_str()).collect();
                println!("    skills: {}", names.join(", "));
            }
            if !plugin.mcps.is_empty() {
                let names: Vec<&str> = plugin.mcps.iter().map(|m| m.name.as_str()).collect();
                println!("    mcp: {}", names.join(", "));
            }
            for skip in &plugin.skipped {
                println!("    skipped {} '{}': {}", skip.kind, skip.name, skip.reason);
            }
        }
        for warn in &discovery.warnings {
            eprintln!("warning: {warn}");
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_bundle_update(
    args: &Cli,
    dry_run: bool,
    force: bool,
    names: &[String],
) -> anyhow::Result<ExitCode> {
    let env = Env::from_process()?;
    let path = env.config_path(args.config.as_deref());
    let (cfg, _) = Config::load_with_includes(&path, &env)?;
    let store = StateStore::new(env.state_dir());

    for req in names {
        if !cfg.bundles.contains_key(req) {
            return Err(anyhow::Error::new(
                Coded::new(Code::ConfigInvalid, format!("unknown bundle '{req}'"))
                    .with("bundle", req.as_str()),
            ));
        }
    }

    let selected: Vec<(String, config::BundleConfig)> = cfg
        .bundles
        .iter()
        .filter(|(n, _)| names.is_empty() || names.contains(n))
        .map(|(n, b)| (n.clone(), b.clone()))
        .collect();

    if selected.is_empty() {
        if args.json {
            println!("[]");
        } else {
            println!("No bundles configured.");
        }
        return Ok(ExitCode::SUCCESS);
    }

    let mut locks = LockfileSet::load_for_config(&cfg)?;
    let mut reports: Vec<BundleCheckReport> = Vec::new();

    if dry_run {
        let mut state = store.load_readonly()?;
        for (name, bundle) in &selected {
            let rep = sync_bundle(
                name, bundle, &cfg, &mut locks, &mut state, &env, true, force,
            )?;
            reports.push(rep);
        }
    } else {
        let lock = store.try_lock()?;
        let mut state = store.recover_and_load(&lock)?;
        for (name, bundle) in &selected {
            let rep = sync_bundle(
                name, bundle, &cfg, &mut locks, &mut state, &env, false, force,
            )?;
            reports.push(rep);
        }
        locks.save_all()?;
        store.save_state(&lock, &state)?;
    }

    if args.json {
        println!("{}", serde_json::to_string_pretty(&reports)?);
    } else {
        for rep in &reports {
            let rev = if rep.commit.is_empty() {
                "local".to_string()
            } else {
                rep.commit[..rep.commit.len().min(8)].to_string()
            };
            if rep.skipped_fetch {
                println!("{} ({rev}): up to date", rep.name);
                continue;
            }
            println!(
                "{} ({rev}){}:",
                rep.name,
                if dry_run { " [dry-run]" } else { "" }
            );
            print_bundle_items(&rep.items);
            if !rep.new_skills.is_empty() {
                println!(
                    "  new upstream skills not selected: {}",
                    rep.new_skills.join(", ")
                );
            }
            if !rep.new_mcps.is_empty() {
                println!(
                    "  new upstream MCP servers not selected: {}",
                    rep.new_mcps.join(", ")
                );
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_bundle_prune(args: &Cli, dry_run: bool, force: bool) -> anyhow::Result<ExitCode> {
    let env = Env::from_process()?;
    let path = env.config_path(args.config.as_deref());
    let (cfg, _) = Config::load_with_includes(&path, &env)?;
    let store = StateStore::new(env.state_dir());

    let mut locks = LockfileSet::load_for_config(&cfg)?;
    let reports = if dry_run {
        let mut state = store.load_readonly()?;
        prune_removed_bundles(&cfg, &mut locks, &mut state, &env, true, force)?
    } else {
        let lock = store.try_lock()?;
        let mut state = store.recover_and_load(&lock)?;
        let reports = prune_removed_bundles(&cfg, &mut locks, &mut state, &env, false, force)?;
        locks.save_all()?;
        store.save_state(&lock, &state)?;
        reports
    };

    if args.json {
        println!("{}", serde_json::to_string_pretty(&reports)?);
    } else if reports.is_empty() {
        println!("No orphaned bundles to prune.");
    } else {
        for rep in &reports {
            println!(
                "Pruned bundle '{}'{}",
                rep.name,
                if dry_run { " [dry-run]" } else { "" }
            );
            print_bundle_items(&rep.items);
        }
        if !dry_run {
            eprintln!("note: run `harsync apply` to prune any dangling skill links or MCP entries");
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_bundle_remove(args: &Cli, force: bool, name: &str) -> anyhow::Result<ExitCode> {
    let env = Env::from_process()?;
    let path = env.config_path(args.config.as_deref());
    let (cfg, _) = Config::load_with_includes(&path, &env)?;
    let store = StateStore::new(env.state_dir());

    let lock = store.try_lock()?;
    let mut state = store.recover_and_load(&lock)?;
    let mut locks = LockfileSet::load_for_config(&cfg)?;

    if !cfg.bundles.contains_key(name)
        && !state.bundles.contains_key(name)
        && locks.get_bundle(&cfg, name).is_none()
    {
        return Err(anyhow::Error::new(
            Coded::new(Code::ConfigInvalid, format!("unknown bundle '{name}'"))
                .with("bundle", name),
        ));
    }

    let items = remove_bundle(name, &cfg, &mut locks, &mut state, &env, force)?;
    locks.save_all()?;
    store.save_state(&lock, &state)?;

    if args.json {
        #[derive(Serialize)]
        struct RemoveOutput {
            bundle: String,
            items: Vec<BundleItemReport>,
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&RemoveOutput {
                bundle: name.to_string(),
                items,
            })?
        );
    } else {
        println!("Removed bundle '{name}':");
        print_bundle_items(&items);
        if cfg.bundles.contains_key(name) {
            eprintln!(
                "note: remove [bundles.{name}] from config.toml if you no longer want it managed."
            );
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn print_bundle_items(items: &[BundleItemReport]) {
    if items.is_empty() {
        println!("  (no item changes)");
        return;
    }
    for item in items {
        let sym = match item.action {
            BundleItemAction::Install => "+",
            BundleItemAction::Update => "~",
            BundleItemAction::Remove => "-",
            BundleItemAction::UpToDate => "=",
            BundleItemAction::Modified => "!",
        };
        match &item.detail {
            Some(detail) => println!("  {sym} {} {} ({detail})", item.kind, item.name),
            None => println!("  {sym} {} {}", item.kind, item.name),
        }
    }
}

#[derive(Serialize)]
struct ConfigCheckOutput {
    path: String,
    ok: bool,
    schema_header: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    suggested_schema_header: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    loaded_layers: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    loaded_scopes: Vec<String>,
    harnesses: usize,
    mcp_servers: usize,
    bundles: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    notices: Vec<EnvNotice>,
}

fn cmd_config_check(args: &Cli) -> anyhow::Result<ExitCode> {
    let env = Env::from_process()?;
    let path = env.config_path(args.config.as_deref());
    let (cfg, raw) = Config::load_with_includes(&path, &env)?;
    let resolution = resolve_targets(&cfg, &env)?;
    let locks = LockfileSet::load_for_config(&cfg)?;
    let effective_mcps = resolve_effective_mcp_servers(&cfg, &locks)?;
    let header = config::check_schema_header(&raw, VERSION);

    let (schema_header, suggested_schema_header) = match header {
        SchemaHeaderStatus::Current => ("current", None),
        SchemaHeaderStatus::Missing { suggested } => ("missing", Some(suggested)),
        SchemaHeaderStatus::Outdated { suggested, .. } => ("outdated", Some(suggested)),
    };

    let output = ConfigCheckOutput {
        path: path.display().to_string(),
        ok: true,
        schema_header,
        suggested_schema_header,
        loaded_layers: cfg
            .provenance
            .loaded_layers
            .iter()
            .map(|p| p.display().to_string())
            .collect(),
        loaded_scopes: cfg
            .provenance
            .loaded_scopes
            .iter()
            .map(|p| p.display().to_string())
            .collect(),
        harnesses: cfg.enabled_harnesses().len(),
        mcp_servers: effective_mcps.len(),
        bundles: cfg.bundles.len(),
        notices: resolution.notices,
    };

    if args.json {
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        println!("OK {}", output.path);
        print_notices(&output.notices);
        if let Some(suggested) = &output.suggested_schema_header {
            eprintln!("hint: add or update the schema directive on line 1:\n  {suggested}");
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_harnesses(args: &Cli) -> anyhow::Result<ExitCode> {
    let list = harnesses::built_in();
    if args.json {
        println!("{}", serde_json::to_string_pretty(list)?);
    } else {
        for spec in list {
            let mcp_path = spec.mcp.map_or("-", |m| m.path);
            let instr = spec.instructions_file.unwrap_or("-");
            println!(
                "{:<12} skills={} instructions={} mcp={}",
                spec.name, spec.skills_dir, instr, mcp_path
            );
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn print_notices(notices: &[EnvNotice]) {
    for notice in notices {
        match notice {
            EnvNotice::ShadowedByProfile {
                env_var,
                agent,
                profile,
                default_path,
            } => {
                eprintln!(
                    "note: {env_var} points at profile '{profile}'; '{agent}' continues syncing {}",
                    default_path.display()
                );
            }
            EnvNotice::UndeclaredRedirect {
                env_var,
                agent,
                redirected_path,
                default_path,
                hint,
            } => {
                eprintln!(
                    "warning: {env_var} redirects '{agent}' to {} instead of {}; {hint}",
                    redirected_path.display(),
                    default_path.display()
                );
            }
        }
    }
}

fn print_parked(parked: &[ParkedNotice]) {
    for p in parked {
        eprintln!(
            "warning: parked MCP entry '{}:{}' untouched at {} ({})",
            p.target,
            p.name,
            p.path.display(),
            p.reason
        );
    }
}

fn report_error(err: &anyhow::Error) {
    let (code, details) = harsync_core::classify(err);
    let message = format!("{err:#}");
    eprintln!("error: {message}");

    let mut payload = serde_json::Map::new();
    payload.insert("code".into(), code.as_str().into());
    payload.insert("message".into(), message.into());
    for (k, v) in details {
        payload.insert(k, v);
    }
    if let Ok(line) = serde_json::to_string(&payload) {
        eprintln!("harsync-error: {line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// Parses `metadata.harsync-version` from front matter in `skills/harsync/SKILL.md`.
    fn skill_version_in(text: &str) -> Option<String> {
        let mut lines = text.lines();
        if lines.next()?.trim() != "---" {
            return None;
        }
        for line in lines {
            let trimmed = line.trim();
            if trimmed == "---" {
                break;
            }
            if let Some(value) = trimmed.strip_prefix("harsync-version:") {
                return Some(
                    value
                        .trim()
                        .trim_matches('"')
                        .trim_matches('\'')
                        .to_string(),
                );
            }
        }
        None
    }

    #[test]
    fn bundled_skill_version_matches_crate_version() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../skills/harsync/SKILL.md");
        let text = std::fs::read_to_string(&path).expect("read skills/harsync/SKILL.md");
        assert_eq!(
            skill_version_in(&text).as_deref(),
            Some(VERSION),
            "set metadata.harsync-version in skills/harsync/SKILL.md to {VERSION}"
        );
    }
}
