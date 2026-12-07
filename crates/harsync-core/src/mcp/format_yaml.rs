//! Comment- and `!!js`-preserving YAML reader/writer for DeepSeek Harness
//! (`$DSH_HOME/cordis.patch.yml`).
//!
//! DeepSeek Harness loads `$DSH_HOME/cordis.patch.yml` as a top-level YAML array
//! of Cordis patch entries applied across every profile (`web`, `desktop`,
//! `headless`, `sdk`, `acp`). MCP servers are mounted as root-level `insert`
//! rows of `@deepseek-ai/dsh-mcp-client`.
//!
//! Untouched patches, comments, and `!!js` expressions elsewhere in the file
//! remain byte-for-byte intact during surgical line-range edits.

use std::collections::{BTreeMap, BTreeSet};

use saphyr::{MarkedYaml, Scalar, Tag, YamlData, YamlLoader};
use saphyr_parser::Parser;
use serde_json::{Map, Number, Value};

use crate::harnesses::McpFormat;
use crate::mcp::{NativeDoc, NativeEdits, NativeEntry};
use crate::{Code, Coded};

/// Cordis plugin package name for DeepSeek Harness MCP client instances.
const DSH_MCP_CLIENT_PLUGIN: &str = "@deepseek-ai/dsh-mcp-client";

/// Cordis service name required when `expandTemplates: true` resolves `${credential:...}`.
const DSH_CREDENTIALS_SERVICE: &str = "credentials";

/// Internal JSON sentinel key used to round-trip tagged YAML scalars (such as
/// `!!js process.cwd()`) inside unmanaged fields of an MCP entry without loss.
const YAML_TAG_SENTINEL_KEY: &str = "__harsync_yaml_tag__";

/// Parses a DeepSeek Harness `cordis.patch.yml` document, extracting root-level
/// `@deepseek-ai/dsh-mcp-client` `insert` rows keyed by `config.serverName`.
///
/// Empty or comments-only input is treated as an empty document with no servers.
pub fn parse(agent: &str, raw: &str) -> anyhow::Result<NativeDoc> {
    if raw.trim().is_empty() {
        return Ok(NativeDoc {
            agent: agent.to_string(),
            format: McpFormat::Yaml,
            entries: BTreeMap::new(),
            legacy_entries: BTreeMap::new(),
        });
    }

    let docs = load_yaml_docs(raw, agent)?;

    if docs.is_empty() {
        return Ok(NativeDoc {
            agent: agent.to_string(),
            format: McpFormat::Yaml,
            entries: BTreeMap::new(),
            legacy_entries: BTreeMap::new(),
        });
    }
    if docs.len() > 1 {
        return Err(anyhow::Error::new(Coded::new(
            Code::ConfigInvalid,
            format!("{agent} config must be a single YAML document"),
        )));
    }

    let root = &docs[0];
    let YamlData::Sequence(patches) = &root.data else {
        return Err(anyhow::Error::new(Coded::new(
            Code::ConfigInvalid,
            format!("{agent} config root must be a top-level YAML array of loader patch entries"),
        )));
    };

    let mut entries = BTreeMap::new();
    for (patch_idx, patch) in patches.iter().enumerate() {
        let YamlData::Mapping(patch_map) = &patch.data else {
            return Err(anyhow::Error::new(Coded::new(
                Code::ConfigInvalid,
                format!(
                    "{agent} patch entry {} must be a YAML mapping",
                    patch_idx + 1
                ),
            )));
        };

        // Group-targeted inserts (`id` + `insert`) and id-targeted overrides are untouched.
        if mapping_get_str(patch_map, "id").is_some_and(|v| !is_null_node(v)) {
            continue;
        }
        let Some(insert_node) = mapping_get_str(patch_map, "insert") else {
            continue;
        };
        let YamlData::Sequence(items) = &insert_node.data else {
            return Err(anyhow::Error::new(Coded::new(
                Code::ConfigInvalid,
                format!(
                    "{agent} patch entry {} 'insert' must be a YAML array",
                    patch_idx + 1
                ),
            )));
        };

        for (item_idx, item) in items.iter().enumerate() {
            let YamlData::Mapping(row_map) = &item.data else {
                continue;
            };
            let is_mcp_client = mapping_get_str(row_map, "name")
                .and_then(node_as_str)
                .is_some_and(|n| n == DSH_MCP_CLIENT_PLUGIN);
            if !is_mcp_client {
                continue;
            }

            let config_node = mapping_get_str(row_map, "config").ok_or_else(|| {
                Coded::new(
                    Code::ConfigInvalid,
                    format!(
                        "{agent} patch entry {} insert item {} ({DSH_MCP_CLIENT_PLUGIN}) is missing 'config'",
                        patch_idx + 1,
                        item_idx + 1
                    ),
                )
            })?;
            let YamlData::Mapping(cfg_map) = &config_node.data else {
                return Err(anyhow::Error::new(Coded::new(
                    Code::ConfigInvalid,
                    format!(
                        "{agent} patch entry {} insert item {} 'config' must be a YAML mapping",
                        patch_idx + 1,
                        item_idx + 1
                    ),
                )));
            };

            let server_name = mapping_get_str(cfg_map, "serverName")
                .and_then(node_as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    Coded::new(
                        Code::ConfigInvalid,
                        format!(
                            "{agent} patch entry {} insert item {} ({DSH_MCP_CLIENT_PLUGIN}) is missing non-empty 'config.serverName'",
                            patch_idx + 1,
                            item_idx + 1
                        ),
                    )
                })?
                .to_string();

            let entry = yaml_mapping_to_entry(cfg_map, agent, &server_name)?;
            if entries.insert(server_name.clone(), entry).is_some() {
                return Err(anyhow::Error::new(Coded::new(
                    Code::ConfigInvalid,
                    format!("duplicate {agent} MCP serverName '{server_name}' in cordis.patch.yml"),
                )));
            }
        }
    }

    Ok(NativeDoc {
        agent: agent.to_string(),
        format: McpFormat::Yaml,
        entries,
        legacy_entries: BTreeMap::new(),
    })
}

