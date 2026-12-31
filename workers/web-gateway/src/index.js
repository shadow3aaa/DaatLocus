// Stateless CORS/User-Agent gateway, WISP v1 TCP/DNS WebSocket relay, and
// Cross-Origin Isolation header injector for the DaatLocus Web (WASM) client.
//
// Responsibilities:
// 1. On `daat-locus.shadow3.work/app*`: proxies GitHub Pages responses while
//    adding `COOP: same-origin`, `COEP: require-corp`, and `CORP: same-origin`
//    so `SharedArrayBuffer` (`qemu-system-x86_64.wasm` pthreads) works on first
//    load without a Service Worker reload.
// 2. On `dl-gateway.shadow3.work/_dl_wisp`: stateless WISP v1 WebSocket relay
//    backed by `cloudflare:sockets` (TCP + HTTP port-80 fetch fallback for
//    Cloudflare-fronted hosts) and DoH (`https://1.1.1.1/dns-query`) for UDP 53.
// 3. On `dl-gateway.shadow3.work/_dl_proxy` (and default route): stateless CORS
//    and `x-dl-user-agent` forwarding gateway matching `DL.Runtime.ProviderNetwork`
//    with `CORP: cross-origin` so requests succeed under `COEP: require-corp`.
//
// Deploy with:
//   npx wrangler deploy -c workers/web-gateway/wrangler.jsonc

import { connect } from "cloudflare:sockets";

const DEFAULT_ALLOWED_ORIGINS = new Set([
  "https://daat-locus.shadow3.work",
  "https://shadow3aaa.github.io",
]);

const DEFAULT_ALLOWED_HOSTS = new Set([
  "opencode.ai",
  "auth.openai.com",
  "chatgpt.com",
  "api.openai.com",
  "github.com",
  "api.github.com",
  "api.githubcopilot.com",
  "api.individual.githubcopilot.com",
  "api.business.githubcopilot.com",
  "api.enterprise.githubcopilot.com",
  "api.anthropic.com",
  "generativelanguage.googleapis.com",
  "openrouter.ai",
  "api.exa.ai",
  "api.tavily.com",
  "api.parallel.ai",
  "api.firecrawl.dev",
  "agent.tinyfish.ai",
]);

const FORWARDED_UA_HEADER = "x-dl-user-agent";

const STRIPPED_REQUEST_HEADERS = new Set([
  "origin",
  "referer",
  "cookie",
  "cookie2",
  "host",
  "connection",
  "keep-alive",
  "proxy-authenticate",
  "proxy-authorization",
  "te",
  "trailer",
  "transfer-encoding",
  "upgrade",
  "content-length",
  FORWARDED_UA_HEADER,
]);

const STRIPPED_RESPONSE_HEADER_PREFIXES = ["access-control-"];
const STRIPPED_RESPONSE_HEADERS = new Set([
  "set-cookie",
  "set-cookie2",
  "transfer-encoding",
  "connection",
]);

const BASE_EXPOSED_HEADERS = [
  "x-request-id",
  "x-opencode-log-id",
  "x-ratelimit-limit-requests",
  "x-ratelimit-remaining-requests",
  "x-ratelimit-reset-requests",
  "retry-after",
  "etag",
  "content-type",
  "mcp-session-id",
];

// WISP v1 frame types & constants
const WISP_TYPE_CONNECT = 0x01;
const WISP_TYPE_DATA = 0x02;
const WISP_TYPE_CONTINUE = 0x03;
const WISP_TYPE_CLOSE = 0x04;

const WISP_STREAM_TCP = 0x01;
const WISP_STREAM_UDP = 0x02;

const WISP_CLOSE_VOLUNTARY = 0x02;
const WISP_CLOSE_INVALID_INFO = 0x41;
const WISP_CLOSE_BLOCKED = 0x47;
const WISP_CLOSE_UNREACHABLE = 0x42;

const WISP_INITIAL_WINDOW = 128;
const WISP_MAX_CHUNK_BYTES = 32 * 1024;
const WISP_MAX_HTTP80_BUFFER = 4 * 1024 * 1024;
const DOH_ENDPOINT = "https://1.1.1.1/dns-query";

