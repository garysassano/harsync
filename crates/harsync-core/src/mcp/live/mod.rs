//! Static MCP pre-checks, live dual-protocol probing (`2026-07-28` +
//! `2025-11-25`), tool definition pinning (rug-pull detection), and token cost
//! estimation.

mod http;
mod launcher;
mod protocol;
mod stdio;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::Semaphore;

use crate::config::{Config, EnvValue, McpServerConfig};
use crate::lockfile::{EffectiveMcpServer, LockfileSet, resolve_effective_mcp_servers};
use crate::mcp::plan::{McpChangeKind, plan_mcp_with_servers};
use crate::mcp::redact::plaintext_secret_args;
use crate::mcp::render::{canonical_value_hash, validate_server_for_client};
use crate::paths::{Env, expand_home};
use crate::resolve::{EnvNotice, Resolution};
use crate::state::{Cache, State, ToolCostEntry};

use protocol::Session;

pub use launcher::check_launcher_pin;

/// Modern MCP protocol version attempted first via `server/discover`.
pub const LIVE_PROTOCOL_VERSION: &str = "2026-07-28";
/// Legacy MCP protocol version used on fallback via `initialize`.
pub const LEGACY_PROTOCOL_VERSION: &str = "2025-11-25";
/// Default timeout for a live MCP probe (generous enough for `uvx`/`npx` cold starts).
pub const DEFAULT_LIVE_TIMEOUT: Duration = Duration::from_secs(20);
/// Maximum concurrent live MCP probes.
pub const LIVE_CONCURRENCY: usize = 4;

/// Options controlling [`check_mcp_servers`].
#[derive(Debug, Clone)]
pub struct CheckOptions {
    /// Start stdio servers or connect to HTTP endpoints and list tools.
    pub live: bool,
    /// Accept changed or added tool definitions as the new pin baseline (requires `live`).
    pub accept_tools: bool,
    /// Per-server probe timeout.
    pub timeout: Duration,
    /// Optional subset of server names to check (empty = all configured servers).
    pub names: Vec<String>,
    /// Client version string advertised in MCP `clientInfo`.
    pub client_version: String,
}

impl Default for CheckOptions {
    fn default() -> Self {
        Self {
            live: false,
            accept_tools: false,
            timeout: DEFAULT_LIVE_TIMEOUT,
            names: Vec::new(),
            client_version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }
}

/// Severity level of an MCP check finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingLevel {
    /// Informational status.
    Info,
    /// Non-fatal warning (unpinned launcher, tool change, HTTP 401, unsynced target).
    Warning,
    /// Hard error (missing env var, missing binary, conflict, failed handshake).
    Error,
}

/// A single static or live finding for an MCP server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckFinding {
    /// Severity level.
    pub level: FindingLevel,
    /// Short check identifier (`env`, `secret`, `launch`, `pin`, `client`, `sync`, `home`, `live`, `tool-change`).
    pub check: String,
    /// Optional target harness name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Human-readable message (all secret values redacted).
    pub message: String,
}

/// Metadata collected from a successful live probe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LiveProbeResult {
    /// Negotiated MCP protocol version.
    pub protocol_version: String,
    /// Server name reported during handshake, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_name: Option<String>,
    /// Server version reported during handshake, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_version: Option<String>,
    /// Listed tool names (sorted).
    pub tool_names: Vec<String>,
    /// Estimated total definition tokens across listed tools.
    pub tool_tokens: usize,
    /// Extracted `resource_metadata` URL on HTTP 401, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_metadata: Option<String>,
}

/// Check result for one configured MCP server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ServerCheckReport {
    /// MCP server name.
    pub name: String,
    /// True when no finding has level [`FindingLevel::Error`].
    pub ok: bool,
    /// Static and live findings.
    pub findings: Vec<CheckFinding>,
    /// Live probe details when `--live` ran and connected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live: Option<LiveProbeResult>,
}

/// Full report returned by [`check_mcp_servers`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct McpCheckReport {
    /// Per-server reports sorted by server name.
    pub servers: Vec<ServerCheckReport>,
    /// True when every checked server has `ok == true`.
    pub ok: bool,
    /// True when `state.tool_pins` was modified (caller should persist `state.json`).
    #[serde(skip)]
    pub pins_changed: bool,
    /// True when `cache.tool_costs` was modified (caller should persist `cache.json`).
    #[serde(skip)]
    pub cache_changed: bool,
}

/// Runs offline static MCP checks synchronously (no network or child processes).
pub fn check_mcp_static(
    config: &Config,
    resolution: &Resolution,
    state: &State,
    env: &Env,
    names: &[String],
) -> anyhow::Result<McpCheckReport> {
    let locks = LockfileSet::load_for_config(config)?;
    let effective = resolve_effective_mcp_servers(config, &locks)?;

    let servers = static_reports(config, &effective, resolution, state, env, names)?;
    let ok = servers.iter().all(|s| s.ok);
    Ok(McpCheckReport {
        servers,
        ok,
        pins_changed: false,
        cache_changed: false,
    })
}

