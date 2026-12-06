//! One-line JSON logs to stderr.
//!
//! Every field is explicitly chosen by the caller. Never add the signing
//! token, signature headers, request bodies, or raw provider payloads here.

use serde_json::{Map, Value, json};

/// Emit one structured log record.
pub fn log_event(level: &str, event: &str, fields: &[(&str, Value)]) {
    let mut record = Map::new();
    record.insert("ts".to_string(), json!(hiraeth_fetch::hmac::unix_now()));
    record.insert("level".to_string(), json!(level));
    record.insert("event".to_string(), json!(event));
    for (key, value) in fields {
        record.insert((*key).to_string(), value.clone());
    }
    eprintln!("{}", Value::Object(record));
}
