//! Static MCP pre-checks, live dual-protocol probing (`2026-07-28` +
//! `2025-11-25`), tool definition pinning (rug-pull detection), and token cost
//! estimation.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Semaphore;

use crate::config::{Config, EnvValue, McpServerConfig};
use crate::lockfile::{LockfileSet, resolve_effective_mcp_servers};
use crate::mcp::plan::{McpChangeKind, plan_mcp_with_servers};
use crate::mcp::render::{canonical_value_hash, validate_server_for_client};
use crate::paths::{Env, expand_home};
use crate::resolve::{EnvNotice, Resolution};
use crate::state::{Cache, State, ToolCostEntry};

/// Modern MCP protocol version attempted first via `server/discover`.
pub const LIVE_PROTOCOL_VERSION: &str = "2026-07-28";
/// Legacy MCP protocol version used on fallback via `initialize`.
pub const LEGACY_PROTOCOL_VERSION: &str = "2025-11-25";
/// Default timeout for a live MCP probe (generous enough for `uvx`/`npx` cold starts).
pub const DEFAULT_LIVE_TIMEOUT: Duration = Duration::from_secs(20);
/// Maximum concurrent live MCP probes.
pub const LIVE_CONCURRENCY: usize = 4;
const LIVE_GRACE: Duration = Duration::from_millis(500);
const LIVE_MAX_PAGES: usize = 50;
const LIVE_MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
const LIVE_STDERR_LINES: usize = 5;
const LIVE_STDERR_LINE_MAX: usize = 200;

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
    /// Short check identifier (`env`, `launch`, `pin`, `client`, `sync`, `home`, `live`, `tool-change`).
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

    let filter: BTreeSet<&str> = names.iter().map(String::as_str).collect();
    for requested in &filter {
        if !effective.contains_key(*requested) {
            return Err(anyhow::Error::new(
                crate::Coded::new(
                    crate::Code::ConfigInvalid,
                    format!("unknown MCP server '{requested}'"),
                )
                .with("server", *requested),
            ));
        }
    }

    let sync_plan = plan_mcp_with_servers(config, &effective, resolution, state, &[]).ok();
    let mut servers = Vec::new();
    for (name, eff) in &effective {
        if !filter.is_empty() && !filter.contains(name.as_str()) {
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
        let ok = !findings.iter().any(|f| f.level == FindingLevel::Error);
        servers.push(ServerCheckReport {
            name: name.clone(),
            ok,
            findings,
            live: None,
        });
    }
    let ok = servers.iter().all(|s| s.ok);
    Ok(McpCheckReport {
        servers,
        ok,
        pins_changed: false,
        cache_changed: false,
    })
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

    let filter: BTreeSet<&str> = opts.names.iter().map(String::as_str).collect();
    for requested in &filter {
        if !effective.contains_key(*requested) {
            return Err(anyhow::Error::new(
                crate::Coded::new(
                    crate::Code::ConfigInvalid,
                    format!("unknown MCP server '{requested}'"),
                )
                .with("server", *requested),
            ));
        }
    }

    let mut pins_changed = state.reconcile_mcp_provenance(&effective);
    let sync_plan = plan_mcp_with_servers(config, &effective, resolution, state, &[]).ok();

    let mut reports: BTreeMap<String, ServerCheckReport> = BTreeMap::new();
    let mut to_probe: Vec<(String, McpServerConfig)> = Vec::new();

    for (name, eff) in &effective {
        if !filter.is_empty() && !filter.contains(name.as_str()) {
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

        let has_static_error = findings.iter().any(|f| f.level == FindingLevel::Error);
        if opts.live {
            if has_static_error {
                findings.push(CheckFinding {
                    level: FindingLevel::Info,
                    check: "live".into(),
                    target: None,
                    message: "not probed live: fix the errors above first".into(),
                });
            } else {
                to_probe.push((name.clone(), eff.server.clone()));
            }
        }

        reports.insert(
            name.clone(),
            ServerCheckReport {
                name: name.clone(),
                ok: !has_static_error,
                findings,
                live: None,
            },
        );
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

/// Checks whether common package/container launchers (`npx`, `uvx`, `pipx run`,
/// `docker run`, `podman run`) pin an explicit version.
pub fn check_launcher_pin(command: &str, args: &[String]) -> Option<String> {
    let base = Path::new(command)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(command);

    match base {
        "npx" => {
            let pkg = first_positional_arg(args)?;
            let pinned = pkg
                .rsplit_once('@')
                .is_some_and(|(left, ver)| !left.is_empty() && !ver.is_empty() && ver != "latest");
            (!pinned).then(|| format!("npx package '{pkg}' is not pinned to an exact version"))
        }
        "uvx" => {
            let pkg = first_positional_arg(args)?;
            let pinned = pkg.contains("==") || pkg.contains('@');
            (!pinned).then(|| format!("uvx package '{pkg}' is not pinned to an exact version"))
        }
        "pipx" if args.first().map(String::as_str) == Some("run") => {
            let pkg = first_positional_arg(&args[1..])?;
            let pinned = pkg.contains("==") || pkg.contains('@');
            (!pinned).then(|| format!("pipx package '{pkg}' is not pinned to an exact version"))
        }
        "docker" | "podman" if args.first().map(String::as_str) == Some("run") => {
            let image = first_positional_arg(&args[1..])?;
            if image.contains("@sha256:") {
                None
            } else {
                Some(format!(
                    "container image '{image}' is not pinned by @sha256 digest"
                ))
            }
        }
        _ => None,
    }
}

fn first_positional_arg(args: &[String]) -> Option<&str> {
    let mut skip_next = false;
    for arg in args {
        if skip_next {
            skip_next = false;
            continue;
        }
        if matches!(
            arg.as_str(),
            "--from" | "-p" | "--package" | "-e" | "--env" | "-v" | "--volume" | "--name"
        ) {
            skip_next = true;
            continue;
        }
        if arg.starts_with('-') {
            continue;
        }
        return Some(arg.as_str());
    }
    None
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

// --- Live probe transports ---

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
    let outcome = if server.command.is_some() {
        probe_stdio(server, home, timeout, client_version).await
    } else {
        probe_http(server, timeout, client_version).await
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

async fn probe_stdio(
    server: &McpServerConfig,
    home: &Path,
    timeout: Duration,
    client_version: &str,
) -> ProbeOutcome {
    let cmd_raw = server.command.as_deref().unwrap_or_default();
    let cmd_path = if cmd_raw.starts_with('~') {
        expand_home(cmd_raw, home)
    } else {
        Path::new(cmd_raw).to_path_buf()
    };

    let mut command = tokio::process::Command::new(&cmd_path);
    command
        .args(&server.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    for (k, v) in server.effective_env() {
        match v {
            EnvValue::Literal(s) => {
                command.env(k, s);
            }
            EnvValue::FromEnv { from_env } => {
                if let Ok(val) = std::env::var(&from_env) {
                    command.env(k, val);
                }
            }
        }
    }

    #[cfg(unix)]
    {
        // SAFETY: `setpgid(0, 0)` is async-signal-safe and places the spawned
        // child in its own process group so timeouts cleanly kill descendants.
        unsafe {
            command.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(err) => return ProbeOutcome::Failed(format!("failed to start '{cmd_raw}': {err}")),
    };

    let pid = child.id();
    let mut stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");

    // Capture up to the last 5 stderr lines in the background.
    let stderr_task = tokio::spawn(async move {
        let mut reader = BufReader::new(stderr);
        let mut tail: Vec<String> = Vec::new();
        let mut line = String::new();
        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                let capped: String = trimmed.chars().take(LIVE_STDERR_LINE_MAX).collect();
                if tail.len() == LIVE_STDERR_LINES {
                    tail.remove(0);
                }
                tail.push(capped);
            }
            line.clear();
        }
        tail
    });

    let mut stdout_reader = BufReader::new(stdout);
    let probe_res =
        run_stdio_protocol(&mut stdin, &mut stdout_reader, timeout, client_version).await;

    // Teardown: close stdin -> grace -> SIGTERM -pgid -> grace -> SIGKILL -pgid.
    drop(stdin);
    stop_child_group(&mut child, pid).await;
    let stderr_lines = stderr_task.await.unwrap_or_default();

    match probe_res {
        Ok((result, tool_hashes)) => ProbeOutcome::Connected {
            result,
            tool_hashes,
        },
        Err(err) => {
            let mut msg = format!("{err:#}");
            if !stderr_lines.is_empty() {
                msg.push_str("\nstderr:\n  ");
                msg.push_str(&stderr_lines.join("\n  "));
            }
            ProbeOutcome::Failed(msg)
        }
    }
}

fn modern_params(client_version: &str, cursor: Option<&str>) -> Value {
    let mut map = serde_json::Map::new();
    map.insert(
        "_meta".into(),
        json!({
            "io.modelcontextprotocol/protocolVersion": LIVE_PROTOCOL_VERSION,
            "io.modelcontextprotocol/clientInfo": { "name": "harsync", "version": client_version },
            "io.modelcontextprotocol/clientCapabilities": {}
        }),
    );
    if let Some(c) = cursor {
        map.insert("cursor".into(), Value::String(c.to_string()));
    }
    Value::Object(map)
}

async fn run_stdio_protocol(
    stdin: &mut tokio::process::ChildStdin,
    stdout: &mut BufReader<tokio::process::ChildStdout>,
    timeout: Duration,
    client_version: &str,
) -> anyhow::Result<(LiveProbeResult, BTreeMap<String, String>)> {
    let deadline = tokio::time::Instant::now() + timeout;
    let discover_timeout = (timeout / 2).max(Duration::from_millis(200));

    // Stage 1: modern `server/discover` (2026-07-28).
    let discover_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "server/discover",
        "params": modern_params(client_version, None),
    });
    send_stdio_json(stdin, &discover_req).await?;

    let mut next_id = 2u64;
    let (protocol_version, server_name, server_version, has_tools) =
        match read_stdio_response(stdout, 1, discover_timeout).await {
            Ok(resp) => {
                if let Some(err) = resp.get("error") {
                    let code = err.get("code").and_then(Value::as_i64).unwrap_or(0);
                    if (-32099..=-32020).contains(&code) {
                        let msg = err
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("error");
                        anyhow::bail!("MCP server/discover error {code}: {msg}");
                    }
                    // Fallback to legacy initialize.
                    stdio_legacy_initialize(
                        stdin,
                        stdout,
                        &mut next_id,
                        deadline,
                        client_version,
                        false,
                    )
                    .await?
                } else {
                    parse_discover_result(resp.get("result"))?
                }
            }
            Err(_) => {
                // Silent legacy server OR slow-starting modern server: send
                // `initialize` while still accepting a late `server/discover` (id 1).
                stdio_legacy_initialize(stdin, stdout, &mut next_id, deadline, client_version, true)
                    .await?
            }
        };

    let (tool_names, tool_hashes, tool_tokens) = if has_tools {
        let modern = protocol_version == LIVE_PROTOCOL_VERSION;
        stdio_list_tools(
            stdin,
            stdout,
            &mut next_id,
            deadline,
            modern,
            client_version,
        )
        .await?
    } else {
        (Vec::new(), BTreeMap::new(), 0)
    };

    Ok((
        LiveProbeResult {
            protocol_version,
            server_name,
            server_version,
            tool_names,
            tool_tokens,
            auth_metadata: None,
        },
        tool_hashes,
    ))
}

async fn stdio_legacy_initialize(
    stdin: &mut tokio::process::ChildStdin,
    stdout: &mut BufReader<tokio::process::ChildStdout>,
    next_id: &mut u64,
    deadline: tokio::time::Instant,
    client_version: &str,
    accept_late_discover: bool,
) -> anyhow::Result<(String, Option<String>, Option<String>, bool)> {
    let id = *next_id;
    *next_id += 1;
    let req = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "initialize",
        "params": {
            "protocolVersion": LEGACY_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": { "name": "harsync", "version": client_version }
        }
    });
    send_stdio_json(stdin, &req).await?;
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    let resp = if accept_late_discover {
        let (got_id, val) = read_stdio_response_any(stdout, &[1, id], remaining).await?;
        if got_id == 1 && val.get("error").is_none() {
            return parse_discover_result(val.get("result"));
        }
        if got_id == 1 {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            read_stdio_response(stdout, id, rem).await?
        } else {
            val
        }
    } else {
        read_stdio_response(stdout, id, remaining).await?
    };
    if let Some(err) = resp.get("error") {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("error");
        anyhow::bail!("MCP initialize failed: {msg}");
    }
    let parsed = parse_initialize_result(resp.get("result"))?;

    let initialized = json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    });
    send_stdio_json(stdin, &initialized).await?;
    Ok(parsed)
}

