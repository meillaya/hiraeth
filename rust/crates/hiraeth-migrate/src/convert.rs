//! Small, dependency-light conversions shared by the migration and verifier.
//!
//! Postgres always hands UUIDs and temporal values to this crate as text or
//! integers so the exact byte/integer representation can be controlled here
//! rather than relying on a driver type mapping.

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use time::{Date, OffsetDateTime};
use uuid::Uuid;

pub type Id = [u8; 16];

/// Julian day number for 1970-01-01, matching `hiraeth-store::date`.
pub const UNIX_EPOCH_JULIAN_DAY: i64 = 2_440_588;

pub fn parse_uuid(text: &str) -> Result<Id> {
    let parsed = Uuid::parse_str(text).with_context(|| format!("parse UUID {text:?}"))?;
    Ok(*parsed.as_bytes())
}

pub fn id_hex(id: &Id) -> String {
    hex_bytes(id)
}

pub fn hex_bytes(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(32);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

pub fn id_text(id: &Id) -> String {
    Uuid::from_bytes(*id).to_string()
}

pub fn read_id(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<Id> {
    let bytes: Vec<u8> = row.get(index)?;
    bytes.try_into().map_err(|value: Vec<u8>| {
        rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Blob,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("expected 16-byte UUID, got {} bytes", value.len()),
            )),
        )
    })
}

pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().into()
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = sha256(bytes);
    hex_bytes(&digest)
}

/// Rebuild JSON with object keys in sorted order so hashes do not depend on
/// the producer's map iteration order. Array order is preserved because it is
/// canonical data (most importantly, contributor position order).
pub fn canonical_json(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut sorted = Map::new();
            for key in keys {
                sorted.insert(key.clone(), canonical_json(&map[key]));
            }
            Value::Object(sorted)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical_json).collect()),
        other => other.clone(),
    }
}

pub fn canonical_bytes(value: &Value) -> Vec<u8> {
    serde_json::to_vec(&canonical_json(value)).expect("JSON values always serialize")
}

pub fn canonical_hash(value: &Value) -> String {
    sha256_hex(&canonical_bytes(value))
}

pub fn parse_json(text: &str) -> Result<Value> {
    serde_json::from_str(text).with_context(|| format!("parse JSON value {}", truncate(text, 120)))
}

pub fn parse_json_bytes(bytes: &[u8]) -> Result<Value> {
    serde_json::from_slice(bytes).context("parse JSON value")
}

pub fn truncate(value: &str, limit: usize) -> String {
    if value.chars().count() <= limit {
        return value.to_string();
    }
    let shortened: String = value.chars().take(limit).collect();
    format!("{shortened}…")
}

pub fn zstd_compress(bytes: &[u8], level: i32) -> Result<Vec<u8>> {
    zstd::encode_all(bytes, level).context("compress zstd")
}

pub fn zstd_decompress(bytes: &[u8]) -> Result<Vec<u8>> {
    zstd::decode_all(bytes).context("decompress zstd")
}

/// Epoch-day helpers mirror the wire formatting in `hiraeth-server`.
pub fn format_epoch_days(days: i64) -> Option<String> {
    let julian = i32::try_from(days.checked_add(UNIX_EPOCH_JULIAN_DAY)?).ok()?;
    let date = Date::from_julian_day(julian).ok()?;
    Some(format!(
        "{:04}-{:02}-{:02}",
        date.year(),
        date.month() as u8,
        date.day()
    ))
}

/// Legacy ordering quirk documented by `hiraeth-server`: dates sort by
/// `(day, month, year)`, not chronologically.
pub fn date_order(days: Option<i64>) -> (u8, u8, i32) {
    let Some(days) = days else {
        return (255, 255, 9999);
    };
    let Some(julian) = days
        .checked_add(UNIX_EPOCH_JULIAN_DAY)
        .and_then(|value| i32::try_from(value).ok())
    else {
        return (255, 255, 9999);
    };
    let Ok(date) = Date::from_julian_day(julian) else {
        return (255, 255, 9999);
    };
    (date.day(), date.month() as u8, date.year())
}

