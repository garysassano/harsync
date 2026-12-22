//! Per-client MCP server validation, native field rendering, extra-option
//! merging, unmanaged-field preservation, and canonical managed hashing.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};

use crate::config::{EnvValue, McpServerConfig};
use crate::harnesses;
use crate::mcp::NativeEntry;
use crate::paths::sha256_hex;
use crate::{Code, Coded};

/// Claude Code reserved server names that Claude refuses or overrides.
const CLAUDE_RESERVED_NAMES: &[&str] = &["workspace", "claude-in-chrome", "computer-use"];

/// Environment variables Claude Code withholds from remote MCP headers/auth.
const CLAUDE_WITHHELD_REMOTE_ENVS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "AWS_BEARER_TOKEN_BEDROCK",
    "HTTPS_PROXY",
    "NPM_TOKEN",
];

/// Rendered native entry alongside hashes of any per-agent extra options written.
#[derive(Debug, Clone, PartialEq)]
pub struct RenderedEntry {
    /// Complete native fields to write (managed fields + validated per-agent options).
    pub entry: NativeEntry,
    /// Per-option SHA-256 hashes for fields originating from `options.<agent>`.
    pub option_hashes: BTreeMap<String, String>,
}

/// Validates portable server safety rules (secret handling, URL hygiene, no raw
/// interpolation inside literals) and client-specific constraints.
pub fn validate_server_for_client(
    agent: &str,
    name: &str,
    server: &McpServerConfig,
) -> anyhow::Result<()> {
    let canonical = harnesses::canonical_name(agent)
        .ok_or_else(|| Coded::new(Code::HarnessNotFound, format!("unknown harness '{agent}'")))?;

    // Validate URL hygiene when remote.
    if let Some(url) = server.url.as_deref() {
        validate_url(name, url)?;
    }

    // Validate env (including pass_env) and header values for secret safety and raw interpolation.
    let eff_env = server.effective_env();
    for (key, val) in &eff_env {
        validate_env_value(name, "env", key, val)?;
    }
    for (key, val) in &server.headers {
        validate_env_value(name, "headers", key, val)?;
    }
    if let Some(token_var) = server.bearer_token_env.as_deref() {
        validate_env_var_name(name, "bearer_token_env", token_var)?;
    }

    // Client-specific rules.
    match canonical {
        "claude" => {
            if CLAUDE_RESERVED_NAMES.contains(&name) {
                return Err(config_err(format!(
                    "mcp.{name}: '{name}' is reserved by Claude Code"
                )));
            }
            if server.url.is_some() {
                if let Some(var) = server.bearer_token_env.as_deref()
                    && CLAUDE_WITHHELD_REMOTE_ENVS.contains(&var)
                {
                    return Err(config_err(format!(
                        "mcp.{name}: Claude Code withholds {var} from remote MCP servers"
                    )));
                }
                for val in server.headers.values() {
                    if let EnvValue::FromEnv { from_env } = val
                        && CLAUDE_WITHHELD_REMOTE_ENVS.contains(&from_env.as_str())
                    {
                        return Err(config_err(format!(
                            "mcp.{name}: Claude Code withholds {from_env} from remote MCP headers"
                        )));
                    }
                }
            }
        }
        "omp" => {
            if name.len() > 100 {
                return Err(config_err(format!(
                    "mcp.{name}: OMP server names must be at most 100 characters"
                )));
            }
            for (k, v) in eff_env.iter().chain(server.headers.iter()) {
                if let EnvValue::Literal(s) = v
                    && s.starts_with('!')
                {
                    return Err(config_err(format!(
                        "mcp.{name}.{k}: OMP refuses '!'-prefixed command literals"
                    )));
                }
            }
        }
        "pi" => {
            if name.contains('.') {
                return Err(config_err(format!(
                    "mcp.{name}: Pi server names cannot contain '.'"
                )));
            }
            for (k, v) in eff_env.iter().chain(server.headers.iter()) {
                if let EnvValue::Literal(s) = v
                    && (s.starts_with('!') || s.contains("$env:"))
                {
                    return Err(config_err(format!(
                        "mcp.{name}.{k}: Pi refuses '!' or '$env:' literals"
                    )));
                }
            }
        }
        "antigravity" => {
            if server.bearer_token_env.is_some()
                || eff_env
                    .values()
                    .chain(server.headers.values())
                    .any(|v| matches!(v, EnvValue::FromEnv { .. }))
            {
                return Err(config_err(format!(
                    "mcp.{name}: Antigravity does not support environment-variable references in MCP configs"
                )));
            }
        }
        "codex" => {
            for (k, v) in &eff_env {
                if let EnvValue::FromEnv { from_env } = v
                    && k != from_env
                {
                    return Err(config_err(format!(
                        "mcp.{name}.env.{k}: Codex env_vars requires key '{k}' to match from_env '{from_env}'"
                    )));
                }
            }
        }
        "dsh"
            if name.is_empty()
                || name.len() > 32
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') =>
        {
            return Err(config_err(format!(
                "mcp.{name}: DSH server names must be 1-32 ASCII alphanumeric, '_' or '-' characters"
            )));
        }
        _ => {}
    }

    Ok(())
}

