//! Axum routes for the private fetch service.
//!
//! Wire shapes mirror the Python sidecar:
//!
//! - `POST /fetch` and `POST /scrape`: `{provider, config?}` ->
//!   `{provider, status, records}`. The request's `config` is accepted but
//!   ignored; the checked-in manifest owns provider policy.
//! - `POST /detail` (also `/scrape/detail`): `{url, vendor, max_bytes?}` ->
//!   `{vendor, source_uri, contributors, isbn_13, published_on, cover,
//!   description}`.
//! - `GET /health`, `GET /ready`: unsigned liveness/readiness.
//!
//! Trailing-slash aliases are registered because the existing Elixir client
//! posts to `/fetch/`, `/scrape/`, and `/scrape/detail`.

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::middleware;
use axum::routing::{get, post};
use axum::{Json, Router};
use hiraeth_fetch::adapters::{AdapterRuntime, Contributor, FetchedRecord, fetch_provider};
use hiraeth_fetch::manifest::{ManifestExt, SourceMode};
use hiraeth_fetch::scrape::{fetch_detail, scrape_manifest};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::auth::{RequestId, require_hmac};
use crate::error::ApiError;
use crate::logging::log_event;
use crate::state::AppState;

/// Build the complete application router.
pub fn router(state: AppState) -> Router {
    let data = Router::new()
        .route("/fetch", post(fetch))
        .route("/fetch/", post(fetch))
        .route("/scrape", post(scrape))
        .route("/scrape/", post(scrape))
        .route("/detail", post(detail))
        .route("/detail/", post(detail))
        .route("/scrape/detail", post(detail))
        .route("/scrape/detail/", post(detail))
        .route_layer(middleware::from_fn_with_state(state.clone(), require_hmac));

    Router::new()
        .route("/health", get(health))
        .route("/health/", get(health))
        .route("/ready", get(ready))
        .route("/ready/", get(ready))
        .merge(data)
        .fallback(not_found)
        .with_state(state)
}

async fn health(State(state): State<AppState>) -> Json<Value> {
    Json(json!({
        "status": "ok",
        "service": "hiraeth-fetchd",
        "version": env!("CARGO_PKG_VERSION"),
        "manifests": state.manifests.len(),
        "body_cap_clamped_manifests": state.manifests.clamped_body_caps().len(),
        "obscura_configured": state.obscura.is_some(),
    }))
}

async fn ready(State(state): State<AppState>) -> (StatusCode, Json<Value>) {
    let auth_ok = state.auth_configured();
    let manifests_ok = !state.manifests.is_empty();
    let ready = auth_ok && manifests_ok;

    let body = json!({
        "status": if ready { "ready" } else { "unready" },
        "checks": {
            "auth": if auth_ok { "ok" } else { "missing_token" },
            "manifests": if manifests_ok { "ok" } else { "missing" },
            "obscura": match &state.obscura {
                Some(client) if client.is_available() => "ok",
                Some(_) => "binary_missing",
                None => "unconfigured",
            },
        }
    });

    let status = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (status, Json(body))
}

async fn not_found() -> ApiError {
    ApiError::not_found()
}

#[derive(Debug, Deserialize)]
struct ProviderRequest {
    provider: String,
    #[serde(default, rename = "config")]
    _config: Value,
}

#[derive(Debug, Serialize)]
struct ProviderResponse {
    provider: String,
    status: &'static str,
    records: Vec<FetchedRecord>,
    #[serde(skip_serializing_if = "is_zero")]
    pending_details: usize,
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

async fn fetch(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    body: Bytes,
) -> Result<Json<ProviderResponse>, ApiError> {
    let request = parse_body::<ProviderRequest>(&body)?;
    let manifest = require_provider(&state, &request.provider)?.clone();
    let provider = manifest.provider.clone();
    let client = state.fetch_client(&manifest);
    let pacer = state.pacer.clone();
    let max_pages = state.max_pages;
    let detail_limit = state.detail_limit;
    let outcome = tokio::task::spawn_blocking(move || {
        let runtime = AdapterRuntime::new(&client, pacer.as_ref())
            .with_max_pages(max_pages)
            .with_detail_limit(detail_limit);
        fetch_provider(&manifest, &runtime)
    })
    .await
    .map_err(|_| ApiError::internal("fetch worker panicked"))?
    .map_err(ApiError::from_adapter)?;

    log_event(
        "info",
        "fetchd.fetch",
        &[
            ("request_id", json!(request_id.0)),
            ("provider", json!(provider)),
            ("records", json!(outcome.records.len())),
            ("snapshots", json!(outcome.snapshots.len())),
            ("pending_details", json!(outcome.pending_details)),
        ],
    );

    Ok(Json(ProviderResponse {
        provider,
        status: "success",
        records: outcome.records,
        pending_details: outcome.pending_details,
    }))
}

async fn scrape(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    body: Bytes,
) -> Result<Json<ProviderResponse>, ApiError> {
    let request = parse_body::<ProviderRequest>(&body)?;
    let manifest = require_provider(&state, &request.provider)?.clone();

    if manifest.fetch_mode() != Some(SourceMode::Scrape) {
        return Err(ApiError::invalid_request(
            "provider is not declared as scrape-mode",
        ));
    }
    let obscura = state
        .obscura
        .as_ref()
        .cloned()
        .ok_or_else(|| ApiError::fetch_failed("obscura is not configured"))?;
    let client = state.fetch_client(&manifest);
    let provider = manifest.provider.clone();
    let timeout = state.fetch_limits.timeout;
    let pacer = state.pacer.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        let runtime = AdapterRuntime::new(&client, pacer.as_ref());
        scrape_manifest(&manifest, &obscura, timeout, &runtime)
    })
    .await
    .map_err(|_| ApiError::internal("scrape worker panicked"))?
    .map_err(ApiError::from_scrape)?;

    log_event(
        "info",
        "fetchd.scrape",
        &[
            ("request_id", json!(request_id.0)),
            ("provider", json!(provider)),
            ("records", json!(outcome.records.len())),
            ("snapshots", json!(outcome.snapshots.len())),
        ],
    );

    Ok(Json(ProviderResponse {
        provider,
        status: "success",
        records: outcome.records,
        pending_details: outcome.pending_details,
    }))
}