/// Applies `edits` surgically to a DeepSeek Harness `cordis.patch.yml` document,
/// preserving comments, CRLF vs LF line endings, unrelated patches, `!!js`
/// expressions, and outer Cordis row fields (`id`, `disabled`, custom `inject`).
pub fn edit(agent: &str, raw: &str, edits: &NativeEdits) -> anyhow::Result<String> {
    // Validate syntax, structure, and duplicate keys up front before mutating.
    let _ = parse(agent, raw)?;

    if edits.entries.is_empty() {
        return Ok(raw.to_string());
    }

    let use_crlf = raw.contains("\r\n");
    let normalized = if use_crlf {
        raw.replace("\r\n", "\n")
    } else {
        raw.to_string()
    };

    let mut lines: Vec<String> = if normalized.is_empty() {
        Vec::new()
    } else {
        normalized
            .strip_suffix('\n')
            .unwrap_or(&normalized)
            .split('\n')
            .map(str::to_string)
            .collect()
    };

    let docs = load_yaml_docs(&normalized, agent)?;

    // Handle empty file, comments-only file, or empty `[]` patch array.
    if docs.is_empty() || matches!(&docs[0].data, YamlData::Sequence(seq) if seq.is_empty()) {
        let adds: Vec<(&String, &NativeEntry)> = edits
            .entries
            .iter()
            .filter_map(|(k, v)| v.as_ref().map(|e| (k, e)))
            .collect();

        // Keep any header comments above `[]`.
        if let Some(doc) = docs.first() {
            let (start_line, end_excl) = node_line_range(doc, &lines);
            if start_line < lines.len() && end_excl <= lines.len() && start_line < end_excl {
                let mut replacement = Vec::new();
                if adds.is_empty() {
                    replacement.push("[]".to_string());
                } else {
                    replacement.extend(render_new_insert_patch(&adds, 0, 4)?);
                }
                lines.splice(start_line..end_excl, replacement);
            }
        } else if adds.is_empty() {
            lines.push("[]".to_string());
        } else {
            lines.extend(render_new_insert_patch(&adds, 0, 4)?);
        }

        return Ok(finish_lines(&lines, use_crlf));
    }

    let root = &docs[0];
    if is_flow_sequence_at(root, &lines) {
        return Err(anyhow::Error::new(Coded::new(
            Code::ConfigInvalid,
            format!(
                "{agent} cordis.patch.yml uses a non-empty flow sequence '[...]'; convert it to block-style YAML before syncing"
            ),
        )));
    }

    let YamlData::Sequence(patches) = &root.data else {
        return Err(anyhow::Error::new(Coded::new(
            Code::ConfigInvalid,
            format!("{agent} config root must be a top-level YAML array"),
        )));
    };

    // Inspect all top-level patches and locate root-level `insert` patches and MCP items.
    let mut patch_infos = Vec::with_capacity(patches.len());
    let mut server_locations: BTreeMap<String, (usize, usize)> = BTreeMap::new();

    for (p_idx, patch) in patches.iter().enumerate() {
        let patch_start = find_dash_line(patch, &lines).ok_or_else(|| {
            Coded::new(
                Code::ConfigInvalid,
                format!(
                    "{agent} patch entry {} could not be located as a block sequence item",
                    p_idx + 1
                ),
            )
        })?;
        let patch_indent = leading_spaces(&lines[patch_start]);
        let patch_end = max_leaf_end_excl(patch, &lines).max(patch_start + 1);

        let YamlData::Mapping(patch_map) = &patch.data else {
            continue;
        };

        let is_root_insert = mapping_get_str(patch_map, "id").is_none_or(is_null_node)
            && mapping_get_str(patch_map, "insert").is_some();
        let has_other_keys = patch_map.keys().any(|k| node_as_str(k) != Some("insert"));

        let mut insert_flow = false;
        let mut insert_items = Vec::new();
        let mut has_mcp_client = false;

        if is_root_insert
            && let Some(insert_node) = mapping_get_str(patch_map, "insert")
            && let YamlData::Sequence(items) = &insert_node.data
        {
            insert_flow = is_flow_sequence_at(insert_node, &lines);
            for (i_idx, item) in items.iter().enumerate() {
                let (item_start, item_indent, item_end) = if insert_flow {
                    let (s, e) = node_line_range(item, &lines);
                    (s, patch_indent + 4, e)
                } else {
                    let s = find_dash_line(item, &lines).ok_or_else(|| {
                        Coded::new(
                            Code::ConfigInvalid,
                            format!(
                                "{agent} patch entry {} insert item {} could not be located as a block sequence item",
                                p_idx + 1,
                                i_idx + 1
                            ),
                        )
                    })?;
                    let ind = leading_spaces(&lines[s]);
                    let e = max_leaf_end_excl(item, &lines).max(s + 1);
                    (s, ind, e)
                };

                let mut mcp_info = None;
                if let YamlData::Mapping(row_map) = &item.data
                    && mapping_get_str(row_map, "name")
                        .and_then(node_as_str)
                        .is_some_and(|n| n == DSH_MCP_CLIENT_PLUGIN)
                    && let Some(cfg_node) = mapping_get_str(row_map, "config")
                    && let YamlData::Mapping(cfg_map) = &cfg_node.data
                    && let Some(srv_name) =
                        mapping_get_str(cfg_map, "serverName").and_then(node_as_str)
                {
                    has_mcp_client = true;
                    let wrapper = extract_row_wrapper(row_map, agent, srv_name)?;
                    server_locations.insert(srv_name.to_string(), (p_idx, i_idx));
                    mcp_info = Some((srv_name.to_string(), wrapper));
                }

                insert_items.push(InsertItemInfo {
                    start_line: item_start,
                    end_excl: item_end,
                    indent: item_indent,
                    mcp: mcp_info,
                });
            }
        }

        patch_infos.push(PatchInfo {
            start_line: patch_start,
            end_excl: patch_end,
            indent: patch_indent,
            is_root_insert,
            has_other_keys,
            insert_flow,
            has_mcp_client,
            items: insert_items,
        });
    }

    // Partition edits into updates, removals, and adds.
    let mut updates: BTreeMap<(usize, usize), (&String, &NativeEntry)> = BTreeMap::new();
    let mut removals: BTreeSet<(usize, usize)> = BTreeSet::new();
    let mut adds: Vec<(&String, &NativeEntry)> = Vec::new();

    for (name, change) in &edits.entries {
        match (change, server_locations.get(name).copied()) {
            (Some(entry), Some(loc)) => {
                if patch_infos[loc.0].insert_flow {
                    return Err(anyhow::Error::new(Coded::new(
                        Code::ConfigInvalid,
                        format!(
                            "{agent} cordis.patch.yml uses a flow-style 'insert: [...]' for '{name}'; convert it to block-style YAML before syncing"
                        ),
                    )));
                }
                updates.insert(loc, (name, entry));
            }
            (None, Some(loc)) => {
                if patch_infos[loc.0].insert_flow {
                    return Err(anyhow::Error::new(Coded::new(
                        Code::ConfigInvalid,
                        format!(
                            "{agent} cordis.patch.yml uses a flow-style 'insert: [...]' for '{name}'; convert it to block-style YAML before syncing"
                        ),
                    )));
                }
                removals.insert(loc);
            }
            (Some(entry), None) => {
                adds.push((name, entry));
            }
            (None, None) => {}
        }
    }

    // Choose target patch for adds: prefer the last root-level block-style `insert`
    // patch that already contains MCP client entries (and is not empty after removals,
    // or reuse it if all its items were removed and we are adding new ones).
    let add_target_patch = if adds.is_empty() {
        None
    } else {
        patch_infos
            .iter()
            .enumerate()
            .rev()
            .find(|(_, p)| {
                p.is_root_insert && !p.insert_flow && p.has_mcp_client && !p.items.is_empty()
            })
            .map(|(idx, _)| idx)
    };

    // Determine which top-level patches become completely empty and should be removed whole.
    let mut deleted_patches: BTreeSet<usize> = BTreeSet::new();
    for (p_idx, patch) in patch_infos.iter().enumerate() {
        if !patch.is_root_insert || patch.has_other_keys || patch.items.is_empty() {
            continue;
        }
        if add_target_patch == Some(p_idx) {
            continue;
        }
        let remaining = (0..patch.items.len())
            .filter(|&i_idx| !removals.contains(&(p_idx, i_idx)))
            .count();
        if remaining == 0 {
            deleted_patches.insert(p_idx);
        }
    }

    // Build non-overlapping line-range edits (start, end_excl, replacement_lines).
    let mut range_edits: Vec<(usize, usize, Vec<String>)> = Vec::new();

    for (p_idx, patch) in patch_infos.iter().enumerate() {
        if deleted_patches.contains(&p_idx) {
            range_edits.push((patch.start_line, patch.end_excl, Vec::new()));
            continue;
        }

        for (i_idx, item) in patch.items.iter().enumerate() {
            if removals.contains(&(p_idx, i_idx)) {
                range_edits.push((item.start_line, item.end_excl, Vec::new()));
            } else if let Some((name, entry)) = updates.get(&(p_idx, i_idx)) {
                let wrapper = item.mcp.as_ref().map(|(_, w)| w);
                let rendered = render_mcp_row(name, entry, wrapper, item.indent)?;
                range_edits.push((item.start_line, item.end_excl, rendered));
            }
        }

        if add_target_patch == Some(p_idx) {
            let item_indent = patch
                .items
                .last()
                .map(|i| i.indent)
                .unwrap_or(patch.indent + 4);
            let insert_at = patch
                .items
                .last()
                .map(|i| i.end_excl)
                .unwrap_or(patch.end_excl);
            let mut added_lines = Vec::new();
            for (name, entry) in &adds {
                added_lines.extend(render_mcp_row(name, entry, None, item_indent)?);
            }
            range_edits.push((insert_at, insert_at, added_lines));
        }
    }

    // If adds had no existing MCP insert patch to append into, append a new `- insert:` patch.
    if !adds.is_empty() && add_target_patch.is_none() {
        let top_indent = patch_infos.first().map(|p| p.indent).unwrap_or(0);
        let item_indent = top_indent + 4;
        let insert_at = lines.len();
        let mut appended = Vec::new();
        // Separate from previous patch with a blank line if the file is non-empty and doesn't end with one.
        if lines.last().is_some_and(|l| !l.trim().is_empty()) {
            appended.push(String::new());
        }
        appended.extend(render_new_insert_patch(&adds, top_indent, item_indent)?);
        range_edits.push((insert_at, insert_at, appended));
    }

    // Apply edits from bottom to top so earlier line numbers remain valid.
    // Tie-break same start_line so pure insertions (start == end) at `insert_at`
    // run AFTER replacements ending at `insert_at` (i.e. higher end first).
    range_edits.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    for (start, end, replacement) in range_edits {
        lines.splice(start..end, replacement);
    }

    // Collapse trailing blank lines left behind by deletions.
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }

    // Ensure `dsh` always receives a valid top-level YAML array (`[]`) when all patches were removed.
    let remaining_patches = patch_infos.len().saturating_sub(deleted_patches.len())
        + usize::from(!adds.is_empty() && add_target_patch.is_none());
    if remaining_patches == 0 {
        lines.push("[]".to_string());
    }

    Ok(finish_lines(&lines, use_crlf))
}