const textDecoder = new TextDecoder("utf-8");
const textEncoder = new TextEncoder();

function parseList(raw) {
  if (typeof raw !== "string" || !raw.trim()) return [];
  return raw
    .split(",")
    .map((entry) => entry.trim().toLowerCase())
    .filter(Boolean);
}

function isAllowedOrigin(origin, env) {
  if (!origin) return true;
  let parsed;
  try {
    parsed = new URL(origin);
  } catch {
    return false;
  }
  const normalized = parsed.origin;
  if (DEFAULT_ALLOWED_ORIGINS.has(normalized)) return true;
  if (
    parsed.protocol === "http:" &&
    (parsed.hostname === "localhost" || parsed.hostname === "127.0.0.1")
  ) {
    return true;
  }
  const extra = parseList(env?.ALLOWED_ORIGINS);
  return extra.includes(normalized.toLowerCase());
}

function isAllowedUpstreamHost(hostname, env) {
  const lower = hostname.toLowerCase();
  if (DEFAULT_ALLOWED_HOSTS.has(lower)) return true;
  if (lower.endsWith(".githubcopilot.com")) return true;
  const extra = parseList(env?.EXTRA_ALLOWED_HOSTS);
  for (const entry of extra) {
    if (entry.startsWith("*.")) {
      const suffix = entry.slice(1);
      if (lower.endsWith(suffix) && lower.length > suffix.length) return true;
    } else if (lower === entry) {
      return true;
    }
  }
  return false;
}

function corsHeaders(origin, requestHeaders) {
  const headers = new Headers();
  if (origin) {
    headers.set("access-control-allow-origin", origin);
    headers.set("vary", "Origin, Access-Control-Request-Headers");
  } else {
    headers.set("access-control-allow-origin", "*");
  }
  headers.set("access-control-allow-methods", "GET, HEAD, POST, PUT, PATCH, DELETE, OPTIONS");
  headers.set(
    "access-control-allow-headers",
    requestHeaders ||
      "authorization, content-type, accept, x-api-key, x-goog-api-key, x-dl-user-agent, x-opencode-client, x-opencode-project, x-opencode-session, x-opencode-request, x-opencode-org-id, chatgpt-account-id, anthropic-version, anthropic-dangerous-direct-browser-access, editor-version, editor-plugin-version, copilot-integration-id, openai-intent, mcp-session-id, mcp-protocol-version"
  );
  headers.set("access-control-expose-headers", BASE_EXPOSED_HEADERS.join(", "));
  headers.set("access-control-max-age", "600");
  headers.set("cross-origin-resource-policy", "cross-origin");
  headers.set("cache-control", "no-store");
  return headers;
}

function jsonError(status, message, origin) {
  const headers = corsHeaders(origin, null);
  headers.set("content-type", "application/json; charset=utf-8");
  return new Response(JSON.stringify({ error: message }), { status, headers });
}

function hasControlChars(value) {
  return /[\r\n\0]/.test(value);
}

// ============================================================================
// WISP v1 Stateless Socket & DNS Relay (`/_dl_wisp`)
// ============================================================================

function isBlockedWispDestination(hostname, port) {
  if (!Number.isInteger(port) || port <= 0 || port > 65535 || port === 25) {
    return true;
  }
  if (!hostname || hostname.length > 253 || /[\s\r\n\0/\\@?]/.test(hostname)) {
    return true;
  }
  const clean = hostname.replace(/^\[|\]$/g, "").toLowerCase();
  if (
    clean === "localhost" ||
    clean.endsWith(".localhost") ||
    clean.endsWith(".local") ||
    clean.endsWith(".internal")
  ) {
    return true;
  }
  const ipv4 = /^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/.exec(clean);
  if (ipv4) {
    const a = Number(ipv4[1]);
    const b = Number(ipv4[2]);
    const c = Number(ipv4[3]);
    const d = Number(ipv4[4]);
    if (a > 255 || b > 255 || c > 255 || d > 255) return true;
    if (a === 0 || a === 10 || a === 127) return true;
    if (a === 169 && b === 254) return true;
    if (a === 172 && b >= 16 && b <= 31) return true;
    if (a === 192 && b === 168) return true;
    if (a === 100 && b >= 64 && b <= 127) return true;
    if (a >= 224) return true;
  }
  if (clean.includes(":")) {
    if (
      clean === "::" ||
      clean === "::1" ||
      clean.startsWith("fe80:") ||
      clean.startsWith("fc") ||
      clean.startsWith("fd") ||
      clean.startsWith("ff") ||
      clean.startsWith("::ffff:")
    ) {
      return true;
    }
  }
  return false;
}

