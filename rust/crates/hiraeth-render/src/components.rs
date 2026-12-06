//! Reusable catalogue components.

use crate::html::{count, escape, initial, number};
use crate::model::{
    Book, Cover, CoverVariant, PageLinks, PublisherSummary, SeriesSummary, local_cover,
};

pub fn cover(book: &Book, variant: CoverVariant) -> String {
    let Some(cover) = book.cover_for(variant) else {
        return fallback_cover(book);
    };
    cover_markup(book, &cover)
}

fn cover_markup(book: &Book, cover: &Cover) -> String {
    // Responsive `srcset` is reserved for the large hero/record artwork.
    // Cards, thumbnails, and result rows use one right-sized JPEG; emitting
    // three candidates for every related card would add several KB per page.
    let responsive = cover.sizes.contains("92vw") || cover.sizes.contains("90vw");
    let webp = if responsive {
        cover
            .webp_srcset
            .as_deref()
            .filter(|srcset| !srcset.is_empty())
            .map(|srcset| {
                format!(
                    r##"<source type="image/webp" srcset="{srcset}" sizes="{sizes}">"##,
                    srcset = escape(srcset),
                    sizes = escape(&cover.sizes)
                )
            })
            .unwrap_or_default()
    } else {
        String::new()
    };
    let jpg = if responsive {
        cover
            .jpg_srcset
            .as_deref()
            .filter(|srcset| !srcset.is_empty())
            .map(|srcset| {
                format!(
                    r##"srcset="{srcset}" sizes="{sizes}" "##,
                    srcset = escape(srcset),
                    sizes = escape(&cover.sizes)
                )
            })
            .unwrap_or_default()
    } else {
        String::new()
    };
    format!(
        r##"<figure id="public-cover-{slug}" class="sb-cover-figure">
  <picture>
    {webp}
    <img src="{src}" {jpg}alt="Cover for {title}" loading="{loading}" decoding="async" fetchpriority="{priority}" width="400" height="600" class="sb-cover-image">
  </picture>
</figure>"##,
        slug = escape(&book.slug),
        webp = webp,
        src = escape(&cover.src),
        jpg = jpg,
        title = escape(&book.title),
        loading = if matches!(
            cover.sizes.as_str(),
            "(max-width: 760px) 92vw, 560px" | "(max-width: 760px) 90vw, 420px"
        ) {
            "eager"
        } else {
            "lazy"
        },
        priority = if cover.sizes.starts_with("(max-width: 760px) 92vw") {
            "high"
        } else {
            "auto"
        },
    )
}

fn fallback_cover(book: &Book) -> String {
    format!(
        r##"<div id="missing-cover-{slug}" class="sb-fallback">
  <span class="sb-fallback__press">{press}</span>
  <span class="sb-fallback__title">{title}</span>
  {author}
  <span class="visually-hidden">Typographic cover fallback; no cover asset is available.</span>
</div>"##,
        slug = escape(&book.slug),
        press = escape(book.publisher.as_deref().unwrap_or("Publisher unknown")),
        title = escape(&book.title),
        author = book
            .author_line
            .as_deref()
            .map(|author| format!(
                r##"<span class="sb-fallback__author">{}</span>"##,
                escape(author)
            ))
            .unwrap_or_default(),
    )
}

pub fn book_card(book: &Book, id_prefix: &str) -> String {
    book_card_with_id(book, &format!("{id_prefix}-{}", book.slug))
}

pub fn book_card_by_work(book: &Book, id_prefix: &str) -> String {
    book_card_with_id(book, &format!("{id_prefix}-{}", book.work_id))
}

