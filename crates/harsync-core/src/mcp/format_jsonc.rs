//! Comment-preserving JSON and JSONC reader/writer backed by `jsonc-parser`'s CST.

use std::collections::{BTreeMap, HashSet};

use jsonc_parser::ast::{Object, Value as AstValue};
use jsonc_parser::cst::{CstInputValue, CstObject, CstRootNode};
use jsonc_parser::{CollectOptions, ParseOptions, parse_to_ast};
use serde_json::{Map, Value};

use crate::harnesses::McpFormat;
use crate::mcp::{NativeDoc, NativeEdits, NativeEntry};
use crate::{Code, Coded};

fn parse_options(format: McpFormat) -> ParseOptions {
    let allow_jsonc = matches!(format, McpFormat::Jsonc);
    ParseOptions {
        allow_comments: true,
        allow_trailing_commas: allow_jsonc,
        allow_loose_object_property_names: false,
        ..Default::default()
    }
}

/// Parses a JSON or JSONC MCP configuration document, failing closed on syntax
/// errors or duplicate keys anywhere in the tree.
pub fn parse(
    agent: &str,
    format: McpFormat,
    key_path: &[&str],
    raw: &str,
) -> anyhow::Result<NativeDoc> {
    if raw.trim().is_empty() {
        return Ok(NativeDoc {
            agent: agent.to_string(),
            format,
            entries: BTreeMap::new(),
            legacy_entries: BTreeMap::new(),
        });
    }

    let opts = parse_options(format);
    let ast = parse_to_ast(raw, &CollectOptions::default(), &opts).map_err(|err| {
        anyhow::Error::new(Coded::new(
            Code::ConfigInvalid,
            format!("invalid JSON/JSONC in {agent} config: {err}"),
        ))
    })?;

    let Some(root_val) = ast.value else {
        return Ok(NativeDoc {
            agent: agent.to_string(),
            format,
            entries: BTreeMap::new(),
            legacy_entries: BTreeMap::new(),
        });
    };

    check_no_duplicate_keys(&root_val, agent)?;

    let root_json = ast_to_serde(&root_val);
    let root_obj = root_json.as_object().ok_or_else(|| {
        Coded::new(
            Code::ConfigInvalid,
            format!("{agent} config root must be a JSON object"),
        )
    })?;

    let entries = extract_section(root_obj, key_path, agent)?;
    let legacy_entries = if agent == "opencode" {
        extract_opencode_legacy(root_obj)?
    } else {
        BTreeMap::new()
    };

    Ok(NativeDoc {
        agent: agent.to_string(),
        format,
        entries,
        legacy_entries,
    })
}

/// Applies `edits` to a JSON/JSONC document using `jsonc-parser`'s CST so all
/// comments, trailing commas, indentation, and unrelated properties survive.
pub fn edit(
    agent: &str,
    format: McpFormat,
    key_path: &[&str],
    raw: &str,
    edits: &NativeEdits,
) -> anyhow::Result<String> {
    // Validate syntax and duplicate keys up front before mutating.
    let current = parse(agent, format, key_path, raw)?;

    let seed = if raw.trim().is_empty() { "{}\n" } else { raw };
    let opts = parse_options(format);
    let root = CstRootNode::parse(seed, &opts).map_err(|err| {
        anyhow::Error::new(Coded::new(
            Code::ConfigInvalid,
            format!("parsing {agent} JSON/JSONC CST: {err}"),
        ))
    })?;

    let root_obj = root.object_value_or_set();
    root_obj.ensure_multiline();

    // Remove legacy OpenCode v1 top-level `mcp.<name>` entries if requested.
    if agent == "opencode"
        && !edits.remove_legacy.is_empty()
        && let Some(mcp_obj) = root_obj.object_value("mcp")
    {
        for legacy_name in &edits.remove_legacy {
            if legacy_name != "servers"
                && let Some(prop) = mcp_obj.get(legacy_name)
            {
                prop.remove();
            }
        }
    }

    if !edits.entries.is_empty() {
        let has_adds_or_updates = edits.entries.values().any(Option::is_some);
        let section = navigate_section_cst(&root_obj, key_path, has_adds_or_updates, agent)?;

        if let Some(section_obj) = section {
            section_obj.ensure_multiline();
            for (name, change) in &edits.entries {
                match change {
                    Some(entry) => {
                        let wanted: Map<String, Value> = entry.clone().into_iter().collect();
                        let old = current.entries.get(name).map(|old| {
                            Value::Object(old.clone().into_iter().collect::<Map<_, _>>())
                        });
                        set_property(&section_obj, name, old.as_ref(), &Value::Object(wanted));
                    }
                    None => {
                        if let Some(prop) = section_obj.get(name) {
                            prop.remove();
                        }
                    }
                }
            }
        }
    }

    let mut rendered = root.to_string();
    if !rendered.ends_with('\n') {
        rendered.push('\n');
    }
    Ok(rendered)
}

