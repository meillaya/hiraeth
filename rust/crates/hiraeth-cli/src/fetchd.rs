//! Minimal signed client for the private `hiraeth-fetchd` service.
//!
//! The wire shape is owned by `hiraeth-fetchd`; `FetchedRecord` and the HMAC
//! helpers are public `hiraeth-fetch` APIs, so this module only supplies the
//! HTTP/HMAC boundary and the canonical-record conversion. The fetch response
//! envelope is mirrored here because `hiraeth-fetchd`'s route types are private.

use anyhow::Result;
use hiraeth_fetch::adapters::FetchedRecord;
use hiraeth_fetch::hmac::{SIGNATURE_HEADER, TIMESTAMP_HEADER, sign, unix_now};
use hiraeth_fetch::manifest::{ManifestExt, ProviderManifest, SourceMode};
use hiraeth_ingest::record::Record;
use serde::Deserialize;
use std::fmt;
use std::time::Duration;

/// Typed client failures. HTTP status/body are preserved for job logs.
#[derive(Debug)]
pub enum FetchdError {
    MissingToken,
    InvalidUrl(String),
    NotConfigured(String),
    Transport(String),
    Http { status: u16, body: String },
    InvalidResponse(String),
    InvalidRecord(String),
}

impl fmt::Display for FetchdError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingToken => formatter.write_str("FETCHD_TOKEN is required"),
            Self::InvalidUrl(url) => write!(formatter, "invalid fetchd URL {url:?}"),
            Self::NotConfigured(provider) => {
                write!(formatter, "provider {provider} has no usable fetch mode")
            }
            Self::Transport(message) => write!(formatter, "fetchd transport failed: {message}"),
            Self::Http { status, body } => {
                write!(formatter, "fetchd returned HTTP {status}: {body}")
            }
            Self::InvalidResponse(message) => {
                write!(formatter, "fetchd response is invalid: {message}")
            }
            Self::InvalidRecord(message) => {
                write!(formatter, "fetchd record is invalid: {message}")
            }
        }
    }
}

impl std::error::Error for FetchdError {}

/// One successful fetchd result converted into canonical record inputs.
#[derive(Debug, Clone)]
pub struct FetchdOutcome {
    pub provider: String,
    pub status: String,
    pub records: Vec<Record>,
    pub raw_body: Vec<u8>,
    pub content_type: String,
    pub endpoint: String,
    pub pending_details: usize,
}

#[derive(Debug, Deserialize)]
struct FetchdEnvelope {
    provider: String,
    status: String,
    records: Vec<FetchedRecord>,
    #[serde(default)]
    pending_details: usize,
}

/// Signed fetchd HTTP client.
#[derive(Clone)]
pub struct FetchdClient {
    base_url: String,
    token: String,
    agent: ureq::Agent,
}

