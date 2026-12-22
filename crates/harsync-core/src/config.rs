//! Desired-state TOML configuration (`~/.config/harsync/config.toml`) with
//! composable layers (`[include].layers`) and additive per-tree scopes
//! (`[include].scopes`).
//!
//! Built-in harnesses and extra profiles live in `[harnesses]` using either
//! `claude = true` / `omp = false` or an inline/subtable configuration. MCP
//! servers live directly under `[mcp.<name>]`, bundles under `[bundles.<name>]`,
//! and global defaults under `[settings]`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::paths::{Env, expand_home, lexical_clean};
use crate::{Code, Coded, harnesses};

/// Repository URL prefix for the published JSON Schema.
pub const SCHEMA_URL_BASE: &str = "https://raw.githubusercontent.com/garysassano/harsync";

/// Scope identifier for the root config file and its per-machine layers.
pub const ROOT_SCOPE: &str = "root";

/// Runtime provenance metadata recorded when loading a config (and any layers/scopes).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ConfigProvenance {
    /// Root config file path (empty when parsed directly from a string).
    pub root_path: PathBuf,
    /// Per-machine layer files that existed and were merged in order.
    pub loaded_layers: Vec<PathBuf>,
    /// Additive scope files that matched `[include].scopes` and were merged.
    pub loaded_scopes: Vec<PathBuf>,
    /// Harness name -> owning scope ID (`ROOT_SCOPE` or scope file path string).
    pub harness_scope: BTreeMap<String, String>,
    /// Harness name -> declaring config file path.
    pub harness_file: BTreeMap<String, PathBuf>,
    /// MCP server name -> owning scope ID.
    pub mcp_scope: BTreeMap<String, String>,
    /// MCP server name -> declaring config file path.
    pub mcp_file: BTreeMap<String, PathBuf>,
    /// Bundle name -> owning scope ID.
    pub bundle_scope: BTreeMap<String, String>,
    /// Bundle name -> declaring config file path (used to locate sibling `harsync.lock`).
    pub bundle_file: BTreeMap<String, PathBuf>,
    /// Per-scope `[skills]` declarations (scoped strictly to harnesses in that scope).
    pub scope_skills: BTreeMap<String, SkillsConfig>,
    /// Per-scope `[instructions]` declarations (scoped strictly to harnesses in that scope).
    pub scope_instructions: BTreeMap<String, InstructionsConfig>,
}

/// Top-level `harsync` desired-state configuration.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Optional per-machine layers and additive per-tree scopes (root config only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include: Option<IncludeConfig>,
    /// Optional global defaults (root config only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<SettingsConfig>,
    /// Skill fan-out source settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills: Option<SkillsConfig>,
    /// Single-file global instructions settings (for example `AGENTS.md`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<InstructionsConfig>,
    /// Harnesses managed on this machine (`name = true`, `name = false`, or table).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub harnesses: BTreeMap<String, HarnessEntry>,
    /// Portable MCP server declarations (`[mcp.<name>]`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub mcp: BTreeMap<String, McpServerConfig>,
    /// Agent Plugins bundles (`[bundles.<name>]`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub bundles: BTreeMap<String, BundleConfig>,
    /// Provenance metadata populated by [`Config::load_with_includes`].
    #[serde(skip)]
    #[cfg_attr(test, schemars(skip))]
    pub provenance: ConfigProvenance,
}

/// Composable file inclusion directives (allowed in the root config only).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct IncludeConfig {
    /// Per-machine override files (missing files are ignored; entries replace root entries).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub layers: Vec<String>,
    /// Additive per-tree scope files or `*` globs (collisions are errors; untargeted resources stay within their scope).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<String>,
}

/// Global `harsync` defaults (allowed in the root config only).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct SettingsConfig {
    /// Default per-server timeout in seconds for `harsync mcp check --live`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_timeout_secs: Option<u64>,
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

/// A `[harnesses]` entry: either a boolean (`claude = true` / `omp = false`) or
/// a detailed [`HarnessConfig`] table (`antigravity = { skills = true }`).
///
/// Uses a custom Serde visitor rather than `#[serde(untagged)]` so typos inside
/// tables report exact `deny_unknown_fields` diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HarnessEntry {
    /// Simple enable/disable flag (`false` is equivalent to omitting the harness).
    Enabled(bool),
    /// Full harness or profile configuration table.
    Detailed(HarnessConfig),
}

impl HarnessEntry {
    /// Returns the effective [`HarnessConfig`], or `None` when disabled (`false`).
    pub fn as_config(&self) -> Option<HarnessConfig> {
        match self {
            Self::Enabled(false) => None,
            Self::Enabled(true) => Some(HarnessConfig::default()),
            Self::Detailed(cfg) => Some(cfg.clone()),
        }
    }

    /// Returns true when this entry explicitly disables a harness (`= false`).
    pub fn is_disabled(&self) -> bool {
        matches!(self, Self::Enabled(false))
    }
}

impl Serialize for HarnessEntry {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Enabled(v) => serializer.serialize_bool(*v),
            Self::Detailed(cfg) => cfg.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for HarnessEntry {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct HarnessEntryVisitor;

        impl<'de> Visitor<'de> for HarnessEntryVisitor {
            type Value = HarnessEntry;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a boolean or harness configuration table")
            }

            fn visit_bool<E: de::Error>(self, value: bool) -> Result<Self::Value, E> {
                Ok(HarnessEntry::Enabled(value))
            }

            fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
                let cfg = HarnessConfig::deserialize(de::value::MapAccessDeserializer::new(map))?;
                Ok(HarnessEntry::Detailed(cfg))
            }
        }

        deserializer.deserialize_any(HarnessEntryVisitor)
    }
}

#[cfg(test)]
impl schemars::JsonSchema for HarnessEntry {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("HarnessEntry")
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let detailed = generator.subschema_for::<HarnessConfig>();
        schemars::json_schema!({
            "description": "Enable with `true`, disable/remove in a layer with `false`, or configure options in a table.",
            "anyOf": [
                { "type": "boolean" },
                detailed
            ]
        })
    }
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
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

/// Reference to an environment variable (`{ from_env = "VAR_NAME" }`).
#[derive(Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
struct FromEnvTable {
    /// Environment variable name whose value is supplied at runtime.
    from_env: String,
}