fn book_card_with_id(book: &Book, id: &str) -> String {
    format!(
        r##"<article id="{id}" class="sb-card">
  <a class="sb-card__well" href="/books/{slug}">{cover}</a>
  <div class="sb-card__meta">
    <h4 class="sb-card__title"><a href="/books/{slug}">{title}</a></h4>
    {author}
    <span class="visually-hidden">{byline}{translated}{description}{formats}{editions}</span>
  </div>
  <div class="sb-card__foot">
    <span>{publisher}</span>
    <span>{year}</span>
  </div>
</article>"##,
        id = escape(id),
        slug = escape(&book.slug),
        cover = cover(book, CoverVariant::Card),
        title = escape(&book.title),
        author = book
            .author_line
            .as_deref()
            .map(|author| format!(
                r##"<span class="sb-card__author">{}</span>"##,
                escape(author)
            ))
            .unwrap_or_default(),
        description = book
            .description_excerpt(180)
            .map(|text| format!("<span>{}</span>", escape(&text)))
            .unwrap_or_default(),
        formats = book
            .format_summary()
            .map(|formats| format!("<span>{}</span>", escape(&formats)))
            .unwrap_or_default(),
        byline = book
            .author_line
            .as_deref()
            .map(|author| format!("<span>by {}</span>", escape(author)))
            .unwrap_or_default(),
        translated = crate::text::role_names(book.translators.clone())
            .map(|translators| format!("<span>translated by {}</span>", escape(&translators)))
            .unwrap_or_default(),
        editions = book
            .formats
            .iter()
            .map(|format| {
                let label = format
                    .format
                    .clone()
                    .or_else(|| format.format_label.clone())
                    .unwrap_or_default();
                format!(
                    "<span>{} {}</span>",
                    escape(&label),
                    escape(&format.identifiers.join(", "))
                )
            })
            .collect::<String>(),
        publisher = escape(book.publisher.as_deref().unwrap_or("Unknown press")),
        year = escape(book.year_or_dash()),
    )
}

pub fn book_grid(books: &[Book], id_prefix: &str) -> String {
    books
        .iter()
        .map(|book| book_card(book, id_prefix))
        .collect::<String>()
}

pub fn book_grid_by_work(books: &[Book], id_prefix: &str) -> String {
    books
        .iter()
        .map(|book| book_card_by_work(book, id_prefix))
        .collect::<String>()
}

pub fn shelf_item(book: &Book) -> String {
    shelf_item_with_id(book, "")
}