function makeWispFrame(type, streamId, payload) {
  const payloadLen = payload ? payload.byteLength : 0;
  const out = new Uint8Array(5 + payloadLen);
  out[0] = type;
  out[1] = streamId & 0xff;
  out[2] = (streamId >>> 8) & 0xff;
  out[3] = (streamId >>> 16) & 0xff;
  out[4] = (streamId >>> 24) & 0xff;
  if (payloadLen > 0) {
    out.set(payload, 5);
  }
  return out;
}

function makeWispContinue(streamId, remaining) {
  const payload = new Uint8Array(4);
  payload[0] = remaining & 0xff;
  payload[1] = (remaining >>> 8) & 0xff;
  payload[2] = (remaining >>> 16) & 0xff;
  payload[3] = (remaining >>> 24) & 0xff;
  return makeWispFrame(WISP_TYPE_CONTINUE, streamId, payload);
}

function makeWispClose(streamId, reason) {
  return makeWispFrame(WISP_TYPE_CLOSE, streamId, new Uint8Array([reason & 0xff]));
}

function concatChunks(chunks) {
  let total = 0;
  for (const c of chunks) total += c.byteLength;
  const out = new Uint8Array(total);
  let off = 0;
  for (const c of chunks) {
    out.set(c, off);
    off += c.byteLength;
  }
  return out;
}

function findHeaderEnd(bytes) {
  for (let i = 0; i + 3 < bytes.byteLength; i++) {
    if (
      bytes[i] === 13 &&
      bytes[i + 1] === 10 &&
      bytes[i + 2] === 13 &&
      bytes[i + 3] === 10
    ) {
      return i;
    }
  }
  return -1;
}

function sendWispChunked(ws, streamId, bytes) {
  for (let off = 0; off < bytes.byteLength; off += WISP_MAX_CHUNK_BYTES) {
    const end = Math.min(bytes.byteLength, off + WISP_MAX_CHUNK_BYTES);
    ws.send(makeWispFrame(WISP_TYPE_DATA, streamId, bytes.subarray(off, end)));
  }
}

