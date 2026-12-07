//! DL.AgentMcp.StreamableHttp: one exchange per POST, no POST replay.
use super::{
    DEADLINE, McpHttpOptions, VERSION,
    wire::{Incoming, reply_id, server_method},
};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    io::{BufRead, BufReader, Read},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, Ordering},
        mpsc,
    },
    thread,
};
use ureq::http::{HeaderMap, HeaderName, HeaderValue};

const OPEN: u8 = 0;
const FAILED: u8 = 1;
const EXPIRED: u8 = 2;
const STOPPED: u8 = 3;
const POST_QUEUED: u8 = 0;
const POST_STARTED: u8 = 1;
const POST_FINISHED: u8 = 2;
const POST_CANCELLED: u8 = 3;
const POST_CANCELLING: u8 = 4;
const SESSION: &str = "mcp-session-id";
const PROTOCOL: &str = "mcp-protocol-version";

#[derive(Clone)]
pub(super) struct Route {
    endpoint: url::Url,
    headers: HeaderMap,
    agent: ureq::Agent,
}

impl Route {
    pub fn new(options: McpHttpOptions) -> Result<Self> {
        Self::with_headers(options, &Default::default())
    }

    pub fn with_headers(
        options: McpHttpOptions,
        extra: &std::collections::BTreeMap<String, String>,
    ) -> Result<Self> {
        let endpoint = url::Url::parse(&options.endpoint)
            .map_err(|_| anyhow::anyhow!("Invalid MCP endpoint URL"))?;
        let loopback = match endpoint.host() {
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            _ => false,
        };
        ensure!(
            (endpoint.scheme() == "https" || (endpoint.scheme() == "http" && loopback))
                && endpoint.host().is_some()
                && endpoint.username().is_empty()
                && endpoint.password().is_none()
                && endpoint.query().is_none()
                && endpoint.fragment().is_none(),
            "MCP endpoint must use HTTPS or a loopback HTTP address, without credentials, query or fragment"
        );
        let mut headers = HeaderMap::new();
        for (name, value) in extra {
            let name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| anyhow::anyhow!("Invalid MCP header name"))?;
            ensure!(
                !matches!(
                    name.as_str(),
                    "host"
                        | "content-length"
                        | "transfer-encoding"
                        | "accept"
                        | "content-type"
                        | SESSION
                        | PROTOCOL
                ),
                "MCP protocol headers are set by the client"
            );
            let mut value = HeaderValue::from_str(value)
                .map_err(|_| anyhow::anyhow!("Invalid MCP header value"))?;
            value.set_sensitive(true);
            ensure!(
                headers.insert(name, value).is_none(),
                "Duplicate MCP header name"
            );
        }
        if let Some(token) = options.bearer {
            ensure!(
                !headers.contains_key("authorization"),
                "Provide either bearer or an Authorization header"
            );
            ensure!(
                !token.is_empty()
                    && token.len() <= 4096
                    && token.bytes().all(|c| (0x21..=0x7e).contains(&c)),
                "Invalid MCP bearer token"
            );
            let mut value = HeaderValue::from_str(&format!("Bearer {token}"))?;
            value.set_sensitive(true);
            headers.insert("authorization", value);
        }
        let agent = ureq::Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_connect(Some(DEADLINE))
            .build()
            .into();
        Ok(Self {
            endpoint,
            headers,
            agent,
        })
    }
}

pub(super) struct Http {
    state: Arc<Exchange>,
    incoming: mpsc::Receiver<Incoming>,
}

struct Exchange {
    epoch: u64,
    route: Route,
    session: Mutex<Option<HeaderValue>>,
    status: AtomicU8,
    outgoing: mpsc::Sender<Incoming>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Purpose {
    Initialize,
    Request(u64),
    Notification { initialized: bool },
    Cancellation,
    Response,
}

impl Purpose {
    fn of(packet: &Value) -> Result<Self> {
        Ok(match (packet["method"].as_str(), packet.get("id")) {
            (Some("initialize"), Some(id)) if id.as_u64() == Some(1) => Self::Initialize,
            (Some(_), Some(id)) => {
                Self::Request(id.as_u64().context("Invalid outgoing MCP request ID")?)
            }
            (Some("notifications/cancelled"), None) => Self::Cancellation,
            (Some(method), None) => Self::Notification {
                initialized: method == "notifications/initialized",
            },
            (None, Some(_)) => Self::Response,
            _ => anyhow::bail!("Invalid outgoing MCP POST"),
        })
    }

