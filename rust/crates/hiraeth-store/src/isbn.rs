/// Port of `Hiraeth.RealCatalog.ISBN.normalize/1`.
///
/// Returns the 13 digits only when they look like a 978/979 ISBN and the check
/// digit matches. Anything else is `None`.
pub fn normalize(value: &str) -> Option<String> {
    let digits: String = value.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() != 13 || !(digits.starts_with("978") || digits.starts_with("979")) {
        return None;
    }
    if !check_digit_matches(&digits) {
        return None;
    }
    Some(digits)
}

fn check_digit_matches(isbn: &str) -> bool {
    let bytes = isbn.as_bytes();
    if bytes.len() != 13 {
        return false;
    }
    let mut sum = 0u32;
    for (index, byte) in bytes.iter().enumerate().take(12) {
        let digit = u32::from(*byte - b'0');
        let weight = if index % 2 == 0 { 1 } else { 3 };
        sum += digit * weight;
    }
    let expected = (10 - (sum % 10)) % 10;
    expected == u32::from(bytes[12] - b'0')
}

#[cfg(test)]
mod tests {
    use super::normalize;

    #[test]
    fn accepts_valid_isbn_13() {
        assert_eq!(
            normalize("978-1-56689-608-5").as_deref(),
            Some("9781566896085")
        );
        assert_eq!(normalize("9781566896085").as_deref(), Some("9781566896085"));
    }

    #[test]
    fn rejects_bad_shape_or_check_digit() {
        assert_eq!(normalize("978-1-56689-608-4"), None);
        assert_eq!(normalize("1234567890123"), None);
        assert_eq!(normalize("not an isbn"), None);
        assert_eq!(normalize(""), None);
    }
}
