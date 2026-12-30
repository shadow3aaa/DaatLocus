//! Unified HTTP & streaming SSE transport port (`ureq` on native, `web_sys::fetch` on `wasm`).
//!
//! Preserves the formal network and protocol invariants across Desktop, Android, and Web:
//! - `DL.Runtime.ProviderNetwork`: distinct connect, response-header, per-read, and global
//!   deadlines, plus bounded stream cancellation (`AbortController` on `wasm`).
//! - `DL.AgentMcp.StreamableHttp`: `RedirectPolicy::None` enforces zero automatic redirect
//!   following (`max_redirects(0)` on `ureq`, `RequestRedirect::Error` on `web_sys::fetch`).
//! - `DL.AgentWebFetch`: bounded response body byte limits enforced incrementally during
//!   streaming reads, and browser CORS `TypeError` mapped cleanly to transport failure.
//! - Direct browser provider access on `wasm`: automatically attaches
//!   `anthropic-dangerous-direct-browser-access: true` on `api.anthropic.com`, strips
//!   browser-forbidden headers, and supports an optional user-configured CORS proxy prefix.

#![allow(dead_code)]

use crate::time_port::Duration;
#[cfg(target_family = "wasm")]
use crate::time_port::Instant;
use std::fmt;
use std::sync::{
    Arc, Mutex, OnceLock, RwLock,
    atomic::{AtomicBool, Ordering},
};

/// Custom header used to tunnel `User-Agent` through the stateless browser
/// gateway Worker (browsers forbid JavaScript from setting `User-Agent` on
/// `fetch()`). Translates `DL.Runtime.ProviderNetwork.forwardedUserAgentHeader`.
pub const FORWARDED_USER_AGENT_HEADER: &str = "x-dl-user-agent";

/// Hosts whose upstream CORS policies or CLI `User-Agent` checks require the
/// browser gateway relay on `wasm32`. Translates
/// `DL.Runtime.ProviderNetwork.browserCorsRestrictedHosts`.
pub const BROWSER_CORS_RESTRICTED_HOSTS: &[&str] = &[
    "opencode.ai",
    "auth.openai.com",
    "chatgpt.com",
    "github.com",
    "api.github.com",
    "api.githubcopilot.com",
    "api.individual.githubcopilot.com",
    "api.business.githubcopilot.com",
    "api.enterprise.githubcopilot.com",
];

/// Persisted browser CORS / `User-Agent` gateway relay settings.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BrowserRelayConfig {
    pub enabled: bool,
    pub custom_url: Option<String>,
}

impl Default for BrowserRelayConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            custom_url: None,
        }
    }
}

static ACTIVE_BROWSER_RELAY: OnceLock<RwLock<BrowserRelayConfig>> = OnceLock::new();

fn active_browser_relay_lock() -> &'static RwLock<BrowserRelayConfig> {
    ACTIVE_BROWSER_RELAY.get_or_init(|| RwLock::new(BrowserRelayConfig::default()))
}

pub fn browser_relay_config() -> BrowserRelayConfig {
    active_browser_relay_lock()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

pub fn set_active_browser_relay_config(config: BrowserRelayConfig) {
    *active_browser_relay_lock()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = config;
}

/// Translates `DL.Runtime.ProviderNetwork.browserCorsRestrictedHost`.
pub fn browser_cors_restricted_host(host: &str) -> bool {
    let lower = host.to_ascii_lowercase();
    BROWSER_CORS_RESTRICTED_HOSTS.contains(&lower.as_str()) || lower.ends_with(".githubcopilot.com")
}

/// Translates `DL.Runtime.ProviderNetwork.selectBrowserRelay`.
pub fn select_browser_relay(
    enabled: bool,
    custom_relay: Option<&str>,
    default_relay: Option<&str>,
    is_loopback: bool,
    is_same_origin: bool,
    has_custom_user_agent: bool,
    host: &str,
) -> Option<String> {
    if !enabled || is_loopback || is_same_origin {
        return None;
    }
    if let Some(custom) = custom_relay.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(custom.to_owned());
    }
    if has_custom_user_agent || browser_cors_restricted_host(host) {
        return default_relay
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
    }
    None
}

fn is_loopback_url(parsed: &url::Url) -> bool {
    match parsed.host() {
        Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// Validate a non-empty browser relay prefix (HTTPS or loopback HTTP).
pub fn validate_browser_relay_url(raw: &str) -> Result<(), HttpError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    let probe_prefix = trimmed.replace("{url}", "https%3A%2F%2Fexample.com");
    let parsed_proxy = url::Url::parse(&probe_prefix).map_err(|err| {
        HttpError::new(
            HttpErrorKind::InvalidRequest,
            format!("Invalid browser gateway URL: {err}"),
        )
    })?;
    if parsed_proxy.scheme() != "https"
        && !(parsed_proxy.scheme() == "http" && is_loopback_url(&parsed_proxy))
    {
        return Err(HttpError::new(
            HttpErrorKind::InvalidRequest,
            "Browser gateway URL must use HTTPS or loopback HTTP",
        ));
    }
    Ok(())
}

/// HTTP request verb.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HttpMethod {
    Get,
    Post,
    Put,
    Patch,
    Delete,
    Head,
    Custom(String),
}

impl HttpMethod {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
            Self::Head => "HEAD",
            Self::Custom(verb) => verb.as_str(),
        }
    }

    pub fn from_name(name: &str) -> Self {
        match name.trim().to_ascii_uppercase().as_str() {
            "GET" => Self::Get,
            "POST" => Self::Post,
            "PUT" => Self::Put,
            "PATCH" => Self::Patch,
            "DELETE" => Self::Delete,
            "HEAD" => Self::Head,
            other => Self::Custom(other.to_owned()),
        }
    }
}

/// Redirect handling policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RedirectPolicy {
    /// Forbid automatic 3xx redirects (`max_redirects(0)` on `ureq`,
    /// `RequestRedirect::Error` on `web_sys::fetch`).
    None,
    /// Follow up to `max` redirects on native (`RequestRedirect::Follow` on `wasm`).
    Follow(u32),
}