/// Static checks of the named servers, or of all without names.
fn static_reports(
    config: &Config,
    effective: &BTreeMap<String, EffectiveMcpServer>,
    resolution: &Resolution,
    state: &State,
    env: &Env,
    names: &[String],
) -> anyhow::Result<Vec<ServerCheckReport>> {
    if let Some(unknown) = names.iter().find(|name| !effective.contains_key(*name)) {
        return Err(anyhow::Error::new(
            crate::Coded::new(
                crate::Code::ConfigInvalid,
                format!("unknown MCP server '{unknown}'"),
            )
            .with("server", unknown.as_str()),
        ));
    }
    let sync_plan = plan_mcp_with_servers(config, effective, resolution, state, &[]).ok();
    let mut reports = Vec::new();
    for (name, eff) in effective {
        if !names.is_empty() && !names.contains(name) {
            continue;
        }
        let mut findings = Vec::new();
        run_static_checks(
            config,
            name,
            &eff.scope_id,
            &eff.server,
            resolution,
            sync_plan.as_ref(),
            env,
            &mut findings,
        );
        reports.push(ServerCheckReport {
            name: name.clone(),
            ok: !findings.iter().any(|f| f.level == FindingLevel::Error),
            findings,
            live: None,
        });
    }
    Ok(reports)
}

/// Runs static checks (and optional live probes) across configured MCP servers.
pub async fn check_mcp_servers(
    config: &Config,
    resolution: &Resolution,
    state: &mut State,
    cache: &mut Cache,
    env: &Env,
    opts: &CheckOptions,
) -> anyhow::Result<McpCheckReport> {
    let locks = LockfileSet::load_for_config(config)?;
    let effective = resolve_effective_mcp_servers(config, &locks)?;

    let mut pins_changed = state.reconcile_mcp_provenance(&effective);
    let mut reports: BTreeMap<String, ServerCheckReport> =
        static_reports(config, &effective, resolution, state, env, &opts.names)?
            .into_iter()
            .map(|report| (report.name.clone(), report))
            .collect();

    let mut to_probe: Vec<(String, McpServerConfig)> = Vec::new();
    if opts.live {
        for report in reports.values_mut() {
            if report.ok {
                to_probe.push((report.name.clone(), effective[&report.name].server.clone()));
            } else {
                report.findings.push(CheckFinding {
                    level: FindingLevel::Info,
                    check: "live".into(),
                    target: None,
                    message: "not probed live: fix the errors above first".into(),
                });
            }
        }
    }

    let mut cache_changed = false;

    if opts.live && !to_probe.is_empty() {
        let sem = Arc::new(Semaphore::new(LIVE_CONCURRENCY));
        let mut handles = Vec::new();
        for (name, server) in to_probe {
            let permit_sem = Arc::clone(&sem);
            let timeout = opts.timeout;
            let client_version = opts.client_version.clone();
            let home = env.home.clone();
            handles.push(tokio::spawn(async move {
                let _permit = permit_sem.acquire_owned().await.ok();
                let outcome = probe_one_server(&server, &home, timeout, &client_version).await;
                (name, outcome)
            }));
        }

        for handle in handles {
            let (name, outcome) = handle.await.context("joining live MCP probe task")?;
            let Some(rep) = reports.get_mut(&name) else {
                continue;
            };
            match outcome {
                ProbeOutcome::Connected {
                    result,
                    tool_hashes,
                } => {
                    // Tool pinning (rug-pull detection).
                    let pin_res = evaluate_tool_pins(
                        &name,
                        &tool_hashes,
                        &mut state.tool_pins,
                        opts.accept_tools,
                    );
                    if pin_res.updated {
                        pins_changed = true;
                    }
                    rep.findings.extend(pin_res.findings);

                    // Disposable token cost cache.
                    cache.tool_costs.insert(
                        name.clone(),
                        ToolCostEntry {
                            tools: result.tool_names.len(),
                            tokens: result.tool_tokens,
                            checked_at: jiff::Timestamp::now().to_string(),
                        },
                    );
                    cache_changed = true;
                    rep.live = Some(result);
                }
                ProbeOutcome::Unauthorized { auth_metadata } => {
                    let msg = match &auth_metadata {
                        Some(meta) => format!(
                            "HTTP 401 Unauthorized (requires OAuth sign-in; resource_metadata={meta})"
                        ),
                        None => "HTTP 401 Unauthorized (requires authentication)".to_string(),
                    };
                    rep.findings.push(CheckFinding {
                        level: FindingLevel::Warning,
                        check: "live".into(),
                        target: None,
                        message: msg,
                    });
                    rep.live = Some(LiveProbeResult {
                        protocol_version: String::new(),
                        server_name: None,
                        server_version: None,
                        tool_names: Vec::new(),
                        tool_tokens: 0,
                        auth_metadata,
                    });
                }
                ProbeOutcome::Failed(message) => {
                    rep.findings.push(CheckFinding {
                        level: FindingLevel::Error,
                        check: "live".into(),
                        target: None,
                        message,
                    });
                    rep.ok = false;
                }
            }
        }
    }

    let servers: Vec<ServerCheckReport> = reports.into_values().collect();
    let ok = servers.iter().all(|s| s.ok);

    Ok(McpCheckReport {
        servers,
        ok,
        pins_changed,
        cache_changed,
    })
}

