//! Guest entity.

use std::fmt;

use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::domain::ids::{AccessToken, DeviceId, MatrixUserId, SessionId};
use crate::domain::link::LinkId;

/// Unique identifier of a guest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GuestId(pub Uuid);

/// Secret password registered for a guest Matrix user.
///
/// The value is redacted from `Debug`; callers must explicitly use
/// [`GuestPassword::expose_secret`] when handing it to the homeserver.
#[derive(Clone, PartialEq, Eq)]
pub struct GuestPassword(String);

impl GuestPassword {
    /// Wraps a generated secret password.
    pub fn new(secret: impl Into<String>) -> Self {
        Self(secret.into())
    }

    /// Returns the secret for authentication calls; never log the result.
    pub fn expose_secret(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for GuestPassword {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("GuestPassword").field(&"REDACTED").finish()
    }
}

/// A registered guest user bound to a link and browser session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Guest {
    /// Unique guest identifier.
    pub id: GuestId,
    /// Link that authorized the guest.
    pub link: LinkId,
    /// Browser session that owns the guest.
    pub session: SessionId,
    /// Guest Matrix user identifier.
    pub user: MatrixUserId,
    /// Access token stored for the session.
    pub token: AccessToken,
    /// Homeserver device bound to the stored access token, when known.
    pub device_id: Option<DeviceId>,
    /// Password registered with the homeserver; never logged.
    pub password: GuestPassword,
    /// Creation timestamp.
    pub created_at: DateTime<Utc>,
}

impl Guest {
    /// Creates a guest with a freshly generated [`GuestId`].
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        link: LinkId,
        session: SessionId,
        user: MatrixUserId,
        token: AccessToken,
        device_id: Option<DeviceId>,
        password: GuestPassword,
        now: DateTime<Utc>,
    ) -> Self {
        Self {
            id: GuestId(Uuid::new_v4()),
            link,
            session,
            user,
            token,
            device_id,
            password,
            created_at: now,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::ids::{AccessToken, DeviceId, MatrixUserId, SessionId};
    use chrono::DateTime;
    use uuid::Uuid;

    #[test]
    fn should_create_guest_with_generated_id_and_redact_password() {
        let link = LinkId(Uuid::from_u128(1));
        let session =
            SessionId::parse("ABCDEFGHIJKLMNOPQRSTUV").expect("valid session id should parse");
        let user = MatrixUserId::parse("@guest_0123456789abcdef:example.com")
            .expect("valid user id should parse");
        let token = AccessToken::parse("syt_token").expect("valid access token should parse");
        let device_id = DeviceId::parse("GUESTDEVICE").expect("valid device id should parse");
        let password = GuestPassword::new("super-secret-password");
        let now = DateTime::from_timestamp(1_700_000_000, 0).expect("valid timestamp should build");

        let guest = Guest::new(
            link,
            session.clone(),
            user.clone(),
            token.clone(),
            Some(device_id.clone()),
            password.clone(),
            now,
        );

        assert_eq!(guest.link, link);
        assert_eq!(guest.session, session);
        assert_eq!(guest.user, user);
        assert_eq!(guest.token, token);
        assert_eq!(guest.device_id, Some(device_id));
        assert_eq!(guest.password, password);
        assert_eq!(guest.created_at, now);
        assert_ne!(guest.id, GuestId(Uuid::from_u128(0)));

        let rendered = format!("{guest:?}");
        assert!(!rendered.contains("super-secret-password"));
        assert!(!rendered.contains("syt_token"));
        assert!(!rendered.contains("ABCDEFGHIJKLMNOPQRSTUV"));
        assert!(rendered.contains("REDACTED"));
    }
}
