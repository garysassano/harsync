//! Portable MCP server rendering, format-preserving JSONC/TOML/YAML editors,
//! canonical ownership hashing, and secret redaction.

pub mod apply;
pub mod backups;
pub mod format_jsonc;
pub mod format_toml;
pub mod format_yaml;
pub mod live;
pub mod plan;
pub mod portable;
pub mod redact;
pub mod render;

use std::collections::BTreeMap;

use serde_json::Value;

use crate::harnesses::{self, McpFormat};
use crate::{Code, Coded};

/// Native representation of a single MCP server entry as a JSON object map.
pub type NativeEntry = BTreeMap<String, Value>;

/// Parsed server section of a native harness MCP configuration file.
#[derive(Debug, Clone, PartialEq)]
pub struct NativeDoc {
    /// Canonical harness name.
    pub agent: String,
    /// Native file format.
    pub format: McpFormat,
    /// Managed server entries in the harness's current native section.
    pub entries: BTreeMap<String, NativeEntry>,
    /// Legacy OpenCode v1 top-level `mcp.<name>` entries (excluding `servers`),
    /// detected so owned/identical entries can be migrated into `mcp.servers`.
    pub legacy_entries: BTreeMap<String, NativeEntry>,
}

/// Requested entry mutations for a native MCP configuration file.
///
/// `Some(entry)` inserts or updates the server; `None` deletes it.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct NativeEdits {
    /// Mutations in the harness's primary native section (`mcpServers`, `mcp_servers`, `mcp.servers`).
    pub entries: BTreeMap<String, Option<NativeEntry>>,
    /// Legacy top-level keys to remove after migrating (OpenCode v1 `mcp.<name>`).
    pub remove_legacy: Vec<String>,
}

/// Parses a native MCP configuration document for `agent`.
///
/// Empty input is treated as an empty document with no servers.
pub fn parse_native(agent: &str, raw: &str) -> anyhow::Result<NativeDoc> {
    let spec = harnesses::find(agent)
        .ok_or_else(|| Coded::new(Code::HarnessNotFound, format!("unknown harness '{agent}'")))?;
    let mcp = spec.mcp.ok_or_else(|| {
        Coded::new(
            Code::ConfigInvalid,
            format!("harness '{}' does not support MCP", spec.name),
        )
    })?;

    match mcp.format {
        McpFormat::Json | McpFormat::Jsonc => {
            format_jsonc::parse(spec.name, mcp.format, mcp.key_path, raw)
        }
        McpFormat::Toml => format_toml::parse(spec.name, mcp.key_path, raw),
        McpFormat::Yaml => format_yaml::parse(spec.name, raw),
    }
}

/// Applies `edits` to `raw` while preserving comments, formatting, and unrelated
/// settings, then re-parses the output to verify validity before returning.
pub fn edit_native(agent: &str, raw: &str, edits: &NativeEdits) -> anyhow::Result<String> {
    let spec = harnesses::find(agent)
        .ok_or_else(|| Coded::new(Code::HarnessNotFound, format!("unknown harness '{agent}'")))?;
    let mcp = spec.mcp.ok_or_else(|| {
        Coded::new(
            Code::ConfigInvalid,
            format!("harness '{}' does not support MCP", spec.name),
        )
    })?;

    let updated = match mcp.format {
        McpFormat::Json | McpFormat::Jsonc => {
            format_jsonc::edit(spec.name, mcp.format, mcp.key_path, raw, edits)?
        }
        McpFormat::Toml => format_toml::edit(spec.name, mcp.key_path, raw, edits)?,
        McpFormat::Yaml => format_yaml::edit(spec.name, raw, edits)?,
    };

    // Fail-closed post-edit verification: re-parse output before ever writing to disk.
    let reparsed = parse_native(spec.name, &updated)?;
    for (name, expected) in &edits.entries {
        match expected {
            Some(want) => {
                let got = reparsed.entries.get(name);
                if got != Some(want) {
                    return Err(anyhow::Error::new(Coded::new(
                        Code::Conflict,
                        format!(
                            "post-edit verification failed for {}.{name}: re-parsed entry diverged",
                            spec.name
                        ),
                    )));
                }
            }
            None => {
                if reparsed.entries.contains_key(name) {
                    return Err(anyhow::Error::new(Coded::new(
                        Code::Conflict,
                        format!(
                            "post-edit verification failed for {}.{name}: removed entry still present",
                            spec.name
                        ),
                    )));
                }
            }
        }
    }

    Ok(updated)
}