pub fn shelf_item_with_id(book: &Book, id: &str) -> String {
    format!(
        r##"<a{id_attr} class="sb-book" href="/books/{slug}">
  <span class="sb-cover-well">{cover}</span>
  <span class="sb-book__meta">
    <span class="sb-book__title">{title}</span>
    {author}
  </span>
  <span class="sb-book__foot">
    <span>{publisher}</span>
    <span>{year}</span>
  </span>
</a>"##,
        id_attr = if id.is_empty() {
            String::new()
        } else {
            format!(r#" id="{}""#, escape(id))
        },
        slug = escape(&book.slug),
        cover = cover(book, CoverVariant::Card),
        title = escape(&book.title),
        author = book
            .author_line
            .as_deref()
            .map(|author| format!(
                r##"<span class="sb-book__author">{}</span>"##,
                escape(author)
            ))
            .unwrap_or_default(),
        publisher = escape(book.publisher.as_deref().unwrap_or("Unknown press")),
        year = escape(book.year.as_deref().unwrap_or("")),
    )
}

pub fn press_card(publisher: &PublisherSummary) -> String {
    let well = publisher
        .sample
        .as_ref()
        .filter(|sample| sample.cover.is_some())
        .map(|sample| cover(sample, CoverVariant::Thumb))
        .unwrap_or_else(|| {
            format!(
                r##"<span class="sb-pressmark">{}</span>"##,
                escape(&initial(&publisher.name))
            )
        });
    format!(
        r##"<a id="publisher-{slug}" class="sb-presscard" href="/publishers/{slug}">
  <span class="sb-presscard__well">{well}</span>
  <span class="sb-presscard__name">{name}</span>
  <span class="sb-presscard__count">{count} books</span>
</a>"##,
        slug = escape(&publisher.slug),
        well = well,
        name = escape(&publisher.name),
        count = escape(&count(publisher.editions_count)),
    )
}

pub fn press_nav(publishers: &[PublisherSummary], index: Option<usize>) -> String {
    let Some(index) = index else {
        return String::new();
    };
    let previous = index.checked_sub(1).and_then(|value| publishers.get(value));
    let following = publishers.get(index + 1);
    if previous.is_none() && following.is_none() {
        return String::new();
    }
    format!(
        r##"<nav class="sb-pressnav" aria-label="Presses">
  {previous}
  {following}
</nav>"##,
        previous = previous
            .map(|publisher| format!(
                r##"<a href="/publishers/{slug}"><span>← Previous press</span><b>{name}</b></a>"##,
                slug = escape(&publisher.slug),
                name = escape(&publisher.name)
            ))
            .unwrap_or_default(),
        following = following
            .map(|publisher| format!(
                r##"<a href="/publishers/{slug}" class="sb-pressnav__next"><span>Next press →</span><b>{name}</b></a>"##,
                slug = escape(&publisher.slug),
                name = escape(&publisher.name)
            ))
            .unwrap_or_default(),
    )
}

pub fn series_row(series: &SeriesSummary, index: usize) -> String {
    format!(
        r##"<a href="/series/{slug}">
  <span class="sb-collection__no">{number}</span>
  <span class="sb-collection__title">{title}</span>
  <span class="sb-collection__count">{count} books</span>
  <span class="sb-collection__arrow">→</span>
</a>"##,
        slug = escape(&series.slug),
        number = escape(&number(index)),
        title = escape(&series.title),
        count = escape(&count(series.editions_count)),
    )
}

pub fn pagination(links: PageLinks, base_path: &str, filters: &[(&str, String)]) -> String {
    if links.total_pages <= 1 {
        return String::new();
    }
    let page_url = |page: u32| {
        let mut pairs = filters
            .iter()
            .filter(|(_, value)| !value.is_empty())
            .map(|(key, value)| (*key, value.clone()))
            .collect::<Vec<_>>();
        if page > 1 {
            pairs.push(("page", page.to_string()));
        }
        let query = pairs
            .into_iter()
            .map(|(key, value)| format!("{}={}", key, encode_component(&value)))
            .collect::<Vec<_>>()
            .join("&");
        if query.is_empty() {
            base_path.to_string()
        } else {
            format!("{base_path}?{query}")
        }
    };
    let pages = page_numbers(links.page, links.total_pages);
    let page_links = pages
        .into_iter()
        .map(|page| {
            format!(
                r##"<a href="{url}" class="sb-pager__page{current}" aria-current="{current_attr}">{page}</a>"##,
                url = escape(&page_url(page)),
                current = if page == links.page { " is-current" } else { "" },
                current_attr = if page == links.page { "page" } else { "" },
                page = page,
            )
        })
        .collect::<String>();
    format!(
        r##"<nav id="catalog-pagination" class="sb-pager" aria-label="Catalogue pages">
  {previous}
  <div class="sb-pager__pages">
    <span id="catalog-page-count" class="visually-hidden">Page {page} of {total}</span>
    {page_links}
  </div>
  {next}
</nav>"##,
        previous = if links.page > 1 {
            format!(
                r##"<a href="{url}" class="sb-pager__step" id="catalog-prev-page">← Previous</a>"##,
                url = escape(&page_url(links.page - 1))
            )
        } else {
            r##"<span class="sb-pager__step" aria-disabled="true">← Previous</span>"##.to_string()
        },
        next = if links.page < links.total_pages {
            format!(
                r##"<a href="{url}" class="sb-pager__step sb-pager__step--next" id="catalog-next-page">Next →</a>"##,
                url = escape(&page_url(links.page + 1))
            )
        } else {
            r##"<span class="sb-pager__step sb-pager__step--next" aria-disabled="true">Next →</span>"##
                .to_string()
        },
        page = links.page,
        total = links.total_pages,
        page_links = page_links,
    )
}

pub fn result_range(links: PageLinks) -> String {
    if links.total_count == 0 {
        return "0 of 0".to_string();
    }
    let from = (links.page.saturating_sub(1)) * links.page_size + 1;
    let to = (u64::from(links.page) * u64::from(links.page_size)).min(links.total_count as u64);
    format!(
        "{}–{} of {}",
        count(i64::from(from)),
        count(to as i64),
        count(links.total_count)
    )
}

pub fn hero_title_class(title: &str) -> &'static str {
    let length = title.chars().count();
    if length > 72 {
        "sb-hero__title--xlong"
    } else if length > 42 {
        "sb-hero__title--long"
    } else if length > 20 {
        "sb-hero__title--medium"
    } else {
        ""
    }
}

