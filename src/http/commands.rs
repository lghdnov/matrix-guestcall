//! Bot chat command parsing.

/// Room chat command recognized by the bot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    /// Create a guest invitation link for the room.
    Create,
    /// Revoke the room's active guest link.
    Revoke,
}

const CREATE_PREFIX: &str = "!guestcall create";
const REVOKE_PREFIX: &str = "!guestcall revoke";

/// Parses a room message body as a bot command.
///
/// Matching is case-sensitive after trimming surrounding whitespace. The
/// command must be followed by the end of the message or whitespace, so
/// `!guestcall createx` is not treated as a command.
pub fn parse_command(body: &str) -> Option<Command> {
    let trimmed = body.trim();
    if matches_prefix(trimmed, CREATE_PREFIX) {
        Some(Command::Create)
    } else if matches_prefix(trimmed, REVOKE_PREFIX) {
        Some(Command::Revoke)
    } else {
        None
    }
}

fn matches_prefix(body: &str, prefix: &str) -> bool {
    body.strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_parse_exact_create_and_revoke_commands() {
        assert_eq!(parse_command("!guestcall create"), Some(Command::Create));
        assert_eq!(parse_command("!guestcall revoke"), Some(Command::Revoke));
    }

    #[test]
    fn should_trim_surrounding_whitespace_before_matching() {
        assert_eq!(
            parse_command("  !guestcall create \n"),
            Some(Command::Create)
        );
        assert_eq!(
            parse_command("\t!guestcall revoke\t"),
            Some(Command::Revoke)
        );
    }

    #[test]
    fn should_match_case_sensitively() {
        assert_eq!(parse_command("!GUESTCALL create"), None);
        assert_eq!(parse_command("!guestcall Create"), None);
        assert_eq!(parse_command("!Guestcall revoke"), None);
    }

    #[test]
    fn should_reject_non_commands_and_prefixes_without_word_boundary() {
        for body in [
            "",
            "hello",
            "hello !guestcall create",
            "!guestcall",
            "!guestcall createx",
            "!guestcall revokee",
            "!guestcall  create",
            "guestcall create",
        ] {
            assert_eq!(parse_command(body), None, "expected {body:?} not to parse");
        }
    }

    #[test]
    fn should_accept_command_followed_by_whitespace_and_arguments() {
        assert_eq!(
            parse_command("!guestcall create please"),
            Some(Command::Create)
        );
        assert_eq!(
            parse_command("!guestcall revoke now"),
            Some(Command::Revoke)
        );
    }
}