impl<'de> Deserialize<'de> for EnvValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct EnvValueVisitor;

        impl<'de> Visitor<'de> for EnvValueVisitor {
            type Value = EnvValue;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a string or { from_env = \"VAR\" }")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(EnvValue::Literal(value.to_string()))
            }

            fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
                let table = FromEnvTable::deserialize(de::value::MapAccessDeserializer::new(map))?;
                Ok(EnvValue::FromEnv {
                    from_env: table.from_env,
                })
            }
        }

        deserializer.deserialize_any(EnvValueVisitor)
    }
}

#[cfg(test)]
impl schemars::JsonSchema for EnvValue {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("EnvValue")
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let reference = FromEnvTable::json_schema(generator);
        schemars::json_schema!({
            "description": "Either a non-secret literal string or an environment variable reference.",
            "anyOf": [
                reference,
                { "description": "Non-secret literal string value.", "type": "string" }
            ]
        })
    }
}

/// Portable MCP server declaration rendered into each target harness's native format.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct McpServerConfig {
    /// Server transport (`stdio` or `streamable-http`). Inferred from `command`/`url` when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<McpTransport>,
    /// Executable name or path for `stdio` servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Command-line arguments for `stdio` servers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Environment variable names passed through unchanged (`VAR = { from_env = "VAR" }`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pass_env: Vec<String>,
    /// Explicit environment variables (literals or `{ from_env = "SOURCE_VAR" }` renames).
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
    /// Omit to sync to every MCP-enabled harness in the declaring scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub targets: Option<Vec<String>>,
    /// Optional list of declared harnesses to exclude from this server (mutually exclusive with `targets`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude_targets: Vec<String>,
    /// Extra per-harness non-portable fields (for example `options.opencode = { protocol = "legacy" }`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub options: BTreeMap<String, BTreeMap<String, serde_json::Value>>,
}

impl McpServerConfig {
    /// Returns the merged environment map combining `pass_env` (as same-name
    /// `FromEnv` entries) with explicit `env` entries.
    pub fn effective_env(&self) -> BTreeMap<String, EnvValue> {
        let mut merged = self.env.clone();
        for var in &self.pass_env {
            merged
                .entry(var.clone())
                .or_insert_with(|| EnvValue::FromEnv {
                    from_env: var.clone(),
                });
        }
        merged
    }
}

/// Agent Plugins bundle declaration (`[bundles.<name>]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct BundleConfig {
    /// Git repository URL, `owner/repo` shorthand, or local directory path.
    pub source: String,
    /// Plugin name inside the source repository (defaults to the bundle table name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin: Option<String>,
    /// Optional relative path inside the source repository to a plain skills directory
    /// without a `plugin.json` manifest (mutually exclusive with `plugin`, skills only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Optional Git ref (branch, tag, or commit SHA) requested for this bundle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev: Option<String>,
    /// Optional subdirectory inside `[skills].source` to unpack bundle skills into.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub into: Option<String>,
    /// Skill names to unpack (`["*"]` selects all current and future upstream skills).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<String>,
    /// Skill names to exclude (valid only when `skills = ["*"]`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude_skills: Vec<String>,
    /// MCP server names to enable (`["*"]` selects all current and future upstream servers).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp: Vec<String>,
    /// MCP server names to exclude (valid only when `mcp = ["*"]`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude_mcp: Vec<String>,
    /// Optional target allowlist applied to MCP servers supplied by this bundle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub targets: Option<Vec<String>>,
    /// Optional target exclusion list applied to MCP servers supplied by this bundle.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude_targets: Vec<String>,
    /// Per-server routing, env/header, and harness-option overrides for MCP servers supplied by this bundle.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub overrides: BTreeMap<String, BundleMcpOverride>,
}

impl BundleConfig {
    /// Returns true if `skills` selects all upstream skills (`["*"]`).
    pub fn selects_all_skills(&self) -> bool {
        self.skills.len() == 1 && self.skills[0] == "*"
    }

    /// Returns true if `mcp` selects all upstream MCP servers (`["*"]`).
    pub fn selects_all_mcp(&self) -> bool {
        self.mcp.len() == 1 && self.mcp[0] == "*"
    }

    /// Returns whether a skill name is selected by this bundle declaration.
    pub fn selects_skill(&self, name: &str) -> bool {
        if self.selects_all_skills() {
            !self.exclude_skills.iter().any(|e| e == name)
        } else {
            self.skills.iter().any(|i| i == name)
        }
    }

    /// Returns whether an MCP server name is selected by this bundle declaration.
    pub fn selects_mcp(&self, name: &str) -> bool {
        if self.selects_all_mcp() {
            !self.exclude_mcp.iter().any(|e| e == name)
        } else {
            self.mcp.iter().any(|i| i == name)
        }
    }
}

/// Restricted per-server override under `[bundles.<bundle>.overrides.<server>]`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct BundleMcpOverride {
    /// Override target allowlist for this bundled server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub targets: Option<Vec<String>>,
    /// Override target exclusion list for this bundled server.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude_targets: Vec<String>,
    /// Additional same-name environment variables to pass through.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pass_env: Vec<String>,
    /// Additional or overridden `env` entries.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, EnvValue>,
    /// Additional or overridden HTTP headers.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, EnvValue>,
    /// Override bearer token environment variable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bearer_token_env: Option<String>,
    /// Per-harness extra native fields (`options.<harness>.<key> = value`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub options: BTreeMap<String, BTreeMap<String, serde_json::Value>>,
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

