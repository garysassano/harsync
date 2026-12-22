//! Keeps credentials out of messages, and finds ones written in plain text.

use crate::mcp::render::{is_pure_env_ref, is_sensitive_key};

const MASK: &str = "••••";

/// Command-line options whose value is a credential. The names that
/// [`is_sensitive_key`] recognizes need not be listed.
const SECRET_FLAGS: &[&str] = &["auth", "bearer", "key"];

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

/// Names the arguments of an MCP server that hold a credential in plain text,
/// such as `--api-key <value>`, `--token=<value>` or `-e API_TOKEN=<value>`.
pub fn plaintext_secret_args(args: &[String]) -> Vec<&str> {
    let mut found = Vec::new();
    let mut args = args.iter().map(String::as_str).peekable();
    while let Some(arg) = args.next() {
        let (name, value) = match arg.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None if arg.starts_with("--") => (arg, args.next_if(|next| !next.starts_with('-'))),
            None => continue,
        };
        let bare = name.trim_start_matches('-');
        let is_flag = bare.len() < name.len();
        let is_secret = is_sensitive_key(bare) || (is_flag && SECRET_FLAGS.contains(&bare));
        // `--max-tokens 4096` is a setting, not a credential.
        let is_plain = |value: &str| {
            !value.is_empty() && !is_pure_env_ref(value) && value.parse::<f64>().is_err()
        };
        if is_secret && value.is_some_and(is_plain) {
            found.push(name);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mask_url_hides_credentials_and_keeps_the_rest() {
        assert_eq!(
            mask_url("https://user:pass@mcp.example.com/v1?key=abc#frag"),
            "https://••••@mcp.example.com/v1?••••#••••"
        );
        assert_eq!(
            mask_url("https://mcp.example.com/s/0123456789abcdef0123456789abcdef/mcp"),
            "https://mcp.example.com/s/••••/mcp"
        );
        assert_eq!(
            mask_url("https://mcp.example.com/v1"),
            "https://mcp.example.com/v1"
        );
    }

    #[test]
    fn plaintext_secret_args_names_only_credentials() {
        let check = |line: &str| {
            let args: Vec<String> = line.split(' ').map(str::to_string).collect();
            plaintext_secret_args(&args).join(" ")
        };
        assert_eq!(check("--api-key abc --port 80"), "--api-key");
        assert_eq!(check("--token=abc -e DB_PASSWORD=x"), "--token DB_PASSWORD");
        assert_eq!(check("--auth abc"), "--auth");
        for clean in [
            "--token=${TOKEN} --api-key ${KEY}",
            "--token-file /run/token",
            "-e API_TOKEN",
            "--use-token --verbose",
            "--max-tokens 4096",
            "--user 1000:1000 key=value",
        ] {
            assert_eq!(check(clean), "", "{clean}");
        }
    }
}
