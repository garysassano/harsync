//! Agent Plugins specification (`https://agent-plugins.org/schemas/1.x/plugin.schema.json`)
//! bundle discovery and selection. [`update_bundles`] plans and applies updates.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::{BundleConfig, EnvValue, McpServerConfig, McpTransport};
use crate::mcp::render::canonical_value_hash;
use crate::paths::{Env, canonical_or_clean};
use crate::{Code, Coded};

mod source;
mod sync;
mod tree;

use source::BundleSource;
pub use sync::{prune_removed_bundles, remove_bundle, update_bundles};
pub use tree::compute_dir_file_hashes;

/// Marketplace catalog locations searched in priority order.
const MARKETPLACE_CATALOGS: &[&str] = &[
    ".agents/plugins/marketplace.json",
    ".claude-plugin/marketplace.json",
    ".cursor-plugin/marketplace.json",
    ".omp-plugin/marketplace.json",
    ".antigravity-plugin/marketplace.json",
    ".github/plugin/marketplace.json",
    ".plugin/marketplace.json",
    "marketplace.json",
];

/// Non-portable root directories inside a plugin reported as skipped.
const SKIPPED_PLUGIN_DIRS: &[&str] = &["hooks", "commands", "agents", "rules"];

/// Discovered skill item inside an Agent Plugins package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BundleSkillItem {
    /// Skill folder name.
    pub name: String,
    /// Optional description parsed from `SKILL.md` frontmatter.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Absolute path inside the acquired source checkout.
    #[serde(skip)]
    pub source_dir: PathBuf,
}

/// Discovered portable MCP server inside a plugin's root `mcp.json`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BundleMcpItem {
    /// MCP server name.
    pub name: String,
    /// Portable server configuration (targets filled in from bundle config).
    #[serde(skip)]
    pub server: McpServerConfig,
}

/// Non-portable or invalid component recorded during plugin inspection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SkippedItem {
    /// Component kind (`skill`, `mcp`, `extension`, `hooks`, etc.).
    pub kind: String,
    /// Component name.
    pub name: String,
    /// Reason it was skipped.
    pub reason: String,
}

/// Metadata and portable contents of one discovered Agent Plugins package.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PluginInfo {
    /// Plugin name from `plugin.json` (or catalog fallback when problematic).
    pub name: String,
    /// Plugin version from `plugin.json`.
    #[serde(default)]
    pub version: String,
    /// Relative path inside the acquired repository (`"."` for repo root).
    pub path: String,
    /// Discovered portable skills.
    pub skills: Vec<BundleSkillItem>,
    /// Discovered portable MCP servers from root `mcp.json`.
    pub mcps: Vec<BundleMcpItem>,
    /// Non-portable components or rejected items.
    pub skipped: Vec<SkippedItem>,
    /// Non-empty when the plugin failed Agent Plugins spec validation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}

/// Result of discovering plugins in a source repository or directory.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BundleDiscovery {
    /// Source string as supplied.
    pub source: String,
    /// Resolved Git HEAD commit SHA (empty for non-git local directories).
    pub commit: String,
    /// Discovered plugins.
    pub plugins: Vec<PluginInfo>,
    /// Non-fatal warnings encountered during discovery.
    pub warnings: Vec<String>,
}

/// Planned or applied status for a single skill or MCP item inside a bundle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BundleItemAction {
    /// Newly installed item.
    Install,
    /// Updated existing owned item.
    Update,
    /// Removed deselected or upstream-deleted item.
    Remove,
    /// Already equal to desired state.
    UpToDate,
    /// Locally hand-edited item protected from overwrite/removal (unless `--force`).
    Modified,
}

/// Summary of one bundle item change (never carries raw MCP server values).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BundleItemReport {
    /// Item kind (`skill` or `mcp`).
    pub kind: &'static str,
    /// Skill relative path or MCP server name.
    pub name: String,
    /// Action taken or planned.
    pub action: BundleItemAction,
    /// Optional detail (for MCP updates: changed field names only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Result of checking or updating a single configured bundle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BundleCheckReport {
    /// Bundle name in `config.toml`.
    pub name: String,
    /// Resolved upstream commit SHA.
    pub commit: String,
    /// Plugin version.
    pub version: String,
    /// True when the fast path skipped fetching because commit, drift, and
    /// selection fingerprint were all unchanged.
    pub skipped_fetch: bool,
    /// Per-item planned/applied actions.
    pub items: Vec<BundleItemReport>,
    /// Upstream skills added since last check (for `include`-mode bundles).
    pub new_skills: Vec<String>,
    /// Upstream MCP servers added since last check (for `include`-mode bundles).
    pub new_mcps: Vec<String>,
}

/// Acquires a bundle source (local dir, `owner/repo`, HTTPS Git URL, or GitHub
/// `/tree/<ref>/<subdir>`) and discovers Agent Plugins packages inside it.
///
/// Never walks or hashes files outside root `plugin.json`, marketplace catalogs,
/// or individual plugin directories.
pub fn discover_source(
    source: &str,
    git_ref: Option<&str>,
    env: &Env,
) -> anyhow::Result<BundleDiscovery> {
    let acquired = BundleSource::parse(source, git_ref, env)?.acquire()?;
    let (plugins, warnings) = discover_plugins(&acquired.scan_root)?;
    Ok(BundleDiscovery {
        source: source.to_string(),
        commit: acquired.commit,
        plugins,
        warnings,
    })
}

