//! Desired-state TOML configuration (`~/.config/harsync/config.toml`).
//!
//! Every harness in use on the machine — built-in or extra profile — is
//! declared once under `[harnesses.<name>]`. Skills, global instructions, MCP
//! servers and bundles fan out across declared harnesses automatically with
//! per-harness and per-server overrides when needed.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::{Code, Coded, harnesses};

/// Repository URL prefix for the published JSON Schema.
pub const SCHEMA_URL_BASE: &str = "https://raw.githubusercontent.com/garysassano/harsync";

/// Top-level `harsync` desired-state configuration.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Skill fan-out source settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills: Option<SkillsConfig>,
    /// Single-file global instructions settings (for example `AGENTS.md`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<InstructionsConfig>,
    /// Harnesses managed on this machine (built-in harnesses and extra profiles).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub harnesses: BTreeMap<String, HarnessConfig>,
    /// MCP server declarations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp: Option<McpConfig>,
    /// Unpacked Agent Plugins bundles.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub bundles: BTreeMap<String, BundleConfig>,
}

/// Skills fan-out settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct SkillsConfig {
    /// Source directory containing skill folders (`<name>/SKILL.md`).
    pub source: String,
    /// Follow first-level symlinks inside `source` when discovering skills.
    #[serde(default)]
    pub follow_source_links: bool,
}

/// Single-file global instructions settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct InstructionsConfig {
    /// Source instruction file (for example `~/.agents/AGENTS.md`).
    pub source: String,
}

/// Declaration of one harness or extra profile under `[harnesses.<name>]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct HarnessConfig {
    /// Built-in harness type for an extra profile (for example `agent = "claude"`).
    /// Omit when `<name>` itself is a built-in harness name or alias.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// Isolated configuration directory for an extra profile (absolute or `~/` path).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_dir: Option<String>,
    /// Skill linking override: omit for automatic detection (links only when
    /// the harness does not already scan `[skills].source` natively), `true` to
    /// always link, or `false` to disable skill syncing for this harness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills: Option<bool>,
    /// Whether global instructions syncing is enabled for this harness (defaults to `true`).
    #[serde(default = "default_true")]
    pub instructions: bool,
    /// Whether MCP syncing is enabled for this harness (defaults to `true`).
    #[serde(default = "default_true")]
    pub mcp: bool,
}

impl Default for HarnessConfig {
    fn default() -> Self {
        Self {
            agent: None,
            config_dir: None,
            skills: None,
            instructions: true,
            mcp: true,
        }
    }
}

impl HarnessConfig {
    /// Returns true if this harness entry represents an extra profile (`config_dir` set).
    pub fn is_profile(&self) -> bool {
        self.config_dir.is_some()
    }
}

/// MCP configuration section.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct McpConfig {
    /// Named MCP servers managed by `harsync`.
    #[serde(default)]
    pub servers: BTreeMap<String, McpServerConfig>,
}

/// MCP server transport kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "kebab-case")]
pub enum McpTransport {
    /// Local command spawned over stdio.
    Stdio,
    /// Remote Streamable HTTP endpoint.
    StreamableHttp,
}

/// Either a non-secret literal string or an environment variable reference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(untagged)]
pub enum EnvValue {
    /// Reference to an environment variable (`{ from_env = "VAR_NAME" }`).
    FromEnv {
        /// Environment variable name whose value is supplied at runtime.
        from_env: String,
    },
    /// Non-secret literal string value.
    Literal(String),
}

/// Portable MCP server declaration rendered into each target harness's native format.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct McpServerConfig {
    /// Server transport (`stdio` or `streamable-http`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<McpTransport>,
    /// Executable name or path for `stdio` servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Command-line arguments for `stdio` servers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Environment variables passed to `stdio` servers.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, EnvValue>,
    /// Endpoint URL for `streamable-http` servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// HTTP headers sent to `streamable-http` servers.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, EnvValue>,
    /// Environment variable holding a bearer token for `streamable-http` servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bearer_token_env: Option<String>,
    /// Optional allowlist of declared harnesses to sync this server to.
    /// Omit to sync to every declared harness with `mcp = true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub targets: Option<Vec<String>>,
    /// Optional list of declared harnesses to exclude from this server (mutually exclusive with `targets`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude_targets: Vec<String>,
    /// Extra per-harness non-portable fields (for example `options.opencode = { protocol = "legacy" }`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub options: BTreeMap<String, BTreeMap<String, serde_json::Value>>,
}

