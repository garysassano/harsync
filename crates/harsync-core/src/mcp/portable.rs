//! Reading and writing the portable `mcp.json` format (`{"mcpServers": {...}}`)
//! used by Agent Plugins, `mcpfs` and generic MCP clients.

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::config::{Config, EnvValue, McpServerConfig, McpTransport};
use crate::lockfile::{LockfileSet, resolve_effective_mcp_servers};
use crate::mcp::redact::{mask_secret_args, mask_url};
use crate::mcp::render::{is_sensitive_key, validate_server_for_client, validate_url};
use crate::{Code, Coded};

/// Exports effective MCP servers as `mcp.json`, all of them or only `only_names`.
///
/// Environment references are rendered as `${VAR}` and never expanded to live
/// secret values; plaintext secrets in sensitive keys are rejected.
pub fn export_portable_mcp_json(config: &Config, only_names: &[String]) -> anyhow::Result<Value> {
    let locks = LockfileSet::load_for_config(config)?;
    let effective = resolve_effective_mcp_servers(config, &locks)?;
    if let Some(unknown) = only_names
        .iter()
        .find(|name| !effective.contains_key(*name))
    {
        return Err(anyhow::Error::new(
            Coded::new(
                Code::ConfigInvalid,
                format!("unknown MCP server '{unknown}'"),
            )
            .with("server", unknown.as_str()),
        ));
    }

    let mut servers = Map::new();
    for (name, eff) in &effective {
        if only_names.is_empty() || only_names.contains(name) {
            // Rejects plaintext secrets in sensitive env and header keys.
            validate_server_for_client("claude", name, &eff.server)?;
            servers.insert(name.clone(), render_portable_server(&eff.server));
        }
    }
    Ok(json!({ "mcpServers": servers }))
}

fn render_portable_server(server: &McpServerConfig) -> Value {
    let render_map = |map: &BTreeMap<String, EnvValue>| -> Map<String, Value> {
        map.iter()
            .map(|(key, value)| {
                let text = match value {
                    EnvValue::Literal(text) => text.clone(),
                    EnvValue::FromEnv { from_env } => format!("${{{from_env}}}"),
                };
                (key.clone(), Value::String(text))
            })
            .collect()
    };
    let mut entry = Map::new();
    if let Some(command) = &server.command {
        entry.insert("command".into(), json!(command));
        if !server.args.is_empty() {
            entry.insert("args".into(), json!(server.args));
        }
        let env = render_map(&server.effective_env());
        if !env.is_empty() {
            entry.insert("env".into(), Value::Object(env));
        }
    } else if let Some(url) = &server.url {
        entry.insert("type".into(), json!("http"));
        entry.insert("url".into(), json!(url));
        let mut headers = render_map(&server.headers);
        if let Some(var) = &server.bearer_token_env {
            headers.insert("Authorization".into(), json!(format!("Bearer ${{{var}}}")));
        }
        if !headers.is_empty() {
            entry.insert("headers".into(), Value::Object(headers));
        }
    }
    Value::Object(entry)
}

/// Fields [`parse_portable_server`] understands.
const KNOWN_FIELDS: &[&str] = &["type", "command", "args", "env", "url", "headers"];

