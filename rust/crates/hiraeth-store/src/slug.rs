use unicode_normalization::UnicodeNormalization;

/// Port of `Hiraeth.RealCatalog.Slug.slugify/1`.
///
/// NFD-normalize, lower-case, keep Unicode letters/numbers/whitespace/hyphens,
/// turn whitespace into a hyphen, collapse runs, and trim.
pub fn slugify(value: &str) -> String {
    let normalized: String = value.nfd().collect();
    let mut out = String::with_capacity(normalized.len());
    let mut pending_dash = false;

    for ch in normalized.chars() {
        if ch.is_alphanumeric() {
            if pending_dash && !out.is_empty() {
                out.push('-');
            }
            pending_dash = false;
            out.extend(ch.to_lowercase());
        } else if ch.is_whitespace() || ch == '-' {
            pending_dash = !out.is_empty();
        }
    }

    out.trim_matches('-').to_string()
}

#[cfg(test)]
mod tests {
    use super::slugify;

    #[test]
    fn slugifies_ascii() {
        assert_eq!(slugify("The Employees"), "the-employees");
        assert_eq!(slugify("  A  Complex   Sentence  "), "a-complex-sentence");
        assert_eq!(slugify("101 Detectives"), "101-detectives");
    }

    #[test]
    fn drops_punctuation_and_folds_accents() {
        assert_eq!(slugify("Gonçalo M. Tavares"), "goncalo-m-tavares");
        assert_eq!(slugify("L'Étranger"), "letranger");
        assert_eq!(slugify("Café — Crème"), "cafe-creme");
    }
}
