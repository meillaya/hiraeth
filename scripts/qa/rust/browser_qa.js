// Browser-level QA for the search dialog, publisher-index covers, and the
// randomized book-page related tray. Uses Chromium over the DevTools Protocol;
// this is test-only Node, not a runtime dependency.

const { spawn } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");

function parseArgs(argv) {
  const args = { baseUrl: "http://127.0.0.1:4000", output: null, chromium: null };
  for (let index = 0; index < argv.length; index += 1) {
    const value = argv[index];
    if (value === "--base-url") args.baseUrl = argv[++index];
    else if (value === "--output") args.output = argv[++index];
    else if (value === "--chromium") args.chromium = argv[++index];
  }
  return args;
}

function findChromium(explicit) {
  const candidates = [
    explicit,
    process.env.CHROME_BIN,
    "/home/mei/.cache/ms-playwright/chromium-1254/chrome-linux64/chrome",
    "/usr/bin/chromium",
    "/usr/bin/chromium-browser",
    "/usr/bin/google-chrome",
  ].filter(Boolean);
  for (const candidate of candidates) {
    try {
      fs.accessSync(candidate, fs.constants.X_OK);
      return candidate;
    } catch (error) {
      // try next
    }
  }
  return null;
}

function delay(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

class Cdp {
  constructor(ws) {
    this.ws = ws;
    this.nextId = 1;
    this.pending = new Map();
    ws.addEventListener("message", (event) => {
      const message = JSON.parse(String(event.data));
      if (message.id && this.pending.has(message.id)) {
        const { resolve, reject } = this.pending.get(message.id);
        this.pending.delete(message.id);
        if (message.error) reject(new Error(message.error.message));
        else resolve(message.result);
      }
    });
  }

  send(method, params = {}) {
    const id = this.nextId++;
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject });
      this.ws.send(JSON.stringify({ id, method, params }));
      setTimeout(() => {
        if (this.pending.has(id)) {
          this.pending.delete(id);
          reject(new Error(`CDP timeout: ${method}`));
        }
      }, 15000);
    });
  }

  async evaluate(expression) {
    const result = await this.send("Runtime.evaluate", {
      expression,
      awaitPromise: true,
      returnByValue: true,
    });
    if (result.exceptionDetails) {
      throw new Error(result.exceptionDetails.text || "evaluation failed");
    }
    return result.result.value;
  }

  async navigate(url) {
    await this.send("Page.navigate", { url });
    for (let attempt = 0; attempt < 100; attempt += 1) {
      try {
        const state = await this.evaluate("document.readyState");
        if (state === "complete") return;
      } catch (error) {
        // navigation in flight
      }
      await delay(100);
    }
    throw new Error(`page did not load: ${url}`);
  }
}