/// Computes the deterministic SHA-256 fingerprint of every selection input on
/// `bundle` (`source`, `plugin`, `path`, `rev`, `into`, `skills`, `exclude_skills`,
/// `mcp`, `exclude_mcp`, `targets`, `exclude_targets`, `overrides`).
pub fn selection_fingerprint(bundle: &BundleConfig) -> String {
    let payload = json!({
        "source": bundle.source,
        "plugin": bundle.plugin,
        "path": bundle.path,
        "rev": bundle.rev,
        "into": bundle.into,
        "skills": bundle.skills,
        "exclude_skills": bundle.exclude_skills,
        "mcp": bundle.mcp,
        "exclude_mcp": bundle.exclude_mcp,
        "targets": bundle.targets,
        "exclude_targets": bundle.exclude_targets,
        "overrides": bundle.overrides,
    });
    canonical_value_hash(&payload)
}

/// Computes the canonical SHA-256 hash of a portable [`McpServerConfig`].
pub fn hash_mcp_server(server: &McpServerConfig) -> String {
    let val = serde_json::to_value(server).unwrap_or(Value::Null);
    canonical_value_hash(&val)
}

/// Describes which top-level fields changed between two [`McpServerConfig`]
/// structs without printing any command, args, URL, env, or header values.
pub fn describe_mcp_config_diff(old: &McpServerConfig, new: &McpServerConfig) -> String {
    let old_val = serde_json::to_value(old).unwrap_or(Value::Null);
    let new_val = serde_json::to_value(new).unwrap_or(Value::Null);
    let (Some(o_map), Some(n_map)) = (old_val.as_object(), new_val.as_object()) else {
        return "configuration updated".to_string();
    };

    let mut keys = BTreeSet::new();
    keys.extend(o_map.keys().cloned());
    keys.extend(n_map.keys().cloned());

    let mut changed = Vec::new();
    for k in keys {
        if o_map.get(&k) != n_map.get(&k) {
            changed.push(k);
        }
    }

    if changed.is_empty() {
        "configuration updated".to_string()
    } else {
        format!("changed: {}", changed.join(", "))
    }
}

fn select_bundle_skills(
    bundle_name: &str,
    bundle: &BundleConfig,
    plugin: &PluginInfo,
) -> anyhow::Result<Vec<BundleSkillItem>> {
    if bundle.skills.is_empty() {
        return Ok(Vec::new());
    }
    if bundle.selects_all_skills() {
        let ex: BTreeSet<&str> = bundle.exclude_skills.iter().map(String::as_str).collect();
        return Ok(plugin
            .skills
            .iter()
            .filter(|s| !ex.contains(s.name.as_str()))
            .cloned()
            .collect());
    }
    let mut out = Vec::new();
    for name in &bundle.skills {
        if let Some(item) = plugin.skills.iter().find(|s| &s.name == name) {
            out.push(item.clone());
        } else if let Some(skipped) = plugin
            .skipped
            .iter()
            .find(|s| s.kind == "skill" && &s.name == name)
        {
            return Err(anyhow::Error::new(Coded::new(
                Code::ConfigInvalid,
                format!(
                    "bundles.{bundle_name}.skills: skill '{name}' is not portable: {}",
                    skipped.reason
                ),
            )));
        } else {
            return Err(anyhow::Error::new(Coded::new(
                Code::ConfigInvalid,
                format!(
                    "bundles.{bundle_name}.skills: skill '{name}' not found in plugin '{}'",
                    plugin.name
                ),
            )));
        }
    }
    Ok(out)
}

fn select_bundle_mcps(
    bundle_name: &str,
    bundle: &BundleConfig,
    plugin: &PluginInfo,
) -> anyhow::Result<Vec<BundleMcpItem>> {
    if bundle.mcp.is_empty() {
        return Ok(Vec::new());
    }
    if bundle.selects_all_mcp() {
        let ex: BTreeSet<&str> = bundle.exclude_mcp.iter().map(String::as_str).collect();
        return Ok(plugin
            .mcps
            .iter()
            .filter(|m| !ex.contains(m.name.as_str()))
            .cloned()
            .collect());
    }
    let mut out = Vec::new();
    for name in &bundle.mcp {
        if let Some(item) = plugin.mcps.iter().find(|m| &m.name == name) {
            out.push(item.clone());
        } else if let Some(skipped) = plugin
            .skipped
            .iter()
            .find(|s| s.kind == "mcp" && &s.name == name)
        {
            return Err(anyhow::Error::new(Coded::new(
                Code::ConfigInvalid,
                format!(
                    "bundles.{bundle_name}.mcp: MCP server '{name}' is not portable: {}",
                    skipped.reason
                ),
            )));
        } else {
            return Err(anyhow::Error::new(Coded::new(
                Code::ConfigInvalid,
                format!(
                    "bundles.{bundle_name}.mcp: MCP server '{name}' not found in plugin '{}'",
                    plugin.name
                ),
            )));
        }
    }
    Ok(out)
}

// --- Agent Plugins spec discovery ---

