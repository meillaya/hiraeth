//! Page bodies for the public catalogue.

use crate::components::{
    book_card, book_grid_by_work, cover, hero_title_class, pagination, press_card, press_nav,
    record_title_class, result_range, series_row, shelf_item, shelf_item_with_id,
};
use crate::html::{count, escape, initial, number};
use crate::model::{
    Book, ContributorSummary, CoverVariant, PageLinks, PublisherSummary, SeriesSummary,
};
use crate::text;

#[derive(Debug, Clone, Default)]
pub struct BrowseFilters {
    pub q: String,
    pub publisher: String,
    pub role: String,
    pub contributor: String,
    pub format: String,
    pub language: String,
    pub subject: String,
    pub series: String,
    pub year: String,
    pub sort: String,
    pub view: String,
}

impl BrowseFilters {
    pub fn normalized_sort(&self) -> &str {
        match self.sort.as_str() {
            "title" | "author" | "recently_added" | "random" | "newest" => &self.sort,
            _ => "newest",
        }
    }

    pub fn normalized_view(&self) -> &str {
        if self.view == "index" {
            "index"
        } else {
            "covers"
        }
    }

    pub fn query_pairs(&self) -> Vec<(&'static str, String)> {
        let mut pairs = Vec::new();
        for (key, value) in [
            ("q", &self.q),
            ("publisher", &self.publisher),
            ("role", &self.role),
            ("contributor", &self.contributor),
            ("format", &self.format),
            ("language", &self.language),
            ("subject", &self.subject),
            ("series", &self.series),
            ("year", &self.year),
            ("sort", &self.sort),
        ] {
            if !value.is_empty() {
                pairs.push((key, value.clone()));
            }
        }
        if self.normalized_view() == "index" {
            pairs.push(("view", "index".to_string()));
        }
        pairs
    }
}