/// Agent Plugins bundle declaration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct BundleConfig {
    /// Git repository URL, `owner/repo` shorthand, or local directory path.
    pub source: String,
    /// Plugin name inside the source repository (defaults to the bundle table name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin: Option<String>,
    /// Optional subdirectory inside `[skills].source` to unpack bundle skills into.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub into: Option<String>,
    /// Skill selection inside this bundle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills: Option<SelectionConfig>,
    /// MCP server selection and optional target routing inside this bundle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp: Option<BundleMcpSelectionConfig>,
}

/// Include/exclude item selection (mutually exclusive).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct SelectionConfig {
    /// Explicit allowlist of item names to unpack.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include: Option<Vec<String>>,
    /// Denylist of item names (`[]` selects all current and future upstream items).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude: Option<Vec<String>>,
}

/// Bundle MCP selection and optional target narrowing.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct BundleMcpSelectionConfig {
    /// Explicit allowlist of MCP server names to unpack.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include: Option<Vec<String>>,
    /// Denylist of MCP server names (`[]` selects all current and future upstream servers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude: Option<Vec<String>>,
    /// Optional target allowlist assigned to unpacked MCP servers (omit for all MCP-enabled harnesses).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub targets: Option<Vec<String>>,
    /// Optional target exclusion list assigned to unpacked MCP servers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude_targets: Vec<String>,
}

/// Result of checking the `#:schema` directive at the top of a config file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SchemaHeaderStatus {
    /// Matches the running version (or `main` during development).
    Current,
    /// Missing a `#:schema` line.
    Missing {
        /// Recommended first line to add.
        suggested: String,
    },
    /// Points to a different release tag than the running binary.
    Outdated {
        /// URL currently written in the file.
        found: String,
        /// Recommended first line for this release.
        suggested: String,
    },
}

fn default_true() -> bool {
    true
}

/// Recommended `#:schema` directive line for `version`.
pub fn schema_directive(version: &str) -> String {
    format!("#:schema {SCHEMA_URL_BASE}/v{version}/schema/config.schema.json")
}

/// Checks whether the raw TOML file starts with a current `#:schema` directive.
pub fn check_schema_header(raw: &str, version: &str) -> SchemaHeaderStatus {
    let suggested = schema_directive(version);
    let expected_version_url = format!("{SCHEMA_URL_BASE}/v{version}/schema/config.schema.json");
    let main_url = format!("{SCHEMA_URL_BASE}/main/schema/config.schema.json");

    for line in raw.lines().take(5) {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("#:schema") {
            let url = rest.trim();
            if url == expected_version_url || url == main_url {
                return SchemaHeaderStatus::Current;
            }
            return SchemaHeaderStatus::Outdated {
                found: url.to_string(),
                suggested,
            };
        }
    }

    SchemaHeaderStatus::Missing { suggested }
}

/// Folds any path values under `home` back to `~/` inside a TOML document while
/// preserving existing comments, formatting, and key ordering.
pub fn fold_document_home_paths(raw: &str, home: &Path) -> anyhow::Result<String> {
    let mut doc: toml_edit::DocumentMut = raw.parse().map_err(|err| {
        anyhow::Error::new(Coded::wrap(
            Code::ConfigInvalid,
            "invalid TOML document",
            anyhow::Error::new(err),
        ))
    })?;

    fold_table_string(&mut doc, &["skills", "source"], home);
    fold_table_string(&mut doc, &["instructions", "source"], home);

    if let Some(harnesses_tbl) = doc.get_mut("harnesses").and_then(|i| i.as_table_like_mut()) {
        for (_, item) in harnesses_tbl.iter_mut() {
            if let Some(table) = item.as_table_like_mut() {
                fold_key_in_table(table, "config_dir", home);
            }
        }
    }

    if let Some(bundles) = doc.get_mut("bundles").and_then(|i| i.as_table_like_mut()) {
        for (_, item) in bundles.iter_mut() {
            if let Some(table) = item.as_table_like_mut() {
                fold_key_in_table(table, "source", home);
            }
        }
    }

    Ok(doc.to_string())
}

