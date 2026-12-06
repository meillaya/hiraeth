const el = (tag, cls, text) => {
  const node = document.createElement(tag);
  if (cls) node.className = cls;
  if (text) node.textContent = text;
  return node;
};

const safe = (value) =>
  typeof value === "string" && value.startsWith("/covers/cache/")
    ? value
    : "";

const fallback = (item) => {
  const node = el("span", "sb-fallback");
  node.append(el("span", "sb-fallback__title", item.title || ""));
  return node;
};

const art = (item) => {
  const well = el("span", "sb-cover-well");
  const src = safe(item.cover);
  if (!src) {
    well.append(fallback(item));
    return well;
  }
  const image = document.createElement("img");
  image.src = src;
  image.alt = "Cover for " + (item.title || "book");
  image.addEventListener("error", () => well.replaceChildren(fallback(item)), { once: true });
  well.append(image);
  return well;
};

const card = (item) => {
  const row = el("a", "sb-book");
  row.href = "/books/" + encodeURIComponent(item.slug || "");
  row.append(art(item));
  const meta = el("span", "sb-book__meta");
  meta.append(el("span", "sb-book__title", item.title || ""));
  if (item.author) meta.append(el("span", "sb-book__author", item.author));
  row.append(meta);
  return row;
};

export function initRelated() {
  const script = document.querySelector("[data-related-pool]");
  const grid = document.getElementById("related-grid");
  if (!script || !grid) return;
  let pool;
  try {
    pool = JSON.parse(script.textContent || "[]");
  } catch (error) {
    return;
  }
  if (!Array.isArray(pool) || pool.length <= 4) return;
  const items = pool.slice(0, 8);
  for (let index = items.length - 1; index > 0; index -= 1) {
    const swap = Math.floor(Math.random() * (index + 1));
    [items[index], items[swap]] = [items[swap], items[index]];
  }
  const frag = document.createDocumentFragment();
  for (const item of items.slice(0, 4)) {
    if (item && typeof item.slug === "string" && item.slug) frag.append(card(item));
  }
  if (frag.childElementCount) grid.replaceChildren(frag);
}
