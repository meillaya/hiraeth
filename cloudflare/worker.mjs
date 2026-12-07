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
const PROXY_PREFIXES = ["/api/", "/admin", "/ops", "/covers/", "/health", "/ready"];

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
}

function isProxied(path) {
	return PROXY_PREFIXES.some((prefix) => path === prefix || path.startsWith(prefix));
}

async function readJson(object) {
	if (!object) return null;
	try {
		return JSON.parse(await object.text());
	} catch {
		return null;
	}
}

function parseRedirects(text) {
	const map = new Map();
	for (const line of text.split("\n")) {
		const [from, to, code] = line.trim().split(/\s+/);
		if (!from?.startsWith("/") || !to?.startsWith("/")) continue;
		const value = { to, code: code === "301" ? 301 : 302 };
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
	return /\.(css|js|mjs|woff2?|ttf|otf|png|jpe?g|webp|avif|gif|svg|ico)$/i.test(path)
		? "public, max-age=300, stale-while-revalidate=600"
		: "public, max-age=60, stale-while-revalidate=300";
}

async function proxy(request, env) {
	const url = new URL(request.url);
	const target = new URL(url.pathname + url.search, env.ORIGIN_URL || ORIGIN);
	const headers = new Headers(request.headers);
	headers.delete("host");
	if (env.EDGE_SECRET) headers.set("x-hiraeth-edge", env.EDGE_SECRET);
	const init = { method: request.method, headers, redirect: "manual" };
	if (request.method !== "GET" && request.method !== "HEAD") init.body = request.body;
	return fetch(new Request(target, init));
}

function plain(status, message) {
	return new Response(message, {
		status,
		headers: { ...SECURITY_HEADERS, "content-type": "text/plain; charset=utf-8" },
	});
}

export default {
	async fetch(request, env) {
		const url = new URL(request.url);
		const rawPath = url.pathname;

		if (isProxied(rawPath)) {
			try {
				return await proxy(request, env);
			} catch {
				return plain(502, "origin unavailable");
			}
		}

		const path = normalizePath(rawPath);
		if (path === null) return plain(400, "bad path");

		const release = await loadRelease(env);
		if (!release.files) return proxy(request, env);

		const rule =
			release.redirects.get(path) ?? release.redirects.get(path.replace(/\/+$/, ""));
		if (rule) return Response.redirect(new URL(rule.to, url.origin).toString(), rule.code);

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
			const ifNoneMatch = request.headers.get("if-none-match");
			if (ifNoneMatch && ifNoneMatch.replace(/^W\//, "") === `"${file.sha256}"`) {
				return new Response(null, { status: 304, headers });
			}
			const body = request.method === "HEAD" ? null : object.body;
			return new Response(body, { status: 200, headers });
		}

		try {
			return await proxy(request, env);
		} catch {
			return plain(502, "origin unavailable");
		}
	},
};