pub fn format_timestamp(seconds: i64) -> String {
    let Ok(value) = OffsetDateTime::from_unix_timestamp(seconds) else {
        return String::new();
    };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        value.year(),
        value.month() as u8,
        value.day(),
        value.hour(),
        value.minute(),
        value.second()
    )
}

pub fn format_rank(format: Option<&str>) -> i32 {
    match format {
        Some("paperback") => 0,
        Some("hardcover") => 1,
        Some("ebook") => 2,
        Some("audiobook") => 3,
        _ => 9,
    }
}

pub fn work_slug_from_edition(edition_slug: &str) -> String {
    for format in ["paperback", "hardcover", "ebook", "audiobook"] {
        let marker = format!("-{format}-");
        if let Some(position) = edition_slug.rfind(&marker) {
            let identity = &edition_slug[position + marker.len()..];
            if !identity.is_empty()
                && identity
                    .chars()
                    .all(|ch| ch.is_ascii_digit() || ch == 'x' || ch == 'X' || ch == '-')
            {
                return edition_slug[..position].to_string();
            }
        }
    }
    edition_slug.to_string()
}

pub fn format_label(format: Option<&str>) -> String {
    let Some(format) = format else {
        return "Unknown format".to_string();
    };
    format
        .replace('_', " ")
        .split_whitespace()
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str().to_lowercase()),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn require_id_text(text: &str, what: &str) -> Result<Id> {
    if text.is_empty() {
        bail!("{what} is empty");
    }
    parse_uuid(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn uuid_round_trips_without_losing_bytes() {
        let text = "6d636e61-6c6c-792d-6564-6974696f6e73";
        let id = parse_uuid(text).expect("uuid");
        assert_eq!(id_text(&id), text);
        assert_eq!(id_hex(&id), "6d636e616c6c792d65646974696f6e73");
    }

    #[test]
    fn canonical_json_sorts_object_keys_but_keeps_array_order() {
        let left = json!({"b": 1, "a": [{"z": 1, "y": 2}, 3]});
        let right = json!({"a": [{"y": 2, "z": 1}, 3], "b": 1});
        assert_eq!(canonical_bytes(&left), canonical_bytes(&right));
        let reordered = json!({"a": [3, {"y": 2, "z": 1}], "b": 1});
        assert_ne!(canonical_bytes(&left), canonical_bytes(&reordered));
    }

    #[test]
    fn epoch_day_conversion_matches_known_dates() {
        assert_eq!(format_epoch_days(0).as_deref(), Some("1970-01-01"));
        assert_eq!(format_epoch_days(18_758).as_deref(), Some("2021-05-11"));
        assert_eq!(date_order(Some(18_758)), (11, 5, 2021));
        assert_eq!(date_order(None), (255, 255, 9999));
    }

    #[test]
    fn timestamp_format_is_utc_rfc3339_seconds() {
        assert_eq!(format_timestamp(1_796_517_484), "2026-12-06T00:38:04Z");
    }

    #[test]
    fn public_slug_rule_matches_store_importer() {
        assert_eq!(
            work_slug_from_edition("dalkey-archive-the-middle-bone-paperback-9781628976984"),
            "dalkey-archive-the-middle-bone"
        );
        assert_eq!(
            work_slug_from_edition("press-book-paperback-source-abc"),
            "press-book-paperback-source-abc"
        );
    }

    #[test]
    fn zstd_round_trips_arbitrary_text() {
        let body = "the middle bone — contributor order preserved";
        let compressed = zstd_compress(body.as_bytes(), 3).expect("compress");
        assert_eq!(
            zstd_decompress(&compressed).expect("decompress"),
            body.as_bytes()
        );
    }
}
