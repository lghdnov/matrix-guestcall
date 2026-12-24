//! Room call state derived from call membership events.

use chrono::{DateTime, Utc};

/// A call membership event with optional expiry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Membership {
    /// When the membership expires, or `None` if it never expires.
    pub expires: Option<DateTime<Utc>>,
}

/// Active call memberships observed in a room.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoomCallState {
    /// Memberships parsed from room state.
    pub memberships: Vec<Membership>,
}

impl RoomCallState {
    /// Returns `true` iff any membership has an expiry in the future or none.
    pub fn is_active(&self, now: DateTime<Utc>) -> bool {
        self.memberships
            .iter()
            .any(|membership| membership.expires.is_none_or(|expires| expires > now))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Utc};

    fn at(seconds: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(seconds, 0).expect("valid timestamp should build")
    }

    #[test]
    fn should_count_membership_with_future_expiry_active() {
        let state = RoomCallState {
            memberships: vec![Membership {
                expires: Some(at(2_000)),
            }],
        };

        assert!(state.is_active(at(1_000)));
    }

    #[test]
    fn should_count_membership_without_expiry_active() {
        let state = RoomCallState {
            memberships: vec![Membership { expires: None }],
        };

        assert!(state.is_active(at(1_000)));
    }

    #[test]
    fn should_count_expired_membership_inactive() {
        let state = RoomCallState {
            memberships: vec![
                Membership {
                    expires: Some(at(999)),
                },
                Membership {
                    expires: Some(at(1_000)),
                },
            ],
        };

        assert!(!state.is_active(at(1_000)));
        assert!(
            !RoomCallState {
                memberships: Vec::new()
            }
            .is_active(at(1_000))
        );
    }
}