/// Applies surgical `[mcp.servers.<name>]` additions/updates/removals and
/// optional `[bundles.<name>]` removal to a raw TOML configuration document,
/// preserving surrounding comments, `#:schema` directives, and `~/` path folding.
pub fn apply_bundle_config_edits(
    raw: &str,
    mcp_updates: &BTreeMap<String, Option<McpServerConfig>>,
    remove_bundle: Option<&str>,
    home: &Path,
) -> anyhow::Result<String> {
    let mut doc: toml_edit::DocumentMut = raw.parse().context("parsing TOML config for update")?;

    if !mcp_updates.is_empty() {
        let has_inserts = mcp_updates.values().any(Option::is_some);
        if has_inserts {
            if !doc.contains_key("mcp") {
                let mut t = toml_edit::Table::new();
                t.set_implicit(true);
                doc.insert("mcp", toml_edit::Item::Table(t));
            }
            if let Some(mcp_table) = doc.get_mut("mcp").and_then(|i| i.as_table_mut())
                && !mcp_table.contains_key("servers")
            {
                let mut t = toml_edit::Table::new();
                t.set_implicit(true);
                mcp_table.insert("servers", toml_edit::Item::Table(t));
            }
        }

        if let Some(servers_table) = doc
            .get_mut("mcp")
            .and_then(|i| i.as_table_mut())
            .and_then(|m| m.get_mut("servers"))
            .and_then(|s| s.as_table_mut())
        {
            for (name, maybe_srv) in mcp_updates {
                match maybe_srv {
                    Some(srv) => {
                        let rendered = toml::to_string(srv).with_context(|| {
                            format!("serializing MCP server '{name}' for config update")
                        })?;
                        let sub: toml_edit::DocumentMut = rendered
                            .parse()
                            .context("parsing rendered MCP server TOML")?;
                        servers_table.insert(name, toml_edit::Item::Table(sub.as_table().clone()));
                    }
                    None => {
                        servers_table.remove(name);
                    }
                }
            }
        }
    }

    if let Some(bundle_name) = remove_bundle
        && let Some(bundles) = doc.get_mut("bundles").and_then(|i| i.as_table_mut())
    {
        bundles.remove(bundle_name);
    }

    fold_document_home_paths(&doc.to_string(), home)
}

fn fold_table_string(doc: &mut toml_edit::DocumentMut, path: &[&str], home: &Path) {
    let Some((&leaf, parents)) = path.split_last() else {
        return;
    };
    let mut current: &mut dyn toml_edit::TableLike = doc.as_table_mut();
    for &key in parents {
        let Some(next) = current.get_mut(key).and_then(|i| i.as_table_like_mut()) else {
            return;
        };
        current = next;
    }
    fold_key_in_table(current, leaf, home);
}

fn fold_key_in_table(table: &mut dyn toml_edit::TableLike, key: &str, home: &Path) {
    let Some(item) = table.get_mut(key) else {
        return;
    };
    let Some(value) = item.as_value_mut() else {
        return;
    };
    let Some(current) = value.as_str() else {
        return;
    };
    let folded = crate::paths::fold_home_str(current, home);
    if folded != current {
        let decor = value.decor().clone();
        let mut replacement = toml_edit::Value::from(folded);
        *replacement.decor_mut() = decor;
        *value = replacement;
    }
}

/// Returns the default configuration file path (`~/.config/harsync/config.toml`
/// or `$XDG_CONFIG_HOME/harsync/config.toml` when `$XDG_CONFIG_HOME` is absolute).
pub fn default_config_path() -> anyhow::Result<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        let path = PathBuf::from(xdg);
        if path.is_absolute() {
            return Ok(path.join("harsync").join("config.toml"));
        }
    }
    let home = home_dir().context("could not determine home directory")?;
    Ok(home.join(".config").join("harsync").join("config.toml"))
}