async function runHttp80Fallback(stream, ws, sendClose) {
  if (stream.http80InFlight || stream.closed) return;
  const buf = concatChunks(stream.http80Chunks);
  if (buf.byteLength > WISP_MAX_HTTP80_BUFFER) {
    sendClose(WISP_CLOSE_INVALID_INFO);
    return;
  }
  const headerEnd = findHeaderEnd(buf);
  if (headerEnd === -1) return;

  const headerText = textDecoder.decode(buf.subarray(0, headerEnd));
  const lines = headerText.split("\r\n");
  if (lines.length === 0) {
    sendClose(WISP_CLOSE_INVALID_INFO);
    return;
  }
  const reqLine = /^([A-Z]+)\s+(\S+)\s+HTTP\/1\.[01]$/i.exec(lines[0].trim());
  if (!reqLine) {
    sendClose(WISP_CLOSE_INVALID_INFO);
    return;
  }
  const method = reqLine[1].toUpperCase();
  const rawPath = reqLine[2];
  const headers = new Headers();
  let contentLength = 0;
  for (let i = 1; i < lines.length; i++) {
    const colon = lines[i].indexOf(":");
    if (colon <= 0) continue;
    const k = lines[i].slice(0, colon).trim();
    const v = lines[i].slice(colon + 1).trim();
    const lk = k.toLowerCase();
    if (lk === "content-length") {
      const parsed = Number.parseInt(v, 10);
      if (Number.isFinite(parsed) && parsed > 0) contentLength = parsed;
      continue;
    }
    if (lk === "host" || lk === "connection" || lk === "keep-alive" || lk === "accept-encoding") {
      continue;
    }
    headers.append(k, v);
  }
  const bodyBytes = buf.subarray(headerEnd + 4);
  if (bodyBytes.byteLength < contentLength) {
    return;
  }

  stream.http80InFlight = true;
  let targetUrl;
  try {
    targetUrl = rawPath.startsWith("http://") || rawPath.startsWith("https://")
      ? new URL(rawPath)
      : new URL(rawPath.startsWith("/") ? rawPath : `/${rawPath}`, `http://${stream.hostname}`);
  } catch {
    sendClose(WISP_CLOSE_INVALID_INFO);
    return;
  }
  if (targetUrl.protocol !== "http:" && targetUrl.protocol !== "https:") {
    sendClose(WISP_CLOSE_BLOCKED);
    return;
  }

  try {
    const hasBody = method !== "GET" && method !== "HEAD" && contentLength > 0;
    const resp = await fetch(targetUrl.toString(), {
      method,
      headers,
      redirect: "manual",
      ...(hasBody ? { body: bodyBytes.subarray(0, contentLength) } : {}),
    });
    if (stream.closed) return;

    const statusLine = `HTTP/1.1 ${resp.status} ${resp.statusText || "OK"}\r\n`;
    const outHeaders = [];
    for (const [k, v] of resp.headers.entries()) {
      const lk = k.toLowerCase();
      if (lk === "transfer-encoding" || lk === "connection" || lk === "content-encoding") {
        continue;
      }
      outHeaders.push(`${k}: ${v}\r\n`);
    }
    outHeaders.push("Connection: close\r\n\r\n");
    ws.send(
      makeWispFrame(
        WISP_TYPE_DATA,
        stream.id,
        textEncoder.encode(statusLine + outHeaders.join(""))
      )
    );
    if (resp.body && method !== "HEAD") {
      const reader = resp.body.getReader();
      while (!stream.closed) {
        const { value, done } = await reader.read();
        if (done) break;
        if (value && value.byteLength > 0) {
          sendWispChunked(ws, stream.id, value);
        }
      }
    }
    sendClose(WISP_CLOSE_VOLUNTARY);
  } catch {
    sendClose(WISP_CLOSE_UNREACHABLE);
  }
}

