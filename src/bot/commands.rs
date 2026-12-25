//! Pure routing logic for bot room messages.
//!
//! Kept free of SDK and storage dependencies so the accept/skip rules shared
//! by the sync loop can be tested directly.

use crate::domain::ids::MatrixUserId;
use crate::http::commands::{Command, parse_command};

/// Why an incoming room message is skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// The sender is not a valid Matrix user id.
    InvalidSender,
    /// The message was sent by the bot itself and echoed back by sync.
    BotEcho,
    /// The sender is in the guest namespace (`guest_<16 hex>`).
    GuestSender,
    /// The message body is not a recognized bot command.
    NotACommand,
}

/// A command accepted for execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoutedCommand {
    /// Parsed command to execute.
    pub command: Command,
    /// Whether the room is encrypted; selects the encrypted reply path.
    pub encrypted_room: bool,
}

/// Routing outcome for an incoming room message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandRoute {
    /// The message is an executable command.
    Execute(RoutedCommand),
    /// The message must be ignored for the given reason.
    Skip(SkipReason),
}

/// Decides whether `body` from `sender` is an executable bot command.
///
/// Bot echoes and guest-namespace senders are rejected before parsing.
pub fn route_command(
    bot_user: &MatrixUserId,
    sender: &str,
    body: &str,
    encrypted_room: bool,
) -> CommandRoute {
    let Ok(sender) = MatrixUserId::parse(sender) else {
        return CommandRoute::Skip(SkipReason::InvalidSender);
    };
    if &sender == bot_user {
        return CommandRoute::Skip(SkipReason::BotEcho);
    }
    if sender.is_guest_namespace() {
        return CommandRoute::Skip(SkipReason::GuestSender);
    }
    match parse_command(body) {
        Some(command) => CommandRoute::Execute(RoutedCommand {
            command,
            encrypted_room,
        }),
        None => CommandRoute::Skip(SkipReason::NotACommand),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bot() -> MatrixUserId {
        MatrixUserId::parse("@guestcall:example.com").expect("valid bot user")
    }

    fn execute(sender: &str, body: &str, encrypted_room: bool) -> CommandRoute {
        route_command(&bot(), sender, body, encrypted_room)
    }

    #[test]
    fn should_skip_bot_echo_even_when_body_is_a_command() {
        for body in ["!guestcall create", "!guestcall revoke"] {
            assert_eq!(
                execute("@guestcall:example.com", body, true),
                CommandRoute::Skip(SkipReason::BotEcho)
            );
        }
    }

    #[test]
    fn should_skip_guest_namespace_senders_even_with_commands() {
        for sender in [
            "@guest_0123456789abcdef:example.com",
            "@guest_fedcba9876543210:example.com",
        ] {
            assert_eq!(
                execute(sender, "!guestcall create", true),
                CommandRoute::Skip(SkipReason::GuestSender)
            );
            assert_eq!(
                execute(sender, "!guestcall revoke", false),
                CommandRoute::Skip(SkipReason::GuestSender)
            );
        }
    }

    #[test]
    fn should_skip_non_commands_and_invalid_senders() {
        for body in ["", "hello", "hello !guestcall create", "!guestcall createx"] {
            assert_eq!(
                execute("@alice:example.com", body, false),
                CommandRoute::Skip(SkipReason::NotACommand),
                "body {body:?}"
            );
        }
        for sender in ["alice", "@alice", "@:example.com", ""] {
            assert_eq!(
                execute(sender, "!guestcall create", false),
                CommandRoute::Skip(SkipReason::InvalidSender),
                "sender {sender:?}"
            );
        }
    }

    #[test]
    fn should_route_create_and_revoke_from_regular_users() {
        assert_eq!(
            execute("@alice:example.com", "!guestcall create", false),
            CommandRoute::Execute(RoutedCommand {
                command: Command::Create,
                encrypted_room: false,
            })
        );
        assert_eq!(
            execute("@alice:example.com", "!guestcall revoke", false),
            CommandRoute::Execute(RoutedCommand {
                command: Command::Revoke,
                encrypted_room: false,
            })
        );
    }

    #[test]
    fn should_pass_through_encrypted_room_flag() {
        for encrypted_room in [false, true] {
            assert_eq!(
                execute("@alice:example.com", "!guestcall create", encrypted_room),
                CommandRoute::Execute(RoutedCommand {
                    command: Command::Create,
                    encrypted_room,
                })
            );
            assert_eq!(
                execute("@alice:example.com", "!guestcall revoke", encrypted_room),
                CommandRoute::Execute(RoutedCommand {
                    command: Command::Revoke,
                    encrypted_room,
                })
            );
        }
    }
}
