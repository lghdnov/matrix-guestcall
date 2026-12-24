//! HTTP presentation layer.
//!
//! `as_api` exposes the homeserver-facing appservice endpoints; `commands`
//! parses room chat commands; `guest_api` serves join and session endpoints
//! for the SPA; `static_files` serves the SPA bundle.

pub mod as_api;
pub mod commands;
pub mod guest_api;
pub mod rate_limit;
pub mod static_files;

pub use as_api::{AppState, as_api_router};
pub use guest_api::{app_router, guest_api_router};