async fn stdio_list_tools(
    stdin: &mut tokio::process::ChildStdin,
    stdout: &mut BufReader<tokio::process::ChildStdout>,
    next_id: &mut u64,
    deadline: tokio::time::Instant,
    modern: bool,
    client_version: &str,
) -> anyhow::Result<(Vec<String>, BTreeMap<String, String>, usize)> {
    let mut cursor: Option<String> = None;
    let mut names = Vec::new();
    let mut hashes = BTreeMap::new();
    let mut tokens = 0usize;

    for _ in 0..LIVE_MAX_PAGES {
        let id = *next_id;
        *next_id += 1;
        let params = if modern {
            modern_params(client_version, cursor.as_deref())
        } else {
            match &cursor {
                Some(c) => json!({ "cursor": c }),
                None => json!({}),
            }
        };
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/list",
            "params": params,
        });
        send_stdio_json(stdin, &req).await?;
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let resp = read_stdio_response(stdout, id, remaining).await?;
        if let Some(err) = resp.get("error") {
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("error");
            anyhow::bail!("MCP tools/list failed: {msg}");
        }
        cursor = collect_tools_page(resp.get("result"), &mut names, &mut hashes, &mut tokens);
        if cursor.is_none() {
            break;
        }
    }

    names.sort();
    Ok((names, hashes, tokens))
}