/// Checks whether two Pi server names collide under Pi's `-`/`_` normalization.
pub fn pi_server_key(name: &str) -> String {
    name.replace('-', "_")
}

/// Renders a portable [`McpServerConfig`] into `agent`'s native entry format,
/// including validated per-agent `options.<agent>`.
pub fn render_entry(
    agent: &str,
    name: &str,
    server: &McpServerConfig,
) -> anyhow::Result<RenderedEntry> {
    let canonical = harnesses::canonical_name(agent)
        .ok_or_else(|| Coded::new(Code::HarnessNotFound, format!("unknown harness '{agent}'")))?;
    validate_server_for_client(canonical, name, server)?;

    let mut entry = NativeEntry::new();
    let is_stdio = server.command.is_some();

    match canonical {
        "claude" | "omp" => {
            if is_stdio {
                entry.insert("type".into(), json!("stdio"));
                insert_stdio_standard(&mut entry, server, "${", "}");
            } else {
                entry.insert("type".into(), json!("http"));
                insert_http_standard(&mut entry, server, "url", "${", "}");
            }
        }
        "kiro" | "pi" => {
            if is_stdio {
                insert_stdio_standard(&mut entry, server, "${", "}");
            } else {
                insert_http_standard(&mut entry, server, "url", "${", "}");
            }
        }
        "antigravity" => {
            if is_stdio {
                insert_stdio_literals(&mut entry, server);
            } else {
                insert_http_literals(&mut entry, server, "serverUrl");
            }
        }
        "opencode" => {
            if is_stdio {
                entry.insert("type".into(), json!("local"));
                let mut cmd = vec![Value::String(server.command.clone().unwrap_or_default())];
                cmd.extend(server.args.iter().cloned().map(Value::String));
                entry.insert("command".into(), Value::Array(cmd));
                let eff_env = server.effective_env();
                if !eff_env.is_empty() {
                    let env_map = render_string_map(&eff_env, "{env:", "}");
                    entry.insert("environment".into(), Value::Object(env_map));
                }
            } else {
                entry.insert("type".into(), json!("remote"));
                insert_http_standard(&mut entry, server, "url", "{env:", "}");
            }
        }
        "codex" => {
            if is_stdio {
                entry.insert(
                    "command".into(),
                    Value::String(server.command.clone().unwrap_or_default()),
                );
                if !server.args.is_empty() {
                    entry.insert(
                        "args".into(),
                        Value::Array(server.args.iter().cloned().map(Value::String).collect()),
                    );
                }
                let mut literal_env = Map::new();
                let mut env_vars = Vec::new();
                for (k, v) in server.effective_env() {
                    match v {
                        EnvValue::Literal(s) => {
                            literal_env.insert(k, Value::String(s));
                        }
                        EnvValue::FromEnv { from_env } => {
                            env_vars.push(from_env);
                        }
                    }
                }
                if !literal_env.is_empty() {
                    entry.insert("env".into(), Value::Object(literal_env));
                }
                if !env_vars.is_empty() {
                    env_vars.sort();
                    env_vars.dedup();
                    entry.insert(
                        "env_vars".into(),
                        Value::Array(env_vars.into_iter().map(Value::String).collect()),
                    );
                }
            } else {
                entry.insert(
                    "url".into(),
                    Value::String(server.url.clone().unwrap_or_default()),
                );
                let mut lit_headers = Map::new();
                let mut env_headers = Map::new();
                for (k, v) in &server.headers {
                    match v {
                        EnvValue::Literal(s) => {
                            lit_headers.insert(k.clone(), Value::String(s.clone()));
                        }
                        EnvValue::FromEnv { from_env } => {
                            env_headers.insert(k.clone(), Value::String(from_env.clone()));
                        }
                    }
                }
                if !lit_headers.is_empty() {
                    entry.insert("http_headers".into(), Value::Object(lit_headers));
                }
                if !env_headers.is_empty() {
                    entry.insert("env_http_headers".into(), Value::Object(env_headers));
                }
                if let Some(var) = &server.bearer_token_env {
                    entry.insert("bearer_token_env_var".into(), Value::String(var.clone()));
                }
            }
        }
        "dsh" => {
            entry.insert("serverName".into(), Value::String(name.to_string()));
            let uses_credentials = server.bearer_token_env.is_some()
                || server
                    .effective_env()
                    .values()
                    .chain(server.headers.values())
                    .any(|v| matches!(v, EnvValue::FromEnv { .. }));
            if is_stdio {
                entry.insert("transport".into(), json!("stdio"));
                insert_stdio_standard(&mut entry, server, "${credential:", "}");
            } else {
                entry.insert("transport".into(), json!("streamable-http"));
                insert_http_standard(&mut entry, server, "url", "${credential:", "}");
            }
            if uses_credentials {
                entry.insert("expandTemplates".into(), json!(true));
            }
        }
        other => {
            return Err(config_err(format!("unsupported MCP client '{other}'")));
        }
    }

    // Apply extra per-agent `options.<agent>` if configured.
    let mut option_hashes = BTreeMap::new();
    let managed = managed_field_set(canonical);
    for (opt_agent, opt_map) in &server.options {
        if harnesses::canonical_name(opt_agent) != Some(canonical) {
            continue;
        }
        for (k, v) in opt_map {
            if managed.contains(k.as_str()) || entry.contains_key(k) {
                return Err(config_err(format!(
                    "mcp.{name}.options.{opt_agent}.{k}: cannot override managed field '{k}'"
                )));
            }
            validate_option_value(name, opt_agent, k, v)?;
            option_hashes.insert(k.clone(), canonical_value_hash(v));
            entry.insert(k.clone(), v.clone());
        }
    }

    Ok(RenderedEntry {
        entry,
        option_hashes,
    })
}

