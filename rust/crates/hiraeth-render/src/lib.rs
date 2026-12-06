//! Server-side HTML rendering for the Hiraeth catalogue.
//!
//! The renderer is deliberately dependency-light and string-based: every page
//! is built from owned view models, escaped exactly once at the boundary, and
//! emitted without LiveView, session, or CSRF artifacts. The same renderer
//! serves the dynamic read path and the static export.

pub mod components;
pub mod html;
pub mod layout;
pub mod model;
pub mod pages;
pub mod text;

pub use layout::{Doc, SiteCounts};
pub use model::{Book, ContributorSummary, Format, PageLinks, PublisherSummary, SeriesSummary};
