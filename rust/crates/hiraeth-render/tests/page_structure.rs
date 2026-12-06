//! Structural contracts for the publisher, series, and contributor pages.
//!
//! These pin the stable ids/classes/links the browser and the parity harness
//! rely on, plus the empty and plural forms.

mod support;

use hiraeth_render::model::{ContributorSummary, PublisherSummary, SeriesSummary};
use hiraeth_render::pages::{
    PublisherPage, contributor, contributors, publisher, publishers, series_index, series_show,
};
use support::{clean_book, with_cover};

fn publisher_summary(slug: &str, name: &str) -> PublisherSummary {
    PublisherSummary {
        slug: slug.to_string(),
        name: name.to_string(),
        description: Some(format!("{name} publishes translated fiction.")),
        editions_count: 794,
        sample: Some(with_cover(clean_book("sample-book", "Sample Book"))),
    }
}

fn series_summary(slug: &str, title: &str, count: i64) -> SeriesSummary {
    SeriesSummary {
        slug: slug.to_string(),
        title: title.to_string(),
        publisher: Some("Dalkey Archive".to_string()),
        publisher_slug: Some("dalkey-archive".to_string()),
        editions_count: count,
        editions: vec![
            clean_book("series-one", "Series One"),
            clean_book("series-two", "Series Two"),
        ],
    }
}

fn contributor_summary(slug: &str, name: &str) -> ContributorSummary {
    ContributorSummary {
        slug: slug.to_string(),
        name: name.to_string(),
        books_count: 5,
        roles: vec!["author".to_string(), "translator".to_string()],
        books: vec![clean_book("contributed-one", "Contributed One")],
    }
}

