//! Use case: revoke the active guest link for a room and deactivate its guests.

use std::sync::Arc;

use thiserror::Error;

use crate::app::deactivation::deactivate_guest;
use crate::app::ports::{GuestRepository, HomeserverPort, LinkRepository, RepoError};
use crate::domain::ids::RoomId;

/// Errors produced by [`RevokeLink::execute`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum RevokeError {
    /// The room has no active link to revoke.
    #[error("There is no active guest link for this room.")]
    NoActiveLink,
    /// Loading or persisting link or guest state failed.
    #[error("Could not revoke the guest link: {0}")]
    Repo(#[from] RepoError),
}

/// Revokes a room's active link and immediately deactivates all its guests.
pub struct RevokeLink {
    homeserver: Arc<dyn HomeserverPort>,
    links: Arc<dyn LinkRepository>,
    guests: Arc<dyn GuestRepository>,
}

impl RevokeLink {
    /// Creates the use case from its ports.
    pub fn new(
        homeserver: Arc<dyn HomeserverPort>,
        links: Arc<dyn LinkRepository>,
        guests: Arc<dyn GuestRepository>,
    ) -> Self {
        Self {
            homeserver,
            links,
            guests,
        }
    }

    /// Marks the room's active link revoked and deactivates every guest of
    /// that link. Guest deactivation is best-effort per guest: one failure
    /// does not abort the remaining deactivations. Each guest is marked swept
    /// after its deactivation attempt; `mark_swept` failures are warn-logged
    /// and the first one is returned only after every guest was attempted.
    pub async fn execute(&self, room: &RoomId) -> Result<(), RevokeError> {
        let Some(mut link) = self.links.find_active_by_room(room).await? else {
            return Err(RevokeError::NoActiveLink);
        };
        link.revoke();
        self.links.save(&link).await?;
        let guests = self.guests.list_by_link(&link.id).await?;
        let mut first_mark_error: Option<RepoError> = None;
        for guest in &guests {
            deactivate_guest(
                self.homeserver.as_ref(),
                &guest.user,
                &guest.password,
                Some(&guest.token),
            )
            .await;
            if let Err(error) = self.guests.mark_swept(&guest.id).await {
                tracing::warn!(
                    guest_id = %guest.id.0,
                    %error,
                    "could not mark guest swept; continuing with remaining guests"
                );
                if first_mark_error.is_none() {
                    first_mark_error = Some(error);
                }
            }
        }
        if let Some(error) = first_mark_error {
            return Err(error.into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use async_trait::async_trait;
    use chrono::{DateTime, TimeDelta, Utc};

    use super::*;
    use crate::app::ports::{GuestLogin, HomeserverError, RepoError, Whoami};
    use crate::app::testing::{
        Call, FailingMarkSwept, FakeHomeserver, InMemoryGuests, InMemoryLinks, Operation,
    };
    use crate::domain::call::RoomCallState;
    use crate::domain::guest::{Guest, GuestPassword};
    use crate::domain::ids::{
        AccessToken, GuestLocalpart, LinkToken, MatrixUserId, RoomId, SessionId,
    };
    use crate::domain::link::{Link, LinkStatus};

    const TTL: Duration = Duration::from_secs(3_600);

    fn created_at() -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000, 0).expect("valid timestamp should build")
    }

    fn room() -> RoomId {
        RoomId::parse("!room:example.com").expect("valid room id should parse")
    }

    fn other_room() -> RoomId {
        RoomId::parse("!other:example.com").expect("valid room id should parse")
    }

    fn link(raw_room: &RoomId, raw_token: &str) -> Link {
        Link::new(
            raw_room.clone(),
            LinkToken::parse(raw_token).expect("valid link token should parse"),
            created_at(),
            TTL,
            5,
        )
    }

    fn guest(
        owner: &Link,
        raw_session: &str,
        raw_user: &str,
        raw_token: &str,
        raw_password: &str,
        at: DateTime<Utc>,
    ) -> Guest {
        Guest::new(
            owner.id,
            SessionId::parse(raw_session).expect("valid session id should parse"),
            MatrixUserId::parse(raw_user).expect("valid user id should parse"),
            AccessToken::parse(raw_token).expect("valid access token should parse"),
            None,
            GuestPassword::new(raw_password),
            at,
        )
    }

    struct Fixture {
        homeserver: Arc<FakeHomeserver>,
        links: Arc<InMemoryLinks>,
        guests: Arc<InMemoryGuests>,
        use_case: RevokeLink,
    }

    fn fixture() -> Fixture {
        let homeserver = Arc::new(FakeHomeserver::new());
        let links = Arc::new(InMemoryLinks::new());
        let guests = Arc::new(InMemoryGuests::new());
        let use_case = RevokeLink::new(homeserver.clone(), links.clone(), guests.clone());
        Fixture {
            homeserver,
            links,
            guests,
            use_case,
        }
    }

    /// Homeserver wrapper that fails the first `remaining_failures`
    /// deactivations of one guest user, delegating everything else.
    struct FailingDeactivate {
        inner: Arc<FakeHomeserver>,
        user: MatrixUserId,
        remaining_failures: AtomicUsize,
    }

    impl FailingDeactivate {
        fn new(inner: Arc<FakeHomeserver>, user: MatrixUserId, failures: usize) -> Self {
            Self {
                inner,
                user,
                remaining_failures: AtomicUsize::new(failures),
            }
        }
    }

    #[async_trait]
    impl HomeserverPort for FailingDeactivate {
        async fn user_power_level(
            &self,
            room: &RoomId,
            user: &MatrixUserId,
        ) -> Result<i64, HomeserverError> {
            self.inner.user_power_level(room, user).await
        }

        async fn bot_can_invite(&self, room: &RoomId) -> Result<bool, HomeserverError> {
            self.inner.bot_can_invite(room).await
        }

        async fn required_call_member_power_level(
            &self,
            room: &RoomId,
        ) -> Result<i64, HomeserverError> {
            self.inner.required_call_member_power_level(room).await
        }

        async fn power_levels_modification_level(
            &self,
            room: &RoomId,
        ) -> Result<i64, HomeserverError> {
            self.inner.power_levels_modification_level(room).await
        }

        async fn allow_call_member_state(&self, room: &RoomId) -> Result<(), HomeserverError> {
            self.inner.allow_call_member_state(room).await
        }

        async fn bot_power_level(&self, room: &RoomId) -> Result<i64, HomeserverError> {
            self.inner.bot_power_level(room).await
        }

        async fn call_state(&self, room: &RoomId) -> Result<RoomCallState, HomeserverError> {
            self.inner.call_state(room).await
        }

        async fn register_user(
            &self,
            localpart: &GuestLocalpart,
            password: &GuestPassword,
        ) -> Result<MatrixUserId, HomeserverError> {
            self.inner.register_user(localpart, password).await
        }

        async fn invite(&self, room: &RoomId, user: &MatrixUserId) -> Result<(), HomeserverError> {
            self.inner.invite(room, user).await
        }

        async fn join(&self, room: &RoomId, user: &MatrixUserId) -> Result<(), HomeserverError> {
            self.inner.join(room, user).await
        }

        async fn ensure_power_level(
            &self,
            room: &RoomId,
            user: &MatrixUserId,
            min_pl: i64,
        ) -> Result<(), HomeserverError> {
            self.inner.ensure_power_level(room, user, min_pl).await
        }

        async fn login(&self, user: &MatrixUserId) -> Result<GuestLogin, HomeserverError> {
            self.inner.login(user).await
        }

        async fn deactivate(
            &self,
            user: &MatrixUserId,
            token: &AccessToken,
            password: &GuestPassword,
        ) -> Result<(), HomeserverError> {
            let should_fail = user == &self.user
                && self
                    .remaining_failures
                    .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                        remaining.checked_sub(1)
                    })
                    .is_ok();
            if should_fail {
                let failure = HomeserverError::Api {
                    status: 401,
                    body: "M_UNKNOWN_TOKEN".to_owned(),
                };
                self.inner.set_failure(Operation::Deactivate, failure).await;
                let result = self.inner.deactivate(user, token, password).await;
                self.inner.clear_failure(Operation::Deactivate).await;
                return result;
            }
            self.inner.deactivate(user, token, password).await
        }

