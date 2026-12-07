//! Public document shell and the minimal operator shell.

use crate::html::escape;
use sha2::{Digest, Sha256};
use std::sync::OnceLock;

/// Content version of the compiled CSS/JS bundle.
///
/// Pages reference assets under `/assets/v/<version>/`, so any deploy that
/// changes an asset changes the URL: the edge can serve those paths immutably,
/// and a page cached before a deploy cannot mix old and new assets.
pub fn asset_version() -> &'static str {
    static VERSION: OnceLock<String> = OnceLock::new();
    VERSION.get_or_init(|| {
        let mut hasher = Sha256::new();
        for source in [
            include_str!("../../../../assets/css/tokens.css"),
            include_str!("../../../../assets/css/hiraeth.css"),
            include_str!("../../../../assets/js/hiraeth.js"),
            include_str!("../../../../assets/js/chrome.js"),
            include_str!("../../../../assets/js/search.js"),
            include_str!("../../../../assets/js/shelf.js"),
            include_str!("../../../../assets/js/related.js"),
            include_str!("../../../../assets/static/catalog.js"),
        ] {
            hasher.update((source.len() as u64).to_le_bytes());
            hasher.update(source.as_bytes());
        }
        let digest = hasher.finalize();
        digest
            .iter()
            .take(6)
            .map(|byte| format!("{byte:02x}"))
            .collect()
    })
}

fn versioned_asset(path: &str) -> Option<String> {
    let trimmed = path.trim_start_matches('/');
    let (directory, name) = trimmed
        .strip_prefix("assets/css/")
        .map(|rest| ("css", rest))
        .or_else(|| trimmed.strip_prefix("assets/js/").map(|rest| ("js", rest)))?;
    Some(format!("/assets/v/{}/{directory}/{name}", asset_version()))
}

/// The URL a page should use for an asset: CSS and JS live under the content
/// version, everything else keeps its path.
pub fn asset_url(path: &str) -> String {
    versioned_asset(path).unwrap_or_else(|| path.to_string())
}

