//! Provider manifest policy, HTTP/SSRF enforcement, HMAC authentication, and
//! provider adapters for the Hiraeth fetch service.
//!
//! This crate is the library half of the Rust replacement for the Python
//! Scrapling sidecar. It owns no server routes; see `hiraeth-fetchd`.

#![forbid(unsafe_code)]

pub mod adapters;
pub mod hmac;
pub mod http;
pub mod manifest;
pub mod obscura;
pub mod policy;
pub mod scrape;
pub mod spiders;
