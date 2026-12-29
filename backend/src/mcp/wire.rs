//! One immutable epoch per pipe pair; protocol input is never inherited from the host.
use super::{McpStdioOptions, http};
use anyhow::Result;
#[cfg(not(target_family = "wasm"))]
use anyhow::{Context, ensure};
use serde_json::{Value, json};
#[cfg(not(target_family = "wasm"))]
use std::{
    io::{BufRead, BufReader, Write},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

pub(super) fn server_method(value: &Value) -> Option<&str> {
    if value.get("result").is_some() || value.get("error").is_some() {
        return None;
    }
    value.get("method")?.as_str()
}

pub(super) fn reply_id(value: &Value) -> Option<u64> {
    if value.get("method").is_some()
        || value.get("result").is_some() == value.get("error").is_some()
    {
        return None;
    }
    value.get("id")?.as_u64()
}

pub(super) enum Incoming {
    Frame(u64, Value),
    Initialized(u64),
}

pub(super) enum Transport {
    Stdio(Pipe),
    Http(http::Http),
}

pub(super) enum Issued {
    Stdio,
    Http(http::ToolPost),
}

impl Transport {
    pub fn send(&self, value: Value) -> Result<()> {
        match self {
            Self::Stdio(p) => p.send(value),
            Self::Http(h) => h.send(value),
        }
    }

    pub fn issue_call(&self, packet: Value) -> Result<Issued> {
        match self {
            Self::Stdio(p) => {
                p.send(packet)?;
                Ok(Issued::Stdio)
            }
            Self::Http(h) => Ok(Issued::Http(h.issue_call(packet)?)),
        }
    }

    pub fn request_cancel(&self, issued: &Issued, rpc: u64) {
        let should_send = match (self, issued) {
            (Self::Stdio(_), Issued::Stdio) => true, // same FIFO as tools/call
            (Self::Http(_), Issued::Http(post)) => post.cancel(),
            _ => false,
        };
        if should_send {
            // A notification has no outer ID or tool result. An enqueue
            // failure is not retried and cannot confirm any outcome.
            let _ = self.send(json!({
                "jsonrpc":"2.0", "method":"notifications/cancelled", "params":{"requestId":rpc}
            }));
        }
    }

    pub fn poll(&self) -> Option<Incoming> {
        match self {
            Self::Stdio(p) => p.poll().map(|(epoch, value)| Incoming::Frame(epoch, value)),
            Self::Http(h) => h.poll(),
        }
    }

    pub fn closed(&self) -> bool {
        match self {
            Self::Stdio(p) => p.closed(),
            Self::Http(h) => h.closed(),
        }
    }

    pub fn expired_route(&self) -> Option<http::Route> {
        match self {
            Self::Stdio(_) => None,
            Self::Http(h) => h.expired_route(),
        }
    }
}

#[cfg(not(target_family = "wasm"))]
pub(super) struct Pipe {
    send: mpsc::Sender<Vec<u8>>,
    read: mpsc::Receiver<(u64, Value)>,
    stop: Arc<AtomicBool>,
}

#[cfg(not(target_family = "wasm"))]
impl Pipe {
    pub fn spawn(
        epoch: u64,
        options: McpStdioOptions,
        env: std::collections::BTreeMap<String, String>,
    ) -> Result<Self> {
        let (send, input) = mpsc::channel::<Vec<u8>>();
        let (output, read) = mpsc::channel::<(u64, Value)>();
        let stop = Arc::new(AtomicBool::new(false));
        let child_stop = stop.clone();
        thread::Builder::new()
            .name("dl-mcp-stdio".into())
            .spawn(move || {
                if supervise(epoch, options, env, input, output, &child_stop).is_err() {
                    child_stop.store(true, Ordering::Release);
                }
            })?;
        Ok(Self { send, read, stop })
    }

    pub fn send(&self, value: Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(&value)?;
        ensure!(!self.closed(), "MCP pipe is closed");
        bytes.push(b'\n');
        self.send
            .send(bytes)
            .map_err(|_| anyhow::anyhow!("MCP pipe unavailable"))
    }

    pub fn poll(&self) -> Option<(u64, Value)> {
        self.read.try_recv().ok()
    }

    pub fn closed(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }
}

#[cfg(not(target_family = "wasm"))]
impl Drop for Pipe {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

#[cfg(not(target_family = "wasm"))]
fn supervise(
    epoch: u64,
    options: McpStdioOptions,
    env: std::collections::BTreeMap<String, String>,
    input: mpsc::Receiver<Vec<u8>>,
    output: mpsc::Sender<(u64, Value)>,
    stop: &Arc<AtomicBool>,
) -> Result<()> {
    if stop.load(Ordering::Acquire) {
        return Ok(());
    }
    let mut command = Command::new(options.program);
    command
        .args(options.args)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    if let Some(root) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", root);
    }
    command.envs(env);
    let mut child = command
        .spawn()
        .context("Could not start installed MCP peer")?;
    let result = (|| -> Result<()> {
        let mut stdin = child.stdin.take().context("MCP child stdin missing")?;
        let stdout = child.stdout.take().context("MCP child stdout missing")?;
        let writer_stop = stop.clone();
        thread::Builder::new()
            .name("dl-mcp-write".into())
            .spawn(move || {
                while let Ok(bytes) = input.recv() {
                    if writer_stop.load(Ordering::Acquire) {
                        break;
                    }
                    if stdin
                        .write_all(&bytes)
                        .and_then(|()| stdin.flush())
                        .is_err()
                    {
                        writer_stop.store(true, Ordering::Release);
                        break;
                    }
                }
            })?;
        let reader_stop = stop.clone();
        thread::Builder::new()
            .name("dl-mcp-read".into())
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                while !reader_stop.load(Ordering::Acquire) {
                    let mut line = Vec::new();
                    if reader.read_until(b'\n', &mut line).is_err() || line.last() != Some(&b'\n') {
                        break;
                    }
                    let Ok(crate::agent_tool::StrictValue(value)) = serde_json::from_slice(&line)
                    else {
                        break;
                    };
                    if output.send((epoch, value)).is_err() {
                        break;
                    }
                }
                reader_stop.store(true, Ordering::Release);
            })?;
        while !stop.load(Ordering::Acquire) && child.try_wait()?.is_none() {
            thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    })();
    stop.store(true, Ordering::Release);
    let _ = child.kill();
    let _ = child.wait();
    result
}

#[cfg(target_family = "wasm")]
pub(super) struct Pipe;

#[cfg(target_family = "wasm")]
impl Pipe {
    pub fn spawn(
        _epoch: u64,
        _options: McpStdioOptions,
        _env: std::collections::BTreeMap<String, String>,
    ) -> Result<Self> {
        anyhow::bail!("MCP stdio transport is unavailable in the browser; use Streamable HTTP")
    }

    pub fn send(&self, _value: Value) -> Result<()> {
        anyhow::bail!("MCP pipe is closed")
    }

    pub fn poll(&self) -> Option<(u64, Value)> {
        None
    }

    pub fn closed(&self) -> bool {
        true
    }
}
