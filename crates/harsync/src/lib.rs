//! Command-line entrypoint for `harsync`.

pub mod cli;
mod commands;
mod output;

use std::process::ExitCode;

use clap::Parser;

use crate::cli::{BackupsCommand, BundleCommand, Cli, Command, ConfigCommand, McpCommand};
use crate::commands::{bundle, inspect, mcp, sync};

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
        Command::Init { write, force } => sync::init(args, *write, *force),
        Command::Apply {
            dry_run,
            only,
            resolutions,
            force,
        } => sync::apply(args, *dry_run, *only, resolutions, *force),
        Command::Diff { only } => sync::diff(args, *only),
        Command::Status => sync::status(args),
        Command::Doctor => inspect::doctor(args),
        Command::Harnesses => inspect::harnesses(args),
        Command::Mcp { command } => match command {
            McpCommand::Check {
                live,
                accept_tools,
                timeout,
                names,
            } => mcp::check(args, *live, *accept_tools, *timeout, names),
            McpCommand::Export { names } => mcp::export(args, names),
            McpCommand::Import { path } => mcp::import(args, path),
            McpCommand::Backups { command } => match command {
                BackupsCommand::List => mcp::backups_list(args),
                BackupsCommand::Restore { id } => mcp::backups_restore(args, id),
            },
        },
        Command::Bundle { command } => match command {
            BundleCommand::Discover { source, r#ref } => {
                bundle::discover(args, source, r#ref.as_deref())
            }
            BundleCommand::Check { names } => bundle::update(args, true, false, names),
            BundleCommand::Update {
                dry_run,
                force,
                names,
            } => bundle::update(args, *dry_run, *force, names),
            BundleCommand::Remove { force, name } => bundle::remove(args, *force, name),
            BundleCommand::Prune { dry_run, force } => bundle::prune(args, *dry_run, *force),
        },
        Command::Config {
            command: ConfigCommand::Check,
        } => inspect::config_check(args),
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

    #[test]
    fn docs_name_the_schema_of_this_version() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for file in ["README.md", "docs/guides/configuration.md"] {
            let text = std::fs::read_to_string(root.join(file)).expect(file);
            let expected = harsync_core::config::schema_directive(VERSION);
            let found: Vec<&str> = text
                .lines()
                .filter(|line| line.starts_with("#:schema "))
                .collect();
            assert_eq!(found, [expected.as_str()], "update {file}");
        }
    }
}