/// Classification of HTTP transport failures, preserving transient vs permanent
/// distinctions for `DL.Native.ProviderFailure` and `DL.AgentWebFetch`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HttpErrorKind {
    ConnectTimeout,
    SendTimeout,
    RecvResponseTimeout,
    ReadTimeout,
    GlobalTimeout,
    ConnectionFailed,
    CorsOrNetworkBlocked,
    RedirectBlocked,
    BodyTooLarge,
    Cancelled,
    InvalidRequest,
    Other,
}

#[derive(Clone, Debug)]
pub struct HttpError {
    pub kind: HttpErrorKind,
    pub message: String,
}

impl HttpError {
    pub fn new(kind: HttpErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    /// True if this error corresponds to a transient transport or timeout fault
    /// eligible for `DL.Native.ProviderFailure.backoff (.transientTransport)`.
    pub fn is_transient_transport(&self) -> bool {
        matches!(
            self.kind,
            HttpErrorKind::ConnectTimeout
                | HttpErrorKind::SendTimeout
                | HttpErrorKind::RecvResponseTimeout
                | HttpErrorKind::ReadTimeout
                | HttpErrorKind::GlobalTimeout
                | HttpErrorKind::ConnectionFailed
        )
    }
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for HttpError {}

/// Cooperative cancellation handle that aborts an in-flight HTTP request and
/// its streaming response body (`AbortController.abort()` on `wasm`).
#[derive(Clone, Default)]
pub struct HttpCancelToken {
    inner: Arc<HttpCancelInner>,
}

#[derive(Default)]
struct HttpCancelInner {
    cancelled: AtomicBool,
    hooks: Mutex<Vec<Box<dyn FnOnce() + Send>>>,
}

impl HttpCancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::Acquire)
    }

    pub fn cancel(&self) {
        if !self.inner.cancelled.swap(true, Ordering::AcqRel) {
            let hooks = {
                let mut guard = self
                    .inner
                    .hooks
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                std::mem::take(&mut *guard)
            };
            for hook in hooks {
                hook();
            }
        }
    }

    fn on_cancel(&self, hook: impl FnOnce() + Send + 'static) {
        if self.is_cancelled() {
            hook();
            return;
        }
        let mut guard = self
            .inner
            .hooks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.is_cancelled() {
            drop(guard);
            hook();
        } else {
            guard.push(Box::new(hook));
        }
    }
}

/// Platform-neutral outgoing HTTP request specification.
#[derive(Clone)]
pub struct HttpRequest {
    pub method: HttpMethod,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
    pub redirects: RedirectPolicy,
    pub https_only: bool,
    pub disable_system_proxy: bool,
    pub connect_timeout: Option<Duration>,
    pub write_timeout: Option<Duration>,
    pub recv_response_timeout: Option<Duration>,
    pub read_timeout: Option<Duration>,
    pub global_timeout: Option<Duration>,
    pub max_body_bytes: Option<usize>,
    pub cors_proxy: Option<String>,
    pub cancel: Option<HttpCancelToken>,
}

impl HttpRequest {
    pub fn new(method: HttpMethod, url: impl Into<String>) -> Self {
        Self {
            method,
            url: url.into(),
            headers: Vec::new(),
            body: None,
            redirects: RedirectPolicy::None,
            https_only: false,
            disable_system_proxy: false,
            connect_timeout: None,
            write_timeout: None,
            recv_response_timeout: None,
            read_timeout: None,
            global_timeout: None,
            max_body_bytes: None,
            cors_proxy: None,
            cancel: None,
        }
    }

    pub fn get(url: impl Into<String>) -> Self {
        Self::new(HttpMethod::Get, url)
    }

    pub fn post(url: impl Into<String>) -> Self {
        Self::new(HttpMethod::Post, url)
    }

    pub fn delete(url: impl Into<String>) -> Self {
        Self::new(HttpMethod::Delete, url)
    }

    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    pub fn bytes_body(mut self, bytes: Vec<u8>) -> Self {
        self.body = Some(bytes);
        self
    }

    pub fn json_body<T: serde::Serialize + ?Sized>(mut self, value: &T) -> Result<Self, HttpError> {
        let payload = serde_json::to_vec(value)
            .map_err(|err| HttpError::new(HttpErrorKind::InvalidRequest, err.to_string()))?;
        if !self
            .headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        {
            self.headers
                .push(("Content-Type".into(), "application/json".into()));
        }
        self.body = Some(payload);
        Ok(self)
    }

    pub fn form_body(mut self, pairs: &[(&str, &str)]) -> Self {
        let mut serializer = url::form_urlencoded::Serializer::new(String::new());
        for &(k, v) in pairs {
            serializer.append_pair(k, v);
        }
        if !self
            .headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        {
            self.headers.push((
                "Content-Type".into(),
                "application/x-www-form-urlencoded".into(),
            ));
        }
        self.body = Some(serializer.finish().into_bytes());
        self
    }

    pub fn redirects(mut self, policy: RedirectPolicy) -> Self {
        self.redirects = policy;
        self
    }

    pub fn https_only(mut self, enabled: bool) -> Self {
        self.https_only = enabled;
        self
    }

    pub fn disable_system_proxy(mut self, disabled: bool) -> Self {
        self.disable_system_proxy = disabled;
        self
    }

    pub fn connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = Some(timeout);
        self
    }

    pub fn write_timeout(mut self, timeout: Duration) -> Self {
        self.write_timeout = Some(timeout);
        self
    }

    pub fn recv_response_timeout(mut self, timeout: Duration) -> Self {
        self.recv_response_timeout = Some(timeout);
        self
    }

    pub fn read_timeout(mut self, timeout: Duration) -> Self {
        self.read_timeout = Some(timeout);
        self
    }

    pub fn global_timeout(mut self, timeout: Duration) -> Self {
        self.global_timeout = Some(timeout);
        self
    }

    pub fn max_body_bytes(mut self, max_bytes: usize) -> Self {
        self.max_body_bytes = Some(max_bytes);
        self
    }

    pub fn cors_proxy(mut self, proxy: Option<String>) -> Self {
        self.cors_proxy = proxy.filter(|s| !s.trim().is_empty());
        self
    }

    pub fn cancel_token(mut self, token: HttpCancelToken) -> Self {
        self.cancel = Some(token);
        self
    }
}