impl Config {
    /// Parses and validates a single TOML configuration string.
    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        let mut cfg = Self::parse_raw(raw, None)?;
        cfg.record_single_file_provenance(Path::new(""));
        cfg.validate()?;
        Ok(cfg)
    }

    /// Loads a single configuration file (without resolving `[include]`).
    pub fn load(path: &Path) -> anyhow::Result<(Self, String)> {
        let raw = read_config_file(path, "config")?;
        let mut cfg = Self::parse_raw(&raw, Some(path))?;
        cfg.record_single_file_provenance(path);
        cfg.validate()?;
        Ok((cfg, raw))
    }

    /// Loads the root configuration file together with any `[include].layers`
    /// (per-machine overrides) and `[include].scopes` (additive per-tree scopes).
    pub fn load_with_includes(path: &Path, env: &Env) -> anyhow::Result<(Self, String)> {
        let raw = read_config_file(path, "config")?;
        let root_path = lexical_clean(path);
        let root_dir = root_path
            .parent()
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf);

        let mut merged = Self::parse_raw(&raw, Some(&root_path))?;
        merged.record_single_file_provenance(&root_path);
        let include = merged.include.clone().unwrap_or_default();

        for layer in &include.layers {
            let path = resolve_include_path(layer, &root_dir, &env.home);
            if path.exists() {
                merged.apply_layer(Self::load_included(&path, "layer")?, path);
            }
        }
        merged.drop_disabled_harnesses();

        let mut scopes = BTreeSet::new();
        for pattern in &include.scopes {
            scopes.extend(
                expand_scope_glob(pattern, &root_dir, &env.home)
                    .iter()
                    .map(|path| lexical_clean(path)),
            );
        }
        scopes.remove(&root_path);
        for path in scopes {
            merged.add_scope(Self::load_included(&path, "scope")?, path)?;
        }

        merged.validate()?;
        Ok((merged, raw))
    }

    /// Reads a layer or scope file, which may not have root-only sections.
    fn load_included(path: &Path, kind: &str) -> anyhow::Result<Self> {
        let cfg = Self::parse_raw(&read_config_file(path, kind)?, Some(path))?;
        for (section, present) in [
            ("include", cfg.include.is_some()),
            ("settings", cfg.settings.is_some()),
        ] {
            if present {
                return Err(anyhow::Error::new(
                    Coded::new(
                        Code::ConfigInvalid,
                        format!(
                            "{}: [{section}] is allowed in the root config only",
                            path.display()
                        ),
                    )
                    .with("path", path.display().to_string()),
                ));
            }
        }
        Ok(cfg)
    }

    /// Merges a per-machine layer, whose entries replace existing ones.
    fn apply_layer(&mut self, layer: Self, path: PathBuf) {
        if let Some(skills) = layer.skills {
            self.skills = Some(skills);
        }
        if let Some(instructions) = layer.instructions {
            self.instructions = Some(instructions);
        }
        for (name, entry) in layer.harnesses {
            self.insert_harness(name, entry, ROOT_SCOPE, &path);
        }
        for (name, server) in layer.mcp {
            self.insert_mcp(name, server, ROOT_SCOPE, &path);
        }
        for (name, bundle) in layer.bundles {
            self.insert_bundle(name, bundle, ROOT_SCOPE, &path);
        }
        self.provenance.loaded_layers.push(path);
    }

    /// Adds a per-tree scope, which may not touch entries of other files.
    fn add_scope(&mut self, scope: Self, path: PathBuf) -> anyhow::Result<()> {
        let id = path.display().to_string();
        if let Some(skills) = scope.skills {
            self.provenance.scope_skills.insert(id.clone(), skills);
        }
        if let Some(instructions) = scope.instructions {
            self.provenance
                .scope_instructions
                .insert(id.clone(), instructions);
        }
        for (name, entry) in scope.harnesses {
            if entry.is_disabled() {
                return Err(anyhow::Error::new(
                    Coded::new(
                        Code::ConfigInvalid,
                        format!(
                            "{id}: scope files are additive only and cannot set harnesses.{name} = false"
                        ),
                    )
                    .with("path", id)
                    .with("harness", name),
                ));
            }
            let previous = self.provenance.harness_file.get(&name);
            ensure_declared_once("harnesses", "harness", &name, previous, &path)?;
            self.insert_harness(name, entry, &id, &path);
        }
        for (name, server) in scope.mcp {
            let previous = self.provenance.mcp_file.get(&name);
            ensure_declared_once("mcp", "server", &name, previous, &path)?;
            self.insert_mcp(name, server, &id, &path);
        }
        for (name, bundle) in scope.bundles {
            let previous = self.provenance.bundle_file.get(&name);
            ensure_declared_once("bundles", "bundle", &name, previous, &path)?;
            self.insert_bundle(name, bundle, &id, &path);
        }
        self.provenance.loaded_scopes.push(path);
        Ok(())
    }

    fn insert_harness(&mut self, name: String, entry: HarnessEntry, scope: &str, file: &Path) {
        let from = &mut self.provenance;
        from.harness_scope.insert(name.clone(), scope.to_string());
        from.harness_file.insert(name.clone(), file.to_path_buf());
        self.harnesses.insert(name, entry);
    }

    fn insert_mcp(&mut self, name: String, server: McpServerConfig, scope: &str, file: &Path) {
        let from = &mut self.provenance;
        from.mcp_scope.insert(name.clone(), scope.to_string());
        from.mcp_file.insert(name.clone(), file.to_path_buf());
        self.mcp.insert(name, server);
    }

    fn insert_bundle(&mut self, name: String, bundle: BundleConfig, scope: &str, file: &Path) {
        let from = &mut self.provenance;
        from.bundle_scope.insert(name.clone(), scope.to_string());
        from.bundle_file.insert(name.clone(), file.to_path_buf());
        self.bundles.insert(name, bundle);
    }

    /// Forgets harnesses set to `false`, which means the same as leaving them out.
    fn drop_disabled_harnesses(&mut self) {
        let from = &mut self.provenance;
        self.harnesses.retain(|name, entry| {
            if entry.is_disabled() {
                from.harness_scope.remove(name);
                from.harness_file.remove(name);
            }
            !entry.is_disabled()
        });
    }

    fn parse_raw(raw: &str, path: Option<&Path>) -> anyhow::Result<Self> {
        toml::from_str(raw).map_err(|err| {
            let msg = match path {
                Some(p) => format!("invalid TOML in {}: {err}", p.display()),
                None => format!("invalid TOML configuration: {err}"),
            };
            let mut coded = Coded::wrap(Code::ConfigInvalid, msg, err.into());
            if let Some(p) = path {
                coded = coded.with("path", p.display().to_string());
            }
            anyhow::Error::new(coded)
        })
    }

    fn record_single_file_provenance(&mut self, path: &Path) {
        self.provenance.root_path = path.to_path_buf();
        let file = path.to_path_buf();
        for name in self.harnesses.keys() {
            self.provenance
                .harness_scope
                .insert(name.clone(), ROOT_SCOPE.to_string());
            self.provenance
                .harness_file
                .insert(name.clone(), file.clone());
        }
        for name in self.mcp.keys() {
            self.provenance
                .mcp_scope
                .insert(name.clone(), ROOT_SCOPE.to_string());
            self.provenance.mcp_file.insert(name.clone(), file.clone());
        }
        for name in self.bundles.keys() {
            self.provenance
                .bundle_scope
                .insert(name.clone(), ROOT_SCOPE.to_string());
            self.provenance
                .bundle_file
                .insert(name.clone(), file.clone());
        }
    }

    /// Returns enabled harnesses (excluding `= false`) as `(name, HarnessConfig)`.
    pub fn enabled_harnesses(&self) -> Vec<(&str, HarnessConfig)> {
        self.harnesses
            .iter()
            .filter_map(|(name, entry)| entry.as_config().map(|cfg| (name.as_str(), cfg)))
            .collect()
    }

    /// Returns the owning scope ID for a harness (`ROOT_SCOPE` if unset).
    pub fn harness_scope(&self, name: &str) -> &str {
        self.provenance
            .harness_scope
            .get(name)
            .map(String::as_str)
            .unwrap_or(ROOT_SCOPE)
    }

    /// Returns the owning scope ID for a declared MCP server (`ROOT_SCOPE` if unset).
    pub fn mcp_scope(&self, name: &str) -> &str {
        self.provenance
            .mcp_scope
            .get(name)
            .map(String::as_str)
            .unwrap_or(ROOT_SCOPE)
    }

    /// Returns the owning scope ID for a declared bundle (`ROOT_SCOPE` if unset).
    pub fn bundle_scope(&self, name: &str) -> &str {
        self.provenance
            .bundle_scope
            .get(name)
            .map(String::as_str)
            .unwrap_or(ROOT_SCOPE)
    }

    /// Returns the `[skills]` config applicable to `scope_id`.
    pub fn skills_for_scope(&self, scope_id: &str) -> Option<&SkillsConfig> {
        if scope_id == ROOT_SCOPE {
            self.skills.as_ref()
        } else {
            self.provenance.scope_skills.get(scope_id)
        }
    }

    /// Returns the `[instructions]` config applicable to `scope_id`.
    pub fn instructions_for_scope(&self, scope_id: &str) -> Option<&InstructionsConfig> {
        if scope_id == ROOT_SCOPE {
            self.instructions.as_ref()
        } else {
            self.provenance.scope_instructions.get(scope_id)
        }
    }

    /// Returns the sorted list of enabled harness names supporting MCP within
    /// `scope_id`.
    pub fn default_mcp_targets_in_scope(&self, scope_id: &str) -> Vec<String> {
        let mut targets = Vec::new();
        for (name, hcfg) in self.enabled_harnesses() {
            if !hcfg.mcp || self.harness_scope(name) != scope_id {
                continue;
            }
            let agent = hcfg
                .agent
                .as_deref()
                .and_then(harnesses::canonical_name)
                .or_else(|| harnesses::canonical_name(name));
            if let Some(canonical) = agent
                && harnesses::find(canonical).is_some_and(|s| s.mcp.is_some())
            {
                targets.push(name.to_string());
            }
        }
        targets
    }

    /// Computes effective MCP targets for a server or bundle declared in `scope_id`.
    ///
    /// - If `targets` is `Some(list)`: uses that explicit list (may cross scopes).
    /// - Otherwise: all MCP-enabled harnesses in `scope_id` minus `exclude_targets`.
    pub fn effective_mcp_targets_in_scope(
        &self,
        scope_id: &str,
        targets: Option<&[String]>,
        exclude_targets: &[String],
    ) -> Vec<String> {
        if let Some(explicit) = targets {
            return explicit.to_vec();
        }
        let excluded: BTreeSet<&str> = exclude_targets.iter().map(String::as_str).collect();
        self.default_mcp_targets_in_scope(scope_id)
            .into_iter()
            .filter(|name| !excluded.contains(name.as_str()))
            .collect()
    }

    /// Convenience wrapper computing effective MCP targets in [`ROOT_SCOPE`].
    pub fn effective_mcp_targets(
        &self,
        targets: Option<&[String]>,
        exclude_targets: &[String],
    ) -> Vec<String> {
        self.effective_mcp_targets_in_scope(ROOT_SCOPE, targets, exclude_targets)
    }

    /// Validates semantic constraints across harnesses, profiles, MCP servers, and bundles.
    pub fn validate(&self) -> anyhow::Result<()> {
        let from = &self.provenance;
        let sources = [
            (
                "skills",
                self.skills
                    .iter()
                    .map(|s| (ROOT_SCOPE, &s.source))
                    .chain(
                        from.scope_skills
                            .iter()
                            .map(|(id, s)| (id.as_str(), &s.source)),
                    )
                    .collect::<Vec<_>>(),
            ),
            (
                "instructions",
                self.instructions
                    .iter()
                    .map(|i| (ROOT_SCOPE, &i.source))
                    .chain(
                        from.scope_instructions
                            .iter()
                            .map(|(id, i)| (id.as_str(), &i.source)),
                    )
                    .collect(),
            ),
        ];
        for (section, declared) in sources {
            for (scope, source) in declared {
                if source.trim().is_empty() {
                    let file = match scope {
                        ROOT_SCOPE => String::new(),
                        path => format!("{path}: "),
                    };
                    return Err(anyhow::Error::new(Coded::new(
                        Code::ConfigInvalid,
                        format!("{file}{section}.source must not be empty"),
                    )));
                }
            }
        }

        let mut seen_canonical_builtins: BTreeMap<&'static str, String> = BTreeMap::new();
        let mut declared_targets: BTreeSet<String> = BTreeSet::new();

        for (name, hcfg) in self.enabled_harnesses() {
            if hcfg.agent.is_some() || hcfg.config_dir.is_some() {
                // Extra profile: both `agent` and `config_dir` are required.
                if harnesses::find(name).is_some() {
                    return Err(anyhow::Error::new(
                        Coded::new(
                            Code::ConfigInvalid,
                            format!(
                                "harnesses.{name}: profile name cannot collide with built-in harness '{name}'; pick a distinct profile name such as '{name}-work'"
                            ),
                        )
                        .with("harness", name),
                    ));
                }
                let Some(agent_raw) = hcfg.agent.as_deref() else {
                    return Err(anyhow::Error::new(
                        Coded::new(
                            Code::ConfigInvalid,
                            format!(
                                "harnesses.{name}: extra profile with config_dir must also set `agent`"
                            ),
                        )
                        .with("harness", name),
                    ));
                };
                let Some(dir) = hcfg.config_dir.as_deref() else {
                    return Err(anyhow::Error::new(
                        Coded::new(
                            Code::ConfigInvalid,
                            format!(
                                "harnesses.{name}: extra profile with agent must also set `config_dir`"
                            ),
                        )
                        .with("harness", name),
                    ));
                };
                if dir.trim().is_empty() {
                    return Err(anyhow::Error::new(
                        Coded::new(
                            Code::ConfigInvalid,
                            format!("harnesses.{name}.config_dir must not be empty"),
                        )
                        .with("harness", name),
                    ));
                }
                let Some(canonical) = harnesses::canonical_name(agent_raw) else {
                    return Err(anyhow::Error::new(
                        Coded::new(
                            Code::HarnessNotFound,
                            format!("harnesses.{name}: unknown harness '{agent_raw}'"),
                        )
                        .with("harness", name)
                        .with("agent", agent_raw),
                    ));
                };
                if !harnesses::supports_profiles(canonical) {
                    return Err(anyhow::Error::new(
                        Coded::new(
                            Code::ConfigInvalid,
                            format!(
                                "harnesses.{name}: '{canonical}' does not support multiple profiles via config_dir"
                            ),
                        )
                        .with("harness", name)
                        .with("agent", canonical),
                    ));
                }
                declared_targets.insert(name.to_string());
            } else {
                // Built-in harness.
                let Some(canonical) = harnesses::canonical_name(name) else {
                    return Err(anyhow::Error::new(
                        Coded::new(
                            Code::HarnessNotFound,
                            format!(
                                "unknown harness '{name}' (if this is an extra profile, set `agent` and `config_dir`)"
                            ),
                        )
                        .with("harness", name),
                    ));
                };
                if let Some(prev) = seen_canonical_builtins.insert(canonical, name.to_string()) {
                    return Err(anyhow::Error::new(
                        Coded::new(
                            Code::ConfigInvalid,
                            format!(
                                "duplicate built-in harness '{canonical}' declared as both '{prev}' and '{name}'"
                            ),
                        )
                        .with("harness", canonical),
                    ));
                }
                declared_targets.insert(name.to_string());
                declared_targets.insert(canonical.to_string());
            }
        }

        for (name, server) in &self.mcp {
            validate_mcp_server(name, server, &declared_targets)?;
        }

        for (name, bundle) in &self.bundles {
            if bundle.source.trim().is_empty() {
                return Err(anyhow::Error::new(
                    Coded::new(
                        Code::ConfigInvalid,
                        format!("bundles.{name}.source must not be empty"),
                    )
                    .with("bundle", name.as_str()),
                ));
            }
            if let Some(into) = bundle.into.as_deref() {
                validate_bundle_relative_path(name, "into", into)?;
            }
            if let Some(rel_path) = bundle.path.as_deref() {
                if bundle.plugin.is_some() {
                    return Err(anyhow::Error::new(
                        Coded::new(
                            Code::ConfigInvalid,
                            format!("bundles.{name}: specify either `plugin` or `path`, not both"),
                        )
                        .with("bundle", name.as_str()),
                    ));
                }
                validate_bundle_relative_path(name, "path", rel_path)?;
                if !bundle.mcp.is_empty()
                    || !bundle.exclude_mcp.is_empty()
                    || bundle.targets.is_some()
                    || !bundle.exclude_targets.is_empty()
                    || !bundle.overrides.is_empty()
                {
                    return Err(anyhow::Error::new(
                        Coded::new(
                            Code::ConfigInvalid,
                            format!(
                                "bundles.{name}: plain skills directory bundles (`path`) cannot declare MCP servers, targets, or overrides"
                            ),
                        )
                        .with("bundle", name.as_str()),
                    ));
                }
            }
            validate_bundle_selection(
                name,
                "skills",
                &bundle.skills,
                "exclude_skills",
                &bundle.exclude_skills,
            )?;
            validate_bundle_selection(
                name,
                "mcp",
                &bundle.mcp,
                "exclude_mcp",
                &bundle.exclude_mcp,
            )?;
            validate_target_filters(
                &format!("bundles.{name}"),
                bundle.targets.as_deref(),
                &bundle.exclude_targets,
                &declared_targets,
            )?;
            for (srv_name, ov) in &bundle.overrides {
                if !bundle.selects_mcp(srv_name) {
                    return Err(anyhow::Error::new(
                        Coded::new(
                            Code::ConfigInvalid,
                            format!(
                                "bundles.{name}.overrides.{srv_name}: server '{srv_name}' is not selected by bundles.{name}.mcp"
                            ),
                        )
                        .with("bundle", name.as_str())
                        .with("server", srv_name.as_str()),
                    ));
                }
                validate_target_filters(
                    &format!("bundles.{name}.overrides.{srv_name}"),
                    ov.targets.as_deref(),
                    &ov.exclude_targets,
                    &declared_targets,
                )?;
                validate_pass_env_and_env(
                    &format!("bundles.{name}.overrides.{srv_name}"),
                    &ov.pass_env,
                    &ov.env,
                )?;
            }
        }

        Ok(())
    }
}

