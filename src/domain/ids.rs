//! Domain identifiers and tokens.
//!
//! Every constructor validates the value's shape and keeps the inner string
//! private, so instances always uphold their invariants.

use std::fmt;

use crate::domain::error::DomainError;

const GUEST_LOCALPART_PREFIX: &str = "guest_";
const GUEST_LOCALPART_HEX_LEN: usize = 16;
const TOKEN_LEN: usize = 22;

/// Matrix room identifier, e.g. `!abc:example.com`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RoomId(String);

impl RoomId {
    /// Parses a room identifier, which must start with `!`.
    pub fn parse(raw: &str) -> Result<Self, DomainError> {
        if !raw.starts_with('!') {
            return Err(DomainError::InvalidId { kind: "room id" });
        }
        Ok(Self(raw.to_owned()))
    }

    /// Returns the underlying room identifier.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Matrix user identifier, e.g. `@alice:example.com`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MatrixUserId(String);

impl MatrixUserId {
    /// Parses a user identifier, which must start with `@` and contain `:`.
    pub fn parse(raw: &str) -> Result<Self, DomainError> {
        let Some(rest) = raw.strip_prefix('@') else {
            return Err(DomainError::InvalidId {
                kind: "matrix user id",
            });
        };
        let Some((localpart, server_name)) = rest.split_once(':') else {
            return Err(DomainError::InvalidId {
                kind: "matrix user id",
            });
        };
        if localpart.is_empty() || server_name.is_empty() {
            return Err(DomainError::InvalidId {
                kind: "matrix user id",
            });
        }
        Ok(Self(raw.to_owned()))
    }

    /// Returns the underlying user identifier.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns the part before the `:` separator.
    pub fn localpart(&self) -> &str {
        self.0
            .strip_prefix('@')
            .and_then(|rest| rest.split_once(':'))
            .map_or("", |(localpart, _)| localpart)
    }

    /// Returns whether the localpart lies in the `guest_<16 hex>` namespace.
    pub fn is_guest_namespace(&self) -> bool {
        is_guest_localpart(self.localpart())
    }
}

/// Localpart of a guest user, matching `guest_<16 lowercase hex chars>`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct GuestLocalpart(String);

impl GuestLocalpart {
    /// Parses a guest localpart.
    pub fn parse(raw: &str) -> Result<Self, DomainError> {
        if !is_guest_localpart(raw) {
            return Err(DomainError::InvalidLocalpart);
        }
        Ok(Self(raw.to_owned()))
    }

    /// Returns the underlying localpart.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Matrix access token issued for a guest session.
///
/// The value is redacted from `Debug`; callers must explicitly use
/// [`AccessToken::as_str`] when sending it to the homeserver.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct AccessToken(String);

impl fmt::Debug for AccessToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("AccessToken").field(&"REDACTED").finish()
    }
}

impl AccessToken {
    /// Parses an access token, which must be non-empty without whitespace or controls.
    pub fn parse(raw: &str) -> Result<Self, DomainError> {
        if raw.is_empty() || raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(DomainError::InvalidToken);
        }
        Ok(Self(raw.to_owned()))
    }

    /// Returns the underlying access token.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Opaque homeserver device identifier issued with a guest login.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DeviceId(String);

impl DeviceId {
    /// Parses a device identifier, which must be non-empty without whitespace or controls.
    pub fn parse(raw: &str) -> Result<Self, DomainError> {
        if raw.is_empty() || raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(DomainError::InvalidToken);
        }
        Ok(Self(raw.to_owned()))
    }

    /// Returns the underlying device identifier.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Opaque 128-bit link token encoded as 22 base64url characters.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LinkToken(String);

impl LinkToken {
    /// Parses a 22-character base64url link token.
    pub fn parse(raw: &str) -> Result<Self, DomainError> {
        parse_base64url_token(raw).map(Self)
    }

    /// Returns the underlying link token.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Opaque 128-bit browser session identifier encoded as 22 base64url characters.
///
/// The value is redacted from `Debug`; callers must explicitly use
/// [`SessionId::as_str`] when addressing the session record.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct SessionId(String);

impl fmt::Debug for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("SessionId").field(&"REDACTED").finish()
    }
}

impl SessionId {
    /// Parses a 22-character base64url session identifier.
    pub fn parse(raw: &str) -> Result<Self, DomainError> {
        parse_base64url_token(raw).map(Self)
    }

    /// Returns the underlying session identifier.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn parse_base64url_token(raw: &str) -> Result<String, DomainError> {
    let valid = raw.len() == TOKEN_LEN
        && raw
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
    if !valid {
        return Err(DomainError::InvalidToken);
    }
    Ok(raw.to_owned())
}

