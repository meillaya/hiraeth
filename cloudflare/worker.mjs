// Hiraeth edge: serve immutable, content-addressed static releases from R2.
//
//   site/current.json            the only mutable object (release pointer)
//   site/manifests/<release>.json  path -> sha256/bytes/content-type
//   site/blobs/<sha256>          immutable bytes shared across releases
//
// A publish uploads blobs, writes the manifest, then flips the pointer. The
// Worker resolves a request through the current manifest, so a request can
// never observe a mixture of two releases. A miss goes to the Railway origin,
// which renders dynamic contributor pages and returns real 404s.
//
// Bindings: BUCKET -> the R2 bucket; vars: ORIGIN_URL, optional EDGE_SECRET
// (added as x-hiraeth-edge on origin requests, for origin lockdown).

const ORIGIN = "https://hiraeth.up.railway.app";
const PREFIX = "site";
const POINTER_TTL_MS = 30_000;
const REDIRECT_CODES = new Set([301, 302, 303, 307, 308]);
const API_CACHE_SECONDS = 30;

// Per-isolate abuse guard. Cloudflare WAF rate limiting is the durable control;
// this stops a single client from hammering the origin through one isolate.
const RATE_WINDOW_MS = 60_000;
const RATE_LIMITS = {
	api: 120,
	admin: 30,
};
const RATE_MAX_CLIENTS = 4096;
const rateBuckets = new Map();

// Upstream infrastructure headers are not part of the public contract.
const STRIPPED_HEADERS = [
	"server",
	"x-powered-by",
	"via",
	"x-railway-edge",
	"x-railway-request-id",
	"x-hikari-trace",
];

const SECURITY_HEADERS = {
	"content-security-policy":
		"default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; font-src 'self' data:; connect-src 'self'; object-src 'none'; frame-ancestors 'self'; base-uri 'self'; form-action 'self'",
	"strict-transport-security": "max-age=63072000; includeSubDomains",
	"x-content-type-options": "nosniff",
	"referrer-policy": "strict-origin-when-cross-origin",
};

const CONTENT_TYPES = {
	html: "text/html; charset=utf-8",
	css: "text/css; charset=utf-8",
	js: "text/javascript; charset=utf-8",
	mjs: "text/javascript; charset=utf-8",
	json: "application/json; charset=utf-8",
	xml: "application/xml; charset=utf-8",
	txt: "text/plain; charset=utf-8",
	svg: "image/svg+xml",
	png: "image/png",
	jpg: "image/jpeg",
	jpeg: "image/jpeg",
	webp: "image/webp",
	avif: "image/avif",
	gif: "image/gif",
	ico: "image/x-icon",
	woff: "font/woff",
	woff2: "font/woff2",
	ttf: "font/ttf",
	otf: "font/otf",
	webmanifest: "application/manifest+json",
};

// Module cache: the pointer is re-read at most every 30 s; manifests and
// redirects are immutable per release, so they are cached by release id.
let state = { release: null, files: null, redirects: null, checkedAt: 0 };
const releases = new Map();

export function resetCache() {
	state = { release: null, files: null, redirects: null, checkedAt: 0 };
	releases.clear();
	rateBuckets.clear();
}

function rateTier(path) {
	if (
		path === "/admin" ||
		path.startsWith("/admin/") ||
		path === "/ops" ||
		path.startsWith("/ops/")
	) {
		return "admin";
	}
	if (path === "/api" || path.startsWith("/api/")) return "api";
	return null;
}

/// Returns the seconds to retry after when the client is over its budget.
function rateLimited(request, path) {
	const tier = rateTier(path);
	if (!tier) return 0;
	const client =
		request.headers.get("cf-connecting-ip") ||
		request.headers.get("x-real-ip") ||
		"unknown";
	const key = `${tier}:${client}`;
	const now = Date.now();
	const bucket = rateBuckets.get(key);
	if (!bucket || bucket.resetAt <= now) {
		if (rateBuckets.size >= RATE_MAX_CLIENTS) {
			for (const [stale, value] of rateBuckets) {
				if (value.resetAt <= now) rateBuckets.delete(stale);
			}
		}
		rateBuckets.set(key, { count: 1, resetAt: now + RATE_WINDOW_MS });
		return 0;
	}
	bucket.count += 1;
	if (bucket.count <= RATE_LIMITS[tier]) return 0;
	return Math.max(1, Math.ceil((bucket.resetAt - now) / 1000));
}

function isProxied(path) {
	return (
		path === "/health" ||
		path === "/ready" ||
		path === "/admin" ||
		path.startsWith("/admin/") ||
		path === "/ops" ||
		path.startsWith("/ops/") ||
		path === "/api" ||
		path.startsWith("/api/") ||
		path.startsWith("/covers/")
	);
}

async function readJson(object, limit = 4_000_000) {
	if (!object) return null;
	try {
		const text = await object.text();
		if (text.length > limit) return null;
		return JSON.parse(text);
	} catch {
		return null;
	}
}