/// Response status and headers received before body completion.
#[derive(Clone, Debug)]
pub struct HttpResponseHead {
    pub status: u16,
    pub status_text: String,
    pub headers: Vec<(String, String)>,
}

impl HttpResponseHead {
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn content_type(&self) -> Option<&str> {
        self.header("content-type")
    }

    pub fn content_length(&self) -> Option<u64> {
        self.header("content-length")
            .and_then(|v| v.trim().parse::<u64>().ok())
    }

    pub fn retry_after_secs(&self) -> Option<u64> {
        self.header("retry-after")
            .and_then(|v| v.trim().parse::<u64>().ok())
    }
}

/// Parsed Server-Sent Event (`text/event-stream`) frame.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
    pub id: Option<String>,
    pub retry: Option<u64>,
}

/// Incremental byte-chunk SSE parser handling arbitrary chunk splits across
/// multi-byte UTF-8 characters and `\r\n`, `\n`, or `\r` line endings.
pub struct SseParser {
    buffer: Vec<u8>,
    max_buffer_bytes: usize,
    pending_cr: bool,
    event_name: Option<String>,
    data_lines: Vec<String>,
    last_id: Option<String>,
    retry_ms: Option<u64>,
}

impl SseParser {
    pub fn new(max_buffer_bytes: usize) -> Self {
        Self {
            buffer: Vec::new(),
            max_buffer_bytes,
            pending_cr: false,
            event_name: None,
            data_lines: Vec::new(),
            last_id: None,
            retry_ms: None,
        }
    }

    /// Feed a raw byte chunk and append any completed `SseEvent`s into `out`.
    pub fn push_chunk(
        &mut self,
        mut chunk: &[u8],
        out: &mut Vec<SseEvent>,
    ) -> Result<(), HttpError> {
        if self.pending_cr {
            self.pending_cr = false;
            if chunk.first() == Some(&b'\n') {
                chunk = &chunk[1..];
            }
        }
        for &byte in chunk {
            if byte == b'\r' {
                self.pending_cr = true;
                self.consume_line(out);
            } else if byte == b'\n' {
                if self.pending_cr {
                    self.pending_cr = false;
                    continue;
                }
                self.consume_line(out);
            } else {
                if self.pending_cr {
                    self.pending_cr = false;
                }
                if self.buffer.len() >= self.max_buffer_bytes {
                    return Err(HttpError::new(
                        HttpErrorKind::BodyTooLarge,
                        "SSE frame exceeded maximum line size limit",
                    ));
                }
                self.buffer.push(byte);
            }
        }
        Ok(())
    }

    /// Flush any trailing line/event when the HTTP stream reaches clean EOF.
    pub fn finish(&mut self, out: &mut Vec<SseEvent>) {
        if !self.buffer.is_empty() {
            self.consume_line(out);
        }
        self.dispatch_event(out);
    }

    fn consume_line(&mut self, out: &mut Vec<SseEvent>) {
        let raw = std::mem::take(&mut self.buffer);
        // Strip UTF-8 BOM on the very first line if present.
        let slice = raw.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&raw);
        if slice.is_empty() {
            self.dispatch_event(out);
            return;
        }
        if slice[0] == b':' {
            return;
        }
        let line = String::from_utf8_lossy(slice);
        let (field, value) = match line.split_once(':') {
            Some((f, rest)) => (f, rest.strip_prefix(' ').unwrap_or(rest)),
            None => (line.as_ref(), ""),
        };
        match field {
            "event" => self.event_name = Some(value.to_owned()),
            "data" => self.data_lines.push(value.to_owned()),
            "id" if !value.contains('\0') => self.last_id = Some(value.to_owned()),
            "retry" => {
                if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
                    self.retry_ms = value.parse::<u64>().ok();
                }
            }
            _ => {}
        }
    }

    fn dispatch_event(&mut self, out: &mut Vec<SseEvent>) {
        if self.data_lines.is_empty() {
            self.event_name = None;
            return;
        }
        let data = self.data_lines.join("\n");
        self.data_lines.clear();
        let event = self.event_name.take();
        out.push(SseEvent {
            event,
            data,
            id: self.last_id.clone(),
            retry: self.retry_ms.take(),
        });
    }
}

/// Streaming response body reader supporting both chunked bytes and SSE framing.
pub struct HttpByteStream {
    inner: PlatformStream,
    total_read: usize,
    max_body_bytes: Option<usize>,
    cancel: Option<HttpCancelToken>,
}

impl HttpByteStream {
    /// Read the next non-empty byte chunk, or `Ok(None)` at clean EOF.
    pub async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, HttpError> {
        if self
            .cancel
            .as_ref()
            .is_some_and(HttpCancelToken::is_cancelled)
        {
            return Err(HttpError::new(
                HttpErrorKind::Cancelled,
                "HTTP stream cancelled",
            ));
        }
        let Some(chunk) = self.inner.next_chunk().await? else {
            return Ok(None);
        };
        self.total_read = self.total_read.saturating_add(chunk.len());
        if let Some(limit) = self.max_body_bytes
            && self.total_read > limit
        {
            self.abort();
            return Err(HttpError::new(
                HttpErrorKind::BodyTooLarge,
                format!("HTTP response body exceeded the {limit}-byte limit"),
            ));
        }
        Ok(Some(chunk))
    }

    /// Collect the entire remaining stream into memory up to `max_body_bytes`.
    pub async fn collect_all(mut self) -> Result<Vec<u8>, HttpError> {
        let mut out = Vec::new();
        while let Some(chunk) = self.next_chunk().await? {
            out.extend_from_slice(&chunk);
        }
        Ok(out)
    }

    /// Explicitly abort/close the underlying connection or browser `ReadableStream`.
    pub fn abort(&mut self) {
        self.inner.abort();
    }
}

/// High-level SSE stream wrapper over `HttpByteStream`.
pub struct SseStream {
    stream: HttpByteStream,
    parser: SseParser,
    queued: std::collections::VecDeque<SseEvent>,
    eof: bool,
}