struct PatchInfo {
    start_line: usize,
    end_excl: usize,
    indent: usize,
    is_root_insert: bool,
    has_other_keys: bool,
    insert_flow: bool,
    has_mcp_client: bool,
    items: Vec<InsertItemInfo>,
}

struct InsertItemInfo {
    start_line: usize,
    end_excl: usize,
    indent: usize,
    mcp: Option<(String, CordisRowWrapper)>,
}

/// Preserved outer Cordis entry fields on an existing `@deepseek-ai/dsh-mcp-client` row.
struct CordisRowWrapper {
    id: Option<String>,
    disabled: Option<Value>,
    inject: Vec<Value>,
    extra_fields: BTreeMap<String, Value>,
}

fn extract_row_wrapper(
    row_map: &saphyr::AnnotatedMapping<'_, MarkedYaml<'_>>,
    agent: &str,
    server_name: &str,
) -> anyhow::Result<CordisRowWrapper> {
    let mut id = None;
    let mut disabled = None;
    let mut inject = Vec::new();
    let mut extra_fields = BTreeMap::new();

    for (k, v) in row_map {
        let Some(key) = node_as_str(k) else {
            continue;
        };
        match key {
            "name" | "config" => {}
            "id" => {
                id = node_as_str(v).map(str::to_string);
            }
            "disabled" => {
                disabled = Some(yaml_to_json(v, agent, server_name)?);
            }
            "inject" => {
                let jv = yaml_to_json(v, agent, server_name)?;
                if let Some(arr) = jv.as_array() {
                    inject = arr.clone();
                } else {
                    extra_fields.insert("inject".to_string(), jv);
                }
            }
            other => {
                extra_fields.insert(other.to_string(), yaml_to_json(v, agent, server_name)?);
            }
        }
    }

    Ok(CordisRowWrapper {
        id,
        disabled,
        inject,
        extra_fields,
    })
}

