//! Live probe over a child process's standard streams.

use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::Context;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::time::{Instant, timeout, timeout_at};

use super::protocol::{self, MAX_MESSAGE_BYTES, Reply, Request, Session, Transport};
use super::redact_str;
use crate::config::{EnvValue, McpServerConfig};
use crate::paths::expand_home;

const GRACE: Duration = Duration::from_millis(500);
const STDERR_LINES: usize = 5;
const STDERR_LINE_MAX: usize = 200;
const STDERR_TAIL_BYTES: usize = 64 * 1024;

pub(super) async fn probe(
    server: &McpServerConfig,
    home: &Path,
    limit: Duration,
    client_version: &str,
    secrets: &[String],
) -> anyhow::Result<Session> {
    let raw = server.command.as_deref().unwrap_or_default();
    let mut command = Command::new(expand_home(raw, home));
    command
        .args(&server.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (key, value) in server.effective_env() {
        match value {
            EnvValue::Literal(text) => {
                command.env(key, text);
            }
            EnvValue::FromEnv { from_env } => {
                if let Ok(text) = std::env::var(&from_env) {
                    command.env(key, text);
                }
            }
        }
    }
    // Its own process group, so that whatever it starts can be stopped with it.
    #[cfg(unix)]
    command.process_group(0);

    let mut child = command
        .spawn()
        .with_context(|| format!("failed to start '{raw}'"))?;
    let group = child.id();
    let mut transport = Pipes {
        stdin: child.stdin.take().context("no stdin pipe")?,
        stdout: BufReader::new(child.stdout.take().context("no stdout pipe")?),
        line: Vec::new(),
    };
    let tail = Arc::new(Mutex::new(Tail::default()));
    let mut stderr = tokio::spawn(read_tail(
        child.stderr.take().context("no stderr pipe")?,
        Arc::clone(&tail),
    ));

    let session = protocol::run(&mut transport, limit, client_version).await;

    drop(transport);
    stop(&mut child, group).await;
    // A process that left the group can keep the pipe open.
    if timeout(GRACE, &mut stderr).await.is_err() {
        stderr.abort();
    }
    session.map_err(|err| {
        let lines = tail
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .lines(secrets);
        if lines.is_empty() {
            err
        } else {
            anyhow::anyhow!("{err:#}\nstderr:\n  {}", lines.join("\n  "))
        }
    })
}

struct Pipes {
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    /// Current line; kept here so that a timeout in the middle of one loses nothing.
    line: Vec<u8>,
}

impl Pipes {
    async fn send(&mut self, message: &Value, deadline: Instant) -> anyhow::Result<()> {
        let mut line = serde_json::to_vec(message)?;
        line.push(b'\n');
        timeout_at(deadline, async {
            self.stdin.write_all(&line).await?;
            self.stdin.flush().await
        })
        .await
        .context("timed out writing to the MCP server")?
        .context("writing to the MCP server")
    }

    /// Reads one line into `self.line`; false at the end of the stream.
    async fn read_line(&mut self) -> anyhow::Result<bool> {
        loop {
            let chunk = self.stdout.fill_buf().await?;
            if chunk.is_empty() {
                return Ok(!self.line.is_empty());
            }
            let newline = chunk.iter().position(|b| *b == b'\n');
            let used = newline.map_or(chunk.len(), |at| at + 1);
            self.line.extend_from_slice(&chunk[..used]);
            self.stdout.consume(used);
            anyhow::ensure!(
                self.line.len() <= MAX_MESSAGE_BYTES,
                "MCP response exceeded the 16 MiB limit"
            );
            if newline.is_some() {
                return Ok(true);
            }
        }
    }

    async fn reply_to(&mut self, id: u64, late: Option<u64>) -> anyhow::Result<Value> {
        while self.read_line().await? {
            // Servers also print log lines here; those are skipped.
            let message = serde_json::from_slice::<Value>(&self.line);
            self.line.clear();
            let Ok(message) = message else { continue };
            let Some(got) = message.get("id").and_then(Value::as_u64) else {
                continue;
            };
            let is_reply = message.get("method").is_none();
            let is_late_result = Some(got) == late && message.get("error").is_none();
            if is_reply && (got == id || is_late_result) {
                return Ok(message);
            }
        }
        anyhow::bail!("server closed stdout before responding")
    }
}

impl Transport for Pipes {
    async fn request(&mut self, request: Request<'_>) -> anyhow::Result<Reply> {
        let sent = self.send(&request.body(), request.deadline).await;
        // A server that no longer reads may have said why, or closed its output,
        // which is the better error; but do not wait long for it.
        let deadline = match &sent {
            Ok(()) => request.deadline,
            Err(_) => request.deadline.min(Instant::now() + GRACE),
        };
        let reply = self.reply_to(request.id, request.or_late_result_of);
        match timeout_at(deadline, reply).await {
            Ok(reply) => reply.map(Reply::Message),
            Err(_) => sent.map(|()| Reply::TimedOut),
        }
    }

    async fn notify(&mut self, method: &str, deadline: Instant) -> anyhow::Result<()> {
        self.send(&json!({ "jsonrpc": "2.0", "method": method }), deadline)
            .await
    }

    fn negotiated(&mut self, _protocol_version: &str) {}
}

/// Waits for the child to leave on its own, then stops it and all it started.
async fn stop(child: &mut Child, group: Option<u32>) {
    let exited = timeout(GRACE, child.wait()).await.is_ok();
    #[cfg(unix)]
    if let Some(group) = group.and_then(|id| libc::pid_t::try_from(id).ok()) {
        if !exited {
            // SAFETY: `kill` takes no pointers; the group is the child's own.
            unsafe { libc::kill(-group, libc::SIGTERM) };
            let _ = timeout(GRACE, child.wait()).await;
        }
        // Even if the child is gone, processes it started may not be.
        // SAFETY: as above.
        unsafe { libc::kill(-group, libc::SIGKILL) };
    }
    #[cfg(not(unix))]
    let _ = (group, exited);
    let _ = child.kill().await;
}

/// The last part of what a process wrote.
#[derive(Default)]
struct Tail {
    bytes: Vec<u8>,
    cut: bool,
}

impl Tail {
    fn push(&mut self, chunk: &[u8]) {
        self.bytes.extend_from_slice(chunk);
        if self.bytes.len() > STDERR_TAIL_BYTES {
            self.bytes.drain(..self.bytes.len() - STDERR_TAIL_BYTES);
            self.cut = true;
        }
    }

    /// The last few lines. Secrets are masked before anything is shortened, so
    /// that no part of one is left over.
    fn lines(&self, secrets: &[String]) -> Vec<String> {
        let mut bytes = self.bytes.as_slice();
        if self.cut {
            let first_end = bytes.iter().position(|b| *b == b'\n');
            bytes = first_end.map_or(&[], |at| &bytes[at + 1..]);
        }
        let text = redact_str(&String::from_utf8_lossy(bytes), secrets);
        let lines: Vec<&str> = text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect();
        lines[lines.len().saturating_sub(STDERR_LINES)..]
            .iter()
            .map(|line| line.chars().take(STDERR_LINE_MAX).collect())
            .collect()
    }
}

async fn read_tail(mut stderr: ChildStderr, tail: Arc<Mutex<Tail>>) {
    let mut chunk = [0; 4096];
    while let Ok(read @ 1..) = stderr.read(&mut chunk).await {
        tail.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(&chunk[..read]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stderr_tail_never_shows_part_of_a_secret() {
        let secrets = ["super-secret-value".to_string()];
        let mut tail = Tail::default();
        tail.push(b"\xff\xfe not utf-8\n");
        tail.push(format!("{}super-secret-value\n", "x".repeat(STDERR_LINE_MAX - 5)).as_bytes());
        let lines = tail.lines(&secrets);
        assert_eq!(lines.len(), 2);
        assert!(!lines[1].contains("super"), "{}", lines[1]);

        let mut tail = Tail::default();
        tail.push(b"super-secret-value ");
        tail.push(&vec![b'x'; STDERR_TAIL_BYTES - 10]);
        tail.push(b"\nlast\n");
        assert_eq!(tail.lines(&secrets), ["last"]);
    }
}