impl SseStream {
    pub fn new(stream: HttpByteStream, max_line_bytes: usize) -> Self {
        Self {
            stream,
            parser: SseParser::new(max_line_bytes),
            queued: std::collections::VecDeque::new(),
            eof: false,
        }
    }

    pub async fn next_event(&mut self) -> Result<Option<SseEvent>, HttpError> {
        loop {
            if let Some(event) = self.queued.pop_front() {
                return Ok(Some(event));
            }
            if self.eof {
                return Ok(None);
            }
            let mut batch = Vec::new();
            match self.stream.next_chunk().await? {
                Some(chunk) => {
                    self.parser.push_chunk(&chunk, &mut batch)?;
                }
                None => {
                    self.eof = true;
                    self.parser.finish(&mut batch);
                }
            }
            self.queued.extend(batch);
        }
    }

    pub fn abort(&mut self) {
        self.stream.abort();
    }
}

fn validate_request_url(request: &HttpRequest) -> Result<url::Url, HttpError> {
    let parsed = url::Url::parse(&request.url).map_err(|err| {
        HttpError::new(HttpErrorKind::InvalidRequest, format!("Invalid URL: {err}"))
    })?;
    match parsed.scheme() {
        "https" => {}
        "http" if !request.https_only => {}
        "http" => {
            return Err(HttpError::new(
                HttpErrorKind::InvalidRequest,
                "HTTPS is required for this request",
            ));
        }
        other => {
            return Err(HttpError::new(
                HttpErrorKind::InvalidRequest,
                format!("Unsupported URL scheme: {other}"),
            ));
        }
    }
    Ok(parsed)
}

/// Execute an HTTP request and return the response headers plus an incremental
/// byte stream (`ureq` reader on native, `ReadableStreamDefaultReader` on `wasm`).
pub async fn send_streaming(
    request: HttpRequest,
) -> Result<(HttpResponseHead, HttpByteStream), HttpError> {
    if request
        .cancel
        .as_ref()
        .is_some_and(HttpCancelToken::is_cancelled)
    {
        return Err(HttpError::new(
            HttpErrorKind::Cancelled,
            "HTTP request cancelled before send",
        ));
    }
    let parsed_url = validate_request_url(&request)?;
    let max_body_bytes = request.max_body_bytes;
    let cancel = request.cancel.clone();
    let (head, inner) = platform_send(request, &parsed_url).await?;
    if let (Some(limit), Some(content_len)) = (max_body_bytes, head.content_length())
        && content_len > limit as u64
    {
        let mut inner = inner;
        inner.abort();
        return Err(HttpError::new(
            HttpErrorKind::BodyTooLarge,
            format!("HTTP Content-Length ({content_len}) exceeds the {limit}-byte limit"),
        ));
    }
    Ok((
        head,
        HttpByteStream {
            inner,
            total_read: 0,
            max_body_bytes,
            cancel,
        },
    ))
}

/// Execute an HTTP request and buffer the complete response body up to `max_body_bytes`.
pub async fn send_bytes(request: HttpRequest) -> Result<(HttpResponseHead, Vec<u8>), HttpError> {
    let (head, stream) = send_streaming(request).await?;
    let bytes = stream.collect_all().await?;
    Ok((head, bytes))
}

/// Synchronous native convenience wrapper around `send_streaming`.
#[cfg(not(target_family = "wasm"))]
pub fn send_streaming_blocking(
    request: HttpRequest,
) -> Result<(HttpResponseHead, HttpByteStream), HttpError> {
    crate::spawn_port::block_on_native(send_streaming(request))
}

/// Synchronous native convenience wrapper around `send_bytes`.
#[cfg(not(target_family = "wasm"))]
pub fn send_bytes_blocking(request: HttpRequest) -> Result<(HttpResponseHead, Vec<u8>), HttpError> {
    crate::spawn_port::block_on_native(send_bytes(request))
}

// ============================================================================
// Native Implementation (`ureq 3`)
// ============================================================================

#[cfg(not(target_family = "wasm"))]
struct PlatformStream {
    reader: Option<Box<dyn std::io::Read + Send>>,
    streamed: bool,
}

#[cfg(not(target_family = "wasm"))]
impl PlatformStream {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, HttpError> {
        let Some(reader) = self.reader.as_mut() else {
            return Ok(None);
        };
        let mut buf = vec![0_u8; 16 * 1024];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => {
                    self.reader = None;
                    return Ok(None);
                }
                Ok(n) => {
                    buf.truncate(n);
                    return Ok(Some(buf));
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => {
                    self.reader = None;
                    return Err(classify_native_io_error(err, self.streamed));
                }
            }
        }
    }

    fn abort(&mut self) {
        self.reader = None;
    }
}

#[cfg(not(target_family = "wasm"))]
fn classify_ureq_timeout(kind: ureq::Timeout, streamed: bool) -> HttpError {
    match kind {
        ureq::Timeout::Connect | ureq::Timeout::Resolve => HttpError::new(
            HttpErrorKind::ConnectTimeout,
            "Connection to remote endpoint timed out",
        ),
        ureq::Timeout::SendRequest | ureq::Timeout::SendBody | ureq::Timeout::PerWrite => {
            HttpError::new(
                HttpErrorKind::SendTimeout,
                "Timed out sending HTTP request payload",
            )
        }
        ureq::Timeout::RecvResponse => HttpError::new(
            HttpErrorKind::RecvResponseTimeout,
            "Remote endpoint did not send HTTP response headers before timeout",
        ),
        ureq::Timeout::PerRead => HttpError::new(
            HttpErrorKind::ReadTimeout,
            if streamed {
                "HTTP stream stalled before read timeout"
            } else {
                "Timed out reading HTTP response body"
            },
        ),
        _ => HttpError::new(HttpErrorKind::GlobalTimeout, "HTTP request timed out"),
    }
}

