//! Small deterministic text helpers used by provider adapters.
//!
//! Deliberately dependency-free (no regex engine): provider payloads are
//! untrusted input, and the adapter surface only needs whitespace, entity,
//! ISBN, date, and byline handling.

use super::Contributor;

/// Remove HTML tags, decode the common entities, and collapse whitespace.
pub fn strip_html(raw: &str) -> Option<String> {
    if raw.trim().is_empty() {
        return None;
    }

    let mut output = String::with_capacity(raw.len());
    let mut in_tag = false;
    for character in raw.chars() {
        match character {
            '<' => in_tag = true,
            '>' if in_tag => {
                in_tag = false;
                output.push(' ');
            }
            _ if in_tag => {}
            _ => output.push(character),
        }
    }

    let decoded = decode_entities(&output);
    let collapsed = collapse_whitespace(&decoded);
    if collapsed.is_empty() {
        None
    } else {
        Some(collapsed)
    }
}

/// Decode numeric and the handful of named entities publishers actually use.
pub fn decode_entities(raw: &str) -> String {
    let mut output = String::with_capacity(raw.len());
    let mut rest = raw;

    while let Some(index) = rest.find('&') {
        output.push_str(&rest[..index]);
        let after = &rest[index + 1..];
        let Some(end) = after.find(';') else {
            output.push('&');
            rest = after;
            continue;
        };
        let entity = &after[..end];
        if let Some(decoded) = decode_entity(entity) {
            output.push(decoded);
            rest = &after[end + 1..];
        } else {
            output.push('&');
            rest = after;
        }
    }
    output.push_str(rest);
    output
}

fn decode_entity(entity: &str) -> Option<char> {
    match entity {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" | "#39" => Some('\''),
        "nbsp" => Some(' '),
        "mdash" => Some('—'),
        "ndash" => Some('–'),
        "hellip" => Some('…'),
        "rsquo" | "#8217" => Some('’'),
        "lsquo" | "#8216" => Some('‘'),
        "ldquo" | "#8220" => Some('“'),
        "rdquo" | "#8221" => Some('”'),
        _ => {
            let number = entity.strip_prefix('#')?;
            let code = if let Some(hex) = number.strip_prefix(['x', 'X']) {
                u32::from_str_radix(hex, 16).ok()?
            } else {
                number.parse::<u32>().ok()?
            };
            char::from_u32(code)
        }
    }
}