#[derive(Deserialize)]
struct PluginManifest {
    #[serde(rename = "$schema")]
    schema: Option<String>,
    name: Option<String>,
    #[serde(default)]
    version: String,
    #[serde(default)]
    extensions: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
struct MarketplaceCatalog {
    #[serde(default)]
    plugins: Vec<MarketplaceEntry>,
}

#[derive(Deserialize)]
struct MarketplaceEntry {
    name: Option<String>,
    source: Option<Value>,
}

fn discover_plugins(root: &Path) -> anyhow::Result<(Vec<PluginInfo>, Vec<String>)> {
    let mut warnings = Vec::new();
    let mut by_name: BTreeMap<String, PluginInfo> = BTreeMap::new();

    // 1. Root plugin.json.
    let root_manifest = root.join("plugin.json");
    if root_manifest.exists() {
        let info = inspect_plugin_dir(root, root, ".")?;
        if info.problem.is_none() {
            return Ok((vec![info], warnings));
        }
        if let Some(p) = info.problem {
            warnings.push(format!("root plugin.json skipped: {p}"));
        }
    }

    // 2. Marketplace catalogs in priority order.
    for rel_catalog in MARKETPLACE_CATALOGS {
        let catalog_path = root.join(rel_catalog);
        let Ok(lmeta) = fs::symlink_metadata(&catalog_path) else {
            continue;
        };
        if !lmeta.file_type().is_file() {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&catalog_path) else {
            continue;
        };
        let Ok(catalog) = serde_json::from_str::<MarketplaceCatalog>(&raw) else {
            continue;
        };

        for entry in catalog.plugins {
            let fallback_name = entry.name.clone().unwrap_or_default();
            let Some(source_val) = entry.source.as_ref() else {
                continue;
            };
            match parse_catalog_source_path(source_val) {
                CatalogSource::Relative(rel_path) => {
                    let plugin_dir = root.join(&rel_path);
                    if ensure_inside_root(root, &plugin_dir).is_err() {
                        continue;
                    }
                    let mut info = inspect_plugin_dir(root, &plugin_dir, &rel_path)?;
                    if info.name.is_empty() {
                        info.name = fallback_name;
                    }
                    if !info.name.is_empty() {
                        insert_plugin_dedup(&mut by_name, info);
                    }
                }
                CatalogSource::External => {
                    if !fallback_name.is_empty() {
                        insert_plugin_dedup(
                            &mut by_name,
                            PluginInfo {
                                name: fallback_name,
                                version: String::new(),
                                path: String::new(),
                                skills: Vec::new(),
                                mcps: Vec::new(),
                                skipped: Vec::new(),
                                problem: Some(
                                    "uses an external source; pass its Git repository directly"
                                        .into(),
                                ),
                            },
                        );
                    }
                }
                CatalogSource::Invalid => {}
            }
        }
    }

    // 3. Fallback scan: plugins/*/plugin.json.
    let plugins_dir = root.join("plugins");
    if plugins_dir.is_dir()
        && let Ok(entries) = fs::read_dir(&plugins_dir)
    {
        let mut dirs: Vec<_> = entries.filter_map(Result::ok).collect();
        dirs.sort_by_key(|e| e.file_name());
        for entry in dirs {
            let sub = entry.path();
            let manifest = sub.join("plugin.json");
            if fs::symlink_metadata(&manifest).is_ok_and(|m| m.file_type().is_file()) {
                let rel = format!("plugins/{}", entry.file_name().to_string_lossy());
                if ensure_inside_root(root, &sub).is_ok() {
                    let info = inspect_plugin_dir(root, &sub, &rel)?;
                    if !info.name.is_empty() {
                        insert_plugin_dedup(&mut by_name, info);
                    }
                }
            }
        }
    }

    if by_name.is_empty() {
        return Err(anyhow::Error::new(Coded::new(
            Code::ConfigInvalid,
            "no Agent Plugins packages found in source",
        )));
    }

    Ok((by_name.into_values().collect(), warnings))
}

fn insert_plugin_dedup(map: &mut BTreeMap<String, PluginInfo>, candidate: PluginInfo) {
    match map.get(&candidate.name) {
        Some(existing) if existing.problem.is_none() => {}
        _ => {
            map.insert(candidate.name.clone(), candidate);
        }
    }
}

enum CatalogSource {
    Relative(String),
    External,
    Invalid,
}

fn parse_catalog_source_path(val: &Value) -> CatalogSource {
    if let Some(s) = val.as_str() {
        if s.starts_with("http://") || s.starts_with("https://") || s.starts_with("git@") {
            return CatalogSource::External;
        }
        return CatalogSource::Relative(s.trim_start_matches("./").to_string());
    }
    if let Some(obj) = val.as_object() {
        if obj.get("source").and_then(Value::as_str) == Some("local")
            && let Some(p) = obj.get("path").and_then(Value::as_str)
        {
            return CatalogSource::Relative(p.trim_start_matches("./").to_string());
        }
        if let Some(u) = obj.get("url").and_then(Value::as_str) {
            if let Some(rel) = u.strip_prefix("./") {
                return CatalogSource::Relative(rel.to_string());
            }
            return CatalogSource::External;
        }
    }
    CatalogSource::Invalid
}

fn inspect_plain_skills_dir(
    bundle_name: &str,
    root: &Path,
    rel_path: &str,
) -> anyhow::Result<PluginInfo> {
    let clean_rel = rel_path
        .trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .trim_end_matches('/')
        .to_string();
    let dir = if clean_rel.is_empty() || clean_rel == "." {
        root.to_path_buf()
    } else {
        root.join(&clean_rel)
    };
    if !dir.is_dir() {
        return Err(anyhow::Error::new(Coded::new(
            Code::ConfigInvalid,
            format!("bundles.{bundle_name}: skills directory '{rel_path}' not found in repository"),
        )));
    }
    ensure_inside_root(root, &dir)?;

    let mut skills = Vec::new();
    let mut skipped = Vec::new();

    // Direct single-skill directory (`path` itself contains SKILL.md).
    let direct_skill_md = dir.join("SKILL.md");
    if fs::symlink_metadata(&direct_skill_md).is_ok_and(|m| m.file_type().is_file()) {
        let sname = dir
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty())
            .ok_or_else(|| {
                Coded::new(
                    Code::ConfigInvalid,
                    format!(
                        "bundles.{bundle_name}: cannot infer skill name from path '{rel_path}'"
                    ),
                )
            })?
            .to_string();
        skills.push(BundleSkillItem {
            name: sname,
            description: parse_frontmatter_field(&direct_skill_md, "description"),
            source_dir: dir,
        });
    } else {
        let mut children: Vec<_> = fs::read_dir(&dir)
            .with_context(|| format!("reading {}", dir.display()))?
            .filter_map(Result::ok)
            .collect();
        children.sort_by_key(|e| e.file_name());
        for child in children {
            let sname = child.file_name().to_string_lossy().into_owned();
            if sname.starts_with('.') {
                continue;
            }
            let sdir = child.path();
            if ensure_inside_root(&dir, &sdir).is_err() || ensure_inside_root(root, &sdir).is_err()
            {
                skipped.push(SkippedItem {
                    kind: "skill".into(),
                    name: sname,
                    reason: "skill path escapes repository root".into(),
                });
                continue;
            }
            let skill_md = sdir.join("SKILL.md");
            if fs::symlink_metadata(&skill_md).is_ok_and(|m| m.file_type().is_file()) {
                skills.push(BundleSkillItem {
                    name: sname,
                    description: parse_frontmatter_field(&skill_md, "description"),
                    source_dir: sdir,
                });
            }
        }
    }