#[cfg(not(target_family = "wasm"))]
fn classify_ureq_error(error: ureq::Error, redirects_disabled: bool, streamed: bool) -> HttpError {
    match error {
        ureq::Error::Timeout(kind) => classify_ureq_timeout(kind, streamed),
        ureq::Error::TooManyRedirects if redirects_disabled => HttpError::new(
            HttpErrorKind::RedirectBlocked,
            "Automatic HTTP redirects are disabled for this request",
        ),
        ureq::Error::BodyExceedsLimit(limit) => HttpError::new(
            HttpErrorKind::BodyTooLarge,
            format!("HTTP response body exceeded the {limit}-byte limit"),
        ),
        ureq::Error::ConnectionFailed => HttpError::new(
            HttpErrorKind::ConnectionFailed,
            "Temporary connection failure",
        ),
        ureq::Error::Io(ref io_err) if is_transient_io_kind(io_err.kind()) => HttpError::new(
            HttpErrorKind::ConnectionFailed,
            format!("Temporary transport I/O failure: {io_err}"),
        ),
        other => HttpError::new(
            HttpErrorKind::Other,
            format!("HTTP transport failed: {other}"),
        ),
    }
}

#[cfg(not(target_family = "wasm"))]
fn classify_native_io_error(error: std::io::Error, streamed: bool) -> HttpError {
    if let Some(ureq_err) = error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<ureq::Error>())
    {
        return match ureq_err {
            ureq::Error::Timeout(kind) => classify_ureq_timeout(*kind, streamed),
            ureq::Error::ConnectionFailed => HttpError::new(
                HttpErrorKind::ConnectionFailed,
                format!("HTTP response stream interrupted: {ureq_err}"),
            ),
            ureq::Error::BodyExceedsLimit(limit) => HttpError::new(
                HttpErrorKind::BodyTooLarge,
                format!("HTTP response body exceeded the {limit}-byte limit"),
            ),
            ureq::Error::Io(io_err) if is_transient_io_kind(io_err.kind()) => HttpError::new(
                HttpErrorKind::ConnectionFailed,
                format!("HTTP response stream interrupted: {io_err}"),
            ),
            other => HttpError::new(
                HttpErrorKind::Other,
                format!("HTTP response read failed: {other}"),
            ),
        };
    }
    if is_transient_io_kind(error.kind()) {
        HttpError::new(
            HttpErrorKind::ConnectionFailed,
            format!("HTTP response stream interrupted: {error}"),
        )
    } else {
        HttpError::new(
            HttpErrorKind::Other,
            format!("HTTP response read failed: {error}"),
        )
    }
}

#[cfg(not(target_family = "wasm"))]
fn is_transient_io_kind(kind: std::io::ErrorKind) -> bool {
    use std::io::ErrorKind::*;
    matches!(
        kind,
        TimedOut
            | ConnectionReset
            | ConnectionAborted
            | ConnectionRefused
            | BrokenPipe
            | UnexpectedEof
    )
}

#[cfg(not(target_family = "wasm"))]
async fn platform_send(
    request: HttpRequest,
    _parsed_url: &url::Url,
) -> Result<(HttpResponseHead, PlatformStream), HttpError> {
    let redirects_disabled = request.redirects == RedirectPolicy::None;
    let max_redirects = match request.redirects {
        RedirectPolicy::None => 0,
        RedirectPolicy::Follow(n) => n,
    };
    let mut builder = ureq::Agent::config_builder()
        .https_only(request.https_only)
        .max_redirects(max_redirects)
        .http_status_as_error(false)
        .user_agent(ureq::config::AutoHeaderValue::None);
    if request.disable_system_proxy {
        builder = builder.proxy(None);
    }
    if let Some(t) = request.connect_timeout {
        builder = builder.timeout_connect(Some(t));
    }
    if let Some(t) = request.write_timeout {
        builder = builder.timeout_per_write(Some(t));
    }
    if let Some(t) = request.recv_response_timeout {
        builder = builder.timeout_recv_response(Some(t));
    }
    if let Some(t) = request.read_timeout {
        builder = builder.timeout_per_read(Some(t));
    }
    if let Some(t) = request.global_timeout {
        builder = builder.timeout_global(Some(t));
    }

    let agent: ureq::Agent = builder.build().into();
    let mut req_builder = ureq::http::Request::builder()
        .method(request.method.as_str())
        .uri(request.url.as_str());
    for (name, value) in &request.headers {
        req_builder = req_builder.header(name.as_str(), value.as_str());
    }
    let streamed = request
        .headers
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case("accept") && v.contains("text/event-stream"));

    let response = match request.body {
        Some(payload) => {
            let http_req = req_builder
                .body(payload)
                .map_err(|err| HttpError::new(HttpErrorKind::InvalidRequest, err.to_string()))?;
            agent
                .run(http_req)
                .map_err(|err| classify_ureq_error(err, redirects_disabled, streamed))?
        }
        None => {
            let http_req = req_builder
                .body(())
                .map_err(|err| HttpError::new(HttpErrorKind::InvalidRequest, err.to_string()))?;
            agent
                .run(http_req)
                .map_err(|err| classify_ureq_error(err, redirects_disabled, streamed))?
        }
    };

    let status = response.status().as_u16();
    let status_text = response
        .status()
        .canonical_reason()
        .unwrap_or_default()
        .to_owned();
    let mut headers = Vec::with_capacity(response.headers().len());
    for (name, value) in response.headers() {
        if let Ok(text) = value.to_str() {
            headers.push((name.as_str().to_ascii_lowercase(), text.to_owned()));
        }
    }
    let (_parts, body) = response.into_parts();
    let reader: Box<dyn std::io::Read + Send> = Box::new(body.into_reader());
    Ok((
        HttpResponseHead {
            status,
            status_text,
            headers,
        },
        PlatformStream {
            reader: Some(reader),
            streamed,
        },
    ))
}

// ============================================================================
// WebAssembly Browser & Web Worker Implementation (`web_sys::fetch`)
// ============================================================================

#[cfg(target_family = "wasm")]
use std::cell::Cell;
#[cfg(target_family = "wasm")]
use std::rc::Rc;
#[cfg(target_family = "wasm")]
use wasm_bindgen::{JsCast, JsValue, closure::Closure};

#[cfg(target_family = "wasm")]
#[derive(Clone, Copy, PartialEq, Eq)]
enum WasmTimeoutReason {
    None,
    RecvResponse,
    Read,
    Global,
}

#[cfg(target_family = "wasm")]
struct AbortTimerGuard {
    timer_id: Option<JsValue>,
    clear_fn: Option<js_sys::Function>,
    _closure: Option<Closure<dyn FnMut()>>,
}