function handleWispUpgrade(request, env) {
  const upgrade = request.headers.get("upgrade");
  if (!upgrade || upgrade.toLowerCase() !== "websocket") {
    return new Response(JSON.stringify({ error: "WebSocket upgrade required" }), {
      status: 426,
      headers: { "content-type": "application/json; charset=utf-8" },
    });
  }
  const origin = request.headers.get("origin");
  if (!origin || !isAllowedOrigin(origin, env)) {
    return new Response(JSON.stringify({ error: "Origin not allowed" }), {
      status: 403,
      headers: { "content-type": "application/json; charset=utf-8" },
    });
  }

  const pair = new WebSocketPair();
  const [client, server] = Object.values(pair);
  server.accept();
  try {
    server.binaryType = "arraybuffer";
  } catch {}

  const streams = new Map();

  function safeSend(frame) {
    try {
      server.send(frame);
    } catch {
      // Ignore sends after WebSocket closure.
    }
  }

  function closeStream(streamId, reason, notifyClient) {
    const stream = streams.get(streamId);
    if (!stream || stream.closed) return;
    stream.closed = true;
    streams.delete(streamId);
    if (stream.reader) {
      try {
        void stream.reader.cancel();
      } catch {}
      stream.reader = null;
    }
    if (stream.writer) {
      try {
        void stream.writer.close();
      } catch {}
      stream.writer = null;
    }
    if (stream.socket) {
      try {
        void stream.socket.close();
      } catch {}
      stream.socket = null;
    }
    if (notifyClient) {
      safeSend(makeWispClose(streamId, reason));
    }
  }

  function closeAllStreams() {
    for (const id of Array.from(streams.keys())) {
      closeStream(id, WISP_CLOSE_VOLUNTARY, false);
    }
  }

  // Mandatory WISP v1 initial congestion window grant on stream 0.
  safeSend(makeWispContinue(0, WISP_INITIAL_WINDOW));

  function openTcpStream(streamId, hostname, port) {
    const stream = {
      id: streamId,
      kind: "tcp",
      hostname,
      port,
      closed: false,
      socket: null,
      writer: null,
      reader: null,
      ready: false,
      pendingChunks: [],
      http80Fallback: false,
      http80Chunks: [],
      http80InFlight: false,
      writeChain: Promise.resolve(),
      framesSinceContinue: 0,
    };
    streams.set(streamId, stream);

    let socket;
    try {
      socket = connect({ hostname, port });
    } catch {
      if (port === 80) {
        stream.http80Fallback = true;
        safeSend(makeWispContinue(streamId, WISP_INITIAL_WINDOW));
        return;
      }
      closeStream(streamId, WISP_CLOSE_UNREACHABLE, true);
      return;
    }
    stream.socket = socket;

    socket.opened.then(
      async () => {
        if (stream.closed) {
          try {
            void socket.close();
          } catch {}
          return;
        }
        stream.writer = socket.writable.getWriter();
        stream.reader = socket.readable.getReader();
        stream.ready = true;

        const queued = stream.pendingChunks;
        stream.pendingChunks = [];
        for (const chunk of queued) {
          if (stream.closed) return;
          stream.writeChain = stream.writeChain
            .then(async () => {
              if (!stream.closed && stream.writer) {
                await stream.writer.write(chunk);
              }
            })
            .catch(() => {
              closeStream(streamId, WISP_CLOSE_UNREACHABLE, true);
            });
        }
        safeSend(makeWispContinue(streamId, WISP_INITIAL_WINDOW));

        try {
          while (!stream.closed) {
            const { value, done } = await stream.reader.read();
            if (done) break;
            if (value && value.byteLength > 0 && !stream.closed) {
              sendWispChunked(server, streamId, value);
            }
          }
          closeStream(streamId, WISP_CLOSE_VOLUNTARY, true);
        } catch {
          closeStream(streamId, WISP_CLOSE_VOLUNTARY, true);
        }
      },
      () => {
        if (stream.closed) return;
        stream.socket = null;
        if (port === 80) {
          // Cloudflare-fronted domains cannot be dialed via raw `cloudflare:sockets`.
          // Transparently satisfy plain HTTP/1.1 port-80 requests via Worker `fetch()`.
          stream.http80Fallback = true;
          stream.http80Chunks.push(...stream.pendingChunks);
          stream.pendingChunks = [];
          safeSend(makeWispContinue(streamId, WISP_INITIAL_WINDOW));
          void runHttp80Fallback(stream, server, (r) => closeStream(streamId, r, true));
          return;
        }
        closeStream(streamId, WISP_CLOSE_INVALID_INFO, true);
      }
    );
  }

  function openUdpDnsStream(streamId, port) {
    if (port !== 53) {
      safeSend(makeWispClose(streamId, WISP_CLOSE_BLOCKED));
      return;
    }
    streams.set(streamId, {
      id: streamId,
      kind: "dns",
      closed: false,
    });
    safeSend(makeWispContinue(streamId, WISP_INITIAL_WINDOW));
  }

  async function forwardDohQuery(streamId, payload) {
    const stream = streams.get(streamId);
    if (!stream || stream.closed) return;
    try {
      const resp = await fetch(DOH_ENDPOINT, {
        method: "POST",
        headers: {
          "content-type": "application/dns-message",
          accept: "application/dns-message",
        },
        body: payload,
      });
      if (stream.closed || !resp.ok) return;
      const body = new Uint8Array(await resp.arrayBuffer());
      if (!stream.closed && body.byteLength > 0) {
        sendWispChunked(server, streamId, body);
        safeSend(makeWispContinue(streamId, WISP_INITIAL_WINDOW));
      }
    } catch {
      closeStream(streamId, WISP_CLOSE_UNREACHABLE, true);
    }
  }

  function processWispPacket(bytes) {
    if (bytes.byteLength < 5) return;

    const type = bytes[0];
    const streamId =
      (bytes[1] | (bytes[2] << 8) | (bytes[3] << 16) | (bytes[4] << 24)) >>> 0;
    const payload = bytes.subarray(5);

    if (type === WISP_TYPE_CONNECT) {
      if (streamId === 0 || payload.byteLength < 4 || streams.has(streamId)) {
        safeSend(makeWispClose(streamId, WISP_CLOSE_INVALID_INFO));
        return;
      }
      const streamType = payload[0];
      const port = payload[1] | (payload[2] << 8);
      const hostname = textDecoder.decode(payload.subarray(3)).trim();

      if (streamType === WISP_STREAM_UDP) {
        openUdpDnsStream(streamId, port);
        return;
      }
      if (streamType !== WISP_STREAM_TCP) {
        safeSend(makeWispClose(streamId, WISP_CLOSE_INVALID_INFO));
        return;
      }
      if (isBlockedWispDestination(hostname, port)) {
        safeSend(makeWispClose(streamId, WISP_CLOSE_BLOCKED));
        return;
      }
      openTcpStream(streamId, hostname, port);
      return;
    }

    if (type === WISP_TYPE_DATA) {
      const stream = streams.get(streamId);
      if (!stream || stream.closed) return;
      if (stream.kind === "dns") {
        void forwardDohQuery(streamId, payload.slice());
        return;
      }
      const copy = payload.slice();
      if (stream.http80Fallback) {
        stream.http80Chunks.push(copy);
        void runHttp80Fallback(stream, server, (r) => closeStream(streamId, r, true));
        return;
      }
      if (!stream.ready) {
        stream.pendingChunks.push(copy);
        if (stream.pendingChunks.length >= 64) {
          closeStream(streamId, WISP_CLOSE_INVALID_INFO, true);
        }
        return;
      }
      stream.writeChain = stream.writeChain
        .then(async () => {
          if (stream.closed || !stream.writer) return;
          await stream.writer.write(copy);
          stream.framesSinceContinue++;
          if (stream.framesSinceContinue >= 1) {
            stream.framesSinceContinue = 0;
            safeSend(makeWispContinue(streamId, WISP_INITIAL_WINDOW));
          }
        })
        .catch(() => {
          closeStream(streamId, WISP_CLOSE_VOLUNTARY, true);
        });
      return;
    }

    if (type === WISP_TYPE_CLOSE) {
      closeStream(streamId, WISP_CLOSE_VOLUNTARY, false);
    }
  }

  let msgChain = Promise.resolve();
  server.addEventListener("message", (event) => {
    const raw = event.data;
    msgChain = msgChain
      .then(async () => {
        let bytes;
        if (raw instanceof ArrayBuffer) {
          bytes = new Uint8Array(raw);
        } else if (ArrayBuffer.isView(raw)) {
          bytes = new Uint8Array(raw.buffer, raw.byteOffset, raw.byteLength);
        } else if (raw && typeof raw.arrayBuffer === "function") {
          bytes = new Uint8Array(await raw.arrayBuffer());
        } else {
          return;
        }
        processWispPacket(bytes);
      })
      .catch(() => {});
  });

  server.addEventListener("close", closeAllStreams);
  server.addEventListener("error", closeAllStreams);

  return new Response(null, { status: 101, webSocket: client });
}

