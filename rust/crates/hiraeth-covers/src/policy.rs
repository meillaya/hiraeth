//! The single public-cover decision for a work.
//!
//! Hiraeth shows exactly one cover per work. The rule is deliberately pure and
//! works on projected editions so the browser, JSON API, and backfill jobs
//! cannot disagree: the newest displayable trade cover wins, where trade means
//! paperback, hardcover, or ebook. Print wins over ebook only when the
//! publication dates tie. A work without a trade cover falls back to its newest
//! displayable audiobook or unmodelled-format cover.
//!
//! "Displayable" fails closed. An asset must be visible, carry an HTTPS source
//! URL, have a local cache entry, and expose a same-origin `/covers/cache/...`
//! URL. Takedown, hidden, hot-linked, and uncached assets are hidden.

use std::cmp::Ordering;
use std::fmt;
use std::path::PathBuf;

use time::Date;
use url::Url;

/// Formats whose cover art is canonical for a work.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CoverFormat {
    Paperback,
    Hardcover,
    Ebook,
    Audiobook,
    /// A format the catalog does not model yet. It can only be a fallback.
    Other(String),
}

impl CoverFormat {
    /// Parses a catalog format string case-insensitively.
    ///
    /// Unknown values become [`CoverFormat::Other`] rather than failing the
    /// whole projection. They are never treated as print.
    #[must_use]
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "paperback" | "softcover" | "soft_cover" => Self::Paperback,
            "hardcover" | "hard_cover" | "hardback" => Self::Hardcover,
            "ebook" | "e-book" | "electronic" => Self::Ebook,
            "audiobook" | "audio_book" | "audio-book" | "audio" => Self::Audiobook,
            other => Self::Other(other.to_owned()),
        }
    }

    /// True only for the two print formats that may supply a canonical cover.
    #[must_use]
    pub fn is_print(&self) -> bool {
        matches!(self, Self::Paperback | Self::Hardcover)
    }

    /// True for formats treated as a trade cover: print or ebook.
    ///
    /// Ebooks participate so a newer digital reissue with new artwork replaces
    /// the older print cover. Audiobook and unmodelled formats remain fallback
    /// only.
    #[must_use]
    pub fn is_trade(&self) -> bool {
        self.is_print() || matches!(self, Self::Ebook)
    }

    /// Print formats sort above fallback formats.
    #[must_use]
    pub fn print_rank(&self) -> u8 {
        u8::from(self.is_print())
    }

    /// A stable tie-break inside a print/fallback group.
    ///
    /// Paperback precedes hardcover on the same publication date; ebook then
    /// audiobook precede unmodelled formats in the fallback group.
    #[must_use]
    pub fn format_rank(&self) -> u8 {
        match self {
            Self::Paperback => 0,
            Self::Hardcover => 1,
            Self::Ebook => 2,
            Self::Audiobook => 3,
            Self::Other(_) => 9,
        }
    }
}

impl fmt::Display for CoverFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Paperback => f.write_str("paperback"),
            Self::Hardcover => f.write_str("hardcover"),
            Self::Ebook => f.write_str("ebook"),
            Self::Audiobook => f.write_str("audiobook"),
            Self::Other(value) => f.write_str(value),
        }
    }
}

impl From<&str> for CoverFormat {
    fn from(value: &str) -> Self {
        Self::parse(value)
    }
}

/// The only takedown states that may reach the public read path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TakedownState {
    Visible,
    Hidden,
    Takedown,
}

impl TakedownState {
    /// Parses the stored state. Unknown values fail closed as hidden.
    #[must_use]
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "visible" => Self::Visible,
            "takedown" | "taken_down" | "taken-down" | "removed" | "blocked" => Self::Takedown,
            _ => Self::Hidden,
        }
    }

    /// True only for state `visible`.
    #[must_use]
    pub fn is_visible(self) -> bool {
        matches!(self, Self::Visible)
    }
}

impl From<&str> for TakedownState {
    fn from(value: &str) -> Self {
        Self::parse(value)
    }
}

/// One projected edition/asset pair considered by [`select_cover`].
///
/// This mirrors the fields the read path already has; it intentionally does not
/// touch the database or the filesystem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverCandidate {
    pub edition_id: String,
    pub format: CoverFormat,
    pub published_on: Option<Date>,
    pub takedown_state: TakedownState,
    pub cached_path: Option<PathBuf>,
    pub source_url: Option<String>,
    pub public_url: Option<String>,
}

impl CoverCandidate {
    /// Creates a visible candidate without a cache entry.
    #[must_use]
    pub fn new(edition_id: impl Into<String>, format: CoverFormat) -> Self {
        Self {
            edition_id: edition_id.into(),
            format,
            published_on: None,
            takedown_state: TakedownState::Visible,
            cached_path: None,
            source_url: None,
            public_url: None,
        }
    }

