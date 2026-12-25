//! Use case: sweep expired guest links and deactivate their guests.

use std::sync::Arc;

use chrono::{DateTime, Utc};

use crate::app::deactivation::deactivate_guest;
use crate::app::ports::{GuestRepository, HomeserverPort, LinkRepository, RepoError};

/// Deactivates every guest of every expired link and of revoked links that
/// still have unswept guests.
pub struct DeactivateExpired {
    homeserver: Arc<dyn HomeserverPort>,
    links: Arc<dyn LinkRepository>,
    guests: Arc<dyn GuestRepository>,
}

impl DeactivateExpired {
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

    /// Sweeps links that need cleanup at `now` — expired active links and
    /// revoked links with unswept guests (such as a guest minted concurrently
    /// with a revoke) — deactivates all their unswept guests and returns the
    /// number of links processed. Guest deactivation is best-effort per guest:
    /// one failure does not abort the sweep. Each guest is marked swept after
    /// its deactivation attempt; `mark_swept` failures are warn-logged and the
    /// first one is returned only after every guest was attempted.
    pub async fn execute(&self, now: DateTime<Utc>) -> Result<usize, RepoError> {
        let expired = self.links.expired_with_guests(now).await?;
        let processed_links = expired.len();
        let mut first_mark_error: Option<RepoError> = None;
        for (_, guests) in &expired {
            for guest in guests {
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
        }
        if let Some(error) = first_mark_error {
            return Err(error);
        }
        Ok(processed_links)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use chrono::{DateTime, TimeDelta, Utc};

    use super::*;
    use crate::app::ports::{GuestRepository, HomeserverError, RepoError};
    use crate::app::testing::{
        Call, FailingMarkSwept, FakeHomeserver, InMemoryGuests, InMemoryLinks, Operation,
    };
    use crate::domain::guest::{Guest, GuestPassword};
    use crate::domain::ids::{AccessToken, LinkToken, MatrixUserId, RoomId, SessionId};
    use crate::domain::link::Link;

    fn created_at() -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000, 0).expect("valid timestamp should build")
    }

    fn room(raw: &str) -> RoomId {
        RoomId::parse(raw).expect("valid room id should parse")
    }