pub fn home(
    spotlight: Option<&Book>,
    spotlight_upcoming: bool,
    recent: &[Book],
    presses: &[PublisherSummary],
    counts: crate::layout::SiteCounts,
) -> String {
    let hero = spotlight
        .map(|book| {
            let kicker = if spotlight_upcoming {
                "Featured forthcoming"
            } else {
                "Featured book"
            };
            format!(
                r##"<section class="sb-hero" id="home-spotlight">
  <div class="sb-hero__copy">
    <p class="sb-kicker">{kicker} <span>/ {press}</span></p>
    <h1 class="{title_class}">{title}</h1>
    {author}
    {description}
    <p class="sb-hero__meta">{year} <span>/</span> {formats}</p>
    <a href="/books/{slug}" class="sb-button">Open the book <span>→</span></a>
  </div>
  <div class="sb-hero__cover">
    <a href="/books/{slug}">{cover}</a>
  </div>
</section>"##,
                kicker = kicker,
                press = escape(book.publisher.as_deref().unwrap_or("Independent press")),
                title_class = hero_title_class(&book.title),
                title = escape(&book.title),
                author = book
                    .author_line
                    .as_deref()
                    .map(|author| format!(r##"<p class="sb-hero__byline">{}</p>"##, escape(author)))
                    .unwrap_or_default(),
                description = book
                    .description_excerpt(260)
                    .map(|description| format!(
                        r##"<p class="sb-hero__deck">{}</p>"##,
                        escape(&description)
                    ))
                    .unwrap_or_default(),
                year = escape(book.year.as_deref().unwrap_or("Forthcoming")),
                formats = escape(
                    &book
                        .format_summary()
                        .unwrap_or_else(|| "Formats unknown".to_string())
                ),
                slug = escape(&book.slug),
                cover = cover(book, CoverVariant::Hero),
            )
        })
        .unwrap_or_else(|| {
            r##"<section class="sb-empty" id="home-empty">
  <h2>Nothing catalogued yet</h2>
  <p>Sourced records will appear here as they arrive.</p>
</section>"##
                .to_string()
        });

    let recent_cards = recent
        .iter()
        .map(|book| shelf_item_with_id(book, &format!("recent-book-{}", book.work_id)))
        .collect::<String>();
    let presses_rows = presses
        .iter()
        .enumerate()
        .map(|(index, press)| {
            format!(
                r##"<a href="/publishers/{slug}" class="sb-pressrow">
  <span class="sb-pressrow__no">{number}</span>
  <span class="sb-pressrow__name">{name}</span>
  <span class="sb-pressrow__count">{count} books</span>
</a>"##,
                slug = escape(&press.slug),
                number = escape(&number(index + 1)),
                name = escape(&press.name),
                count = escape(&count(press.editions_count)),
            )
        })
        .collect::<String>();

    format!(
        r##"<div id="home-shell">
{hero}
  <section class="sb-ledger" aria-label="Catalogue counts">
    <a href="/browse"><strong>{books}</strong><span>Books</span></a>
    <a href="/publishers"><strong>{presses}</strong><span>Presses</span></a>
    <a href="/series"><strong>{collections}</strong><span>Collections</span></a>
  </section>
  <section class="sb-shelf" id="recent-acquisitions">
    <div class="sb-shelf__head">
      <h2>From the catalogue</h2>
      <a href="/browse?sort=newest" class="sb-link">All {books} books →</a>
    </div>
    <div id="recent-books" class="sb-shelf__grid">{recent}</div>
  </section>
  <section class="sb-presses">
    <div class="sb-sectionhead">
      <h2>Presses</h2>
      <a href="/publishers" class="sb-link">All {presses} presses →</a>
    </div>
    <div class="sb-presslist">{press_rows}</div>
  </section>
</div>"##,
        hero = hero,
        books = escape(&count(counts.books)),
        presses = escape(&count(counts.presses)),
        collections = escape(&count(counts.collections)),
        recent = recent_cards,
        press_rows = presses_rows,
    )
}

pub fn browse(
    books: &[Book],
    links: PageLinks,
    filters: &BrowseFilters,
    publishers: &[PublisherSummary],
    series: &[SeriesSummary],
) -> String {
    let publisher_options = publishers
        .iter()
        .map(|publisher| {
            format!(
                r##"<option value="{slug}"{selected}>{name}</option>"##,
                slug = escape(&publisher.slug),
                selected = selected(&filters.publisher, &publisher.slug),
                name = escape(&publisher.name),
            )
        })
        .collect::<String>();
    let series_options = series
        .iter()
        .map(|series| {
            format!(
                r##"<option value="{slug}"{selected}>{title}</option>"##,
                slug = escape(&series.slug),
                selected = selected(&filters.series, &series.slug),
                title = escape(&series.title),
            )
        })
        .collect::<String>();
    let format_option = |value: &str, label: &str| {
        format!(
            r##"<option value="{value}"{selected}>{label}</option>"##,
            value = value,
            selected = selected(&filters.format, value),
            label = label,
        )
    };
    let sort_option = |value: &str, label: &str| {
        format!(
            r##"<option value="{value}"{selected}>{label}</option>"##,
            value = value,
            selected = selected(filters.normalized_sort(), value),
            label = label,
        )
    };
    let clear = if filters.q.is_empty() && filters.query_pairs().is_empty() {
        String::new()
    } else {
        r##"<a href="/browse" class="sb-filter__clear">Clear</a>"##.to_string()
    };

    let results = if links.total_count == 0 {
        r##"<div class="sb-empty" id="browse-empty">
  <div id="catalog-empty">
    <h2>No catalog entries match.</h2>
    <p>Adjust the filters to widen the search.</p>
    <a href="/browse" class="sb-link">Clear the filters</a>
  </div>
</div>"##
            .to_string()
    } else if filters.normalized_view() == "index" {
        index_rows(books)
    } else {
        format!(
            r##"<div id="catalog-grid" class="sb-grid">{}</div>"##,
            book_grid_by_work(books, "books")
        )
    };
    let results_line = if links.total_count > 0 {
        format!(
            r##"<div class="sb-resultsline"><p id="results-range">Showing {} books</p></div>"##,
            escape(&result_range(links))
        )
    } else {
        String::new()
    };

    format!(
        r##"<div id="browse-shell">
  <header class="sb-pagehead">
    <p class="sb-kicker">The catalogue</p>
    <h1>Books</h1>
  </header>
  <form id="catalog-filter-form" class="sb-filter" action="/browse" method="get" aria-label="Filter the catalogue">
    <input type="hidden" name="role" value="{role}">
    <input type="hidden" name="contributor" value="{contributor}">
    <input type="hidden" name="language" value="{language}">
    <input type="hidden" name="subject" value="{subject}">
    <input type="hidden" name="year" value="{year}">
    <div class="sb-filter__search">
      <label for="browse-search">Search</label>
      <input id="browse-search" type="search" name="q" value="{q}" placeholder="Title, author, press" autocomplete="off">
      {clear}
    </div>
    <div class="sb-filter__controls">
      <div class="sb-control">
        <label for="filter-press">Press</label>
        <select id="filter-press" name="publisher"><option value="">All presses</option>{publisher_options}</select>
      </div>
      <div class="sb-control">
        <label for="filter-format">Format</label>
        <select id="filter-format" name="format"><option value="">All formats</option>{format_options}</select>
      </div>
      <div class="sb-control">
        <label for="filter-series">Collection</label>
        <select id="filter-series" name="series"><option value="">All collections</option>{series_options}</select>
      </div>
      <div class="sb-control">
        <label for="filter-sort">Sort</label>
        <select id="filter-sort" name="sort">{sort_options}</select>
      </div>
      <div class="sb-control sb-control--view">
        <span>View</span>
        <div class="sb-view" role="group" aria-label="View">
          <a href="{covers_href}" aria-pressed="{covers_pressed}">Covers</a>
          <a href="{index_href}" aria-pressed="{index_pressed}">Index</a>
        </div>
      </div>
      <button class="sb-filter__submit" type="submit">Apply</button>
    </div>
  </form>
  {results_line}
  <section id="catalog-index" aria-label="Catalogue results">
    <h2 class="visually-hidden">Shelf</h2>
    {results}
    {pagination}
  </section>
</div>"##,
        q = escape(&filters.q),
        role = escape(&filters.role),
        contributor = escape(&filters.contributor),
        language = escape(&filters.language),
        subject = escape(&filters.subject),
        year = escape(&filters.year),
        clear = clear,
        publisher_options = publisher_options,
        format_options = [
            format_option("paperback", "Paperback"),
            format_option("hardcover", "Hardcover"),
            format_option("ebook", "Ebook"),
            format_option("audiobook", "Audiobook"),
        ]
        .concat(),
        series_options = series_options,
        sort_options = [
            sort_option("newest", "Newest first"),
            sort_option("title", "Title A–Z"),
            sort_option("author", "Author A–Z"),
            sort_option("recently_added", "Recently added"),
        ]
        .concat(),
        covers_href = escape(&view_href(filters, "covers")),
        covers_pressed = if filters.normalized_view() == "covers" {
            "true"
        } else {
            "false"
        },
        index_href = escape(&view_href(filters, "index")),
        index_pressed = if filters.normalized_view() == "index" {
            "true"
        } else {
            "false"
        },
        results_line = results_line,
        results = results,
        pagination = pagination(links, "/browse", &filters.query_pairs()),
    )
}

fn index_rows(books: &[Book]) -> String {
    let rows = books
        .iter()
        .enumerate()
        .map(|(index, book)| {
            format!(
                r##"<div id="index-{work_id}" class="sb-index__row">
  <span class="sb-index__no">{number}</span>
  <a class="sb-index__thumb" href="/books/{slug}" tabindex="-1" aria-hidden="true">{cover}</a>
  <div>
    <a class="sb-index__title" href="/books/{slug}">{title}</a>
    {author}
  </div>
  <span class="sb-index__press">{publisher}</span>
  <span class="sb-index__year">{year}</span>
  <span class="sb-index__formats">{formats}</span>
</div>"##,
                work_id = escape(&book.work_id),
                number = escape(&number(index + 1)),
                slug = escape(&book.slug),
                cover = cover(book, CoverVariant::Thumb),
                title = escape(&book.title),
                author = book
                    .author_line
                    .as_deref()
                    .map(|author| format!(
                        r##"<span class="sb-index__author">{}</span>"##,
                        escape(author)
                    ))
                    .unwrap_or_default(),
                publisher = escape(book.publisher.as_deref().unwrap_or("Unknown press")),
                year = escape(book.year_or_dash()),
                formats = escape(&book.format_summary().unwrap_or_default()),
            )
        })
        .collect::<String>();
    format!(
        r##"<div id="catalogue-index" class="sb-index">
  <div class="sb-index__head"><span>No.</span><span></span><span>Title</span><span>Press</span><span>Year</span><span>Formats</span></div>
  {rows}
</div>"##
    )
}

pub fn book(book: Option<&Book>, related: &[Book]) -> String {
    let Some(book) = book else {
        return r##"<div id="book-not-found" class="sb-empty">
  <h2>No book matches.</h2>
  <a href="/browse" class="sb-link">Back to books</a>
</div>"##
            .to_string();
    };

    let description = book.description.as_deref().map(|description| {
        format!(
            r##"<section id="book-description" class="sb-description"><p>{}</p></section>"##,
            escape(description)
        )
    });
    let praise = if book.praise.is_empty() {
        String::new()
    } else {
        let items = book
            .praise
            .iter()
            .map(|praise| {
                format!(
                    r##"<blockquote><p class="sb-description sb-description--tight">“{quote}”</p><p class="sb-record__translators">{source}</p></blockquote>"##,
                    quote = escape(praise.quote.as_deref().unwrap_or("")),
                    source = escape(praise.source.as_deref().unwrap_or("")),
                )
            })
            .collect::<String>();
        format!(
            r##"<section id="book-editorial-praise" class="sb-subjects"><h2>Editorial praise</h2>{items}</section>"##
        )
    };
    let reviews = if book.review_links.is_empty() {
        String::new()
    } else {
        let items = book
            .review_links
            .iter()
            .map(|review| {
                format!(
                    r##"<article><a href="{href}" class="sb-link" target="_blank" rel="noopener">{source}</a>{excerpt}</article>"##,
                    href = escape(review.source_uri.as_deref().unwrap_or("")),
                    source = escape(review.source.as_deref().unwrap_or("Review")),
                    excerpt = review
                        .excerpt
                        .as_deref()
                        .map(|excerpt| format!(
                            r##"<p class="sb-description sb-description--tight">“{}”</p>"##,
                            escape(excerpt)
                        ))
                        .unwrap_or_default(),
                )
            })
            .collect::<String>();
        format!(
            r##"<section id="book-review-links" class="sb-subjects"><h2>Reviews</h2>{items}</section>"##
        )
    };
    let editions = book
        .formats
        .iter()
        .map(|format| {
            format!(
                r##"<div id="book-format-{slug}" class="sb-edition">
  <span>{label}</span>
  <span>{identifiers}{detail}</span>
  <span>{published}</span>
</div>"##,
                slug = escape(&format.edition_slug),
                label = escape(&format.label()),
                identifiers = if format.identifiers.is_empty() {
                    "—".to_string()
                } else {
                    escape(&format.identifiers.join(", "))
                },
                detail = format
                    .detail_text()
                    .map(|detail| format!(
                        r##"<span class="sb-edition__detail">{}</span>"##,
                        escape(&detail)
                    ))
                    .unwrap_or_default(),
                published = escape(format.published_on.as_deref().unwrap_or("—")),
            )
        })
        .collect::<String>();
    let related_pool = if related.len() > 4 {
        format!(
            r##"<script type="application/json" id="related-pool" data-related-pool>{}</script>"##,
            related_pool_json(related)
        )
    } else {
        String::new()
    };
    let related_section = if related.is_empty() || book.publisher_slug.is_none() {
        String::new()
    } else {
        format!(
            r##"<section id="more-from-press" class="sb-shelf sb-more" aria-labelledby="related-title">
  <div class="sb-shelf__head">
    <h2 id="related-title">More from {publisher}</h2>
    <a href="/publishers/{publisher_slug}" class="sb-link">All books →</a>
  </div>
  <div id="related-grid" class="sb-shelf__grid">{cards}</div>
  {related_pool}
</section>"##,
            publisher = escape(book.publisher.as_deref().unwrap_or("this press")),
            publisher_slug = escape(book.publisher_slug.as_deref().unwrap_or("")),
            cards = related.iter().take(4).map(shelf_item).collect::<String>(),
            related_pool = related_pool,
        )
    };
    let series_line = book.series_line().map(|series| {
        format!(
            r##"<div class="sb-fact"><dt>Collection</dt><dd>{}</dd></div>"##,
            escape(&series)
        )
    });
    let facts = format!(
        r##"<dl class="sb-facts">
  <div class="sb-fact"><dt>Publisher</dt><dd>{publisher}</dd></div>
  <div class="sb-fact"><dt>Publication</dt><dd id="publication-date">{published}</dd></div>
  <div class="sb-fact"><dt>Formats</dt><dd id="book-format-summary">{formats}</dd></div>
  <div class="sb-fact"><dt>ISBN-13</dt><dd>{isbn}</dd></div>
  {original_title}
  {original_language}
  {series}
</dl>"##,
        publisher = match (&book.publisher, &book.publisher_slug) {
            (Some(name), Some(slug)) => format!(
                r##"<a href="/publishers/{}">{}</a>"##,
                escape(slug),
                escape(name)
            ),
            (Some(name), None) => escape(name),
            _ => "Unknown".to_string(),
        },
        published = escape(book.published_on.as_deref().unwrap_or("Not listed")),
        formats = escape(
            &book
                .format_summary()
                .unwrap_or_else(|| "Not listed".to_string())
        ),
        isbn = escape(&book.identifier_line().unwrap_or_else(|| "Not listed".to_string())),
        original_title = book
            .original_title
            .as_deref()
            .map(|title| format!(
                r##"<div class="sb-fact"><dt>Original title</dt><dd id="book-original-title">{}</dd></div>"##,
                escape(title)
            ))
            .unwrap_or_default(),
        original_language = book
            .original_language_code
            .as_deref()
            .map(|code| format!(
                r##"<div class="sb-fact"><dt>Original language</dt><dd id="book-original-language">{}</dd></div>"##,
                escape(code)
            ))
            .unwrap_or_default(),
        series = series_line.unwrap_or_default(),
    );
    let subjects = book.subject_line().map(|subjects| {
        format!(
            r##"<section id="book-subjects" class="sb-subjects"><h2>Subjects</h2><p>{}</p></section>"##,
            escape(&subjects)
        )
    });
    let cover_note = if book.cover.is_none() {
        r##"<p id="missing-cover-note" class="visually-hidden">Cover unavailable; typographic fallback shown.</p>"##
    } else {
        ""
    };
    let storefront = book
        .storefront_url
        .as_deref()
        .map(|url| {
            format!(
                r##"<a id="book-storefront-cta" href="{href}" class="sb-link" target="_blank" rel="noopener">Publisher page <span aria-hidden="true">↗</span></a>"##,
                href = escape(url)
            )
        })
        .unwrap_or_default();

    format!(
        r##"<div id="book-detail-shell">
  <nav class="sb-crumbs" aria-label="Breadcrumb">
    <a href="/browse">Books</a><span aria-hidden="true">/</span>{publisher_crumb}<span>{title}</span>
  </nav>
  <article class="sb-record">
    <div class="sb-record__cover">{cover}{cover_note}</div>
    <div class="sb-record__body">
      <h1 id="book-title" class="{title_class}">{title}</h1>
      {subtitle}
      {author_line}
      {translator_line}
      <div id="book-identifiers" class="visually-hidden">{identifiers}</div>
      {description}
      <div class="sb-record__actions">
        <button id="book-save-shelf" class="sb-button" type="button" data-save data-save-slug="{slug}" data-save-title="{title}" data-save-author="{author}" data-save-publisher="{publisher}" data-save-publisher-slug="{publisher_slug}" data-save-year="{year}" data-save-formats="{formats}" data-save-isbn="{isbn}" aria-pressed="false"><span data-save-label>Save to shelf</span></button>
        {storefront}
        {related_link}
      </div>
      {facts}
      {praise}
      {reviews}
      <section id="book-formats" class="sb-editions">
        <h2>Editions</h2>
        <div class="sb-edition sb-edition--head"><span>Format</span><span>ISBN-13</span><span>Publication</span></div>
        {editions}
      </section>
      {subjects}
    </div>
  </article>
  {related_section}
</div>"##,
        publisher_crumb = book
            .publisher_slug
            .as_deref()
            .map(|slug| format!(
                r##"<a href="/publishers/{slug}">{name}</a><span aria-hidden="true">/</span>"##,
                slug = escape(slug),
                name = escape(book.publisher.as_deref().unwrap_or("")),
            ))
            .unwrap_or_default(),
        title = escape(&book.title),
        title_class = record_title_class(&book.title),
        subtitle = book
            .subtitle
            .as_deref()
            .map(|subtitle| format!(
                r##"<p class="sb-record__translators">{}</p>"##,
                escape(subtitle)
            ))
            .unwrap_or_default(),
        author_line = book
            .author_line
            .as_deref()
            .map(|author| format!(
                r##"<p id="book-authors" class="sb-record__byline"><span class="visually-hidden">by </span>{}</p>"##,
                escape(author)
            ))
            .unwrap_or_default(),
        translator_line = text::role_names(book.translators.clone())
            .map(|translators| format!(
                r##"<p id="book-translators" class="sb-record__translators">translated by {}</p>"##,
                escape(&translators)
            ))
            .unwrap_or_default(),
        identifiers = escape(&book.identifiers.join(" ")),
        description = description.unwrap_or_default(),
        slug = escape(&book.slug),
        author = escape(book.author_line.as_deref().unwrap_or("")),
        publisher = escape(book.publisher.as_deref().unwrap_or("")),
        publisher_slug = escape(book.publisher_slug.as_deref().unwrap_or("")),
        year = escape(book.year.as_deref().unwrap_or("")),
        formats = escape(&book.format_summary().unwrap_or_default()),
        isbn = escape(&book.identifier_line().unwrap_or_default()),
        storefront = storefront,
        related_link = if related.is_empty() || book.publisher_slug.is_none() {
            String::new()
        } else {
            r##"<a class="sb-link" href="#more-from-press">More from this press <span aria-hidden="true">↓</span></a>"##
                .to_string()
        },
        facts = facts,
        praise = praise,
        reviews = reviews,
        editions = editions,
        subjects = subjects.unwrap_or_default(),
        cover = cover(book, CoverVariant::Record),
        cover_note = cover_note,
        related_section = related_section,
    )
}

/// A compact, script-safe JSON pool for the client-side related tray.
///
/// The server renders four cards for no-JS readers; the pool lets
/// `assets/js/related.js` choose a different four per visit without an API
/// request. `</` and `<!--` are escaped so a hostile title cannot terminate
/// the `<script type="application/json">` block.
fn related_pool_json(books: &[Book]) -> String {
    let items = books
        .iter()
        .take(8)
        .map(|book| {
            serde_json::json!({
                "slug": book.slug,
                "title": book.title,
                "author": book.author_line,
                "year": book.year,
                "cover": book.cover.as_ref().map(|cover| cover.src.clone()),
            })
        })
        .collect::<Vec<_>>();
    serde_json::to_string(&items)
        .unwrap_or_else(|_| "[]".to_string())
        .replace("</", "<\\/")
        .replace("<!--", "\\u003c!--")
}

pub fn publishers(publishers: &[PublisherSummary]) -> String {
    format!(
        r##"<div id="publishers-shell">
  <header class="sb-pagehead">
    <p class="sb-kicker">The presses <span>/</span> {count} imprints</p>
    <h1>Publishers</h1>
  </header>
  <div id="publishers-grid" class="sb-pressgrid">{cards}</div>
</div>"##,
        count = escape(&count(publishers.len() as i64)),
        cards = publishers.iter().map(press_card).collect::<String>(),
    )
}

pub struct PublisherPage<'a> {
    pub publisher: &'a PublisherSummary,
    pub books: &'a [Book],
    pub series: &'a [SeriesSummary],
    pub formats: usize,
    pub publishers: &'a [PublisherSummary],
    pub index: Option<usize>,
}

pub fn publisher(page: &PublisherPage<'_>) -> String {
    let publisher = page.publisher;
    let sample = publisher
        .sample
        .as_ref()
        .filter(|sample| sample.cover.is_some())
        .map(|sample| cover(sample, CoverVariant::Record))
        .unwrap_or_else(|| {
            format!(
                r##"<div class="sb-pressmark">{}</div>"##,
                escape(&initial(&publisher.name))
            )
        });
    let description = publisher.description.as_deref().map(|description| {
        format!(
            r##"<p class="sb-presshead__intro">{}</p>"##,
            escape(description)
        )
    });
    let body = if page.books.is_empty() {
        r##"<div id="publisher-no-editions" class="sb-empty sb-empty--press">
  <h2>No books yet.</h2>
  <a href="/publishers" class="sb-link">All presses</a>
</div>"##
            .to_string()
    } else {
        let cards = page
            .books
            .iter()
            .take(24)
            .map(|book| book_card(book, "publisher-edition"))
            .collect::<String>();
        let more = if publisher.editions_count > 24 {
            format!(
                r##"<p class="sb-pagehead__meta"><a href="/browse?publisher={slug}" class="sb-link">All {count} books from this press →</a></p>"##,
                slug = escape(&publisher.slug),
                count = escape(&count(publisher.editions_count)),
            )
        } else {
            String::new()
        };
        format!(
            r##"<div id="publisher-editions-stream" class="sb-grid sb-grid--press">{cards}</div>{more}"##
        )
    };

    format!(
        r##"<div id="publisher-detail-shell">
  <header id="publisher-masthead" class="sb-presshead">
    <div class="sb-presshead__cover">{sample}</div>
    <div class="sb-presshead__body">
      <p class="sb-kicker">Publisher</p>
      <h1 id="publisher-title">{name}</h1>
      {description}
      <div class="sb-pressledger">
        <span><strong>{books}</strong> {book_label}</span>
        <span><strong>{series}</strong> {series_label}</span>
        <span><strong>{formats}</strong> {format_label}</span>
      </div>
      <div class="sb-presshead__actions">
        <a id="publisher-browse-cta" href="/browse?publisher={slug}" class="sb-button">Browse this press <span>→</span></a>
        <a href="/publishers" class="sb-link">All presses →</a>
      </div>
    </div>
  </header>
  <section id="publisher-editions" class="sb-pressworks">
    <div class="sb-sectionhead"><h2>Books from this press</h2></div>
    {body}
  </section>
  {nav}
</div>"##,
        name = escape(&publisher.name),
        description = description.unwrap_or_default(),
        books = escape(&count(publisher.editions_count)),
        book_label = plural(publisher.editions_count, "book"),
        series = escape(&count(page.series.len() as i64)),
        series_label = plural(page.series.len() as i64, "collection"),
        formats = escape(&count(page.formats as i64)),
        format_label = plural(page.formats as i64, "format"),
        slug = escape(&publisher.slug),
        body = body,
        nav = press_nav(page.publishers, page.index),
        sample = sample,
    )
}

pub fn series_index(series: &[SeriesSummary]) -> String {
    let empty = if series.is_empty() {
        r##"<div class="sb-empty" id="series-empty">
  <h2>No collections yet.</h2>
  <p>Series and collections will appear here as the archive grows.</p>
</div>"##
    } else {
        ""
    };

    let mut grouped: Vec<(String, Vec<&SeriesSummary>)> = Vec::new();
    for collection in series {
        let publisher = collection
            .publisher
            .clone()
            .unwrap_or_else(|| "Independent press".to_string());
        match grouped.iter_mut().find(|(name, _)| name == &publisher) {
            Some((_, items)) => items.push(collection),
            None => grouped.push((publisher, vec![collection])),
        }
    }
    grouped.sort_by_key(|(name, _)| name.to_lowercase());

    let rows = grouped
        .iter()
        .map(|(publisher, collections)| {
            let slug = collections
                .iter()
                .find_map(|collection| collection.publisher_slug.as_deref());
            let heading = match slug {
                Some(slug) => format!(
                    r##"<a href="/publishers/{}">{}</a>"##,
                    escape(slug),
                    escape(publisher)
                ),
                None => escape(publisher),
            };
            let count = format!(
                "{} {}",
                collections.len(),
                plural(collections.len() as i64, "collection")
            );
            format!(
                r##"<section class="sb-collection">
  <div class="sb-collection__press">
    <h2>{heading}</h2>
    <p>{count}</p>
  </div>
  <div class="sb-collection__list">{rows}</div>
</section>"##,
                heading = heading,
                count = count,
                rows = collections
                    .iter()
                    .enumerate()
                    .map(|(index, collection)| series_row(collection, index + 1))
                    .collect::<String>(),
            )
        })
        .collect::<String>();

    format!(
        r##"<div id="series-shell">
  <header class="sb-pagehead">
    <p class="sb-kicker">The catalogue</p>
    <h1>Collections</h1>
  </header>
  <div id="series-rows" class="sb-collections">{empty}{rows}</div>
</div>"##
    )
}

pub fn series_show(series: Option<&SeriesSummary>, books: &[Book]) -> String {
    let Some(series) = series else {
        return r##"<div id="series-not-found" class="sb-empty">
  <h2>No collection matches.</h2>
  <p>Choose another collection from the index.</p>
  <a href="/series" class="sb-link">Back to collections</a>
</div>"##
            .to_string();
    };
    let cards = books
        .iter()
        .take(24)
        .map(|book| book_card(book, "series-detail-edition"))
        .collect::<String>();
    let more = if series.editions_count > 24 {
        format!(
            r##"<p class="sb-pagehead__meta"><a href="/browse?series={slug}" class="sb-link">All {count} books in this collection →</a></p>"##,
            slug = escape(&series.slug),
            count = escape(&count(series.editions_count)),
        )
    } else {
        String::new()
    };
    format!(
        r##"<div id="series-detail-shell">
  <header class="sb-pagehead">
    <p class="sb-kicker">Collection</p>
    <h1 id="series-title">{title}</h1>
    <p class="sb-pagehead__meta">
      <span><strong>{count}</strong> books</span>
      {publisher}
    </p>
  </header>
  <section id="series-editions" class="sb-pressworks">
    <div class="sb-sectionhead"><h2>Books</h2></div>
    <div id="series-editions-stream" class="sb-grid sb-grid--press">{cards}</div>
    {more}
  </section>
</div>"##,
        title = escape(&series.title),
        count = escape(&count(series.editions_count)),
        publisher = match (&series.publisher, &series.publisher_slug) {
            (Some(name), Some(slug)) => format!(
                r##"<span><a href="/publishers/{}">{}</a></span>"##,
                escape(slug),
                escape(name)
            ),
            _ => String::new(),
        },
        cards = cards,
        more = more,
    )
}

pub fn contributors(contributors: &[ContributorSummary], role: Option<&str>) -> String {
    let title = match role {
        Some("author") => "Authors",
        Some("translator") => "Translators",
        _ => "Contributors",
    };
    let role_link = |label: &str, value: Option<&str>, href: &str| {
        let active = value == role;
        format!(
            r##"<a href="{href}" class="sb-tool sb-role-link{current}">{label}</a>"##,
            href = href,
            current = if active { " is-current" } else { "" },
            label = label
        )
    };
    let rows = contributors
        .iter()
        .take(300)
        .map(|contributor| {
            format!(
                r##"<a id="contributor-{slug}" class="sb-pressitem" href="/contributors/{slug}">
  <span class="sb-pressitem__no">{count_label}</span>
  <span class="sb-pressitem__name">{name}</span>
  <span class="sb-pressitem__count">{roles}</span>
  <span class="sb-pressitem__thumb"><span class="sb-pressmark">{initial}</span></span>
</a>"##,
                slug = escape(&contributor.slug),
                count_label = escape(&count_label(contributor.books_count)),
                name = escape(&contributor.name),
                roles = escape(&contributor.role_line()),
                initial = escape(&initial(&contributor.name)),
            )
        })
        .collect::<String>();
    format!(
        r##"<div id="contributors-shell">
  <header class="sb-pagehead">
    <p class="sb-kicker">Directory</p>
    <h1>{title}</h1>
    <nav id="contributor-roles" class="sb-rolebar" aria-label="Contributor role filters">
      {all}{authors}{translators}
    </nav>
  </header>
  <div id="contributors-grid" class="sb-pressindex">{rows}</div>
</div>"##,
        title = title,
        all = role_link("All", None, "/contributors"),
        authors = role_link("Authors", Some("author"), "/contributors?role=author"),
        translators = role_link(
            "Translators",
            Some("translator"),
            "/contributors?role=translator"
        ),
        rows = rows,
    )
}

pub fn contributor(contributor: Option<&ContributorSummary>) -> String {
    let Some(contributor) = contributor else {
        return r##"<div id="contributor-not-found" class="sb-empty">
  <h2>No contributor matches.</h2>
  <a href="/contributors" class="sb-link">Back to contributors</a>
</div>"##
            .to_string();
    };
    let cards = contributor
        .books
        .iter()
        .map(|book| book_card(book, "contributor-book"))
        .collect::<String>();
    format!(
        r##"<div id="contributor-detail-shell">
  <header class="sb-presshead">
    <div class="sb-presshead__cover"><div class="sb-pressmark">{initial}</div></div>
    <div class="sb-presshead__body">
      <p class="sb-kicker">Contributor</p>
      <h1 id="contributor-title">{name}</h1>
      <p id="contributor-roles" class="sb-presshead__intro">{roles}</p>
      <div class="sb-pressledger">
        <span><strong>{books}</strong> books</span>
        <span><strong>{role_count}</strong> roles</span>
      </div>
    </div>
  </header>
  <section id="contributor-books" class="sb-pressworks">
    <div class="sb-sectionhead"><h2>Books</h2></div>
    <div id="contributor-books-stream" class="sb-grid sb-grid--press">{cards}</div>
  </section>
</div>"##,
        initial = escape(&initial(&contributor.name)),
        name = escape(&contributor.name),
        roles = escape(&contributor.role_line()),
        books = contributor.books_count,
        role_count = contributor.roles.len(),
        cards = cards,
    )
}

pub fn search(query: &str, books: &[Book], links: PageLinks) -> String {
    let results = if links.total_count == 0 {
        r##"<div class="sb-empty" id="search-empty">
  <h2>No catalog entries match.</h2>
  <a href="/search" class="sb-link">Clear search</a>
</div>"##
            .to_string()
    } else {
        format!(
            r##"<div id="search-results-body" class="sb-grid">{cards}</div>{pagination}"##,
            cards = book_grid_by_work(books, "results"),
            pagination = search_pagination(links, query),
        )
    };
    let clear = if query.is_empty() {
        String::new()
    } else {
        r##"<a href="/search" class="sb-filter__clear">Clear</a>"##.to_string()
    };
    let label = if query.is_empty() {
        "Full index".to_string()
    } else {
        format!("Results for “{query}”")
    };
    format!(
        r##"<div id="search-shell">
  <header class="sb-pagehead">
    <p class="sb-kicker">The catalogue</p>
    <h1>Search</h1>
  </header>
  <section class="sb-filter" aria-label="Search the catalogue">
    <form id="catalog-search-form" action="/search" method="get">
      <div class="sb-filter__search">
        <label for="catalog-search-input">Search</label>
        <input id="catalog-search-input" type="search" name="q" value="{query}" placeholder="Title, author, press, ISBN" autocomplete="off">
        {clear}
        <button type="submit">Search</button>
      </div>
    </form>
  </section>
  <section id="search-results">
    <div class="sb-resultsline">
      <p class="sb-kicker">{label}</p>
      <p><span>{count} found</span></p>
    </div>
    {results}
  </section>
</div>"##,
        query = escape(query),
        clear = clear,
        label = escape(&label),
        count = escape(&count(links.total_count)),
        results = results,
    )
}

fn search_pagination(links: PageLinks, query: &str) -> String {
    if links.total_pages <= 1 {
        return String::new();
    }
    let url = |page: u32| {
        let mut pairs = Vec::new();
        if page > 1 {
            pairs.push(("page", page.to_string()));
        }
        if !query.is_empty() {
            pairs.push(("q", query.to_string()));
        }
        if pairs.is_empty() {
            "/search".to_string()
        } else {
            format!(
                "/search?{}",
                pairs
                    .into_iter()
                    .map(|(key, value)| format!("{}={}", key, encode(&value)))
                    .collect::<Vec<_>>()
                    .join("&")
            )
        }
    };
    let previous = if links.page > 1 {
        format!(
            r##"<a href="{url}" id="catalog-prev-page" class="qi-action-link rounded-sm hover:underline">← Previous</a>"##,
            url = escape(&url(links.page - 1))
        )
    } else {
        r##"<span class="qi-muted">← Previous</span>"##.to_string()
    };
    let following = if links.page < links.total_pages {
        format!(
            r##"<a href="{url}" id="catalog-next-page" class="qi-action-link rounded-sm hover:underline">Next →</a>"##,
            url = escape(&url(links.page + 1))
        )
    } else {
        r##"<span class="qi-muted">Next →</span>"##.to_string()
    };
    format!(
        r##"<nav id="catalog-pagination" class="qi-muted flex items-center justify-between border-t qi-divider pt-4 text-xs font-mono">{previous}<span id="catalog-page-count">Page {page} of {total}</span>{following}</nav>"##,
        previous = previous,
        page = links.page,
        total = links.total_pages,
        following = following,
    )
}

pub fn shelf(starters: &[Book], catalog_count: i64) -> String {
    let starter_cards = starters.iter().map(shelf_item).collect::<String>();
    let start = if starters.is_empty() {
        String::new()
    } else {
        format!(
            r##"<div class="sb-start">
  <div class="sb-start__head">
    <p class="sb-kicker">Start here</p>
    <a class="sb-link" href="/browse">All {count} books →</a>
  </div>
  <div class="sb-start__grid" id="shelf-start-grid">{cards}</div>
</div>"##,
            count = escape(&count(catalog_count)),
            cards = starter_cards,
        )
    };
    format!(
        r##"<div id="shelf-shell" data-shelf-page>
  <header class="sb-pagehead sb-shelf-head">
    <p class="sb-kicker">Your books</p>
    <h1 id="shelf-title">Shelf</h1>
    <div class="sb-shelf-tools">
      <p><strong data-shelf-total>0</strong> <span data-shelf-total-label>books</span> saved</p>
      <button class="sb-button" id="export-shelf" type="button" data-shelf-export hidden>Export reading list <span aria-hidden="true">↓</span></button>
    </div>
  </header>
  <section class="sb-shelf-page" aria-label="Reading list">
    <div class="sb-listbar" id="shelf-listbar" hidden><h2>Reading list</h2><p>Newest saved first</p></div>
    <div id="shelf-page-list" hidden></div>
    <div class="sb-empty sb-empty--shelf" id="shelf-page-empty" data-shelf-empty>
      <h2>No books saved yet.</h2>
      <p>Save a book and it will appear here.</p>
      {start}
    </div>
    <noscript><p class="sb-shelf-noscript">The shelf is stored in this browser and needs JavaScript to read it. The starter shelf above is available without it.</p></noscript>
  </section>
</div>"##
    )
}

fn selected(current: &str, value: &str) -> &'static str {
    if current == value { " selected" } else { "" }
}

