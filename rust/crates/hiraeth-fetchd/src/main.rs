//! `hiraeth-fetchd` binary entry point.

use anyhow::Result;
use hiraeth_fetchd::{AppState, ServerConfig, router};
use serde_json::json;

#[tokio::main(worker_threads = 2)]
async fn main() -> Result<()> {
    let config = ServerConfig::from_env()?;
    let bind = config.bind;

    let auth_configured = config.token.is_some();
    let manifests = config.manifests.len();
    let obscura_configured = config.obscura.is_some();
    let max_body_bytes = config.fetch_limits.effective_max_body_bytes();
    let clamped_body_caps = config.manifests.clamped_body_caps();

    hiraeth_fetchd::logging::log_event(
        "info",
        "fetchd.startup",
        &[
            ("bind", json!(bind.to_string())),
            ("auth_configured", json!(auth_configured)),
            ("manifests", json!(manifests)),
            ("obscura_configured", json!(obscura_configured)),
            ("max_body_bytes", json!(max_body_bytes)),
            ("body_cap_clamped_manifests", json!(clamped_body_caps.len())),
            (
                "body_cap_clamped_providers",
                json!(
                    clamped_body_caps
                        .iter()
                        .map(|(provider, _)| *provider)
                        .collect::<Vec<_>>()
                ),
            ),
        ],
    );

    if !auth_configured {
        hiraeth_fetchd::logging::log_event(
            "warn",
            "fetchd.auth_disabled",
            &[(
                "detail",
                json!("FETCHD_TOKEN is unset; every data request will be rejected"),
            )],
        );
    }
    if !bind.ip().is_loopback() {
        hiraeth_fetchd::logging::log_event(
            "warn",
            "fetchd.public_bind",
            &[(
                "detail",
                json!("FETCHD_BIND is not loopback; protect it with a private network boundary"),
            )],
        );
    }

    let app = router(AppState::new(config));
    let listener = tokio::net::TcpListener::bind(bind).await?;
    hiraeth_fetchd::logging::log_event(
        "info",
        "fetchd.listening",
        &[("bind", json!(bind.to_string()))],
    );

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
    hiraeth_fetchd::logging::log_event("info", "fetchd.shutdown", &[("reason", json!("signal"))]);
}
