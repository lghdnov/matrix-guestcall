//! Guest link aggregate.

use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use uuid::Uuid;

use crate::domain::ids::{LinkToken, RoomId};

/// Unique identifier of a guest link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LinkId(pub Uuid);

/// Lifecycle state of a guest link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkStatus {
    /// Link can be used until it expires.
    Active,
    /// Link was explicitly revoked.
    Revoked,
}

/// Outcome of checking whether a link is usable at a point in time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkUsable {
    /// Link is active and not yet expired.
    Yes,
    /// Link cannot be used for the given reason.
    No(Reason),
}

/// Why a link is not usable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// Link was revoked.
    Revoked,
    /// Link reached its TTL.
    Expired,
}

/// Invitation link granting guest access to a room.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    /// Unique link identifier.
    pub id: LinkId,
    /// Room the link grants access to.
    pub room: RoomId,
    /// Opaque token embedded in the guest URL.
    pub token: LinkToken,
    /// Creation timestamp.
    pub created_at: DateTime<Utc>,
    /// Timestamp when the link stops being usable.
    pub expires_at: DateTime<Utc>,
    /// Maximum number of guests allowed through the link.
    pub max_guests: u32,
    /// Current lifecycle status.
    pub status: LinkStatus,
}

impl Link {
    /// Creates an active link expiring `ttl` after `created_at`.
    pub fn new(
        room: RoomId,
        token: LinkToken,
        created_at: DateTime<Utc>,
        ttl: Duration,
        max_guests: u32,
    ) -> Self {
        let expires_at = TimeDelta::from_std(ttl)
            .ok()
            .and_then(|ttl| created_at.checked_add_signed(ttl))
            .unwrap_or(DateTime::<Utc>::MAX_UTC);
        Self {
            id: LinkId(Uuid::new_v4()),
            room,
            token,
            created_at,
            expires_at,
            max_guests,
            status: LinkStatus::Active,
        }
    }

    /// Permanently revokes the link.
    pub fn revoke(&mut self) {
        self.status = LinkStatus::Revoked;
    }

    /// Checks whether the link is usable at `now`.
    pub fn is_usable(&self, now: DateTime<Utc>) -> LinkUsable {
        if self.status == LinkStatus::Revoked {
            return LinkUsable::No(Reason::Revoked);
        }
        if now >= self.expires_at {
            return LinkUsable::No(Reason::Expired);
        }
        LinkUsable::Yes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::ids::{LinkToken, RoomId};
    use chrono::{DateTime, TimeDelta, Utc};
    use std::time::Duration;

    fn fixture() -> (RoomId, LinkToken, DateTime<Utc>) {
        let room = RoomId::parse("!room:example.com").expect("valid room id should parse");
        let token =
            LinkToken::parse("ABCDEFGHIJKLMNOPQRSTUV").expect("valid link token should parse");
        let created_at =
            DateTime::from_timestamp(1_700_000_000, 0).expect("valid timestamp should build");
        (room, token, created_at)
    }

    #[test]
    fn should_mark_link_expired_past_ttl() {
        let (room, token, created_at) = fixture();
        let link = Link::new(room, token, created_at, Duration::from_secs(3_600), 5);

        assert_eq!(link.created_at, created_at);
        assert_eq!(link.expires_at, created_at + TimeDelta::seconds(3_600));
        assert_eq!(link.max_guests, 5);
        assert_eq!(link.status, LinkStatus::Active);
        assert_eq!(
            link.is_usable(created_at + TimeDelta::minutes(30)),
            LinkUsable::Yes
        );
        assert_eq!(
            link.is_usable(created_at + TimeDelta::seconds(3_601)),
            LinkUsable::No(Reason::Expired)
        );
        assert_eq!(
            link.is_usable(created_at + TimeDelta::seconds(3_600)),
            LinkUsable::No(Reason::Expired)
        );
    }

    #[test]
    fn should_mark_link_unusable_after_revoke() {
        let (room, token, created_at) = fixture();
        let mut link = Link::new(room, token, created_at, Duration::from_secs(3_600), 5);

        link.revoke();

        assert_eq!(link.status, LinkStatus::Revoked);
        assert_eq!(link.is_usable(created_at), LinkUsable::No(Reason::Revoked));
    }
}
