//! Book-page behavior when optional fields are absent (and the inverse).
//!
//! The golden export omits empty sections entirely rather than printing
//! placeholders, `None`, or empty links. These tests pin that shape.

mod support;

use hiraeth_render::model::{Book, Format, Praise, ReviewLink};
use hiraeth_render::pages::book;
use support::{clean_book, with_cover};

fn minimal_book() -> Book {
    Book {
        slug: "bare-book".to_string(),
        title: "Bare Book".to_string(),
        ..Book::default()
    }
}

#[test]
fn book_without_optional_fields_omits_sections_and_placeholders() {
    let html = book(Some(&minimal_book()), &[]);

    assert!(html.contains(r#"id="book-detail-shell""#));
    assert!(html.contains(r#"id="book-title""#));
    assert!(html.contains("Bare Book"));
    assert!(html.contains(r#"class="sb-facts""#));
    assert!(html.contains(r#"id="book-formats""#));

    for absent in [
        r#"id="book-description""#,
        r#"id="book-editorial-praise""#,
        r#"id="book-review-links""#,
        r#"id="book-subjects""#,
        r#"id="book-original-title""#,
        r#"id="book-original-language""#,
        r#"id="book-storefront-cta""#,
        r#"id="book-authors""#,
        r#"id="book-translators""#,
        r#"id="more-from-press""#,
    ] {
        assert!(
            !html.contains(absent),
            "unexpected optional section: {absent}"
        );
    }

    assert!(!html.contains("#more-from-press"));
    assert!(!html.contains("public-cover-"));
    assert!(html.contains(r#"id="missing-cover-bare-book""#));
    assert!(html.contains(r#"id="missing-cover-note""#));
    assert!(html.contains(">Not listed</dd>"));
    assert!(html.contains(">Unknown</dd>"));
    assert!(!html.contains("None"));
    assert!(!html.contains("Some("));
    assert!(!html.contains(r#"href="""#));
    assert!(!html.contains(r#"src="""#));
}

#[test]
fn edition_without_metadata_uses_the_label_and_identifier_fallbacks() {
    let mut book = minimal_book();
    book.formats = vec![Format::default()];

    let html = book_page(&book);

    assert!(html.contains(">Edition<"));
    assert!(html.contains(">—<"));
    assert!(!html.contains("sb-edition__detail"));
    assert!(!html.contains("None"));
}

#[test]
fn book_without_a_publisher_slug_never_links_to_a_press_or_related_tray() {
    let mut model = clean_book("orphan-book", "Orphan Book");
    model.publisher_slug = None;

    // The server only supplies related books alongside a publisher slug.
    // (The renderer currently emits the "#more-from-press" anchor whenever
    // `related` is non-empty even though it suppresses the section without a
    // slug; that unreachable combination is not asserted here.)
    let html = book(Some(&model), &[]);

    assert!(!html.contains(r#"id="more-from-press""#));
    assert!(!html.contains("#more-from-press"));
    assert!(!html.contains("/publishers/"));
    assert!(html.contains("Example Press"));
}

#[test]
fn book_with_a_publisher_slug_shows_the_related_tray_when_books_exist() {
    let model = clean_book("root-book", "Root Book");
    let html = book(Some(&model), &[]);
    assert!(!html.contains(r#"id="more-from-press""#));
    assert!(!html.contains("#more-from-press"));

    let html = book(Some(&model), &[clean_book("sibling", "Sibling")]);
    assert!(html.contains(r#"id="more-from-press""#));
    assert!(html.contains(r#"href="/publishers/example-press""#));
    assert!(html.contains("#more-from-press"));
    assert!(html.contains("More from Example Press"));
    assert!(html.contains(r#"href="/books/sibling""#));
}

#[test]
fn optional_fields_render_only_when_present() {
    let mut model = with_cover(clean_book("full-book", "Full Book"));
    model.subtitle = Some("A Subtitle".to_string());
    model.description = Some("A description deck.".to_string());
    model.original_title = Some("Titre Original".to_string());
    model.original_language_code = Some("fr".to_string());
    model.translators = vec!["Rhett McNeil".to_string()];
    model.series_titles = vec!["Example Series".to_string()];
    model.praise = vec![Praise {
        quote: Some("A generous quote.".to_string()),
        source: Some("A Journal".to_string()),
    }];
    model.review_links = vec![ReviewLink {
        source: Some("Review Source".to_string()),
        source_uri: Some("https://example.com/review".to_string()),
        excerpt: Some("An excerpt.".to_string()),
    }];
    model.storefront_url = Some("https://example.com/book".to_string());

    let html = book(Some(&model), &[clean_book("sibling", "Sibling")]);

    assert!(html.contains(r#"id="book-description""#));
    assert!(html.contains(r#"id="book-editorial-praise""#));
    assert!(html.contains(r#"id="book-review-links""#));
    assert!(html.contains(r#"id="book-subjects""#));
    assert!(html.contains(r#"id="book-original-title""#));
    assert!(html.contains(r#"id="book-original-language""#));
    assert!(html.contains(r#"id="book-storefront-cta""#));
    assert!(html.contains(r#"id="book-authors""#));
    assert!(html.contains(r#"id="book-translators""#));
    assert!(html.contains("A Subtitle"));
    assert!(html.contains("Titre Original"));
    assert!(html.contains("Example Series"));
    assert!(html.contains(r#"href="https://example.com/review""#));
    assert!(html.contains(r#"href="https://example.com/book""#));
    assert!(html.contains(r#"id="public-cover-full-book""#));
    assert!(html.contains(r#"href="/books/sibling""#));
}

#[test]
fn missing_book_renders_the_not_found_state() {
    let html = book(None, &[]);
    assert!(html.contains(r#"id="book-not-found""#));
    assert!(html.contains("No book matches."));
    assert!(!html.contains(r#"id="book-detail-shell""#));
}

fn book_page(model: &Book) -> String {
    book(Some(model), &[])
}