fn render_new_insert_patch(
    adds: &[(&String, &NativeEntry)],
    top_indent: usize,
    item_indent: usize,
) -> anyhow::Result<Vec<String>> {
    let mut out = vec![format!("{}- insert:", " ".repeat(top_indent))];
    for (name, entry) in adds {
        out.extend(render_mcp_row(name, entry, None, item_indent)?);
    }
    Ok(out)
}

fn render_mcp_row(
    server_name: &str,
    entry: &NativeEntry,
    wrapper: Option<&CordisRowWrapper>,
    item_indent: usize,
) -> anyhow::Result<Vec<String>> {
    let row_id = wrapper
        .and_then(|w| w.id.as_deref())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("mcp-{server_name}"));

    let needs_credentials = entry
        .get("expandTemplates")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut inject_list: Vec<Value> = wrapper
        .map(|w| {
            w.inject
                .iter()
                .filter(|v| v.as_str() != Some(DSH_CREDENTIALS_SERVICE))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    if needs_credentials {
        inject_list.push(Value::String(DSH_CREDENTIALS_SERVICE.to_string()));
    }

    let dash = format!("{}- ", " ".repeat(item_indent));
    let cont = " ".repeat(item_indent + 2);
    let mut lines = Vec::new();

    lines.push(format!("{dash}id: {}", format_yaml_scalar_str(&row_id)));
    lines.push(format!(
        "{cont}name: {}",
        format_yaml_scalar_str(DSH_MCP_CLIENT_PLUGIN)
    ));

    if let Some(disabled) = wrapper.and_then(|w| w.disabled.as_ref()) {
        emit_key_value(&mut lines, "disabled", disabled, item_indent + 2)?;
    }

    if !inject_list.is_empty() {
        emit_key_value(
            &mut lines,
            "inject",
            &Value::Array(inject_list),
            item_indent + 2,
        )?;
    }

    if let Some(w) = wrapper {
        for (k, v) in &w.extra_fields {
            emit_key_value(&mut lines, k, v, item_indent + 2)?;
        }
    }

    lines.push(format!("{cont}config:"));
    emit_ordered_config(&mut lines, entry, item_indent + 4)?;

    Ok(lines)
}

fn emit_ordered_config(
    out: &mut Vec<String>,
    entry: &NativeEntry,
    indent: usize,
) -> anyhow::Result<()> {
    const PREFERRED_ORDER: &[&str] = &[
        "serverName",
        "transport",
        "command",
        "args",
        "env",
        "url",
        "headers",
        "expandTemplates",
    ];

    for &key in PREFERRED_ORDER {
        if let Some(val) = entry.get(key) {
            emit_key_value(out, key, val, indent)?;
        }
    }
    for (key, val) in entry {
        if !PREFERRED_ORDER.contains(&key.as_str()) {
            emit_key_value(out, key, val, indent)?;
        }
    }
    Ok(())
}

fn emit_key_value(
    out: &mut Vec<String>,
    key: &str,
    val: &Value,
    indent: usize,
) -> anyhow::Result<()> {
    let pad = " ".repeat(indent);
    let key_str = format_yaml_key(key);

    if let Some((tag, raw_val)) = extract_yaml_tag_sentinel(val) {
        out.push(format!(
            "{pad}{key_str}: {tag} {}",
            format_yaml_scalar_str(raw_val)
        ));
        return Ok(());
    }

    match val {
        Value::Null => out.push(format!("{pad}{key_str}: null")),
        Value::Bool(b) => out.push(format!("{pad}{key_str}: {b}")),
        Value::Number(n) => out.push(format!("{pad}{key_str}: {n}")),
        Value::String(s) => out.push(format!("{pad}{key_str}: {}", format_yaml_scalar_str(s))),
        Value::Array(arr) => {
            if arr.is_empty() {
                out.push(format!("{pad}{key_str}: []"));
            } else {
                out.push(format!("{pad}{key_str}:"));
                for item in arr {
                    emit_sequence_item(out, item, indent + 2)?;
                }
            }
        }
        Value::Object(map) => {
            if map.is_empty() {
                out.push(format!("{pad}{key_str}: {{}}"));
            } else {
                out.push(format!("{pad}{key_str}:"));
                for (k, v) in map {
                    emit_key_value(out, k, v, indent + 2)?;
                }
            }
        }
    }
    Ok(())
}

fn emit_sequence_item(out: &mut Vec<String>, val: &Value, indent: usize) -> anyhow::Result<()> {
    let pad = " ".repeat(indent);

    if let Some((tag, raw_val)) = extract_yaml_tag_sentinel(val) {
        out.push(format!("{pad}- {tag} {}", format_yaml_scalar_str(raw_val)));
        return Ok(());
    }

    match val {
        Value::Null => out.push(format!("{pad}- null")),
        Value::Bool(b) => out.push(format!("{pad}- {b}")),
        Value::Number(n) => out.push(format!("{pad}- {n}")),
        Value::String(s) => out.push(format!("{pad}- {}", format_yaml_scalar_str(s))),
        Value::Array(arr) => {
            if arr.is_empty() {
                out.push(format!("{pad}- []"));
            } else {
                out.push(format!("{pad}-"));
                for item in arr {
                    emit_sequence_item(out, item, indent + 2)?;
                }
            }
        }
        Value::Object(map) => {
            if map.is_empty() {
                out.push(format!("{pad}- {{}}"));
            } else {
                let mut iter = map.iter();
                if let Some((first_k, first_v)) = iter.next() {
                    let mut first_lines = Vec::new();
                    emit_key_value(&mut first_lines, first_k, first_v, indent + 2)?;
                    if let Some(first) = first_lines.first_mut() {
                        let trimmed = first.strip_prefix(&" ".repeat(indent + 2)).unwrap_or(first);
                        *first = format!("{pad}- {trimmed}");
                    }
                    out.extend(first_lines);
                }
                for (k, v) in iter {
                    emit_key_value(out, k, v, indent + 2)?;
                }
            }
        }
    }
    Ok(())
}

fn extract_yaml_tag_sentinel(val: &Value) -> Option<(&str, &str)> {
    let obj = val.as_object()?;
    if obj.len() != 2 {
        return None;
    }
    let tag = obj.get(YAML_TAG_SENTINEL_KEY)?.as_str()?;
    let value = obj.get("value")?.as_str()?;
    Some((tag, value))
}

fn format_yaml_key(key: &str) -> String {
    if !key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        && !looks_like_yaml_keyword_or_number(key)
    {
        key.to_string()
    } else {
        format_yaml_scalar_str(key)
    }
}

fn format_yaml_scalar_str(s: &str) -> String {
    if is_safe_plain_yaml_string(s) {
        return s.to_string();
    }
    // Prefer single quotes when printable and free of control chars, newlines, or single quotes.
    if !s.contains('\'') && !s.chars().any(|c| c.is_control()) {
        return format!("'{s}'");
    }
    // JSON double-quoted strings are valid YAML 1.2 double-quoted scalars.
    serde_json::to_string(s).unwrap_or_else(|_| format!("\"{s}\""))
}

fn is_safe_plain_yaml_string(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    if s.starts_with(char::is_whitespace) || s.ends_with(char::is_whitespace) {
        return false;
    }
    if looks_like_yaml_keyword_or_number(s) {
        return false;
    }
    let first = s.as_bytes()[0];
    if matches!(
        first,
        b'-' | b'?'
            | b':'
            | b','
            | b'['
            | b']'
            | b'{'
            | b'}'
            | b'#'
            | b'&'
            | b'*'
            | b'!'
            | b'|'
            | b'>'
            | b'\''
            | b'"'
            | b'%'
            | b'@'
            | b'`'
    ) {
        return false;
    }
    if s.contains(": ")
        || s.ends_with(':')
        || s.contains(" #")
        || s.contains("${")
        || s.contains('\'')
        || s.contains('"')
        || s.contains('\\')
        || s.chars()
            .any(|c| c.is_control() || matches!(c, '[' | ']' | '{' | '}' | ',' | '#' | '&' | '*'))
    {
        return false;
    }
    true
}

fn looks_like_yaml_keyword_or_number(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "null"
            | "~"
            | "true"
            | "false"
            | "yes"
            | "no"
            | "on"
            | "off"
            | ".inf"
            | "+.inf"
            | "-.inf"
            | ".nan"
    ) {
        return true;
    }
    if s.parse::<i64>().is_ok() || s.parse::<f64>().is_ok() {
        return true;
    }
    if s.starts_with("0x") || s.starts_with("0X") || s.starts_with("0o") || s.starts_with("0O") {
        return true;
    }
    false
}

