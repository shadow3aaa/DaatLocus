// Stateless CORS and User-Agent forwarding gateway for the DaatLocus Web (WASM) client.
//
// Translates the browser-side contract from `DL.Runtime.ProviderNetwork`:
// - Unwraps `x-dl-user-agent` into upstream `user-agent` (browsers forbid JS
//   from setting `User-Agent` directly on `fetch()`).
// - Stores zero credentials or request payloads.
// - Restricts both caller `Origin` and upstream HTTPS destination hosts to
//   explicit allowlists (extendable via `ALLOWED_ORIGINS` and
//   `EXTRA_ALLOWED_HOSTS` environment variables).
// - Streams request and response bodies without buffering and uses
//   `redirect: "manual"` to preserve `RedirectPolicy::None` guarantees.
//
// Deploy with:
//   npx wrangler deploy -c workers/web-gateway/wrangler.jsonc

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

export default {
  async fetch(request, env = {}) {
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

    const reqUrl = new URL(request.url);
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
