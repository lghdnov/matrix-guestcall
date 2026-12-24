//! HTTP presentation layer.
//!
//! `as_api` exposes the homeserver-facing appservice endpoints; `commands`
//! parses room chat commands.

pub mod as_api;
pub mod commands;

pub use as_api::{AppState, as_api_router};
