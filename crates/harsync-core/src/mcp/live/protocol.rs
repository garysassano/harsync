//! The MCP conversation of a live probe, independent of the transport.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::time::Instant;

use super::{
    LEGACY_PROTOCOL_VERSION, LIVE_PROTOCOL_VERSION, LiveProbeResult, canonical_tool_hash,
    estimate_tool_tokens,
};

const MAX_PAGES: usize = 50;
/// Largest message, and largest reply stream, that is read from a server.
pub(super) const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

const DISCOVER_ID: u64 = 1;

/// What came back for a request.
pub(super) enum Reply {
    /// A JSON-RPC response, successful or not.
    Message(Value),
    /// The server did not understand the request; the text says how it refused.
    Rejected(String),
    /// HTTP 401, with the `resource_metadata` URL if there was one.
    Unauthorized(Option<String>),
    /// Nothing arrived before the deadline.
    TimedOut,
}

/// One JSON-RPC request.
pub(super) struct Request<'a> {
    pub id: u64,
    pub method: &'a str,
    pub params: Value,
    pub deadline: Instant,
    /// Earlier request whose result, if it still arrives, answers this one too.
    pub or_late_result_of: Option<u64>,
}

impl Request<'_> {
    pub fn body(&self) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": self.id,
            "method": self.method,
            "params": self.params,
        })
    }
}

