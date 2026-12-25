//! Application ports: abstractions for clocks, tokens, storage and the homeserver.

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use rand::RngCore;

use crate::domain::call::RoomCallState;
use crate::domain::error::DomainError;
use crate::domain::guest::{Guest, GuestId, GuestPassword};
use crate::domain::ids::{
    AccessToken, DeviceId, GuestLocalpart, LinkToken, MatrixUserId, RoomId, SessionId,
};
use crate::domain::link::{Link, LinkId};

/// Wall-clock abstraction used by use cases.
#[async_trait]
pub trait Clock: Send + Sync {
    /// Returns the current instant.
    fn now(&self) -> DateTime<Utc>;
}

/// Source of opaque tokens and guest credentials.
pub trait TokenGenerator: Send + Sync {
    /// Generates a 128-bit link token encoded as base64url.
    fn link_token(&self) -> LinkToken;
    /// Generates a 128-bit browser session identifier encoded as base64url.
    fn session_id(&self) -> SessionId;
    /// Generates a `guest_<16 hex>` localpart.
    fn guest_localpart(&self) -> GuestLocalpart;
    /// Generates a 32-byte random password for guest registration.
    fn guest_password(&self) -> GuestPassword;
}

/// Token generator backed by the operating system's cryptographic RNG.
#[derive(Debug, Default, Clone, Copy)]
pub struct RandomTokenGenerator;

impl RandomTokenGenerator {
    /// Creates a generator backed by the OS random source.
    pub fn new() -> Self {
        Self
    }
}

impl TokenGenerator for RandomTokenGenerator {
    fn link_token(&self) -> LinkToken {
        let encoded = URL_SAFE_NO_PAD.encode(random_bytes::<16>());
        parse_generated(LinkToken::parse(&encoded), "link token")
    }

    fn session_id(&self) -> SessionId {
        let encoded = URL_SAFE_NO_PAD.encode(random_bytes::<16>());
        parse_generated(SessionId::parse(&encoded), "session id")
    }

    fn guest_localpart(&self) -> GuestLocalpart {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut localpart = String::with_capacity(22);
        localpart.push_str("guest_");
        for byte in random_bytes::<8>() {
            localpart.push(char::from(HEX[usize::from(byte >> 4)]));
            localpart.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
        parse_generated(GuestLocalpart::parse(&localpart), "guest localpart")
    }

    fn guest_password(&self) -> GuestPassword {
        GuestPassword::new(URL_SAFE_NO_PAD.encode(random_bytes::<32>()))
    }
}

fn random_bytes<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    bytes
}

fn parse_generated<T>(parsed: Result<T, DomainError>, kind: &'static str) -> T {
    match parsed {
        Ok(value) => value,
        Err(error) => {
            unreachable!("generated {kind} always satisfies its shape invariant: {error}")
        }
    }
}

/// Errors produced by persistence adapters.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RepoError {
    /// The underlying storage failed.
    #[error("storage error: {0}")]
    Storage(String),
}

/// Persistence port for invitation links.
#[async_trait]
pub trait LinkRepository: Send + Sync {
    /// Stores a newly created link.
    async fn insert(&self, link: &Link) -> Result<(), RepoError>;
    /// Finds a link by its opaque token.
    async fn find_by_token(&self, token: &LinkToken) -> Result<Option<Link>, RepoError>;
    /// Finds the active (non-revoked) link for a room.
    async fn find_active_by_room(&self, room: &RoomId) -> Result<Option<Link>, RepoError>;
    /// Persists link state changes such as revocation.
    async fn save(&self, link: &Link) -> Result<(), RepoError>;
    /// Lists links that need a sweep at `now`, each with its guests that have
    /// not yet been attempted: expired active links (including those with no
    /// guests) and revoked links that still have unswept guests. The revoked
    /// arm closes the revoke/mint race by catching guests inserted after a
    /// revoke snapshot. Revoked links without unswept guests and links whose
    /// guests were all attempted are omitted.
    async fn expired_with_guests(
        &self,
        now: DateTime<Utc>,
    ) -> Result<Vec<(Link, Vec<Guest>)>, RepoError>;
}

/// Deduplication store for room command events shared by every ingestion path
/// (appservice transactions and the bot sync loop).
#[async_trait]
pub trait CommandEvents: Send + Sync {
    /// Records `event_id` as processed.
    ///
    /// Returns `Ok(true)` on the first sighting and `Ok(false)` when the event
    /// had already been recorded.
    async fn mark_command_seen(&self, event_id: &str) -> Result<bool, RepoError>;
}

/// Persistence port for guests.
#[async_trait]
pub trait GuestRepository: Send + Sync {
    /// Stores a guest, replacing any existing guest for the same link and session.
    async fn insert(&self, guest: &Guest) -> Result<(), RepoError>;
    /// Finds a guest by browser session and link.
    async fn find_by_session_and_link(
        &self,
        session: &SessionId,
        link: &LinkId,
    ) -> Result<Option<Guest>, RepoError>;
    /// Counts guests that joined through a link.
    async fn count_by_link(&self, link: &LinkId) -> Result<u32, RepoError>;
    /// Lists guests that joined through a link.
    async fn list_by_link(&self, link: &LinkId) -> Result<Vec<Guest>, RepoError>;
    /// Marks a guest as attempted by the expiry sweep so later sweeps skip it.
    async fn mark_swept(&self, guest: &GuestId) -> Result<(), RepoError>;
}