    Ok(PluginInfo {
        name: bundle_name.to_string(),
        version: String::new(),
        path: if clean_rel.is_empty() {
            ".".to_string()
        } else {
            clean_rel
        },
        skills,
        mcps: Vec::new(),
        skipped,
        problem: None,
    })
}

fn inspect_plugin_dir(root: &Path, dir: &Path, rel_path: &str) -> anyhow::Result<PluginInfo> {
    let manifest_path = dir.join("plugin.json");
    let lmeta = match fs::symlink_metadata(&manifest_path) {
        Ok(m) if m.file_type().is_file() => m,
        _ => {
            return Ok(PluginInfo {
                name: dir
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_string(),
                version: String::new(),
                path: rel_path.to_string(),
                skills: Vec::new(),
                mcps: Vec::new(),
                skipped: Vec::new(),
                problem: Some("no Agent Plugins root plugin.json manifest".into()),
            });
        }
    };
    let _ = lmeta;
    let raw = fs::read_to_string(&manifest_path)
        .with_context(|| format!("reading {}", manifest_path.display()))?;
    let manifest: PluginManifest = match serde_json::from_str(&raw) {
        Ok(m) => m,
        Err(err) => {
            return Ok(PluginInfo {
                name: String::new(),
                version: String::new(),
                path: rel_path.to_string(),
                skills: Vec::new(),
                mcps: Vec::new(),
                skipped: Vec::new(),
                problem: Some(format!("invalid plugin.json: {err}")),
            });
        }
    };

    let schema_ok = manifest
        .schema
        .as_deref()
        .is_some_and(is_agent_plugins_schema);
    if !schema_ok {
        return Ok(PluginInfo {
            name: manifest.name.unwrap_or_default(),
            version: manifest.version,
            path: rel_path.to_string(),
            skills: Vec::new(),
            mcps: Vec::new(),
            skipped: Vec::new(),
            problem: Some("plugin.json $schema does not match Agent Plugins 1.x spec".into()),
        });
    }

    let name = manifest.name.unwrap_or_default();
    if !is_valid_plugin_name(&name) {
        return Ok(PluginInfo {
            name,
            version: manifest.version,
            path: rel_path.to_string(),
            skills: Vec::new(),
            mcps: Vec::new(),
            skipped: Vec::new(),
            problem: Some("plugin.json has invalid name".into()),
        });
    }

    let mut skills = Vec::new();
    let mut mcps = Vec::new();
    let mut skipped = Vec::new();

    // Skills under `<plugin>/skills/<name>/SKILL.md`.
    let skills_dir = dir.join("skills");
    if skills_dir.is_dir()
        && let Ok(entries) = fs::read_dir(&skills_dir)
    {
        let mut children: Vec<_> = entries.filter_map(Result::ok).collect();
        children.sort_by_key(|e| e.file_name());
        for child in children {
            let sname = child.file_name().to_string_lossy().into_owned();
            if sname.starts_with('.') {
                continue;
            }
            let sdir = child.path();
            if ensure_inside_root(dir, &sdir).is_err() || ensure_inside_root(root, &sdir).is_err() {
                skipped.push(SkippedItem {
                    kind: "skill".into(),
                    name: sname,
                    reason: "skill path escapes plugin root".into(),
                });
                continue;
            }
            let skill_md = sdir.join("SKILL.md");
            if fs::symlink_metadata(&skill_md).is_ok_and(|m| m.file_type().is_file()) {
                skills.push(BundleSkillItem {
                    name: sname,
                    description: parse_frontmatter_field(&skill_md, "description"),
                    source_dir: sdir,
                });
            }
        }
    }

    // Root `mcp.json` ONLY (explicitly ignore vendor `.mcp.json`).
    let mcp_path = dir.join("mcp.json");
    if fs::symlink_metadata(&mcp_path).is_ok_and(|m| m.file_type().is_file()) {
        parse_plugin_mcp_json(&mcp_path, &mut mcps, &mut skipped)?;
    }

    // Record non-portable extensions and code-bearing directories.
    for ext_name in manifest.extensions.keys() {
        skipped.push(SkippedItem {
            kind: "extension".into(),
            name: ext_name.clone(),
            reason: "vendor extension is not portable".into(),
        });
    }
    for &skip_dir in SKIPPED_PLUGIN_DIRS {
        if dir.join(skip_dir).is_dir() {
            skipped.push(SkippedItem {
                kind: skip_dir.into(),
                name: skip_dir.into(),
                reason: "non-portable plugin component".into(),
            });
        }
    }

    Ok(PluginInfo {
        name,
        version: manifest.version,
        path: rel_path.to_string(),
        skills,
        mcps,
        skipped,
        problem: None,
    })
}