/// Reads one server of an `mcp.json` file, or says why harsync cannot express it.
///
/// `${VAR}` and `${env:VAR}` become references to the variable, and an
/// `Authorization: Bearer ${VAR}` header becomes `bearer_token_env`.
pub(crate) fn parse_portable_server(entry: &Value) -> Result<McpServerConfig, String> {
    let entry = entry
        .as_object()
        .ok_or("server definition must be a JSON object")?;
    let text = |field: &str| match entry.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(format!("'{field}' must be a string")),
    };
    let kind = text("type")?;
    let command = text("command")?;
    let url = text("url")?;
    let transport = match (kind.as_deref(), &command, &url) {
        (Some("sse"), ..) => return Err("legacy sse transport is not portable".into()),
        (None | Some("stdio"), Some(_), _) => McpTransport::Stdio,
        (None | Some("http" | "streamable-http"), _, Some(_)) => McpTransport::StreamableHttp,
        (None, None, None) => return Err("has neither 'command' nor 'url'".into()),
        (Some("stdio"), ..) => return Err("stdio server without 'command'".into()),
        (Some("http" | "streamable-http"), ..) => return Err("HTTP server without 'url'".into()),
        (Some(other), ..) => return Err(format!("unsupported transport '{other}'")),
    };

    let mut server = McpServerConfig {
        transport: Some(transport),
        ..Default::default()
    };
    if transport == McpTransport::Stdio {
        server.command = command;
        server.args = match entry.get("args") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(args)) => args
                .iter()
                .map(|arg| scalar_text(arg).ok_or("'args' must be a list of strings"))
                .collect::<Result<_, _>>()?,
            Some(_) => return Err("'args' must be a list of strings".into()),
        };
        server.env = parse_value_map(entry, "env")?;
    } else {
        server.url = url;
        server.headers = parse_value_map(entry, "headers")?;
        let bearer = server.headers.iter().find_map(|(key, value)| {
            let EnvValue::Literal(text) = value else {
                return None;
            };
            let var = env_reference(text.strip_prefix("Bearer ")?)?;
            key.eq_ignore_ascii_case("authorization")
                .then(|| (key.clone(), var.to_string()))
        });
        if let Some((key, var)) = bearer {
            server.headers.remove(&key);
            server.bearer_token_env = Some(var);
        }
    }
    Ok(server)
}

fn parse_value_map(
    entry: &Map<String, Value>,
    field: &str,
) -> Result<BTreeMap<String, EnvValue>, String> {
    let map = match entry.get(field) {
        None | Some(Value::Null) => return Ok(BTreeMap::new()),
        Some(Value::Object(map)) => map,
        Some(_) => return Err(format!("'{field}' must be an object")),
    };
    map.iter()
        .map(|(key, value)| {
            let text =
                scalar_text(value).ok_or_else(|| format!("'{field}.{key}' must be a string"))?;
            let value = match env_reference(&text) {
                Some(var) => EnvValue::FromEnv {
                    from_env: var.to_string(),
                },
                None => EnvValue::Literal(text),
            };
            Ok((key.clone(), value))
        })
        .collect()
}

/// Numbers and booleans are common where only strings are allowed, as in `"PORT": 8080`.
fn scalar_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(_) | Value::Bool(_) => Some(value.to_string()),
        _ => None,
    }
}

/// The variable of a value that is nothing but `${VAR}`, `${env:VAR}` or `{env:VAR}`.
fn env_reference(text: &str) -> Option<&str> {
    let var = ["${env:", "${", "{env:"]
        .iter()
        .find_map(|prefix| text.strip_prefix(prefix))?
        .strip_suffix('}')?;
    let is_name = !var.is_empty() && var.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    is_name.then_some(var)
}

/// Result of [`import_portable_mcp_json`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ImportedServers {
    /// `[mcp.<name>]` tables to paste into `config.toml`.
    pub toml: String,
    /// What was left out or needs attention.
    pub warnings: Vec<String>,
}

/// Converts an `mcp.json` file, or an OpenCode config, into `[mcp.<name>]` TOML.
///
/// Credentials in plain text are not copied. In `env` and `headers` a reference
/// to an environment variable takes their place, elsewhere a placeholder.
pub fn import_portable_mcp_json(raw: &str) -> anyhow::Result<ImportedServers> {
    let document: Value =
        jsonc_parser::parse_to_serde_value(raw, &Default::default()).map_err(|err| {
            Coded::new(
                Code::ConfigInvalid,
                format!("invalid JSON/JSONC in mcp.json: {err}"),
            )
        })?;
    let (servers, is_opencode) = match (
        document.get("mcpServers").and_then(Value::as_object),
        document.pointer("/mcp/servers").and_then(Value::as_object),
    ) {
        (Some(servers), _) => (servers, false),
        (None, Some(servers)) => (servers, true),
        (None, None) => {
            return Err(anyhow::Error::new(Coded::new(
                Code::ConfigInvalid,
                "expected top-level \"mcpServers\" object in mcp.json",
            )));
        }
    };

    let mut mcp = BTreeMap::new();
    let mut warnings = Vec::new();
    for (name, entry) in servers {
        let entry = normalize(entry, is_opencode);
        let mut server = match parse_portable_server(&entry) {
            Ok(server) => server,
            Err(reason) => {
                warnings.push(format!("{name}: skipped, {reason}"));
                continue;
            }
        };
        for field in entry.as_object().into_iter().flat_map(Map::keys) {
            if !KNOWN_FIELDS.contains(&field.as_str()) {
                warnings.push(format!("{name}: left out '{field}'"));
            }
        }
        tidy(&mut server);
        withhold_secrets(name, &mut server, &mut warnings);
        mcp.insert(name, server);
    }

    #[derive(Serialize)]
    struct Document<'a> {
        mcp: BTreeMap<&'a String, McpServerConfig>,
    }
    let toml = if mcp.is_empty() {
        String::new()
    } else {
        toml::to_string_pretty(&Document { mcp })
            .map_err(|err| Coded::wrap(Code::Other, "serializing imported MCP TOML", err.into()))?
    };
    Ok(ImportedServers { toml, warnings })
}

