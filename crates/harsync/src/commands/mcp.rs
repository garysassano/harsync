//! `mcp` and its subcommands.

use std::fs;
use std::io::Read;
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::Context;
use harsync_core::mcp::apply::restore_mcp_backup;
use harsync_core::mcp::backups::list_backups;
use harsync_core::mcp::live::{
    CheckOptions, DEFAULT_LIVE_TIMEOUT, FindingLevel, check_mcp_servers, check_mcp_static,
};
use harsync_core::mcp::portable::{export_portable_mcp_json, import_portable_mcp_json};
use harsync_core::{Env, StateStore, resolve_targets};

use super::Session;
use crate::VERSION;
use crate::cli::Cli;
use crate::output::{out, outln, print_json};

pub fn check(
    args: &Cli,
    live: bool,
    accept_tools: bool,
    timeout_secs: Option<u64>,
    names: &[String],
) -> anyhow::Result<ExitCode> {
    let Session { env, cfg, store } = Session::load(args)?;
    let resolution = resolve_targets(&cfg, &env)?;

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
        print_json(&report)?;
    } else if report.servers.is_empty() {
        outln!("No MCP servers configured.");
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
            outln!("[{status}] {}{live_suffix}", srv.name);
            for f in &srv.findings {
                let tag = match f.level {
                    FindingLevel::Info => "info",
                    FindingLevel::Warning => "warn",
                    FindingLevel::Error => "error",
                };
                match &f.target {
                    Some(t) => outln!("  [{tag}] ({}/{t}) {}", f.check, f.message),
                    None => outln!("  [{tag}] ({}) {}", f.check, f.message),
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

pub fn export(args: &Cli, names: &[String]) -> anyhow::Result<ExitCode> {
    let Session { cfg, .. } = Session::load(args)?;
    let exported = export_portable_mcp_json(&cfg, names)?;
    print_json(&exported)?;
    Ok(ExitCode::SUCCESS)
}

pub fn import(args: &Cli, path: &Path) -> anyhow::Result<ExitCode> {
    let raw = if path.as_os_str() == "-" {
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .context("reading mcp.json from stdin")?;
        buf
    } else {
        fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?
    };
    let imported = import_portable_mcp_json(&raw)?;
    if args.json {
        print_json(&imported)?;
    } else {
        out!("{}", imported.toml);
        for warning in &imported.warnings {
            eprintln!("warning: {warning}");
        }
    }
    Ok(ExitCode::SUCCESS)
}

pub fn backups_list(args: &Cli) -> anyhow::Result<ExitCode> {
    let env = Env::from_process()?;
    let store = StateStore::new(env.state_dir());
    let backups = list_backups(&store.root().join("backups"))?;

    if args.json {
        print_json(&backups)?;
    } else if backups.is_empty() {
        outln!("No MCP backups recorded.");
    } else {
        for b in &backups {
            let names: Vec<&str> = b.servers.iter().map(|s| s.name.as_str()).collect();
            outln!("{}  {}  {}  [{}]", b.id, b.target, b.path, names.join(", "));
        }
    }
    Ok(ExitCode::SUCCESS)
}

pub fn backups_restore(args: &Cli, id: &str) -> anyhow::Result<ExitCode> {
    let env = Env::from_process()?;
    let store = StateStore::new(env.state_dir());
    let lock = store.try_lock()?;
    let mut state = store.recover_and_load(&lock)?;
    let restored = restore_mcp_backup(id, &store, &lock, &mut state)?;

    if args.json {
        print_json(&restored)?;
    } else {
        outln!("Restored backup {id} to {}", restored.path);
        outln!(
            "Undo with `harsync mcp backups restore {}`",
            restored.undo_id
        );
    }
    Ok(ExitCode::SUCCESS)
}