async fn send_stdio_json(
    stdin: &mut tokio::process::ChildStdin,
    msg: &Value,
) -> anyhow::Result<()> {
    let mut line = serde_json::to_string(msg)?;
    line.push('\n');
    stdin.write_all(line.as_bytes()).await?;
    stdin.flush().await?;
    Ok(())
}

async fn read_stdio_response(
    stdout: &mut BufReader<tokio::process::ChildStdout>,
    want_id: u64,
    timeout: Duration,
) -> anyhow::Result<Value> {
    let (_, val) = read_stdio_response_any(stdout, &[want_id], timeout).await?;
    Ok(val)
}

async fn read_stdio_response_any(
    stdout: &mut BufReader<tokio::process::ChildStdout>,
    want_ids: &[u64],
    timeout: Duration,
) -> anyhow::Result<(u64, Value)> {
    tokio::time::timeout(timeout, async {
        let mut buf = Vec::new();
        loop {
            buf.clear();
            let n = stdout.read_until(b'\n', &mut buf).await?;
            if n == 0 {
                anyhow::bail!("server closed stdout before responding");
            }
            if buf.len() > LIVE_MAX_MESSAGE_BYTES {
                anyhow::bail!("MCP response exceeded 16 MiB limit");
            }
            let Ok(val) = serde_json::from_slice::<Value>(&buf) else {
                // Ignore non-JSON log lines printed to stdout.
                continue;
            };
            if let Some(id) = val.get("id").and_then(Value::as_u64)
                && want_ids.contains(&id)
            {
                return Ok((id, val));
            }
        }
    })
    .await
    .context("timed out waiting for MCP server response")?
}

