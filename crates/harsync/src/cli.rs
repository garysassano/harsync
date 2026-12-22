//! Command-line argument definitions for `harsync`.

use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};
use harsync_core::engine::ResourceScope;

/// Top-level `harsync` CLI.
#[derive(Debug, Parser)]
#[command(
    name = "harsync",
    version,
    about = "One desired state for every AI coding harness: sync skills, global instructions, MCP servers, profiles and bundles",
    after_help = "Config: --config, $HARSYNC_CONFIG or ~/.config/harsync/config.toml"
)]
pub struct Cli {
    /// Configuration file path, instead of $HARSYNC_CONFIG or ~/.config/harsync/config.toml.
    #[arg(long, global = true, value_name = "PATH")]
    pub config: Option<PathBuf>,

    /// Emit machine-readable JSON output.
    #[arg(long, global = true)]
    pub json: bool,

    /// Subcommand to execute.
    #[command(subcommand)]
    pub command: Command,
}

/// Resource filter for `apply` and `diff`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Scope {
    /// Skill symlinks.
    Skills,
    /// Global instruction files.
    Instructions,
    /// Native MCP server configurations.
    Mcp,
}

impl From<Scope> for ResourceScope {
    fn from(value: Scope) -> Self {
        match value {
            Scope::Skills => Self::Skills,
            Scope::Instructions => Self::Instructions,
            Scope::Mcp => Self::Mcp,
        }
    }
}

/// Top-level subcommands.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Detect installed harnesses and generate a starter config.toml.
    Init {
        /// Write the starter config to disk instead of printing to stdout.
        #[arg(long)]
        write: bool,
        /// Overwrite an existing config file when used with --write.
        #[arg(long)]
        force: bool,
    },
    /// Apply desired state across harnesses (or preview with --dry-run).
    Apply {
        /// Preview changes without writing any files.
        #[arg(long, short = 'n')]
        dry_run: bool,
        /// Limit apply to one resource kind.
        #[arg(long, value_enum)]
        only: Option<Scope>,
        /// Resolve a specific MCP conflict (`<target>:<name>=adopt|replace`).
        #[arg(long = "resolve", value_name = "SPEC")]
        resolutions: Vec<String>,
        /// Replace local skill entries when conflicting.
        #[arg(long)]
        force: bool,
    },
    /// Show read-only differences between desired state and native harness files.
    Diff {
        /// Limit diff to one resource kind.
        #[arg(long, value_enum)]
        only: Option<Scope>,
    },
    /// Show a summary of configured harnesses, skills, instructions, MCP servers and bundles.
    Status,
    /// Run read-only health and environment diagnostics across all harnesses.
    Doctor,
    /// List built-in harnesses and their verified native paths.
    Harnesses,
    /// Inspect, check, export and restore MCP servers and backups.
    Mcp {
        /// MCP subcommand.
        #[command(subcommand)]
        command: McpCommand,
    },
    /// Discover, check, update and remove Agent Plugins bundles.
    Bundle {
        /// Bundle subcommand.
        #[command(subcommand)]
        command: BundleCommand,
    },
    /// Validate and inspect the configuration file offline.
    Config {
        /// Config subcommand.
        #[command(subcommand)]
        command: ConfigCommand,
    },
}

/// Subcommands under `harsync mcp`.
#[derive(Debug, Subcommand)]
pub enum McpCommand {
    /// Check MCP server configuration, sync status, and optionally probe live servers.
    Check {
        /// Start stdio servers or connect to HTTP endpoints and list tools.
        #[arg(long)]
        live: bool,
        /// Accept changed or added tool definitions as the new pin baseline (requires --live).
        #[arg(long, requires = "live")]
        accept_tools: bool,
        /// Per-server live probe timeout in seconds (overrides `[settings].live_timeout_secs`, default 20).
        #[arg(long, value_name = "SECS")]
        timeout: Option<u64>,
        /// Limit checks to specific server names.
        names: Vec<String>,
    },
    /// Export configured MCP servers as standard portable mcp.json (`{"mcpServers": {...}}`).
    Export {
        /// Limit export to specific server names.
        names: Vec<String>,
    },
    /// Convert a standard mcp.json file (or `-` for stdin) into `[mcp.<name>]` TOML.
    Import {
        /// Path to mcp.json, or `-` to read from stdin.
        path: PathBuf,
    },
    /// List or restore entry-level MCP backups.
    Backups {
        /// Backup subcommand.
        #[command(subcommand)]
        command: BackupsCommand,
    },
}

/// Subcommands under `harsync mcp backups`.
#[derive(Debug, Subcommand)]
pub enum BackupsCommand {
    /// List recorded MCP backups.
    List,
    /// Restore a specific backup entry by ID.
    Restore {
        /// Backup identifier.
        id: String,
    },
}

/// Subcommands under `harsync bundle`.
#[derive(Debug, Subcommand)]
pub enum BundleCommand {
    /// Discover Agent Plugins packages inside a repository or local directory.
    Discover {
        /// Git URL, owner/repo shorthand, or local directory path.
        source: String,
        /// Optional Git ref (branch, tag, or commit SHA).
        #[arg(long)]
        r#ref: Option<String>,
    },
    /// Check declared bundles for upstream updates or local drift.
    Check {
        /// Limit checks to specific bundle names.
        names: Vec<String>,
    },
    /// Update declared bundles from upstream sources.
    Update {
        /// Preview updates without writing files.
        #[arg(long, short = 'n')]
        dry_run: bool,
        /// Overwrite locally modified bundle items.
        #[arg(long)]
        force: bool,
        /// Limit updates to specific bundle names.
        names: Vec<String>,
    },
    /// Remove a declared bundle and clean up unmodified unpacked items.
    Remove {
        /// Remove locally modified bundle items as well.
        #[arg(long)]
        force: bool,
        /// Bundle name to remove.
        name: String,
    },
    /// Remove unpacked skills, lockfile entries, and state for bundles no longer declared in config.toml.
    Prune {
        /// Preview removals without writing files.
        #[arg(long, short = 'n')]
        dry_run: bool,
        /// Remove locally modified bundle items as well.
        #[arg(long)]
        force: bool,
    },
}

/// Subcommands under `harsync config`.
#[derive(Debug, Subcommand)]
pub enum ConfigCommand {
    /// Validate the configuration file offline and check its `#:schema` header.
    Check,
}
