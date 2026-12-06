//! HTML escaping at every public interpolation boundary.
//!
//! The renderer escapes exactly once at the boundary. These tests feed a
//! hostile payload through every string field of every public view model and
//! assert the payload never becomes markup.

mod support;

use hiraeth_render::components::{
    book_card, cover, pagination, press_card, press_nav, series_row, shelf_item, shelf_item_with_id,
};
use hiraeth_render::html::{attr, esc, escape};
use hiraeth_render::layout::{Doc, admin_page, not_found_body, page};
use hiraeth_render::model::CoverVariant;
use hiraeth_render::pages::{
    BrowseFilters, PublisherPage, book, browse, contributor, contributors, home, publisher,
    publishers, search, series_index, series_show, shelf,
};
use hiraeth_render::text;
use serde_json::json;
use support::{
    ATTR_BREAK, XSS, XSS_ESCAPED, assert_not_injected, counts, hostile_book, hostile_contributor,
    hostile_publisher, hostile_series, links,
};

#[test]
fn escape_covers_every_html_special_character() {
    assert_eq!(escape("&<>\"'"), "&amp;&lt;&gt;&quot;&#39;");
    assert_eq!(
        attr("<a href=\"x\">T&C's</a>"),
        "&lt;a href=&quot;x&quot;&gt;T&amp;C&#39;s&lt;/a&gt;"
    );
    assert_eq!(esc(None), "");
    assert_eq!(esc(Some("a & b")), "a &amp; b");
}

#[test]
fn every_interpolation_boundary_escapes_the_payload() {
    let hostile = hostile_book();
    let clean = support::clean_book("clean", "Clean");
    let filters = BrowseFilters {
        q: XSS.to_string(),
        publisher: XSS.to_string(),
        role: XSS.to_string(),
        contributor: XSS.to_string(),
        format: XSS.to_string(),
        language: XSS.to_string(),
        subject: XSS.to_string(),
        series: XSS.to_string(),
        year: XSS.to_string(),
        sort: XSS.to_string(),
        view: "index".to_string(),
    };

    let cases: Vec<(&str, String)> = vec![
        (
            "home spotlight",
            home(
                Some(&hostile),
                false,
                &[hostile_book()],
                &[hostile_publisher()],
                counts(),
            ),
        ),
        (
            "home recent tray",
            home(None, true, &[hostile_book()], &[], counts()),
        ),
        (
            "browse covers",
            browse(
                &[hostile_book()],
                links(1, 3, 60),
                &filters,
                &[hostile_publisher()],
                &[hostile_series()],
            ),
        ),
        (
            "browse index",
            browse(
                &[hostile_book()],
                links(1, 1, 1),
                &BrowseFilters {
                    view: "index".to_string(),
                    ..filters.clone()
                },
                &[hostile_publisher()],
                &[hostile_series()],
            ),
        ),
        (
            "browse empty",
            browse(
                &[],
                links(1, 1, 0),
                &filters,
                &[hostile_publisher()],
                &[hostile_series()],
            ),
        ),
        ("search", search(XSS, &[hostile_book()], links(1, 2, 30))),
        ("search empty", search(XSS, &[], links(1, 1, 0))),
        (
            "shelf starters",
            shelf(&[hostile_book(), hostile_book()], 7565),
        ),
        (
            "publishers",
            publishers(&[hostile_publisher(), hostile_publisher()]),
        ),
        (
            "publisher detail",
            publisher(&PublisherPage {
                publisher: &hostile_publisher(),
                books: &[hostile_book()],
                series: &[hostile_series()],
                formats: 3,
                publishers: &[hostile_publisher(), hostile_publisher()],
                index: Some(0),
            }),
        ),
        (
            "series index",
            series_index(&[hostile_series(), hostile_series()]),
        ),
        (
            "series detail",
            series_show(Some(&hostile_series()), &[hostile_book()]),
        ),
        (
            "contributors",
            contributors(&[hostile_contributor()], Some("author")),
        ),
        (
            "contributor detail",
            contributor(Some(&hostile_contributor())),
        ),
        ("book detail", book(Some(&hostile), &[hostile_book()])),
        ("component card", book_card(&hostile, "hostile")),
        ("component shelf item", shelf_item(&hostile)),
        (
            "component shelf item with id",
            shelf_item_with_id(&hostile, &format!("recent-{XSS}")),
        ),
        ("component cover", cover(&hostile, CoverVariant::Record)),
        ("component press card", press_card(&hostile_publisher())),
        (
            "component press nav",
            press_nav(&[hostile_publisher(), hostile_publisher()], Some(0)),
        ),
        ("component series row", series_row(&hostile_series(), 1)),
        (
            "layout document",
            page(Doc::new(
                format!("{XSS}-title"),
                format!("{XSS}-description"),
                "",
            )),
        ),
        (
            "layout not found",
            not_found_body(&format!("{XSS}-title"), &format!("{XSS}-message")),
        ),
        ("layout admin", admin_page(&format!("{XSS}-title"), "")),
    ];

    for (label, html) in cases {
        assert_not_injected(&html, label);
        assert!(
            html.contains(XSS_ESCAPED),
            "{label} did not contain the escaped payload"
        );
    }

    // Pagination URL-encodes filter values before escaping, so the hostile
    // payload appears as %3C/%3E rather than as escaped HTML text.
    let pagination_html = pagination(links(1, 2, 30), "/browse", &[("q", XSS.to_string())]);
    assert_not_injected(&pagination_html, "component pagination");
    assert!(pagination_html.contains("%3Cscript%3E"));
    assert!(!pagination_html.contains("<script>"));

    // Clean content still renders normally, so the escaping test is not hiding
    // a page that emits nothing at all.
    let clean_html = book(Some(&clean), &[]);
    assert!(clean_html.contains("Clean"));
    assert!(!clean_html.contains(XSS_ESCAPED));
}