/// Resolves the configuration path from `--config`, `$HARSYNC_CONFIG`, or the default path.
pub fn resolve_config_path(explicit: Option<&Path>) -> anyhow::Result<PathBuf> {
    if let Some(path) = explicit {
        return Ok(path.to_path_buf());
    }
    if let Some(env_path) = std::env::var_os("HARSYNC_CONFIG")
        && !env_path.is_empty()
    {
        return Ok(PathBuf::from(env_path));
    }
    default_config_path()
}

fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE").map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME").map(PathBuf::from)
    }
}

impl Config {
    /// Parses and validates a TOML configuration string.
    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        let config: Self = toml::from_str(raw).map_err(|err| {
            anyhow::Error::new(Coded::wrap(
                Code::ConfigInvalid,
                "invalid configuration syntax",
                err.into(),
            ))
        })?;
        config.validate()?;
        Ok(config)
    }

    /// Reads, parses, and validates a configuration file from disk.
    pub fn load(path: &Path) -> anyhow::Result<(Self, String)> {
        let raw = std::fs::read_to_string(path).map_err(|err| {
            anyhow::Error::new(
                Coded::wrap(
                    Code::ConfigInvalid,
                    format!("reading configuration {}", path.display()),
                    err.into(),
                )
                .with("path", path.display().to_string()),
            )
        })?;
        let config = Self::parse(&raw).map_err(|err| {
            if crate::classify(&err).0 == Code::ConfigInvalid {
                anyhow::Error::new(
                    Coded::wrap(
                        Code::ConfigInvalid,
                        format!("invalid configuration in {}", path.display()),
                        err,
                    )
                    .with("path", path.display().to_string()),
                )
            } else {
                err
            }
        })?;
        Ok((config, raw))
    }

    /// Returns the effective MCP target harness names for a server or bundle.
    ///
    /// When `targets` is `None`, selects every declared harness with `mcp = true`
    /// minus `exclude_targets`. When `targets` is `Some(list)`, selects those
    /// declared harnesses directly.
    pub fn effective_mcp_targets(
        &self,
        targets: Option<&[String]>,
        exclude_targets: &[String],
    ) -> Vec<String> {
        if let Some(explicit) = targets {
            return explicit
                .iter()
                .map(|t| self.canonical_declared_name(t).unwrap_or(t).to_string())
                .collect();
        }
        let excluded: BTreeSet<&str> = exclude_targets
            .iter()
            .map(|t| self.canonical_declared_name(t).unwrap_or(t.as_str()))
            .collect();
        self.harnesses
            .iter()
            .filter(|(name, cfg)| cfg.mcp && !excluded.contains(name.as_str()))
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// Resolves a target name (or built-in alias) to the key declared in `self.harnesses`.
    pub fn canonical_declared_name<'a>(&'a self, raw: &'a str) -> Option<&'a str> {
        if let Some((key, _)) = self.harnesses.get_key_value(raw) {
            return Some(key.as_str());
        }
        let canonical = harnesses::canonical_name(raw)?;
        self.harnesses
            .iter()
            .find(|(k, cfg)| !cfg.is_profile() && harnesses::canonical_name(k) == Some(canonical))
            .map(|(k, _)| k.as_str())
    }

    /// Validates cross-field invariants across harnesses, skills, instructions, MCP and bundles.
    pub fn validate(&self) -> anyhow::Result<()> {
        let mut seen_builtin_plain = BTreeSet::new();
        let mut seen_config_dirs = BTreeSet::new();

        for (name, hcfg) in &self.harnesses {
            validate_identifier(name, "harnesses")?;
            if name == "none" {
                return Err(config_invalid("harnesses.none: 'none' is reserved"));
            }

            let has_agent = hcfg.agent.is_some();
            let has_dir = hcfg.config_dir.is_some();

            if has_agent != has_dir {
                return Err(config_invalid(format!(
                    "harnesses.{name}: extra profiles must set both `agent` and `config_dir`"
                )));
            }

            if has_dir {
                // Extra profile entry (e.g. `[harnesses.claude-work]`).
                if harnesses::find(name).is_some() {
                    return Err(config_invalid(format!(
                        "harnesses.{name}: profile name collides with built-in harness '{name}'"
                    )));
                }
                let agent = hcfg.agent.as_deref().unwrap();
                if !harnesses::supports_accounts(agent) {
                    return Err(config_invalid(format!(
                        "harnesses.{name}.agent: '{agent}' does not support isolated config_dir profiles"
                    )));
                }
                let dir = hcfg.config_dir.as_deref().unwrap();
                if !is_absolute_or_tilde(dir) {
                    return Err(config_invalid(format!(
                        "harnesses.{name}.config_dir: must be an absolute or ~/ path"
                    )));
                }
                if !seen_config_dirs.insert(dir.trim_end_matches('/').to_string()) {
                    return Err(config_invalid(format!(
                        "harnesses.{name}.config_dir: duplicates another profile's config_dir"
                    )));
                }
            } else {
                // Built-in harness entry (e.g. `[harnesses.claude]`).
                let Some(canonical) = harnesses::canonical_name(name) else {
                    return Err(anyhow::Error::new(
                        Coded::new(
                            Code::HarnessNotFound,
                            format!(
                                "harnesses.{name}: unknown built-in harness (set `agent` and `config_dir` for an extra profile)"
                            ),
                        )
                        .with("harness", name.as_str()),
                    ));
                };
                if !seen_builtin_plain.insert(canonical) {
                    return Err(config_invalid(format!(
                        "harnesses.{name}: duplicates built-in harness '{canonical}'"
                    )));
                }
            }
        }

        if let Some(skills) = &self.skills
            && skills.source.trim().is_empty()
        {
            return Err(config_invalid("skills.source: cannot be empty"));
        }

        if let Some(instructions) = &self.instructions
            && instructions.source.trim().is_empty()
        {
            return Err(config_invalid("instructions.source: cannot be empty"));
        }

        if let Some(mcp) = &self.mcp {
            for (name, server) in &mcp.servers {
                validate_server_name(name)?;
                let has_cmd = server
                    .command
                    .as_deref()
                    .is_some_and(|c| !c.trim().is_empty());
                let has_url = server.url.as_deref().is_some_and(|u| !u.trim().is_empty());
                if has_cmd == has_url {
                    return Err(config_invalid(format!(
                        "mcp.servers.{name}: set exactly one of command or url"
                    )));
                }
                match server.transport {
                    Some(McpTransport::Stdio) if !has_cmd => {
                        return Err(config_invalid(format!(
                            "mcp.servers.{name}: stdio transport requires command"
                        )));
                    }
                    Some(McpTransport::StreamableHttp) if !has_url => {
                        return Err(config_invalid(format!(
                            "mcp.servers.{name}: streamable-http transport requires url"
                        )));
                    }
                    _ => {}
                }
                if server.targets.is_some() && !server.exclude_targets.is_empty() {
                    return Err(config_invalid(format!(
                        "mcp.servers.{name}: targets and exclude_targets are mutually exclusive"
                    )));
                }
                if let Some(targets) = &server.targets {
                    self.validate_declared_targets(
                        targets,
                        &format!("mcp.servers.{name}.targets"),
                    )?;
                }
                self.validate_declared_targets(
                    &server.exclude_targets,
                    &format!("mcp.servers.{name}.exclude_targets"),
                )?;
                for opt_harness in server.options.keys() {
                    if harnesses::find(opt_harness).is_none() {
                        return Err(config_invalid(format!(
                            "mcp.servers.{name}.options.{opt_harness}: unknown harness"
                        )));
                    }
                }
            }
        }

        for (name, bundle) in &self.bundles {
            validate_identifier(name, "bundles")?;
            if bundle.source.trim().is_empty() {
                return Err(config_invalid(format!(
                    "bundles.{name}.source: cannot be empty"
                )));
            }
            if let Some(plugin) = &bundle.plugin {
                validate_identifier(plugin, &format!("bundles.{name}.plugin"))?;
            }
            if let Some(into) = &bundle.into {
                validate_relative_subpath(into, &format!("bundles.{name}.into"))?;
            }
            if let Some(skills) = &bundle.skills
                && skills.include.is_some()
                && skills.exclude.is_some()
            {
                return Err(config_invalid(format!(
                    "bundles.{name}.skills: include and exclude are mutually exclusive"
                )));
            }
            if let Some(mcp) = &bundle.mcp {
                if mcp.include.is_some() && mcp.exclude.is_some() {
                    return Err(config_invalid(format!(
                        "bundles.{name}.mcp: include and exclude are mutually exclusive"
                    )));
                }
                if mcp.targets.is_some() && !mcp.exclude_targets.is_empty() {
                    return Err(config_invalid(format!(
                        "bundles.{name}.mcp: targets and exclude_targets are mutually exclusive"
                    )));
                }
                if let Some(targets) = &mcp.targets {
                    self.validate_declared_targets(
                        targets,
                        &format!("bundles.{name}.mcp.targets"),
                    )?;
                }
                self.validate_declared_targets(
                    &mcp.exclude_targets,
                    &format!("bundles.{name}.mcp.exclude_targets"),
                )?;
            }
        }

        Ok(())
    }

    fn validate_declared_targets(&self, targets: &[String], key: &str) -> anyhow::Result<()> {
        for target in targets {
            if self.canonical_declared_name(target).is_none() {
                return Err(anyhow::Error::new(
                    Coded::new(
                        Code::HarnessNotFound,
                        format!(
                            "{key}: '{target}' is not declared under [harnesses]; add [harnesses.{target}] first"
                        ),
                    )
                    .with("key", key)
                    .with("target", target.as_str()),
                ));
            }
        }
        Ok(())
    }
}