    fn link(raw_room: &str, raw_token: &str, at: DateTime<Utc>, ttl_secs: u64) -> Link {
        Link::new(
            room(raw_room),
            LinkToken::parse(raw_token).expect("valid link token should parse"),
            at,
            Duration::from_secs(ttl_secs),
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
        use_case: DeactivateExpired,
    }

    fn fixture() -> Fixture {
        let homeserver = Arc::new(FakeHomeserver::new());
        let guests = Arc::new(InMemoryGuests::new());
        let links = Arc::new(InMemoryLinks::with_guests(&guests));
        let use_case = DeactivateExpired::new(homeserver.clone(), links.clone(), guests.clone());
        Fixture {
            homeserver,
            links,
            guests,
            use_case,
        }
    }

    #[tokio::test]
    async fn should_deactivate_guests_of_expired_links_only() {
        // Arrange
        let fx = fixture();
        let first_expired = link(
            "!expired-a:example.com",
            "link000000000000000001",
            created_at(),
            60,
        );
        let second_expired = link(
            "!expired-b:example.com",
            "link000000000000000002",
            created_at() + TimeDelta::seconds(1),
            60,
        );
        let active = link(
            "!active:example.com",
            "link000000000000000003",
            created_at(),
            3_600,
        );
        for stored in [&first_expired, &second_expired, &active] {
            fx.links
                .insert(stored)
                .await
                .expect("link insert should succeed");
        }
        let first_guest = guest(
            &first_expired,
            "sess000000000000000001",
            "@guest_0000000000000001:example.com",
            "stored-token-1",
            "pw-1",
            created_at(),
        );
        let second_guest = guest(
            &first_expired,
            "sess000000000000000002",
            "@guest_0000000000000002:example.com",
            "stored-token-2",
            "pw-2",
            created_at() + TimeDelta::seconds(1),
        );
        let third_guest = guest(
            &second_expired,
            "sess000000000000000003",
            "@guest_0000000000000003:example.com",
            "stored-token-3",
            "pw-3",
            created_at(),
        );
        let active_guest = guest(
            &active,
            "sess000000000000000004",
            "@guest_0000000000000004:example.com",
            "stored-token-4",
            "pw-4",
            created_at(),
        );
        for stored in [&first_guest, &second_guest, &third_guest, &active_guest] {
            fx.guests
                .insert(stored)
                .await
                .expect("guest insert should succeed");
        }

        // Act
        let processed = fx
            .use_case
            .execute(created_at() + TimeDelta::seconds(600))
            .await
            .expect("sweep should succeed");

        // Assert
        assert_eq!(processed, 2);
        assert_eq!(
            fx.homeserver.calls().await,
            vec![
                Call::Deactivate {
                    user: first_guest.user.clone(),
                    token: first_guest.token.clone(),
                    password: first_guest.password.clone(),
                },
                Call::Deactivate {
                    user: second_guest.user.clone(),
                    token: second_guest.token.clone(),
                    password: second_guest.password.clone(),
                },
                Call::Deactivate {
                    user: third_guest.user.clone(),
                    token: third_guest.token.clone(),
                    password: third_guest.password.clone(),
                },
            ]
        );
        assert!(
            fx.guests
                .find_by_session_and_link(&active_guest.session, &active.id)
                .await
                .expect("lookup should succeed")
                .is_some()
        );
    }

    #[tokio::test]
    async fn should_make_zero_homeserver_calls_on_second_sweep_pass() {
        // Arrange
        let fx = fixture();
        let expired = link(
            "!expired:example.com",
            "link000000000000000001",
            created_at(),
            60,
        );
        fx.links
            .insert(&expired)
            .await
            .expect("link insert should succeed");
        let guests_list = [
            guest(
                &expired,
                "sess000000000000000001",
                "@guest_0000000000000001:example.com",
                "stored-token-1",
                "pw-1",
                created_at(),
            ),
            guest(
                &expired,
                "sess000000000000000002",
                "@guest_0000000000000002:example.com",
                "stored-token-2",
                "pw-2",
                created_at() + TimeDelta::seconds(1),
            ),
        ];
        for stored in &guests_list {
            fx.guests
                .insert(stored)
                .await
                .expect("guest insert should succeed");
        }
        let now = created_at() + TimeDelta::seconds(600);

        // Act
        let first = fx
            .use_case
            .execute(now)
            .await
            .expect("sweep should succeed");
        let calls_after_first = fx.homeserver.calls().await;
        let second = fx
            .use_case
            .execute(now)
            .await
            .expect("sweep should succeed");

        // Assert
        assert_eq!(first, 1);
        assert_eq!(calls_after_first.len(), 2);
        for stored in &guests_list {
            assert!(fx.guests.is_swept(&stored.id).await);
        }
        assert_eq!(second, 0);
        assert_eq!(fx.homeserver.calls().await, calls_after_first);
    }

    #[tokio::test]
    async fn should_attempt_each_guest_only_once_even_after_failed_deactivation() {
        // Arrange
        let fx = fixture();
        let expired = link(
            "!expired:example.com",
            "link000000000000000001",
            created_at(),
            60,
        );
        fx.links
            .insert(&expired)
            .await
            .expect("link insert should succeed");
        let first_guest = guest(
            &expired,
            "sess000000000000000001",
            "@guest_0000000000000001:example.com",
            "stored-token-1",
            "pw-1",
            created_at(),
        );
        fx.guests
            .insert(&first_guest)
            .await
            .expect("guest insert should succeed");
        fx.homeserver
            .set_failure(
                Operation::Deactivate,
                HomeserverError::Api {
                    status: 401,
                    body: "M_UNKNOWN_TOKEN".to_owned(),
                },
            )
            .await;
        let now = created_at() + TimeDelta::seconds(600);

        // Act
        let first = fx
            .use_case
            .execute(now)
            .await
            .expect("sweep should succeed");
        let calls_after_first = fx.homeserver.calls().await;
        let second = fx
            .use_case
            .execute(now)
            .await
            .expect("sweep should succeed");

        // Assert
        assert_eq!(first, 1);
        assert!(
            calls_after_first.contains(&Call::Login {
                user: first_guest.user.clone(),
            }),
            "failed deactivation attempt should still have happened: {calls_after_first:?}"
        );
        assert!(fx.guests.is_swept(&first_guest.id).await);
        assert_eq!(second, 0);
        assert_eq!(fx.homeserver.calls().await, calls_after_first);
    }

    #[tokio::test]
    async fn should_only_attempt_guests_not_yet_swept() {
        // Arrange
        let fx = fixture();
        let expired = link(
            "!expired:example.com",
            "link000000000000000001",
            created_at(),
            60,
        );
        fx.links
            .insert(&expired)
            .await
            .expect("link insert should succeed");
        let already_swept = guest(
            &expired,
            "sess000000000000000001",
            "@guest_0000000000000001:example.com",
            "stored-token-1",
            "pw-1",
            created_at(),
        );
        let pending = guest(
            &expired,
            "sess000000000000000002",
            "@guest_0000000000000002:example.com",
            "stored-token-2",
            "pw-2",
            created_at() + TimeDelta::seconds(1),
        );
        for stored in [&already_swept, &pending] {
            fx.guests
                .insert(stored)
                .await
                .expect("guest insert should succeed");
        }
        fx.guests
            .mark_swept(&already_swept.id)
            .await
            .expect("mark swept should succeed");

        // Act
        let processed = fx
            .use_case
            .execute(created_at() + TimeDelta::seconds(600))
            .await
            .expect("sweep should succeed");

        // Assert
        assert_eq!(processed, 1);
        assert_eq!(
            fx.homeserver.calls().await,
            vec![Call::Deactivate {
                user: pending.user.clone(),
                token: pending.token.clone(),
                password: pending.password.clone(),
            }]
        );
        assert!(fx.guests.is_swept(&pending.id).await);
    }

    #[tokio::test]
    async fn should_attempt_all_guests_when_mark_swept_fails_midway() {
        // Arrange
        let homeserver = Arc::new(FakeHomeserver::new());
        let expired = link(
            "!expired:example.com",
            "link000000000000000001",
            created_at(),
            60,
        );
        let first_guest = guest(
            &expired,
            "sess000000000000000001",
            "@guest_0000000000000001:example.com",
            "stored-token-1",
            "pw-1",
            created_at(),
        );
        let second_guest = guest(
            &expired,
            "sess000000000000000002",
            "@guest_0000000000000002:example.com",
            "stored-token-2",
            "pw-2",
            created_at() + TimeDelta::seconds(1),
        );
        let guests = Arc::new(FailingMarkSwept::new(
            first_guest.id,
            RepoError::Storage("swept write failed".to_owned()),
        ));
        let links = Arc::new(InMemoryLinks::with_guests(guests.inner()));
        links
            .insert(&expired)
            .await
            .expect("link insert should succeed");
        for stored in [&first_guest, &second_guest] {
            guests
                .insert(stored)
                .await
                .expect("guest insert should succeed");
        }
        let use_case = DeactivateExpired::new(homeserver.clone(), links.clone(), guests.clone());

        // Act
        let error = use_case
            .execute(created_at() + TimeDelta::seconds(600))
            .await
            .expect_err("mark_swept failure should surface after the loop");

        // Assert
        assert_eq!(error, RepoError::Storage("swept write failed".to_owned()));
        assert_eq!(
            homeserver.calls().await,
            vec![
                Call::Deactivate {
                    user: first_guest.user.clone(),
                    token: first_guest.token.clone(),
                    password: first_guest.password.clone(),
                },
                Call::Deactivate {
                    user: second_guest.user.clone(),
                    token: second_guest.token.clone(),
                    password: second_guest.password.clone(),
                },
            ]
        );
        assert!(!guests.is_swept(&first_guest.id).await);
        assert!(guests.is_swept(&second_guest.id).await);
    }

    #[tokio::test]
    async fn should_deactivate_guests_of_revoked_links_with_unswept_guests() {
        // Arrange
        let fx = fixture();
        let mut revoked = link(
            "!revoked:example.com",
            "link000000000000000001",
            created_at(),
            3_600,
        );
        revoked.revoke();
        let mut revoked_swept = link(
            "!revoked-swept:example.com",
            "link000000000000000002",
            created_at(),
            3_600,
        );
        revoked_swept.revoke();
        for stored in [&revoked, &revoked_swept] {
            fx.links
                .insert(stored)
                .await
                .expect("link insert should succeed");
        }
        let unswept_guest = guest(
            &revoked,
            "sess000000000000000001",
            "@guest_0000000000000001:example.com",
            "stored-token-1",
            "pw-1",
            created_at(),
        );
        let swept_guest = guest(
            &revoked_swept,
            "sess000000000000000002",
            "@guest_0000000000000002:example.com",
            "stored-token-2",
            "pw-2",
            created_at(),
        );
        for stored in [&unswept_guest, &swept_guest] {
            fx.guests
                .insert(stored)
                .await
                .expect("guest insert should succeed");
        }
        fx.guests
            .mark_swept(&swept_guest.id)
            .await
            .expect("mark swept should succeed");

        // Act: sweep before the revoked link's TTL would have expired
        let processed = fx
            .use_case
            .execute(created_at())
            .await
            .expect("sweep should succeed");
        let calls = fx.homeserver.calls().await;

        // Assert
        assert_eq!(processed, 1);
        assert_eq!(
            calls,
            vec![Call::Deactivate {
                user: unswept_guest.user.clone(),
                token: unswept_guest.token.clone(),
                password: unswept_guest.password.clone(),
            }]
        );
        assert!(fx.guests.is_swept(&unswept_guest.id).await);

        let second = fx
            .use_case
            .execute(created_at())
            .await
            .expect("sweep should succeed");
        assert_eq!(second, 0);
        assert_eq!(fx.homeserver.calls().await, calls);
    }

    #[tokio::test]
    async fn should_leave_active_link_guests_alone() {
        // Arrange
        let fx = fixture();
        let active = link(
            "!active:example.com",
            "link000000000000000001",
            created_at(),
            3_600,
        );
        fx.links
            .insert(&active)
            .await
            .expect("link insert should succeed");
        let active_guest = guest(
            &active,
            "sess000000000000000001",
            "@guest_0000000000000001:example.com",
            "stored-token-1",
            "pw-1",
            created_at(),
        );
        fx.guests
            .insert(&active_guest)
            .await
            .expect("guest insert should succeed");

        // Act
        let processed = fx
            .use_case
            .execute(created_at() + TimeDelta::seconds(60))
            .await
            .expect("sweep should succeed");

        // Assert
        assert_eq!(processed, 0);
        assert!(fx.homeserver.calls().await.is_empty());
        assert_eq!(
            fx.guests
                .find_by_session_and_link(&active_guest.session, &active.id)
                .await
                .expect("lookup should succeed"),
            Some(active_guest)
        );
    }

    #[tokio::test]
    async fn should_continue_sweeping_when_guest_deactivation_fails() {
        // Arrange
        let fx = fixture();
        let expired = link(
            "!expired:example.com",
            "link000000000000000001",
            created_at(),
            60,
        );
        fx.links
            .insert(&expired)
            .await
            .expect("link insert should succeed");
        let first_guest = guest(
            &expired,
            "sess000000000000000001",
            "@guest_0000000000000001:example.com",
            "stored-token-1",
            "pw-1",
            created_at(),
        );
        let second_guest = guest(
            &expired,
            "sess000000000000000002",
            "@guest_0000000000000002:example.com",
            "stored-token-2",
            "pw-2",
            created_at() + TimeDelta::seconds(1),
        );
        for stored in [&first_guest, &second_guest] {
            fx.guests
                .insert(stored)
                .await
                .expect("guest insert should succeed");
        }
        fx.homeserver
            .set_failure(
                Operation::Deactivate,
                HomeserverError::Api {
                    status: 401,
                    body: "M_UNKNOWN_TOKEN".to_owned(),
                },
            )
            .await;

        // Act
        let processed = fx
            .use_case
            .execute(created_at() + TimeDelta::seconds(600))
            .await
            .expect("sweep should succeed even when deactivation fails");

        // Assert: same number of processed links despite deactivation failures.
        assert_eq!(processed, 1);
        assert_eq!(
            fx.homeserver.calls().await,
            vec![
                Call::Deactivate {
                    user: first_guest.user.clone(),
                    token: first_guest.token.clone(),
                    password: first_guest.password.clone(),
                },
                Call::Login {
                    user: first_guest.user.clone(),
                },
                Call::Deactivate {
                    user: first_guest.user.clone(),
                    token: AccessToken::parse("fake-access-token-1")
                        .expect("fake token should parse"),
                    password: first_guest.password.clone(),
                },
                Call::Deactivate {
                    user: second_guest.user.clone(),
                    token: second_guest.token.clone(),
                    password: second_guest.password.clone(),
                },
                Call::Login {
                    user: second_guest.user.clone(),
                },
                Call::Deactivate {
                    user: second_guest.user.clone(),
                    token: AccessToken::parse("fake-access-token-2")
                        .expect("fake token should parse"),
                    password: second_guest.password.clone(),
                },
            ]
        );
    }
}
