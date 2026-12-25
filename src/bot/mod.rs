//! E2EE-capable bot: sync loop, command routing, reply sending and the
//! persistent Matrix SDK store.

pub mod client;
pub mod commands;

pub use client::{BotClient, BotDeps, BotError, BotSession, IncomingMessage, handle_message};
pub use commands::{CommandRoute, RoutedCommand, SkipReason, route_command};

/// Localpart of the bot's Matrix user id.
pub const BOT_LOCALPART: &str = "guestcall";
