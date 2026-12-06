//! Command-line entrypoint for `harsync`.

pub mod cli;

use std::process::ExitCode;

use clap::Parser;
use harsync_core::config::{self, SchemaHeaderStatus};
use harsync_core::{Code, Coded, Config, Env, EnvNotice, harnesses, resolve_targets};
use serde::Serialize;

use crate::cli::{Cli, Command, ConfigCommand};

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Runs the `harsync` command-line program.
pub fn main() -> ExitCode {
    init_tracing();
    let args = Cli::parse();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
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

fn run(args: &Cli) -> anyhow::Result<()> {
    match &args.command {
        Command::Config {
            command: ConfigCommand::Check,
        } => cmd_config_check(args),
        Command::Harnesses => cmd_harnesses(args),
        Command::Sync { .. } => Err(not_implemented("sync")),
        Command::Diff { .. } => Err(not_implemented("diff")),
        Command::Status => Err(not_implemented("status")),
        Command::Doctor => Err(not_implemented("doctor")),
        Command::Mcp { .. } => Err(not_implemented("mcp")),
        Command::Bundle { .. } => Err(not_implemented("bundle")),
    }
}

fn not_implemented(name: &str) -> anyhow::Error {
    anyhow::Error::new(
        Coded::new(
            Code::Unimplemented,
            format!("`harsync {name}` is not implemented yet"),
        )
        .with("command", name),
    )
}

#[derive(Serialize)]
struct ConfigCheckOutput {
    path: String,
    ok: bool,
    schema_header: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    suggested_schema_header: Option<String>,
    harnesses: usize,
    mcp_servers: usize,
    bundles: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    notices: Vec<EnvNotice>,
}

fn cmd_config_check(args: &Cli) -> anyhow::Result<()> {
    let env = Env::from_process()?;
    let path = env.config_path(args.config.as_deref());
    let (cfg, raw) = Config::load(&path)?;
    let resolution = resolve_targets(&cfg, &env)?;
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
        harnesses: cfg.harnesses.len(),
        mcp_servers: cfg.mcp.as_ref().map_or(0, |m| m.servers.len()),
        bundles: cfg.bundles.len(),
        notices: resolution.notices,
    };

    if args.json {
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        println!("OK {}", output.path);
        for notice in &output.notices {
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
        if let Some(suggested) = &output.suggested_schema_header {
            eprintln!("hint: add or update the schema directive on line 1:\n  {suggested}");
        }
    }
    Ok(())
}

fn cmd_harnesses(args: &Cli) -> anyhow::Result<()> {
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
    Ok(())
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
