//! Private HMAC-authenticated fetch service for provider ingestion.
//!
//! Library target so handler tests can exercise the same router the binary
//! serves. The binary entry point is `src/main.rs`.

#![forbid(unsafe_code)]

pub mod auth;
pub mod config;
pub mod error;
pub mod logging;
pub mod routes;
pub mod state;

pub use config::ServerConfig;
pub use routes::router;
pub use state::AppState;
