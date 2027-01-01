// Same-origin Cross-Origin Isolation Service Worker fallback for static hosts
// (such as GitHub Pages or localhost) that do not emit COOP/COEP headers.
// On `daat-locus.shadow3.work/app*`, the Cloudflare Worker injects these
// headers at the edge so the first visit is already isolated with zero reload.

self.addEventListener("install", () => {
    self.skipWaiting();
});

self.addEventListener("activate", (event) => {
    event.waitUntil(self.clients.claim());
});

self.addEventListener("fetch", (event) => {
    const request = event.request;
    if (request.method !== "GET") return;
    if (request.cache === "only-if-cached" && request.mode !== "same-origin") return;

    let url;
    try {
        url = new URL(request.url);
    } catch {
        return;
    }
    if (url.origin !== self.location.origin) return;

    const fetchPromise =
        request.mode === "navigate" ? fetch(request, { cache: "no-cache" }) : fetch(request);

    event.respondWith(
        fetchPromise
            .then((response) => {
                if (response.status === 0 || response.type === "opaque") {
                    return response;
                }
                const headers = new Headers(response.headers);
                headers.set("Cross-Origin-Opener-Policy", "same-origin");
                headers.set("Cross-Origin-Embedder-Policy", "require-corp");
                headers.set("Cross-Origin-Resource-Policy", "same-origin");
                const emptyBody =
                    response.status === 204 ||
                    response.status === 205 ||
                    response.status === 304;
                return new Response(emptyBody ? null : response.body, {
                    status: response.status,
                    statusText: response.statusText,
                    headers,
                });
            })
            .catch(() => fetch(request))
    );
});