/// Estimates definition tokens for a single MCP tool (independent of JSON layout).
pub fn estimate_tool_tokens(name: &str, description: &str, input_schema: &Value) -> usize {
    let compact = serde_json::to_string(input_schema).unwrap_or_default();
    let text = format!("{name}\n{description}\n{compact}");
    estimate_text_tokens(&text)
}

/// Heuristic token estimator (`ascii / 4 + non_ascii`).
pub fn estimate_text_tokens(text: &str) -> usize {
    let mut ascii = 0usize;
    let mut wide = 0usize;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii += 1;
        } else {
            wide += 1;
        }
    }
    ascii / 4 + wide
}

/// Computes canonical SHA-256 hash of a tool's `{name, description, inputSchema}`.
pub fn canonical_tool_hash(name: &str, description: &str, input_schema: &Value) -> String {
    let payload = json!({
        "name": name,
        "description": description,
        "inputSchema": input_schema,
    });
    canonical_value_hash(&payload)
}

/// Evaluates observed `tool_hashes` against stored baselines in `pins`.
struct PinEval {
    updated: bool,
    findings: Vec<CheckFinding>,
}

fn evaluate_tool_pins(
    server_name: &str,
    observed: &BTreeMap<String, String>,
    pins: &mut BTreeMap<String, BTreeMap<String, String>>,
    accept_tools: bool,
) -> PinEval {
    let mut findings = Vec::new();
    let Some(baseline) = pins.get(server_name) else {
        pins.insert(server_name.to_string(), observed.clone());
        findings.push(CheckFinding {
            level: FindingLevel::Info,
            check: "tool-pin".into(),
            target: None,
            message: format!(
                "pinned {} tool definition(s) as the baseline",
                observed.len()
            ),
        });
        return PinEval {
            updated: true,
            findings,
        };
    };

    let mut changed = Vec::new();
    let mut added = Vec::new();
    let mut removed = Vec::new();

    for (tool, hash) in observed {
        match baseline.get(tool) {
            None => added.push(tool.clone()),
            Some(prev) if prev != hash => changed.push(tool.clone()),
            Some(_) => {}
        }
    }
    for tool in baseline.keys() {
        if !observed.contains_key(tool) {
            removed.push(tool.clone());
        }
    }

    if changed.is_empty() && added.is_empty() && removed.is_empty() {
        return PinEval {
            updated: false,
            findings,
        };
    }

    if accept_tools {
        pins.insert(server_name.to_string(), observed.clone());
        findings.push(CheckFinding {
            level: FindingLevel::Info,
            check: "tool-pin".into(),
            target: None,
            message: format!(
                "accepted updated tool baseline (changed={}, added={}, removed={})",
                changed.len(),
                added.len(),
                removed.len()
            ),
        });
        return PinEval {
            updated: true,
            findings,
        };
    }

    if !changed.is_empty() {
        findings.push(CheckFinding {
            level: FindingLevel::Warning,
            check: "tool-change".into(),
            target: None,
            message: format!(
                "tool definition(s) changed: {}; run `harsync mcp check {server_name} --live --accept-tools` to accept",
                changed.join(", ")
            ),
        });
    }
    if !added.is_empty() {
        findings.push(CheckFinding {
            level: FindingLevel::Warning,
            check: "tool-change".into(),
            target: None,
            message: format!(
                "new tool(s) listed: {}; run `harsync mcp check {server_name} --live --accept-tools` to accept",
                added.join(", ")
            ),
        });
    }
    if !removed.is_empty() {
        findings.push(CheckFinding {
            level: FindingLevel::Info,
            check: "tool-change".into(),
            target: None,
            message: format!("tool(s) no longer listed: {}", removed.join(", ")),
        });
    }

    PinEval {
        updated: false,
        findings,
    }
}