fn config_invalid(message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(Coded::new(Code::ConfigInvalid, message))
}

fn is_absolute_or_tilde(path: &str) -> bool {
    path == "~"
        || path.starts_with("~/")
        || path.starts_with("~\\")
        || Path::new(path).is_absolute()
}

fn validate_identifier(name: &str, scope: &str) -> anyhow::Result<()> {
    let mut chars = name.chars();
    let valid = chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if !valid {
        return Err(config_invalid(format!(
            "{scope}.{name}: name must start with a letter or digit and contain only letters, digits, '.', '_' or '-'"
        )));
    }
    Ok(())
}

fn validate_server_name(name: &str) -> anyhow::Result<()> {
    let mut chars = name.chars();
    let valid = name.len() <= 128
        && chars
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
    if !valid {
        return Err(config_invalid(format!(
            "mcp.servers.{name}: invalid server name"
        )));
    }
    Ok(())
}

fn validate_relative_subpath(subpath: &str, key: &str) -> anyhow::Result<()> {
    let path = Path::new(subpath);
    if subpath.is_empty() || path.is_absolute() || subpath.starts_with('~') {
        return Err(config_invalid(format!(
            "{key}: must be a safe relative path"
        )));
    }
    for component in path.components() {
        match component {
            std::path::Component::Normal(_) => {}
            _ => {
                return Err(config_invalid(format!(
                    "{key}: cannot contain '.', '..' or root segments"
                )));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_CONFIG: &str = r#"#:schema https://raw.githubusercontent.com/garysassano/harsync/v0.1.0/schema/config.schema.json

[skills]
source = "~/.agents/skills"
follow_source_links = true

[instructions]
source = "~/.agents/AGENTS.md"

[harnesses.claude]
[harnesses.codex]
[harnesses.opencode]
[harnesses.antigravity]
[harnesses.kiro]
[harnesses.pi]
[harnesses.omp]
instructions = false

[harnesses.claude-work]
agent = "claude"
config_dir = "~/.claude-work"
skills = false
instructions = false

[mcp.servers.docs]
transport = "stdio"
command = "npx"
args = ["-y", "@example/docs-mcp@1.0.0"]

[bundles.starter]
source = "https://github.com/example/agent-plugins.git"
plugin = "starter"

[bundles.starter.skills]
include = ["code-review", "release-notes"]

[bundles.starter.mcp]
include = ["docs"]
"#;

    #[test]
    fn parses_unified_harness_first_config() {
        let cfg = Config::parse(SAMPLE_CONFIG).expect("sample config is valid");
        assert_eq!(cfg.harnesses.len(), 8);
        assert_eq!(cfg.harnesses["claude-work"].skills, Some(false));
        assert!(!cfg.harnesses["omp"].instructions);
        // MCP server defaults to all 8 declared MCP-enabled harnesses.
        let srv = &cfg.mcp.as_ref().unwrap().servers["docs"];
        assert_eq!(
            cfg.effective_mcp_targets(srv.targets.as_deref(), &srv.exclude_targets)
                .len(),
            8
        );
        assert_eq!(
            check_schema_header(SAMPLE_CONFIG, "0.1.0"),
            SchemaHeaderStatus::Current
        );
    }

    #[test]
    fn rejects_profile_colliding_with_built_in_harness() {
        let err = Config::parse(
            r#"
[harnesses.agy]
agent = "claude"
config_dir = "~/.claude-work"
"#,
        )
        .unwrap_err();
        assert_eq!(crate::classify(&err).0, Code::ConfigInvalid);
    }

    #[test]
    fn rejects_bundle_with_both_include_and_exclude() {
        let err = Config::parse(
            r#"
[bundles.demo]
source = "owner/repo"

[bundles.demo.skills]
include = ["a"]
exclude = []
"#,
        )
        .unwrap_err();
        assert_eq!(crate::classify(&err).0, Code::ConfigInvalid);
    }

    #[test]
    fn rejects_undeclared_harness_in_mcp_targets() {
        let err = Config::parse(
            r#"
[harnesses.claude]

[mcp.servers.docs]
command = "demo"
targets = ["codex"]
"#,
        )
        .unwrap_err();
        assert_eq!(crate::classify(&err).0, Code::HarnessNotFound);
    }

    #[test]
    fn fold_document_home_paths_preserves_comments_and_folds_boundaries() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("alice");
        let sibling = tmp.path().join("alice2");
        let skills_abs = home.join(".agents").join("skills");
        let instr_abs = home.join(".agents").join("AGENTS.md");
        let work_abs = home.join(".claude-work");
        let other_abs = sibling.join(".codex-other");

        let toml_path = |p: &Path| p.to_string_lossy().replace('\\', "/");
        let other_str = toml_path(&other_abs);
        let raw = format!(
            "# Leading comment stays at the top\n\
[skills]\n\
source = \"{}\" # inline comment\n\n\
[instructions]\n\
source = \"{}\"\n\n\
[harnesses.claude]\n\n\
[harnesses.work]\n\
agent = \"claude\"\n\
config_dir = \"{}\"\n\n\
[harnesses.other]\n\
agent = \"codex\"\n\
config_dir = \"{}\"\n",
            toml_path(&skills_abs),
            toml_path(&instr_abs),
            toml_path(&work_abs),
            other_str
        );
        let folded = fold_document_home_paths(&raw, &home).unwrap();
        assert!(folded.starts_with("# Leading comment stays at the top\n"));
        assert!(folded.contains("source = \"~/.agents/skills\" # inline comment"));
        assert!(folded.contains("source = \"~/.agents/AGENTS.md\""));
        assert!(folded.contains("config_dir = \"~/.claude-work\""));
        assert!(folded.contains(&format!("config_dir = \"{other_str}\"")));
        Config::parse(&folded).expect("folded document remains valid");
    }

    fn config_schema() -> String {
        let mut settings = schemars::generate::SchemaSettings::draft07();
        settings.inline_subschemas = false;
        let generator = settings.into_generator();
        let mut value = serde_json::to_value(generator.into_root_schema_for::<Config>()).unwrap();
        refs_alone(&mut value);
        let mut rendered = serde_json::to_string_pretty(&value).unwrap();
        rendered.push('\n');
        rendered
    }

    fn refs_alone(value: &mut serde_json::Value) {
        use serde_json::{Value, json};
        match value {
            Value::Object(object) => {
                if object.len() > 1
                    && let Some(reference) = object.remove("$ref")
                {
                    object.insert("allOf".into(), json!([{ "$ref": reference }]));
                }
                object.values_mut().for_each(refs_alone);
            }
            Value::Array(items) => items.iter_mut().for_each(refs_alone),
            _ => {}
        }
    }

    #[test]
    fn the_published_schema_matches_the_config() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../schema/config.schema.json");
        let schema = config_schema();
        if std::env::var_os("HARSYNC_WRITE_SCHEMA").is_some() {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&path, &schema).unwrap();
        }
        let published = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(
            published.replace("\r\n", "\n") == schema,
            "schema/config.schema.json is out of date; regenerate it with \
             `HARSYNC_WRITE_SCHEMA=1 cargo test -p harsync-core --lib published_schema`"
        );
    }
}
