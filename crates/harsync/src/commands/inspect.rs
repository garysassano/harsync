//! `doctor`, `harnesses` and `config check`.

use std::process::ExitCode;

use harsync_core::config::{self, SchemaHeaderStatus};
use harsync_core::doctor::{DoctorSeverity, run_doctor};
use harsync_core::lockfile::{LockfileSet, resolve_effective_mcp_servers};
use harsync_core::{Config, Env, EnvNotice, StateStore, harnesses, resolve_targets};
use serde::Serialize;

use crate::VERSION;
use crate::cli::Cli;
use crate::output::{outln, print_json, print_notices};

pub fn doctor(args: &Cli) -> anyhow::Result<ExitCode> {
    let env = Env::from_process()?;
    let path = env.config_path(args.config.as_deref());
    let store = StateStore::new(env.state_dir());

    let report = run_doctor(&path, &store, &env, VERSION)?;

    if args.json {
        print_json(&report)?;
    } else {
        if !report.loaded_layers.is_empty() {
            outln!("Layers: {}", report.loaded_layers.join(", "));
        }
        if !report.loaded_scopes.is_empty() {
            outln!("Scopes: {}", report.loaded_scopes.join(", "));
        }
        if report.findings.is_empty() {
            outln!("OK (0 errors, 0 warnings)");
        } else {
            for f in &report.findings {
                let tag = match f.severity {
                    DoctorSeverity::Error => "error",
                    DoctorSeverity::Warning => "warn ",
                    DoctorSeverity::Info => "info ",
                };
                match &f.target {
                    Some(target) => outln!("[{tag}] {} ({target}): {}", f.area, f.message),
                    None => outln!("[{tag}] {}: {}", f.area, f.message),
                }
            }
            outln!(
                "Summary: {} error(s), {} warning(s), {} info",
                report.errors,
                report.warnings,
                report.infos
            );
        }
    }

    Ok(if report.ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

pub fn harnesses(args: &Cli) -> anyhow::Result<ExitCode> {
    let list = harnesses::built_in();
    if args.json {
        print_json(list)?;
    } else {
        for spec in list {
            let mcp_path = spec.mcp.map_or("-", |m| m.path);
            let instr = spec.instructions_file.unwrap_or("-");
            outln!(
                "{:<12} skills={} instructions={} mcp={}",
                spec.name,
                spec.skills_dir,
                instr,
                mcp_path
            );
        }
    }
    Ok(ExitCode::SUCCESS)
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

pub fn config_check(args: &Cli) -> anyhow::Result<ExitCode> {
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
        print_json(&output)?;
    } else {
        outln!("OK {}", output.path);
        print_notices(&output.notices);
        if let Some(suggested) = &output.suggested_schema_header {
            eprintln!("hint: add or update the schema directive on line 1:\n  {suggested}");
        }
    }
    Ok(ExitCode::SUCCESS)
}