impl FetchdClient {
    pub fn new(base_url: &str, token: &str) -> Result<Self, FetchdError> {
        let base_url = base_url.trim().trim_end_matches('/').to_string();
        if !(base_url.starts_with("http://") || base_url.starts_with("https://")) {
            return Err(FetchdError::InvalidUrl(base_url));
        }
        let token = token.trim().to_string();
        if token.is_empty() {
            return Err(FetchdError::MissingToken);
        }
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(120)))
            .http_status_as_error(false)
            .user_agent("HiraethIngest/0.1")
            .build()
            .into();
        Ok(Self {
            base_url,
            token,
            agent,
        })
    }

    /// Fetch one provider using `/fetch` for API manifests and `/scrape` for
    /// scrape manifests.
    pub fn fetch(&self, manifest: &ProviderManifest) -> Result<FetchdOutcome, FetchdError> {
        let path = match manifest.fetch_mode() {
            Some(SourceMode::Api) => "/fetch",
            Some(SourceMode::Scrape) => "/scrape",
            None => return Err(FetchdError::NotConfigured(manifest.provider.clone())),
        };
        let endpoint = format!("{}{path}", self.base_url);
        let body = serde_json::to_vec(&serde_json::json!({
            "provider": manifest.provider,
        }))
        .map_err(|error| FetchdError::InvalidResponse(format!("request body: {error}")))?;
        let timestamp = unix_now().to_string();
        let signature = sign(&self.token, &timestamp, &body);

        let mut response = self
            .agent
            .post(&endpoint)
            .header("content-type", "application/json")
            .header(TIMESTAMP_HEADER, &timestamp)
            .header(SIGNATURE_HEADER, &signature)
            .send(body.as_slice())
            .map_err(|error| FetchdError::Transport(error.to_string()))?;
        let status = response.status().as_u16();
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("application/json")
            .to_string();
        let raw_body = response
            .body_mut()
            .with_config()
            .limit(64 * 1024 * 1024)
            .read_to_vec()
            .map_err(|error| FetchdError::Transport(error.to_string()))?;
        if !(200..300).contains(&status) {
            let text = String::from_utf8_lossy(&raw_body)
                .chars()
                .take(2048)
                .collect::<String>();
            return Err(FetchdError::Http { status, body: text });
        }
        let envelope: FetchdEnvelope = serde_json::from_slice(&raw_body)
            .map_err(|error| FetchdError::InvalidResponse(error.to_string()))?;
        if envelope.status != "success" {
            return Err(FetchdError::InvalidResponse(format!(
                "unexpected status {}",
                envelope.status
            )));
        }
        let mut records = Vec::with_capacity(envelope.records.len());
        for (index, fetched) in envelope.records.iter().enumerate() {
            let value = serde_json::to_value(fetched)
                .map_err(|error| FetchdError::InvalidRecord(error.to_string()))?;
            let record = serde_json::from_value::<Record>(value)
                .map_err(|error| FetchdError::InvalidRecord(format!("record {index}: {error}")))?;
            records.push(record);
        }
        Ok(FetchdOutcome {
            provider: envelope.provider,
            status: envelope.status,
            records,
            raw_body,
            content_type,
            endpoint,
            pending_details: envelope.pending_details,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::FetchdClient;
    use hiraeth_fetch::hmac::{SIGNATURE_HEADER, TIMESTAMP_HEADER, verify};
    use hiraeth_fetch::manifest::ProviderManifest;
    use serde_json::{Value, json};
    use std::io::{Read, Write};
    use std::net::TcpListener;

    const TOKEN: &str = "fixture-token";

    fn manifest() -> ProviderManifest {
        ProviderManifest::from_json_str(
            r#"{
              "provider": "fixture_press",
              "name": "Fixture Press",
              "source_mode": "api",
              "source_urls": ["https://fixture.example/books"],
              "source_hosts": ["fixture.example"],
              "cover_hosts": ["cdn.fixture.example"],
              "cover_cache_policy": "cache_allowed",
              "permission_basis": "fixture",
              "takedown_contact": "https://fixture.example/contact",
              "excluded_content": ["raw_html"],
              "not_legal_advice": true,
              "expected_record_count": 1,
              "api": {"type": "shopify", "endpoint": "https://fixture.example"}
            }"#,
        )
        .expect("manifest")
    }

    fn record() -> Value {
        json!({
            "provider": "fixture_press",
            "source_uri": "https://fixture.example/book/one",
            "source_product_id": "one",
            "source_sku": "sku-one",
            "publisher": "Fixture Press",
            "imprint": null,
            "work": {"title": "The Employees", "subtitle": null, "original_title": null, "publication_state": "published", "subjects": []},
            "edition": {"title": "The Employees", "subtitle": null, "format": "paperback", "published_on": "2021-05-11", "isbn_13": "9781566896085", "page_count": 128},
            "contributors": [{"name": "Olga Ravn", "role": "author"}],
            "displayed_fields": ["title", "publisher"],
            "curation": {"status": "approved", "notes": "fixture"},
            "storefront_url": "https://fixture.example/book/one",
            "field_sources": {"title": {"provider": "fixture_press", "source_uri": "https://fixture.example/book/one", "source_type": "publisher_dataset", "rights_basis": "fixture"}},
            "cover": {"source_url": "https://cdn.fixture.example/cover.jpg", "provider": "fixture_press", "rights_basis": "local_cache_permitted", "attribution_text": "Fixture", "attribution_url": "https://fixture.example/book/one", "cache_policy": "cache_allowed"},
            "description": "A novel",
            "missing_fields": null,
            "no_cover_reason": null,
            "raw": {"upstream": true}
        })
    }

    fn mock_server(
        response_status: u16,
        verify_hmac: bool,
    ) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("addr");
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut request = Vec::new();
            let mut buffer = [0u8; 4096];
            loop {
                let read = stream.read(&mut buffer).expect("read");
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..read]);
                if let Some(end) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                    let header_end = end + 4;
                    let headers = String::from_utf8_lossy(&request[..header_end]).into_owned();
                    let length = headers
                        .lines()
                        .find_map(|line| {
                            line.strip_prefix("content-length:")
                                .or_else(|| line.strip_prefix("Content-Length:"))
                        })
                        .and_then(|value| value.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    while request.len() < header_end + length {
                        let read = stream.read(&mut buffer).expect("body");
                        if read == 0 {
                            break;
                        }
                        request.extend_from_slice(&buffer[..read]);
                    }
                    let body = request[header_end..].to_vec();
                    if verify_hmac {
                        let timestamp = headers
                            .lines()
                            .find_map(|line| {
                                line.strip_prefix(&format!("{TIMESTAMP_HEADER}:"))
                                    .map(str::trim)
                            })
                            .unwrap_or("");
                        let signature = headers
                            .lines()
                            .find_map(|line| {
                                line.strip_prefix(&format!("{SIGNATURE_HEADER}:"))
                                    .map(str::trim)
                            })
                            .unwrap_or("");
                        if verify(TOKEN, timestamp, signature, &body, super::unix_now(), 300)
                            .is_err()
                        {
                            let body = b"unauthorized";
                            write!(
                                stream,
                                "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\n\r\n",
                                body.len()
                            )
                            .expect("write");
                            stream.write_all(body).expect("body");
                            return;
                        }
                    }
                    let body = serde_json::to_vec(&json!({
                        "provider": "fixture_press",
                        "status": "success",
                        "records": [record()],
                        "pending_details": 0,
                    }))
                    .expect("json");
                    write!(
                        stream,
                        "HTTP/1.1 {response_status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                        body.len()
                    )
                    .expect("write");
                    stream.write_all(&body).expect("body");
                    return;
                }
            }
        });
        (format!("http://{address}"), handle)
    }

    #[test]
    fn signs_requests_and_converts_records() {
        let (url, server) = mock_server(200, true);
        let client = FetchdClient::new(&url, TOKEN).expect("client");
        let outcome = client.fetch(&manifest()).expect("fetch");
        assert_eq!(outcome.provider, "fixture_press");
        assert_eq!(outcome.records.len(), 1);
        assert_eq!(outcome.records[0].work_title(), "The Employees");
        assert_eq!(outcome.records[0].edition_isbn(), Some("9781566896085"));
        assert!(!outcome.raw_body.is_empty());
        server.join().expect("server");
    }

    #[test]
    fn rejects_invalid_signature_with_typed_http_error() {
        let (url, server) = mock_server(200, true);
        let client = FetchdClient::new(&url, "wrong-token").expect("client");
        let error = client.fetch(&manifest()).expect_err("must fail");
        assert!(error.to_string().contains("HTTP 401"), "{error}");
        server.join().expect("server");
    }

    #[test]
    fn rejects_invalid_configuration() {
        assert!(FetchdClient::new("fetchd", TOKEN).is_err());
        assert!(FetchdClient::new("http://127.0.0.1:1", "").is_err());
    }
}
