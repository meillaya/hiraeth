import assert from "node:assert/strict";
import { beforeEach, test } from "node:test";

import worker, { resetCache } from "./worker.mjs";

const encoder = new TextEncoder();
const sha = (digit) => digit.repeat(64);

function objects() {
	const files = [
		{ path: "index.html", sha256: sha("1"), bytes: 5, content_type: "text/html; charset=utf-8" },
		{ path: "books/x/index.html", sha256: sha("2"), bytes: 5, content_type: "text/html; charset=utf-8" },
		{ path: "assets/css/app.css", sha256: sha("3"), bytes: 5, content_type: "text/css; charset=utf-8" },
		{
			path: "assets/v/abc123/css/app.css",
			sha256: sha("8"),
			bytes: 5,
			content_type: "text/css; charset=utf-8",
		},
		{ path: "404/index.html", sha256: sha("4"), bytes: 5, content_type: "text/html; charset=utf-8" },
		{
			path: "contributors-role-author/index.html",
			sha256: sha("5"),
			bytes: 5,
			content_type: "text/html; charset=utf-8",
		},
		{ path: "_redirects", sha256: sha("6"), bytes: 5, content_type: "application/octet-stream" },
	];
	return {
		"site/current.json": JSON.stringify({ release: "r1", manifest: "manifests/r1.json", created: 1 }),
		"site/manifests/r1.json": JSON.stringify({ release: "r1", created: 1, files }),
		[`site/blobs/${sha("1")}`]: "<h1>home</h1>",
		[`site/blobs/${sha("2")}`]: "<h1>book</h1>",
		[`site/blobs/${sha("3")}`]: "body{color:red}",
		[`site/blobs/${sha("8")}`]: "body{color:blue}",
		[`site/blobs/${sha("4")}`]: "<h1>404</h1>",
		[`site/blobs/${sha("5")}`]: "<h1>authors</h1>",
		[`site/blobs/${sha("6")}`]: "/old /new 301\n/books/long /books/short/ 302\n",
	};
}

function env(extra = {}, secret = "edge-secret") {
	const bucket = new Map(Object.entries({ ...objects(), ...extra }));
	return {
		ORIGIN_URL: "https://origin.test",
		EDGE_SECRET: secret,
		BUCKET: {
			async get(key) {
				const value = bucket.get(key);
				if (value === undefined) return null;
				return {
					text: async () => value,
					body: encoder.encode(value),
					httpEtag: `"${sha("f")}"`,
					writeHttpMetadata() {},
				};
			},
		},
	};
}

let calls;
let cacheStore;
beforeEach(() => {
	resetCache();
	calls = [];
	cacheStore = new Map();
	globalThis.caches = {
		default: {
			async match(key) {
				const hit = cacheStore.get(key.url);
				return hit ? hit.clone() : undefined;
			},
			async put(key, response) {
				cacheStore.set(key.url, response.clone());
			},
		},
	};
	globalThis.fetch = async (request) => {
		calls.push(request);
		return new Response(`origin:${new URL(request.url).pathname}`, {
			status: 200,
			headers: { "content-type": "text/plain" },
		});
	};
});

test("serves a page from the current release with the manifest content type", async () => {
	const response = await worker.fetch(new Request("https://site.test/"), env());
	assert.equal(response.status, 200);
	assert.equal(await response.text(), "<h1>home</h1>");
	assert.equal(response.headers.get("content-type"), "text/html; charset=utf-8");
	assert.equal(response.headers.get("etag"), `"${sha("1")}"`);
	assert.match(response.headers.get("cache-control"), /max-age=60/);
	assert.match(response.headers.get("content-security-policy"), /default-src 'self'/);
});

test("resolves directory URLs with and without a trailing slash", async () => {
	for (const path of ["/books/x", "/books/x/"]) {
		const response = await worker.fetch(new Request(`https://site.test${path}`), env());
		assert.equal(response.status, 200, path);
		assert.equal(await response.text(), "<h1>book</h1>", path);
	}
});

test("serves assets with a longer cache lifetime", async () => {
	const response = await worker.fetch(new Request("https://site.test/assets/css/app.css"), env());
	assert.equal(response.status, 200);
	assert.equal(await response.text(), "body{color:red}");
	assert.equal(response.headers.get("content-type"), "text/css; charset=utf-8");
	assert.match(response.headers.get("cache-control"), /max-age=300/);
});

test("serves a content-versioned asset immutably", async () => {
	const response = await worker.fetch(
		new Request("https://site.test/assets/v/abc123/css/app.css"),
		env(),
	);
	assert.equal(response.status, 200);
	assert.equal(await response.text(), "body{color:blue}");
	assert.equal(response.headers.get("cache-control"), "public, max-age=31536000, immutable");
});

test("applies _redirects from the release", async () => {
	const response = await worker.fetch(new Request("https://site.test/old"), env());
	assert.equal(response.status, 301);
	assert.equal(response.headers.get("location"), "https://site.test/new");

	const temporary = await worker.fetch(new Request("https://site.test/books/long"), env());
	assert.equal(temporary.status, 302);
	assert.equal(temporary.headers.get("location"), "https://site.test/books/short/");
});