    #[must_use]
    pub fn with_published_on(mut self, published_on: Date) -> Self {
        self.published_on = Some(published_on);
        self
    }

    #[must_use]
    pub fn with_optional_published_on(mut self, published_on: Option<Date>) -> Self {
        self.published_on = published_on;
        self
    }

    #[must_use]
    pub fn with_takedown_state(mut self, takedown_state: TakedownState) -> Self {
        self.takedown_state = takedown_state;
        self
    }

    #[must_use]
    pub fn with_cached_path(mut self, cached_path: impl Into<PathBuf>) -> Self {
        self.cached_path = Some(cached_path.into());
        self
    }

    #[must_use]
    pub fn with_source_url(mut self, source_url: impl Into<String>) -> Self {
        self.source_url = Some(source_url.into());
        self
    }

    #[must_use]
    pub fn with_public_url(mut self, public_url: impl Into<String>) -> Self {
        self.public_url = Some(public_url.into());
        self
    }

    /// Attaches the cache evidence a displayable asset has after caching.
    #[must_use]
    pub fn with_cache_entry(
        mut self,
        source_url: impl Into<String>,
        cached_path: impl Into<PathBuf>,
        public_url: impl Into<String>,
    ) -> Self {
        self.source_url = Some(source_url.into());
        self.cached_path = Some(cached_path.into());
        self.public_url = Some(public_url.into());
        self
    }

    /// Returns why this candidate must not be displayed, or `None` if it may.
    #[must_use]
    pub fn rejection_reason(&self) -> Option<&'static str> {
        if !self.takedown_state.is_visible() {
            return Some("cover is hidden or under takedown");
        }

        let Some(source_url) = self.source_url.as_deref() else {
            return Some("cover source URL is missing");
        };
        if !is_https_source(source_url) {
            return Some("cover source URL must be HTTPS");
        }

        if self
            .cached_path
            .as_ref()
            .is_none_or(|path| path.as_os_str().is_empty())
        {
            return Some("cover cache file is missing");
        }

        let Some(public_url) = self.public_url.as_deref() else {
            return Some("cover public URL is missing");
        };
        if !is_local_cover_url(public_url) {
            return Some("cover public URL is not a local cache URL");
        }

        None
    }

    /// True when every public-display rule accepts this candidate.
    #[must_use]
    pub fn is_displayable(&self) -> bool {
        self.rejection_reason().is_none()
    }
}

/// The selected asset for one work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectedCover<'a> {
    pub work_id: &'a str,
    pub candidate: &'a CoverCandidate,
}

impl SelectedCover<'_> {
    #[must_use]
    pub fn edition_id(&self) -> &str {
        &self.candidate.edition_id
    }
}

/// Returns the one cover that represents `candidates`, or `None`.
///
/// Ties are deterministic: newest publication date, then paperback before
/// hardcover (ebook before audiobook in the fallback group), then edition id,
/// source URL, and public URL ascending. A missing publication date sorts
/// oldest.
#[must_use]
pub fn select_cover<'a>(
    work_id: &'a str,
    candidates: &'a [CoverCandidate],
) -> Option<SelectedCover<'a>> {
    let mut displayable: Vec<&CoverCandidate> = candidates
        .iter()
        .filter(|candidate| candidate.is_displayable())
        .collect();

    if displayable.is_empty() {
        return None;
    }

    // A trade cover (print or ebook) is canonical whenever one exists;
    // otherwise the fallback group is the whole displayable set. Never mix the
    // two groups. This is what makes a newer ebook reissue replace an older
    // print cover instead of keeping the retired artwork.
    if displayable
        .iter()
        .any(|candidate| candidate.format.is_trade())
    {
        displayable.retain(|candidate| candidate.format.is_trade());
    }

    displayable.sort_by(|left, right| compare_candidates(left, right));
    displayable
        .first()
        .map(|candidate| SelectedCover { work_id, candidate })
}

/// Formats whose covers are canonical for a work.
#[must_use]
pub fn print_formats() -> [CoverFormat; 2] {
    [CoverFormat::Paperback, CoverFormat::Hardcover]
}

/// Formats used only when the work has no displayable trade cover.
#[must_use]
pub fn fallback_formats() -> [CoverFormat; 2] {
    [CoverFormat::Audiobook, CoverFormat::Other(String::new())]
}

fn compare_candidates(left: &CoverCandidate, right: &CoverCandidate) -> Ordering {
    // Descending date, then print before ebook, ascending format/identity
    // tie-breaks. `None` sorts before any `Some`, so descending puts a dated
    // candidate first.
    right
        .published_on
        .cmp(&left.published_on)
        .then_with(|| right.format.print_rank().cmp(&left.format.print_rank()))
        .then_with(|| left.format.format_rank().cmp(&right.format.format_rank()))
        .then_with(|| left.edition_id.cmp(&right.edition_id))
        .then_with(|| left.source_url.cmp(&right.source_url))
        .then_with(|| left.public_url.cmp(&right.public_url))
}

