//! Wire-level conformance tests for MCP `2026-07-28` (stateless Streamable HTTP
//! and stdio) and `2025-11-25` legacy session fallback.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use harsync_core::config::Config;
use harsync_core::mcp::live::{
    CheckOptions, LEGACY_PROTOCOL_VERSION, LIVE_PROTOCOL_VERSION, check_mcp_servers,
};
use harsync_core::paths::Env;
use harsync_core::resolve::resolve_targets;
use harsync_core::state::{Cache, State};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn mcp_2026_07_28_streamable_http_headers_envelope_and_pagination() {
    let server = MockServer::start().await;
    let list_calls = Arc::new(AtomicUsize::new(0));
    let list_calls_clone = Arc::clone(&list_calls);

    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(move |req: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
            let rpc_method = body.get("method").and_then(Value::as_str).unwrap_or("");
            let id = body.get("id").and_then(Value::as_u64).unwrap_or(0);

            // Spec 2026-07-28 Streamable HTTP binding requires both headers on every POST.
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

            // Every 2026-07-28 request must carry the self-describing _meta envelope.
            let meta = body
                .get("params")
                .and_then(|p| p.get("_meta"))
                .and_then(Value::as_object);
            let valid_meta = meta.is_some_and(|m| {
                m.get("io.modelcontextprotocol/protocolVersion")
                    .and_then(Value::as_str)
                    == Some(LIVE_PROTOCOL_VERSION)
                    && m.get("io.modelcontextprotocol/clientInfo")
                        .and_then(Value::as_object)
                        .is_some()
                    && m.get("io.modelcontextprotocol/clientCapabilities")
                        .and_then(Value::as_object)
                        .is_some()
            });
            if !valid_meta {
                return ResponseTemplate::new(400).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32021, "message": "MissingMetaEnvelope" }
                }));
            }

            match rpc_method {
                "server/discover" => ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "_meta": {
                            "io.modelcontextprotocol/serverInfo": {
                                "name": "spec-http-server",
                                "version": "2.1.0"
                            }
                        },
                        "supportedVersions": [LIVE_PROTOCOL_VERSION],
                        "capabilities": { "tools": { "listChanged": false } }
                    }
                })),
                "tools/list" => {
                    let call_no = list_calls_clone.fetch_add(1, Ordering::SeqCst);
                    let cursor = body
                        .get("params")
                        .and_then(|p| p.get("cursor"))
                        .and_then(Value::as_str);
                    if call_no == 0 {
                        assert!(cursor.is_none(), "first page must not send a cursor");
                        ResponseTemplate::new(200).set_body_json(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "tools": [
                                    { "name": "beta_tool", "description": "Second alphabetically", "inputSchema": { "type": "object" } }
                                ],
                                "nextCursor": "page-2"
                            }
                        }))
                    } else {
                        assert_eq!(cursor, Some("page-2"), "second page must forward cursor");
                        ResponseTemplate::new(200).set_body_json(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "tools": [
                                    { "name": "alpha_tool", "description": "First alphabetically", "inputSchema": { "type": "object" } }
                                ]
                            }
                        }))
                    }
                }
                other => panic!("unexpected MCP method: {other}"),
            }
        })
        .mount(&server)
        .await;

    let tmp = tempfile::tempdir().unwrap();
    let cfg = Config::parse(&format!(
        r#"
[harnesses]
claude = true

[mcp.spec-http]
url = "{}/mcp"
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
            timeout: Duration::from_secs(5),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert!(report.ok, "unexpected report: {report:?}");
    assert_eq!(list_calls.load(Ordering::SeqCst), 2);
    let live = report.servers[0].live.as_ref().unwrap();
    assert_eq!(live.protocol_version, LIVE_PROTOCOL_VERSION);
    assert_eq!(live.server_name.as_deref(), Some("spec-http-server"));
    assert_eq!(live.server_version.as_deref(), Some("2.1.0"));
    assert_eq!(live.tool_names, vec!["alpha_tool", "beta_tool"]);
    assert_eq!(state.tool_pins["spec-http"].len(), 2);
}

#[tokio::test]
async fn mcp_2025_11_25_http_fallback_after_400_and_deletes_session() {
    let server = MockServer::start().await;
    let deleted_session = Arc::new(AtomicBool::new(false));
    let deleted_clone = Arc::clone(&deleted_session);

    Mock::given(method("POST"))
        .and(path("/legacy"))
        .respond_with(|req: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
            let rpc_method = body.get("method").and_then(Value::as_str).unwrap_or("");
            let id = body.get("id").and_then(Value::as_u64).unwrap_or(0);

            match rpc_method {
                // Legacy 2025-11-25 server rejects unknown 2026-07-28 protocol header with HTTP 400.
                "server/discover" => ResponseTemplate::new(400).set_body_string("Unsupported MCP-Protocol-Version"),
                "initialize" => {
                    assert!(
                        req.headers.get("mcp-protocol-version").is_none(),
                        "legacy initialize must not send 2026-07-28 header"
                    );
                    ResponseTemplate::new(200)
                        .insert_header("Mcp-Session-Id", "sess-legacy-42")
                        .set_body_json(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocolVersion": LEGACY_PROTOCOL_VERSION,
                                "serverInfo": { "name": "legacy-http", "version": "1.0.0" },
                                "capabilities": { "tools": {} }
                            }
                        }))
                }
                "notifications/initialized" => {
                    assert_eq!(
                        req.headers.get("mcp-session-id").and_then(|v| v.to_str().ok()),
                        Some("sess-legacy-42")
                    );
                    ResponseTemplate::new(202)
                }
                "tools/list" => {
                    assert_eq!(
                        req.headers.get("mcp-session-id").and_then(|v| v.to_str().ok()),
                        Some("sess-legacy-42")
                    );
                    assert_eq!(
                        req.headers
                            .get("mcp-protocol-version")
                            .and_then(|v| v.to_str().ok()),
                        Some(LEGACY_PROTOCOL_VERSION)
                    );
                    ResponseTemplate::new(200).set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "tools": [
                                { "name": "legacy_ping", "description": "Ping", "inputSchema": { "type": "object" } }
                            ]
                        }
                    }))
                }
                other => panic!("unexpected legacy method: {other}"),
            }
        })
        .mount(&server)
        .await;

    Mock::given(method("DELETE"))
        .and(path("/legacy"))
        .respond_with(move |req: &wiremock::Request| {
            if req
                .headers
                .get("mcp-session-id")
                .and_then(|v| v.to_str().ok())
                == Some("sess-legacy-42")
            {
                deleted_clone.store(true, Ordering::SeqCst);
            }
            ResponseTemplate::new(200)
        })
        .mount(&server)
        .await;

    let tmp = tempfile::tempdir().unwrap();
    let cfg = Config::parse(&format!(
        r#"
[harnesses]
claude = true

[mcp.legacy-http]
url = "{}/legacy"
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
            timeout: Duration::from_secs(5),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert!(report.ok, "unexpected report: {report:?}");
    let live = report.servers[0].live.as_ref().unwrap();
    assert_eq!(live.protocol_version, LEGACY_PROTOCOL_VERSION);
    assert_eq!(live.server_name.as_deref(), Some("legacy-http"));
    assert_eq!(live.tool_names, vec!["legacy_ping"]);
    assert!(
        deleted_session.load(Ordering::SeqCst),
        "legacy HTTP probe must DELETE the session on close"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn mcp_2026_07_28_stdio_stateless_discover_and_pagination() {
    let tmp = tempfile::tempdir().unwrap();
    let script = r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"server/discover"'*)
      case "$line" in
        *'"io.modelcontextprotocol/clientCapabilities"'*'"io.modelcontextprotocol/clientInfo"'*'"io.modelcontextprotocol/protocolVersion":"2026-07-28"'*)
          printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"_meta":{"io.modelcontextprotocol/serverInfo":{"name":"modern-stdio","version":"3.0.0"}},"supportedVersions":["2026-07-28"],"capabilities":{"tools":{}}}}'
          ;;
        *)
          printf '%s\n' '{"jsonrpc":"2.0","id":1,"error":{"code":-32021,"message":"missing _meta envelope"}}'
          ;;
      esac
      ;;
    *'"method":"tools/list"'*'"cursor":"p2"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"tools":[{"name":"a_second_page","description":"Page 2","inputSchema":{"type":"object"}}]}}'
      ;;
    *'"method":"tools/list"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"z_first_page","description":"Page 1","inputSchema":{"type":"object"}}],"nextCursor":"p2"}}'
      ;;
    *'"method":"initialize"'*)
      echo "unexpected legacy initialize on modern 2026-07-28 stdio server" >&2
      exit 1
      ;;
  esac
done
"#;

    let cfg = Config::parse(&format!(
        r#"
[harnesses]
claude = true

[mcp.modern-stdio]
command = "/bin/sh"
args = ["-c", {script:?}]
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

    assert!(report.ok, "unexpected report: {report:?}");
    let live = report.servers[0].live.as_ref().unwrap();
    assert_eq!(live.protocol_version, LIVE_PROTOCOL_VERSION);
    assert_eq!(live.server_name.as_deref(), Some("modern-stdio"));
    assert_eq!(live.server_version.as_deref(), Some("3.0.0"));
    assert_eq!(live.tool_names, vec!["a_second_page", "z_first_page"]);
}