test("serves the contributor role page from the release", async () => {
	const response = await worker.fetch(
		new Request("https://site.test/contributors?role=author"),
		env(),
	);
	assert.equal(response.status, 200);
	assert.equal(await response.text(), "<h1>authors</h1>");
});

test("proxies the API to the origin with the edge secret", async () => {
	const response = await worker.fetch(
		new Request("https://site.test/api/v1/books?page_size=1"),
		env(),
	);
	assert.equal(response.status, 200);
	assert.equal(await response.text(), "origin:/api/v1/books");
	assert.equal(calls.length, 1);
	assert.equal(calls[0].headers.get("x-hiraeth-edge"), "edge-secret");
});

test("falls back to the origin for a page not in the release", async () => {
	const response = await worker.fetch(new Request("https://site.test/contributors/jane"), env());
	assert.equal(response.status, 200);
	assert.equal(await response.text(), "origin:/contributors/jane");
	assert.equal(calls[0].headers.get("x-hiraeth-edge"), "edge-secret");
});

test("does not serve a blob that is not named by the manifest", async () => {
	const extra = { [`site/blobs/${sha("9")}`]: "secret" };
	const response = await worker.fetch(
		new Request(`https://site.test/blobs/${sha("9")}`),
		env(extra),
	);
	assert.equal(await response.text(), `origin:/blobs/${sha("9")}`);
});

test("rejects path traversal instead of resolving it", async () => {
	const response = await worker.fetch(
		new Request("https://site.test/%2e%2e%2f%2e%2e%2fsecret.html"),
		env(),
	);
	assert.equal(response.status, 400);
});

test("returns 304 for a matching If-None-Match", async () => {
	const response = await worker.fetch(
		new Request("https://site.test/", { headers: { "if-none-match": `"${sha("1")}"` } }),
		env(),
	);
	assert.equal(response.status, 304);
	assert.equal(await response.text(), "");
});

test("HEAD returns headers without a body", async () => {
	const response = await worker.fetch(
		new Request("https://site.test/", { method: "HEAD" }),
		env(),
	);
	assert.equal(response.status, 200);
	assert.equal(await response.text(), "");
	assert.equal(response.headers.get("etag"), `"${sha("1")}"`);
});

test("a new pointer switches to the new release", async () => {
	const second = {
		files: [
			{ path: "index.html", sha256: sha("7"), bytes: 5, content_type: "text/html; charset=utf-8" },
		],
	};
	const extra = {
		"site/current.json": JSON.stringify({ release: "r2", manifest: "manifests/r2.json", created: 2 }),
		"site/manifests/r2.json": JSON.stringify({ release: "r2", created: 2, files: second.files }),
		[`site/blobs/${sha("7")}`]: "<h1>second</h1>",
	};
	const response = await worker.fetch(new Request("https://site.test/"), env(extra));
	assert.equal(await response.text(), "<h1>second</h1>");
});

test("an instance without a pointer falls back to the origin", async () => {
	const empty = env({ "site/current.json": undefined });
	const response = await worker.fetch(new Request("https://site.test/"), empty);
	assert.equal(await response.text(), "origin:/");
});

test("no edge secret means no lockdown header", async () => {
	await worker.fetch(new Request("https://site.test/api/v1/books"), env({}, null));
	assert.equal(calls[0].headers.get("x-hiraeth-edge"), null);
});

test("refuses a protocol-relative path instead of proxying another host", async () => {
	const response = await worker.fetch(new Request("https://site.test//example.test/x"), env());
	assert.equal(response.status, 400);
	assert.equal(calls.length, 0);
});

test("strips a client edge secret and forwarded headers", async () => {
	await worker.fetch(
		new Request("https://site.test/api/v1/books", {
			headers: {
				"x-hiraeth-edge": "attacker",
				forwarded: "for=1.2.3.4",
				"x-forwarded-host": "evil.test",
			},
		}),
		env(),
	);
	assert.equal(calls[0].headers.get("x-hiraeth-edge"), "edge-secret");
	assert.equal(calls[0].headers.get("forwarded"), null);
	assert.equal(calls[0].headers.get("x-forwarded-host"), null);
});

test("rejects a non-GET static request", async () => {
	const response = await worker.fetch(new Request("https://site.test/", { method: "POST" }), env());
	assert.equal(response.status, 405);
	assert.equal(response.headers.get("allow"), "GET, HEAD");
});

test("redirects carry the security and cache headers", async () => {
	const response = await worker.fetch(new Request("https://site.test/old"), env());
	assert.equal(response.status, 301);
	assert.equal(response.headers.get("location"), "https://site.test/new");
	assert.match(response.headers.get("cache-control"), /max-age=60/);
	assert.match(response.headers.get("content-security-policy"), /default-src 'self'/);
});