fn read_config_file(path: &Path, kind: &str) -> anyhow::Result<String> {
    fs::read_to_string(path).map_err(|err| {
        anyhow::Error::new(
            Coded::wrap(
                Code::ConfigInvalid,
                format!("failed to read {kind} file {}", path.display()),
                err.into(),
            )
            .with("path", path.display().to_string()),
        )
    })
}

fn ensure_declared_once(
    section: &str,
    kind: &str,
    name: &str,
    previous: Option<&PathBuf>,
    path: &Path,
) -> anyhow::Result<()> {
    let Some(previous) = previous else {
        return Ok(());
    };
    Err(anyhow::Error::new(
        Coded::new(
            Code::ConfigInvalid,
            format!(
                "{section}.{name} declared in both {} and {}",
                previous.display(),
                path.display()
            ),
        )
        .with(kind, name),
    ))
}

/// Checks that a bundle's `path` or `into` stays below the directory it is joined to.
fn validate_bundle_relative_path(bundle_name: &str, field: &str, raw: &str) -> anyhow::Result<()> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return Err(anyhow::Error::new(
            Coded::new(
                Code::ConfigInvalid,
                format!("bundles.{bundle_name}.{field} must be a non-empty relative path"),
            )
            .with("bundle", bundle_name),
        ));
    }
    let normalized = trimmed.replace('\\', "/");
    for comp in Path::new(&normalized).components() {
        match comp {
            std::path::Component::ParentDir
            | std::path::Component::RootDir
            | std::path::Component::Prefix(_) => {
                return Err(anyhow::Error::new(
                    Coded::new(
                        Code::ConfigInvalid,
                        format!(
                            "bundles.{bundle_name}.{field} '{raw}' must not leave its parent directory"
                        ),
                    )
                    .with("bundle", bundle_name),
                ));
            }
            std::path::Component::Normal(_) | std::path::Component::CurDir => {}
        }
    }
    Ok(())
}