/// Merges `want` with unmanaged native fields from `current` (such as OpenCode's
/// `protocol`, Codex's `startup_timeout_sec`, or Pi/OMP's native `enabled` toggle),
/// dropping any keys listed in `prune_options`.
pub fn merge_with_unmanaged_fields(
    agent: &str,
    current: Option<&NativeEntry>,
    want: &NativeEntry,
    prune_options: &BTreeSet<String>,
) -> NativeEntry {
    let canonical = harnesses::canonical_name(agent).unwrap_or(agent);
    let managed = managed_field_set(canonical);
    let mut merged = want.clone();

    if let Some(cur) = current {
        for (k, v) in cur {
            if merged.contains_key(k) || prune_options.contains(k) {
                continue;
            }
            let preserve_native_enabled = matches!(canonical, "pi" | "omp") && k == "enabled";
            if !managed.contains(k.as_str()) || preserve_native_enabled {
                merged.insert(k.clone(), v.clone());
            }
        }
    }

    merged
}

/// Extracts and normalizes only the managed fields of `entry` for drift hashing.
///
/// Drops default values (`type: "stdio"` with `command`, `type: "http"`/`"streamable-http"`
/// with `url`, empty maps/arrays, `enabled: true`, `disabled: false`, and native `enabled`
/// on `pi`/`omp`), and lowercases header map keys so harmless formatting differences
/// never trigger false drift.
pub fn managed_entry(agent: &str, entry: &NativeEntry) -> NativeEntry {
    let canonical = harnesses::canonical_name(agent).unwrap_or(agent);
    let managed = managed_field_set(canonical);
    let has_command = entry.contains_key("command");
    let has_url = entry.contains_key("url") || entry.contains_key("serverUrl");

    let mut out = NativeEntry::new();
    for (k, v) in entry {
        if !managed.contains(k.as_str()) {
            continue;
        }
        // Preserve native enabled toggle on Pi and OMP without triggering drift.
        if matches!(canonical, "pi" | "omp") && k == "enabled" && (has_command || has_url) {
            continue;
        }
        // Drop default enabled/disabled values.
        if k == "enabled" && v == &Value::Bool(true) {
            continue;
        }
        if k == "disabled" && v == &Value::Bool(false) {
            continue;
        }
        if canonical == "dsh" && k == "expandTemplates" && v == &Value::Bool(false) {
            continue;
        }
        // Drop default transport types.
        if k == "type"
            && let Some(t) = v.as_str()
            && ((has_command && t == "stdio")
                || (has_url && matches!(t, "http" | "streamable-http")))
        {
            continue;
        }
        // Drop empty arrays and objects.
        if let Some(arr) = v.as_array()
            && arr.is_empty()
        {
            continue;
        }
        if let Some(obj) = v.as_object()
            && obj.is_empty()
        {
            continue;
        }

        // Normalize header key casing for any headers field.
        if k.to_ascii_lowercase().contains("headers")
            && let Some(obj) = v.as_object()
        {
            let mut lower = Map::new();
            let mut sorted: Vec<(&String, &Value)> = obj.iter().collect();
            sorted.sort_by_key(|a| a.0.to_ascii_lowercase());
            for (hk, hv) in sorted {
                lower.insert(hk.to_ascii_lowercase(), hv.clone());
            }
            out.insert(k.clone(), Value::Object(lower));
            continue;
        }

        out.insert(k.clone(), v.clone());
    }

    out
}

