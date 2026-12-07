// Hiraeth edge: serve the static export from R2, proxy the dynamic origin.
//
// The Railway origin owns the database, the API, admin/ops, covers, and the
// dynamic contributor pages. Everything the export renders (pages, assets,
// JSON, sitemap, redirects) is read from the hiraeth-covers bucket under the
// `site/` prefix, so the origin never has to keep a 100 MB static tree (and
// its page cache) in the container that Railway meters.
//
// Bindings: BUCKET -> the R2 bucket that `hiraeth publish-r2` writes (prefix
// `site`). Route: the site's hostname.

const ORIGIN = "https://hiraeth.up.railway.app";
const PREFIX = "site";
const PROXY_PREFIXES = ["/api/", "/admin", "/ops", "/covers/", "/health", "/ready"];

const SECURITY_HEADERS = {
	"content-security-policy":
		"default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; font-src 'self' data:; connect-src 'self'; object-src 'none'; frame-ancestors 'self'; base-uri 'self'; form-action 'self'",
	"strict-transport-security": "max-age=63072000; includeSubDomains",
	"x-content-type-options": "nosniff",
	"referrer-policy": "strict-origin-when-cross-origin",
};

const TYPES = {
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

let redirectsPromise;

function isProxied(path) {
	return PROXY_PREFIXES.some((prefix) => path === prefix || path.startsWith(prefix));
}

async function redirects(env) {
	redirectsPromise ??= (async () => {
		const object = await env.BUCKET.get(`${PREFIX}/_redirects`);
		const map = new Map();
		if (!object) return map;
		const text = await object.text();
		for (const line of text.split("\n")) {
			const [from, to, code] = line.trim().split(/\s+/);
			if (from?.startsWith("/") && to?.startsWith("/")) {
				map.set(from, { to, code: code === "301" ? 301 : 302 });
				map.set(from.replace(/\/+$/, ""), { to, code: code === "301" ? 301 : 302 });
			}
		}
		return map;
	})();
	return redirectsPromise;
}

function candidateKeys(path, role) {
	const clean = path.replace(/\/+$/, "");
	if (clean === "") return [`${PREFIX}/index.html`];
	const keys = [];
	if (path === "/contributors" && (role === "author" || role === "translator")) {
		keys.push(`${PREFIX}/contributors-role-${role}/index.html`);
	}
	if (/\.[a-z0-9]+$/i.test(clean)) keys.push(`${PREFIX}${clean}`);
	else keys.push(`${PREFIX}${clean}/index.html`, `${PREFIX}${clean}`, `${PREFIX}${clean}.html`);
	return keys;
}

function contentType(path) {
	const extension = path.split(".").pop()?.toLowerCase();
	return TYPES[extension] ?? "application/octet-stream";
}

async function origin(request, path, search) {
	const target = new URL(path + search, ORIGIN);
	return fetch(new Request(target, request));
}

export default {
	async fetch(request, env) {
		const url = new URL(request.url);
		const path = decodeURIComponent(url.pathname);

		if (isProxied(path)) return origin(request, path, url.search);

		const rule = (await redirects(env)).get(path) ?? (await redirects(env)).get(path.replace(/\/+$/, ""));
		if (rule) return Response.redirect(new URL(rule.to, url.origin).toString(), rule.code);

		for (const key of candidateKeys(path, url.searchParams.get("role"))) {
			const object = await env.BUCKET.get(key);
			if (!object) continue;
			const headers = new Headers(SECURITY_HEADERS);
			object.writeHttpMetadata(headers);
			if (!headers.has("content-type")) headers.set("content-type", contentType(key));
			headers.set("etag", object.httpEtag);
			headers.set("cache-control", "public, max-age=60, stale-while-revalidate=300");
			headers.set("vary", "Accept-Encoding");
			const body = request.method === "HEAD" ? null : object.body;
			return new Response(body, { status: 200, headers });
		}

		// Nothing in the export: dynamic origin (contributor detail pages, a
		// page the last export missed, or a real 404).
		return origin(request, path, url.search);
	},
};