async fn stop_child_group(child: &mut tokio::process::Child, pid: Option<u32>) {
    if tokio::time::timeout(LIVE_GRACE, child.wait()).await.is_ok() {
        return;
    }
    #[cfg(unix)]
    if let Some(p) = pid {
        let pgid = -(p as libc::pid_t);
        // SAFETY: sending SIGTERM/SIGKILL to the child's own process group.
        unsafe {
            libc::kill(pgid, libc::SIGTERM);
        }
        if tokio::time::timeout(LIVE_GRACE, child.wait()).await.is_ok() {
            return;
        }
        unsafe {
            libc::kill(pgid, libc::SIGKILL);
        }
    }
    let _ = pid;
    let _ = child.kill().await;
    let _ = child.wait().await;
}

async fn probe_http(
    server: &McpServerConfig,
    timeout: Duration,
    client_version: &str,
) -> ProbeOutcome {
    let url = server.url.as_deref().unwrap_or_default();
    let client = match reqwest::Client::builder().timeout(timeout).build() {
        Ok(c) => c,
        Err(err) => return ProbeOutcome::Failed(format!("building HTTP client: {err}")),
    };

    let mut base_headers = reqwest::header::HeaderMap::new();
    for (k, v) in &server.headers {
        let resolved = match v {
            EnvValue::Literal(s) => s.clone(),
            EnvValue::FromEnv { from_env } => std::env::var(from_env).unwrap_or_default(),
        };
        if let (Ok(name), Ok(val)) = (
            reqwest::header::HeaderName::from_bytes(k.as_bytes()),
            reqwest::header::HeaderValue::from_str(&resolved),
        ) {
            base_headers.insert(name, val);
        }
    }
    if let Some(var) = server.bearer_token_env.as_deref()
        && let Ok(tok) = std::env::var(var)
        && let Ok(val) = reqwest::header::HeaderValue::from_str(&format!("Bearer {tok}"))
    {
        base_headers.insert(reqwest::header::AUTHORIZATION, val);
    }

    let mut session_id: Option<String> = None;
    let mut protocol_header: Option<String> = None;

    // Stage 1: modern `server/discover`.
    let discover_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "server/discover",
        "params": modern_params(client_version, None),
    });

    let stage1 = http_rpc(
        &client,
        url,
        &base_headers,
        &mut session_id,
        Some(LIVE_PROTOCOL_VERSION),
        "server/discover",
        &discover_req,
        Some(1),
    )
    .await;

    let mut next_id = 2u64;
    let handshake = match stage1 {
        Ok(HttpRpcOutcome::Unauthorized(meta)) => {
            return ProbeOutcome::Unauthorized {
                auth_metadata: meta,
            };
        }
        Ok(HttpRpcOutcome::Response(resp)) => {
            if let Some(err) = resp.get("error") {
                let code = err.get("code").and_then(Value::as_i64).unwrap_or(0);
                if (-32099..=-32020).contains(&code) {
                    let msg = err
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("error");
                    return ProbeOutcome::Failed(format!(
                        "MCP server/discover error {code}: {msg}"
                    ));
                }
                http_legacy_initialize(
                    &client,
                    url,
                    &base_headers,
                    &mut session_id,
                    &mut protocol_header,
                    &mut next_id,
                    client_version,
                )
                .await
            } else {
                parse_discover_result(resp.get("result")).map(Ok)
            }
        }
        Ok(HttpRpcOutcome::FallbackStatus) => {
            http_legacy_initialize(
                &client,
                url,
                &base_headers,
                &mut session_id,
                &mut protocol_header,
                &mut next_id,
                client_version,
            )
            .await
        }
        Err(err) => return ProbeOutcome::Failed(format!("{err:#}")),
    };

    let (protocol_version, server_name, server_version, has_tools) = match handshake {
        Ok(Ok(tuple)) => tuple,
        Ok(Err(auth_meta)) => {
            return ProbeOutcome::Unauthorized {
                auth_metadata: auth_meta,
            };
        }
        Err(err) => return ProbeOutcome::Failed(format!("{err:#}")),
    };
    protocol_header = Some(protocol_version.clone());

    let mut names = Vec::new();
    let mut hashes = BTreeMap::new();
    let mut tokens = 0usize;

    if has_tools {
        let modern = protocol_version == LIVE_PROTOCOL_VERSION;
        let mut cursor: Option<String> = None;
        for _ in 0..LIVE_MAX_PAGES {
            let id = next_id;
            next_id += 1;
            let params = if modern {
                modern_params(client_version, cursor.as_deref())
            } else {
                match &cursor {
                    Some(c) => json!({ "cursor": c }),
                    None => json!({}),
                }
            };
            let req = json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/list",
                "params": params,
            });
            match http_rpc(
                &client,
                url,
                &base_headers,
                &mut session_id,
                protocol_header.as_deref(),
                "tools/list",
                &req,
                Some(id),
            )
            .await
            {
                Ok(HttpRpcOutcome::Response(resp)) => {
                    if let Some(err) = resp.get("error") {
                        let msg = err
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("error");
                        close_http_session(&client, url, &base_headers, session_id.as_deref())
                            .await;
                        return ProbeOutcome::Failed(format!("MCP tools/list failed: {msg}"));
                    }
                    cursor = collect_tools_page(
                        resp.get("result"),
                        &mut names,
                        &mut hashes,
                        &mut tokens,
                    );
                    if cursor.is_none() {
                        break;
                    }
                }
                Ok(HttpRpcOutcome::Unauthorized(meta)) => {
                    close_http_session(&client, url, &base_headers, session_id.as_deref()).await;
                    return ProbeOutcome::Unauthorized {
                        auth_metadata: meta,
                    };
                }
                Ok(HttpRpcOutcome::FallbackStatus) => {
                    close_http_session(&client, url, &base_headers, session_id.as_deref()).await;
                    return ProbeOutcome::Failed("MCP tools/list returned HTTP 4xx".into());
                }
                Err(err) => {
                    close_http_session(&client, url, &base_headers, session_id.as_deref()).await;
                    return ProbeOutcome::Failed(format!("{err:#}"));
                }
            }
        }
    }

    close_http_session(&client, url, &base_headers, session_id.as_deref()).await;
    names.sort();

    ProbeOutcome::Connected {
        result: LiveProbeResult {
            protocol_version,
            server_name,
            server_version,
            tool_names: names,
            tool_tokens: tokens,
            auth_metadata: None,
        },
        tool_hashes: hashes,
    }
}