fn parse_plugin_mcp_json(
    path: &Path,
    out: &mut Vec<BundleMcpItem>,
    skipped: &mut Vec<SkippedItem>,
) -> anyhow::Result<()> {
    let raw = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let val: Value =
        serde_json::from_str(&raw).with_context(|| format!("parsing {}", path.display()))?;
    let Some(servers) = val.get("mcpServers").and_then(Value::as_object) else {
        return Ok(());
    };

    let mut names: Vec<&String> = servers.keys().collect();
    names.sort();

    for name in names {
        let entry = &servers[name];
        let raw_entry = serde_json::to_string(entry).unwrap_or_default();
        if raw_entry.contains("${PLUGIN_ROOT}") || raw_entry.contains("${PLUGIN_DATA}") {
            skipped.push(SkippedItem {
                kind: "mcp".into(),
                name: name.clone(),
                reason: "references non-portable ${PLUGIN_ROOT} or ${PLUGIN_DATA}".into(),
            });
            continue;
        }
        let Some(obj) = entry.as_object() else {
            skipped.push(SkippedItem {
                kind: "mcp".into(),
                name: name.clone(),
                reason: "server definition must be a JSON object".into(),
            });
            continue;
        };

        let raw_type = obj.get("type").and_then(Value::as_str);
        let transport = match raw_type {
            None | Some("stdio") if obj.contains_key("command") => McpTransport::Stdio,
            Some("http") | Some("streamable-http") if obj.contains_key("url") => {
                McpTransport::StreamableHttp
            }
            None if obj.contains_key("url") => McpTransport::StreamableHttp,
            Some("sse") => {
                skipped.push(SkippedItem {
                    kind: "mcp".into(),
                    name: name.clone(),
                    reason: "legacy sse transport is not portable".into(),
                });
                continue;
            }
            other => {
                skipped.push(SkippedItem {
                    kind: "mcp".into(),
                    name: name.clone(),
                    reason: format!("unsupported transport {other:?}"),
                });
                continue;
            }
        };

        let command = obj
            .get("command")
            .and_then(Value::as_str)
            .map(str::to_string);
        if let Some(cmd) = command.as_deref()
            && (cmd.starts_with("./") || cmd.starts_with("../"))
        {
            skipped.push(SkippedItem {
                kind: "mcp".into(),
                name: name.clone(),
                reason: "relative command path is not portable".into(),
            });
            continue;
        }

        let args: Vec<String> = obj
            .get("args")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();

        let env = parse_plugin_kv_map(obj.get("env"));
        let mut headers = parse_plugin_kv_map(obj.get("headers"));
        let mut bearer_token_env = None;

        // Promote `headers.Authorization: "Bearer ${VAR}"` -> `bearer_token_env`.
        if let Some(EnvValue::Literal(auth)) = headers.get("Authorization").cloned()
            && let Some(rest) = auth.strip_prefix("Bearer ")
            && let Some(var) = extract_plugin_env_var(rest)
        {
            bearer_token_env = Some(var);
            headers.remove("Authorization");
        }

        let url = obj.get("url").and_then(Value::as_str).map(str::to_string);

        out.push(BundleMcpItem {
            name: name.clone(),
            server: McpServerConfig {
                transport: Some(transport),
                command,
                args,
                pass_env: Vec::new(),
                env,
                url,
                headers,
                bearer_token_env,
                targets: None,
                exclude_targets: Vec::new(),
                options: BTreeMap::new(),
            },
        });
    }

    Ok(())
}

fn parse_plugin_kv_map(val: Option<&Value>) -> BTreeMap<String, EnvValue> {
    let mut map = BTreeMap::new();
    let Some(obj) = val.and_then(Value::as_object) else {
        return map;
    };
    for (k, v) in obj {
        if let Some(s) = v.as_str() {
            if let Some(var) = extract_plugin_env_var(s) {
                map.insert(k.clone(), EnvValue::FromEnv { from_env: var });
            } else {
                map.insert(k.clone(), EnvValue::Literal(s.to_string()));
            }
        }
    }
    map
}