/// Sets `key` in `object` to `new`, touching only what differs from `old`, its
/// present value, so that comments and layout inside it survive.
fn set_property(object: &CstObject, key: &str, old: Option<&Value>, new: &Value) {
    if old == Some(new) {
        return;
    }
    let Some(property) = object.get(key) else {
        object.append(key, serde_to_cst(new));
        return;
    };
    if let (Some(Value::Object(old)), Value::Object(new), Some(nested)) =
        (old, new, property.object_value())
    {
        for gone in old.keys().filter(|key| !new.contains_key(*key)) {
            if let Some(property) = nested.get(gone) {
                property.remove();
            }
        }
        for (key, value) in new {
            set_property(&nested, key, old.get(key), value);
        }
        return;
    }
    property.set_value(serde_to_cst(new));
}

fn navigate_section_cst(
    root: &CstObject,
    key_path: &[&str],
    create_missing: bool,
    agent: &str,
) -> anyhow::Result<Option<CstObject>> {
    let mut current = root.clone();
    for &segment in key_path {
        if let Some(prop) = current.get(segment) {
            let Some(obj) = prop.object_value() else {
                return Err(anyhow::Error::new(Coded::new(
                    Code::ConfigInvalid,
                    format!("{agent} config key '{segment}' must be an object"),
                )));
            };
            obj.ensure_multiline();
            current = obj;
        } else if create_missing {
            let obj = current.object_value_or_create(segment).ok_or_else(|| {
                Coded::new(
                    Code::ConfigInvalid,
                    format!("failed to create section '{segment}' in {agent} config"),
                )
            })?;
            obj.ensure_multiline();
            current = obj;
        } else {
            return Ok(None);
        }
    }
    Ok(Some(current))
}

fn extract_section(
    root: &Map<String, Value>,
    key_path: &[&str],
    agent: &str,
) -> anyhow::Result<BTreeMap<String, NativeEntry>> {
    let mut current = root;
    for &segment in key_path {
        let Some(val) = current.get(segment) else {
            return Ok(BTreeMap::new());
        };
        let Some(obj) = val.as_object() else {
            return Err(anyhow::Error::new(Coded::new(
                Code::ConfigInvalid,
                format!("{agent} config key '{segment}' must be an object"),
            )));
        };
        current = obj;
    }

    let mut entries = BTreeMap::new();
    for (name, val) in current {
        let Some(obj) = val.as_object() else {
            continue;
        };
        let map: NativeEntry = obj.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        entries.insert(name.clone(), map);
    }
    Ok(entries)
}

fn extract_opencode_legacy(
    root: &Map<String, Value>,
) -> anyhow::Result<BTreeMap<String, NativeEntry>> {
    let Some(mcp_val) = root.get("mcp") else {
        return Ok(BTreeMap::new());
    };
    let Some(mcp_obj) = mcp_val.as_object() else {
        return Err(anyhow::Error::new(Coded::new(
            Code::ConfigInvalid,
            "opencode config key 'mcp' must be an object",
        )));
    };

    let mut legacy = BTreeMap::new();
    for (name, val) in mcp_obj {
        if name == "servers" {
            continue;
        }
        if let Some(obj) = val.as_object()
            && (obj.contains_key("type") || obj.contains_key("command") || obj.contains_key("url"))
        {
            let map: NativeEntry = obj.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
            legacy.insert(name.clone(), map);
        }
    }
    Ok(legacy)
}