/// Computes the deterministic canonical SHA-256 hash of `entry`'s managed fields.
pub fn managed_entry_hash(agent: &str, entry: &NativeEntry) -> String {
    let normalized = managed_entry(agent, entry);
    canonical_value_hash(&Value::Object(normalized.into_iter().collect()))
}

/// Computes a deterministic SHA-256 hash of any JSON value (with sorted object keys).
pub fn canonical_value_hash(value: &Value) -> String {
    let sorted = sort_json(value);
    let bytes = serde_json::to_vec(&sorted).unwrap_or_default();
    sha256_hex(&bytes)
}

fn sort_json(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut sorted = Map::new();
            for k in keys {
                sorted.insert(k.clone(), sort_json(&map[k]));
            }
            Value::Object(sorted)
        }
        Value::Array(items) => Value::Array(items.iter().map(sort_json).collect()),
        other => other.clone(),
    }
}

/// Returns the set of managed field names for a canonical harness.
pub fn managed_field_set(canonical_agent: &str) -> BTreeSet<&'static str> {
    let fields: &[&str] = match canonical_agent {
        "claude" => &[
            "type", "command", "args", "env", "url", "headers", "disabled",
        ],
        "codex" => &[
            "command",
            "args",
            "env",
            "env_vars",
            "url",
            "http_headers",
            "env_http_headers",
            "bearer_token_env_var",
            "enabled",
            "enabled_tools",
            "disabled_tools",
        ],
        "opencode" => &[
            "type",
            "command",
            "environment",
            "url",
            "headers",
            "enabled",
            "disabled",
        ],
        "antigravity" => &["command", "args", "env", "serverUrl", "headers", "disabled"],
        "kiro" => &["command", "args", "env", "url", "headers", "disabled"],
        "pi" => &["command", "args", "env", "url", "headers", "enabled"],
        "omp" => &[
            "type", "command", "args", "env", "url", "headers", "enabled",
        ],
        "dsh" => &[
            "transport",
            "serverName",
            "command",
            "args",
            "env",
            "url",
            "headers",
            "expandTemplates",
        ],
        _ => &["type", "command", "args", "env", "url", "headers"],
    };
    fields.iter().copied().collect()
}