enum HttpRpcOutcome {
    Response(Value),
    Unauthorized(Option<String>),
    FallbackStatus,
}

#[allow(clippy::too_many_arguments)]
async fn http_rpc(
    client: &reqwest::Client,
    url: &str,
    base_headers: &reqwest::header::HeaderMap,
    session_id: &mut Option<String>,
    protocol_version: Option<&str>,
    method: &str,
    body: &Value,
    want_id: Option<u64>,
) -> anyhow::Result<HttpRpcOutcome> {
    let mut req = client
        .post(url)
        .headers(base_headers.clone())
        .header("Accept", "application/json, text/event-stream")
        .header("Mcp-Method", method)
        .json(body);

    if let Some(proto) = protocol_version {
        req = req.header("MCP-Protocol-Version", proto);
    }
    if let Some(sid) = session_id.as_deref() {
        req = req.header("Mcp-Session-Id", sid);
    }

    let resp = req.send().await.with_context(|| format!("POST {url}"))?;
    if let Some(sid) = resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
    {
        *session_id = Some(sid.to_string());
    }

    let status = resp.status();
    if status == reqwest::StatusCode::UNAUTHORIZED {
        let meta = resp
            .headers()
            .get(reqwest::header::WWW_AUTHENTICATE)
            .and_then(|v| v.to_str().ok())
            .and_then(extract_resource_metadata);
        return Ok(HttpRpcOutcome::Unauthorized(meta));
    }
    if status == reqwest::StatusCode::BAD_REQUEST {
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let text = resp.text().await.unwrap_or_default();
        let parsed = if content_type.starts_with("text/event-stream") {
            want_id.and_then(|id| parse_sse_response(&text, id).ok())
        } else {
            serde_json::from_str::<Value>(&text).ok()
        };
        if let Some(val) = parsed
            && val.get("error").is_some()
        {
            return Ok(HttpRpcOutcome::Response(val));
        }
        return Ok(HttpRpcOutcome::FallbackStatus);
    }
    if matches!(
        status,
        reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::METHOD_NOT_ALLOWED
    ) {
        return Ok(HttpRpcOutcome::FallbackStatus);
    }
    if !status.is_success() {
        anyhow::bail!("HTTP {status} from {url}");
    }

    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let text = resp.text().await?;

    if want_id.is_none() || text.trim().is_empty() {
        return Ok(HttpRpcOutcome::Response(Value::Null));
    }

    if content_type.starts_with("text/event-stream") {
        let target_id = want_id.unwrap();
        let val = parse_sse_response(&text, target_id)?;
        return Ok(HttpRpcOutcome::Response(val));
    }

    let val: Value = serde_json::from_str(&text).context("decoding JSON-RPC response")?;
    Ok(HttpRpcOutcome::Response(val))
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
async fn http_legacy_initialize(
    client: &reqwest::Client,
    url: &str,
    base_headers: &reqwest::header::HeaderMap,
    session_id: &mut Option<String>,
    protocol_header: &mut Option<String>,
    next_id: &mut u64,
    client_version: &str,
) -> anyhow::Result<Result<(String, Option<String>, Option<String>, bool), Option<String>>> {
    let id = *next_id;
    *next_id += 1;
    let req = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "initialize",
        "params": {
            "protocolVersion": LEGACY_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": { "name": "harsync", "version": client_version }
        }
    });

    match http_rpc(
        client,
        url,
        base_headers,
        session_id,
        None,
        "initialize",
        &req,
        Some(id),
    )
    .await?
    {
        HttpRpcOutcome::Unauthorized(meta) => Ok(Err(meta)),
        HttpRpcOutcome::FallbackStatus => anyhow::bail!("MCP initialize rejected with HTTP 4xx"),
        HttpRpcOutcome::Response(resp) => {
            if let Some(err) = resp.get("error") {
                let msg = err
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("error");
                anyhow::bail!("MCP initialize failed: {msg}");
            }
            let parsed = parse_initialize_result(resp.get("result"))?;
            *protocol_header = Some(parsed.0.clone());

            let notif = json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized"
            });
            let _ = http_rpc(
                client,
                url,
                base_headers,
                session_id,
                protocol_header.as_deref(),
                "notifications/initialized",
                &notif,
                None,
            )
            .await;
            Ok(Ok(parsed))
        }
    }
}

