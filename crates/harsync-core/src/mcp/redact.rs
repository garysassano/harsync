//! Secret redaction for MCP diffs, bundle diffs, and terminal/JSON output.
//!
//! Never emits raw credential values: bundle/plan diffs name changed fields only,
//! and entry diffs mask sensitive values with `••••` (appending `*` when a
//! masked value rotated between `old` and `new`) while leaving pure env-var
//! references visible.

use std::collections::BTreeSet;

use serde_json::{Map, Value};

use crate::mcp::NativeEntry;
use crate::mcp::render::{is_pure_env_ref, is_sensitive_key};

const MASK: &str = "••••";
const ROTATED_MASK: &str = "••••*";

/// CLI flags whose following argument carries a secret.
const SECRET_FLAGS: &[&str] = &[
    "--api-key",
    "--apikey",
    "--token",
    "--secret",
    "--password",
    "--auth",
    "--bearer",
    "-u",
    "--user",
];

/// Summarizes which top-level fields differ between two MCP entries without
/// printing any field values (suitable for bundle and plan diffs).
pub fn describe_field_diff(old: &NativeEntry, new: &NativeEntry) -> String {
    let mut keys = BTreeSet::new();
    keys.extend(old.keys().cloned());
    keys.extend(new.keys().cloned());

    let mut changed = Vec::new();
    for key in keys {
        if old.get(&key) != new.get(&key) {
            changed.push(key);
        }
    }

    if changed.is_empty() {
        "configuration updated".to_string()
    } else {
        format!("changed: {}", changed.join(", "))
    }
}

/// Redacts a pair of `(old, new)` MCP entries for safe human or JSON diff output.
///
/// Pure env-var references (`${VAR}`, `{env:VAR}`) stay visible; sensitive keys,
/// secret CLI arguments, and URL userinfo/query/token segments are replaced with
/// `••••`, or `••••*` when the underlying masked value actually changed.
pub fn redact_entry_pair(
    old: Option<&NativeEntry>,
    new: Option<&NativeEntry>,
) -> (Option<NativeEntry>, Option<NativeEntry>) {
    let mut keys = BTreeSet::new();
    if let Some(o) = old {
        keys.extend(o.keys().cloned());
    }
    if let Some(n) = new {
        keys.extend(n.keys().cloned());
    }

    let mut out_old = old.map(|_| NativeEntry::new());
    let mut out_new = new.map(|_| NativeEntry::new());

    for key in keys {
        let ov = old.and_then(|m| m.get(&key));
        let nv = new.and_then(|m| m.get(&key));
        let (ro, rn) = redact_field_pair(&key, ov, nv);
        if let (Some(map), Some(val)) = (&mut out_old, ro) {
            map.insert(key.clone(), val);
        }
        if let (Some(map), Some(val)) = (&mut out_new, rn) {
            map.insert(key.clone(), val);
        }
    }

    (out_old, out_new)
}

fn redact_field_pair(
    key: &str,
    old: Option<&Value>,
    new: Option<&Value>,
) -> (Option<Value>, Option<Value>) {
    let lower = key.to_ascii_lowercase();
    let key_is_secret_map = matches!(
        lower.as_str(),
        "env" | "environment" | "headers" | "http_headers"
    );

    if key_is_secret_map {
        return redact_map_pair(old, new);
    }

    if lower == "args" || lower == "command" {
        return (old.map(redact_args_value), new.map(redact_args_value));
    }

    if lower == "url" || lower == "serverurl" {
        return (old.map(redact_url_value), new.map(redact_url_value));
    }

    if is_sensitive_key(key) || lower.contains("bearer") || lower.contains("cookie") {
        let rotated = old != new && old.is_some() && new.is_some();
        return (
            old.map(|v| mask_scalar(v, false)),
            new.map(|v| mask_scalar(v, rotated)),
        );
    }

    (old.cloned(), new.cloned())
}

fn redact_map_pair(old: Option<&Value>, new: Option<&Value>) -> (Option<Value>, Option<Value>) {
    let o_obj = old.and_then(Value::as_object);
    let n_obj = new.and_then(Value::as_object);
    let mut keys = BTreeSet::new();
    if let Some(m) = o_obj {
        keys.extend(m.keys().cloned());
    }
    if let Some(m) = n_obj {
        keys.extend(m.keys().cloned());
    }

    let mut ro = o_obj.map(|_| Map::new());
    let mut rn = n_obj.map(|_| Map::new());

    for k in keys {
        let ov = o_obj.and_then(|m| m.get(&k));
        let nv = n_obj.and_then(|m| m.get(&k));
        let rotated = ov != nv && ov.is_some() && nv.is_some();
        if let (Some(map), Some(v)) = (&mut ro, ov) {
            map.insert(k.clone(), mask_scalar(v, false));
        }
        if let (Some(map), Some(v)) = (&mut rn, nv) {
            map.insert(k.clone(), mask_scalar(v, rotated));
        }
    }

    (ro.map(Value::Object), rn.map(Value::Object))
}

fn mask_scalar(val: &Value, rotated: bool) -> Value {
    if let Some(s) = val.as_str() {
        if is_pure_env_ref(s) {
            return Value::String(s.to_string());
        }
        if let Some(rest) = s.strip_prefix("Bearer ")
            && is_pure_env_ref(rest)
        {
            return Value::String(s.to_string());
        }
    }
    Value::String(if rotated { ROTATED_MASK } else { MASK }.to_string())
}

