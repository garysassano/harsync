//! Live probe over MCP's streamable HTTP transport.

use std::time::Duration;

use anyhow::Context;
use reqwest::header::{
    ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, LOCATION,
    WWW_AUTHENTICATE,
};
use reqwest::{Client, Response, StatusCode, redirect};
use serde_json::{Value, json};
use tokio::time::{Instant, timeout_at};

use super::LIVE_PROTOCOL_VERSION;
use super::protocol::{self, MAX_MESSAGE_BYTES, Reply, Request, Session, Transport};
use crate::config::{EnvValue, McpServerConfig};
use crate::mcp::redact::mask_url;

const MAX_REDIRECTS: usize = 5;
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) async fn probe(
    server: &McpServerConfig,
    limit: Duration,
    client_version: &str,
) -> anyhow::Result<Session> {
    // Headers carry credentials, so they only go to the server they are meant for.
    let same_origin = redirect::Policy::custom(|attempt| {
        let first = attempt.previous().first();
        let stays = first.is_some_and(|url| url.origin() == attempt.url().origin());
        if stays && attempt.previous().len() <= MAX_REDIRECTS {
            attempt.follow()
        } else {
            attempt.stop()
        }
    });
    let mut http = Http {
        client: Client::builder()
            .redirect(same_origin)
            .build()
            .context("building HTTP client")?,
        url: server.url.clone().unwrap_or_default(),
        headers: configured_headers(server)?,
        session: None,
        protocol_version: Some(LIVE_PROTOCOL_VERSION.to_string()),
    };
    let session = protocol::run(&mut http, limit, client_version).await;
    http.close().await;
    session
}

fn configured_headers(server: &McpServerConfig) -> anyhow::Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    for (key, value) in &server.headers {
        let text = match value {
            EnvValue::Literal(text) => text.clone(),
            EnvValue::FromEnv { from_env } => std::env::var(from_env)
                .with_context(|| format!("headers.{key}: cannot read ${from_env}"))?,
        };
        let name = HeaderName::from_bytes(key.as_bytes())
            .with_context(|| format!("headers.{key}: not a valid header name"))?;
        headers.insert(name, header_value(&text, &format!("headers.{key}"))?);
    }
    if let Some(var) = server.bearer_token_env.as_deref() {
        let token =
            std::env::var(var).with_context(|| format!("bearer_token_env: cannot read ${var}"))?;
        headers.insert(
            AUTHORIZATION,
            header_value(&format!("Bearer {token}"), "bearer_token_env")?,
        );
    }
    Ok(headers)
}

fn header_value(text: &str, field: &str) -> anyhow::Result<HeaderValue> {
    let mut value = HeaderValue::from_str(text).map_err(|_| {
        anyhow::anyhow!("{field}: value has characters not allowed in a header, such as a newline")
    })?;
    value.set_sensitive(true);
    Ok(value)
}

struct Http {
    client: Client,
    url: String,
    headers: HeaderMap,
    session: Option<String>,
    protocol_version: Option<String>,
}

impl Http {
    /// Sends `body` and reads the reply to `id`, or nothing but the status without one.
    async fn post(&mut self, method: &str, body: &Value, id: Option<u64>) -> anyhow::Result<Reply> {
        let mut request = self
            .client
            .post(&self.url)
            .headers(self.headers.clone())
            .header(ACCEPT, "application/json, text/event-stream")
            .header("Mcp-Method", method)
            .json(body);
        // `initialize` negotiates the version, so it does not claim one.
        if let Some(version) = self
            .protocol_version
            .as_deref()
            .filter(|_| method != "initialize")
        {
            request = request.header("MCP-Protocol-Version", version);
        }
        if let Some(session) = &self.session {
            request = request.header("Mcp-Session-Id", session);
        }

        let response = request
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .with_context(|| format!("POST {}", mask_url(&self.url)))?;
        if let Some(session) = header(&response, "mcp-session-id") {
            self.session = Some(session.to_string());
        }

        let status = response.status();
        if status == StatusCode::UNAUTHORIZED {
            return Ok(Reply::Unauthorized(
                header(&response, WWW_AUTHENTICATE.as_str()).and_then(extract_resource_metadata),
            ));
        }
        if status.is_redirection() {
            let target = header(&response, LOCATION.as_str()).map_or_else(String::new, |to| {
                format!(" to {}, which is not followed", mask_url(to))
            });
            anyhow::bail!("HTTP {status} from {}{target}", mask_url(&self.url));
        }
        if !status.is_success() && !status.is_client_error() {
            anyhow::bail!("HTTP {status} from {}", mask_url(&self.url));
        }
        let Some(id) = id else {
            return Ok(Reply::Message(Value::Null));
        };

        let reply = read_reply(response, id).await;
        if status.is_client_error() {
            return Ok(match reply {
                Ok(Some(message)) if message.get("error").is_some() => Reply::Message(message),
                _ => Reply::Rejected(format!("HTTP {status}")),
            });
        }
        Ok(match reply? {
            Some(message) => Reply::Message(message),
            None => Reply::Rejected(format!("HTTP {status} with an empty body")),
        })
    }