fn insert_stdio_standard(
    entry: &mut NativeEntry,
    server: &McpServerConfig,
    env_prefix: &str,
    env_suffix: &str,
) {
    entry.insert(
        "command".into(),
        Value::String(server.command.clone().unwrap_or_default()),
    );
    if !server.args.is_empty() {
        entry.insert(
            "args".into(),
            Value::Array(server.args.iter().cloned().map(Value::String).collect()),
        );
    }
    let eff_env = server.effective_env();
    if !eff_env.is_empty() {
        entry.insert(
            "env".into(),
            Value::Object(render_string_map(&eff_env, env_prefix, env_suffix)),
        );
    }
}

fn insert_stdio_literals(entry: &mut NativeEntry, server: &McpServerConfig) {
    entry.insert(
        "command".into(),
        Value::String(server.command.clone().unwrap_or_default()),
    );
    if !server.args.is_empty() {
        entry.insert(
            "args".into(),
            Value::Array(server.args.iter().cloned().map(Value::String).collect()),
        );
    }
    let eff_env = server.effective_env();
    if !eff_env.is_empty() {
        let mut map = Map::new();
        for (k, v) in eff_env {
            if let EnvValue::Literal(s) = v {
                map.insert(k, Value::String(s));
            }
        }
        if !map.is_empty() {
            entry.insert("env".into(), Value::Object(map));
        }
    }
}

fn insert_http_standard(
    entry: &mut NativeEntry,
    server: &McpServerConfig,
    url_key: &str,
    env_prefix: &str,
    env_suffix: &str,
) {
    entry.insert(
        url_key.into(),
        Value::String(server.url.clone().unwrap_or_default()),
    );
    let mut headers = render_string_map(&server.headers, env_prefix, env_suffix);
    if let Some(var) = &server.bearer_token_env {
        headers.insert(
            "Authorization".into(),
            Value::String(format!("Bearer {env_prefix}{var}{env_suffix}")),
        );
    }
    if !headers.is_empty() {
        entry.insert("headers".into(), Value::Object(headers));
    }
}

fn insert_http_literals(entry: &mut NativeEntry, server: &McpServerConfig, url_key: &str) {
    entry.insert(
        url_key.into(),
        Value::String(server.url.clone().unwrap_or_default()),
    );
    let mut headers = Map::new();
    for (k, v) in &server.headers {
        if let EnvValue::Literal(s) = v {
            headers.insert(k.clone(), Value::String(s.clone()));
        }
    }
    if !headers.is_empty() {
        entry.insert("headers".into(), Value::Object(headers));
    }
}

fn render_string_map(
    source: &BTreeMap<String, EnvValue>,
    prefix: &str,
    suffix: &str,
) -> Map<String, Value> {
    let mut map = Map::new();
    for (k, v) in source {
        let rendered = match v {
            EnvValue::Literal(s) => s.clone(),
            EnvValue::FromEnv { from_env } => format!("{prefix}{from_env}{suffix}"),
        };
        map.insert(k.clone(), Value::String(rendered));
    }
    map
}