#[derive(Debug, Deserialize)]
struct DetailRequest {
    url: String,
    vendor: String,
    #[serde(default)]
    max_bytes: Option<u64>,
}

#[derive(Debug, Serialize)]
struct DetailCover {
    source_url: Option<String>,
    rights_basis: &'static str,
    attribution_text: String,
}

#[derive(Debug, Serialize)]
struct DetailResponse {
    vendor: String,
    source_uri: String,
    contributors: Vec<Contributor>,
    isbn_13: Option<String>,
    published_on: Option<String>,
    cover: DetailCover,
    description: Option<String>,
}

async fn detail(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    body: Bytes,
) -> Result<Json<DetailResponse>, ApiError> {
    let request = parse_body::<DetailRequest>(&body)?;
    if request.url.trim().is_empty() {
        return Err(ApiError::invalid_request("url is required"));
    }
    let manifest = require_provider(&state, &request.vendor)?.clone();
    let obscura = state
        .obscura
        .as_ref()
        .cloned()
        .ok_or_else(|| ApiError::fetch_failed("obscura is not configured"))?;
    let provider = manifest.provider.clone();
    let timeout = state.fetch_limits.timeout;
    let url = request.url;
    let requested_max_bytes = request.max_bytes;
    let outcome = tokio::task::spawn_blocking(move || {
        fetch_detail(&manifest, &obscura, &url, timeout, requested_max_bytes)
    })
    .await
    .map_err(|_| ApiError::internal("detail worker panicked"))?
    .map_err(ApiError::from_scrape)?;

    log_event(
        "info",
        "fetchd.detail",
        &[
            ("request_id", json!(request_id.0)),
            ("provider", json!(provider)),
            ("snapshot_bytes", json!(outcome.snapshot.body.len())),
        ],
    );

    let detail = outcome.detail;
    Ok(Json(DetailResponse {
        vendor: detail.vendor.clone(),
        source_uri: detail.source_uri,
        contributors: detail.contributors,
        isbn_13: detail.isbn_13,
        published_on: detail.published_on,
        cover: DetailCover {
            source_url: detail.cover_url,
            rights_basis: "local_cache_permitted",
            attribution_text: format!("Cover via {} official source", detail.vendor),
        },
        description: detail.description,
    }))
}

fn parse_body<T: DeserializeOwned>(body: &Bytes) -> Result<T, ApiError> {
    serde_json::from_slice(body)
        .map_err(|_| ApiError::invalid_request("request body is not valid JSON"))
}

fn require_provider<'a>(
    state: &'a AppState,
    provider: &str,
) -> Result<&'a hiraeth_fetch::manifest::ProviderManifest, ApiError> {
    if !valid_provider_slug(provider) {
        return Err(ApiError::invalid_request("provider slug is invalid"));
    }
    state
        .manifests
        .require(provider)
        .map_err(ApiError::from_manifest)
}

fn valid_provider_slug(provider: &str) -> bool {
    !provider.is_empty()
        && provider.len() <= 128
        && provider
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

#[cfg(test)]
mod tests {
    use super::valid_provider_slug;

    #[test]
    fn provider_slugs_are_restricted_to_the_manifest_charset() {
        assert!(valid_provider_slug("deep_vellum_official_store"));
        assert!(!valid_provider_slug(""));
        assert!(!valid_provider_slug("Deep_Vellum"));
        assert!(!valid_provider_slug("../etc/passwd"));
        assert!(!valid_provider_slug("provider-with-dash"));
    }
}