#[allow(clippy::too_many_arguments)]
fn run_static_checks(
    config: &Config,
    name: &str,
    scope_id: &str,
    server: &McpServerConfig,
    resolution: &Resolution,
    sync_plan: Option<&crate::mcp::plan::McpPlan>,
    env: &Env,
    findings: &mut Vec<CheckFinding>,
) {
    // 1. Check required env vars are set and non-empty.
    let eff_env = server.effective_env();
    for val in eff_env.values().chain(server.headers.values()) {
        if let EnvValue::FromEnv { from_env } = val
            && !is_process_env_set(from_env)
        {
            findings.push(CheckFinding {
                level: FindingLevel::Error,
                check: "env".into(),
                target: None,
                message: format!("environment variable {from_env} is unset or empty"),
            });
        }
    }
    if let Some(var) = server.bearer_token_env.as_deref()
        && !is_process_env_set(var)
    {
        findings.push(CheckFinding {
            level: FindingLevel::Error,
            check: "env".into(),
            target: None,
            message: format!("environment variable {var} is unset or empty"),
        });
    }

    for arg in plaintext_secret_args(&server.args) {
        findings.push(CheckFinding {
            level: FindingLevel::Warning,
            check: "secret".into(),
            target: None,
            message: format!(
                "argument '{arg}' holds a credential in plain text; pass it through `pass_env` or `env` if the server allows"
            ),
        });
    }

    // 2. Check executable / launcher pin.
    if let Some(cmd) = server.command.as_deref() {
        let expanded = expand_home(cmd, &env.home);
        if !command_exists(cmd, &expanded) {
            findings.push(CheckFinding {
                level: FindingLevel::Error,
                check: "launch".into(),
                target: None,
                message: format!("command '{cmd}' not found on PATH"),
            });
        }
        if let Some(pin_warn) = check_launcher_pin(cmd, &server.args) {
            findings.push(CheckFinding {
                level: FindingLevel::Warning,
                check: "pin".into(),
                target: None,
                message: pin_warn,
            });
        }
    }

    // 3. Per-client rules & undeclared home redirects.
    for raw_target in config.effective_mcp_targets_in_scope(
        scope_id,
        server.targets.as_deref(),
        &server.exclude_targets,
    ) {
        if let Some(resolved) = resolution.get(&raw_target) {
            if let Err(err) = validate_server_for_client(&resolved.agent, name, server) {
                findings.push(CheckFinding {
                    level: FindingLevel::Error,
                    check: "client".into(),
                    target: Some(resolved.name.clone()),
                    message: format!("{err:#}"),
                });
            }
            if !resolved.is_profile
                && let Some(EnvNotice::UndeclaredRedirect {
                    env_var,
                    agent,
                    redirected_path,
                    default_path,
                    hint,
                }) = resolution.undeclared_redirect(&resolved.agent)
            {
                findings.push(CheckFinding {
                    level: FindingLevel::Warning,
                    check: "home".into(),
                    target: Some(resolved.name.clone()),
                    message: format!(
                        "{env_var} redirects '{agent}' to {}, not {}; {hint}",
                        redirected_path.display(),
                        default_path.display()
                    ),
                });
            }
        }
    }

    // 4. Sync status per target.
    if let Some(plan) = sync_plan {
        for change in plan.changes.iter().filter(|c| c.name == name) {
            match change.kind {
                McpChangeKind::Unchanged => {}
                McpChangeKind::Adopt => findings.push(CheckFinding {
                    level: FindingLevel::Info,
                    check: "sync".into(),
                    target: Some(change.target.clone()),
                    message: "in sync (will be adopted on next apply)".into(),
                }),
                McpChangeKind::Add | McpChangeKind::Update | McpChangeKind::Remove => {
                    findings.push(CheckFinding {
                        level: FindingLevel::Warning,
                        check: "sync".into(),
                        target: Some(change.target.clone()),
                        message: change
                            .reason
                            .clone()
                            .unwrap_or_else(|| "not synced yet; run `harsync apply`".into()),
                    });
                }
                McpChangeKind::Conflict => findings.push(CheckFinding {
                    level: FindingLevel::Error,
                    check: "sync".into(),
                    target: Some(change.target.clone()),
                    message: change
                        .reason
                        .clone()
                        .unwrap_or_else(|| "conflicting native entry".into()),
                }),
            }
        }
    }
}

fn is_process_env_set(var: &str) -> bool {
    std::env::var(var).is_ok_and(|v| !v.is_empty())
}

fn command_exists(raw: &str, expanded: &Path) -> bool {
    if raw.contains('/') || raw.contains('\\') || raw.starts_with('~') {
        return expanded.is_file();
    }
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path_var) {
        if dir.join(raw).is_file() {
            return true;
        }
        #[cfg(windows)]
        {
            for ext in [".exe", ".cmd", ".bat"] {
                if dir.join(format!("{raw}{ext}")).is_file() {
                    return true;
                }
            }
        }
    }
    false
}