async function main() {
  const args = parseArgs(process.argv.slice(2));
  const chromium = findChromium(args.chromium);
  if (!chromium) {
    console.error("browser_qa: no Chromium found; pass --chromium or set CHROME_BIN");
    return 2;
  }
  const userDataDir = fs.mkdtempSync(path.join(os.tmpdir(), "hiraeth-qa-"));
  const chrome = spawn(chromium, [
    "--headless=new",
    "--no-sandbox",
    "--disable-gpu",
    "--disable-dev-shm-usage",
    "--remote-debugging-port=0",
    `--user-data-dir=${userDataDir}`,
    "about:blank",
  ]);
  let wsUrl = null;
  chrome.stderr.on("data", (chunk) => {
    const text = String(chunk);
    const match = text.match(/DevTools listening on (ws:\/\/[^\s]+)/);
    if (match) wsUrl = match[1];
  });

  const result = {
    search: { rows: 0, covered: 0, fallbacks: 0, sample: [] },
    publishers: { cards: 0, covers: 0 },
    related: { loads: 0, distinct: 0, sample: [] },
  };
  try {
    for (let attempt = 0; attempt < 100 && !wsUrl; attempt += 1) await delay(100);
    if (!wsUrl) throw new Error("Chromium did not expose a DevTools websocket");
    const debugUrl = new URL(wsUrl);
    const targets = await fetch(`http://${debugUrl.host}/json/list`).then((response) =>
      response.json()
    );
    const page = targets.find((target) => target.type === "page");
    if (!page || !page.webSocketDebuggerUrl) {
      throw new Error("Chromium did not expose a page target");
    }
    const ws = new WebSocket(page.webSocketDebuggerUrl);
    await new Promise((resolve, reject) => {
      ws.addEventListener("open", resolve, { once: true });
      ws.addEventListener("error", reject, { once: true });
    });
    const cdp = new Cdp(ws);
    await cdp.send("Page.enable");
    await cdp.send("Runtime.enable");

    // Search dialog: open it and wait for the API-backed rows.
    await cdp.navigate(args.baseUrl + "/");
    await cdp.evaluate("document.querySelector('[data-search-open]').click(); true");
    await cdp.evaluate(`(() => {
      const input = document.querySelector('[data-search-input]');
      input.value = 'Crossings';
      input.dispatchEvent(new Event('input', { bubbles: true }));
      return true;
    })()`);
    for (let attempt = 0; attempt < 100; attempt += 1) {
      const count = await cdp.evaluate(
        "document.querySelectorAll('#search-window-results .sb-result').length"
      );
      const title = await cdp.evaluate(
        "(document.querySelector('#search-window-results .sb-result b') || {}).textContent || ''"
      );
      if (count > 0 && title.toLowerCase().includes("crossings")) break;
      await delay(100);
    }
    const search = await cdp.evaluate(`(() => {
      const rows = Array.from(document.querySelectorAll('#search-window-results .sb-result'));
      return rows.map((row) => ({
        title: (row.querySelector('b') || {}).textContent || '',
        cover: (row.querySelector('img') || {}).getAttribute ? (row.querySelector('img').getAttribute('src') || '') : '',
        fallback: Boolean(row.querySelector('.sb-fallback'))
      }));
    })()`);
    const apiCover = await cdp.evaluate(
      "fetch('/api/v1/books?page_size=5&sort=random').then((r) => r.json()).then((d) => d.data[0] && d.data[0].cover)"
    );
    const firstRow = await cdp.evaluate(
      "(document.querySelector('#search-window-results .sb-result') || {}).outerHTML || ''"
    );
    const coverDebug = await cdp.evaluate(`fetch('/api/v1/books?page_size=5&sort=random')
      .then((r) => r.json())
      .then((d) => {
        const b = d.data[0];
        const value = b.cover && (b.cover.thumbnail_url || b.cover.public_url);
        try {
          const url = new URL(value, window.location.origin);
          return { value, origin: url.origin, path: url.pathname, same: url.origin === window.location.origin, starts: url.pathname.startsWith('/covers/cache/') };
        } catch (error) { return { value, error: String(error) }; }
      })`);
    result.search.rows = search.length;
    result.search.covered = search.filter((row) => row.cover.startsWith("/covers/cache/")).length;
    result.search.fallbacks = search.filter((row) => row.fallback).length;
    result.search.sample = search.slice(0, 5);
    result.search.apiCover = apiCover;
    result.search.firstRow = firstRow.slice(0, 800);
    result.search.coverDebug = coverDebug;

    // Publisher index cards.
    await cdp.navigate(args.baseUrl + "/publishers");
    const publishers = await cdp.evaluate(`(() => {
      const cards = Array.from(document.querySelectorAll('.sb-presscard'));
      return {
        cards: cards.length,
        covers: cards.filter((card) => card.querySelector('.sb-presscard__well img')).length
      };
    })()`);
    result.publishers = publishers;

    // Related tray: repeated loads should produce more than one set of four.
    const sets = new Set();
    for (let load = 0; load < 6; load += 1) {
      await cdp.navigate(args.baseUrl + "/books/new-directions-crossings");
      const hrefs = await cdp.evaluate(`(() => {
        const cards = Array.from(document.querySelectorAll('#related-grid .sb-book'));
        return cards.map((card) => card.getAttribute('href')).join('|');
      })()`);
      sets.add(hrefs);
      if (load === 0) result.related.sample = hrefs.split("|").slice(0, 4);
    }
    result.related.loads = 6;
    result.related.distinct = sets.size;
    ws.close();
  } finally {
    chrome.kill("SIGTERM");
    await delay(200);
    fs.rmSync(userDataDir, { recursive: true, force: true });
  }

  const output = JSON.stringify(result, null, 2);
  if (args.output) {
    fs.mkdirSync(path.dirname(args.output), { recursive: true });
    fs.writeFileSync(args.output, output + "\n");
  }
  console.log(output);

  if (result.search.rows === 0) {
    console.error("browser_qa: search dialog returned no rows");
    return 1;
  }
  if (result.search.covered === 0) {
    console.error("browser_qa: search dialog loaded no cover images");
    return 1;
  }
  if (result.publishers.cards === 0 || result.publishers.covers === 0) {
    console.error("browser_qa: publisher index has no cover cards");
    return 1;
  }
  if (result.related.distinct <= 1) {
    console.error("browser_qa: related tray did not vary across reloads");
    return 1;
  }
  return 0;
}

main()
  .then((code) => process.exit(code))
  .catch((error) => {
    console.error(error.stack || String(error));
    process.exit(1);
  });