    fn expected(self) -> Option<u64> {
        match self {
            Self::Initialize => Some(1),
            Self::Request(id) => Some(id),
            _ => None,
        }
    }
}

pub(super) struct ToolPost(Arc<AtomicU8>);

impl ToolPost {
    /// Do not send a cancel POST ahead of a tool POST that has not started.
    /// The peer can still observe a race once the two exchanges are in flight.
    pub fn cancel(&self) -> bool {
        self.0
            .try_update(Ordering::AcqRel, Ordering::Acquire, |state| match state {
                POST_QUEUED => Some(POST_CANCELLED),
                POST_STARTED => Some(POST_CANCELLING),
                _ => None,
            })
            == Ok(POST_STARTED)
    }
}

impl Http {
    pub fn new(epoch: u64, route: Route) -> Self {
        let (outgoing, incoming) = mpsc::channel();
        Self {
            state: Arc::new(Exchange {
                epoch,
                route,
                session: Mutex::new(None),
                status: AtomicU8::new(OPEN),
                outgoing,
            }),
            incoming,
        }
    }

    pub fn send(&self, packet: Value) -> Result<()> {
        self.enqueue(packet, None)
    }

    pub fn issue_call(&self, packet: Value) -> Result<ToolPost> {
        let dispatch = Arc::new(AtomicU8::new(POST_QUEUED));
        self.enqueue(packet, Some(Arc::clone(&dispatch)))?;
        Ok(ToolPost(dispatch))
    }

    fn enqueue(&self, packet: Value, dispatch: Option<Arc<AtomicU8>>) -> Result<()> {
        let purpose = Purpose::of(&packet)?;
        let body = serde_json::to_vec(&packet)?;
        ensure!(!self.closed(), "MCP HTTP transport is closed");
        let state = Arc::clone(&self.state);
        let started = thread::Builder::new()
            .name("dl-mcp-http".into())
            .spawn(move || {
                let failed = state.status.load(Ordering::Acquire) == OPEN
                    && state.post(purpose, body, dispatch.as_deref()).is_err();
                let cancelled = dispatch.is_some_and(|dispatch| {
                    matches!(
                        dispatch.swap(POST_FINISHED, Ordering::AcqRel),
                        POST_CANCELLED | POST_CANCELLING
                    )
                });
                // The peer may close the original stream without its result.
                // That and refusal of the advisory POST do not fail siblings.
                if failed && !cancelled && purpose != Purpose::Cancellation {
                    state.fail(FAILED);
                }
            });
        started
            .map(|_| ())
            .context("Could not start MCP HTTP exchange")
    }

    pub fn poll(&self) -> Option<Incoming> {
        self.incoming.try_recv().ok()
    }

    pub fn closed(&self) -> bool {
        self.state.status.load(Ordering::Acquire) != OPEN
    }

    pub fn expired_route(&self) -> Option<Route> {
        (self.state.status.load(Ordering::Acquire) == EXPIRED).then(|| self.state.route.clone())
    }
}

impl Drop for Http {
    fn drop(&mut self) {
        if self.state.status.swap(STOPPED, Ordering::AcqRel) == EXPIRED {
            return;
        }
        let Some(session) = self.state.session.lock().ok().and_then(|v| v.clone()) else {
            return;
        };
        let route = self.state.route.clone();
        // Best effort, never considered a stop acknowledgement.
        let _ = thread::Builder::new()
            .name("dl-mcp-http-close".into())
            .spawn(move || {
                let mut request = route
                    .agent
                    .delete(route.endpoint.as_str())
                    .header(PROTOCOL, VERSION)
                    .header(SESSION, session);
                for (name, value) in &route.headers {
                    request = request.header(name, value.clone());
                }
                let _ = request.call();
            });
    }
}

impl Exchange {
    fn fail(&self, status: u8) {
        let _ = self
            .status
            .compare_exchange(OPEN, status, Ordering::AcqRel, Ordering::Acquire);
    }

    fn publish(&self, incoming: Incoming) -> Result<()> {
        ensure!(
            self.status.load(Ordering::Acquire) == OPEN,
            "MCP HTTP transport is closed"
        );
        self.outgoing
            .send(incoming)
            .map_err(|_| anyhow::anyhow!("MCP HTTP inbox unavailable"))
    }