enum ProbeOutcome {
    Connected {
        result: LiveProbeResult,
        tool_hashes: BTreeMap<String, String>,
    },
    Unauthorized {
        auth_metadata: Option<String>,
    },
    Failed(String),
}

async fn probe_one_server(
    server: &McpServerConfig,
    home: &Path,
    timeout: Duration,
    client_version: &str,
) -> ProbeOutcome {
    let secrets = collect_secret_values(server);
    let session = if server.command.is_some() {
        stdio::probe(server, home, timeout, client_version, &secrets).await
    } else {
        http::probe(server, timeout, client_version).await
    };
    let outcome = match session {
        Ok(Session::Connected {
            result,
            tool_hashes,
        }) => ProbeOutcome::Connected {
            result,
            tool_hashes,
        },
        Ok(Session::Unauthorized(auth_metadata)) => ProbeOutcome::Unauthorized { auth_metadata },
        Err(err) => ProbeOutcome::Failed(format!("{err:#}")),
    };
    redact_outcome(outcome, &secrets)
}

fn collect_secret_values(server: &McpServerConfig) -> Vec<String> {
    let mut values = Vec::new();
    let eff_env = server.effective_env();
    for val in eff_env.values().chain(server.headers.values()) {
        let resolved = match val {
            EnvValue::Literal(s) => Some(s.clone()),
            EnvValue::FromEnv { from_env } => std::env::var(from_env).ok(),
        };
        if let Some(s) = resolved
            && s.len() >= 4
        {
            // A server may quote only the credential of `Bearer <credential>`.
            if let Some((_, credential)) = s.split_once(' ')
                && credential.len() >= 4
            {
                values.push(credential.to_string());
            }
            values.push(s);
        }
    }
    if let Some(var) = server.bearer_token_env.as_deref()
        && let Ok(tok) = std::env::var(var)
        && tok.len() >= 4
    {
        values.push(tok);
    }
    values.sort_by_key(|v| std::cmp::Reverse(v.len()));
    values.dedup();
    values
}

fn redact_str(s: &str, secrets: &[String]) -> String {
    let mut out = s.to_string();
    for secret in secrets {
        if !secret.is_empty() {
            out = out.replace(secret, "[redacted]");
        }
    }
    out
}

