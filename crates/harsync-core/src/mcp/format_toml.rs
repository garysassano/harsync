//! Comment- and layout-preserving TOML reader/writer for Codex `[mcp_servers.<name>]`.

use std::collections::BTreeMap;

use serde_json::Value;
use toml_edit::{Array, DocumentMut, InlineTable, Item, Table, Value as TomlValue};

use crate::harnesses::McpFormat;
use crate::mcp::{NativeDoc, NativeEdits, NativeEntry};
use crate::{Code, Coded};

/// Parses a TOML MCP configuration document (e.g. `~/.codex/config.toml`),
/// failing closed on invalid syntax, inline/dotted `mcp_servers`, or
/// array-of-tables `[[mcp_servers.x]]`.
pub fn parse(agent: &str, key_path: &[&str], raw: &str) -> anyhow::Result<NativeDoc> {
    if raw.trim().is_empty() {
        return Ok(NativeDoc {
            agent: agent.to_string(),
            format: McpFormat::Toml,
            entries: BTreeMap::new(),
            legacy_entries: BTreeMap::new(),
        });
    }

    let doc: DocumentMut = raw.parse().map_err(|err| {
        anyhow::Error::new(Coded::new(
            Code::ConfigInvalid,
            format!("invalid TOML in {agent} config: {err}"),
        ))
    })?;

    let section_key = key_path.first().copied().unwrap_or("mcp_servers");
    let mut entries = BTreeMap::new();

    if let Some(section_item) = doc.get(section_key) {
        let Some(section_table) = section_item.as_table() else {
            return Err(anyhow::Error::new(Coded::new(
                Code::ConfigInvalid,
                format!(
                    "{agent} TOML '{section_key}' must be a standard table (not an inline table or array)"
                ),
            )));
        };
        if section_table.is_dotted() {
            return Err(anyhow::Error::new(Coded::new(
                Code::ConfigInvalid,
                format!("{agent} TOML '{section_key}' cannot use dotted-key table syntax"),
            )));
        }

        for (name, item) in section_table.iter() {
            if item.is_array_of_tables() {
                return Err(anyhow::Error::new(Coded::new(
                    Code::ConfigInvalid,
                    format!(
                        "{agent} TOML '[[{section_key}.{name}]]' array-of-tables is not supported"
                    ),
                )));
            }
            let Some(table) = item.as_table_like() else {
                return Err(anyhow::Error::new(Coded::new(
                    Code::ConfigInvalid,
                    format!("{agent} TOML '{section_key}.{name}' must be a table"),
                )));
            };
            entries.insert(name.to_string(), table_like_to_entry(table)?);
        }
    }

    Ok(NativeDoc {
        agent: agent.to_string(),
        format: McpFormat::Toml,
        entries,
        legacy_entries: BTreeMap::new(),
    })
}

/// Applies `edits` to a TOML document using `toml_edit`, preserving comments,
/// CRLF vs LF line endings, unrelated tables, and table positions.
pub fn edit(
    agent: &str,
    key_path: &[&str],
    raw: &str,
    edits: &NativeEdits,
) -> anyhow::Result<String> {
    // Validate up front before mutating.
    let _ = parse(agent, key_path, raw)?;

    let use_crlf = raw.contains("\r\n");
    let normalized_in = if use_crlf {
        raw.replace("\r\n", "\n")
    } else {
        raw.to_string()
    };

    let mut doc: DocumentMut = normalized_in.parse().map_err(|err| {
        anyhow::Error::new(Coded::new(
            Code::ConfigInvalid,
            format!("invalid TOML in {agent} config: {err}"),
        ))
    })?;

    let section_key = key_path.first().copied().unwrap_or("mcp_servers");

    if !edits.entries.is_empty() {
        let needs_section = edits.entries.values().any(Option::is_some);
        if !doc.contains_key(section_key) && needs_section {
            let mut parent = Table::new();
            parent.set_implicit(true);
            doc.insert(section_key, Item::Table(parent));
        }

        if let Some(section_table) = doc.get_mut(section_key).and_then(Item::as_table_mut) {
            section_table.set_implicit(true);
            for (name, change) in &edits.entries {
                match change {
                    Some(entry) => {
                        let new_table = entry_to_toml_table(entry)?;
                        if let Some(existing) = section_table.get_mut(name) {
                            // Keep existing leading decor (comments above the table header).
                            let prev_prefix = existing
                                .as_table()
                                .and_then(|t| t.decor().prefix().and_then(|r| r.as_str()))
                                .map(str::to_string);
                            let mut replaced = new_table;
                            if let Some(prefix) = prev_prefix {
                                replaced.decor_mut().set_prefix(prefix);
                            }
                            *existing = Item::Table(replaced);
                        } else {
                            section_table.insert(name, Item::Table(new_table));
                        }
                    }
                    None => {
                        section_table.remove(name);
                    }
                }
            }
        }
    }

    let mut out = doc.to_string();
    // Avoid growing trailing blank lines across remove/add cycles.
    while out.ends_with("\n\n") {
        out.pop();
    }
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    if use_crlf {
        out = out.replace('\n', "\r\n");
    }
    Ok(out)
}

fn table_like_to_entry(table: &dyn toml_edit::TableLike) -> anyhow::Result<NativeEntry> {
    let mut entry = NativeEntry::new();
    for (k, item) in table.iter() {
        entry.insert(k.to_string(), item_to_json(item)?);
    }
    Ok(entry)
}