fn load_yaml_docs<'a>(raw: &'a str, agent: &str) -> anyhow::Result<Vec<MarkedYaml<'a>>> {
    let mut loader: YamlLoader<'a, MarkedYaml<'a>> = YamlLoader::default();
    // Preserve raw scalar representations and non-core tags (such as `!!js` in DSH patches).
    loader.early_parse(false);
    let mut parser = Parser::new_from_str(raw);
    parser.load(&mut loader, true).map_err(|err| {
        anyhow::Error::new(Coded::new(
            Code::ConfigInvalid,
            format!("invalid YAML in {agent} config: {err}"),
        ))
    })?;
    if let Some(err) = loader.error() {
        return Err(anyhow::Error::new(Coded::new(
            Code::ConfigInvalid,
            format!("invalid YAML in {agent} config: {err}"),
        )));
    }
    Ok(loader.into_documents())
}

fn mapping_get_str<'a>(
    map: &'a saphyr::AnnotatedMapping<'a, MarkedYaml<'a>>,
    key: &str,
) -> Option<&'a MarkedYaml<'a>> {
    map.iter()
        .find(|(k, _)| node_as_str(k) == Some(key))
        .map(|(_, v)| v)
}

fn node_as_str<'a>(node: &'a MarkedYaml<'a>) -> Option<&'a str> {
    match &node.data {
        YamlData::Value(Scalar::String(s)) => Some(s.as_ref()),
        YamlData::Representation(raw, style, tag) => {
            if let Some(t) = tag
                && !is_standard_core_tag(t)
            {
                return None;
            }
            match Scalar::parse_from_cow_and_metadata(raw.clone(), *style, tag.as_ref()) {
                Some(Scalar::String(_)) => Some(raw.as_ref()),
                _ => None,
            }
        }
        _ => None,
    }
}

