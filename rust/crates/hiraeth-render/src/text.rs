//! Presentation-safe handling of sourced publisher prose.
//!
//! Mirrors `HiraethWeb.CatalogText`: strip shortcodes and markup, decode the
//! common named entities, collapse whitespace, and truncate on a word boundary.
//! The source record stays untouched for provenance.

const KNOWN_ENTITIES: &[(&str, &str)] = &[
    ("amp", "&"),
    ("quot", "\""),
    ("apos", "'"),
    ("nbsp", " "),
    ("ndash", "–"),
    ("mdash", "—"),
    ("hellip", "…"),
    ("rsquo", "’"),
    ("lsquo", "‘"),
    ("ldquo", "“"),
    ("rdquo", "”"),
    ("copy", "©"),
    ("reg", "®"),
    ("trade", "™"),
];

pub fn plain(text: Option<&str>) -> Option<String> {
    plain_with_limit(text, None)
}

pub fn plain_with_limit(text: Option<&str>, limit: Option<usize>) -> Option<String> {
    let source = text?;
    let without_shortcodes = strip_shortcodes(source);
    let without_tags = strip_tags(&without_shortcodes);
    let without_pilcrows = without_tags.replace('¶', " ");
    let decoded = decode_entities(&without_pilcrows);
    let collapsed = collapse_whitespace(&decoded);
    if collapsed.is_empty() {
        return None;
    }
    Some(match limit.filter(|value| *value > 0) {
        Some(limit) => truncate(&collapsed, limit),
        None => collapsed,
    })
}

pub fn unknown_contributor(name: &str) -> bool {
    let lowered = name.trim().to_lowercase();
    matches!(
        lowered.as_str(),
        "unknown contributor" | "unknown author" | "unknown"
    )
}

pub fn role_names(names: impl IntoIterator<Item = String>) -> Option<String> {
    let joined = names
        .into_iter()
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty() && !unknown_contributor(name))
        .collect::<Vec<_>>()
        .join(", ");
    if joined.is_empty() {
        None
    } else {
        Some(joined)
    }
}

fn strip_shortcodes(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = String::with_capacity(value.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'[' {
            let mut cursor = index + 1;
            if cursor < bytes.len() && bytes[cursor] == b'/' {
                cursor += 1;
            }
            let start = cursor;
            while cursor < bytes.len() && bytes[cursor].is_ascii_alphabetic() {
                cursor += 1;
            }
            if cursor > start
                && let Some(close) = value[cursor..].find(']')
            {
                index = cursor + close + 1;
                out.push(' ');
                continue;
            }
        }
        let ch = value[index..].chars().next().expect("in bounds");
        out.push(ch);
        index += ch.len_utf8();
    }
    out
}

fn strip_tags(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut in_tag = false;
    for ch in value.chars() {
        match ch {
            '<' => in_tag = true,
            '>' if in_tag => {
                in_tag = false;
                out.push(' ');
            }
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out
}

fn decode_entities(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let bytes = value.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'&' {
            let ch = value[index..].chars().next().expect("in bounds");
            out.push(ch);
            index += ch.len_utf8();
            continue;
        }
        let Some(relative_end) = value[index..].find(';') else {
            out.push('&');
            index += 1;
            continue;
        };
        let end = index + relative_end;
        let body = &value[index + 1..end];
        let decoded = if let Some(hex) = body.strip_prefix("#x").or_else(|| body.strip_prefix("#X"))
        {
            u32::from_str_radix(hex, 16)
                .ok()
                .filter(|value| valid_codepoint(*value))
                .and_then(char::from_u32)
                .map(String::from)
        } else if let Some(decimal) = body.strip_prefix('#') {
            decimal
                .parse::<u32>()
                .ok()
                .filter(|value| valid_codepoint(*value))
                .and_then(char::from_u32)
                .map(String::from)
        } else {
            KNOWN_ENTITIES
                .iter()
                .find(|(name, _)| *name == body)
                .map(|(_, replacement)| (*replacement).to_string())
        };
        if let Some(decoded) = decoded {
            out.push_str(&decoded);
            index = end + 1;
        } else {
            out.push('&');
            index += 1;
        }
    }
    out
}

fn valid_codepoint(value: u32) -> bool {
    value <= 0x10FFFF && !(0xD800..=0xDFFF).contains(&value)
}

fn collapse_whitespace(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut in_space = false;
    for ch in value.chars() {
        if ch.is_whitespace() {
            in_space = true;
        } else {
            if in_space && !out.is_empty() {
                out.push(' ');
            }
            in_space = false;
            out.push(ch);
        }
    }
    out
}

fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let head: String = text.chars().take(limit).collect();
    if let Some(offset) = head.rfind(['.', '!', '?'])
        && offset + 1 >= limit * 55 / 100
    {
        let mut end = offset + 1;
        if let Some(next) = head[end..].chars().next()
            && matches!(next, '"' | '\'' | '”' | '’')
        {
            end += next.len_utf8();
        }
        return head[..end].trim_end().to_string();
    }
    let trimmed = match head.rfind(char::is_whitespace) {
        Some(index) => &head[..index],
        None => head.as_str(),
    };
    format!("{trimmed}…")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_markup_and_shortcodes() {
        assert_eq!(
            plain_with_limit(Some("<p>[embed]A &amp; B</p> ¶ tail"), None).as_deref(),
            Some("A & B tail")
        );
    }

    #[test]
    fn decodes_numeric_entities() {
        assert_eq!(
            plain_with_limit(Some("caf&#233; &#x2014; noir"), None).as_deref(),
            Some("café — noir")
        );
    }

    #[test]
    fn blank_prose_is_none() {
        assert_eq!(plain(Some("  <br> [gallery] ")), None);
        assert_eq!(plain(None), None);
    }

    #[test]
    fn suppress_placeholder_names() {
        assert!(unknown_contributor("Unknown Author"));
        assert!(!unknown_contributor("Ada Lovelace"));
        assert_eq!(
            role_names(vec![
                "Ada Lovelace".to_string(),
                "Unknown contributor".to_string()
            ])
            .as_deref(),
            Some("Ada Lovelace")
        );
    }

    #[test]
    fn truncates_at_sentence_or_word() {
        let prose = "First sentence ends here. Second sentence continues for a while.";
        assert_eq!(truncate(prose, 40), "First sentence ends here.");
    }
}
