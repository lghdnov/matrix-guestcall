//! Use case: join a guest session through an invitation link.
//!
//! The use case validates the link and the room's active call state before
//! reusing the session's existing guest, replacing a dead one, or enforcing
//! the link's guest limit before minting a new guest. Partial mint failures
//! deactivate the registered guest user.

use std::fmt;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use thiserror::Error;

use crate::app::deactivation::deactivate_guest;
use crate::app::ports::{
    Clock, GuestLogin, GuestRepository, HomeserverError, HomeserverPort, LinkRepository, RepoError,
    TokenGenerator, Whoami,
};
use crate::domain::guest::{Guest, GuestPassword};
use crate::domain::ids::{AccessToken, DeviceId, LinkToken, MatrixUserId, RoomId, SessionId};
use crate::domain::link::{Link, LinkUsable};

/// Input of the join-guest use case.
#[derive(Clone, PartialEq, Eq)]
pub struct JoinGuestRequest {
    /// Opaque token from the invitation link; never logged.
    pub link_token: LinkToken,
    /// Browser session requesting the guest; never logged.
    pub session: SessionId,
}

impl fmt::Debug for JoinGuestRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JoinGuestRequest")
            .field("link_token", &"REDACTED")
            .field("session", &"REDACTED")
            .finish()
    }
}

/// Successful join-guest outcome returned to the web client.
#[derive(Clone, PartialEq, Eq)]
pub struct JoinOutcome {
    /// Guest Matrix user to log in as.
    pub user: MatrixUserId,
    /// Room the guest may join.
    pub room: RoomId,
    /// Access token for the guest session; never logged.
    pub token: AccessToken,
    /// Homeserver device bound to the access token.
    pub device_id: DeviceId,
    /// Homeserver client URL the web client connects to.
    pub homeserver: String,
}

impl fmt::Debug for JoinOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JoinOutcome")
            .field("user", &self.user)
            .field("room", &self.room)
            .field("token", &"REDACTED")
            .field("device_id", &self.device_id)
            .field("homeserver", &self.homeserver)
            .finish()
    }
}

