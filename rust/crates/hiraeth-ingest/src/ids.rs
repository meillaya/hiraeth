//! Deterministic UUID helpers shared by the canonical ingestion stores.

use anyhow::{Context, Result};
use uuid::Uuid;

/// UUIDv5 bytes from a natural key using the URL namespace.
pub fn uuid5_bytes(key: &str) -> [u8; 16] {
    *Uuid::new_v5(&Uuid::NAMESPACE_URL, key.as_bytes()).as_bytes()
}

/// UUIDv5 string from a natural key using the URL namespace.
pub fn uuid5_string(key: &str) -> String {
    Uuid::new_v5(&Uuid::NAMESPACE_URL, key.as_bytes()).to_string()
}

/// Deterministic id for one provider source row.
pub fn provider_source_id(provider: &str) -> [u8; 16] {
    uuid5_bytes(&format!("provider:{}", provider.trim()))
}

/// Parse a UUID string into the 16-byte storage form.
pub fn uuid_bytes(id: &str) -> Result<Vec<u8>> {
    Ok(Uuid::parse_str(id)
        .with_context(|| format!("{id:?} is not a UUID"))?
        .as_bytes()
        .to_vec())
}

/// Format a stored UUID blob.
pub fn uuid_string(bytes: &[u8]) -> Result<String> {
    Ok(Uuid::from_slice(bytes)
        .context("stored id is not a UUID")?
        .to_string())
}

#[cfg(test)]
mod tests {
    use super::{provider_source_id, uuid_bytes, uuid_string, uuid5_string};

    #[test]
    fn uuid_round_trips() {
        let id = uuid5_string("hiraeth:test");
        let bytes = uuid_bytes(&id).expect("parse");
        assert_eq!(bytes.len(), 16);
        assert_eq!(uuid_string(&bytes).expect("format"), id);
        assert_ne!(provider_source_id("a"), provider_source_id("b"));
    }
}