fn redact_args_value(val: &Value) -> Value {
    let Some(arr) = val.as_array() else {
        return val.clone();
    };
    let mut out = Vec::with_capacity(arr.len());
    let mut mask_next = false;

    for item in arr {
        let Some(s) = item.as_str() else {
            out.push(item.clone());
            mask_next = false;
            continue;
        };
        if mask_next {
            out.push(mask_scalar(item, false));
            mask_next = false;
            continue;
        }
        if SECRET_FLAGS.contains(&s) {
            out.push(Value::String(s.to_string()));
            mask_next = true;
            continue;
        }
        if let Some((flag, value)) = s.split_once('=')
            && (SECRET_FLAGS.contains(&flag) || is_sensitive_key(flag))
        {
            let masked = if is_pure_env_ref(value) { value } else { MASK };
            out.push(Value::String(format!("{flag}={masked}")));
            continue;
        }
        if s.starts_with("http://") || s.starts_with("https://") {
            out.push(Value::String(mask_url(s)));
            continue;
        }
        out.push(Value::String(s.to_string()));
    }
    Value::Array(out)
}

fn redact_url_value(val: &Value) -> Value {
    match val.as_str() {
        Some(s) => Value::String(mask_url(s)),
        None => val.clone(),
    }
}

/// Scrubs userinfo, query strings, fragments, and long token-like path segments from URLs.
pub fn mask_url(url: &str) -> String {
    let (scheme, rest) = if let Some(r) = url.strip_prefix("https://") {
        ("https://", r)
    } else if let Some(r) = url.strip_prefix("http://") {
        ("http://", r)
    } else {
        return url.to_string();
    };

    let (without_frag, has_frag) = match rest.split_once('#') {
        Some((before, _)) => (before, true),
        None => (rest, false),
    };
    let (without_query, has_query) = match without_frag.split_once('?') {
        Some((before, _)) => (before, true),
        None => (without_frag, false),
    };
    let (authority, path) = match without_query.split_once('/') {
        Some((a, p)) => (a, Some(p)),
        None => (without_query, None),
    };

    let clean_auth = match authority.rsplit_once('@') {
        Some((_, host)) => format!("{MASK}@{host}"),
        None => authority.to_string(),
    };

    let mut out = format!("{scheme}{clean_auth}");
    if let Some(p) = path {
        out.push('/');
        let masked_segments: Vec<String> = p
            .split('/')
            .map(|seg| {
                if looks_like_token_segment(seg) {
                    MASK.to_string()
                } else {
                    seg.to_string()
                }
            })
            .collect();
        out.push_str(&masked_segments.join("/"));
    }
    if has_query {
        out.push_str("?••••");
    }
    if has_frag {
        out.push_str("#••••");
    }
    out
}

fn looks_like_token_segment(seg: &str) -> bool {
    if seg.len() >= 24 {
        return true;
    }
    seg.len() >= 16
        && seg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        && seg.chars().any(|c| c.is_ascii_digit())
        && seg.chars().any(|c| c.is_ascii_alphabetic())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn describe_field_diff_names_fields_without_values() {
        let mut old = NativeEntry::new();
        old.insert("command".into(), json!("uvx"));
        old.insert("args".into(), json!(["--token=sk-user-secret"]));

        let mut new = NativeEntry::new();
        new.insert("command".into(), json!("npx"));
        new.insert("args".into(), json!(["other-pkg"]));

        let summary = describe_field_diff(&old, &new);
        assert_eq!(summary, "changed: args, command");
        assert!(!summary.contains("sk-user-secret"));
        assert_eq!(describe_field_diff(&new, &new), "configuration updated");
    }

    #[test]
    fn redact_entry_pair_masks_secrets_marks_rotations_and_keeps_env_refs() {
        let mut old = NativeEntry::new();
        old.insert(
            "args".into(),
            json!(["--token=sk-secret-1", "--api-key", "supersecret"]),
        );
        old.insert(
            "headers".into(),
            json!({
                "Authorization": "Bearer ${API_TOKEN}",
                "X-Dsh-Auth": "Bearer ${credential:DSH_TOKEN}",
                "X-Custom": "old-secret"
            }),
        );
        old.insert(
            "url".into(),
            json!("https://user:pass@mcp.example.com/v1?key=abc"),
        );

        let mut new = old.clone();
        new.insert(
            "headers".into(),
            json!({
                "Authorization": "Bearer ${API_TOKEN}",
                "X-Dsh-Auth": "Bearer ${credential:DSH_TOKEN}",
                "X-Custom": "new-secret"
            }),
        );

        let (ro, rn) = redact_entry_pair(Some(&old), Some(&new));
        let ro = ro.unwrap();
        let rn = rn.unwrap();

        assert_eq!(ro["args"], json!(["--token=••••", "--api-key", "••••"]));
        assert_eq!(ro["headers"]["Authorization"], json!("Bearer ${API_TOKEN}"));
        assert_eq!(
            ro["headers"]["X-Dsh-Auth"],
            json!("Bearer ${credential:DSH_TOKEN}")
        );
        assert_eq!(ro["headers"]["X-Custom"], json!("••••"));
        assert_eq!(rn["headers"]["X-Custom"], json!("••••*"));
        assert_eq!(ro["url"], json!("https://••••@mcp.example.com/v1?••••"));
    }
}