fn redact_outcome(outcome: ProbeOutcome, secrets: &[String]) -> ProbeOutcome {
    if secrets.is_empty() {
        return outcome;
    }
    match outcome {
        ProbeOutcome::Failed(msg) => ProbeOutcome::Failed(redact_str(&msg, secrets)),
        ProbeOutcome::Unauthorized { auth_metadata } => ProbeOutcome::Unauthorized {
            auth_metadata: auth_metadata.map(|m| redact_str(&m, secrets)),
        },
        ProbeOutcome::Connected {
            mut result,
            tool_hashes,
        } => {
            result.protocol_version = redact_str(&result.protocol_version, secrets);
            result.server_name = result.server_name.map(|s| redact_str(&s, secrets));
            result.server_version = result.server_version.map(|s| redact_str(&s, secrets));
            result.tool_names = result
                .tool_names
                .into_iter()
                .map(|t| redact_str(&t, secrets))
                .collect();
            let redacted_hashes = tool_hashes
                .into_iter()
                .map(|(k, v)| (redact_str(&k, secrets), v))
                .collect();
            ProbeOutcome::Connected {
                result,
                tool_hashes: redacted_hashes,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resolve::resolve_targets;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn tool_pin_baseline_detects_changes_and_accepts_when_requested() {
        let mut pins = BTreeMap::new();
        let s1 = json!({"type": "object", "properties": {"a": {"type": "string"}, "b": {"type": "number"}}});
        let s1_reordered = json!({"properties": {"b": {"type": "number"}, "a": {"type": "string"}}, "type": "object"});
        assert_eq!(
            canonical_tool_hash("search", "Search docs", &s1),
            canonical_tool_hash("search", "Search docs", &s1_reordered)
        );
        assert_eq!(
            estimate_tool_tokens("search", "Search docs", &s1),
            estimate_tool_tokens("search", "Search docs", &s1_reordered)
        );

        let mut obs1 = BTreeMap::new();
        obs1.insert(
            "search".into(),
            canonical_tool_hash("search", "Search docs", &s1),
        );
        let first = evaluate_tool_pins("docs", &obs1, &mut pins, false);
        assert!(first.updated);
        assert_eq!(first.findings[0].level, FindingLevel::Info);

        // Changed description triggers warning without overwriting baseline.
        let mut obs2 = BTreeMap::new();
        obs2.insert(
            "search".into(),
            canonical_tool_hash("search", "Modified description", &s1),
        );
        let second = evaluate_tool_pins("docs", &obs2, &mut pins, false);
        assert!(!second.updated);
        assert_eq!(second.findings[0].level, FindingLevel::Warning);
        assert_eq!(pins["docs"]["search"], obs1["search"]);

        // Passing accept_tools updates baseline.
        let third = evaluate_tool_pins("docs", &obs2, &mut pins, true);
        assert!(third.updated);
        assert_eq!(pins["docs"]["search"], obs2["search"]);
    }

    #[tokio::test]
    async fn live_http_unauthorized_is_warning_and_sse_handshake_lists_tools() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/auth"))
            .respond_with(
                ResponseTemplate::new(401).insert_header(
                    "WWW-Authenticate",
                    r#"Bearer resource_metadata="https://mcp.example.com/.well-known/oauth-protected-resource""#,
                ),
            )
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/sse"))
            .respond_with(|req: &wiremock::Request| {
                let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
                let rpc_method = body.get("method").and_then(Value::as_str).unwrap_or("");
                let id = body.get("id").and_then(Value::as_u64).unwrap_or(0);
                match rpc_method {
                    "server/discover" => ResponseTemplate::new(404),
                    "initialize" => ResponseTemplate::new(200)
                        .insert_header("Mcp-Session-Id", "sess-1")
                        .set_body_raw(
                            format!(
                                "event: message\ndata: {}\n\n",
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "protocolVersion": "2025-11-25",
                                        "capabilities": { "tools": {} },
                                        "serverInfo": { "name": "mock-mcp", "version": "1.0" }
                                    }
                                })
                            ),
                            "text/event-stream",
                        ),
                    "tools/list" => ResponseTemplate::new(200).set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "tools": [
                                { "name": "ping", "description": "Ping service", "inputSchema": {"type": "object"} }
                            ]
                        }
                    })),
                    _ => ResponseTemplate::new(202),
                }
            })
            .mount(&server)
            .await;

        let tmp = tempfile::tempdir().unwrap();
        let cfg = Config::parse(&format!(
            r#"
[harnesses.claude]

[mcp.auth-srv]
transport = "streamable-http"
url = "{}/auth"

[mcp.sse-srv]
transport = "streamable-http"
url = "{}/sse"
"#,
            server.uri(),
            server.uri()
        ))
        .unwrap();
        let env = Env::isolated(tmp.path());
        let res = resolve_targets(&cfg, &env).unwrap();
        let mut state = State::default();
        let mut cache = Cache::default();

        let report = check_mcp_servers(
            &cfg,
            &res,
            &mut state,
            &mut cache,
            &env,
            &CheckOptions {
                live: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();

        assert!(report.ok, "unexpected check report: {report:?}");
        let auth_rep = report
            .servers
            .iter()
            .find(|s| s.name == "auth-srv")
            .unwrap();
        assert!(auth_rep.ok);
        assert!(
            auth_rep
                .findings
                .iter()
                .any(|f| f.level == FindingLevel::Warning && f.check == "live")
        );
        assert_eq!(
            auth_rep.live.as_ref().unwrap().auth_metadata.as_deref(),
            Some("https://mcp.example.com/.well-known/oauth-protected-resource")
        );

        let sse_rep = report.servers.iter().find(|s| s.name == "sse-srv").unwrap();
        assert_eq!(sse_rep.live.as_ref().unwrap().tool_names, vec!["ping"]);
        assert!(state.tool_pins["sse-srv"].contains_key("ping"));
        assert_eq!(cache.tool_costs["sse-srv"].tools, 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn live_stdio_fallback_and_secret_redaction_in_stderr() {
        let tmp = tempfile::tempdir().unwrap();
        let ok_script = r#"
while IFS= read -r line; do
  case "$line" in
    *'"server/discover"'*)
      printf '{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"method not found"}}\n'
      ;;
    *'"initialize"'*)
      printf '{"jsonrpc":"2.0","id":2,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"stdio-mock","version":"0.1"}}}\n'
      ;;
    *'"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":3,"result":{"tools":[{"name":"echo","description":"Echo text","inputSchema":{"type":"object"}}]}}\n'
      ;;
  esac
done
"#;
        let fail_script = r#"
printf 'fatal: failed with secret super-secret-token-value\n' >&2
exit 1
"#;
        let cfg = Config::parse(&format!(
            r#"
[harnesses.claude]

[mcp.stdio-ok]
command = "/bin/sh"
args = ["-c", {ok_script:?}]

[mcp.stdio-fail]
command = "/bin/sh"
args = ["-c", {fail_script:?}]
env = {{ DEMO_VALUE = "super-secret-token-value" }}
"#
        ))
        .unwrap();
        let env = Env::isolated(tmp.path());
        let res = resolve_targets(&cfg, &env).unwrap();
        let mut state = State::default();
        let mut cache = Cache::default();

        let report = check_mcp_servers(
            &cfg,
            &res,
            &mut state,
            &mut cache,
            &env,
            &CheckOptions {
                live: true,
                timeout: Duration::from_secs(5),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        assert!(!report.ok);
        let ok_rep = report
            .servers
            .iter()
            .find(|s| s.name == "stdio-ok")
            .unwrap();
        assert!(ok_rep.ok, "unexpected ok_rep: {ok_rep:?}");
        assert_eq!(ok_rep.live.as_ref().unwrap().tool_names, vec!["echo"]);
        assert!(state.tool_pins["stdio-ok"].contains_key("echo"));

        let fail_rep = report
            .servers
            .iter()
            .find(|s| s.name == "stdio-fail")
            .unwrap();
        assert!(!fail_rep.ok);
        let err_msg = fail_rep
            .findings
            .iter()
            .find(|f| f.check == "live")
            .expect("live failure finding")
            .message
            .as_str();
        assert!(!err_msg.contains("super-secret-token-value"));
        assert!(
            err_msg.contains("[redacted]"),
            "unexpected err_msg: {err_msg}"
        );
    }

    #[tokio::test]
    async fn live_http_modern_2026_07_28_sends_meta_envelope_and_reads_server_info() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/modern"))
            .respond_with(|req: &wiremock::Request| {
                let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
                let rpc_method = body.get("method").and_then(Value::as_str).unwrap_or("");
                let id = body.get("id").and_then(Value::as_u64).unwrap_or(0);
                let proto_hdr = req
                    .headers
                    .get("mcp-protocol-version")
                    .and_then(|v| v.to_str().ok());
                let method_hdr = req.headers.get("mcp-method").and_then(|v| v.to_str().ok());
                if proto_hdr != Some(LIVE_PROTOCOL_VERSION) || method_hdr != Some(rpc_method) {
                    return ResponseTemplate::new(400).set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32020, "message": "HeaderMismatch" }
                    }));
                }
                let meta = body
                    .get("params")
                    .and_then(|p| p.get("_meta"))
                    .and_then(Value::as_object);
                let has_envelope = meta.is_some_and(|m| {
                    m.get("io.modelcontextprotocol/protocolVersion")
                        .and_then(Value::as_str)
                        == Some(LIVE_PROTOCOL_VERSION)
                        && m.contains_key("io.modelcontextprotocol/clientInfo")
                        && m.contains_key("io.modelcontextprotocol/clientCapabilities")
                });
                if !has_envelope {
                    return ResponseTemplate::new(200).set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32602, "message": "missing _meta envelope keys" }
                    }));
                }
                match rpc_method {
                    "server/discover" => ResponseTemplate::new(200).set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "_meta": {
                                "io.modelcontextprotocol/serverInfo": {
                                    "name": "modern-server",
                                    "version": "2.0.0"
                                }
                            },
                            "supportedVersions": [LIVE_PROTOCOL_VERSION],
                            "capabilities": { "tools": { "listChanged": false } }
                        }
                    })),
                    "tools/list" => ResponseTemplate::new(200).set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "tools": [
                                { "name": "lookup", "description": "Look up docs", "inputSchema": {"type": "object"} }
                            ]
                        }
                    })),
                    _ => ResponseTemplate::new(202),
                }
            })
            .mount(&server)
            .await;

        let tmp = tempfile::tempdir().unwrap();
        let cfg = Config::parse(&format!(
            r#"
[harnesses.claude]

[mcp.modern-srv]
transport = "streamable-http"
url = "{}/modern"
"#,
            server.uri()
        ))
        .unwrap();
        let env = Env::isolated(tmp.path());
        let res = resolve_targets(&cfg, &env).unwrap();
        let mut state = State::default();
        let mut cache = Cache::default();

        let report = check_mcp_servers(
            &cfg,
            &res,
            &mut state,
            &mut cache,
            &env,
            &CheckOptions {
                live: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();

        assert!(report.ok, "unexpected report: {report:?}");
        let live = report.servers[0].live.as_ref().unwrap();
        assert_eq!(live.protocol_version, LIVE_PROTOCOL_VERSION);
        assert_eq!(live.server_name.as_deref(), Some("modern-server"));
        assert_eq!(live.server_version.as_deref(), Some("2.0.0"));
        assert_eq!(live.tool_names, vec!["lookup"]);
    }

    #[tokio::test]
    async fn live_http_400_modern_error_does_not_fall_back_to_legacy() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/strict-modern"))
            .respond_with(|req: &wiremock::Request| {
                let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
                let rpc_method = body.get("method").and_then(Value::as_str).unwrap_or("");
                let id = body.get("id").and_then(Value::as_u64).unwrap_or(0);
                if rpc_method == "initialize" {
                    panic!("strict modern 400 error must not fall back to legacy initialize");
                }
                ResponseTemplate::new(400).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32020, "message": "HeaderMismatch" }
                }))
            })
            .mount(&server)
            .await;

        let tmp = tempfile::tempdir().unwrap();
        let cfg = Config::parse(&format!(
            r#"
[harnesses.claude]

[mcp.strict-srv]
transport = "streamable-http"
url = "{}/strict-modern"
"#,
            server.uri()
        ))
        .unwrap();
        let env = Env::isolated(tmp.path());
        let res = resolve_targets(&cfg, &env).unwrap();
        let mut state = State::default();
        let mut cache = Cache::default();

        let report = check_mcp_servers(
            &cfg,
            &res,
            &mut state,
            &mut cache,
            &env,
            &CheckOptions {
                live: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();

        assert!(!report.ok);
        let msg = report.servers[0]
            .findings
            .iter()
            .find(|f| f.check == "live")
            .expect("live error finding")
            .message
            .as_str();
        assert!(msg.contains("-32020"), "unexpected msg: {msg}");
        assert!(msg.contains("HeaderMismatch"), "unexpected msg: {msg}");
    }

    async fn check_one(server: &str) -> ServerCheckReport {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = Config::parse(&format!("[harnesses.claude]\n[mcp.srv]\n{server}\n")).unwrap();
        let env = Env::isolated(tmp.path());
        let res = resolve_targets(&cfg, &env).unwrap();
        let opts = CheckOptions {
            live: true,
            timeout: Duration::from_secs(4),
            ..Default::default()
        };
        let mut report = check_mcp_servers(
            &cfg,
            &res,
            &mut State::default(),
            &mut Cache::default(),
            &env,
            &opts,
        )
        .await
        .unwrap();
        report.servers.remove(0)
    }

    fn live_message(report: &ServerCheckReport) -> &str {
        let finding = report.findings.iter().find(|f| f.check == "live");
        &finding.expect("live finding").message
    }

    #[tokio::test]
    async fn event_stream_that_stays_open_does_not_block_the_probe() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut open = Vec::new();
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = vec![0; 8192];
                let mut len = 0;
                while !request[..len].ends_with(b"}") {
                    len += stream.read(&mut request[len..]).await.unwrap();
                }
                let reply = json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "result": { "supportedVersions": [LIVE_PROTOCOL_VERSION], "capabilities": {} }
                });
                let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n";
                let text = format!("{head}data: {reply}\n\n");
                stream.write_all(text.as_bytes()).await.unwrap();
                open.push(stream);
            }
        });
        let started = std::time::Instant::now();
        let report = check_one(&format!("url = \"http://{addr}/mcp\"")).await;
        assert!(report.ok, "{report:?}");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn credentials_are_not_sent_to_another_origin() {
        let other = MockServer::start().await;
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(307).insert_header("Location", other.uri()))
            .mount(&server)
            .await;
        let report = check_one(&format!(
            "url = \"{}/mcp?key=url-secret\"\nheaders = {{ X-Custom = \"value\" }}",
            server.uri()
        ))
        .await;
        let message = live_message(&report);
        assert!(
            message.contains("307") && message.contains(&other.uri()),
            "{message}"
        );
        assert!(!message.contains("url-secret"), "{message}");
        assert!(other.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn header_that_cannot_be_sent_is_an_error() {
        let report =
            check_one("url = \"http://127.0.0.1:9/mcp\"\nheaders = { X-Custom = \"a\\nb\" }").await;
        assert!(
            live_message(&report).contains("headers.X-Custom"),
            "{report:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn processes_left_behind_by_a_server_are_stopped() {
        let tmp = tempfile::tempdir().unwrap();
        let pid_file = tmp.path().join("pid");
        let script = format!("sleep 60 & echo $! > '{}'; exit 1", pid_file.display());
        let started = std::time::Instant::now();
        let report = check_one(&format!(
            "command = \"/bin/sh\"\nargs = [\"-c\", {script:?}]"
        ))
        .await;
        assert!(!report.ok, "{report:?}");
        assert!(started.elapsed() < Duration::from_secs(6));

        let pid = std::fs::read_to_string(pid_file).unwrap();
        // A killed orphan can stay a zombie for a moment, which still accepts signals.
        for _ in 0..50 {
            let out = std::process::Command::new("ps")
                .args(["-o", "stat=", "-p", pid.trim()])
                .output()
                .unwrap();
            let stat = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if stat.is_empty() || stat.starts_with('Z') {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the server's child process is still running");
    }
}