/// Renames fields of client dialects to their `mcp.json` names.
fn normalize(entry: &Value, is_opencode: bool) -> Value {
    let mut entry = entry.clone();
    let Some(map) = entry.as_object_mut() else {
        return entry;
    };
    if !map.contains_key("url")
        && let Some(url) = map.remove("serverUrl")
    {
        map.insert("url".into(), url);
    }
    if is_opencode {
        // The transport follows from `command` or `url`.
        map.remove("type");
        if let Some(env) = map.remove("environment") {
            map.insert("env".into(), env);
        }
        if let Some(Value::Array(words)) = map.get("command") {
            let mut words = words.clone().into_iter();
            if let Some(program) = words.next() {
                map.insert("command".into(), program);
                map.insert("args".into(), words.collect());
            }
        }
    }
    entry
}

/// Drops what harsync infers, and shortens `A = { from_env = "A" }` to `pass_env`.
fn tidy(server: &mut McpServerConfig) {
    server.transport = None;
    server.env.retain(|key, value| {
        let is_same = matches!(value, EnvValue::FromEnv { from_env } if from_env == key);
        if is_same {
            server.pass_env.push(key.clone());
        }
        !is_same
    });
}

fn withhold_secrets(name: &str, server: &mut McpServerConfig, warnings: &mut Vec<String>) {
    let mut note = |field: &str, var: &str| {
        warnings.push(format!(
            "{name}: did not copy the credential in {field}; set the environment variable {var} to it"
        ));
    };
    let is_secret = |key: &str, value: &EnvValue| {
        is_sensitive_key(key) && matches!(value, EnvValue::Literal(_))
    };

    server.env.retain(|key, value| {
        let withhold = is_secret(key, value);
        if withhold {
            note(&format!("env.{key}"), key);
            server.pass_env.push(key.clone());
        }
        !withhold
    });
    server.pass_env.sort();

    let mut bearer = None;
    server.headers.retain(|key, value| {
        let is_bearer = key.eq_ignore_ascii_case("authorization")
            && matches!(value, EnvValue::Literal(text) if text.starts_with("Bearer "));
        if is_bearer {
            let var = variable_name(&[name, "token"]);
            note(&format!("headers.{key}"), &var);
            bearer = Some(var);
        } else if is_secret(key, value) {
            let var = variable_name(&[name, key]);
            note(&format!("headers.{key}"), &var);
            *value = EnvValue::FromEnv { from_env: var };
        }
        !is_bearer
    });
    server.bearer_token_env = server.bearer_token_env.take().or(bearer);

    for arg in mask_secret_args(&mut server.args) {
        warnings.push(format!(
            "{name}: did not copy the credential in argument '{arg}'; fill it in or pass it another way"
        ));
    }
    if let Some(url) = &mut server.url
        && let Err(err) = validate_url(name, url)
    {
        *url = mask_url(url);
        warnings.push(format!("{err:#}; fix it before use"));
    }
}

