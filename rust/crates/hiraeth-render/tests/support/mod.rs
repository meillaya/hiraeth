//! Shared view-model builders for the renderer integration tests.
//!
//! Only the public crate API is used: the tests exercise the same boundary the
//! server calls, not private helpers.

#![allow(dead_code)]

use hiraeth_render::layout::SiteCounts;
use hiraeth_render::model::{
    Book, ContributorSummary, Cover, Format, PageLinks, Praise, PublisherSummary, ReviewLink,
    SeriesSummary,
};

pub const XSS: &str = "<script>alert('hiraeth')</script>";
pub const XSS_ESCAPED: &str = "&lt;script&gt;alert(&#39;hiraeth&#39;)&lt;/script&gt;";
pub const ATTR_BREAK: &str = "\" onmouseover=\"alert('attr')\"";

pub fn clean_cover() -> Cover {
    Cover {
        src: "/covers/cache/example-400.jpg".to_string(),
        jpg_srcset: Some("/covers/cache/example-400.jpg 400w".to_string()),
        webp_srcset: Some("/covers/cache/example-400.webp 400w".to_string()),
        sizes: "(max-width: 760px) 45vw, 320px".to_string(),
        jpg_candidates: vec![(400, "/covers/cache/example-400.jpg".to_string())],
    }
}

pub fn clean_book(slug: &str, title: &str) -> Book {
    Book {
        work_id: format!("work-{slug}"),
        slug: slug.to_string(),
        title: title.to_string(),
        publisher: Some("Example Press".to_string()),
        publisher_slug: Some("example-press".to_string()),
        author_line: Some("Ada Lovelace".to_string()),
        year: Some("2024".to_string()),
        published_on: Some("2024-05-01".to_string()),
        isbn: Some("9780000000000".to_string()),
        identifiers: vec!["9780000000000".to_string()],
        subjects: vec!["Fiction".to_string()],
        series_titles: vec!["Example Series".to_string()],
        series_slug: Some("example-series".to_string()),
        authors: vec!["Ada Lovelace".to_string()],
        formats: vec![Format {
            edition_slug: format!("{slug}-paperback"),
            format: Some("paperback".to_string()),
            format_label: Some("Paperback".to_string()),
            published_on: Some("2024-05-01".to_string()),
            identifiers: vec!["9780000000000".to_string()],
            ..Format::default()
        }],
        ..Book::default()
    }
}

pub fn with_cover(mut book: Book) -> Book {
    book.cover = Some(clean_cover());
    book
}

/// A book whose every string field carries the same hostile payload.
pub fn hostile_book() -> Book {
    let hostile = XSS.to_string();
    Book {
        work_id: format!("{hostile}-work"),
        slug: format!("{hostile}-slug"),
        title: format!("{hostile}-title"),
        subtitle: Some(format!("{hostile}-subtitle")),
        publisher: Some(format!("{hostile}-publisher")),
        publisher_slug: Some(format!("{hostile}-publisher-slug")),
        author_line: Some(format!("{hostile}-author-line")),
        description: Some(format!("{hostile}-description")),
        original_title: Some(format!("{hostile}-original-title")),
        original_language_code: Some(format!("{hostile}-language")),
        published_on: Some(format!("{hostile}-published")),
        year: Some(format!("{hostile}-year")),
        isbn: Some(format!("{hostile}-isbn")),
        storefront_url: Some(format!("{hostile}-storefront")),
        subjects: vec![format!("{hostile}-subject")],
        praise: vec![Praise {
            quote: Some(format!("{hostile}-praise")),
            source: Some(format!("{hostile}-praise-source")),
        }],
        review_links: vec![ReviewLink {
            source: Some(format!("{hostile}-review")),
            source_uri: Some(format!("{hostile}-review-uri")),
            excerpt: Some(format!("{hostile}-review-excerpt")),
        }],
        series_titles: vec![format!("{hostile}-series")],
        series_slug: Some(format!("{hostile}-series-slug")),
        identifiers: vec![format!("{hostile}-identifier")],
        formats: vec![Format {
            edition_slug: format!("{hostile}-edition"),
            format: Some(format!("{hostile}-format")),
            format_label: Some(format!("{hostile}-format-label")),
            published_on: Some(format!("{hostile}-format-published")),
            language_code: Some(format!("{hostile}-format-language")),
            page_count: Some(320),
            height_mm: Some(198),
            width_mm: Some(129),
            depth_mm: Some(25),
            identifiers: vec![format!("{hostile}-format-identifier")],
        }],
        authors: vec![format!("{hostile}-author")],
        translators: vec![format!("{hostile}-translator")],
        cover: Some(Cover {
            src: format!("/covers/cache/{hostile}.jpg"),
            jpg_srcset: Some(format!("/covers/cache/{hostile}.jpg 400w")),
            webp_srcset: Some(format!("/covers/cache/{hostile}.webp 400w")),
            sizes: "(max-width: 760px) 45vw, 320px".to_string(),
            jpg_candidates: vec![(400, format!("/covers/cache/{hostile}.jpg"))],
        }),
    }
}

pub fn hostile_publisher() -> PublisherSummary {
    PublisherSummary {
        slug: format!("{XSS}-publisher"),
        name: format!("{XSS}-publisher-name"),
        description: Some(format!("{XSS}-publisher-description")),
        editions_count: 3,
        sample: Some(hostile_book()),
    }
}

pub fn hostile_series() -> SeriesSummary {
    SeriesSummary {
        slug: format!("{XSS}-series"),
        title: format!("{XSS}-series-title"),
        publisher: Some(format!("{XSS}-series-publisher")),
        publisher_slug: Some(format!("{XSS}-series-publisher-slug")),
        editions_count: 30,
        editions: vec![hostile_book()],
    }
}

pub fn hostile_contributor() -> ContributorSummary {
    ContributorSummary {
        slug: format!("{XSS}-contributor"),
        name: format!("{XSS}-contributor-name"),
        books_count: 5,
        roles: vec![format!("{XSS}-role")],
        books: vec![hostile_book()],
    }
}

pub fn links(page: u32, total_pages: u32, total_count: i64) -> PageLinks {
    PageLinks {
        page,
        total_pages,
        total_count,
        page_size: 24,
    }
}

pub fn counts() -> SiteCounts {
    SiteCounts {
        books: 7565,
        presses: 19,
        collections: 8,
    }
}

/// Assert a rendered fragment never contains the raw payload or an attribute
/// break that would turn injected data into markup.
pub fn assert_not_injected(html: &str, context: &str) {
    assert!(
        !html.contains(XSS),
        "{context} leaked the raw <script> payload"
    );
    assert!(
        !html.contains("<script>alert"),
        "{context} leaked an executable script tag"
    );
    assert!(
        !html.contains(" onmouseover=\"alert"),
        "{context} leaked an unescaped attribute break"
    );
    assert!(
        !html.contains(ATTR_BREAK),
        "{context} leaked an attribute-break payload"
    );
}