fn is_null_node(node: &MarkedYaml<'_>) -> bool {
    match &node.data {
        YamlData::Value(Scalar::Null) => true,
        YamlData::Representation(raw, style, tag) => {
            tag.as_ref().is_none_or(|t| is_standard_core_tag(t))
                && matches!(
                    Scalar::parse_from_cow_and_metadata(raw.clone(), *style, tag.as_ref()),
                    Some(Scalar::Null)
                )
        }
        _ => false,
    }
}

fn is_standard_core_tag(tag: &Tag) -> bool {
    tag.is_yaml_core_schema()
        && matches!(
            tag.suffix.as_ref(),
            "bool" | "int" | "float" | "null" | "str"
        )
}

fn yaml_mapping_to_entry(
    map: &saphyr::AnnotatedMapping<'_, MarkedYaml<'_>>,
    agent: &str,
    server_name: &str,
) -> anyhow::Result<NativeEntry> {
    let mut entry = NativeEntry::new();
    for (k, v) in map {
        let key = node_as_str(k).ok_or_else(|| {
            Coded::new(
                Code::ConfigInvalid,
                format!("{agent} MCP server '{server_name}' config keys must be strings"),
            )
        })?;
        if entry
            .insert(key.to_string(), yaml_to_json(v, agent, server_name)?)
            .is_some()
        {
            return Err(anyhow::Error::new(Coded::new(
                Code::ConfigInvalid,
                format!("{agent} MCP server '{server_name}' has duplicate config key '{key}'"),
            )));
        }
    }
    Ok(entry)
}

fn yaml_to_json(node: &MarkedYaml<'_>, agent: &str, server_name: &str) -> anyhow::Result<Value> {
    match &node.data {
        YamlData::Value(scalar) => scalar_to_json(scalar, agent, server_name),
        YamlData::Representation(raw, style, tag) => {
            if let Some(t) = tag
                && !is_standard_core_tag(t)
            {
                let mut obj = Map::new();
                obj.insert(
                    YAML_TAG_SENTINEL_KEY.to_string(),
                    Value::String(format_tag(t)),
                );
                obj.insert("value".to_string(), Value::String(raw.to_string()));
                return Ok(Value::Object(obj));
            }
            let parsed = Scalar::parse_from_cow_and_metadata(raw.clone(), *style, tag.as_ref())
                .ok_or_else(|| {
                    Coded::new(
                        Code::ConfigInvalid,
                        format!(
                            "{agent} MCP server '{server_name}' contains an invalid YAML scalar '{raw}'"
                        ),
                    )
                })?;
            scalar_to_json(&parsed, agent, server_name)
        }
        YamlData::Sequence(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(yaml_to_json(item, agent, server_name)?);
            }
            Ok(Value::Array(out))
        }
        YamlData::Mapping(map) => {
            let mut obj = Map::new();
            for (k, v) in map {
                let key = node_as_str(k).ok_or_else(|| {
                    Coded::new(
                        Code::ConfigInvalid,
                        format!("{agent} MCP server '{server_name}' mapping keys must be strings"),
                    )
                })?;
                if obj
                    .insert(key.to_string(), yaml_to_json(v, agent, server_name)?)
                    .is_some()
                {
                    return Err(anyhow::Error::new(Coded::new(
                        Code::ConfigInvalid,
                        format!("{agent} MCP server '{server_name}' has duplicate key '{key}'"),
                    )));
                }
            }
            Ok(Value::Object(obj))
        }
        YamlData::Tagged(tag, inner) => {
            let tag_str = format_tag(tag);
            let inner_str = match &inner.data {
                YamlData::Value(Scalar::String(s)) => s.to_string(),
                YamlData::Representation(raw, _, _) => raw.to_string(),
                _ => {
                    return Err(anyhow::Error::new(Coded::new(
                        Code::ConfigInvalid,
                        format!(
                            "{agent} MCP server '{server_name}' has unsupported non-scalar YAML tag '{tag_str}'"
                        ),
                    )));
                }
            };
            let mut obj = Map::new();
            obj.insert(YAML_TAG_SENTINEL_KEY.to_string(), Value::String(tag_str));
            obj.insert("value".to_string(), Value::String(inner_str));
            Ok(Value::Object(obj))
        }
        YamlData::Alias(_) => Err(anyhow::Error::new(Coded::new(
            Code::ConfigInvalid,
            format!(
                "{agent} MCP server '{server_name}' uses YAML aliases, which are not supported"
            ),
        ))),
        YamlData::BadValue => Err(anyhow::Error::new(Coded::new(
            Code::ConfigInvalid,
            format!("{agent} MCP server '{server_name}' contains an invalid YAML value"),
        ))),
    }
}

fn format_tag(tag: &Tag) -> String {
    if tag.handle == "tag:yaml.org,2002:" {
        format!("!!{}", tag.suffix)
    } else if tag.handle.is_empty() {
        format!("!{}", tag.suffix)
    } else {
        format!("{}{}", tag.handle, tag.suffix)
    }
}

