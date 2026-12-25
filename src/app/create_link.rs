//! Use case: create a guest invitation link in a room.
//!
//! The use case validates permissions in a fixed order (guest sender, sender
//! power level, bot invite rights, bot ability to elevate guests) before
//! minting a token and persisting the link. It never sends room messages; the
//! caller formats the bot reply.

use std::sync::Arc;
use std::time::Duration;

use thiserror::Error;

use crate::app::ports::{
    Clock, HomeserverError, HomeserverPort, LinkRepository, RepoError, TokenGenerator,
};
use crate::domain::ids::{MatrixUserId, RoomId};
use crate::domain::link::Link;

/// Minimum power level needed to edit `m.room.power_levels` in typical rooms.
const POWER_LEVELS_EVENT_MIN_POWER: i64 = 50;

/// Policy values governing newly created links.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkPolicy {
    /// Lifetime of a link.
    pub ttl: Duration,
    /// Maximum number of guests allowed through a link.
    pub max_guests: u32,
    /// Minimum room power level required to create a link.
    pub min_pl: i64,
}

/// Input of the create-link use case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateLinkRequest {
    /// Room the link grants access to.
    pub room: RoomId,
    /// User who issued the create command.
    pub sender: MatrixUserId,
}

/// Successful create-link outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateLinkOutcome {
    /// Newly persisted link.
    pub link: Link,
}