    fn post(&self, purpose: Purpose, body: Vec<u8>, dispatch: Option<&AtomicU8>) -> Result<()> {
        let route = &self.route;
        let mut req = route
            .agent
            .post(route.endpoint.as_str())
            .header("accept", "application/json, text/event-stream")
            .header("content-type", "application/json");
        for (name, value) in &route.headers {
            req = req.header(name, value.clone());
        }
        let session = if purpose == Purpose::Initialize {
            None
        } else {
            req = req.header(PROTOCOL, VERSION);
            self.session
                .lock()
                .map_err(|_| anyhow::anyhow!("MCP HTTP session unavailable"))?
                .clone()
        };
        if let Some(value) = &session {
            req = req.header(SESSION, value);
        }
        ensure!(
            self.status.load(Ordering::Acquire) == OPEN,
            "MCP HTTP transport is closed"
        );
        if let Some(dispatch) = dispatch
            && dispatch
                .compare_exchange(
                    POST_QUEUED,
                    POST_STARTED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_err()
        {
            return Ok(());
        }
        let mut response = req
            .send(&body)
            .map_err(|_| anyhow::anyhow!("MCP HTTP POST failed"))?;
        let status = response.status().as_u16();
        if status == 404 && session.is_some() {
            self.fail(EXPIRED);
            return Ok(());
        }
        let Some(expected) = purpose.expected() else {
            ensure!(
                status == 202,
                "MCP HTTP server did not acknowledge a notification or response"
            );
            if purpose == (Purpose::Notification { initialized: true }) {
                self.publish(Incoming::Initialized(self.epoch))?;
            }
            return Ok(());
        };
        ensure!(status == 200, "MCP HTTP request had no successful reply");
        let token = if purpose == Purpose::Initialize {
            initial_session(response.headers())?
        } else {
            None
        };
        let mime = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
            .map(str::trim)
            .context("Missing MCP response content type")?;
        let sse = mime.eq_ignore_ascii_case("text/event-stream");
        ensure!(
            sse || mime.eq_ignore_ascii_case("application/json"),
            "Unsupported MCP response content type"
        );
        let mut reader = response.body_mut().as_reader();
        let reply = if sse {
            read_events(BufReader::new(&mut reader), expected, |value| {
                ensure!(
                    matches!(purpose, Purpose::Request(_)),
                    "Unexpected server message during MCP initialization"
                );
                self.publish(Incoming::Frame(self.epoch, value))
            })?
        } else {
            let mut data = Vec::new();
            reader.read_to_end(&mut data)?;
            let value = decode(&data)?;
            ensure!(
                reply_id(&value) == Some(expected),
                "MCP HTTP reply ID does not match its POST"
            );
            value
        };
        if purpose == Purpose::Initialize {
            ensure!(
                reply["result"]["protocolVersion"] == VERSION
                    && reply["result"]["capabilities"]["tools"].is_object(),
                "MCP HTTP negotiation failed"
            );
            *self
                .session
                .lock()
                .map_err(|_| anyhow::anyhow!("MCP HTTP session unavailable"))? = token;
        }
        self.publish(Incoming::Frame(self.epoch, reply))
    }
}

fn initial_session(headers: &HeaderMap) -> Result<Option<HeaderValue>> {
    let mut values = headers.get_all(SESSION).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    let bytes = value.as_bytes();
    ensure!(
        values.next().is_none()
            && (1..=4096).contains(&bytes.len())
            && bytes.iter().all(|c| (0x21..=0x7e).contains(c)),
        "Invalid MCP HTTP session header"
    );
    let mut value = value.clone();
    value.set_sensitive(true);
    Ok(Some(value))
}

fn decode(bytes: &[u8]) -> Result<Value> {
    let crate::agent_tool::StrictValue(value) =
        serde_json::from_slice(bytes).map_err(|_| anyhow::anyhow!("Invalid MCP HTTP JSON"))?;
    ensure!(
        value.is_object() && value["jsonrpc"] == "2.0",
        "Invalid MCP HTTP envelope"
    );
    Ok(value)
}

fn read_events(
    mut reader: impl BufRead,
    id: u64,
    mut message: impl FnMut(Value) -> Result<()>,
) -> Result<Value> {
    let mut first = true;
    let mut line = Vec::new();
    let mut data = Vec::new();
    let mut skip_lf = false;
    loop {
        line.clear();
        if !event_line(&mut reader, &mut line, &mut skip_lf)? {
            break;
        }
        let raw = if std::mem::take(&mut first) {
            line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&line)
        } else {
            &line
        };
        if raw.is_empty() {
            if data.is_empty() {
                continue;
            }
            data.pop(); // SSE appends one line feed per data field.
            if !data.is_empty() {
                let value = decode(&data)?;
                if server_method(&value).is_some() {
                    message(value)?;
                } else {
                    ensure!(
                        reply_id(&value) == Some(id),
                        "MCP SSE reply ID does not match its POST"
                    );
                    return Ok(value);
                }
            }
            data.clear();
        } else if raw == b"data" || raw.starts_with(b"data:") {
            let payload = raw.get(5..).unwrap_or_default();
            data.extend_from_slice(payload.strip_prefix(b" ").unwrap_or(payload));
            data.push(b'\n');
        }
    }
    anyhow::bail!("MCP SSE stream ended without a matched reply")
}

fn event_line(reader: &mut impl BufRead, out: &mut Vec<u8>, skip_lf: &mut bool) -> Result<bool> {
    loop {
        let bytes = reader.fill_buf()?;
        if bytes.is_empty() {
            return Ok(false);
        }
        let start = usize::from(std::mem::take(skip_lf) && bytes[0] == b'\n');
        let rest = &bytes[start..];
        if let Some(end) = rest.iter().position(|&b| b == b'\r' || b == b'\n') {
            out.extend_from_slice(&rest[..end]);
            *skip_lf = rest[end] == b'\r';
            reader.consume(start + end + 1);
            return Ok(true);
        }
        out.extend_from_slice(rest);
        let n = bytes.len();
        reader.consume(n);
    }
}