#[cfg(target_family = "wasm")]
impl Drop for AbortTimerGuard {
    fn drop(&mut self) {
        if let (Some(clear), Some(id)) = (&self.clear_fn, self.timer_id.take()) {
            let _ = clear.call1(&js_sys::global(), &id);
        }
    }
}

#[cfg(target_family = "wasm")]
fn arm_abort_timer(
    phase_timeout: Option<Duration>,
    phase_reason: WasmTimeoutReason,
    global_deadline: Option<Instant>,
    reason_cell: &Rc<Cell<WasmTimeoutReason>>,
    controller: &web_sys::AbortController,
    reader: Option<&web_sys::ReadableStreamDefaultReader>,
) -> Result<Option<AbortTimerGuard>, HttpError> {
    let mut chosen: Option<(Duration, WasmTimeoutReason)> =
        phase_timeout.map(|d| (d, phase_reason));
    if let Some(deadline) = global_deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match chosen {
            Some((cur, _)) if cur < remaining => {}
            _ => chosen = Some((remaining, WasmTimeoutReason::Global)),
        }
    }
    let Some((duration, reason)) = chosen else {
        return Ok(None);
    };
    if duration.is_zero() {
        reason_cell.set(reason);
        if let Some(r) = reader {
            let _ = r.cancel();
        }
        controller.abort();
        return Err(timeout_reason_to_error(reason));
    }

    let global = js_sys::global();
    let set_timeout = js_sys::Reflect::get(&global, &JsValue::from_str("setTimeout"))
        .ok()
        .and_then(|v| v.dyn_into::<js_sys::Function>().ok());
    let clear_timeout = js_sys::Reflect::get(&global, &JsValue::from_str("clearTimeout"))
        .ok()
        .and_then(|v| v.dyn_into::<js_sys::Function>().ok());

    let Some(set_timeout) = set_timeout else {
        return Ok(None);
    };

    let cell_clone = Rc::clone(reason_cell);
    let controller_clone = controller.clone();
    let reader_clone = reader.cloned();
    let callback = Closure::once(move || {
        cell_clone.set(reason);
        if let Some(r) = reader_clone {
            let _ = r.cancel();
        }
        controller_clone.abort();
    });
    let millis = i32::try_from(duration.as_millis().min(i32::MAX as u128)).unwrap_or(i32::MAX);
    let timer_id = set_timeout
        .call2(
            &global,
            callback.as_ref().unchecked_ref(),
            &JsValue::from_f64(f64::from(millis)),
        )
        .ok();
    Ok(Some(AbortTimerGuard {
        timer_id,
        clear_fn: clear_timeout,
        _closure: Some(callback),
    }))
}

#[cfg(target_family = "wasm")]
fn timeout_reason_to_error(reason: WasmTimeoutReason) -> HttpError {
    match reason {
        WasmTimeoutReason::RecvResponse => HttpError::new(
            HttpErrorKind::RecvResponseTimeout,
            "Remote endpoint did not send HTTP response headers before timeout",
        ),
        WasmTimeoutReason::Read => HttpError::new(
            HttpErrorKind::ReadTimeout,
            "HTTP stream stalled before read timeout",
        ),
        WasmTimeoutReason::Global | WasmTimeoutReason::None => {
            HttpError::new(HttpErrorKind::GlobalTimeout, "HTTP request timed out")
        }
    }
}

#[cfg(target_family = "wasm")]
fn is_browser_forbidden_header(lower_name: &str) -> bool {
    lower_name.starts_with("proxy-")
        || lower_name.starts_with("sec-")
        || matches!(
            lower_name,
            "accept-charset"
                | "accept-encoding"
                | "access-control-request-headers"
                | "access-control-request-method"
                | "connection"
                | "content-length"
                | "cookie"
                | "cookie2"
                | "date"
                | "dnt"
                | "expect"
                | "host"
                | "keep-alive"
                | "origin"
                | "referer"
                | "te"
                | "trailer"
                | "transfer-encoding"
                | "upgrade"
                | "user-agent"
                | "via"
        )
}

#[cfg(target_family = "wasm")]
fn host_default_cors_proxy() -> Option<String> {
    let global = js_sys::global();
    let cfg = js_sys::Reflect::get(&global, &JsValue::from_str("__DL_WEB_CONFIG__")).ok()?;
    if cfg.is_undefined() || cfg.is_null() {
        return None;
    }
    js_sys::Reflect::get(&cfg, &JsValue::from_str("corsProxyUrl"))
        .ok()
        .and_then(|v| v.as_string())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

#[cfg(target_family = "wasm")]
fn is_same_origin(parsed: &url::Url) -> bool {
    let Some(win) = web_sys::window() else {
        return false;
    };
    let Ok(origin) = win.location().origin() else {
        return false;
    };
    parsed.origin().ascii_serialization() == origin
}

#[cfg(target_family = "wasm")]
fn rewrite_with_cors_proxy(
    target_url: &str,
    parsed_target: &url::Url,
    proxy_prefix: Option<&str>,
) -> Result<String, HttpError> {
    let Some(raw_prefix) = proxy_prefix.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(target_url.to_owned());
    };
    if is_loopback_url(parsed_target) || is_same_origin(parsed_target) {
        return Ok(target_url.to_owned());
    }
    let probe_prefix = raw_prefix.replace("{url}", "https%3A%2F%2Fexample.com");
    let parsed_proxy = url::Url::parse(&probe_prefix).map_err(|err| {
        HttpError::new(
            HttpErrorKind::InvalidRequest,
            format!("Invalid CORS proxy URL: {err}"),
        )
    })?;
    if parsed_proxy.scheme() != "https"
        && !(parsed_proxy.scheme() == "http" && is_loopback_url(&parsed_proxy))
    {
        return Err(HttpError::new(
            HttpErrorKind::InvalidRequest,
            "CORS proxy URL must use HTTPS or loopback HTTP",
        ));
    }
    let encoded: String = url::form_urlencoded::byte_serialize(target_url.as_bytes()).collect();
    if raw_prefix.contains("{url}") {
        Ok(raw_prefix.replace("{url}", &encoded))
    } else if raw_prefix.ends_with('=') || raw_prefix.contains('?') {
        Ok(format!("{raw_prefix}{encoded}"))
    } else {
        Ok(format!(
            "{}/{}",
            raw_prefix.trim_end_matches('/'),
            target_url
        ))
    }
}