#[test]
fn publisher_page_has_masthead_ledger_editions_and_press_nav() {
    let current = publisher_summary("dalkey-archive", "Dalkey Archive");
    let previous = publisher_summary("and-other-stories", "And Other Stories");
    let following = publisher_summary("deep-vellum", "Deep Vellum");
    let series = series_summary("dalkey-archive-essentials", "Dalkey Archive Essentials", 42);
    let books = [
        clean_book("dalkey-archive-the-middle-bone", "The Middle Bone"),
        clean_book("dalkey-archive-serpent", "Serpent"),
    ];

    let html = publisher(&PublisherPage {
        publisher: &current,
        books: &books,
        series: std::slice::from_ref(&series),
        formats: 3,
        publishers: &[previous, current.clone(), following],
        index: Some(1),
    });

    assert!(html.contains(r#"id="publisher-detail-shell""#));
    assert!(html.contains(r#"id="publisher-masthead""#));
    assert!(html.contains(r#"id="publisher-title">Dalkey Archive"#));
    assert!(html.contains("794</strong> books"));
    assert!(html.contains("1</strong> collection"));
    assert!(html.contains("3</strong> formats"));
    assert!(html.contains(r#"href="/browse?publisher=dalkey-archive""#));
    assert!(html.contains(r#"id="publisher-editions-stream""#));
    assert!(html.contains(r#"id="publisher-edition-dalkey-archive-the-middle-bone""#));
    assert!(html.contains("All 794 books from this press"));
    assert!(html.contains(r#"href="/publishers/and-other-stories""#));
    assert!(html.contains(r#"href="/publishers/deep-vellum""#));
    assert!(html.contains("id=\"public-cover-sample-book\""));
}

#[test]
fn publisher_page_renders_an_empty_state_without_editions() {
    let mut empty = publisher_summary("empty-press", "Empty Press");
    empty.editions_count = 0;
    empty.sample = None;

    let html = publisher(&PublisherPage {
        publisher: &empty,
        books: &[],
        series: &[],
        formats: 0,
        publishers: std::slice::from_ref(&empty),
        index: Some(0),
    });

    assert!(html.contains(r#"id="publisher-no-editions""#));
    assert!(!html.contains(r#"id="publisher-editions-stream""#));
    assert!(html.contains(r#"class="sb-pressmark">E"#));
    assert!(html.contains("0</strong> books"));
    assert!(html.contains("0</strong> collections"));
    assert!(!html.contains("All 0 books from this press"));
}

#[test]
fn publisher_index_lists_every_press() {
    let html = publishers(&[
        publisher_summary("dalkey-archive", "Dalkey Archive"),
        publisher_summary("deep-vellum", "Deep Vellum"),
    ]);

    assert!(html.contains(r#"id="publishers-shell""#));
    assert!(html.contains("2 imprints"));
    assert_eq!(html.matches(r#"class="sb-presscard""#).count(), 2);
    assert!(html.contains(r#"id="publisher-dalkey-archive""#));
    assert!(html.contains(r#"href="/publishers/deep-vellum""#));
}

#[test]
fn series_index_groups_collections_by_publisher_and_numbers_rows() {
    let mut beta = series_summary("beta-series", "Beta Series", 7);
    beta.publisher = Some("Beta Press".to_string());
    beta.publisher_slug = Some("beta-press".to_string());
    let mut alpha = series_summary("alpha-series", "Alpha Series", 3);
    alpha.publisher = Some("Alpha Press".to_string());
    alpha.publisher_slug = Some("alpha-press".to_string());
    let mut alpha_two = series_summary("alpha-two", "Alpha Two", 2);
    alpha_two.publisher = Some("Alpha Press".to_string());
    alpha_two.publisher_slug = Some("alpha-press".to_string());
    let mut independent = series_summary("independent", "Independent", 1);
    independent.publisher = None;
    independent.publisher_slug = None;

    let html = series_index(&[beta, alpha, alpha_two, independent]);

    assert!(html.contains(r#"id="series-shell""#));
    assert!(html.contains(r#"id="series-rows""#));
    assert!(html.contains(r#"href="/series/alpha-series""#));
    assert!(html.contains(r#"href="/series/beta-series""#));
    assert!(html.contains(r#"href="/publishers/alpha-press""#));
    assert!(html.contains(">01<"));
    assert!(html.contains(">02<"));
    assert!(html.contains("Independent press"));

    let alpha_at = html.find("Alpha Press").expect("alpha grouping");
    let beta_at = html.find("Beta Press").expect("beta grouping");
    assert!(alpha_at < beta_at, "publisher groups must be sorted");

    let empty = series_index(&[]);
    assert!(empty.contains(r#"id="series-empty""#));
}

#[test]
fn series_page_links_its_publisher_and_lists_editions() {
    let series = series_summary("dalkey-archive-essentials", "Dalkey Archive Essentials", 30);
    let html = series_show(
        Some(&series),
        &[clean_book("the-middle-bone", "The Middle Bone")],
    );

    assert!(html.contains(r#"id="series-detail-shell""#));
    assert!(html.contains(r#"id="series-title">Dalkey Archive Essentials"#));
    assert!(html.contains("30</strong> books"));
    assert!(html.contains(r#"href="/publishers/dalkey-archive""#));
    assert!(html.contains(r#"id="series-editions-stream""#));
    assert!(html.contains(r#"id="series-detail-edition-the-middle-bone""#));
    assert!(html.contains(r#"href="/browse?series=dalkey-archive-essentials""#));
    assert!(html.contains("All 30 books in this collection"));

    let mut unattached = series_summary("unattached", "Unattached", 2);
    unattached.publisher = None;
    unattached.publisher_slug = None;
    let html = series_show(Some(&unattached), &[]);
    assert!(!html.contains(r#"href="/publishers/"#));

    let missing = series_show(None, &[]);
    assert!(missing.contains(r#"id="series-not-found""#));
}

#[test]
fn contributors_page_switches_titles_and_marks_the_active_role() {
    let contributors_list = [
        contributor_summary("ada-lovelace", "Ada Lovelace"),
        contributor_summary("rhett-mcneil", "Rhett McNeil"),
    ];

    let all = contributors(&contributors_list, None);
    assert!(all.contains(r#"id="contributors-shell""#));
    assert!(all.contains("<h1>Contributors</h1>"));
    assert!(all.contains(r#"id="contributors-grid""#));
    assert_eq!(all.matches(r#"class="sb-pressitem""#).count(), 2);
    assert!(all.contains(r#"id="contributor-ada-lovelace""#));
    assert!(all.contains(">05<"));
    assert!(all.contains("author, translator"));

    let authors = contributors(&contributors_list, Some("author"));
    assert!(authors.contains("<h1>Authors</h1>"));
    assert!(authors.contains(
        r#"<a href="/contributors?role=author" class="sb-tool sb-role-link is-current">Authors</a>"#
    ));
    assert!(!authors.contains(
        r#"href="/contributors?role=translator" class="sb-tool sb-role-link is-current""#
    ));

    let translators = contributors(&contributors_list, Some("translator"));
    assert!(translators.contains("<h1>Translators</h1>"));
    assert!(translators.contains("sb-role-link is-current\">Translators"));
}

#[test]
fn contributor_page_has_identity_ledger_and_book_stream() {
    let contributor_data = contributor_summary("ada-lovelace", "Ada Lovelace");
    let html = contributor(Some(&contributor_data));

    assert!(html.contains(r#"id="contributor-detail-shell""#));
    assert!(html.contains(r#"id="contributor-title">Ada Lovelace"#));
    assert!(html.contains(r#"id="contributor-roles"#));
    assert!(html.contains("author, translator"));
    assert!(html.contains("5</strong> books"));
    assert!(html.contains("2</strong> roles"));
    assert!(html.contains(r#"id="contributor-books-stream""#));
    assert!(html.contains(r#"id="contributor-book-contributed-one""#));
    assert!(html.contains(r#"class="sb-pressmark">A"#));

    let missing = contributor(None);
    assert!(missing.contains(r#"id="contributor-not-found""#));
}