#[test]
fn attribute_break_payloads_are_escaped_not_interpreted() {
    let mut model = hostile_book();
    model.title = format!("Title{ATTR_BREAK}");
    model.slug = format!("slug{ATTR_BREAK}");
    model.cover = Some(hiraeth_render::model::Cover {
        src: format!("/covers/cache/{ATTR_BREAK}.jpg"),
        jpg_srcset: Some(format!("/covers/cache/{ATTR_BREAK}.jpg 400w")),
        webp_srcset: Some(format!("/covers/cache/{ATTR_BREAK}.webp 400w")),
        sizes: "(max-width: 760px) 45vw, 320px".to_string(),
        jpg_candidates: vec![(400, format!("/covers/cache/{ATTR_BREAK}.jpg"))],
    });

    let html = book(Some(&model), &[]);
    assert!(!html.contains(" onmouseover=\"alert"));
    assert!(!html.contains("onmouseover=alert"));
    assert!(html.contains("&quot; onmouseover=&quot;alert(&#39;attr&#39;)&quot;"));
}

#[test]
fn sourced_prose_is_sanitized_before_it_is_escaped() {
    let decoded = text::plain(Some("<p>[embed]<script>alert(1)</script> &amp; tail</p>"));
    assert_eq!(decoded.as_deref(), Some("alert(1) & tail"));
    assert!(text::unknown_contributor("Unknown author"));
    assert_eq!(
        text::role_names(vec!["Ada".to_string(), "Unknown contributor".to_string()]).as_deref(),
        Some("Ada")
    );
}

#[test]
fn model_decoding_drops_remote_covers_and_keeps_escaping_at_render_time() {
    let book = hiraeth_render::model::Book::from_value(&json!({
        "id": "id-1",
        "slug": "decoded",
        "title": format!("{XSS}-decoded"),
        "publisher": format!("{XSS}-press"),
        "authors": [{"name": "Ada"}],
        "description": "<p>Safe &amp; sound</p>",
        "cover": {"public_url": "https://example.com/remote.jpg"}
    }));
    assert!(book.cover.is_none());
    assert_eq!(book.description.as_deref(), Some("Safe & sound"));

    let html = book_pages(&book);
    assert_not_injected(&html, "decoded model");
}

fn book_pages(book: &hiraeth_render::model::Book) -> String {
    use hiraeth_render::pages;
    pages::book(Some(book), &[])
}