fn scalar_to_json(scalar: &Scalar<'_>, agent: &str, server_name: &str) -> anyhow::Result<Value> {
    match scalar {
        Scalar::Null => Ok(Value::Null),
        Scalar::Boolean(b) => Ok(Value::Bool(*b)),
        Scalar::Integer(i) => Ok(Value::Number((*i).into())),
        Scalar::FloatingPoint(f) => Number::from_f64(f.into_inner())
            .map(Value::Number)
            .ok_or_else(|| {
                anyhow::Error::new(Coded::new(
                    Code::ConfigInvalid,
                    format!("{agent} MCP server '{server_name}' contains non-finite float"),
                ))
            }),
        Scalar::String(s) => Ok(Value::String(s.to_string())),
    }
}

fn is_flow_sequence_at(node: &MarkedYaml<'_>, lines: &[String]) -> bool {
    let line_idx = node.span.start.line().saturating_sub(1);
    let col = node.span.start.col();
    lines
        .get(line_idx)
        .and_then(|line| line.chars().nth(col))
        .is_some_and(|ch| ch == '[')
}

fn node_line_range(node: &MarkedYaml<'_>, lines: &[String]) -> (usize, usize) {
    let span = node.span;
    let start = span.start.line().saturating_sub(1);
    let end_line = span.end.line();
    let end_excl = if end_line == 0 {
        start + 1
    } else if span.end.col() == 0 && end_line > span.start.line() {
        end_line.saturating_sub(1)
    } else {
        end_line
    };
    (start, end_excl.clamp(start + 1, lines.len()))
}

/// Computes the exclusive 0-based end line of `node` by taking the maximum end line
/// across all leaf descendants, preventing comments for the next sibling from being eaten.
fn max_leaf_end_excl(node: &MarkedYaml<'_>, lines: &[String]) -> usize {
    match &node.data {
        YamlData::Sequence(items) if !items.is_empty() => items
            .iter()
            .map(|item| max_leaf_end_excl(item, lines))
            .max()
            .unwrap_or_else(|| node_line_range(node, lines).1),
        YamlData::Mapping(map) if !map.is_empty() => map
            .iter()
            .map(|(k, v)| {
                let ke = max_leaf_end_excl(k, lines);
                let ve = max_leaf_end_excl(v, lines);
                ke.max(ve)
            })
            .max()
            .unwrap_or_else(|| node_line_range(node, lines).1),
        YamlData::Tagged(_, inner) => max_leaf_end_excl(inner, lines),
        _ => node_line_range(node, lines).1,
    }
}

/// Finds the 0-based line containing the block sequence dash (`-`) introducing `node`.
fn find_dash_line(node: &MarkedYaml<'_>, lines: &[String]) -> Option<usize> {
    let start_line = node.span.start.line().checked_sub(1)?;
    let start_col = node.span.start.col();

    if let Some(line) = lines.get(start_line) {
        let prefix: String = line.chars().take(start_col).collect();
        if prefix.trim() == "-" {
            return Some(start_line);
        }
    }

    // Handle multi-line block sequence item where `-` sits on a preceding line.
    let mut idx = start_line;
    while idx > 0 {
        idx -= 1;
        let trimmed = lines[idx].trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed == "-" || trimmed.starts_with("- #") || trimmed.starts_with("-\t#") {
            return Some(idx);
        }
        break;
    }

    None
}

fn leading_spaces(line: &str) -> usize {
    line.bytes().take_while(|&b| b == b' ').count()
}