pub(super) trait Transport {
    async fn request(&mut self, request: Request<'_>) -> anyhow::Result<Reply>;
    async fn notify(&mut self, method: &str, deadline: Instant) -> anyhow::Result<()>;
    /// Called once the protocol version is settled.
    fn negotiated(&mut self, protocol_version: &str);
}

/// Result of a conversation that did not fail.
pub(super) enum Session {
    Connected {
        result: LiveProbeResult,
        tool_hashes: BTreeMap<String, String>,
    },
    Unauthorized(Option<String>),
}

struct Handshake {
    protocol_version: String,
    server_name: Option<String>,
    server_version: Option<String>,
    has_tools: bool,
}

/// Connects with `server/discover`, falling back to `initialize`, and lists all tools.
pub(super) async fn run(
    transport: &mut impl Transport,
    timeout: Duration,
    client_version: &str,
) -> anyhow::Result<Session> {
    let start = Instant::now();
    let deadline = start + timeout;

    let discovered = transport
        .request(Request {
            id: DISCOVER_ID,
            method: "server/discover",
            params: modern_params(client_version, None),
            deadline: start + (timeout / 2).max(Duration::from_millis(200)).min(timeout),
            or_late_result_of: None,
        })
        .await?;
    let mut next_id = DISCOVER_ID + 1;
    let handshake = match discovered {
        Reply::Unauthorized(metadata) => return Ok(Session::Unauthorized(metadata)),
        Reply::Message(message) if is_modern_error(&message) => {
            let (code, text) = rpc_error(&message).unwrap_or_default();
            anyhow::bail!("MCP server/discover error {code}: {text}");
        }
        Reply::Message(message) if rpc_error(&message).is_none() => {
            parse_discover_result(&message)?
        }
        // A server from before `server/discover`, or one that is slow to start.
        reply => {
            let id = next_id;
            next_id += 1;
            let reply = transport
                .request(Request {
                    id,
                    method: "initialize",
                    params: json!({
                        "protocolVersion": LEGACY_PROTOCOL_VERSION,
                        "capabilities": {},
                        "clientInfo": { "name": "harsync", "version": client_version }
                    }),
                    deadline,
                    or_late_result_of: matches!(reply, Reply::TimedOut).then_some(DISCOVER_ID),
                })
                .await?;
            let message = match expect_result("initialize", reply)? {
                Ok(message) => message,
                Err(metadata) => return Ok(Session::Unauthorized(metadata)),
            };
            if message.get("id").and_then(Value::as_u64) == Some(DISCOVER_ID) {
                parse_discover_result(&message)?
            } else {
                let handshake = parse_initialize_result(&message)?;
                transport.negotiated(&handshake.protocol_version);
                transport
                    .notify("notifications/initialized", deadline)
                    .await?;
                handshake
            }
        }
    };
    transport.negotiated(&handshake.protocol_version);

    let mut tools = Tools::default();
    if handshake.has_tools {
        let modern = handshake.protocol_version == LIVE_PROTOCOL_VERSION;
        let mut cursor: Option<String> = None;
        let mut pages = 0;
        loop {
            pages += 1;
            anyhow::ensure!(
                pages <= MAX_PAGES,
                "MCP tools/list returned more than {MAX_PAGES} pages"
            );
            let params = match &cursor {
                _ if modern => modern_params(client_version, cursor.as_deref()),
                Some(cursor) => json!({ "cursor": cursor }),
                None => json!({}),
            };
            let reply = transport
                .request(Request {
                    id: next_id,
                    method: "tools/list",
                    params,
                    deadline,
                    or_late_result_of: None,
                })
                .await?;
            next_id += 1;
            let message = match expect_result("tools/list", reply)? {
                Ok(message) => message,
                Err(metadata) => return Ok(Session::Unauthorized(metadata)),
            };
            cursor = tools.add_page(&message);
            if cursor.is_none() {
                break;
            }
        }
    }

    Ok(Session::Connected {
        result: LiveProbeResult {
            protocol_version: handshake.protocol_version,
            server_name: handshake.server_name,
            server_version: handshake.server_version,
            tool_names: tools.names.into_iter().collect(),
            tool_tokens: tools.tokens,
            auth_metadata: None,
        },
        tool_hashes: tools.hashes,
    })
}

/// The successful message, or `Err` with the metadata of an HTTP 401.
fn expect_result(method: &str, reply: Reply) -> anyhow::Result<Result<Value, Option<String>>> {
    match reply {
        Reply::Unauthorized(metadata) => Ok(Err(metadata)),
        Reply::Rejected(how) => anyhow::bail!("MCP {method} was rejected: {how}"),
        Reply::TimedOut => anyhow::bail!("timed out waiting for the MCP {method} response"),
        Reply::Message(message) => match rpc_error(&message) {
            Some((_, text)) => anyhow::bail!("MCP {method} failed: {text}"),
            None => Ok(Ok(message)),
        },
    }
}

fn rpc_error(message: &Value) -> Option<(i64, String)> {
    let error = message.get("error").filter(|error| !error.is_null())?;
    let code = error.get("code").and_then(Value::as_i64).unwrap_or(0);
    let text = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("error");
    Some((code, text.to_string()))
}

/// Error codes only a server that knows `server/discover` returns.
fn is_modern_error(message: &Value) -> bool {
    rpc_error(message).is_some_and(|(code, _)| (-32099..=-32020).contains(&code))
}

fn modern_params(client_version: &str, cursor: Option<&str>) -> Value {
    let mut params = json!({
        "_meta": {
            "io.modelcontextprotocol/protocolVersion": LIVE_PROTOCOL_VERSION,
            "io.modelcontextprotocol/clientInfo": { "name": "harsync", "version": client_version },
            "io.modelcontextprotocol/clientCapabilities": {}
        }
    });
    if let Some(cursor) = cursor {
        params["cursor"] = json!(cursor);
    }
    params
}

fn parse_discover_result(message: &Value) -> anyhow::Result<Handshake> {
    let supported = message["result"]["supportedVersions"]
        .as_array()
        .is_some_and(|versions| versions.iter().any(|v| v == LIVE_PROTOCOL_VERSION));
    anyhow::ensure!(
        supported,
        "server/discover did not list {LIVE_PROTOCOL_VERSION} in supportedVersions"
    );
    Ok(handshake(
        &message["result"],
        LIVE_PROTOCOL_VERSION.to_string(),
    ))
}

fn parse_initialize_result(message: &Value) -> anyhow::Result<Handshake> {
    let result = &message["result"];
    anyhow::ensure!(result.is_object(), "empty MCP initialize result");
    let version = result["protocolVersion"]
        .as_str()
        .unwrap_or(LEGACY_PROTOCOL_VERSION);
    Ok(handshake(result, version.to_string()))
}

fn handshake(result: &Value, protocol_version: String) -> Handshake {
    let info = result["_meta"]
        .get("io.modelcontextprotocol/serverInfo")
        .unwrap_or(&result["serverInfo"]);
    let text = |key: &str| info[key].as_str().map(str::to_string);
    Handshake {
        protocol_version,
        server_name: text("name"),
        server_version: text("version"),
        has_tools: !result["capabilities"]["tools"].is_null(),
    }
}

#[derive(Default)]
struct Tools {
    names: BTreeSet<String>,
    hashes: BTreeMap<String, String>,
    tokens: usize,
}

impl Tools {
    /// Adds one `tools/list` page and returns the cursor of the next.
    fn add_page(&mut self, message: &Value) -> Option<String> {
        let result = &message["result"];
        for tool in result["tools"].as_array().into_iter().flatten() {
            let Some(name) = tool["name"].as_str() else {
                continue;
            };
            let description = tool["description"].as_str().unwrap_or_default();
            let schema = &tool["inputSchema"];
            self.names.insert(name.to_string());
            self.hashes.insert(
                name.to_string(),
                canonical_tool_hash(name, description, schema),
            );
            self.tokens += estimate_tool_tokens(name, description, schema);
        }
        result["nextCursor"]
            .as_str()
            .filter(|cursor| !cursor.is_empty())
            .map(str::to_string)
    }
}