/// The relative path the exporter writes an asset to (the same rule as
/// [`asset_url`]).
pub fn asset_path(path: &str) -> String {
    asset_url(path).trim_start_matches('/').to_string()
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SiteCounts {
    pub books: i64,
    pub presses: i64,
    pub collections: i64,
}

#[derive(Debug, Clone)]
pub struct Doc {
    pub title: String,
    pub description: String,
    pub body: String,
    pub noindex: bool,
}

impl Doc {
    pub fn new(
        title: impl Into<String>,
        description: impl Into<String>,
        body: impl Into<String>,
    ) -> Self {
        Self {
            title: title.into(),
            description: description.into(),
            body: body.into(),
            noindex: false,
        }
    }

    pub fn noindex(mut self) -> Self {
        self.noindex = true;
        self
    }
}

pub fn page(doc: Doc) -> String {
    let title = if doc.title.is_empty() {
        "Hiraeth".to_string()
    } else {
        format!("{} · Hiraeth", escape(&doc.title))
    };
    let robots = if doc.noindex {
        "<meta name=\"robots\" content=\"noindex\">"
    } else {
        ""
    };

    format!(
        r##"<!DOCTYPE html>
<html lang="en">
  <head>
    <meta charset="utf-8">
    <meta name="viewport" content="width=device-width, initial-scale=1">
    <meta name="description" content="{description}">
    <meta name="theme-color" content="#dfe7de">
    {robots}
    <title>{title}</title>
    <link rel="icon" href="/images/logo/favicon.svg" type="image/svg+xml">
    <link rel="icon" href="/favicon.ico" sizes="16x16 32x32 48x48">
    <link rel="apple-touch-icon" href="/images/logo/apple-touch-icon.png">
    <link rel="manifest" href="/images/logo/site.webmanifest">
    <link rel="stylesheet" href="{css}">
    <script defer type="module" src="{script}"></script>
  </head>
  <body class="sb-body antialiased">
    <a class="sb-skip" href="#main">Skip to content</a>
    <div class="sb-sheet">
      <header class="sb-header">
        <div class="sb-header__in">
          <a class="sb-brand" href="/" aria-label="Hiraeth — home">
            <img src="/images/logo/logo-wordmark.svg" class="sb-brand__mark" alt="" width="116" height="29">
          </a>
          <nav class="sb-nav" aria-label="Primary">
            <a href="/browse">Books</a>
            <a href="/publishers">Publishers</a>
            <a href="/series">Collections</a>
          </nav>
          <div class="sb-tools">
            <a class="sb-tool" href="/search" data-search-open aria-haspopup="dialog" aria-controls="search-window">Search</a>
            <button class="sb-tool sb-tool--shelf" type="button" data-shelf-open aria-haspopup="dialog" aria-controls="shelf-dialog">Shelf <span data-shelf-count>0</span></button>
            <details class="sb-menu">
              <summary class="sb-tool sb-tool--menu"><span>Menu</span><span class="sb-menu__indicator" aria-hidden="true"></span></summary>
              <div class="sb-mobile" id="mobile-nav">
                <nav aria-label="Mobile">
                  <a href="/browse">Books</a>
                  <a href="/publishers">Publishers</a>
                  <a href="/series">Collections</a>
                  <a href="/shelf">Shelf</a>
                  <a href="/search">Search</a>
                </nav>
              </div>
            </details>
          </div>
        </div>
      </header>
      <main id="main">
{body}
      </main>
    </div>
    <dialog class="sb-dialog sb-dialog--search" id="search-window" aria-labelledby="search-window-title" data-search-dialog>
      <div class="sb-dialog__head">
        <h2 class="sb-dialog__title" id="search-window-title">Search the catalogue</h2>
        <button class="sb-dialog__close" type="button" data-search-close>Close</button>
      </div>
      <form class="sb-searchform" id="search-window-form" role="search" action="/search" method="get" data-search-form>
        <label class="visually-hidden" for="search-window-input">Search by title, author, press, or collection</label>
        <input id="search-window-input" type="search" name="q" placeholder="Title, author, press" autocomplete="off" data-search-input>
      </form>
      <div class="sb-results" id="search-window-results" aria-live="polite" data-search-results></div>
      <div class="sb-search__foot"><a class="sb-link" href="/search" data-search-all>All books →</a></div>
    </dialog>
    <dialog class="sb-dialog sb-dialog--shelf" id="shelf-dialog" aria-labelledby="shelf-dialog-title" data-shelf-dialog>
      <div class="sb-dialog__head">
        <h2 class="sb-dialog__title" id="shelf-dialog-title">Your shelf</h2>
        <button class="sb-dialog__close" type="button" data-shelf-close>Close</button>
      </div>
      <div class="sb-shelf-list" id="shelf-list" data-shelf-list></div>
      <a class="sb-shelf-page-link" href="/shelf">Open the shelf page →</a>
      <p class="sb-dialog__hint">Saved in this browser.</p>
    </dialog>
    <p id="shelf-live" class="visually-hidden" role="status" aria-live="polite"></p>
  </body>
</html>
"##,
        description = escape(&doc.description),
        title = title,
        robots = robots,
        body = doc.body,
        css = asset_url("/assets/css/app.css"),
        script = asset_url("/assets/js/hiraeth.js"),
    )
}

pub fn admin_page(page_title: &str, body: &str) -> String {
    format!(
        r##"<!DOCTYPE html>
<html lang="en">
  <head>
    <meta charset="utf-8">
    <meta name="viewport" content="width=device-width, initial-scale=1">
    <meta name="robots" content="noindex">
    <title>{title} · Hiraeth admin</title>
    <link rel="icon" href="/images/logo/favicon.svg" type="image/svg+xml">
    <link rel="stylesheet" href="{css}">
  </head>
  <body class="admin-body">
    <div class="admin-shell">
      <header class="admin-bar">
        <a href="/admin" class="sb-brand" aria-label="Hiraeth admin home"><img src="/images/logo/logo-wordmark.svg" class="sb-brand__mark" alt="" width="116" height="29"></a>
        <nav class="admin-nav" aria-label="Admin">
          <a href="/admin/candidates">Candidates</a>
          <a href="/ops">Ops health</a>
          <a href="/">Public site</a>
        </nav>
        <p class="admin-bar__title">{title}</p>
      </header>
      <main id="admin-main" class="admin-main">
{body}
      </main>
    </div>
  </body>
</html>
"##,
        title = escape(page_title),
        body = body,
        css = asset_url("/assets/css/app.css"),
    )
}

pub fn ops_page(body: &str) -> String {
    admin_page("Ops", body)
}

pub fn not_found_body(page_title: &str, message: &str) -> String {
    format!(
        r##"<div id="catalog-page-not-found" class="sb-empty">
  <h1 class="sb-record__title--medium">{title}</h1>
  <p>{message}</p>
  <a href="/browse" class="sb-link">Back to books</a>
</div>"##,
        title = escape(page_title),
        message = escape(message),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emits_a_self_contained_shell_without_liveview_or_csrf() {
        let html = page(Doc::new("Books", "Browse books", "<p>body</p>"));
        assert!(html.starts_with("<!DOCTYPE html>"));
        assert!(html.contains("<title>Books · Hiraeth</title>"));
        assert!(html.contains(&format!(
            "src=\"/assets/v/{}/js/hiraeth.js\"",
            asset_version()
        )));
        assert!(html.contains(&format!(
            "href=\"/assets/v/{}/css/app.css\"",
            asset_version()
        )));
        assert!(!html.contains("csrf"));
        assert!(!html.contains("phoenix"));
        assert!(!html.contains("liveSocket"));
        assert!(!html.contains("http://"));
        assert!(!html.contains("https://"));
    }

    #[test]
    fn escapes_the_title() {
        let html = page(Doc::new("A & B", "x", ""));
        assert!(html.contains("A &amp; B"));
    }
}