fn finish_lines(lines: &[String], use_crlf: bool) -> String {
    let mut out = lines.join("\n");
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    if use_crlf {
        out.replace('\n', "\r\n")
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_empty_and_preserves_comments_and_js_tags_on_edit() {
        let raw = r#"# Machine-local DSH overrides
- id: sandbox-policy
  config:
    workspaceRoot: !!js process.cwd()

- insert:
    # Keep unmanaged memory MCP with !!js
    - id: memory-local
      name: '@deepseek-ai/dsh-mcp-client'
      config:
        serverName: memory
        transport: stdio
        command: engram
        cwd: !!js process.cwd()
"#;

        let parsed = parse("dsh", raw).unwrap();
        assert!(parsed.entries.contains_key("memory"));

        let mut add = NativeEdits::default();
        let mut docs = NativeEntry::new();
        docs.insert("serverName".into(), json!("docs"));
        docs.insert("transport".into(), json!("stdio"));
        docs.insert("command".into(), json!("npx"));
        docs.insert("args".into(), json!(["-y", "@example/docs-mcp@1.0.0"]));
        let mut env = Map::new();
        env.insert("DOCS_API_KEY".into(), json!("${credential:DOCS_API_KEY}"));
        docs.insert("env".into(), Value::Object(env));
        docs.insert("expandTemplates".into(), json!(true));
        add.entries.insert("docs".into(), Some(docs.clone()));

        let after_add = edit("dsh", raw, &add).unwrap();
        assert!(after_add.contains("# Machine-local DSH overrides"));
        assert!(after_add.contains("workspaceRoot: !!js process.cwd()"));
        assert!(after_add.contains("# Keep unmanaged memory MCP with !!js"));
        assert!(after_add.contains("cwd: !!js process.cwd()"));
        assert!(after_add.contains("id: mcp-docs"));
        assert!(after_add.contains("inject:\n        - credentials"));
        assert!(after_add.contains("expandTemplates: true"));

        let reparsed = parse("dsh", &after_add).unwrap();
        assert_eq!(reparsed.entries.get("docs"), Some(&docs));
        assert!(reparsed.entries.contains_key("memory"));

        // Removing `docs` leaves `memory` and all comments/!!js intact.
        let mut rm = NativeEdits::default();
        rm.entries.insert("docs".into(), None);
        let after_rm = edit("dsh", &after_add, &rm).unwrap();
        assert!(after_rm.contains("workspaceRoot: !!js process.cwd()"));
        assert!(after_rm.contains("cwd: !!js process.cwd()"));
        assert!(!after_rm.contains("mcp-docs"));
        let reparsed_rm = parse("dsh", &after_rm).unwrap();
        assert!(!reparsed_rm.entries.contains_key("docs"));
        assert!(reparsed_rm.entries.contains_key("memory"));
    }

    #[test]
    fn empty_patch_array_round_trips_to_valid_yaml_array_on_remove() {
        let seed = "# DSH user patch\n[]\n";

        let mut add = NativeEdits::default();
        let mut srv = NativeEntry::new();
        srv.insert("serverName".into(), json!("docs"));
        srv.insert("transport".into(), json!("stdio"));
        srv.insert("command".into(), json!("npx"));
        add.entries.insert("docs".into(), Some(srv.clone()));

        let after_add = edit("dsh", seed, &add).unwrap();
        assert!(after_add.starts_with("# DSH user patch\n- insert:\n"));
        assert_eq!(
            parse("dsh", &after_add).unwrap().entries.get("docs"),
            Some(&srv)
        );

        let mut rm = NativeEdits::default();
        rm.entries.insert("docs".into(), None);
        let after_rm = edit("dsh", &after_add, &rm).unwrap();
        assert_eq!(after_rm, "# DSH user patch\n[]\n");
        assert!(parse("dsh", &after_rm).unwrap().entries.is_empty());
    }

    #[test]
    fn update_preserves_custom_id_disabled_and_unmanaged_fields() {
        let raw = r#"- insert:
    # Keep comment above entry
    - id: custom-docs-row
      name: '@deepseek-ai/dsh-mcp-client'
      disabled: true
      inject:
        - customService
        - credentials
      config:
        serverName: docs
        transport: stdio
        command: npx
        args:
          - -y
          - old-pkg
        startupTimeoutMs: 15000
"#;

        let mut upd = NativeEdits::default();
        let mut next = NativeEntry::new();
        next.insert("serverName".into(), json!("docs"));
        next.insert("transport".into(), json!("stdio"));
        next.insert("command".into(), json!("uvx"));
        next.insert("startupTimeoutMs".into(), json!(15000));
        upd.entries.insert("docs".into(), Some(next.clone()));

        let updated = edit("dsh", raw, &upd).unwrap();
        assert!(updated.contains("# Keep comment above entry"));
        assert!(updated.contains("id: custom-docs-row"));
        assert!(updated.contains("disabled: true"));
        assert!(updated.contains("- customService"));
        assert!(!updated.contains("- credentials"));
        assert!(updated.contains("startupTimeoutMs: 15000"));
        assert_eq!(
            parse("dsh", &updated).unwrap().entries.get("docs"),
            Some(&next)
        );
    }

    #[test]
    fn rejects_invalid_root_duplicate_server_names_and_flow_mutation() {
        assert!(parse("dsh", "foo: bar\n").is_err());

        let dup = r#"- insert:
    - id: mcp-a1
      name: '@deepseek-ai/dsh-mcp-client'
      config:
        serverName: dup
        transport: stdio
        command: a
    - id: mcp-a2
      name: '@deepseek-ai/dsh-mcp-client'
      config:
        serverName: dup
        transport: stdio
        command: b
"#;
        assert!(parse("dsh", dup).is_err());

        let flow = "[{ id: foo, disabled: true }]\n";
        let mut add = NativeEdits::default();
        let mut srv = NativeEntry::new();
        srv.insert("serverName".into(), json!("docs"));
        srv.insert("transport".into(), json!("stdio"));
        srv.insert("command".into(), json!("npx"));
        add.entries.insert("docs".into(), Some(srv));
        assert!(edit("dsh", flow, &add).is_err());

        let dup_key = r#"- insert:
    - id: mcp-a
      name: '@deepseek-ai/dsh-mcp-client'
      config:
        serverName: a
        transport: stdio
        command: first
        command: second
"#;
        assert!(parse("dsh", dup_key).is_err());
    }

    #[test]
    fn handles_simultaneous_remove_update_add_and_preserves_crlf() {
        let raw = "# Header\r\n- insert:\r\n    - id: mcp-a\r\n      name: '@deepseek-ai/dsh-mcp-client'\r\n      config:\r\n        serverName: a\r\n        transport: stdio\r\n        command: old-a\r\n    - id: mcp-b\r\n      name: '@deepseek-ai/dsh-mcp-client'\r\n      config:\r\n        serverName: b\r\n        transport: stdio\r\n        command: old-b\r\n";

        let mut edits = NativeEdits::default();
        let mut new_a = NativeEntry::new();
        new_a.insert("serverName".into(), json!("a"));
        new_a.insert("transport".into(), json!("stdio"));
        new_a.insert("command".into(), json!("new-a"));
        edits.entries.insert("a".into(), Some(new_a.clone()));
        edits.entries.insert("b".into(), None);
        let mut new_c = NativeEntry::new();
        new_c.insert("serverName".into(), json!("c"));
        new_c.insert("transport".into(), json!("streamable-http"));
        new_c.insert("url".into(), json!("https://mcp.example.com/v1"));
        edits.entries.insert("c".into(), Some(new_c.clone()));

        let updated = edit("dsh", raw, &edits).unwrap();
        assert!(updated.contains("\r\n"));
        assert!(!updated.replace("\r\n", "").contains('\n'));

        let reparsed = parse("dsh", &updated).unwrap();
        assert_eq!(reparsed.entries.get("a"), Some(&new_a));
        assert!(!reparsed.entries.contains_key("b"));
        assert_eq!(reparsed.entries.get("c"), Some(&new_c));
    }
}