function parseRedirects(text) {
	const map = new Map();
	for (const line of text.split("\n")) {
		const [from, to, code] = line.trim().split(/\s+/);
		if (!from?.startsWith("/") || !to?.startsWith("/") || to.startsWith("//")) continue;
		const parsed = Number(code);
		const value = { to, code: REDIRECT_CODES.has(parsed) ? parsed : 302 };
		map.set(from, value);
		map.set(from.replace(/\/+$/, ""), value);
	}
	return map;
}

async function loadRelease(env) {
	const now = Date.now();
	if (state.files && now - state.checkedAt < POINTER_TTL_MS) return state;
	state.checkedAt = now;
	const pointer = await readJson(await env.BUCKET.get(`${PREFIX}/current.json`));
	if (!pointer?.manifest) {
		state = { release: null, files: null, redirects: null, checkedAt: now };
		return state;
	}
	let entry = releases.get(pointer.release);
	if (!entry) {
		const manifest = await readJson(await env.BUCKET.get(`${PREFIX}/${pointer.manifest}`));
		if (!manifest?.files) {
			state = { release: pointer.release, files: null, redirects: null, checkedAt: now };
			return state;
		}
		const files = new Map();
		for (const file of manifest.files) files.set(file.path, file);
		let redirects = new Map();
		const redirectFile = files.get("_redirects");
		if (redirectFile) {
			const object = await env.BUCKET.get(`${PREFIX}/blobs/${redirectFile.sha256}`);
			if (object) redirects = parseRedirects(await object.text());
		}
		entry = { files, redirects };
		releases.set(pointer.release, entry);
		if (releases.size > 4) releases.delete(releases.keys().next().value);
	}
	state = { release: pointer.release, files: entry.files, redirects: entry.redirects, checkedAt: now };
	return state;
}

function normalizePath(raw) {
	let path;
	try {
		path = decodeURIComponent(raw);
	} catch {
		return null;
	}
	if (path.includes("\0") || path.includes("\\")) return null;
	path = path.replace(/\/{2,}/g, "/");
	if (path.split("/").some((segment) => segment === "..")) return null;
	return path;
}

function candidates(path, role) {
	const clean = path.replace(/\/+$/, "") || "/";
	if (clean === "/") return ["index.html"];
	if (clean === "/404") return ["404/index.html"];
	const list = [];
	if (clean === "/contributors" && (role === "author" || role === "translator")) {
		list.push(`contributors-role-${role}/index.html`);
	}
	if (/\.[a-z0-9]+$/i.test(clean)) {
		list.push(clean.slice(1));
	} else {
		const base = clean.slice(1);
		list.push(`${base}/index.html`, base, `${base}.html`);
	}
	return list.filter((candidate) => candidate !== "_redirects");
}

function contentType(path) {
	const extension = path.split(".").pop()?.toLowerCase();
	return CONTENT_TYPES[extension] ?? "application/octet-stream";
}

