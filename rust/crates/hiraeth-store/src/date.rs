use time::Date;
use time::macros::format_description;

const UNIX_EPOCH_JULIAN_DAY: i64 = 2_440_588;

/// Parse an ISO `YYYY-MM-DD` date into days since 1970-01-01.
///
/// The corpus stores date-only strings; a longer timestamp is accepted by
/// taking its first ten characters. Invalid values are gaps, not errors.
pub fn parse_days(value: &str) -> Option<i64> {
    let trimmed = value.trim();
    let date_part = trimmed.get(..10).unwrap_or(trimmed);
    let format = format_description!("[year]-[month]-[day]");
    Date::parse(date_part, format)
        .ok()
        .map(|date| i64::from(date.to_julian_day()) - UNIX_EPOCH_JULIAN_DAY)
}

#[cfg(test)]
mod tests {
    use super::parse_days;

    #[test]
    fn parses_epoch_and_known_dates() {
        assert_eq!(parse_days("1970-01-01"), Some(0));
        assert_eq!(parse_days("2021-05-11"), Some(18_758));
        assert_eq!(parse_days("2021-05-11T00:00:00Z"), Some(18_758));
    }

    #[test]
    fn rejects_invalid_dates() {
        assert_eq!(parse_days("2021-02-30"), None);
        assert_eq!(parse_days("not-a-date"), None);
    }
}