/// Returns whether a key name likely holds a credential and therefore requires `from_env`.
///
/// Names of files that hold one, such as `TOKEN_FILE`, do not count.
pub fn is_sensitive_key(key: &str) -> bool {
    let name = key.to_ascii_lowercase().replace('-', "_");
    let names_a_file = ["_file", "_path", "_dir"]
        .iter()
        .any(|suffix| name.ends_with(suffix));
    !names_a_file
        && [
            "token",
            "secret",
            "password",
            "passwd",
            "passphrase",
            "apikey",
            "api_key",
            "private_key",
            "privatekey",
            "authorization",
            "bearer",
            "cookie",
            "credential",
        ]
        .iter()
        .any(|needle| name.contains(needle))
}

fn has_raw_interpolation(value: &str) -> bool {
    value.contains("${") || value.contains("{env:") || value.contains("{file:")
}

fn validate_env_var_name(server: &str, field: &str, var: &str) -> anyhow::Result<()> {
    let mut chars = var.chars();
    let ok = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !ok {
        return Err(config_err(format!(
            "mcp.{server}.{field}: invalid environment variable name '{var}'"
        )));
    }
    Ok(())
}

fn validate_env_value(
    server: &str,
    section: &str,
    key: &str,
    val: &EnvValue,
) -> anyhow::Result<()> {
    match val {
        EnvValue::FromEnv { from_env } => {
            validate_env_var_name(server, &format!("{section}.{key}"), from_env)
        }
        EnvValue::Literal(raw) => {
            if has_raw_interpolation(raw) {
                return Err(config_err(format!(
                    "mcp.{server}.{section}.{key}: use {{ from_env = \"VAR\" }} instead of raw interpolation syntax"
                )));
            }
            if is_sensitive_key(key) {
                return Err(config_err(format!(
                    "mcp.{server}.{section}.{key}: sensitive value must use {{ from_env = \"VAR\" }}, not a plaintext literal"
                )));
            }
            Ok(())
        }
    }
}

pub(crate) fn validate_url(server: &str, url: &str) -> anyhow::Result<()> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .ok_or_else(|| config_err(format!("mcp.{server}.url: must use http:// or https://")))?;
    if rest.contains('#') {
        return Err(config_err(format!(
            "mcp.{server}.url: URL fragments are not allowed"
        )));
    }
    let authority = rest.split(['/', '?']).next().unwrap_or("");
    if authority.is_empty() {
        return Err(config_err(format!(
            "mcp.{server}.url: URL must include a host"
        )));
    }
    if authority.contains('@') {
        return Err(config_err(format!(
            "mcp.{server}.url: URL userinfo/credentials are not allowed"
        )));
    }
    if let Some((_, query)) = rest.split_once('?') {
        for pair in query.split('&') {
            let param_key = pair.split('=').next().unwrap_or("");
            if is_sensitive_key(param_key) {
                return Err(config_err(format!(
                    "mcp.{server}.url: sensitive query parameter '{param_key}' is not allowed in URL"
                )));
            }
        }
    }
    Ok(())
}

fn validate_option_value(
    server: &str,
    agent: &str,
    key: &str,
    value: &Value,
) -> anyhow::Result<()> {
    if value.is_null() {
        return Err(config_err(format!(
            "mcp.{server}.options.{agent}.{key}: null values are not allowed"
        )));
    }
    if let Some(s) = value.as_str()
        && is_sensitive_key(key)
        && !is_pure_env_ref(s)
    {
        return Err(config_err(format!(
            "mcp.{server}.options.{agent}.{key}: sensitive option cannot hold a plaintext secret"
        )));
    }
    if let Some(arr) = value.as_array()
        && arr.iter().any(Value::is_object)
    {
        return Err(config_err(format!(
            "mcp.{server}.options.{agent}.{key}: arrays of objects are not supported in options"
        )));
    }
    Ok(())
}