/// An environment variable name made of `parts`, such as `MY_SERVER_TOKEN`.
fn variable_name(parts: &[&str]) -> String {
    let name: String = parts
        .join("_")
        .chars()
        .map(|c| match c.to_ascii_uppercase() {
            c if c.is_ascii_alphanumeric() => c,
            _ => '_',
        })
        .collect();
    if name.starts_with(|c: char| c.is_ascii_digit()) {
        format!("_{name}")
    } else {
        name
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_uses_env_refs_and_imports_back() {
        let cfg = Config::parse(
            r#"
[harnesses]
claude = true

[mcp.docs]
command = "npx"
args = ["-y", "@example/docs-mcp@1.0.0"]
pass_env = ["DOCS_API_KEY"]
env = { LOG_LEVEL = "info", RENAMED = { from_env = "SOURCE" } }

[mcp.remote]
url = "https://mcp.example.com/v1"
bearer_token_env = "REMOTE_TOKEN"
"#,
        )
        .unwrap();
        let exported = export_portable_mcp_json(&cfg, &[]).unwrap();
        let servers = &exported["mcpServers"];
        assert_eq!(servers["docs"]["env"]["DOCS_API_KEY"], "${DOCS_API_KEY}");
        assert_eq!(
            servers["remote"]["headers"]["Authorization"],
            "Bearer ${REMOTE_TOKEN}"
        );

        let filtered = export_portable_mcp_json(&cfg, &["docs".into()]).unwrap();
        assert!(filtered["mcpServers"].get("remote").is_none());
        assert!(export_portable_mcp_json(&cfg, &["nope".into()]).is_err());

        let imported = import_portable_mcp_json(&exported.to_string()).unwrap();
        assert!(imported.warnings.is_empty(), "{:?}", imported.warnings);
        assert_eq!(Config::parse(&imported.toml).unwrap().mcp, cfg.mcp);
    }

    #[test]
    fn import_reports_what_it_leaves_out() {
        let imported = import_portable_mcp_json(
            r#"{ "mcpServers": {
                "ok": { "command": "x", "args": ["-p", 80], "env": { "PORT": 8080 }, "timeout": 5 },
                "empty": {},
                "old": { "type": "sse", "url": "https://a.example" },
                "bad": { "command": "x", "args": [{}] }
            } }"#,
        )
        .unwrap();
        let config = Config::parse(&imported.toml).unwrap();
        assert_eq!(config.mcp.len(), 1);
        assert_eq!(config.mcp["ok"].args, ["-p", "80"]);
        let warnings = imported.warnings.join("\n");
        for expected in [
            "ok: left out 'timeout'",
            "empty: skipped",
            "old: skipped",
            "bad: skipped",
        ] {
            assert!(warnings.contains(expected), "{expected}: {warnings}");
        }
    }

    #[test]
    fn import_never_outputs_plaintext_credentials() {
        let imported = import_portable_mcp_json(
            r#"{ "mcpServers": {
                "a": { "command": "x", "args": ["--api-key", "s3cret", "--token=s3cret"],
                       "env": { "API_TOKEN": "s3cret" } },
                "my-srv": { "url": "https://a.example/?token=s3cret",
                       "headers": { "authorization": "Bearer s3cret", "X-Api-Key": "s3cret" } }
            } }"#,
        )
        .unwrap();
        assert!(!format!("{imported:?}").contains("s3cret"), "{imported:?}");
        assert_eq!(imported.warnings.len(), 6);
        let config = Config::parse(&imported.toml).unwrap();
        assert_eq!(config.mcp["a"].pass_env, ["API_TOKEN"]);
        let remote = &config.mcp["my-srv"];
        assert_eq!(remote.bearer_token_env.as_deref(), Some("MY_SRV_TOKEN"));
        assert_eq!(
            remote.headers["X-Api-Key"],
            EnvValue::FromEnv {
                from_env: "MY_SRV_X_API_KEY".into()
            }
        );
    }

    #[test]
    fn import_reads_opencode_configs() {
        let imported = import_portable_mcp_json(
            r#"{ "mcp": { "servers": {
                "local": { "type": "local", "command": ["npx", "-y", "pkg"], "environment": { "A": "{env:A}" } },
                "remote": { "type": "remote", "url": "https://a.example" }
            } } }"#,
        )
        .unwrap();
        assert!(imported.warnings.is_empty(), "{:?}", imported.warnings);
        let config = Config::parse(&imported.toml).unwrap();
        assert_eq!(config.mcp["local"].args, ["-y", "pkg"]);
        assert_eq!(config.mcp["local"].pass_env, ["A"]);
        assert_eq!(
            config.mcp["remote"].url.as_deref(),
            Some("https://a.example")
        );
    }
}