#[cfg(target_family = "wasm")]
fn js_error_text(err: &JsValue) -> String {
    if let Some(s) = err.as_string() {
        return s;
    }
    let name = js_sys::Reflect::get(err, &JsValue::from_str("name"))
        .ok()
        .and_then(|v| v.as_string())
        .unwrap_or_default();
    let msg = js_sys::Reflect::get(err, &JsValue::from_str("message"))
        .ok()
        .and_then(|v| v.as_string())
        .unwrap_or_else(|| format!("{err:?}"));
    if name.is_empty() {
        msg
    } else {
        format!("{name}: {msg}")
    }
}

#[cfg(target_family = "wasm")]
struct PlatformStream {
    controller: web_sys::AbortController,
    reader: Option<web_sys::ReadableStreamDefaultReader>,
    read_timeout: Option<Duration>,
    global_deadline: Option<Instant>,
    timeout_reason: Rc<Cell<WasmTimeoutReason>>,
    cancel: Option<HttpCancelToken>,
}

#[cfg(target_family = "wasm")]
impl PlatformStream {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, HttpError> {
        loop {
            let Some(reader) = self.reader.as_ref() else {
                return Ok(None);
            };
            self.timeout_reason.set(WasmTimeoutReason::None);
            let _timer = arm_abort_timer(
                self.read_timeout,
                WasmTimeoutReason::Read,
                self.global_deadline,
                &self.timeout_reason,
                &self.controller,
                Some(reader),
            )?;
            let read_promise = reader.read();
            let result = match wasm_bindgen_futures::JsFuture::from(read_promise).await {
                Ok(val) => val,
                Err(err) => {
                    self.reader = None;
                    let timed_out = self.timeout_reason.get();
                    if timed_out != WasmTimeoutReason::None {
                        return Err(timeout_reason_to_error(timed_out));
                    }
                    if self
                        .cancel
                        .as_ref()
                        .is_some_and(HttpCancelToken::is_cancelled)
                    {
                        return Err(HttpError::new(
                            HttpErrorKind::Cancelled,
                            "HTTP stream cancelled",
                        ));
                    }
                    return Err(HttpError::new(
                        HttpErrorKind::ConnectionFailed,
                        format!("Browser stream read interrupted: {}", js_error_text(&err)),
                    ));
                }
            };

            let done = js_sys::Reflect::get(&result, &JsValue::from_str("done"))
                .ok()
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if done {
                self.reader = None;
                return Ok(None);
            }
            let value = js_sys::Reflect::get(&result, &JsValue::from_str("value"))
                .unwrap_or(JsValue::UNDEFINED);
            if value.is_undefined() || value.is_null() {
                continue;
            }
            let array = js_sys::Uint8Array::new(&value);
            let bytes = array.to_vec();
            if bytes.is_empty() {
                continue;
            }
            return Ok(Some(bytes));
        }
    }

    fn abort(&mut self) {
        if let Some(reader) = self.reader.take() {
            let _ = reader.cancel();
        }
        self.controller.abort();
    }
}

#[cfg(target_family = "wasm")]
impl Drop for PlatformStream {
    fn drop(&mut self) {
        if let Some(reader) = self.reader.take() {
            let _ = reader.cancel();
        }
    }
}