/// Result of a homeserver login for a guest user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestLogin {
    /// Access token issued for the guest session.
    pub token: AccessToken,
    /// Homeserver device bound to `token`.
    pub device_id: DeviceId,
}

/// Resolved identity of an access token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Whoami {
    /// User owning the token.
    pub user: MatrixUserId,
    /// Device bound to the token, when the homeserver reports one.
    pub device_id: Option<DeviceId>,
}

/// Errors produced by homeserver adapters.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HomeserverError {
    /// The homeserver returned a non-success response.
    #[error("homeserver returned {status}: {body}")]
    Api { status: u16, body: String },
    /// The homeserver could not be reached or returned an unusable response.
    #[error("homeserver transport error: {0}")]
    Transport(String),
}

/// Matrix homeserver operations needed by the application.
#[async_trait]
pub trait HomeserverPort: Send + Sync {
    /// Returns the power level of a user in a room.
    async fn user_power_level(
        &self,
        room: &RoomId,
        user: &MatrixUserId,
    ) -> Result<i64, HomeserverError>;
    /// Checks whether the bot may invite users to the room.
    async fn bot_can_invite(&self, room: &RoomId) -> Result<bool, HomeserverError>;
    /// Returns the minimum power level needed to publish call-member state in
    /// the room.
    async fn required_call_member_power_level(&self, room: &RoomId)
    -> Result<i64, HomeserverError>;
    /// Returns the power level needed to edit `m.room.power_levels` in the
    /// room, falling back to `state_default` and then 50.
    async fn power_levels_modification_level(&self, room: &RoomId) -> Result<i64, HomeserverError>;
    /// Sets both call-member event overrides to 0 when either still requires
    /// a positive power level, preserving every other power levels field.
    async fn allow_call_member_state(&self, room: &RoomId) -> Result<(), HomeserverError>;
    /// Returns the bot's own power level in the room.
    async fn bot_power_level(&self, room: &RoomId) -> Result<i64, HomeserverError>;
    /// Reads the room's current call membership state.
    async fn call_state(&self, room: &RoomId) -> Result<RoomCallState, HomeserverError>;
    /// Registers a guest Matrix user with the given localpart and password.
    async fn register_user(
        &self,
        localpart: &GuestLocalpart,
        password: &GuestPassword,
    ) -> Result<MatrixUserId, HomeserverError>;
    /// Invites a guest user to the room.
    async fn invite(&self, room: &RoomId, user: &MatrixUserId) -> Result<(), HomeserverError>;
    /// Joins the room as the guest user.
    async fn join(&self, room: &RoomId, user: &MatrixUserId) -> Result<(), HomeserverError>;
    /// Raises the guest user's power level to at least `min_pl`.
    async fn ensure_power_level(
        &self,
        room: &RoomId,
        user: &MatrixUserId,
        min_pl: i64,
    ) -> Result<(), HomeserverError>;
    /// Logs in as the guest user and returns its access token and device.
    async fn login(&self, user: &MatrixUserId) -> Result<GuestLogin, HomeserverError>;
    /// Logs in as `user`, reusing `device_id` when the homeserver supports it
    /// so the caller keeps a stable device identity across restarts.
    ///
    /// The default implementation ignores `device_id` and delegates to
    /// [`HomeserverPort::login`]. Every real adapter MUST override this method
    /// or persisted device identity will be silently lost on login.
    async fn login_with_device(
        &self,
        user: &MatrixUserId,
        device_id: Option<&DeviceId>,
    ) -> Result<GuestLogin, HomeserverError> {
        let _ = device_id;
        self.login(user).await
    }
    /// Deactivates a guest account using its own token and password.
    async fn deactivate(
        &self,
        user: &MatrixUserId,
        token: &AccessToken,
        password: &GuestPassword,
    ) -> Result<(), HomeserverError>;
    /// Resolves an access token to its user and device.
    async fn whoami(&self, token: &AccessToken) -> Result<Whoami, HomeserverError>;
    /// Sends a plain text message to the room as the bot.
    async fn send_text(&self, room: &RoomId, body: &str) -> Result<(), HomeserverError>;
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn random_token_generator_produces_unique_valid_tokens() {
        let generator = RandomTokenGenerator::new();
        let mut links = HashSet::new();
        let mut sessions = HashSet::new();
        let mut localparts = HashSet::new();
        let mut passwords = HashSet::new();

        for _ in 0..64 {
            let link = generator.link_token();
            assert_eq!(link.as_str().len(), 22);
            assert!(LinkToken::parse(link.as_str()).is_ok());
            assert!(links.insert(link));

            let session = generator.session_id();
            assert_eq!(session.as_str().len(), 22);
            assert!(SessionId::parse(session.as_str()).is_ok());
            assert!(sessions.insert(session));

            let localpart = generator.guest_localpart();
            assert!(localpart.as_str().starts_with("guest_"));
            assert_eq!(localpart.as_str().len(), 22);
            assert!(GuestLocalpart::parse(localpart.as_str()).is_ok());
            assert!(localparts.insert(localpart));

            let password = generator.guest_password();
            assert_eq!(password.expose_secret().len(), 43);
            assert!(passwords.insert(password.expose_secret().to_owned()));
        }

        assert_eq!(links.len(), 64);
        assert_eq!(sessions.len(), 64);
        assert_eq!(localparts.len(), 64);
        assert_eq!(passwords.len(), 64);

        let password = generator.guest_password();
        assert!(format!("{password:?}").contains("REDACTED"));
    }
}