/// Returns true if `s` is solely a native env-var reference (`${VAR}`,
/// `${credential:VAR}`, `{env:VAR}`, `$VAR`).
pub fn is_pure_env_ref(s: &str) -> bool {
    let trimmed = s.trim();
    if let Some(inner) = trimmed
        .strip_prefix("${credential:")
        .and_then(|r| r.strip_suffix('}'))
    {
        return is_env_ident(inner);
    }
    if let Some(inner) = trimmed.strip_prefix("${").and_then(|r| r.strip_suffix('}')) {
        return is_env_ident(inner);
    }
    if let Some(inner) = trimmed
        .strip_prefix("{env:")
        .and_then(|r| r.strip_suffix('}'))
    {
        return is_env_ident(inner);
    }
    if let Some(inner) = trimmed.strip_prefix('$') {
        return is_env_ident(inner);
    }
    false
}

fn is_env_ident(s: &str) -> bool {
    let mut chars = s.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn config_err(msg: String) -> anyhow::Error {
    anyhow::Error::new(Coded::new(Code::ConfigInvalid, msg))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Config;

    #[test]
    fn renders_all_eight_harnesses_correctly() {
        let cfg = Config::parse(
            r#"
[harnesses.claude]
[harnesses.codex]
[harnesses.opencode]
[harnesses.antigravity]
[harnesses.kiro]
[harnesses.pi]
[harnesses.omp]
[harnesses.dsh]

[mcp.docs]
transport = "stdio"
command = "npx"
args = ["-y", "@example/docs-mcp@1.0.0"]

[mcp.docs.options.opencode]
protocol = "legacy"

[mcp.docs.options.dsh]
startupTimeoutMs = 15000
"#,
        )
        .unwrap();
        let srv = &cfg.mcp["docs"];

        let claude = render_entry("claude", "docs", srv).unwrap();
        assert_eq!(claude.entry["type"], json!("stdio"));
        assert_eq!(claude.entry["command"], json!("npx"));

        let codex = render_entry("codex", "docs", srv).unwrap();
        assert!(!codex.entry.contains_key("type"));
        assert_eq!(codex.entry["command"], json!("npx"));

        let opencode = render_entry("opencode", "docs", srv).unwrap();
        assert_eq!(opencode.entry["type"], json!("local"));
        assert_eq!(
            opencode.entry["command"],
            json!(["npx", "-y", "@example/docs-mcp@1.0.0"])
        );
        assert_eq!(opencode.entry["protocol"], json!("legacy"));
        assert!(opencode.option_hashes.contains_key("protocol"));

        let agy = render_entry("antigravity", "docs", srv).unwrap();
        assert!(!agy.entry.contains_key("type"));

        let kiro = render_entry("kiro", "docs", srv).unwrap();
        assert!(!kiro.entry.contains_key("type"));

        let pi = render_entry("pi", "docs", srv).unwrap();
        assert!(!pi.entry.contains_key("type"));

        let omp = render_entry("omp", "docs", srv).unwrap();
        assert_eq!(omp.entry["type"], json!("stdio"));

        let dsh = render_entry("dsh", "docs", srv).unwrap();
        assert_eq!(dsh.entry["serverName"], json!("docs"));
        assert_eq!(dsh.entry["transport"], json!("stdio"));
        assert_eq!(dsh.entry["command"], json!("npx"));
        assert!(!dsh.entry.contains_key("expandTemplates"));
        assert_eq!(dsh.entry["startupTimeoutMs"], json!(15000));
        assert!(dsh.option_hashes.contains_key("startupTimeoutMs"));
    }

    #[test]
    fn renders_remote_server_and_enforces_client_rules() {
        let cfg = Config::parse(
            r#"
[harnesses.claude]
[harnesses.codex]
[harnesses.opencode]
[harnesses.kiro]
[harnesses.pi]
[harnesses.omp]

[mcp.remote]
transport = "streamable-http"
url = "https://mcp.example.com/v1"
bearer_token_env = "API_TOKEN"
"#,
        )
        .unwrap();
        let srv = &cfg.mcp["remote"];

        let claude = render_entry("claude", "remote", srv).unwrap();
        assert_eq!(claude.entry["type"], json!("http"));
        assert_eq!(
            claude.entry["headers"]["Authorization"],
            json!("Bearer ${API_TOKEN}")
        );

        let codex = render_entry("codex", "remote", srv).unwrap();
        assert_eq!(codex.entry["bearer_token_env_var"], json!("API_TOKEN"));

        let opencode = render_entry("opencode", "remote", srv).unwrap();
        assert_eq!(opencode.entry["type"], json!("remote"));
        assert_eq!(
            opencode.entry["headers"]["Authorization"],
            json!("Bearer {env:API_TOKEN}")
        );

        let dsh = render_entry("dsh", "remote", srv).unwrap();
        assert_eq!(dsh.entry["serverName"], json!("remote"));
        assert_eq!(dsh.entry["transport"], json!("streamable-http"));
        assert_eq!(dsh.entry["expandTemplates"], json!(true));
        assert_eq!(
            dsh.entry["headers"]["Authorization"],
            json!("Bearer ${credential:API_TOKEN}")
        );

        // DSH rejects server names outside [A-Za-z0-9_-]{1,32}.
        assert!(render_entry("dsh", "bad.name", srv).is_err());
        assert!(render_entry("dsh", &"a".repeat(33), srv).is_err());

        // Antigravity refuses env refs / bearer_token_env.
        assert!(render_entry("antigravity", "remote", srv).is_err());
    }

    #[test]
    fn refuses_plaintext_secrets_and_claude_reserved_names() {
        let secret_cfg = Config::parse(
            r#"
[mcp.bad]
command = "demo"
[mcp.bad.env]
API_TOKEN = "sk-plain-secret"
"#,
        )
        .unwrap();
        assert!(render_entry("claude", "bad", &secret_cfg.mcp["bad"]).is_err());

        let reserved_cfg = Config::parse(
            r#"
[mcp.workspace]
command = "demo"
"#,
        )
        .unwrap();
        assert!(render_entry("claude", "workspace", &reserved_cfg.mcp["workspace"]).is_err());
    }

    #[test]
    fn managed_entry_normalizes_defaults_and_preserves_unmanaged_fields() {
        let mut a = NativeEntry::new();
        a.insert("command".into(), json!("uvx"));
        a.insert("type".into(), json!("stdio"));
        a.insert("args".into(), json!([]));
        a.insert("disabled".into(), json!(false));

        let mut b = NativeEntry::new();
        b.insert("command".into(), json!("uvx"));
        b.insert("protocol".into(), json!("legacy")); // unmanaged

        assert_eq!(
            managed_entry_hash("opencode", &a),
            managed_entry_hash("opencode", &b)
        );

        // Native disabled = true IS drift on non-Pi/OMP clients.
        let mut disabled = b.clone();
        disabled.insert("disabled".into(), json!(true));
        assert_ne!(
            managed_entry_hash("claude", &b),
            managed_entry_hash("claude", &disabled)
        );

        // Native enabled = false on Pi does NOT drift and is preserved on merge.
        let mut pi_cur = NativeEntry::new();
        pi_cur.insert("command".into(), json!("uvx"));
        pi_cur.insert("enabled".into(), json!(false));
        let mut pi_want = NativeEntry::new();
        pi_want.insert("command".into(), json!("uvx"));
        assert_eq!(
            managed_entry_hash("pi", &pi_cur),
            managed_entry_hash("pi", &pi_want)
        );
        let merged = merge_with_unmanaged_fields("pi", Some(&pi_cur), &pi_want, &BTreeSet::new());
        assert_eq!(merged["enabled"], json!(false));
    }

    #[test]
    fn sensitive_keys_cover_credentials_but_not_their_files() {
        for key in [
            "API_TOKEN",
            "X-Api-Key",
            "SSH_PRIVATE_KEY",
            "KEY_PASSPHRASE",
            "Cookie",
            "Proxy-Authorization",
        ] {
            assert!(is_sensitive_key(key), "{key}");
        }
        for key in [
            "TOKEN_FILE",
            "GOOGLE_CREDENTIALS_PATH",
            "LOG_LEVEL",
            "KEYBOARD",
        ] {
            assert!(!is_sensitive_key(key), "{key}");
        }
    }
}