async fn close_http_session(
    client: &reqwest::Client,
    url: &str,
    base_headers: &reqwest::header::HeaderMap,
    session_id: Option<&str>,
) {
    if let Some(sid) = session_id {
        let _ = client
            .delete(url)
            .headers(base_headers.clone())
            .header("Mcp-Session-Id", sid)
            .send()
            .await;
    }
}

fn parse_sse_response(body: &str, want_id: u64) -> anyhow::Result<Value> {
    let mut data_lines: Vec<&str> = Vec::new();
    for line in body.lines().chain(std::iter::once("")) {
        let trimmed = line.trim_end_matches('\r');
        if trimmed.is_empty() {
            if !data_lines.is_empty() {
                let payload = data_lines.join("\n");
                data_lines.clear();
                if let Ok(val) = serde_json::from_str::<Value>(&payload)
                    && val.get("id").and_then(Value::as_u64) == Some(want_id)
                {
                    return Ok(val);
                }
            }
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("data:") {
            data_lines.push(rest.trim_start());
        }
    }
    anyhow::bail!("SSE stream ended without matching JSON-RPC response id {want_id}")
}

fn extract_resource_metadata(header: &str) -> Option<String> {
    let idx = header.find("resource_metadata=")?;
    let rest = &header[idx + "resource_metadata=".len()..];
    if let Some(quoted) = rest.strip_prefix('"') {
        let end = quoted.find('"')?;
        return Some(quoted[..end].to_string());
    }
    let end = rest.find([',', ' ']).unwrap_or(rest.len());
    Some(rest[..end].to_string())
}

fn parse_discover_result(
    result: Option<&Value>,
) -> anyhow::Result<(String, Option<String>, Option<String>, bool)> {
    let Some(obj) = result.and_then(Value::as_object) else {
        anyhow::bail!("empty MCP server/discover result");
    };
    let supported = obj
        .get("supportedVersions")
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter()
                .any(|v| v.as_str() == Some(LIVE_PROTOCOL_VERSION))
        });
    if !supported {
        anyhow::bail!("server/discover did not list {LIVE_PROTOCOL_VERSION} in supportedVersions");
    }
    let server_info = obj
        .get("_meta")
        .and_then(|m| m.get("io.modelcontextprotocol/serverInfo"))
        .or_else(|| obj.get("serverInfo"));
    let server_name = server_info
        .and_then(|s| s.get("name"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let server_version = server_info
        .and_then(|s| s.get("version"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let has_tools = obj
        .get("capabilities")
        .and_then(|c| c.get("tools"))
        .is_some_and(|v| !v.is_null());
    Ok((
        LIVE_PROTOCOL_VERSION.to_string(),
        server_name,
        server_version,
        has_tools,
    ))
}

fn parse_initialize_result(
    result: Option<&Value>,
) -> anyhow::Result<(String, Option<String>, Option<String>, bool)> {
    let Some(obj) = result.and_then(Value::as_object) else {
        anyhow::bail!("empty MCP initialize result");
    };
    let proto = obj
        .get("protocolVersion")
        .and_then(Value::as_str)
        .unwrap_or(LEGACY_PROTOCOL_VERSION)
        .to_string();
    let server_info = obj
        .get("_meta")
        .and_then(|m| m.get("io.modelcontextprotocol/serverInfo"))
        .or_else(|| obj.get("serverInfo"));
    let server_name = server_info
        .and_then(|s| s.get("name"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let server_version = server_info
        .and_then(|s| s.get("version"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let has_tools = obj
        .get("capabilities")
        .and_then(|c| c.get("tools"))
        .is_some_and(|v| !v.is_null());
    Ok((proto, server_name, server_version, has_tools))
}

fn collect_tools_page(
    result: Option<&Value>,
    names: &mut Vec<String>,
    hashes: &mut BTreeMap<String, String>,
    tokens: &mut usize,
) -> Option<String> {
    let obj = result?.as_object()?;
    if let Some(tools) = obj.get("tools").and_then(Value::as_array) {
        for tool in tools {
            let Some(name) = tool.get("name").and_then(Value::as_str) else {
                continue;
            };
            let desc = tool
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("");
            let schema = tool.get("inputSchema").unwrap_or(&Value::Null);
            names.push(name.to_string());
            hashes.insert(name.to_string(), canonical_tool_hash(name, desc, schema));
            *tokens += estimate_tool_tokens(name, desc, schema);
        }
    }
    obj.get("nextCursor")
        .and_then(Value::as_str)
        .filter(|c| !c.is_empty())
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resolve::resolve_targets;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn launcher_pin_checks_uvx_npx_and_docker() {
        assert!(check_launcher_pin("uvx", &["example-mcp-server==2.0.0".into()]).is_none());
        assert!(check_launcher_pin("uvx", &["example-mcp-server".into()]).is_some());
        assert!(check_launcher_pin("npx", &["-y".into(), "@scope/pkg@1.2.3".into()]).is_none());
        assert!(check_launcher_pin("npx", &["-y".into(), "@scope/pkg@latest".into()]).is_some());
        assert!(
            check_launcher_pin("docker", &["run".into(), "ghcr.io/a/b@sha256:abcd".into()])
                .is_none()
        );
        assert!(
            check_launcher_pin("docker", &["run".into(), "ghcr.io/a/b:latest".into()]).is_some()
        );
    }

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
}
