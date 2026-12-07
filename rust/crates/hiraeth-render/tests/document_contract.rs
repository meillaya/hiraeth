//! Full-document self-containment contract.
//!
//! Every public page must be usable without a Phoenix/LiveView runtime: no
//! external schemes, no CSRF token, no LiveSocket bootstrap. The renderer ships
//! relative asset URLs only, so the static export and the server share the same
//! document.

mod support;

use hiraeth_render::layout::{Doc, admin_page, not_found_body, ops_page, page};
use hiraeth_render::model::{ContributorSummary, PublisherSummary, SeriesSummary};
use hiraeth_render::pages::{
    BrowseFilters, PublisherPage, book, browse, contributor, contributors, home, publisher,
    publishers, search, series_index, series_show, shelf,
};
use support::{clean_book, counts, hostile_series, links, with_cover};

fn assert_self_contained(html: &str, context: &str) {
    for forbidden in [
        "http://",
        "https://",
        "//cdn",
        "phx-",
        "data-phx-",
        "liveSocket",
        "live_socket",
        "liveview",
    ] {
        assert!(
            !html.contains(forbidden),
            "{context} contains forbidden external/runtime marker {forbidden:?}"
        );
    }
    let lowered = html.to_lowercase();
    for forbidden in ["csrf", "livesocket", "phoenix"] {
        assert!(
            !lowered.contains(forbidden),
            "{context} contains forbidden runtime marker {forbidden:?}"
        );
    }
    assert!(
        !html.contains("src=\"//"),
        "{context} has a protocol-relative src"
    );
    assert!(
        !html.contains("href=\"//"),
        "{context} has a protocol-relative href"
    );
}

fn wrap(body: String) -> String {
    page(Doc::new(
        "Hiraeth catalogue",
        "Independent publishing catalogue",
        body,
    ))
}

#[test]
fn public_layout_is_self_contained() {
    let html = page(Doc::new(
        "Books & Reviews",
        "A <description> with & ampersands",
        "<p>body</p>",
    ));

    assert!(html.starts_with("<!DOCTYPE html>"));
    assert!(html.contains(r#"<html lang="en">"#));
    assert!(html.contains(r#"<main id="main">"#));
    assert!(html.contains("Books &amp; Reviews · Hiraeth"));
    assert!(html.contains("A &lt;description&gt; with &amp; ampersands"));
    let version = hiraeth_render::layout::asset_version();
    assert!(html.contains(&format!(r#"href="/assets/v/{version}/css/app.css""#)));
    assert!(html.contains(&format!(r#"src="/assets/v/{version}/js/hiraeth.js""#)));
    assert!(html.contains(r#"href="/images/logo/favicon.svg""#));
    assert!(html.ends_with("</html>\n"));
    assert_self_contained(&html, "public layout");
}

#[test]
fn noindex_and_title_fallback_are_explicit() {
    let html = page(Doc::new("", "", "").noindex());
    assert!(html.contains(r#"<meta name="robots" content="noindex">"#));
    assert!(html.contains("<title>Hiraeth</title>"));
}

#[test]
fn every_page_renders_as_a_self_contained_document() {
    let model = with_cover(clean_book("middle-bone", "The Middle Bone"));
    let clean_publisher = PublisherSummary {
        slug: "dalkey-archive".to_string(),
        name: "Dalkey Archive".to_string(),
        description: Some("Translated fiction.".to_string()),
        editions_count: 794,
        sample: Some(model.clone()),
    };
    let clean_series = SeriesSummary {
        slug: "dalkey-archive-essentials".to_string(),
        title: "Dalkey Archive Essentials".to_string(),
        publisher: Some("Dalkey Archive".to_string()),
        publisher_slug: Some("dalkey-archive".to_string()),
        editions_count: 42,
        editions: vec![model.clone()],
    };
    let clean_contributor = ContributorSummary {
        slug: "goncalo-m-tavares".to_string(),
        name: "Gonçalo M. Tavares".to_string(),
        books_count: 5,
        roles: vec!["author".to_string()],
        books: vec![model.clone()],
    };
    let filters = BrowseFilters::default();

    let bodies = vec![
        (
            "home",
            home(
                Some(&model),
                false,
                std::slice::from_ref(&model),
                std::slice::from_ref(&clean_publisher),
                counts(),
            ),
        ),
        (
            "browse",
            browse(
                std::slice::from_ref(&model),
                links(1, 2, 30),
                &filters,
                std::slice::from_ref(&clean_publisher),
                std::slice::from_ref(&clean_series),
            ),
        ),
        (
            "search",
            search("middle", std::slice::from_ref(&model), links(1, 2, 30)),
        ),
        ("shelf", shelf(std::slice::from_ref(&model), 7565)),
        (
            "publishers",
            publishers(std::slice::from_ref(&clean_publisher)),
        ),
        (
            "publisher detail",
            publisher(&PublisherPage {
                publisher: &clean_publisher,
                books: std::slice::from_ref(&model),
                series: std::slice::from_ref(&clean_series),
                formats: 1,
                publishers: std::slice::from_ref(&clean_publisher),
                index: Some(0),
            }),
        ),
        (
            "series index",
            series_index(std::slice::from_ref(&clean_series)),
        ),
        (
            "series detail",
            series_show(Some(&clean_series), std::slice::from_ref(&model)),
        ),
        (
            "contributors",
            contributors(std::slice::from_ref(&clean_contributor), Some("author")),
        ),
        ("contributor detail", contributor(Some(&clean_contributor))),
        (
            "book detail",
            book(Some(&model), std::slice::from_ref(&model)),
        ),
        (
            "not found",
            not_found_body("No book matches", "Choose another book"),
        ),
    ];

    for (label, body) in bodies {
        let document = wrap(body);
        assert_self_contained(&document, label);
        assert!(
            document.contains(r#"<main id="main">"#),
            "{label} lost the main landmark"
        );
    }
}

#[test]
fn operator_pages_are_also_runtime_free() {
    for (label, html) in [
        ("admin", admin_page("Candidates", "<p>review</p>")),
        ("ops", ops_page("<p>health</p>")),
    ] {
        assert_self_contained(&html, label);
        assert!(html.contains(r#"<main id="admin-main""#));
        assert!(html.contains("<title>"));
    }
}

#[test]
fn hostile_series_does_not_introduce_a_remote_reference() {
    // A quick sanity check that the self-containment assertion is meaningful
    // even with sourced-looking data: the renderer only emits local cover URLs.
    let series = hostile_series();
    let document = page(Doc::new(
        "Hostile series",
        "Collection",
        series_show(Some(&series), &[]),
    ));
    assert_self_contained(&document, "hostile series");
}