pub fn record_title_class(title: &str) -> &'static str {
    let length = title.chars().count();
    if length > 72 {
        "sb-record__title--xlong"
    } else if length > 42 {
        "sb-record__title--long"
    } else if length > 24 {
        "sb-record__title--medium"
    } else {
        ""
    }
}

pub fn cover_url(value: &str) -> Option<String> {
    local_cover(Some(value))
}

fn page_numbers(current: u32, total: u32) -> Vec<u32> {
    if total <= 7 {
        return (1..=total).collect();
    }
    let first = current.saturating_sub(2).max(1);
    let last = (first + 4).min(total);
    (first..=last).collect()
}

fn encode_component(value: &str) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn book() -> Book {
        Book::from_value(&json!({
            "id": "1",
            "slug": "example",
            "title": "Example & Co",
            "publisher": "Press",
            "year": 2024,
            "authors": [{"name": "Ada"}],
            "formats": [],
            "identifiers": [],
            "subjects": [],
            "series_titles": [],
            "praise": [],
            "review_links": []
        }))
    }

    #[test]
    fn card_escapes_fields() {
        let html = book_card(&book(), "book");
        assert!(html.contains("Example &amp; Co"));
        assert!(html.contains("id=\"book-example\""));
        assert!(html.contains("href=\"/books/example\""));
    }

    #[test]
    fn fallback_cover_is_used_when_no_local_asset_exists() {
        let html = cover(&book(), CoverVariant::Card);
        assert!(html.contains("missing-cover-example"));
        assert!(!html.contains("<img"));
    }

    fn covered_book() -> Book {
        Book::from_value(&json!({
            "id": "1",
            "slug": "example",
            "title": "Example",
            "cover": {
                "public_url": "/covers/cache/x.jpg",
                "responsive_variants": [
                    {"url": "/covers/cache/x-200w.jpg", "format": "jpg", "width": 200},
                    {"url": "/covers/cache/x-400w.jpg", "format": "jpg", "width": 400},
                    {"url": "/covers/cache/x-800w.jpg", "format": "jpg", "width": 800}
                ]
            }
        }))
    }

    #[test]
    fn cards_use_one_right_sized_jpeg_and_keep_srcset_for_record_art() {
        let card = cover(&covered_book(), CoverVariant::Card);
        assert!(card.contains("/covers/cache/x-400w.jpg"));
        assert!(!card.contains("srcset="));
        let record = cover(&covered_book(), CoverVariant::Record);
        assert!(record.contains("srcset="));
        assert!(record.contains("/covers/cache/x-800w.jpg"));
    }

    #[test]
    fn pagination_encodes_filters() {
        let html = pagination(
            PageLinks {
                page: 1,
                total_pages: 3,
                total_count: 50,
                page_size: 24,
            },
            "/browse",
            &[("q", "a b".to_string())],
        );
        assert!(html.contains("/browse?q=a%20b&amp;page=2"));
    }
}