fn extract_plugin_env_var(raw: &str) -> Option<String> {
    let inner = raw
        .strip_prefix("${env:")
        .and_then(|r| r.strip_suffix('}'))
        .or_else(|| raw.strip_prefix("${").and_then(|r| r.strip_suffix('}')))?;
    let valid = !inner.is_empty() && inner.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    valid.then(|| inner.to_string())
}

fn is_agent_plugins_schema(schema: &str) -> bool {
    schema.starts_with("https://agent-plugins.org/schemas/1.")
        && schema.ends_with("/plugin.schema.json")
}

fn is_valid_plugin_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn ensure_inside_root(root: &Path, candidate: &Path) -> anyhow::Result<()> {
    let canon_root = canonical_or_clean(root);
    let canon_cand = canonical_or_clean(candidate);
    if canon_cand == canon_root || canon_cand.starts_with(&canon_root) {
        return Ok(());
    }
    Err(anyhow::Error::new(Coded::new(
        Code::Conflict,
        format!(
            "path {} escapes root {}",
            candidate.display(),
            root.display()
        ),
    )))
}

fn parse_frontmatter_field(skill_md: &Path, key: &str) -> Option<String> {
    let content = fs::read_to_string(skill_md).ok()?;
    let mut lines = content.lines();
    if lines.next()?.trim() != "---" {
        return None;
    }
    let prefix = format!("{key}:");
    for line in lines {
        let trimmed = line.trim();
        if trimmed == "---" {
            break;
        }
        if let Some(rest) = trimmed.strip_prefix(&prefix) {
            let value = rest.trim().trim_matches('"').trim_matches('\'');
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::lockfile::LockfileSet;
    use crate::state::State;

    fn make_plugin_repo(root: &Path) {
        // Marketplace catalog pointing to starter and vendor-only.
        fs::create_dir_all(root.join(".claude-plugin")).unwrap();
        fs::write(
            root.join(".claude-plugin/marketplace.json"),
            r#"{
  "plugins": [
    {"name": "starter", "source": "./plugins/starter"},
    {"name": "vendor-only", "source": "./plugins/vendor-only"}
  ]
}"#,
        )
        .unwrap();

        // Valid Agent Plugins spec package.
        let p = root.join("plugins/starter");
        fs::create_dir_all(p.join("skills/code-review")).unwrap();
        fs::create_dir_all(p.join("skills/release-notes")).unwrap();
        fs::write(
            p.join("plugin.json"),
            r#"{
  "$schema": "https://agent-plugins.org/schemas/1.0/plugin.schema.json",
  "name": "starter",
  "version": "1.4.0"
}"#,
        )
        .unwrap();
        fs::write(
            p.join("skills/code-review/SKILL.md"),
            "---\nname: code-review\ndescription: Review\n---\n# Review\n",
        )
        .unwrap();
        fs::write(
            p.join("skills/release-notes/SKILL.md"),
            "---\nname: release-notes\ndescription: Notes\n---\n# Notes\n",
        )
        .unwrap();
        fs::write(
            p.join("mcp.json"),
            r#"{
  "mcpServers": {
    "docs": {
      "type": "stdio",
      "command": "npx",
      "args": ["-y", "@example/docs-mcp@1.0.0"]
    },
    "unportable": {
      "type": "stdio",
      "command": "${PLUGIN_ROOT}/bin/server"
    }
  }
}"#,
        )
        .unwrap();
        // Vendor .mcp.json must be ignored!
        fs::write(
            p.join(".mcp.json"),
            r#"{"mcpServers": {"vendor-only-mcp": {"command": "nope"}}}"#,
        )
        .unwrap();

        // Vendor-only plugin without root plugin.json.
        let v = root.join("plugins/vendor-only/.claude-plugin");
        fs::create_dir_all(&v).unwrap();
        fs::write(v.join("plugin.json"), r#"{"name": "vendor-only"}"#).unwrap();
    }

    #[test]
    fn discover_agent_plugins_spec_only_and_ignores_content_outside_plugins() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        make_plugin_repo(&repo);

        // Unrelated symlink escaping repo root must NOT fail discovery.
        #[cfg(unix)]
        {
            let outside = tmp.path().join("outside-docs");
            fs::create_dir_all(&outside).unwrap();
            std::os::unix::fs::symlink(&outside, repo.join("docs-link")).unwrap();
        }

        let disc =
            discover_source(repo.to_str().unwrap(), None, &Env::isolated(tmp.path())).unwrap();
        let starter = disc.plugins.iter().find(|p| p.name == "starter").unwrap();
        assert!(starter.problem.is_none());
        assert_eq!(starter.skills.len(), 2);
        assert_eq!(starter.mcps.len(), 1);
        assert_eq!(starter.mcps[0].name, "docs");
        assert!(
            starter
                .skipped
                .iter()
                .any(|s| s.kind == "mcp" && s.name == "unportable")
        );

        let vendor = disc
            .plugins
            .iter()
            .find(|p| p.name == "vendor-only")
            .unwrap();
        assert!(vendor.problem.is_some());
    }

    #[test]
    fn bundle_locks_mcp_definitions_without_mutating_config_and_rejects_user_collision() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join(".agents/skills")).unwrap();
        make_plugin_repo(&repo);

        let repo_str = repo.to_string_lossy().replace('\\', "/");
        let cfg = Config::parse(&format!(
            r#"
[skills]
source = "~/.agents/skills"

[harnesses]
claude = true
pi = true

[bundles.starter]
source = "{repo_str}"
plugin = "starter"
skills = ["code-review"]
mcp = ["docs"]
targets = ["claude"]
"#
        ))
        .unwrap();
        let env = Env::isolated(&home);
        let mut locks = LockfileSet::default();
        let mut state = State::default();

        // First unpack installs code-review and locks docs into LockfileSet (never touching cfg.mcp).
        let r1 = update_bundles(&[], &cfg, &mut locks, &mut state, &env, false, false).unwrap();
        assert!(
            r1[0]
                .items
                .iter()
                .all(|i| i.action == BundleItemAction::Install)
        );
        assert!(cfg.mcp.is_empty());
        assert!(
            locks
                .get_bundle(&cfg, "starter")
                .unwrap()
                .mcp
                .contains_key("docs")
        );

        // Second run sees both items UpToDate.
        let r2 = update_bundles(&[], &cfg, &mut locks, &mut state, &env, false, false).unwrap();
        assert!(
            r2[0]
                .items
                .iter()
                .all(|i| i.action == BundleItemAction::UpToDate)
        );

        // User declaring [mcp.docs] collides cleanly with bundle MCP.
        let mut colliding = cfg.clone();
        colliding.mcp.insert(
            "docs".into(),
            McpServerConfig {
                command: Some("npx".into()),
                ..Default::default()
            },
        );
        let err =
            update_bundles(&[], &colliding, &mut locks, &mut state, &env, true, false).unwrap_err();
        assert_eq!(crate::classify(&err).0, Code::ConfigInvalid);
    }

    #[test]
    fn wildcard_skills_auto_installs_new_upstream_skills_and_rejects_unportable_mcp() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join(".agents/skills")).unwrap();
        make_plugin_repo(&repo);

        let repo_str = repo.to_string_lossy().replace('\\', "/");
        let cfg = Config::parse(&format!(
            r#"
[skills]
source = "~/.agents/skills"

[harnesses]
claude = true

[bundles.starter]
source = "{repo_str}"
plugin = "starter"
skills = ["*"]
"#
        ))
        .unwrap();
        let env = Env::isolated(&home);
        let mut locks = LockfileSet::default();
        let mut state = State::default();

        update_bundles(&[], &cfg, &mut locks, &mut state, &env, false, false).unwrap();
        assert!(home.join(".agents/skills/code-review/SKILL.md").is_file());
        assert!(home.join(".agents/skills/release-notes/SKILL.md").is_file());

        // Upstream adds a 3rd skill -> skills = ["*"] auto-installs it!
        fs::create_dir_all(repo.join("plugins/starter/skills/changelog")).unwrap();
        fs::write(
            repo.join("plugins/starter/skills/changelog/SKILL.md"),
            "---\nname: changelog\n---\n",
        )
        .unwrap();
        update_bundles(&[], &cfg, &mut locks, &mut state, &env, false, false).unwrap();
        assert!(home.join(".agents/skills/changelog/SKILL.md").is_file());

        // Explicitly including unportable `${PLUGIN_ROOT}` MCP server fails cleanly.
        let mut bad = cfg.clone();
        let bad_bundle = bad.bundles.get_mut("starter").unwrap();
        bad_bundle.mcp = vec!["unportable".into()];
        bad_bundle.targets = Some(vec!["claude".into()]);
        assert!(update_bundles(&[], &bad, &mut locks, &mut state, &env, true, false).is_err());
    }

    #[test]
    fn plain_skills_directory_bundle_unpacks_locks_and_removes_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("skills-repo");
        fs::create_dir_all(repo.join("skills/specialized/cost-estimator")).unwrap();
        fs::write(
            repo.join("skills/specialized/cost-estimator/SKILL.md"),
            "---\nname: cost-estimator\ndescription: Estimate cloud costs\n---\n",
        )
        .unwrap();
        fs::create_dir_all(repo.join("skills/specialized/other-skill")).unwrap();
        fs::write(
            repo.join("skills/specialized/other-skill/SKILL.md"),
            "---\nname: other-skill\ndescription: Other\n---\n",
        )
        .unwrap();

        let cfg_path = home.join(".config/harsync/config.toml");
        fs::create_dir_all(cfg_path.parent().unwrap()).unwrap();
        fs::write(
            &cfg_path,
            format!(
                r#"
[skills]
source = "~/.agents/skills"

[harnesses]
claude = true

[bundles.pricing]
source = {:?}
path = "skills/specialized"
skills = ["cost-estimator"]
"#,
                repo.display().to_string()
            ),
        )
        .unwrap();

        let env = Env::isolated(&home);
        let (cfg, _) = Config::load(&cfg_path).unwrap();
        let mut locks = LockfileSet::load_for_config(&cfg).unwrap();
        let mut state = State::default();

        let report = update_bundles(&[], &cfg, &mut locks, &mut state, &env, false, false).unwrap();
        assert_eq!(report[0].items.len(), 1);
        assert_eq!(report[0].items[0].name, "cost-estimator");
        assert!(
            home.join(".agents/skills/cost-estimator/SKILL.md")
                .is_file()
        );
        assert!(!home.join(".agents/skills/other-skill").exists());

        let locked = locks.get_bundle(&cfg, "pricing").unwrap();
        assert!(locked.plugin.is_empty());
        assert_eq!(locked.path.as_deref(), Some("skills/specialized"));
        assert!(
            locked.skills["cost-estimator"]["SKILL.md"].starts_with("sha256:"),
            "expected sha256: prefix in lockfile"
        );

        // Save lockfile and verify round-trip omits empty plugin/version keys.
        locks.save_all().unwrap();
        let lock_raw = fs::read_to_string(home.join(".config/harsync/harsync.lock")).unwrap();
        assert!(lock_raw.contains("path = \"skills/specialized\""));
        assert!(!lock_raw.contains("plugin ="));

        let removed = remove_bundle("pricing", &cfg, &mut locks, &mut state, &env, false).unwrap();
        assert_eq!(removed.len(), 1);
        assert!(!home.join(".agents/skills/cost-estimator").exists());
    }

    /// A home with a local `pack` bundle of one skill, `alpha`.
    fn pack_home(extra: &str) -> (tempfile::TempDir, Config, Env) {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_path_buf();
        fs::create_dir_all(home.join("skills")).unwrap();
        fs::create_dir_all(home.join("pack/alpha")).unwrap();
        fs::write(home.join("pack/alpha/SKILL.md"), "v1").unwrap();
        let cfg = Config::parse(&format!(
            "[skills]\nsource = \"~/skills\"\n[bundles.pack]\nsource = \"~/pack\"\npath = \".\"\nskills = [\"*\"]\n{extra}"
        ))
        .unwrap();
        let env = Env::isolated(&home);
        (tmp, cfg, env)
    }

    #[test]
    fn a_skill_the_bundle_did_not_install_blocks_the_update() {
        let (tmp, cfg, env) = pack_home("");
        let mine = tmp.path().join("skills/alpha");
        fs::create_dir_all(&mine).unwrap();
        fs::write(mine.join("SKILL.md"), "my own").unwrap();
        // A second skill proves nothing is written before the conflict is found.
        fs::create_dir_all(tmp.path().join("pack/aaa")).unwrap();
        fs::write(tmp.path().join("pack/aaa/SKILL.md"), "v1").unwrap();
        let (mut locks, mut state) = (LockfileSet::default(), State::default());

        let err =
            update_bundles(&[], &cfg, &mut locks, &mut state, &env, false, false).unwrap_err();
        assert_eq!(crate::classify(&err).0, Code::Conflict);
        assert_eq!(fs::read_to_string(mine.join("SKILL.md")).unwrap(), "my own");
        assert!(!tmp.path().join("skills/aaa").exists());
        assert!(state.bundles.is_empty());

        update_bundles(&[], &cfg, &mut locks, &mut state, &env, false, true).unwrap();
        assert_eq!(fs::read_to_string(mine.join("SKILL.md")).unwrap(), "v1");
    }

    #[test]
    fn the_lockfile_vouches_for_skills_when_state_is_missing() {
        let (tmp, cfg, env) = pack_home("");
        let skill = tmp.path().join("skills/alpha/SKILL.md");
        let (mut locks, mut state) = (LockfileSet::default(), State::default());
        update_bundles(&[], &cfg, &mut locks, &mut state, &env, false, false).unwrap();

        // Upstream moved on: an untouched skill updates, an edited one is kept.
        fs::write(tmp.path().join("pack/alpha/SKILL.md"), "v2").unwrap();
        for (content, action, after) in [
            ("v1", BundleItemAction::Update, "v2"),
            ("edited", BundleItemAction::Modified, "edited"),
        ] {
            fs::write(&skill, content).unwrap();
            let report = update_bundles(
                &[],
                &cfg,
                &mut locks.clone(),
                &mut State::default(),
                &env,
                false,
                false,
            )
            .unwrap();
            assert_eq!(report[0].items[0].action, action);
            assert_eq!(fs::read_to_string(&skill).unwrap(), after);
        }
    }

    #[test]
    fn bundles_cannot_share_a_destination_or_install_onto_their_source() {
        let (_tmp, cfg, env) =
            pack_home("[bundles.twin]\nsource = \"~/pack\"\npath = \".\"\nskills = [\"alpha\"]\n");
        let (mut locks, mut state) = (LockfileSet::default(), State::default());
        let err =
            update_bundles(&[], &cfg, &mut locks, &mut state, &env, false, false).unwrap_err();
        assert!(err.to_string().contains("both install"), "{err}");
        // Updating them one at a time does not get around it.
        update_bundles(
            &["pack".into()],
            &cfg,
            &mut locks,
            &mut state,
            &env,
            false,
            false,
        )
        .unwrap();
        let twin = ["twin".to_string()];
        assert!(update_bundles(&twin, &cfg, &mut locks, &mut state, &env, false, false).is_err());

        let (tmp, mut own, env) = pack_home("");
        own.skills.as_mut().unwrap().source = "~/pack".into();
        let (mut locks, mut state) = (LockfileSet::default(), State::default());
        assert!(update_bundles(&[], &own, &mut locks, &mut state, &env, false, true).is_err());
        assert!(tmp.path().join("pack/alpha/SKILL.md").is_file());
        assert!(state.bundles.is_empty());
    }
}