fn is_https_source(source_url: &str) -> bool {
    Url::parse(source_url).is_ok_and(|url| {
        url.scheme() == "https"
            && url.host_str().is_some_and(|host| !host.is_empty())
            && url.username().is_empty()
            && url.password().is_none()
    })
}

fn is_local_cover_url(public_url: &str) -> bool {
    let path = public_url
        .strip_prefix("/covers/cache/")
        .filter(|name| !name.is_empty());

    path.is_some_and(|name| {
        !name.contains("..")
            && !name.contains('\\')
            && !name.contains('?')
            && !name.contains('#')
            && !name.bytes().any(|byte| byte.is_ascii_control())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use time::macros::date;

    fn candidate(edition_id: &str, format: CoverFormat, published_on: Date) -> CoverCandidate {
        CoverCandidate::new(edition_id, format)
            .with_published_on(published_on)
            .with_cache_entry(
                format!("https://covers.example.test/{edition_id}.jpg"),
                Path::new("/srv/covers/cache").join(format!("{edition_id}.jpg")),
                format!("/covers/cache/{edition_id}.jpg"),
            )
    }

    #[test]
    fn paperback_beats_hardcover_on_the_same_date() {
        let candidates = [
            candidate("hardcover-1", CoverFormat::Hardcover, date!(2024 - 05 - 01)),
            candidate("paperback-1", CoverFormat::Paperback, date!(2024 - 05 - 01)),
        ];

        let selected = select_cover("work-1", &candidates).expect("one displayable cover");
        assert_eq!(selected.work_id, "work-1");
        assert_eq!(selected.edition_id(), "paperback-1");
    }

    #[test]
    fn newest_print_reissue_replaces_the_older_print() {
        let candidates = [
            candidate("first-print", CoverFormat::Paperback, date!(2019 - 03 - 01)),
            candidate("reissue", CoverFormat::Hardcover, date!(2024 - 09 - 17)),
            candidate("ebook", CoverFormat::Ebook, date!(2020 - 01 - 01)),
        ];

        let selected = select_cover("work-1", &candidates).expect("one displayable cover");
        assert_eq!(selected.edition_id(), "reissue");
    }

    #[test]
    fn ebook_only_work_uses_newest_fallback() {
        let candidates = [
            candidate("audiobook", CoverFormat::Audiobook, date!(2022 - 01 - 01)),
            candidate("ebook-old", CoverFormat::Ebook, date!(2020 - 01 - 01)),
            candidate("ebook-new", CoverFormat::Ebook, date!(2023 - 06 - 01)),
        ];

        let selected = select_cover("work-1", &candidates).expect("one fallback cover");
        assert_eq!(selected.edition_id(), "ebook-new");
    }

    #[test]
    fn takedown_and_hidden_assets_are_never_selected() {
        let candidates = [
            candidate("visible", CoverFormat::Paperback, date!(2020 - 01 - 01)),
            candidate("takedown", CoverFormat::Hardcover, date!(2025 - 01 - 01))
                .with_takedown_state(TakedownState::Takedown),
            candidate("hidden", CoverFormat::Ebook, date!(2025 - 01 - 01))
                .with_takedown_state(TakedownState::Hidden),
        ];

        let selected = select_cover("work-1", &candidates).expect("visible cover");
        assert_eq!(selected.edition_id(), "visible");

        let hidden_only = [
            candidate("hidden", CoverFormat::Paperback, date!(2020 - 01 - 01))
                .with_takedown_state(TakedownState::Hidden),
        ];
        assert!(select_cover("work-1", &hidden_only).is_none());
    }

    #[test]
    fn missing_cache_or_public_url_is_not_displayable() {
        let no_cache = CoverCandidate::new("no-cache", CoverFormat::Paperback)
            .with_published_on(date!(2024 - 01 - 01))
            .with_source_url("https://covers.example.test/no-cache.jpg")
            .with_public_url("/covers/cache/no-cache.jpg");
        assert_eq!(
            no_cache.rejection_reason(),
            Some("cover cache file is missing")
        );

        let no_url = CoverCandidate::new("no-url", CoverFormat::Hardcover)
            .with_published_on(date!(2024 - 01 - 01))
            .with_source_url("https://covers.example.test/no-url.jpg")
            .with_cached_path("/srv/covers/cache/no-url.jpg");
        assert_eq!(
            no_url.rejection_reason(),
            Some("cover public URL is missing")
        );

        let hotlink = candidate("hotlink", CoverFormat::Paperback, date!(2024 - 01 - 01))
            .with_public_url("https://cdn.example.test/hotlink.jpg");
        assert_eq!(
            hotlink.rejection_reason(),
            Some("cover public URL is not a local cache URL")
        );

        let candidates = [no_cache, no_url, hotlink];
        assert!(select_cover("work-1", &candidates).is_none());
    }

    #[test]
    fn duplicate_editions_have_a_stable_tie_break() {
        let candidates = [
            candidate("duplicate-b", CoverFormat::Paperback, date!(2024 - 02 - 02)),
            candidate("duplicate-a", CoverFormat::Paperback, date!(2024 - 02 - 02)),
        ];

        let first = select_cover("work-1", &candidates).expect("one displayable cover");
        let reversed = [candidates[1].clone(), candidates[0].clone()];
        let second = select_cover("work-1", &reversed).expect("one displayable cover");

        assert_eq!(first.edition_id(), "duplicate-a");
        assert_eq!(second.edition_id(), "duplicate-a");
    }

    #[test]
    fn newer_ebook_reissue_replaces_the_older_print() {
        let candidates = [
            candidate("print", CoverFormat::Paperback, date!(2010 - 01 - 01)),
            candidate("ebook", CoverFormat::Ebook, date!(2026 - 01 - 01)),
        ];

        let selected = select_cover("work-1", &candidates).expect("one displayable cover");
        assert_eq!(selected.edition_id(), "ebook");
    }

    #[test]
    fn print_wins_over_ebook_on_the_same_date() {
        let candidates = [
            candidate("ebook", CoverFormat::Ebook, date!(2026 - 01 - 01)),
            candidate("print", CoverFormat::Paperback, date!(2026 - 01 - 01)),
        ];

        let selected = select_cover("work-1", &candidates).expect("one displayable cover");
        assert_eq!(selected.edition_id(), "print");
    }

    #[test]
    fn newer_audiobook_does_not_replace_an_older_trade_cover() {
        let candidates = [
            candidate("print", CoverFormat::Paperback, date!(2010 - 01 - 01)),
            candidate("audiobook", CoverFormat::Audiobook, date!(2026 - 01 - 01)),
        ];

        let selected = select_cover("work-1", &candidates).expect("one displayable cover");
        assert_eq!(selected.edition_id(), "print");
    }

    #[test]
    fn missing_date_sorts_oldest_and_unknown_formats_are_fallback_only() {
        let candidates = [
            candidate("dated", CoverFormat::Hardcover, date!(2018 - 01 - 01)),
            candidate("undated", CoverFormat::Paperback, date!(2000 - 01 - 01))
                .with_optional_published_on(None),
            candidate(
                "unknown",
                CoverFormat::Other("zine".into()),
                date!(2026 - 01 - 01),
            ),
        ];

        let selected = select_cover("work-1", &candidates).expect("one displayable cover");
        assert_eq!(selected.edition_id(), "dated");

        let fallback = [
            candidate("audiobook", CoverFormat::Audiobook, date!(2018 - 01 - 01)),
            candidate(
                "unknown",
                CoverFormat::Other("zine".into()),
                date!(2026 - 01 - 01),
            ),
        ];
        let selected = select_cover("work-1", &fallback).expect("one fallback cover");
        assert_eq!(selected.edition_id(), "unknown");

        let trade = [
            candidate("dated-ebook", CoverFormat::Ebook, date!(2018 - 01 - 01)),
            candidate(
                "unknown",
                CoverFormat::Other("zine".into()),
                date!(2026 - 01 - 01),
            ),
        ];
        let selected = select_cover("work-1", &trade).expect("one trade cover");
        assert_eq!(selected.edition_id(), "dated-ebook");
    }

    #[test]
    fn non_https_source_is_ineligible() {
        let candidate = candidate("http", CoverFormat::Paperback, date!(2024 - 01 - 01))
            .with_source_url("http://covers.example.test/http.jpg");
        assert_eq!(
            candidate.rejection_reason(),
            Some("cover source URL must be HTTPS")
        );
    }

    #[test]
    fn parses_formats_and_states_fail_closed() {
        assert_eq!(CoverFormat::parse("Paperback"), CoverFormat::Paperback);
        assert_eq!(CoverFormat::parse("AUDIOBOOK"), CoverFormat::Audiobook);
        assert_eq!(
            CoverFormat::parse("zine"),
            CoverFormat::Other("zine".to_owned())
        );
        assert_eq!(TakedownState::parse("visible"), TakedownState::Visible);
        assert_eq!(TakedownState::parse("TAKEN_DOWN"), TakedownState::Takedown);
        assert_eq!(TakedownState::parse("mystery"), TakedownState::Hidden);
        assert!(!TakedownState::Hidden.is_visible());
    }
}