test("a proxied 404 is not cached", async () => {
	globalThis.fetch = async () =>
		new Response("missing", { status: 404, headers: { "content-type": "text/plain" } });
	const response = await worker.fetch(
		new Request("https://site.test/contributors/jane"),
		env(),
	);
	assert.equal(response.status, 404);
	assert.equal(response.headers.get("cache-control"), "no-store");
});

test("caches a public API GET and serves the second request from the edge", async () => {
	const first = await worker.fetch(
		new Request("https://site.test/api/v1/books?page_size=2"),
		env(),
	);
	assert.equal(first.status, 200);
	assert.equal(first.headers.get("x-hiraeth-cache"), "miss");
	assert.match(first.headers.get("cache-control"), /max-age=30/);
	assert.equal(first.headers.get("vary"), null);

	const second = await worker.fetch(
		new Request("https://site.test/api/v1/books?page_size=2"),
		env(),
	);
	assert.equal(second.headers.get("x-hiraeth-cache"), "hit");
	// The zone's browser TTL would otherwise apply to a Cache API hit, so a
	// hit must tell clients not to keep catalogue JSON.
	assert.equal(second.headers.get("cache-control"), "no-store");
	assert.equal(await second.text(), "origin:/api/v1/books");
	assert.equal(calls.length, 1);
});

test("does not cache an authenticated or cookie-bearing API request", async () => {
	for (const headers of [{ authorization: "Bearer token" }, { cookie: "session=1" }]) {
		calls = [];
		await worker.fetch(new Request("https://site.test/api/v1/books", { headers }), env());
		await worker.fetch(new Request("https://site.test/api/v1/books", { headers }), env());
		assert.equal(calls.length, 2);
	}
});

test("does not cache a no-store API response", async () => {
	let origin = 0;
	globalThis.fetch = async () =>
		(origin += 1,
		new Response("private", {
			status: 200,
			headers: { "cache-control": "no-store" },
		}));
	const response = await worker.fetch(new Request("https://site.test/api/v1/me"), env());
	assert.equal(response.headers.get("x-hiraeth-cache"), null);
	await worker.fetch(new Request("https://site.test/api/v1/me"), env());
	assert.equal(origin, 2);
});

test("does not cache non-GET or non-API proxy traffic", async () => {
	// Node's fetch requires `duplex` for a streamed body, so this POST carries
	// none; the Worker itself forwards the body unchanged.
	await worker.fetch(new Request("https://site.test/api/v1/books", { method: "POST" }), env());
	await worker.fetch(new Request("https://site.test/admin"), env());
	assert.equal(calls.length, 2);
	assert.equal(cacheStore.size, 0);
});

test("rate limits a client that hammers the API", async () => {
	const headers = { "cf-connecting-ip": "203.0.113.7" };
	for (let index = 0; index < 120; index += 1) {
		const response = await worker.fetch(
			new Request(`https://site.test/api/v1/books?page=${index}`, { headers }),
			env(),
			{},
		);
		assert.equal(response.status, 200, `request ${index}`);
	}
	const limited = await worker.fetch(
		new Request("https://site.test/api/v1/books?page=121", { headers }),
		env(),
		{},
	);
	assert.equal(limited.status, 429);
	assert.ok(Number(limited.headers.get("retry-after")) >= 1);
	assert.equal(limited.headers.get("cache-control"), "no-store");
});

test("rate limits admin attempts more tightly than the API", async () => {
	const headers = { "cf-connecting-ip": "198.51.100.9" };
	for (let index = 0; index < 30; index += 1) {
		await worker.fetch(new Request("https://site.test/admin", { headers }), env(), {});
	}
	const limited = await worker.fetch(
		new Request("https://site.test/admin", { headers }),
		env(),
		{},
	);
	assert.equal(limited.status, 429);
});

test("a different client is not affected by another client's budget", async () => {
	const noisy = { "cf-connecting-ip": "203.0.113.7" };
	const quiet = { "cf-connecting-ip": "192.0.2.44" };
	for (let index = 0; index < 121; index += 1) {
		await worker.fetch(new Request("https://site.test/api/v1/books", { headers: noisy }), env(), {});
	}
	const response = await worker.fetch(
		new Request("https://site.test/api/v1/books", { headers: quiet }),
		env(),
		{},
	);
	assert.equal(response.status, 200);
});

test("strips upstream infrastructure headers from proxied responses", async () => {
	globalThis.fetch = async () =>
		new Response("ok", {
			status: 200,
			headers: {
				server: "nginx",
				"x-powered-by": "express",
				"x-railway-edge": "yyz1",
				"x-railway-request-id": "abc",
				"x-hikari-trace": "trace",
			},
		});
	const response = await worker.fetch(new Request("https://site.test/health"), env());
	for (const name of [
		"server",
		"x-powered-by",
		"x-railway-edge",
		"x-railway-request-id",
		"x-hikari-trace",
	]) {
		assert.equal(response.headers.get(name), null, name);
	}
	assert.equal(await response.text(), "ok");
});