        async fn whoami(&self, token: &AccessToken) -> Result<Whoami, HomeserverError> {
            self.inner.whoami(token).await
        }

        async fn send_text(&self, room: &RoomId, body: &str) -> Result<(), HomeserverError> {
            self.inner.send_text(room, body).await
        }
    }

    #[tokio::test]
    async fn should_revoke_active_link_and_deactivate_its_guests() {
        // Arrange
        let fx = fixture();
        let target = link(&room(), "link000000000000000001");
        fx.links
            .insert(&target)
            .await
            .expect("link insert should succeed");
        let first = guest(
            &target,
            "sess000000000000000001",
            "@guest_0000000000000001:example.com",
            "stored-token-1",
            "pw-1",
            created_at(),
        );
        let second = guest(
            &target,
            "sess000000000000000002",
            "@guest_0000000000000002:example.com",
            "stored-token-2",
            "pw-2",
            created_at() + TimeDelta::seconds(1),
        );
        fx.guests
            .insert(&first)
            .await
            .expect("guest insert should succeed");
        fx.guests
            .insert(&second)
            .await
            .expect("guest insert should succeed");
        let unrelated = link(&other_room(), "link000000000000000002");
        fx.links
            .insert(&unrelated)
            .await
            .expect("link insert should succeed");
        let unrelated_guest = guest(
            &unrelated,
            "sess000000000000000003",
            "@guest_0000000000000003:example.com",
            "stored-token-3",
            "pw-3",
            created_at(),
        );
        fx.guests
            .insert(&unrelated_guest)
            .await
            .expect("guest insert should succeed");

        // Act
        fx.use_case
            .execute(&room())
            .await
            .expect("revoke should succeed");

        // Assert
        let stored = fx
            .links
            .find_by_token(&target.token)
            .await
            .expect("lookup should succeed")
            .expect("link should remain stored");
        assert_eq!(stored.status, LinkStatus::Revoked);
        assert!(
            fx.links
                .find_active_by_room(&room())
                .await
                .expect("lookup should succeed")
                .is_none()
        );
        assert_eq!(
            fx.homeserver.calls().await,
            vec![
                Call::Deactivate {
                    user: first.user.clone(),
                    token: first.token.clone(),
                    password: first.password.clone(),
                },
                Call::Deactivate {
                    user: second.user.clone(),
                    token: second.token.clone(),
                    password: second.password.clone(),
                },
            ]
        );
        assert_eq!(
            fx.guests
                .count_by_link(&unrelated.id)
                .await
                .expect("count should succeed"),
            1
        );
        assert!(fx.guests.is_swept(&first.id).await);
        assert!(fx.guests.is_swept(&second.id).await);
        assert!(!fx.guests.is_swept(&unrelated_guest.id).await);
    }

    #[tokio::test]
    async fn should_return_no_active_link_when_none() {
        // Arrange
        let fx = fixture();
        let mut revoked = link(&room(), "link000000000000000001");
        revoked.revoke();
        fx.links
            .insert(&revoked)
            .await
            .expect("link insert should succeed");
        let revoked_guest = guest(
            &revoked,
            "sess000000000000000001",
            "@guest_0000000000000001:example.com",
            "stored-token-1",
            "pw-1",
            created_at(),
        );
        fx.guests
            .insert(&revoked_guest)
            .await
            .expect("guest insert should succeed");

        // Act
        let error = fx
            .use_case
            .execute(&room())
            .await
            .expect_err("missing active link should fail");

        // Assert
        assert_eq!(error, RevokeError::NoActiveLink);
        assert!(fx.homeserver.calls().await.is_empty());
        let stored = fx
            .links
            .find_by_token(&revoked.token)
            .await
            .expect("lookup should succeed")
            .expect("revoked link should remain stored");
        assert_eq!(stored.status, LinkStatus::Revoked);
    }

    #[tokio::test]
    async fn should_fallback_to_compensating_login_when_stored_token_deactivate_fails() {
        // Arrange
        let fake = Arc::new(FakeHomeserver::new());
        let links = Arc::new(InMemoryLinks::new());
        let guests = Arc::new(InMemoryGuests::new());
        let target = link(&room(), "link000000000000000001");
        links
            .insert(&target)
            .await
            .expect("link insert should succeed");
        let first = guest(
            &target,
            "sess000000000000000001",
            "@guest_0000000000000001:example.com",
            "stored-token-1",
            "pw-1",
            created_at(),
        );
        let second = guest(
            &target,
            "sess000000000000000002",
            "@guest_0000000000000002:example.com",
            "stored-token-2",
            "pw-2",
            created_at() + TimeDelta::seconds(1),
        );
        guests
            .insert(&first)
            .await
            .expect("guest insert should succeed");
        guests
            .insert(&second)
            .await
            .expect("guest insert should succeed");
        let homeserver = Arc::new(FailingDeactivate::new(fake.clone(), first.user.clone(), 1));
        let use_case = RevokeLink::new(homeserver, links.clone(), guests.clone());

        // Act
        use_case
            .execute(&room())
            .await
            .expect("revoke should succeed despite stale token");

        // Assert
        let fresh_token =
            AccessToken::parse("fake-access-token-1").expect("fake token should parse");
        assert_eq!(
            fake.calls().await,
            vec![
                Call::Deactivate {
                    user: first.user.clone(),
                    token: first.token.clone(),
                    password: first.password.clone(),
                },
                Call::Login {
                    user: first.user.clone(),
                },
                Call::Deactivate {
                    user: first.user.clone(),
                    token: fresh_token,
                    password: first.password.clone(),
                },
                Call::Deactivate {
                    user: second.user.clone(),
                    token: second.token.clone(),
                    password: second.password.clone(),
                },
            ]
        );
    }

    #[tokio::test]
    async fn should_continue_deactivating_remaining_guests_when_one_guests_fallback_fails() {
        // Arrange
        let fake = Arc::new(FakeHomeserver::new());
        let links = Arc::new(InMemoryLinks::new());
        let guests = Arc::new(InMemoryGuests::new());
        let target = link(&room(), "link000000000000000001");
        links
            .insert(&target)
            .await
            .expect("link insert should succeed");
        let first = guest(
            &target,
            "sess000000000000000001",
            "@guest_0000000000000001:example.com",
            "stored-token-1",
            "pw-1",
            created_at(),
        );
        let second = guest(
            &target,
            "sess000000000000000002",
            "@guest_0000000000000002:example.com",
            "stored-token-2",
            "pw-2",
            created_at() + TimeDelta::seconds(1),
        );
        guests
            .insert(&first)
            .await
            .expect("guest insert should succeed");
        guests
            .insert(&second)
            .await
            .expect("guest insert should succeed");
        let homeserver = Arc::new(FailingDeactivate::new(fake.clone(), first.user.clone(), 2));
        let use_case = RevokeLink::new(homeserver, links.clone(), guests.clone());

        // Act
        use_case
            .execute(&room())
            .await
            .expect("revoke should still succeed");

        // Assert
        let fresh_token =
            AccessToken::parse("fake-access-token-1").expect("fake token should parse");
        assert_eq!(
            fake.calls().await,
            vec![
                Call::Deactivate {
                    user: first.user.clone(),
                    token: first.token.clone(),
                    password: first.password.clone(),
                },
                Call::Login {
                    user: first.user.clone(),
                },
                Call::Deactivate {
                    user: first.user.clone(),
                    token: fresh_token,
                    password: first.password.clone(),
                },
                Call::Deactivate {
                    user: second.user.clone(),
                    token: second.token.clone(),
                    password: second.password.clone(),
                },
            ]
        );
        assert!(guests.is_swept(&first.id).await);
        assert!(guests.is_swept(&second.id).await);
    }

    #[tokio::test]
    async fn should_attempt_all_guests_when_mark_swept_fails_midway() {
        // Arrange
        let homeserver = Arc::new(FakeHomeserver::new());
        let links = Arc::new(InMemoryLinks::new());
        let target = link(&room(), "link000000000000000001");
        links
            .insert(&target)
            .await
            .expect("link insert should succeed");
        let first = guest(
            &target,
            "sess000000000000000001",
            "@guest_0000000000000001:example.com",
            "stored-token-1",
            "pw-1",
            created_at(),
        );
        let second = guest(
            &target,
            "sess000000000000000002",
            "@guest_0000000000000002:example.com",
            "stored-token-2",
            "pw-2",
            created_at() + TimeDelta::seconds(1),
        );
        let guests = Arc::new(FailingMarkSwept::new(
            first.id,
            RepoError::Storage("swept write failed".to_owned()),
        ));
        for stored in [&first, &second] {
            guests
                .insert(stored)
                .await
                .expect("guest insert should succeed");
        }
        let use_case = RevokeLink::new(homeserver.clone(), links.clone(), guests.clone());

        // Act
        let error = use_case
            .execute(&room())
            .await
            .expect_err("mark_swept failure should surface after the loop");

        // Assert
        assert_eq!(
            error,
            RevokeError::Repo(RepoError::Storage("swept write failed".to_owned()))
        );
        assert_eq!(
            homeserver.calls().await,
            vec![
                Call::Deactivate {
                    user: first.user.clone(),
                    token: first.token.clone(),
                    password: first.password.clone(),
                },
                Call::Deactivate {
                    user: second.user.clone(),
                    token: second.token.clone(),
                    password: second.password.clone(),
                },
            ]
        );
        assert!(!guests.is_swept(&first.id).await);
        assert!(guests.is_swept(&second.id).await);
    }

    #[test]
    fn revoke_error_exposes_repo_failure() {
        let error: RevokeError = RepoError::Storage("disk full".to_owned()).into();
        assert!(matches!(error, RevokeError::Repo(_)));
    }
}