fn check_no_duplicate_keys(value: &AstValue<'_>, agent: &str) -> anyhow::Result<()> {
    match value {
        AstValue::Object(obj) => check_object_duplicates(obj, agent),
        AstValue::Array(arr) => {
            for elem in &arr.elements {
                check_no_duplicate_keys(elem, agent)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn check_object_duplicates(obj: &Object<'_>, agent: &str) -> anyhow::Result<()> {
    let mut seen = HashSet::new();
    for prop in &obj.properties {
        let key = prop.name.as_str();
        if !seen.insert(key.to_string()) {
            return Err(anyhow::Error::new(Coded::new(
                Code::ConfigInvalid,
                format!("duplicate key '{key}' in {agent} JSON/JSONC config"),
            )));
        }
        check_no_duplicate_keys(&prop.value, agent)?;
    }
    Ok(())
}

fn ast_to_serde(value: &AstValue<'_>) -> Value {
    match value {
        AstValue::StringLit(s) => Value::String(s.value.to_string()),
        AstValue::NumberLit(n) => serde_json::from_str(n.value).unwrap_or(Value::Null),
        AstValue::BooleanLit(b) => Value::Bool(b.value),
        AstValue::NullKeyword(_) => Value::Null,
        AstValue::Array(arr) => Value::Array(arr.elements.iter().map(ast_to_serde).collect()),
        AstValue::Object(obj) => {
            let mut map = Map::new();
            for prop in &obj.properties {
                map.insert(prop.name.as_str().to_string(), ast_to_serde(&prop.value));
            }
            Value::Object(map)
        }
    }
}

fn serde_to_cst(value: &Value) -> CstInputValue {
    match value {
        Value::Null => CstInputValue::Null,
        Value::Bool(b) => CstInputValue::Bool(*b),
        Value::Number(n) => CstInputValue::Number(n.to_string()),
        Value::String(s) => CstInputValue::String(s.clone()),
        Value::Array(items) => CstInputValue::Array(items.iter().map(serde_to_cst).collect()),
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let props = keys
                .into_iter()
                .map(|k| (k.clone(), serde_to_cst(&map[k])))
                .collect();
            CstInputValue::Object(props)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn jsonc_preserves_comments_unescaped_urls_and_migrates_opencode_v1() {
        let raw = r#"{
  // Keep this top comment!
  "$schema": "https://opencode.ai/config.json",
  "mcp": {
    // Keep sibling v2 server
    "servers": {
      "rea": {
        "type": "local",
        "command": ["npx", "rea-agents"],
        "disabled": true,
      },
    },
    "docs": {
      "type": "local",
      "command": ["npx", "-y", "@example/docs-mcp@1.0.0"],
    },
  },
}
"#;

        let parsed = parse("opencode", McpFormat::Jsonc, &["mcp", "servers"], raw).unwrap();
        assert!(parsed.entries.contains_key("rea"));
        assert!(parsed.legacy_entries.contains_key("docs"));

        let mut new_entry = NativeEntry::new();
        new_entry.insert("type".into(), json!("local"));
        new_entry.insert(
            "command".into(),
            json!([
                "npx",
                "@example/docs-mcp@1.0.0",
                "https://example.com/mcp?a=1&b=2"
            ]),
        );

        let mut edits = NativeEdits::default();
        edits.entries.insert("docs".into(), Some(new_entry));
        edits.remove_legacy.push("docs".into());

        let updated = edit(
            "opencode",
            McpFormat::Jsonc,
            &["mcp", "servers"],
            raw,
            &edits,
        )
        .unwrap();
        assert!(updated.contains("// Keep this top comment!"));
        assert!(updated.contains("// Keep sibling v2 server"));
        // Ampersands are not HTML-escaped.
        assert!(updated.contains("https://example.com/mcp?a=1&b=2"));

        let after = parse("opencode", McpFormat::Jsonc, &["mcp", "servers"], &updated).unwrap();
        assert!(after.entries.contains_key("rea"));
        assert!(after.entries.contains_key("docs"));
        assert!(after.legacy_entries.is_empty());
    }

    #[test]
    fn rejects_duplicate_keys_in_json() {
        let bad = r#"{"mcpServers": {"a": {"command": "x"}, "a": {"command": "y"}}}"#;
        let err = parse("claude", McpFormat::Json, &["mcpServers"], bad).unwrap_err();
        assert_eq!(crate::classify(&err).0, Code::ConfigInvalid);
    }

    #[test]
    fn updating_an_entry_keeps_comments_and_untouched_fields_in_it() {
        let raw = r#"{
  "mcpServers": {
    "docs": {
      // why this version
      "command": "npx",
      "args": ["-y",   "pkg@1.0.0"], // pinned
      "env": {
        // from the vault
        "KEY": "${KEY}",
        "OLD": "x"
      },
      "gone": true
    }
  }
}
"#;
        let entry = json!({
            "command": "npx",
            "args": ["-y", "pkg@1.0.0"],
            "env": { "KEY": "${KEY}", "NEW": "y" },
        });
        let mut edits = NativeEdits::default();
        edits.entries.insert(
            "docs".into(),
            Some(entry.as_object().unwrap().clone().into_iter().collect()),
        );
        let out = edit("claude", McpFormat::Jsonc, &["mcpServers"], raw, &edits).unwrap();
        for kept in [
            "// why this version",
            r#""args": ["-y",   "pkg@1.0.0"], // pinned"#,
            "// from the vault",
        ] {
            assert!(out.contains(kept), "{kept} missing from {out}");
        }
        let parsed = parse("claude", McpFormat::Json, &["mcpServers"], &out).unwrap();
        assert_eq!(json!(parsed.entries["docs"]), entry);
    }
}