/// Errors produced by [`JoinGuest::execute`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum JoinError {
    /// Link is unknown, expired or revoked; callers treat all cases uniformly.
    #[error("This guest link is invalid or has expired.")]
    LinkNotFound,
    /// Link already reached its maximum number of guests.
    #[error("This guest link has reached its guest limit.")]
    GuestLimitReached,
    /// The room has no active call to join.
    #[error("There is no active call in this room right now.")]
    CallNotActive,
    /// The room's power levels do not allow guests to publish call state.
    #[error("This room isn't set up for guest calls yet.")]
    RoomNotConfigured,
    /// Persisting or loading guest state failed.
    #[error("Could not complete the guest join: {0}")]
    Repo(#[from] RepoError),
    /// A homeserver request failed.
    #[error("The homeserver request failed: {0}")]
    Homeserver(#[from] HomeserverError),
}

/// Joins a guest session to an active call through an invitation link.
pub struct JoinGuest {
    homeserver: Arc<dyn HomeserverPort>,
    guests: Arc<dyn GuestRepository>,
    links: Arc<dyn LinkRepository>,
    clock: Arc<dyn Clock>,
    tokens: Arc<dyn TokenGenerator>,
    public_homeserver_url: String,
}

impl JoinGuest {
    /// Creates the use case from its ports and the browser-facing public
    /// homeserver URL returned in [`JoinOutcome::homeserver`].
    pub fn new(
        homeserver: Arc<dyn HomeserverPort>,
        guests: Arc<dyn GuestRepository>,
        links: Arc<dyn LinkRepository>,
        clock: Arc<dyn Clock>,
        tokens: Arc<dyn TokenGenerator>,
        public_homeserver_url: String,
    ) -> Self {
        Self {
            homeserver,
            guests,
            links,
            clock,
            tokens,
            public_homeserver_url,
        }
    }

    /// Validates the link and returns a live guest session, reusing or minting.
    pub async fn execute(&self, request: JoinGuestRequest) -> Result<JoinOutcome, JoinError> {
        let now = self.clock.now();
        let Some(link) = self.links.find_by_token(&request.link_token).await? else {
            return Err(JoinError::LinkNotFound);
        };
        if !matches!(link.is_usable(now), LinkUsable::Yes) {
            return Err(JoinError::LinkNotFound);
        }

        if !self.homeserver.call_state(&link.room).await?.is_active(now) {
            return Err(JoinError::CallNotActive);
        }
        if self
            .homeserver
            .required_call_member_power_level(&link.room)
            .await?
            != 0
        {
            return Err(JoinError::RoomNotConfigured);
        }

        // Reuse and replacement keep the session's existing guest row, so the
        // link's guest limit only gates entirely new guests.
        if let Some(existing) = self
            .guests
            .find_by_session_and_link(&request.session, &link.id)
            .await?
        {
            match self.homeserver.whoami(&existing.token).await {
                Ok(Whoami { user, device_id }) if user == existing.user => {
                    let Some(device_id) = device_id.or_else(|| existing.device_id.clone()) else {
                        return Err(JoinError::Homeserver(HomeserverError::Transport(
                            "guest session is missing its device id".to_owned(),
                        )));
                    };
                    return Ok(self.outcome(
                        &existing.user,
                        &link.room,
                        &existing.token,
                        device_id,
                    ));
                }
                Ok(_) => tracing::info!(
                    guest_user = existing.user.as_str(),
                    "stored guest token resolved to another user; minting a replacement"
                ),
                Err(error) => tracing::info!(
                    guest_user = existing.user.as_str(),
                    %error,
                    "stored guest token is no longer valid; minting a replacement"
                ),
            }
            // The stored token just failed whoami, so deactivation must obtain a
            // fresh token through the stored password before the row is replaced.
            self.deactivate_registered_guest(&existing.user, &existing.password, None)
                .await;
        } else if self.guests.count_by_link(&link.id).await? >= link.max_guests {
            return Err(JoinError::GuestLimitReached);
        }

        let (guest, device_id) = self.mint(&link, &request.session, now).await?;
        Ok(self.outcome(&guest.user, &link.room, &guest.token, device_id))
    }

    fn outcome(
        &self,
        user: &MatrixUserId,
        room: &RoomId,
        token: &AccessToken,
        device_id: DeviceId,
    ) -> JoinOutcome {
        JoinOutcome {
            user: user.clone(),
            room: room.clone(),
            token: token.clone(),
            device_id,
            homeserver: self.public_homeserver_url.clone(),
        }
    }

    async fn mint(
        &self,
        link: &Link,
        session: &SessionId,
        now: DateTime<Utc>,
    ) -> Result<(Guest, DeviceId), JoinError> {
        let localpart = self.tokens.guest_localpart();
        let password = self.tokens.guest_password();
        let user = self.homeserver.register_user(&localpart, &password).await?;

        if let Err(error) = self.homeserver.invite(&link.room, &user).await {
            self.deactivate_registered_guest(&user, &password, None)
                .await;
            return Err(error.into());
        }
        if let Err(error) = self.homeserver.join(&link.room, &user).await {
            self.deactivate_registered_guest(&user, &password, None)
                .await;
            return Err(error.into());
        }
        let GuestLogin { token, device_id } = match self.homeserver.login(&user).await {
            Ok(login) => login,
            Err(error) => {
                self.deactivate_registered_guest(&user, &password, None)
                    .await;
                return Err(error.into());
            }
        };

        let guest = Guest::new(
            link.id,
            session.clone(),
            user.clone(),
            token.clone(),
            Some(device_id.clone()),
            password.clone(),
            now,
        );
        if let Err(error) = self.guests.insert(&guest).await {
            self.deactivate_registered_guest(&user, &password, Some(&token))
                .await;
            return Err(JoinError::Repo(error));
        }
        Ok((guest, device_id))
    }

    /// Best-effort compensation for a guest user registered during a failed mint.
    ///
    /// Deactivation requires the guest's own access token and password. When
    /// no token is held yet (failure before `login` or during `login`), a
    /// compensating `login` is attempted first. If that login fails, the
    /// registered user cannot be deactivated; the residual is logged and the
    /// original error is still returned.
    async fn deactivate_registered_guest(
        &self,
        user: &MatrixUserId,
        password: &GuestPassword,
        known_token: Option<&AccessToken>,
    ) {
        deactivate_guest(self.homeserver.as_ref(), user, password, known_token).await;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use async_trait::async_trait;
    use chrono::{DateTime, TimeDelta, Utc};

    use super::*;
    use crate::app::ports::{GuestRepository, HomeserverError, RepoError, Whoami};
    use crate::app::testing::{
        Call, FakeClock, FakeHomeserver, FakeTokenGenerator, InMemoryGuests, InMemoryLinks,
        Operation,
    };
    use crate::domain::call::RoomCallState;
    use crate::domain::guest::{Guest, GuestId, GuestPassword};
    use crate::domain::ids::{
        AccessToken, DeviceId, GuestLocalpart, LinkToken, MatrixUserId, RoomId, SessionId,
    };
    use crate::domain::link::{Link, LinkId};

    const TTL: Duration = Duration::from_secs(3_600);
    const MAX_GUESTS: u32 = 5;
    const HOMESERVER_URL: &str = "https://matrix.example.com";
    const LINK_TOKEN: &str = "link000000000000000001";
    const SESSION: &str = "sess000000000000000001";

    fn created_at() -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000, 0).expect("valid timestamp should build")
    }

    fn room() -> RoomId {
        RoomId::parse("!room:example.com").expect("valid room id should parse")
    }

    fn user(raw: &str) -> MatrixUserId {
        MatrixUserId::parse(raw).expect("valid user id should parse")
    }

    fn token(raw: &str) -> AccessToken {
        AccessToken::parse(raw).expect("valid access token should parse")
    }

    fn device(raw: &str) -> DeviceId {
        DeviceId::parse(raw).expect("valid device id should parse")
    }

    fn session() -> SessionId {
        SessionId::parse(SESSION).expect("valid session id should parse")
    }

    fn link_token() -> LinkToken {
        LinkToken::parse(LINK_TOKEN).expect("valid link token should parse")
    }

    fn minted_user() -> MatrixUserId {
        user("@guest_0000000000000001:example.com")
    }

    fn minted_localpart() -> GuestLocalpart {
        GuestLocalpart::parse("guest_0000000000000001").expect("valid guest localpart should parse")
    }

    fn minted_password() -> GuestPassword {
        GuestPassword::new("fake-guest-password-1")
    }

    fn link() -> Link {
        Link::new(room(), link_token(), created_at(), TTL, MAX_GUESTS)
    }

    fn request() -> JoinGuestRequest {
        JoinGuestRequest {
            link_token: link_token(),
            session: session(),
        }
    }

    struct Fixture {
        homeserver: Arc<FakeHomeserver>,
        links: Arc<InMemoryLinks>,
        guests: Arc<InMemoryGuests>,
        clock: Arc<FakeClock>,
        use_case: JoinGuest,
    }

    async fn fixture() -> Fixture {
        let homeserver = Arc::new(FakeHomeserver::new());
        let guests = Arc::new(InMemoryGuests::new());
        let links = Arc::new(InMemoryLinks::new());
        let clock = Arc::new(FakeClock::new(created_at()));
        let tokens = Arc::new(FakeTokenGenerator::new());
        homeserver
            .set_required_call_member_power_level(&room(), 0)
            .await;
        let use_case = JoinGuest::new(
            homeserver.clone(),
            guests.clone(),
            links.clone(),
            clock.clone(),
            tokens,
            HOMESERVER_URL.to_owned(),
        );
        Fixture {
            homeserver,
            links,
            guests,
            clock,
            use_case,
        }
    }

    fn stored_guest(
        link: &Link,
        raw_session: &str,
        raw_user: &str,
        raw_token: &str,
        password: &str,
    ) -> Guest {
        Guest::new(
            link.id,
            SessionId::parse(raw_session).expect("valid session id should parse"),
            user(raw_user),
            token(raw_token),
            None,
            GuestPassword::new(password),
            created_at(),
        )
    }

    #[tokio::test]
    async fn should_create_guest_when_link_valid_and_call_active() {
        // Arrange
        let fx = fixture().await;
        let link = link();
        fx.links
            .insert(&link)
            .await
            .expect("link insert should succeed");

        // Act
        let outcome = fx
            .use_case
            .execute(request())
            .await
            .expect("join should succeed");

        // Assert
        let rendered_outcome = format!("{outcome:?}");
        assert!(!rendered_outcome.contains("fake-access-token-1"));
        assert!(rendered_outcome.contains("REDACTED"));
        let rendered_request = format!("{:?}", request());
        assert!(!rendered_request.contains(LINK_TOKEN));
        assert!(!rendered_request.contains(SESSION));
        assert!(rendered_request.contains("REDACTED"));
        assert_eq!(outcome.user, minted_user());
        assert_eq!(outcome.room, room());
        assert_eq!(outcome.token, token("fake-access-token-1"));
        assert_eq!(outcome.device_id, device("fake-device-1"));
        assert_eq!(outcome.homeserver, HOMESERVER_URL);
        assert_eq!(
            fx.homeserver.calls().await,
            vec![
                Call::CallState { room: room() },
                Call::RequiredCallMemberPowerLevel { room: room() },
                Call::RegisterUser {
                    localpart: minted_localpart(),
                    password: minted_password(),
                },
                Call::Invite {
                    room: room(),
                    user: minted_user(),
                },
                Call::Join {
                    room: room(),
                    user: minted_user(),
                },
                Call::Login {
                    user: minted_user(),
                },
            ]
        );

        let stored = fx
            .guests
            .find_by_session_and_link(&session(), &link.id)
            .await
            .expect("lookup should succeed")
            .expect("guest should be stored");
        assert_eq!(stored.link, link.id);
        assert_eq!(stored.session, session());
        assert_eq!(stored.user, minted_user());
        assert_eq!(stored.token, token("fake-access-token-1"));
        assert_eq!(stored.device_id, Some(device("fake-device-1")));
        assert_eq!(stored.password, minted_password());
        assert_eq!(stored.created_at, created_at());
        assert_eq!(
            fx.guests
                .count_by_link(&link.id)
                .await
                .expect("count should succeed"),
            1
        );
    }

    #[tokio::test]
    async fn should_not_elevate_guests_anymore() {
        // Arrange
        let fx = fixture().await;
        let link = link();
        fx.links
            .insert(&link)
            .await
            .expect("link insert should succeed");

        // Act
        fx.use_case
            .execute(request())
            .await
            .expect("join should succeed");

        // Assert
        let calls = fx.homeserver.calls().await;
        assert_eq!(
            calls,
            vec![
                Call::CallState { room: room() },
                Call::RequiredCallMemberPowerLevel { room: room() },
                Call::RegisterUser {
                    localpart: minted_localpart(),
                    password: minted_password(),
                },
                Call::Invite {
                    room: room(),
                    user: minted_user(),
                },
                Call::Join {
                    room: room(),
                    user: minted_user(),
                },
                Call::Login {
                    user: minted_user(),
                },
            ]
        );
        assert!(
            !calls
                .iter()
                .any(|call| matches!(call, Call::EnsurePowerLevel { .. })),
            "mint flow must not elevate guest power levels: {calls:?}"
        );
    }

    #[tokio::test]
    async fn should_not_mint_guest_when_room_not_configured() {
        // Arrange
        let fx = fixture().await;
        let link = link();
        fx.links
            .insert(&link)
            .await
            .expect("link insert should succeed");
        fx.homeserver
            .set_required_call_member_power_level(&room(), 50)
            .await;

        // Act
        let error = fx
            .use_case
            .execute(request())
            .await
            .expect_err("unconfigured room should reject guest");

        // Assert
        assert_eq!(error, JoinError::RoomNotConfigured);
        let calls = fx.homeserver.calls().await;
        assert_eq!(
            calls,
            vec![
                Call::CallState { room: room() },
                Call::RequiredCallMemberPowerLevel { room: room() },
            ]
        );
        assert!(
            !calls.iter().any(|call| matches!(
                call,
                Call::RegisterUser { .. } | Call::Invite { .. } | Call::Join { .. }
            )),
            "unconfigured room must not mint or mutate membership: {calls:?}"
        );
        assert_eq!(
            fx.guests
                .count_by_link(&link.id)
                .await
                .expect("count should succeed"),
            0
        );
    }

    #[tokio::test]
    async fn should_reuse_existing_guest_for_same_session_and_link() {
        // Arrange
        let fx = fixture().await;
        let link = link();
        fx.links
            .insert(&link)
            .await
            .expect("link insert should succeed");
        let first = fx
            .use_case
            .execute(request())
            .await
            .expect("first join should succeed");

        // Act
        let second = fx
            .use_case
            .execute(request())
            .await
            .expect("second join should succeed");

        // Assert
        assert_eq!(second, first);
        assert_eq!(
            fx.guests
                .count_by_link(&link.id)
                .await
                .expect("count should succeed"),
            1
        );
        let calls = fx.homeserver.calls().await;
        assert!(
            matches!(
                calls.as_slice(),
                [
                    Call::CallState { room: r0 },
                    Call::RequiredCallMemberPowerLevel { .. },
                    Call::RegisterUser { .. },
                    Call::Invite { .. },
                    Call::Join { .. },
                    Call::Login { .. },
                    Call::CallState { room: r1 },
                    Call::RequiredCallMemberPowerLevel { .. },
                    Call::Whoami { token: t },
                ] if r0 == &room() && r1 == &room() && t == &token("fake-access-token-1")
            ),
            "reuse should only add call_state and whoami after the original mint: {calls:?}"
        );
    }

    #[tokio::test]
    async fn should_return_link_not_found_for_expired_and_revoked_link() {
        // Arrange: expired link
        let fx = fixture().await;
        let expired = link();
        fx.links
            .insert(&expired)
            .await
            .expect("link insert should succeed");
        fx.clock.advance(TimeDelta::seconds(3_600));

        // Act
        let error = fx
            .use_case
            .execute(request())
            .await
            .expect_err("expired link should be rejected");

        // Assert
        assert_eq!(error, JoinError::LinkNotFound);
        assert!(fx.homeserver.calls().await.is_empty());
        assert_eq!(
            fx.guests
                .count_by_link(&expired.id)
                .await
                .expect("count should succeed"),
            0
        );

        // Arrange: revoked link
        let fx = fixture().await;
        let mut revoked = link();
        revoked.revoke();
        fx.links
            .insert(&revoked)
            .await
            .expect("link insert should succeed");

        // Act
        let error = fx
            .use_case
            .execute(request())
            .await
            .expect_err("revoked link should be rejected");

        // Assert
        assert_eq!(error, JoinError::LinkNotFound);
        assert!(fx.homeserver.calls().await.is_empty());
        assert_eq!(
            fx.guests
                .count_by_link(&revoked.id)
                .await
                .expect("count should succeed"),
            0
        );
    }

    #[tokio::test]
    async fn should_return_guest_limit_when_max_reached() {
        // Arrange
        let fx = fixture().await;
        let limited = Link::new(room(), link_token(), created_at(), TTL, 2);
        fx.links
            .insert(&limited)
            .await
            .expect("link insert should succeed");
        for (raw_session, raw_user, raw_token) in [
            (
                "sess000000000000000002",
                "@guest_0000000000000002:example.com",
                "token-2",
            ),
            (
                "sess000000000000000003",
                "@guest_0000000000000003:example.com",
                "token-3",
            ),
        ] {
            let guest = stored_guest(&limited, raw_session, raw_user, raw_token, "pw");
            fx.guests
                .insert(&guest)
                .await
                .expect("guest insert should succeed");
        }

        // Act
        let error = fx
            .use_case
            .execute(request())
            .await
            .expect_err("full link should reject new guest");

        // Assert
        assert_eq!(error, JoinError::GuestLimitReached);
        assert_eq!(
            fx.homeserver.calls().await,
            vec![
                Call::CallState { room: room() },
                Call::RequiredCallMemberPowerLevel { room: room() },
            ]
        );
        assert_eq!(
            fx.guests
                .count_by_link(&limited.id)
                .await
                .expect("count should succeed"),
            2
        );
    }

    #[tokio::test]
    async fn should_return_call_not_active_when_state_empty() {
        // Arrange
        let fx = fixture().await;
        let link = link();
        fx.links
            .insert(&link)
            .await
            .expect("link insert should succeed");
        fx.homeserver
            .set_call_state(
                &room(),
                RoomCallState {
                    memberships: vec![],
                },
            )
            .await;

        // Act
        let error = fx
            .use_case
            .execute(request())
            .await
            .expect_err("inactive call should reject guest");

        // Assert
        assert_eq!(error, JoinError::CallNotActive);
        assert_eq!(
            fx.homeserver.calls().await,
            vec![Call::CallState { room: room() }]
        );
        assert_eq!(
            fx.guests
                .count_by_link(&link.id)
                .await
                .expect("count should succeed"),
            0
        );
    }

    #[tokio::test]
    async fn should_deactivate_user_and_fail_when_invite_fails() {
        // Arrange
        let fx = fixture().await;
        let link = link();
        fx.links
            .insert(&link)
            .await
            .expect("link insert should succeed");
        let failure = HomeserverError::Api {
            status: 403,
            body: "M_FORBIDDEN".to_owned(),
        };
        fx.homeserver
            .set_failure(Operation::Invite, failure.clone())
            .await;

        // Act
        let error = fx
            .use_case
            .execute(request())
            .await
            .expect_err("invite failure should fail join");

        // Assert
        assert_eq!(error, JoinError::Homeserver(failure));
        assert_eq!(
            fx.homeserver.calls().await,
            vec![
                Call::CallState { room: room() },
                Call::RequiredCallMemberPowerLevel { room: room() },
                Call::RegisterUser {
                    localpart: minted_localpart(),
                    password: minted_password(),
                },
                Call::Invite {
                    room: room(),
                    user: minted_user(),
                },
                Call::Login {
                    user: minted_user(),
                },
                Call::Deactivate {
                    user: minted_user(),
                    token: token("fake-access-token-1"),
                    password: minted_password(),
                },
            ]
        );
        assert_eq!(
            fx.guests
                .count_by_link(&link.id)
                .await
                .expect("count should succeed"),
            0
        );
        assert!(
            fx.guests
                .find_by_session_and_link(&session(), &link.id)
                .await
                .expect("lookup should succeed")
                .is_none()
        );
    }

    #[tokio::test]
    async fn should_reuse_guest_on_full_link_without_limit_error() {
        // Arrange
        let fx = fixture().await;
        let full_link = Link::new(room(), link_token(), created_at(), TTL, 1);
        fx.links
            .insert(&full_link)
            .await
            .expect("link insert should succeed");
        let stored_user = user("@guest_0123456789abcdef:example.com");
        let stored_token = token("stored-access-token");
        let stored = Guest::new(
            full_link.id,
            session(),
            stored_user.clone(),
            stored_token.clone(),
            None,
            GuestPassword::new("stored-password"),
            created_at(),
        );
        fx.guests
            .insert(&stored)
            .await
            .expect("guest insert should succeed");
        fx.homeserver
            .script_whoami(
                &stored_token,
                Ok(Whoami {
                    user: stored_user.clone(),
                    device_id: Some(device("whoami-device")),
                }),
            )
            .await;

        // Act
        let outcome = fx
            .use_case
            .execute(request())
            .await
            .expect("reuse on a full link should succeed");

        // Assert
        assert_eq!(outcome.user, stored_user);
        assert_eq!(outcome.room, room());
        assert_eq!(outcome.token, stored_token);
        assert_eq!(outcome.device_id, device("whoami-device"));
        assert_eq!(outcome.homeserver, HOMESERVER_URL);
        let calls = fx.homeserver.calls().await;
        assert!(
            matches!(
                calls.as_slice(),
                [
                    Call::CallState { room: r },
                    Call::RequiredCallMemberPowerLevel { room: r2 },
                    Call::Whoami { token: t },
                ] if r == &room() && r2 == &room() && t == &stored_token
            ),
            "reuse on a full link must not mint or check the limit: {calls:?}"
        );
        assert_eq!(
            fx.guests
                .count_by_link(&full_link.id)
                .await
                .expect("count should succeed"),
            1
        );
    }

    #[tokio::test]
    async fn should_reuse_guest_with_stored_device_id_when_whoami_omits_it() {
        // Arrange
        let fx = fixture().await;
        let link = link();
        fx.links
            .insert(&link)
            .await
            .expect("link insert should succeed");
        let stored_user = user("@guest_0123456789abcdef:example.com");
        let stored_token = token("stored-access-token");
        let stored = Guest::new(
            link.id,
            session(),
            stored_user.clone(),
            stored_token.clone(),
            Some(device("stored-device")),
            GuestPassword::new("stored-password"),
            created_at(),
        );
        fx.guests
            .insert(&stored)
            .await
            .expect("guest insert should succeed");
        fx.homeserver
            .script_whoami(
                &stored_token,
                Ok(Whoami {
                    user: stored_user.clone(),
                    device_id: None,
                }),
            )
            .await;

        // Act
        let outcome = fx
            .use_case
            .execute(request())
            .await
            .expect("reuse with stored device should succeed");

        // Assert
        assert_eq!(outcome.user, stored_user);
        assert_eq!(outcome.token, stored_token);
        assert_eq!(outcome.device_id, device("stored-device"));
    }

    #[tokio::test]
    async fn should_fail_when_reused_guest_has_no_device_id_anywhere() {
        // Arrange
        let fx = fixture().await;
        let link = link();
        fx.links
            .insert(&link)
            .await
            .expect("link insert should succeed");
        let stored_user = user("@guest_0123456789abcdef:example.com");
        let stored_token = token("stored-access-token");
        let stored = Guest::new(
            link.id,
            session(),
            stored_user.clone(),
            stored_token.clone(),
            None,
            GuestPassword::new("stored-password"),
            created_at(),
        );
        fx.guests
            .insert(&stored)
            .await
            .expect("guest insert should succeed");
        fx.homeserver
            .script_whoami(
                &stored_token,
                Ok(Whoami {
                    user: stored_user,
                    device_id: None,
                }),
            )
            .await;

        // Act
        let error = fx
            .use_case
            .execute(request())
            .await
            .expect_err("missing device id should fail");

        // Assert
        assert!(matches!(error, JoinError::Homeserver(_)));
    }

    #[tokio::test]
    async fn should_mint_replacement_on_full_link_when_token_dead() {
        // Arrange
        let fx = fixture().await;
        let full_link = Link::new(room(), link_token(), created_at(), TTL, 1);
        fx.links
            .insert(&full_link)
            .await
            .expect("link insert should succeed");
        let stale_user = user("@guest_0123456789abcdef:example.com");
        let stale_token = token("dead-access-token");
        let stale_password = GuestPassword::new("old-password");
        let stale = Guest::new(
            full_link.id,
            session(),
            stale_user.clone(),
            stale_token.clone(),
            None,
            stale_password.clone(),
            created_at(),
        );
        fx.guests
            .insert(&stale)
            .await
            .expect("guest insert should succeed");
        fx.homeserver
            .script_whoami(
                &stale_token,
                Err(HomeserverError::Api {
                    status: 401,
                    body: "M_UNKNOWN_TOKEN".to_owned(),
                }),
            )
            .await;

        // Act
        let outcome = fx
            .use_case
            .execute(request())
            .await
            .expect("replacement on a full link should succeed");

        // Assert
        assert_eq!(outcome.user, minted_user());
        assert_eq!(outcome.room, room());
        assert_eq!(outcome.token, token("fake-access-token-2"));
        assert_eq!(outcome.device_id, device("fake-device-2"));
        assert_eq!(outcome.homeserver, HOMESERVER_URL);
        assert_eq!(
            fx.homeserver.calls().await,
            vec![
                Call::CallState { room: room() },
                Call::RequiredCallMemberPowerLevel { room: room() },
                Call::Whoami {
                    token: stale_token.clone(),
                },
                Call::Login {
                    user: stale_user.clone(),
                },
                Call::Deactivate {
                    user: stale_user,
                    token: token("fake-access-token-1"),
                    password: stale_password,
                },
                Call::RegisterUser {
                    localpart: minted_localpart(),
                    password: minted_password(),
                },
                Call::Invite {
                    room: room(),
                    user: minted_user(),
                },
                Call::Join {
                    room: room(),
                    user: minted_user(),
                },
                Call::Login {
                    user: minted_user(),
                },
            ]
        );
        let stored = fx
            .guests
            .find_by_session_and_link(&session(), &full_link.id)
            .await
            .expect("lookup should succeed")
            .expect("replacement should be stored");
        assert_eq!(stored.user, minted_user());
        assert_eq!(stored.token, token("fake-access-token-2"));
        assert_eq!(stored.device_id, Some(device("fake-device-2")));
        assert_eq!(stored.password, minted_password());
        assert_eq!(
            fx.guests
                .count_by_link(&full_link.id)
                .await
                .expect("count should succeed"),
            1
        );
    }

    #[tokio::test]
    async fn should_mint_replacement_guest_when_stored_token_is_dead() {
        // Arrange
        let fx = fixture().await;
        let link = link();
        fx.links
            .insert(&link)
            .await
            .expect("link insert should succeed");
        let stale_user = user("@guest_0123456789abcdef:example.com");
        let stale_token = token("dead-access-token");
        let stale_password = GuestPassword::new("old-password");
        let stale = Guest::new(
            link.id,
            session(),
            stale_user.clone(),
            stale_token.clone(),
            None,
            stale_password.clone(),
            created_at(),
        );
        fx.guests
            .insert(&stale)
            .await
            .expect("guest insert should succeed");
        fx.homeserver
            .script_whoami(
                &stale_token,
                Err(HomeserverError::Api {
                    status: 401,
                    body: "M_UNKNOWN_TOKEN".to_owned(),
                }),
            )
            .await;

        // Act
        let outcome = fx
            .use_case
            .execute(request())
            .await
            .expect("replacement mint should succeed");

        // Assert
        assert_eq!(outcome.user, minted_user());
        assert_eq!(outcome.room, room());
        assert_eq!(outcome.token, token("fake-access-token-2"));
        assert_eq!(outcome.device_id, device("fake-device-2"));
        assert_eq!(outcome.homeserver, HOMESERVER_URL);
        assert_eq!(
            fx.homeserver.calls().await,
            vec![
                Call::CallState { room: room() },
                Call::RequiredCallMemberPowerLevel { room: room() },
                Call::Whoami {
                    token: stale_token.clone(),
                },
                Call::Login {
                    user: stale_user.clone(),
                },
                Call::Deactivate {
                    user: stale_user,
                    token: token("fake-access-token-1"),
                    password: stale_password,
                },
                Call::RegisterUser {
                    localpart: minted_localpart(),
                    password: minted_password(),
                },
                Call::Invite {
                    room: room(),
                    user: minted_user(),
                },
                Call::Join {
                    room: room(),
                    user: minted_user(),
                },
                Call::Login {
                    user: minted_user(),
                },
            ]
        );
        let stored = fx
            .guests
            .find_by_session_and_link(&session(), &link.id)
            .await
            .expect("lookup should succeed")
            .expect("replacement should be stored");
        assert_eq!(stored.user, minted_user());
        assert_eq!(stored.token, token("fake-access-token-2"));
        assert_eq!(stored.password, minted_password());
        assert_eq!(
            fx.guests
                .count_by_link(&link.id)
                .await
                .expect("count should succeed"),
            1
        );
    }

    #[tokio::test]
    async fn should_mint_replacement_guest_when_stored_token_resolves_to_other_user() {
        // Arrange
        let fx = fixture().await;
        let link = link();
        fx.links
            .insert(&link)
            .await
            .expect("link insert should succeed");
        let stale_user = user("@guest_0123456789abcdef:example.com");
        let stale_token = token("reassigned-access-token");
        let stale_password = GuestPassword::new("old-password");
        let stale = Guest::new(
            link.id,
            session(),
            stale_user.clone(),
            stale_token.clone(),
            None,
            stale_password.clone(),
            created_at(),
        );
        fx.guests
            .insert(&stale)
            .await
            .expect("guest insert should succeed");
        let other_user = user("@guest_fedcba9876543210:example.com");
        fx.homeserver
            .script_whoami(
                &stale_token,
                Ok(Whoami {
                    user: other_user,
                    device_id: None,
                }),
            )
            .await;

        // Act
        let outcome = fx
            .use_case
            .execute(request())
            .await
            .expect("replacement mint should succeed");

        // Assert
        assert_eq!(outcome.user, minted_user());
        assert_eq!(outcome.token, token("fake-access-token-2"));
        assert_eq!(
            fx.homeserver.calls().await,
            vec![
                Call::CallState { room: room() },
                Call::RequiredCallMemberPowerLevel { room: room() },
                Call::Whoami {
                    token: stale_token.clone(),
                },
                Call::Login {
                    user: stale_user.clone(),
                },
                Call::Deactivate {
                    user: stale_user,
                    token: token("fake-access-token-1"),
                    password: stale_password,
                },
                Call::RegisterUser {
                    localpart: minted_localpart(),
                    password: minted_password(),
                },
                Call::Invite {
                    room: room(),
                    user: minted_user(),
                },
                Call::Join {
                    room: room(),
                    user: minted_user(),
                },
                Call::Login {
                    user: minted_user(),
                },
            ]
        );
        let stored = fx
            .guests
            .find_by_session_and_link(&session(), &link.id)
            .await
            .expect("lookup should succeed")
            .expect("replacement should be stored");
        assert_eq!(stored.user, minted_user());
        assert_eq!(stored.token, token("fake-access-token-2"));
        assert_eq!(
            fx.guests
                .count_by_link(&link.id)
                .await
                .expect("count should succeed"),
            1
        );
    }

    struct RejectingGuests {
        inner: InMemoryGuests,
    }

    #[async_trait]
    impl GuestRepository for RejectingGuests {
        async fn insert(&self, _guest: &Guest) -> Result<(), RepoError> {
            Err(RepoError::Storage("disk full".to_owned()))
        }

        async fn find_by_session_and_link(
            &self,
            session: &SessionId,
            link: &LinkId,
        ) -> Result<Option<Guest>, RepoError> {
            self.inner.find_by_session_and_link(session, link).await
        }

        async fn count_by_link(&self, link: &LinkId) -> Result<u32, RepoError> {
            self.inner.count_by_link(link).await
        }

        async fn list_by_link(&self, link: &LinkId) -> Result<Vec<Guest>, RepoError> {
            self.inner.list_by_link(link).await
        }

        async fn mark_swept(&self, guest: &GuestId) -> Result<(), RepoError> {
            self.inner.mark_swept(guest).await
        }
    }

    #[tokio::test]
    async fn should_deactivate_minted_user_when_guest_insert_fails() {
        // Arrange
        let homeserver = Arc::new(FakeHomeserver::new());
        let guests = Arc::new(RejectingGuests {
            inner: InMemoryGuests::new(),
        });
        let links = Arc::new(InMemoryLinks::new());
        let clock = Arc::new(FakeClock::new(created_at()));
        let tokens = Arc::new(FakeTokenGenerator::new());
        let use_case = JoinGuest::new(
            homeserver.clone(),
            guests.clone(),
            links.clone(),
            clock,
            tokens,
            HOMESERVER_URL.to_owned(),
        );
        let link = link();
        links
            .insert(&link)
            .await
            .expect("link insert should succeed");
        homeserver
            .set_required_call_member_power_level(&room(), 0)
            .await;

        // Act
        let error = use_case
            .execute(request())
            .await
            .expect_err("insert failure should fail join");

        // Assert
        assert!(matches!(
            error,
            JoinError::Repo(RepoError::Storage(ref reason)) if reason == "disk full"
        ));
        let calls = homeserver.calls().await;
        assert!(
            matches!(
                calls.as_slice(),
                [
                    Call::CallState { .. },
                    Call::RequiredCallMemberPowerLevel { .. },
                    Call::RegisterUser { .. },
                    Call::Invite { .. },
                    Call::Join { .. },
                    Call::Login { .. },
                    Call::Deactivate { user, token: t, .. },
                ] if user == &minted_user() && t == &token("fake-access-token-1")
            ),
            "insert failure should deactivate with the minted login token: {calls:?}"
        );
        assert_eq!(
            guests
                .count_by_link(&link.id)
                .await
                .expect("count should succeed"),
            0
        );
    }
}