fn view_href(filters: &BrowseFilters, view: &str) -> String {
    let mut pairs = filters.query_pairs();
    pairs.retain(|(key, _)| *key != "view");
    if view == "index" {
        pairs.push(("view", "index".to_string()));
    }
    if pairs.is_empty() {
        return "/browse".to_string();
    }
    format!(
        "/browse?{}",
        pairs
            .into_iter()
            .map(|(key, value)| format!("{}={}", key, encode(&value)))
            .collect::<Vec<_>>()
            .join("&")
    )
}

fn encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char)
            }
            b' ' => out.push_str("%20"),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

fn count_label(count: i64) -> String {
    if count <= 0 {
        "—".to_string()
    } else if count < 10 {
        format!("0{count}")
    } else {
        count.to_string()
    }
}

fn plural(value: i64, singular: &str) -> String {
    if value == 1 {
        singular.to_string()
    } else {
        format!("{singular}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::SiteCounts;
    use serde_json::json;

    fn example_book(slug: &str, title: &str) -> Book {
        Book::from_value(&json!({
            "id": format!("id-{slug}"),
            "slug": slug,
            "title": title,
            "publisher": "Press",
            "publisher_slug": "press",
            "year": 2024,
            "authors": [{"name": "Ada"}],
            "formats": [{"edition_slug": format!("{slug}-pb"), "format": "paperback", "format_label": "Paperback", "identifiers": ["9780000000000"]}],
            "identifiers": ["9780000000000"],
            "subjects": ["Fiction"],
            "series_titles": [],
            "praise": [],
            "review_links": []
        }))
    }

    #[test]
    fn home_renders_counts_and_shelf() {
        let spotlight = example_book("spot", "Spot");
        let recent = [example_book("a", "A"), example_book("b", "B")];
        let html = home(
            Some(&spotlight),
            false,
            &recent,
            &[],
            SiteCounts {
                books: 7565,
                presses: 19,
                collections: 8,
            },
        );
        assert!(html.contains("7,565"));
        assert!(html.contains("/books/spot"));
        assert!(html.contains("recent-books"));
    }

    #[test]
    fn book_page_escapes_and_links() {
        let html = book(Some(&example_book("x", "A & B")), &[]);
        assert!(html.contains("A &amp; B"));
        assert!(html.contains("/publishers/press"));
        assert!(html.contains("book-save-shelf"));
    }

    #[test]
    fn related_pool_is_script_safe_capped_and_rendered_four_wide() {
        let mut related = Vec::new();
        for index in 0..10 {
            related.push(example_book(
                &format!("r{index}"),
                &format!("Title </script><script>alert({index})</script>"),
            ));
        }
        let html = book(Some(&example_book("x", "X")), &related);
        assert!(!html.contains("</script><script>"));
        assert!(html.contains("<\\/script>"));
        assert_eq!(html.matches("\"slug\":").count(), 8);
        assert_eq!(html.matches("class=\"sb-book\"").count(), 4);
    }

    #[test]
    fn related_pool_is_omitted_when_there_are_not_enough_candidates() {
        let related = vec![
            example_book("r1", "One"),
            example_book("r2", "Two"),
            example_book("r3", "Three"),
        ];
        let html = book(Some(&example_book("x", "X")), &related);
        assert!(!html.contains("data-related-pool"));
        assert_eq!(html.matches("class=\"sb-book\"").count(), 3);
    }
}