export default {
  async fetch(request, env = {}) {
    const reqUrl = new URL(request.url);

    // 1. Inject COOP/COEP headers on `daat-locus.shadow3.work/app*` so first load
    //    is immediately `window.crossOriginIsolated === true` (zero reload).
    if (reqUrl.hostname === "daat-locus.shadow3.work") {
      const upstream = await fetch(request);
      const headers = new Headers(upstream.headers);
      headers.set("cross-origin-opener-policy", "same-origin");
      headers.set("cross-origin-embedder-policy", "require-corp");
      headers.set("cross-origin-resource-policy", "same-origin");
      return new Response(upstream.body, {
        status: upstream.status,
        statusText: upstream.statusText,
        headers,
      });
    }

    // 2. Stateless WISP v1 TCP/DNS WebSocket relay (`/_dl_wisp`).
    if (reqUrl.pathname === "/_dl_wisp") {
      return handleWispUpgrade(request, env);
    }

    const origin = request.headers.get("origin");
    if (origin && !isAllowedOrigin(origin, env)) {
      return new Response(JSON.stringify({ error: "Origin not allowed" }), {
        status: 403,
        headers: { "content-type": "application/json; charset=utf-8" },
      });
    }

    if (request.method === "OPTIONS") {
      const requested = request.headers.get("access-control-request-headers");
      return new Response(null, {
        status: 204,
        headers: corsHeaders(origin, requested),
      });
    }

    const rawTarget = reqUrl.searchParams.get("url");
    if (!rawTarget) {
      return jsonError(400, "Missing ?url= query parameter", origin);
    }

    let target;
    try {
      target = new URL(rawTarget);
    } catch {
      return jsonError(400, "Invalid target URL", origin);
    }

    if (target.protocol !== "https:") {
      return jsonError(403, "Only https:// upstream targets are permitted", origin);
    }
    if (target.port && target.port !== "443") {
      return jsonError(403, "Non-standard upstream ports are not permitted", origin);
    }
    if (target.username || target.password) {
      return jsonError(403, "Embedded URL credentials are not permitted", origin);
    }
    if (!isAllowedUpstreamHost(target.hostname, env)) {
      return jsonError(403, `Upstream host not allowed: ${target.hostname}`, origin);
    }

    const upstreamHeaders = new Headers();
    const forwardedUa = request.headers.get(FORWARDED_UA_HEADER);
    if (forwardedUa !== null) {
      if (hasControlChars(forwardedUa)) {
        return jsonError(400, "Invalid x-dl-user-agent header", origin);
      }
      if (forwardedUa.trim()) {
        upstreamHeaders.set("user-agent", forwardedUa.trim());
      }
    }

    for (const [name, value] of request.headers.entries()) {
      const lower = name.toLowerCase();
      if (
        STRIPPED_REQUEST_HEADERS.has(lower) ||
        lower.startsWith("cf-") ||
        lower.startsWith("x-forwarded-") ||
        lower.startsWith("sec-") ||
        lower.startsWith("x-real-ip")
      ) {
        continue;
      }
      if (lower === "user-agent" && forwardedUa !== null) {
        continue;
      }
      upstreamHeaders.append(name, value);
    }

    const hasBody = request.method !== "GET" && request.method !== "HEAD";
    let upstreamResponse;
    try {
      upstreamResponse = await fetch(target.toString(), {
        method: request.method,
        headers: upstreamHeaders,
        redirect: "manual",
        ...(hasBody ? { body: request.body, duplex: "half" } : {}),
      });
    } catch (err) {
      return jsonError(502, `Upstream request failed: ${String(err)}`, origin);
    }

    const responseHeaders = new Headers();
    for (const [name, value] of upstreamResponse.headers.entries()) {
      const lower = name.toLowerCase();
      if (
        STRIPPED_RESPONSE_HEADERS.has(lower) ||
        STRIPPED_RESPONSE_HEADER_PREFIXES.some((prefix) => lower.startsWith(prefix))
      ) {
        continue;
      }
      responseHeaders.append(name, value);
    }

    const cors = corsHeaders(origin, null);
    for (const [name, value] of cors.entries()) {
      responseHeaders.set(name, value);
    }

    return new Response(upstreamResponse.body, {
      status: upstreamResponse.status,
      statusText: upstreamResponse.statusText,
      headers: responseHeaders,
    });
  },
};