#[cfg(target_family = "wasm")]
async fn platform_send(
    request: HttpRequest,
    parsed_url: &url::Url,
) -> Result<(HttpResponseHead, PlatformStream), HttpError> {
    let is_loopback = is_loopback_url(parsed_url);
    let is_same = is_same_origin(parsed_url);
    let has_custom_ua = request
        .headers
        .iter()
        .any(|(k, v)| k.trim().eq_ignore_ascii_case("user-agent") && !v.trim().is_empty());
    let host = parsed_url.host_str().unwrap_or_default();
    let active_cfg = browser_relay_config();
    let default_relay = host_default_cors_proxy();
    let explicit_relay = request
        .cors_proxy
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let chosen_relay = if is_loopback || is_same {
        None
    } else if let Some(explicit) = explicit_relay {
        Some(explicit.to_owned())
    } else {
        select_browser_relay(
            active_cfg.enabled,
            active_cfg.custom_url.as_deref(),
            default_relay.as_deref(),
            is_loopback,
            is_same,
            has_custom_ua,
            host,
        )
    };
    let fetch_url = rewrite_with_cors_proxy(&request.url, parsed_url, chosen_relay.as_deref())?;

    let controller = web_sys::AbortController::new().map_err(|err| {
        HttpError::new(
            HttpErrorKind::Other,
            format!("Could not create AbortController: {}", js_error_text(&err)),
        )
    })?;

    if let Some(cancel) = &request.cancel {
        // `wasm32-unknown-unknown` runs single-threaded without `+atomics`; wrap
        // the main-thread/worker-local `AbortController` handle so `HttpCancelToken`
        // can abort immediately when cancelled on the same execution thread.
        struct LocalAbort(web_sys::AbortController);
        // SAFETY: `wasm32-unknown-unknown` (without `target_feature = "atomics"`)
        // executes on a single WebAssembly thread where `HttpCancelToken::cancel()`
        // runs on the owning JS agent thread.
        #[cfg(not(target_feature = "atomics"))]
        unsafe impl Send for LocalAbort {}
        #[cfg(not(target_feature = "atomics"))]
        {
            let abort_handle = LocalAbort(controller.clone());
            cancel.on_cancel(move || {
                abort_handle.0.abort();
            });
        }
    }

    let headers = web_sys::Headers::new().map_err(|err| {
        HttpError::new(
            HttpErrorKind::InvalidRequest,
            format!("Could not create Fetch Headers: {}", js_error_text(&err)),
        )
    })?;

    let is_anthropic = parsed_url
        .host_str()
        .is_some_and(|h| h.eq_ignore_ascii_case("api.anthropic.com"));
    let mut has_anthropic_browser_header = false;

    for (name, value) in &request.headers {
        let lower = name.trim().to_ascii_lowercase();
        if lower == "anthropic-dangerous-direct-browser-access" {
            has_anthropic_browser_header = true;
        }
        if lower == "user-agent" {
            let trimmed_value = value.trim();
            if chosen_relay.is_some() && !trimmed_value.is_empty() {
                headers
                    .set(FORWARDED_USER_AGENT_HEADER, trimmed_value)
                    .map_err(|err| {
                        HttpError::new(
                            HttpErrorKind::InvalidRequest,
                            format!(
                                "Invalid forwarded User-Agent header: {}",
                                js_error_text(&err)
                            ),
                        )
                    })?;
            }
            continue;
        }
        if lower == FORWARDED_USER_AGENT_HEADER && chosen_relay.is_none() {
            continue;
        }
        if is_browser_forbidden_header(&lower) {
            continue;
        }
        headers.append(name.trim(), value).map_err(|err| {
            HttpError::new(
                HttpErrorKind::InvalidRequest,
                format!("Invalid HTTP header '{name}': {}", js_error_text(&err)),
            )
        })?;
    }

    if is_anthropic && !has_anthropic_browser_header {
        let _ = headers.set("anthropic-dangerous-direct-browser-access", "true");
    }

    let init = web_sys::RequestInit::new();
    init.set_method(request.method.as_str());
    init.set_headers(headers.as_ref());
    init.set_mode(web_sys::RequestMode::Cors);
    init.set_redirect(match request.redirects {
        RedirectPolicy::None => web_sys::RequestRedirect::Error,
        RedirectPolicy::Follow(_) => web_sys::RequestRedirect::Follow,
    });
    let signal = controller.signal();
    init.set_signal(Some(&signal));

    if let Some(payload) = &request.body
        && !matches!(request.method, HttpMethod::Get | HttpMethod::Head)
    {
        let body_array = js_sys::Uint8Array::from(payload.as_slice());
        init.set_body(body_array.as_ref());
    }

    let web_request =
        web_sys::Request::new_with_str_and_init(&fetch_url, &init).map_err(|err| {
            HttpError::new(
                HttpErrorKind::InvalidRequest,
                format!("Invalid Fetch Request: {}", js_error_text(&err)),
            )
        })?;

    let global_deadline = request.global_timeout.map(|d| Instant::now() + d);
    let header_timeout = match (request.connect_timeout, request.recv_response_timeout) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    let timeout_reason = Rc::new(Cell::new(WasmTimeoutReason::None));
    let _header_timer = arm_abort_timer(
        header_timeout,
        WasmTimeoutReason::RecvResponse,
        global_deadline,
        &timeout_reason,
        &controller,
        None,
    )?;

    let fetch_promise = if let Some(win) = web_sys::window() {
        win.fetch_with_request(&web_request)
    } else {
        let global = js_sys::global();
        let worker: web_sys::WorkerGlobalScope = global.dyn_into().map_err(|_| {
            HttpError::new(
                HttpErrorKind::Other,
                "Browser fetch global scope (Window or WorkerGlobalScope) is unavailable",
            )
        })?;
        worker.fetch_with_request(&web_request)
    };

    let resp_val = match wasm_bindgen_futures::JsFuture::from(fetch_promise).await {
        Ok(val) => val,
        Err(err) => {
            let timed_out = timeout_reason.get();
            if timed_out != WasmTimeoutReason::None {
                return Err(timeout_reason_to_error(timed_out));
            }
            if request
                .cancel
                .as_ref()
                .is_some_and(HttpCancelToken::is_cancelled)
            {
                return Err(HttpError::new(
                    HttpErrorKind::Cancelled,
                    "HTTP request cancelled",
                ));
            }
            let detail = js_error_text(&err);
            let kind = if request.redirects == RedirectPolicy::None
                && detail.to_ascii_lowercase().contains("redirect")
            {
                HttpErrorKind::RedirectBlocked
            } else {
                // Browser Fetch reports both DNS/connection failures and CORS
                // blocks as `TypeError: Failed to fetch` / `NetworkError`.
                HttpErrorKind::CorsOrNetworkBlocked
            };
            return Err(HttpError::new(
                kind,
                format!("Browser fetch failed (network error or CORS restriction): {detail}"),
            ));
        }
    };

    let response: web_sys::Response = resp_val.dyn_into().map_err(|_| {
        HttpError::new(
            HttpErrorKind::Other,
            "Browser fetch resolved to a non-Response value",
        )
    })?;

    let status = response.status();
    let status_text = response.status_text();
    let resp_headers = collect_web_headers(&response.headers());

    let reader = match response.body() {
        Some(stream) => {
            let raw_reader = stream.get_reader();
            Some(
                raw_reader
                    .dyn_into::<web_sys::ReadableStreamDefaultReader>()
                    .map_err(|_| {
                        HttpError::new(
                            HttpErrorKind::Other,
                            "Could not acquire ReadableStreamDefaultReader",
                        )
                    })?,
            )
        }
        None => None,
    };

    Ok((
        HttpResponseHead {
            status,
            status_text,
            headers: resp_headers,
        },
        PlatformStream {
            controller,
            reader,
            read_timeout: request.read_timeout,
            global_deadline,
            timeout_reason,
            cancel: request.cancel,
        },
    ))
}

#[cfg(target_family = "wasm")]
fn collect_web_headers(headers: &web_sys::Headers) -> Vec<(String, String)> {
    let out: Rc<std::cell::RefCell<Vec<(String, String)>>> =
        Rc::new(std::cell::RefCell::new(Vec::new()));
    if let Ok(for_each_val) = js_sys::Reflect::get(headers.as_ref(), &JsValue::from_str("forEach"))
        && let Ok(for_each) = for_each_val.dyn_into::<js_sys::Function>()
    {
        let out_clone = Rc::clone(&out);
        let cb = Closure::<dyn FnMut(String, String)>::new(move |value: String, name: String| {
            out_clone
                .borrow_mut()
                .push((name.to_ascii_lowercase(), value));
        });
        let _ = for_each.call1(headers.as_ref(), cb.as_ref().unchecked_ref());
    }
    let collected = out.borrow().clone();
    collected
}