fn is_guest_localpart(raw: &str) -> bool {
    raw.strip_prefix(GUEST_LOCALPART_PREFIX).is_some_and(|hex| {
        hex.len() == GUEST_LOCALPART_HEX_LEN
            && hex
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::error::DomainError;

    #[test]
    fn should_reject_room_id_without_bang() {
        let rejected = RoomId::parse("room:example.com");
        let accepted = RoomId::parse("!room:example.com");

        assert!(matches!(
            rejected,
            Err(DomainError::InvalidId { kind: "room id" })
        ));
        assert_eq!(
            accepted
                .expect("room id with leading bang should parse")
                .as_str(),
            "!room:example.com"
        );
    }

    #[test]
    fn should_reject_user_id_without_domain() {
        let rejected = MatrixUserId::parse("@alice");
        let rejected_empty_domain = MatrixUserId::parse("@alice:");
        let accepted =
            MatrixUserId::parse("@alice:example.com").expect("user id with domain should parse");

        assert!(matches!(
            rejected,
            Err(DomainError::InvalidId {
                kind: "matrix user id"
            })
        ));
        assert!(matches!(
            rejected_empty_domain,
            Err(DomainError::InvalidId {
                kind: "matrix user id"
            })
        ));
        assert_eq!(accepted.as_str(), "@alice:example.com");
        assert_eq!(accepted.localpart(), "alice");
    }

    #[test]
    fn should_reject_short_link_token() {
        let rejected = LinkToken::parse("too-short");
        let rejected_charset = LinkToken::parse("ABCDEFGHIJKLMNOPQRSTU+");
        let accepted = LinkToken::parse("ABCDEFGHIJKLMNOPQRSTUV")
            .expect("22-char base64url token should parse");

        assert!(matches!(rejected, Err(DomainError::InvalidToken)));
        assert!(matches!(rejected_charset, Err(DomainError::InvalidToken)));
        assert_eq!(accepted.as_str(), "ABCDEFGHIJKLMNOPQRSTUV");
    }

    #[test]
    fn should_parse_valid_guest_localpart() {
        let localpart = GuestLocalpart::parse("guest_0123456789abcdef")
            .expect("valid guest localpart should parse");

        assert_eq!(localpart.as_str(), "guest_0123456789abcdef");

        for invalid in [
            "guest_0123456789abcde",
            "guest_0123456789abcdef0",
            "guest_0123456789ABCDEF",
            "guest_0123456789abcdeg",
            "alice",
        ] {
            assert!(
                matches!(
                    GuestLocalpart::parse(invalid),
                    Err(DomainError::InvalidLocalpart)
                ),
                "expected {invalid:?} to be rejected"
            );
        }
    }

    #[test]
    fn should_detect_guest_namespace_user() {
        let guest = MatrixUserId::parse("@guest_0123456789abcdef:example.com")
            .expect("valid guest user id should parse");
        let non_matching_localpart = MatrixUserId::parse("@guest_alice:example.com")
            .expect("valid matrix user id should parse");
        let normal =
            MatrixUserId::parse("@alice:example.com").expect("valid matrix user id should parse");

        assert!(guest.is_guest_namespace());
        assert!(!non_matching_localpart.is_guest_namespace());
        assert!(!normal.is_guest_namespace());
    }

    #[test]
    fn should_validate_session_and_access_tokens() {
        let session =
            SessionId::parse("ABCDEFGHIJKLMNOPQRSTUV").expect("valid session id should parse");
        let access = AccessToken::parse("syt_token").expect("non-empty access token should parse");

        assert_eq!(session.as_str(), "ABCDEFGHIJKLMNOPQRSTUV");
        assert!(matches!(
            SessionId::parse("short"),
            Err(DomainError::InvalidToken)
        ));
        assert_eq!(access.as_str(), "syt_token");
        assert!(matches!(
            AccessToken::parse(""),
            Err(DomainError::InvalidToken)
        ));
    }

    #[test]
    fn should_validate_device_id() {
        let accepted = DeviceId::parse("thGmmuXIXh").expect("valid device id should parse");

        assert_eq!(accepted.as_str(), "thGmmuXIXh");
        assert!(matches!(
            DeviceId::parse(""),
            Err(DomainError::InvalidToken)
        ));
        assert!(matches!(
            DeviceId::parse("has space"),
            Err(DomainError::InvalidToken)
        ));
    }

    #[test]
    fn should_redact_session_and_access_token_in_debug() {
        let session =
            SessionId::parse("ABCDEFGHIJKLMNOPQRSTUV").expect("valid session id should parse");
        let access =
            AccessToken::parse("syt_secret_token").expect("valid access token should parse");

        let rendered_session = format!("{session:?}");
        let rendered_access = format!("{access:?}");

        assert!(rendered_session.contains("REDACTED"));
        assert!(!rendered_session.contains("ABCDEFGHIJKLMNOPQRSTUV"));
        assert!(rendered_access.contains("REDACTED"));
        assert!(!rendered_access.contains("syt_secret_token"));
    }
}