/// Collapse all whitespace runs to one space and trim.
pub fn collapse_whitespace(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// True for a valid ISBN-13 (prefix and checksum).
pub fn valid_isbn13(value: &str) -> bool {
    let digits = value
        .chars()
        .filter(char::is_ascii_digit)
        .collect::<String>();
    if digits.len() != 13 || !(digits.starts_with("978") || digits.starts_with("979")) {
        return false;
    }

    let checksum = digits[..12]
        .chars()
        .enumerate()
        .map(|(index, digit)| {
            let value = digit.to_digit(10).unwrap_or(0);
            if index % 2 == 0 { value } else { value * 3 }
        })
        .sum::<u32>();
    let expected = (10 - (checksum % 10)) % 10;
    expected == digits[12..].parse::<u32>().unwrap_or(99)
}

/// Extract the first valid ISBN-13 from free text.
pub fn isbn13_from_text(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut start = 0;

    while start + 2 < bytes.len() {
        let prefix = &bytes[start..start + 3];
        let boundary_before = start == 0 || !bytes[start - 1].is_ascii_digit();
        if !boundary_before || (prefix != b"978" && prefix != b"979") {
            start += 1;
            continue;
        }

        let mut digits = String::with_capacity(13);
        let mut cursor = start;
        while cursor < bytes.len() && digits.len() < 13 {
            let byte = bytes[cursor];
            if byte.is_ascii_digit() {
                digits.push(byte as char);
                cursor += 1;
            } else if byte == b'-' || byte == b' ' {
                cursor += 1;
            } else {
                break;
            }
        }

        let boundary_after = cursor >= bytes.len() || !bytes[cursor].is_ascii_digit();
        if digits.len() == 13 && boundary_after && valid_isbn13(&digits) {
            return Some(digits);
        }
        start += 1;
    }

    None
}

/// Lowercase keyword match for edition format.
pub fn optional_format_from_text(text: &str) -> Option<String> {
    let lowered = text.to_ascii_lowercase();
    if lowered.contains("ebook") || lowered.contains("e-book") || lowered.contains("digital") {
        Some("ebook".to_string())
    } else if lowered.contains("hardcover")
        || lowered.contains("hardback")
        || lowered.contains("cloth")
    {
        Some("hardcover".to_string())
    } else if lowered.contains("paperback")
        || lowered.contains("softcover")
        || lowered.contains("trade")
    {
        Some("paperback".to_string())
    } else {
        None
    }
}

/// Format with the sidecar's default of `paperback` when nothing matches.
pub fn format_from_text(text: &str) -> String {
    optional_format_from_text(text).unwrap_or_else(|| "paperback".to_string())
}

const MONTHS: [(&str, u8); 12] = [
    ("january", 1),
    ("february", 2),
    ("march", 3),
    ("april", 4),
    ("may", 5),
    ("june", 6),
    ("july", 7),
    ("august", 8),
    ("september", 9),
    ("october", 10),
    ("november", 11),
    ("december", 12),
];

/// Extract an ISO `YYYY-MM-DD` date from an ISO or a "12 March 2024" text.
pub fn date_from_text(text: &str) -> Option<String> {
    if let Some(iso) = find_iso_date(text) {
        return Some(iso);
    }

    let tokens = text
        .split(|character: char| !character.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .collect::<Vec<_>>();

    for window in tokens.windows(3) {
        // 12 March 2024
        if let (Some(day), Some(month), Some(year)) = (
            parse_day(window[0]),
            parse_month(window[1]),
            parse_year(window[2]),
        ) {
            return Some(format!("{year:04}-{month:02}-{day:02}"));
        }
        // March 12, 2024
        if let (Some(month), Some(day), Some(year)) = (
            parse_month(window[0]),
            parse_day(window[1]),
            parse_year(window[2]),
        ) {
            return Some(format!("{year:04}-{month:02}-{day:02}"));
        }
    }

    None
}

fn find_iso_date(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    for start in 0..bytes.len().saturating_sub(9) {
        let candidate = &bytes[start..start + 10];
        if candidate[4] != b'-' || candidate[7] != b'-' {
            continue;
        }
        if !candidate
            .iter()
            .enumerate()
            .all(|(index, byte)| index == 4 || index == 7 || byte.is_ascii_digit())
        {
            continue;
        }
        let month = text[start + 5..start + 7].parse::<u8>().ok()?;
        let day = text[start + 8..start + 10].parse::<u8>().ok()?;
        let year = text[start..start + 4].parse::<u16>().ok()?;
        let boundary_before = start == 0 || !bytes[start - 1].is_ascii_digit();
        let boundary_after = start + 10 >= bytes.len() || !bytes[start + 10].is_ascii_digit();
        if boundary_before
            && boundary_after
            && (1..=12).contains(&month)
            && (1..=31).contains(&day)
            && (1000..=3000).contains(&year)
        {
            return Some(format!("{year:04}-{month:02}-{day:02}"));
        }
    }
    None
}

fn parse_day(token: &str) -> Option<u8> {
    let token = token
        .strip_suffix("st")
        .or_else(|| token.strip_suffix("nd"))
        .or_else(|| token.strip_suffix("rd"))
        .or_else(|| token.strip_suffix("th"))
        .unwrap_or(token);
    token
        .parse::<u8>()
        .ok()
        .filter(|day| (1..=31).contains(day))
}

fn parse_month(token: &str) -> Option<u8> {
    let lowered = token.to_ascii_lowercase();
    let lowered = lowered.get(..3).unwrap_or(&lowered);
    MONTHS
        .iter()
        .find(|(name, _)| name.starts_with(lowered))
        .map(|(_, month)| *month)
}

fn parse_year(token: &str) -> Option<u16> {
    token
        .trim_end_matches(',')
        .parse::<u16>()
        .ok()
        .filter(|year| (1000..=3000).contains(year))
}

/// Turn a slug such as `jane-doe` into a display name.
pub fn title_case_slug(slug: &str) -> String {
    slug.split(['-', '_', ' '])
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut characters = part.chars();
            match characters.next() {
                Some(first) => {
                    let mut word = first.to_uppercase().collect::<String>();
                    word.push_str(&characters.as_str().to_lowercase());
                    word
                }
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Contributors encoded as `author-<slug>` / `translator-<slug>` tags.
pub fn contributors_from_tags(tags: &[String]) -> Vec<Contributor> {
    let mut contributors = Vec::new();
    for tag in tags {
        let lowered = tag.to_ascii_lowercase();
        if let Some(slug) = lowered.strip_prefix("author-") {
            let name = title_case_slug(slug);
            if !name.is_empty() {
                contributors.push(Contributor {
                    name,
                    role: "author".to_string(),
                });
            }
        } else if let Some(slug) = lowered.strip_prefix("translator-") {
            let name = title_case_slug(slug);
            if !name.is_empty() {
                contributors.push(Contributor {
                    name,
                    role: "translator".to_string(),
                });
            }
        }
    }
    dedupe_contributors(contributors)
}

/// Best-effort byline extraction for descriptions and detail pages.
pub fn contributors_from_text(text: &str) -> Vec<Contributor> {
    let collapsed = collapse_whitespace(text);
    let lowered = collapsed.to_ascii_lowercase();
    let mut contributors = Vec::new();

    for (marker, role) in [
        ("translated by ", "translator"),
        ("illustrated by ", "illustrator"),
        ("edited by ", "editor"),
        ("by ", "author"),
    ] {
        if let Some(index) = lowered.find(marker) {
            let start = index + marker.len();
            let tail = &collapsed[start..];
            let name = tail
                .split(|character: char| {
                    character == ',' || character == ';' || character == '(' || character == '\n'
                })
                .next()
                .unwrap_or("")
                .split(" and ")
                .next()
                .unwrap_or("")
                .trim();
            if is_probable_name(name) {
                contributors.push(Contributor {
                    name: name.to_string(),
                    role: role.to_string(),
                });
                break;
            }
        }
    }

    dedupe_contributors(contributors)
}

fn is_probable_name(value: &str) -> bool {
    let words = value.split_whitespace().collect::<Vec<_>>();
    (1..=5).contains(&words.len())
        && value.len() <= 120
        && words.iter().all(|word| {
            word.chars()
                .next()
                .is_some_and(|character| character.is_uppercase())
        })
        && !value.to_ascii_lowercase().contains("translated")
}

/// Remove case-insensitive duplicate name/role pairs, preserving order.
pub fn dedupe_contributors(contributors: Vec<Contributor>) -> Vec<Contributor> {
    let mut seen = std::collections::BTreeSet::new();
    contributors
        .into_iter()
        .filter(|contributor| {
            seen.insert((
                contributor.name.to_ascii_lowercase(),
                contributor.role.to_ascii_lowercase(),
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        date_from_text, format_from_text, isbn13_from_text, strip_html, title_case_slug,
        valid_isbn13,
    };

    #[test]
    fn strips_tags_and_decodes_entities() {
        assert_eq!(
            strip_html("<p>A &amp; B&nbsp; Press</p>").as_deref(),
            Some("A & B Press")
        );
        assert_eq!(strip_html("   "), None);
    }

    #[test]
    fn validates_and_extracts_isbn13() {
        assert!(valid_isbn13("9781593767358"));
        assert!(!valid_isbn13("9781593767357"));
        assert_eq!(
            isbn13_from_text("Hardcover ISBN 978-1-59376-735-8, $18.95").as_deref(),
            Some("9781593767358")
        );
        assert_eq!(isbn13_from_text("no isbn here"), None);
    }

    #[test]
    fn extracts_dates() {
        assert_eq!(
            date_from_text("Published 12 March 2024").as_deref(),
            Some("2024-03-12")
        );
        assert_eq!(
            date_from_text("March 12, 2024").as_deref(),
            Some("2024-03-12")
        );
        assert_eq!(
            date_from_text("on 2024-03-12").as_deref(),
            Some("2024-03-12")
        );
        assert_eq!(date_from_text("no date"), None);
    }

    #[test]
    fn format_defaults_to_paperback() {
        assert_eq!(format_from_text("Trade paperback"), "paperback");
        assert_eq!(format_from_text("Ebook edition"), "ebook");
        assert_eq!(format_from_text("Cloth"), "hardcover");
        assert_eq!(format_from_text("unknown"), "paperback");
    }

    #[test]
    fn title_cases_provider_slugs() {
        assert_eq!(title_case_slug("jane-doe"), "Jane Doe");
        assert_eq!(title_case_slug("JANE_DOE"), "Jane Doe");
    }
}