/// Errors produced by [`CreateLink::execute`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CreateLinkError {
    /// Sender is in the guest namespace; such commands are ignored silently.
    #[error("Guests cannot create guest links.")]
    SenderIsGuest,
    /// Sender's room power level is below the configured minimum.
    #[error(
        "You need a room power level of at least {required} to create a guest link (your power level is {sender_pl})."
    )]
    SenderBelowMinPowerLevel { sender_pl: i64, required: i64 },
    /// The bot lacks permission to invite guests to the room.
    #[error(
        "I cannot invite guests to this room. Please ask a room admin to grant the bot invite permission."
    )]
    BotCannotInvite,
    /// The bot cannot grant guests the room's required call-member power level.
    #[error(
        "I cannot raise guests to the required call-member power level in this room. Please ask a room admin to promote the bot to at least power level 50 so it can update the room's power levels."
    )]
    BotCannotElevateGuests,
    /// Persisting the link failed.
    #[error("Could not save the guest link: {0}")]
    Repo(#[from] RepoError),
    /// A homeserver request failed.
    #[error("The homeserver request failed: {0}")]
    Homeserver(#[from] HomeserverError),
}

/// Creates guest invitation links for rooms.
pub struct CreateLink {
    homeserver: Arc<dyn HomeserverPort>,
    links: Arc<dyn LinkRepository>,
    clock: Arc<dyn Clock>,
    tokens: Arc<dyn TokenGenerator>,
    policy: LinkPolicy,
}

impl CreateLink {
    /// Creates the use case from its ports and link policy.
    pub fn new(
        homeserver: Arc<dyn HomeserverPort>,
        links: Arc<dyn LinkRepository>,
        clock: Arc<dyn Clock>,
        tokens: Arc<dyn TokenGenerator>,
        policy: LinkPolicy,
    ) -> Self {
        Self {
            homeserver,
            links,
            clock,
            tokens,
            policy,
        }
    }

    /// Creates and persists a guest link after permission checks.
    pub async fn execute(
        &self,
        request: CreateLinkRequest,
    ) -> Result<CreateLinkOutcome, CreateLinkError> {
        if request.sender.is_guest_namespace() {
            return Err(CreateLinkError::SenderIsGuest);
        }

        let sender_pl = self
            .homeserver
            .user_power_level(&request.room, &request.sender)
            .await?;
        if sender_pl < self.policy.min_pl {
            return Err(CreateLinkError::SenderBelowMinPowerLevel {
                sender_pl,
                required: self.policy.min_pl,
            });
        }

        if !self.homeserver.bot_can_invite(&request.room).await? {
            return Err(CreateLinkError::BotCannotInvite);
        }

        let bot_pl = self.homeserver.bot_power_level(&request.room).await?;
        let required_call_member_pl = self
            .homeserver
            .required_call_member_power_level(&request.room)
            .await?;
        if bot_pl < required_call_member_pl || bot_pl < POWER_LEVELS_EVENT_MIN_POWER {
            return Err(CreateLinkError::BotCannotElevateGuests);
        }

        let link = Link::new(
            request.room,
            self.tokens.link_token(),
            self.clock.now(),
            self.policy.ttl,
            self.policy.max_guests,
        );
        self.links.insert(&link).await?;

        Ok(CreateLinkOutcome { link })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use chrono::{DateTime, TimeDelta, Utc};

    use super::*;
    use crate::app::ports::{HomeserverError, LinkRepository};
    use crate::app::testing::{
        Call, FakeClock, FakeHomeserver, FakeTokenGenerator, InMemoryLinks, Operation,
    };
    use crate::domain::ids::{LinkToken, MatrixUserId, RoomId};
    use crate::domain::link::LinkStatus;

    const POLICY: LinkPolicy = LinkPolicy {
        ttl: Duration::from_secs(8 * 60 * 60),
        max_guests: 5,
        min_pl: 50,
    };

    fn created_at() -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000, 0).expect("valid timestamp should build")
    }

    fn room() -> RoomId {
        RoomId::parse("!room:example.com").expect("valid room id should parse")
    }

    fn user(raw: &str) -> MatrixUserId {
        MatrixUserId::parse(raw).expect("valid user id should parse")
    }

    #[tokio::test]
    async fn should_create_link_for_member_with_sufficient_pl() {
        // Arrange
        let homeserver = Arc::new(FakeHomeserver::new());
        let links = Arc::new(InMemoryLinks::new());
        let clock = Arc::new(FakeClock::new(created_at()));
        let tokens = Arc::new(FakeTokenGenerator::new());
        let use_case = CreateLink::new(homeserver.clone(), links.clone(), clock, tokens, POLICY);
        let room = room();
        let sender = user("@alice:example.com");
        homeserver.set_user_power_level(&room, &sender, 50).await;

        // Act
        let outcome = use_case
            .execute(CreateLinkRequest {
                room: room.clone(),
                sender: sender.clone(),
            })
            .await
            .expect("link creation should succeed");

        // Assert
        let link = outcome.link;
        let expected_token =
            LinkToken::parse("link000000000000000001").expect("valid token should parse");
        assert_eq!(link.room, room);
        assert_eq!(link.token, expected_token);
        assert_eq!(link.created_at, created_at());
        assert_eq!(
            link.expires_at,
            created_at() + TimeDelta::from_std(POLICY.ttl).expect("ttl should fit")
        );
        assert_eq!(link.max_guests, 5);
        assert_eq!(link.status, LinkStatus::Active);
        assert_eq!(
            links
                .find_by_token(&expected_token)
                .await
                .expect("lookup should succeed"),
            Some(link)
        );
        assert!(matches!(
            homeserver.calls().await.as_slice(),
            [
                Call::UserPowerLevel { room: r1, user: u1 },
                Call::BotCanInvite { room: r2 },
                Call::BotPowerLevel { room: r3 },
                Call::RequiredCallMemberPowerLevel { room: r4 },
            ] if r1 == &room
                && u1 == &sender
                && r2 == &room
                && r3 == &room
                && r4 == &room
        ));
    }

    #[tokio::test]
    async fn should_reject_when_sender_below_min_pl() {
        // Arrange
        let homeserver = Arc::new(FakeHomeserver::new());
        let links = Arc::new(InMemoryLinks::new());
        let clock = Arc::new(FakeClock::new(created_at()));
        let tokens = Arc::new(FakeTokenGenerator::new());
        let use_case = CreateLink::new(homeserver.clone(), links.clone(), clock, tokens, POLICY);
        let room = room();
        let sender = user("@alice:example.com");
        homeserver.set_user_power_level(&room, &sender, 0).await;

        // Act
        let error = use_case
            .execute(CreateLinkRequest {
                room: room.clone(),
                sender,
            })
            .await
            .expect_err("below-min sender should be rejected");

        // Assert
        assert!(matches!(
            error,
            CreateLinkError::SenderBelowMinPowerLevel {
                sender_pl: 0,
                required: 50,
            }
        ));
        let message = error.to_string();
        assert!(
            message.contains("50") && message.contains('0'),
            "power level error should explain both required and actual levels: {message}"
        );
        assert!(
            links
                .find_active_by_room(&room)
                .await
                .expect("lookup should succeed")
                .is_none()
        );
        assert!(matches!(
            homeserver.calls().await.as_slice(),
            [Call::UserPowerLevel { room: r, user: u }] if r == &room && u == &user("@alice:example.com")
        ));
    }

    #[tokio::test]
    async fn should_ignore_when_sender_is_guest_user() {
        // Arrange
        let homeserver = Arc::new(FakeHomeserver::new());
        let links = Arc::new(InMemoryLinks::new());
        let clock = Arc::new(FakeClock::new(created_at()));
        let tokens = Arc::new(FakeTokenGenerator::new());
        let use_case = CreateLink::new(homeserver.clone(), links.clone(), clock, tokens, POLICY);
        let room = room();
        let sender = user("@guest_0123456789abcdef:example.com");

        // Act
        let error = use_case
            .execute(CreateLinkRequest {
                room: room.clone(),
                sender,
            })
            .await
            .expect_err("guest sender should be ignored");

        // Assert
        assert!(matches!(error, CreateLinkError::SenderIsGuest));
        assert!(homeserver.calls().await.is_empty());
        assert!(
            links
                .find_active_by_room(&room)
                .await
                .expect("lookup should succeed")
                .is_none()
        );
    }

    #[tokio::test]
    async fn should_fail_when_bot_cannot_invite() {
        // Arrange
        let homeserver = Arc::new(FakeHomeserver::new());
        let links = Arc::new(InMemoryLinks::new());
        let clock = Arc::new(FakeClock::new(created_at()));
        let tokens = Arc::new(FakeTokenGenerator::new());
        let use_case = CreateLink::new(homeserver.clone(), links.clone(), clock, tokens, POLICY);
        let room = room();
        let sender = user("@alice:example.com");
        homeserver.set_bot_can_invite(&room, false).await;

        // Act
        let error = use_case
            .execute(CreateLinkRequest {
                room: room.clone(),
                sender: sender.clone(),
            })
            .await
            .expect_err("missing invite permission should fail");

        // Assert
        assert!(matches!(error, CreateLinkError::BotCannotInvite));
        assert!(
            links
                .find_active_by_room(&room)
                .await
                .expect("lookup should succeed")
                .is_none()
        );
        assert!(matches!(
            homeserver.calls().await.as_slice(),
            [
                Call::UserPowerLevel { room: r1, user: u1 },
                Call::BotCanInvite { room: r2 },
            ] if r1 == &room && u1 == &sender && r2 == &room
        ));
    }

    #[tokio::test]
    async fn should_fail_when_bot_below_required_level() {
        // Arrange
        let homeserver = Arc::new(FakeHomeserver::new());
        let links = Arc::new(InMemoryLinks::new());
        let clock = Arc::new(FakeClock::new(created_at()));
        let tokens = Arc::new(FakeTokenGenerator::new());
        let use_case = CreateLink::new(homeserver.clone(), links.clone(), clock, tokens, POLICY);
        let room = room();
        let sender = user("@alice:example.com");
        homeserver.set_user_power_level(&room, &sender, 50).await;
        homeserver.set_bot_power_level(&room, 0).await;
        homeserver
            .set_required_call_member_power_level(&room, 50)
            .await;

        // Act
        let error = use_case
            .execute(CreateLinkRequest {
                room: room.clone(),
                sender,
            })
            .await
            .expect_err("bot below the required level should fail");

        // Assert
        assert!(matches!(error, CreateLinkError::BotCannotElevateGuests));
        let message = error.to_string();
        assert!(
            message.contains("admin") && message.contains("50"),
            "error should tell the admin to promote the bot: {message}"
        );
        assert!(
            links
                .find_active_by_room(&room)
                .await
                .expect("lookup should succeed")
                .is_none()
        );
        let calls = homeserver.calls().await;
        assert!(matches!(
            calls.as_slice(),
            [
                Call::UserPowerLevel { .. },
                Call::BotCanInvite { room: r2 },
                Call::BotPowerLevel { room: r3 },
                Call::RequiredCallMemberPowerLevel { room: r4 },
            ] if r2 == &room && r3 == &room && r4 == &room
        ));
        assert!(
            !calls.iter().any(|call| matches!(
                call,
                Call::Invite { .. } | Call::Join { .. } | Call::EnsurePowerLevel { .. }
            )),
            "pre-flight failure must not touch room membership: {calls:?}"
        );
    }

    #[tokio::test]
    async fn should_create_link_when_bot_can_elevate() {
        // Arrange
        let homeserver = Arc::new(FakeHomeserver::new());
        let links = Arc::new(InMemoryLinks::new());
        let clock = Arc::new(FakeClock::new(created_at()));
        let tokens = Arc::new(FakeTokenGenerator::new());
        let use_case = CreateLink::new(homeserver.clone(), links.clone(), clock, tokens, POLICY);
        let room = room();
        let sender = user("@alice:example.com");
        homeserver.set_user_power_level(&room, &sender, 50).await;
        homeserver.set_bot_power_level(&room, 50).await;
        homeserver
            .set_required_call_member_power_level(&room, 50)
            .await;

        // Act
        let outcome = use_case
            .execute(CreateLinkRequest {
                room: room.clone(),
                sender,
            })
            .await
            .expect("bot at the required level should create a link");

        // Assert
        assert_eq!(outcome.link.room, room);
        assert!(
            links
                .find_active_by_room(&room)
                .await
                .expect("lookup should succeed")
                .is_some()
        );
    }

    #[tokio::test]
    async fn should_propagate_homeserver_error_from_power_level_lookup() {
        // Arrange
        let homeserver = Arc::new(FakeHomeserver::new());
        let links = Arc::new(InMemoryLinks::new());
        let clock = Arc::new(FakeClock::new(created_at()));
        let tokens = Arc::new(FakeTokenGenerator::new());
        let use_case = CreateLink::new(homeserver.clone(), links.clone(), clock, tokens, POLICY);
        let failure = HomeserverError::Api {
            status: 403,
            body: "M_FORBIDDEN".to_owned(),
        };
        homeserver
            .set_failure(Operation::UserPowerLevel, failure.clone())
            .await;

        // Act
        let error = use_case
            .execute(CreateLinkRequest {
                room: room(),
                sender: user("@alice:example.com"),
            })
            .await
            .expect_err("homeserver failure should propagate");

        // Assert
        assert!(matches!(&error, CreateLinkError::Homeserver(e) if *e == failure));
        assert!(
            error.to_string().contains("M_FORBIDDEN"),
            "message should carry the homeserver detail: {error}"
        );
        assert!(
            links
                .find_active_by_room(&room())
                .await
                .expect("lookup should succeed")
                .is_none()
        );
    }
}