fn validate_bundle_selection(
    bundle_name: &str,
    field: &str,
    items: &[String],
    exclude_field: &str,
    excluded: &[String],
) -> anyhow::Result<()> {
    let has_star = items.iter().any(|s| s == "*");
    if has_star && items.len() > 1 {
        return Err(anyhow::Error::new(
            Coded::new(
                Code::ConfigInvalid,
                format!(
                    "bundles.{bundle_name}.{field}: \"*\" cannot be combined with explicit item names"
                ),
            )
            .with("bundle", bundle_name),
        ));
    }
    if !excluded.is_empty() && !has_star {
        return Err(anyhow::Error::new(
            Coded::new(
                Code::ConfigInvalid,
                format!("bundles.{bundle_name}.{exclude_field}: only valid when {field} = [\"*\"]"),
            )
            .with("bundle", bundle_name),
        ));
    }
    Ok(())
}

fn validate_pass_env_and_env(
    ctx: &str,
    pass_env: &[String],
    env: &BTreeMap<String, EnvValue>,
) -> anyhow::Result<()> {
    for var in pass_env {
        if var.trim().is_empty() {
            return Err(anyhow::Error::new(Coded::new(
                Code::ConfigInvalid,
                format!("{ctx}.pass_env must not contain empty variable names"),
            )));
        }
        if let Some(existing) = env.get(var) {
            let matches_same =
                matches!(existing, EnvValue::FromEnv { from_env } if from_env == var);
            if !matches_same {
                return Err(anyhow::Error::new(Coded::new(
                    Code::ConfigInvalid,
                    format!(
                        "{ctx}: '{var}' appears in both pass_env and env with a different value"
                    ),
                )));
            }
        }
    }
    Ok(())
}