function cacheControl(path) {
	// `/assets/v/<content version>/...` cannot change under its URL.
	if (/^assets\/v\//.test(path)) return "public, max-age=31536000, immutable";
	return /\.(css|js|mjs|woff2?|ttf|otf|png|jpe?g|webp|avif|gif|svg|ico)$/i.test(path)
		? "public, max-age=300, stale-while-revalidate=600"
		: "public, max-age=60, stale-while-revalidate=300";
}

function withoutHeaders(headers) {
	const copy = new Headers(headers);
	for (const name of STRIPPED_HEADERS) copy.delete(name);
	return copy;
}

function rebuild(response, headers, status = response.status) {
	const body = status === 204 || status === 304 ? null : response.body;
	return new Response(body, { status, statusText: response.statusText, headers });
}

// Public, anonymous `GET /api/v1/...` responses may be cached for 30 s. A
// request carrying credentials is never cached, and neither is a response that
// says no-store, sets a cookie, or is not a plain 200.
function apiCacheKey(request, path) {
	if (request.method !== "GET") return null;
	if (!path.startsWith("/api/v1/")) return null;
	if (request.headers.has("authorization") || request.headers.has("cookie")) return null;
	const url = new URL(request.url);
	return new Request(`${url.origin}${url.pathname}${url.search}`, { method: "GET" });
}

async function cachedProxy(request, env, ctx, key) {
	const cache = caches.default;
	const hit = await cache.match(key);
	if (hit) {
		const headers = new Headers(hit.headers);
		headers.set("x-hiraeth-cache", "hit");
		// The zone's browser TTL (4 h) would otherwise apply to a Cache API
		// hit; clients must never hold catalogue JSON that long.
		headers.set("cache-control", "no-store");
		return rebuild(hit, headers);
	}
	const response = await proxy(request, env);
	if (response.status !== 200) return response;
	const headers = new Headers(response.headers);
	if (headers.has("content-encoding") || headers.has("set-cookie")) return response;
	if (/(no-store|private)/i.test(headers.get("cache-control") ?? "")) return response;
	headers.delete("vary");
	headers.set("cache-control", `public, max-age=${API_CACHE_SECONDS}`);
	const stored = new Response(response.body, { status: 200, headers });
	const pending = cache.put(key, stored.clone());
	if (ctx?.waitUntil) ctx.waitUntil(pending);
	else await pending;
	const miss = new Headers(headers);
	miss.set("x-hiraeth-cache", "miss");
	return rebuild(stored, miss);
}

async function proxy(request, env) {
	const url = new URL(request.url);
	const origin = new URL(env.ORIGIN_URL || ORIGIN);
	// The request path is attacker-controlled. A path beginning with `//` is
	// protocol-relative to `new URL`, so pin the resolved origin: the edge
	// must never connect to a host other than the origin, and in particular
	// must never send the origin secret there.
	const target = new URL(url.pathname + url.search, origin);
	if (target.origin !== origin.origin) return plain(400, "bad path");
	const headers = new Headers(request.headers);
	for (const header of [
		"host",
		"x-hiraeth-edge",
		"forwarded",
		"x-forwarded-for",
		"x-forwarded-host",
		"x-forwarded-proto",
		"x-real-ip",
		// Ask the origin for identity bytes: the edge cache stores them, and
		// Cloudflare compresses to the client. A response that still arrives
		// encoded is never cached.
		"accept-encoding",
	]) {
		headers.delete(header);
	}
	if (env.EDGE_SECRET) headers.set("x-hiraeth-edge", env.EDGE_SECRET);
	const init = {
		method: request.method,
		headers,
		redirect: "manual",
		signal: AbortSignal.timeout(15_000),
	};
	if (request.method !== "GET" && request.method !== "HEAD") init.body = request.body;
	let response;
	try {
		response = await fetch(new Request(target, init));
	} catch {
		return plain(502, "origin unavailable");
	}
	if (response.status === 404 || response.status >= 500) {
		const copy = withoutHeaders(response.headers);
		copy.set("cache-control", "no-store");
		return new Response(response.body, { status: response.status, headers: copy });
	}
	return rebuild(response, withoutHeaders(response.headers));
}

function plain(status, message, extra = {}) {
	return new Response(message, {
		status,
		headers: {
			...SECURITY_HEADERS,
			"content-type": "text/plain; charset=utf-8",
			"cache-control": "no-store",
			...extra,
		},
	});
}

function etagMatches(header, etag) {
	if (!header) return false;
	return header
		.split(",")
		.map((value) => value.trim())
		.some((value) => value === "*" || value.replace(/^W\//, "") === etag);
}

export default {
	async fetch(request, env, ctx) {
		const url = new URL(request.url);
		const rawPath = url.pathname;
		if (rawPath.startsWith("//")) return plain(400, "bad path");
		const path = normalizePath(rawPath);
		if (path === null) return plain(400, "bad path");

		if (isProxied(path)) {
			const retryAfter = rateLimited(request, path);
			if (retryAfter > 0) {
				return plain(429, "too many requests", { "retry-after": String(retryAfter) });
			}
			const key = apiCacheKey(request, path);
			if (!key || typeof caches === "undefined") return proxy(request, env);
			return cachedProxy(request, env, ctx, key);
		}

		if (request.method !== "GET" && request.method !== "HEAD") {
			return plain(405, "method not allowed", { allow: "GET, HEAD" });
		}

		let release;
		try {
			release = await loadRelease(env);
		} catch {
			return proxy(request, env);
		}
		if (!release.files) return proxy(request, env);

		const rule =
			release.redirects.get(path) ?? release.redirects.get(path.replace(/\/+$/, ""));
		if (rule) {
			const headers = new Headers(SECURITY_HEADERS);
			headers.set("location", new URL(rule.to, url.origin).toString());
			headers.set("cache-control", "public, max-age=60, stale-while-revalidate=300");
			return new Response(null, { status: rule.code, headers });
		}

		for (const candidate of candidates(path, url.searchParams.get("role"))) {
			const file = release.files.get(candidate);
			if (!file) continue;
			const object = await env.BUCKET.get(`${PREFIX}/blobs/${file.sha256}`);
			if (!object) continue;
			const headers = new Headers(SECURITY_HEADERS);
			headers.set("content-type", file.content_type || contentType(candidate));
			headers.set("etag", `"${file.sha256}"`);
			headers.set("cache-control", cacheControl(candidate));
			headers.set("vary", "Accept-Encoding");
			const etag = `"${file.sha256}"`;
			if (etagMatches(request.headers.get("if-none-match"), etag)) {
				return new Response(null, { status: 304, headers });
			}
			const body = request.method === "HEAD" ? null : object.body;
			return new Response(body, { status: 200, headers });
		}

		return proxy(request, env);
	},
};