    /// Ends the session, if the server opened one.
    async fn close(&self) {
        if let Some(session) = &self.session {
            let _ = self
                .client
                .delete(&self.url)
                .headers(self.headers.clone())
                .header("Mcp-Session-Id", session)
                .timeout(CLOSE_TIMEOUT)
                .send()
                .await;
        }
    }
}

impl Transport for Http {
    async fn request(&mut self, request: Request<'_>) -> anyhow::Result<Reply> {
        let body = request.body();
        timeout_at(
            request.deadline,
            self.post(request.method, &body, Some(request.id)),
        )
        .await
        .unwrap_or(Ok(Reply::TimedOut))
    }

    async fn notify(&mut self, method: &str, deadline: Instant) -> anyhow::Result<()> {
        let body = json!({ "jsonrpc": "2.0", "method": method });
        // Servers may not answer notifications properly; the next request tells.
        let _ = timeout_at(deadline, self.post(method, &body, None)).await;
        Ok(())
    }

    fn negotiated(&mut self, protocol_version: &str) {
        self.protocol_version = Some(protocol_version.to_string());
    }
}

fn header<'a>(response: &'a Response, name: &str) -> Option<&'a str> {
    response.headers().get(name)?.to_str().ok()
}

/// Reads the JSON-RPC message for `id`; `None` if the body is empty.
///
/// An event stream is read only up to that message, because servers may keep it open.
async fn read_reply(mut response: Response, id: u64) -> anyhow::Result<Option<Value>> {
    let is_stream = header(&response, CONTENT_TYPE.as_str())
        .is_some_and(|kind| kind.to_ascii_lowercase().starts_with("text/event-stream"));
    let mut events = EventStream::default();
    let mut body = Vec::new();
    let mut total = 0;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)?
    {
        total += chunk.len();
        anyhow::ensure!(
            total <= MAX_MESSAGE_BYTES,
            "MCP response exceeded the 16 MiB limit"
        );
        if !is_stream {
            body.extend_from_slice(&chunk);
        } else if let Some(message) = events.push(&chunk, id) {
            return Ok(Some(message));
        }
    }
    if is_stream {
        // The last event may lack its closing blank line.
        return match events.push(b"\n\n", id) {
            Some(message) => Ok(Some(message)),
            None => anyhow::bail!("event stream ended without a response to request {id}"),
        };
    }
    if body.trim_ascii().is_empty() {
        return Ok(None);
    }
    serde_json::from_slice(&body)
        .map(Some)
        .context("decoding JSON-RPC response")
}

/// Incremental parser for `text/event-stream`.
#[derive(Default)]
struct EventStream {
    line: Vec<u8>,
    data: Vec<u8>,
}

impl EventStream {
    /// Adds received bytes and returns the message with `id` once it is complete.
    fn push(&mut self, chunk: &[u8], id: u64) -> Option<Value> {
        for &byte in chunk {
            if byte != b'\n' {
                self.line.push(byte);
                continue;
            }
            let line = self.line.strip_suffix(b"\r").unwrap_or(&self.line);
            if line.is_empty() {
                let message = serde_json::from_slice::<Value>(&self.data);
                self.data.clear();
                if let Ok(message) = message
                    && message.get("id").and_then(Value::as_u64) == Some(id)
                    && message.get("method").is_none()
                {
                    return Some(message);
                }
            } else if let Some(data) = line.strip_prefix(b"data:") {
                self.data.extend_from_slice(data);
                self.data.push(b'\n');
            }
            self.line.clear();
        }
        None
    }
}

fn extract_resource_metadata(header: &str) -> Option<String> {
    let (_, rest) = header.split_once("resource_metadata=")?;
    let url = match rest.strip_prefix('"') {
        Some(quoted) => quoted.split_once('"')?.0,
        None => rest.split([',', ' ']).next().unwrap_or(rest),
    };
    Some(url.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_stream_handles_split_chunks_and_multiple_events() {
        let mut events = EventStream::default();
        assert_eq!(
            events.push(b": ping\r\n\r\ndata: {\"id\":1}\n\nda", 7),
            None
        );
        assert_eq!(events.push(b"ta: {\"id\":\ndata: 7}\r\n", 7), None);
        assert_eq!(events.push(b"\r\n", 7), Some(json!({ "id": 7 })));
    }
}