fn validate_mcp_server(
    name: &str,
    server: &McpServerConfig,
    declared_targets: &BTreeSet<String>,
) -> anyhow::Result<()> {
    let transport = match server.transport {
        Some(t) => t,
        None => {
            if server.url.is_some() && server.command.is_none() {
                McpTransport::StreamableHttp
            } else {
                McpTransport::Stdio
            }
        }
    };

    match transport {
        McpTransport::Stdio => {
            if server
                .command
                .as_deref()
                .is_none_or(|c| c.trim().is_empty())
            {
                return Err(anyhow::Error::new(
                    Coded::new(
                        Code::ConfigInvalid,
                        format!("mcp.{name}: stdio server requires a non-empty command"),
                    )
                    .with("server", name),
                ));
            }
            if server.url.is_some() {
                return Err(anyhow::Error::new(
                    Coded::new(
                        Code::ConfigInvalid,
                        format!("mcp.{name}: stdio server cannot set url"),
                    )
                    .with("server", name),
                ));
            }
        }
        McpTransport::StreamableHttp => {
            if server.url.as_deref().is_none_or(|u| u.trim().is_empty()) {
                return Err(anyhow::Error::new(
                    Coded::new(
                        Code::ConfigInvalid,
                        format!("mcp.{name}: streamable-http server requires a non-empty url"),
                    )
                    .with("server", name),
                ));
            }
            if server.command.is_some() {
                return Err(anyhow::Error::new(
                    Coded::new(
                        Code::ConfigInvalid,
                        format!("mcp.{name}: streamable-http server cannot set command"),
                    )
                    .with("server", name),
                ));
            }
        }
    }

    // Fields of the other transport would never reach a harness.
    let (transport_name, misplaced) = match transport {
        McpTransport::Stdio => (
            "stdio",
            vec![
                ("headers", !server.headers.is_empty()),
                ("bearer_token_env", server.bearer_token_env.is_some()),
            ],
        ),
        McpTransport::StreamableHttp => (
            "streamable-http",
            vec![
                ("args", !server.args.is_empty()),
                ("env", !server.env.is_empty()),
                ("pass_env", !server.pass_env.is_empty()),
            ],
        ),
    };
    if let Some((field, _)) = misplaced.into_iter().find(|(_, set)| *set) {
        return Err(anyhow::Error::new(
            Coded::new(
                Code::ConfigInvalid,
                format!("mcp.{name}: {transport_name} server cannot set {field}"),
            )
            .with("server", name),
        ));
    }

    validate_pass_env_and_env(&format!("mcp.{name}"), &server.pass_env, &server.env)?;

    validate_target_filters(
        &format!("mcp.{name}"),
        server.targets.as_deref(),
        &server.exclude_targets,
        declared_targets,
    )?;

    Ok(())
}

fn validate_target_filters(
    context: &str,
    targets: Option<&[String]>,
    exclude_targets: &[String],
    declared_targets: &BTreeSet<String>,
) -> anyhow::Result<()> {
    if targets.is_some() && !exclude_targets.is_empty() {
        return Err(anyhow::Error::new(Coded::new(
            Code::ConfigInvalid,
            format!("{context}: specify either `targets` or `exclude_targets`, not both"),
        )));
    }
    if let Some(list) = targets {
        for target in list {
            validate_target_reference(context, target, declared_targets)?;
        }
    }
    for target in exclude_targets {
        validate_target_reference(context, target, declared_targets)?;
    }
    Ok(())
}

