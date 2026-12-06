//! HTML escaping and small formatting primitives.

pub fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 8);
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

pub fn esc(value: Option<&str>) -> String {
    value.map(escape).unwrap_or_default()
}

pub fn attr(value: &str) -> String {
    escape(value)
}

pub fn count(value: i64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

pub fn number(index: usize) -> String {
    if index < 10 {
        format!("0{index}")
    } else {
        index.to_string()
    }
}

pub fn initial(name: &str) -> String {
    name.chars()
        .next()
        .map(|ch| ch.to_uppercase().collect::<String>())
        .unwrap_or_else(|| "H".to_string())
}

pub fn truncate_words(value: &str, limit: usize) -> String {
    if value.chars().count() <= limit {
        return value.to_string();
    }
    let head: String = value.chars().take(limit).collect();
    let trimmed = match head.rfind(char::is_whitespace) {
        Some(index) if index > limit / 2 => &head[..index],
        _ => head.as_str(),
    };
    format!("{trimmed}…")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_every_boundary_character() {
        assert_eq!(
            escape("<a href=\"x\">T&C's</a>"),
            "&lt;a href=&quot;x&quot;&gt;T&amp;C&#39;s&lt;/a&gt;"
        );
    }

    #[test]
    fn groups_thousands() {
        assert_eq!(count(0), "0");
        assert_eq!(count(999), "999");
        assert_eq!(count(7565), "7,565");
        assert_eq!(count(1234567), "1,234,567");
    }

    #[test]
    fn truncates_on_a_word_boundary() {
        assert_eq!(
            truncate_words("the quick brown fox jumps", 12),
            "the quick…"
        );
        assert_eq!(truncate_words("short", 12), "short");
    }
}