fn item_to_json(item: &Item) -> anyhow::Result<Value> {
    match item {
        Item::Value(v) => toml_value_to_json(v),
        Item::Table(t) => {
            let mut map = serde_json::Map::new();
            for (k, v) in t.iter() {
                map.insert(k.to_string(), item_to_json(v)?);
            }
            Ok(Value::Object(map))
        }
        Item::ArrayOfTables(arr) => {
            let mut out = Vec::new();
            for t in arr.iter() {
                let mut map = serde_json::Map::new();
                for (k, v) in t.iter() {
                    map.insert(k.to_string(), item_to_json(v)?);
                }
                out.push(Value::Object(map));
            }
            Ok(Value::Array(out))
        }
        Item::None => Ok(Value::Null),
    }
}

fn toml_value_to_json(val: &TomlValue) -> anyhow::Result<Value> {
    Ok(match val {
        TomlValue::String(s) => Value::String(s.value().clone()),
        TomlValue::Integer(i) => Value::Number((*i.value()).into()),
        TomlValue::Float(f) => serde_json::Number::from_f64(*f.value())
            .map(Value::Number)
            .unwrap_or(Value::Null),
        TomlValue::Boolean(b) => Value::Bool(*b.value()),
        TomlValue::Datetime(dt) => Value::String(dt.value().to_string()),
        TomlValue::Array(arr) => {
            let mut out = Vec::new();
            for elem in arr.iter() {
                out.push(toml_value_to_json(elem)?);
            }
            Value::Array(out)
        }
        TomlValue::InlineTable(t) => {
            let mut map = serde_json::Map::new();
            for (k, v) in t.iter() {
                map.insert(k.to_string(), toml_value_to_json(v)?);
            }
            Value::Object(map)
        }
    })
}

fn entry_to_toml_table(entry: &NativeEntry) -> anyhow::Result<Table> {
    let mut table = Table::new();
    for (k, v) in entry {
        match v {
            Value::Object(map) => {
                let mut inline = InlineTable::new();
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                for mk in keys {
                    inline.insert(mk, json_to_toml_value(&map[mk])?);
                }
                table.insert(k, Item::Value(TomlValue::InlineTable(inline)));
            }
            other => {
                table.insert(k, Item::Value(json_to_toml_value(other)?));
            }
        }
    }
    Ok(table)
}

fn json_to_toml_value(val: &Value) -> anyhow::Result<TomlValue> {
    match val {
        Value::Bool(b) => Ok(TomlValue::from(*b)),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(TomlValue::from(i))
            } else if let Some(f) = n.as_f64() {
                Ok(TomlValue::from(f))
            } else {
                Err(anyhow::Error::new(Coded::new(
                    Code::ConfigInvalid,
                    format!("unsupported TOML number: {n}"),
                )))
            }
        }
        Value::String(s) => Ok(TomlValue::from(s.as_str())),
        Value::Array(items) => {
            let mut arr = Array::new();
            for elem in items {
                arr.push(json_to_toml_value(elem)?);
            }
            Ok(TomlValue::Array(arr))
        }
        Value::Object(map) => {
            let mut inline = InlineTable::new();
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for k in keys {
                inline.insert(k, json_to_toml_value(&map[k])?);
            }
            Ok(TomlValue::InlineTable(inline))
        }
        Value::Null => Err(anyhow::Error::new(Coded::new(
            Code::ConfigInvalid,
            "TOML does not support null values",
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn toml_preserves_comments_crlf_and_avoids_growing_blank_lines() {
        let raw = "# Top comment\r\nmodel = \"o3\"\r\n\r\n# Keep disabled server\r\n[mcp_servers.awsknowledge]\r\nurl = \"https://knowledge-mcp.global.api.aws\"\r\nenabled = false\r\n";

        let mut entry = NativeEntry::new();
        entry.insert("command".into(), json!("uvx"));
        entry.insert("args".into(), json!(["mcp-proxy-for-aws-cli==2.0.0"]));

        let mut add = NativeEdits::default();
        add.entries.insert("aws-mcp".into(), Some(entry.clone()));
        let after_add = edit("codex", &["mcp_servers"], raw, &add).unwrap();
        assert!(after_add.contains("\r\n"));
        assert!(after_add.contains("# Top comment"));
        assert!(after_add.contains("# Keep disabled server"));
        assert!(after_add.contains("[mcp_servers.aws-mcp]"));

        // Remove then re-add should not grow trailing blank lines.
        let mut remove = NativeEdits::default();
        remove.entries.insert("aws-mcp".into(), None);
        let after_rm = edit("codex", &["mcp_servers"], &after_add, &remove).unwrap();
        let after_readd = edit("codex", &["mcp_servers"], &after_rm, &add).unwrap();
        assert!(!after_readd.ends_with("\r\n\r\n"));

        let parsed = parse("codex", &["mcp_servers"], &after_readd).unwrap();
        assert_eq!(parsed.entries["aws-mcp"], entry);
        assert!(parsed.entries.contains_key("awsknowledge"));
    }

    #[test]
    fn toml_rejects_array_of_tables_and_inline_mcp_servers() {
        let aot = "[[mcp_servers.bad]]\ncommand = \"x\"\n";
        assert!(parse("codex", &["mcp_servers"], aot).is_err());

        let inline = "mcp_servers = { bad = { command = \"x\" } }\n";
        assert!(parse("codex", &["mcp_servers"], inline).is_err());
    }
}