fn validate_target_reference(
    context: &str,
    target: &str,
    declared_targets: &BTreeSet<String>,
) -> anyhow::Result<()> {
    if declared_targets.contains(target) {
        return Ok(());
    }
    if let Some(canonical) = harnesses::canonical_name(target)
        && declared_targets.contains(canonical)
    {
        return Ok(());
    }
    Err(anyhow::Error::new(
        Coded::new(
            Code::HarnessNotFound,
            format!("{context}: target '{target}' is not declared under [harnesses]"),
        )
        .with("target", target),
    ))
}

fn resolve_include_path(raw: &str, base_dir: &Path, home: &Path) -> PathBuf {
    let expanded = expand_home(raw, home);
    if expanded.is_absolute() {
        lexical_clean(&expanded)
    } else {
        lexical_clean(&base_dir.join(expanded))
    }
}

/// Expands a scope path pattern supporting `*` wildcards in path segments.
fn expand_scope_glob(pattern: &str, base_dir: &Path, home: &Path) -> Vec<PathBuf> {
    let resolved = resolve_include_path(pattern, base_dir, home);
    let raw_str = resolved.to_string_lossy();
    if !raw_str.contains('*') {
        return if resolved.is_file() {
            vec![resolved]
        } else {
            Vec::new()
        };
    }

    let components: Vec<std::path::Component<'_>> = resolved.components().collect();
    let mut current = vec![PathBuf::new()];
    for comp in components {
        match comp {
            std::path::Component::Prefix(p) => {
                for base in &mut current {
                    base.push(p.as_os_str());
                }
            }
            std::path::Component::RootDir => {
                for base in &mut current {
                    base.push(std::path::MAIN_SEPARATOR_STR);
                }
            }
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                for base in &mut current {
                    base.push("..");
                }
            }
            std::path::Component::Normal(seg) => {
                let seg_str = seg.to_string_lossy();
                if seg_str.contains('*') {
                    let mut next = Vec::new();
                    for base in &current {
                        let Ok(entries) = fs::read_dir(base) else {
                            continue;
                        };
                        let mut matches = Vec::new();
                        for entry in entries.flatten() {
                            let name = entry.file_name();
                            if wildcard_match(&seg_str, &name.to_string_lossy()) {
                                matches.push(entry.path());
                            }
                        }
                        matches.sort();
                        next.extend(matches);
                    }
                    current = next;
                } else {
                    for base in &mut current {
                        base.push(seg);
                    }
                }
            }
        }
    }
    current.into_iter().filter(|p| p.is_file()).collect()
}

fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0, 0);
    let (mut star_idx, mut match_idx) = (None, 0);
    while ti < t.len() {
        if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(s) = star_idx {
            pi = s + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_v02_config_with_harness_registry_flat_mcp_pass_env_and_bundles() {
        let cfg = Config::parse(
            r#"#:schema https://raw.githubusercontent.com/garysassano/harsync/v0.2.0/schema/config.schema.json

[skills]
source = "~/.agents/skills"
follow_source_links = true

[instructions]
source = "~/.agents/AGENTS.md"

[harnesses]
claude = true
codex = true
opencode = true
antigravity = { skills = true }
kiro = true
pi = true
omp = { instructions = false }
claude-work = { agent = "claude", config_dir = "~/.claude-work", skills = false, instructions = false }

[mcp.docs]
command = "npx"
args = ["-y", "@example/docs-mcp@1.0.0"]
pass_env = ["DOCS_API_KEY"]

[mcp.remote]
url = "https://mcp.example.com/v1"
bearer_token_env = "REMOTE_TOKEN"
exclude_targets = ["pi"]

[bundles.team-pack]
source = "owner/repo"
rev = "v1.0.0"
skills = ["*"]
exclude_skills = ["experimental"]
mcp = ["pack-srv"]

[bundles.team-pack.overrides.pack-srv]
exclude_targets = ["claude-work"]
pass_env = ["PACK_TOKEN"]
"#,
        )
        .unwrap();

        assert_eq!(cfg.enabled_harnesses().len(), 8);
        assert_eq!(
            cfg.mcp["docs"].effective_env().get("DOCS_API_KEY"),
            Some(&EnvValue::FromEnv {
                from_env: "DOCS_API_KEY".into()
            })
        );
        let remote_targets = cfg.effective_mcp_targets(
            cfg.mcp["remote"].targets.as_deref(),
            &cfg.mcp["remote"].exclude_targets,
        );
        assert!(!remote_targets.contains(&"pi".to_string()));
        assert!(remote_targets.contains(&"claude-work".to_string()));
        assert!(cfg.bundles["team-pack"].selects_skill("alpha"));
        assert!(!cfg.bundles["team-pack"].selects_skill("experimental"));
    }

    #[test]
    fn harness_visitor_preserves_deny_unknown_fields_error_message() {
        let err = Config::parse(
            r#"
[harnesses]
antigravity = { skils = true }
"#,
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("unknown field `skils`"),
            "expected exact unknown-field diagnostic, got: {msg}"
        );
    }

    #[test]
    fn layers_override_entries_and_scopes_enforce_isolation_and_no_collisions() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let cfg_dir = home.join(".config/harsync");
        let acme_dir = home.join("git-acme");
        fs::create_dir_all(&cfg_dir).unwrap();
        fs::create_dir_all(&acme_dir).unwrap();

        let root_path = cfg_dir.join("config.toml");
        fs::write(
            &root_path,
            r#"
[include]
layers = ["local.toml", "missing-layer.toml"]
scopes = ["~/git-*/harsync.toml"]

[skills]
source = "~/.agents/skills"

[harnesses]
claude = true
kiro = true

[mcp.personal-docs]
command = "npx"
args = ["-y", "@example/docs@1.0.0"]
"#,
        )
        .unwrap();

        // Layer disables kiro cleanly.
        fs::write(
            cfg_dir.join("local.toml"),
            r#"
[harnesses]
kiro = false
"#,
        )
        .unwrap();

        // Scope adds claude-acme and an untargeted client server.
        fs::write(
            acme_dir.join("harsync.toml"),
            r#"
[harnesses]
claude-acme = { agent = "claude", config_dir = "~/.claude-acme" }

[instructions]
source = "~/git-acme/AGENTS.md"

[mcp.acme-internal]
command = "fob"
args = ["exec", "acme-dev", "--", "uvx", "acme-mcp==1.0.0"]
"#,
        )
        .unwrap();

        let env = Env::isolated(home);
        let (cfg, _) = Config::load_with_includes(&root_path, &env).unwrap();

        assert!(cfg.harnesses.contains_key("claude"));
        assert!(!cfg.harnesses.contains_key("kiro"));
        assert!(cfg.harnesses.contains_key("claude-acme"));

        // Scope rule: personal-docs stays on root harnesses; acme-internal stays on acme harnesses!
        let personal_targets = cfg.effective_mcp_targets_in_scope(
            cfg.mcp_scope("personal-docs"),
            cfg.mcp["personal-docs"].targets.as_deref(),
            &cfg.mcp["personal-docs"].exclude_targets,
        );
        assert_eq!(personal_targets, vec!["claude"]);

        let acme_targets = cfg.effective_mcp_targets_in_scope(
            cfg.mcp_scope("acme-internal"),
            cfg.mcp["acme-internal"].targets.as_deref(),
            &cfg.mcp["acme-internal"].exclude_targets,
        );
        assert_eq!(acme_targets, vec!["claude-acme"]);

        // Scope collision is a hard error.
        fs::write(
            acme_dir.join("harsync.toml"),
            r#"
[harnesses]
claude = true
"#,
        )
        .unwrap();
        let err = Config::load_with_includes(&root_path, &env).unwrap_err();
        assert!(format!("{err:#}").contains("declared in both"));
    }

    #[test]
    fn rejects_invalid_bundle_selection_and_dead_override() {
        let err = Config::parse(
            r#"
[bundles.pack]
source = "owner/repo"
skills = ["a"]
exclude_skills = ["b"]
"#,
        )
        .unwrap_err();
        assert_eq!(crate::classify(&err).0, Code::ConfigInvalid);

        let err2 = Config::parse(
            r#"
[bundles.pack]
source = "owner/repo"
mcp = ["srv-a"]

[bundles.pack.overrides.srv-b]
pass_env = ["TOKEN"]
"#,
        )
        .unwrap_err();
        assert_eq!(crate::classify(&err2).0, Code::ConfigInvalid);

        // Plain skills directory bundle (`path`) validation.
        let ok_plain = Config::parse(
            r#"
[bundles.pricing]
source = "owner/repo"
path = "skills/specialized/billing"
skills = ["cost-estimator"]
"#,
        )
        .unwrap();
        assert_eq!(
            ok_plain.bundles["pricing"].path.as_deref(),
            Some("skills/specialized/billing")
        );

        for bad in [
            "[bundles.p]\nsource = \"o/r\"\nplugin = \"a\"\npath = \"skills\"\n",
            "[bundles.p]\nsource = \"o/r\"\npath = \"../escape\"\n",
            "[bundles.p]\nsource = \"o/r\"\npath = \"/abs/path\"\n",
            "[bundles.p]\nsource = \"o/r\"\npath = \"skills\"\nmcp = [\"srv\"]\n",
        ] {
            let err = Config::parse(bad).unwrap_err();
            assert_eq!(crate::classify(&err).0, Code::ConfigInvalid, "input: {bad}");
        }
    }

    #[test]
    fn the_published_schema_matches_the_config() {
        let schema = schemars::generate::SchemaSettings::draft07()
            .into_generator()
            .into_root_schema_for::<Config>();
        let rendered = format!(
            "{}\n",
            serde_json::to_string_pretty(&schema).expect("serialize schema")
        );
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../schema/config.schema.json");
        if std::env::var_os("HARSYNC_WRITE_SCHEMA").is_some() {
            fs::write(&path, &rendered).expect("write schema/config.schema.json");
            return;
        }
        let published = fs::read_to_string(&path)
            .expect("read schema/config.schema.json")
            .replace("\r\n", "\n");
        assert_eq!(
            published, rendered,
            "schema/config.schema.json is out of date; regenerate with HARSYNC_WRITE_SCHEMA=1 cargo test -p harsync-core --lib published_schema"
        );
    }

    #[test]
    fn bundle_directories_cannot_leave_their_parent() {
        let parse = |field: &str, value: &str| {
            Config::parse(&format!(
                "[bundles.pack]\nsource = \"o/r\"\nskills = [\"*\"]\n{field} = \"{value}\"\n"
            ))
        };
        for field in ["path", "into"] {
            assert!(parse(field, "tools/aws").is_ok());
            for bad in ["", "/etc", "..", "a/../../b"] {
                let err = parse(field, bad).unwrap_err();
                assert!(err.to_string().contains(field), "{field} {bad}: {err}");
            }
        }
    }

    #[test]
    fn fields_that_would_be_ignored_are_errors() {
        for (server, field) in [
            ("url = \"https://a.example\"\nargs = [\"x\"]", "args"),
            (
                "url = \"https://a.example\"\npass_env = [\"X\"]",
                "pass_env",
            ),
            ("url = \"https://a.example\"\nenv = { A = \"b\" }", "env"),
            ("command = \"x\"\nheaders = { A = \"b\" }", "headers"),
            (
                "command = \"x\"\nbearer_token_env = \"T\"",
                "bearer_token_env",
            ),
            (
                "command = \"x\"\nenv = { A = { from_env = \"B\", default = \"c\" } }",
                "default",
            ),
        ] {
            let err = Config::parse(&format!("[mcp.srv]\n{server}\n")).unwrap_err();
            assert!(format!("{err:#}").contains(field), "{server}: {err:#}");
        }
    }

    #[test]
    fn disabled_root_harness_can_be_declared_by_a_scope() {
        let tmp = tempfile::tempdir().unwrap();
        let env = Env::isolated(tmp.path());
        let root = tmp.path().join("config.toml");
        let scope = tmp.path().join("scope.toml");
        fs::write(
            &root,
            "[include]\nscopes = [\"scope.toml\"]\n[harnesses]\nclaude = false\n",
        )
        .unwrap();
        fs::write(&scope, "[harnesses]\nclaude = true\n").unwrap();
        let (cfg, _) = Config::load_with_includes(&root, &env).unwrap();
        assert_ne!(cfg.harness_scope("claude"), ROOT_SCOPE);

        fs::write(&scope, "[skills]\nsource = \" \"\n").unwrap();
        let err = Config::load_with_includes(&root, &env).unwrap_err();
        assert!(format!("{err:#}").contains("scope.toml: skills.source"));
    }
}
