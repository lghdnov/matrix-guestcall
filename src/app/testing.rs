//! Test doubles for application ports.
//!
//! This module is always compiled and public so integration tests can reuse
//! the fakes; it is test infrastructure only and must not be wired into
//! production composition. For tests that need expired links plus guests,
//! create the guest repository first and share it:
//!
//! ```
//! use guestcall::app::testing::{InMemoryGuests, InMemoryLinks};
//!
//! let guests = InMemoryGuests::new();
//! let links = InMemoryLinks::with_guests(&guests);
//! ```

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use tokio::sync::Mutex;

use crate::app::ports::{
    Clock, CommandEvents, GuestLogin, GuestRepository, HomeserverError, HomeserverPort,
    LinkRepository, RepoError, TokenGenerator, Whoami,
};
use crate::domain::call::{Membership, RoomCallState};
use crate::domain::guest::{Guest, GuestId, GuestPassword};
use crate::domain::ids::{
    AccessToken, DeviceId, GuestLocalpart, LinkToken, MatrixUserId, RoomId, SessionId,
};
use crate::domain::link::{Link, LinkId, LinkStatus, LinkUsable, Reason};

/// Server name appended to guest localparts by [`FakeHomeserver::register_user`].
pub const FAKE_SERVER_NAME: &str = "example.com";

/// Default power level returned by [`FakeHomeserver::user_power_level`].
pub const DEFAULT_USER_POWER_LEVEL: i64 = 100;

/// Default power level returned by [`FakeHomeserver::bot_power_level`].
pub const DEFAULT_BOT_POWER_LEVEL: i64 = 100;

/// Default call-member power level returned by
/// [`FakeHomeserver::required_call_member_power_level`].
pub const DEFAULT_REQUIRED_CALL_MEMBER_POWER_LEVEL: i64 = 50;

/// Default power levels modification level returned by
/// [`FakeHomeserver::power_levels_modification_level`].
pub const DEFAULT_POWER_LEVELS_MODIFICATION_LEVEL: i64 = 50;

/// Deterministic clock whose time changes only through [`FakeClock::advance`].
///
/// Uses a `std::sync::Mutex` rather than a Tokio mutex because [`Clock::now`]
/// is synchronous and is called from async tests.
pub struct FakeClock {
    now: StdMutex<DateTime<Utc>>,
}

impl FakeClock {
    /// Creates a clock frozen at `now`.
    pub fn new(now: DateTime<Utc>) -> Self {
        Self {
            now: StdMutex::new(now),
        }
    }

    /// Advances the clock by `delta`.
    pub fn advance(&self, delta: ChronoDuration) {
        let mut guard = self.lock();
        let next = guard
            .checked_add_signed(delta)
            .unwrap_or(DateTime::<Utc>::MAX_UTC);
        *guard = next;
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, DateTime<Utc>> {
        match self.now.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

impl Clock for FakeClock {
    fn now(&self) -> DateTime<Utc> {
        *self.lock()
    }
}

/// Deterministic sequential token generator for tests.
///
/// The `n`-th call (1-based) to each method returns a fixed value:
/// `link000000000000000001` for link tokens, `sess000000000000000001` for
/// session ids, `guest_0000000000000001` for guest localparts, and
/// `fake-guest-password-1` for guest passwords.
#[derive(Debug, Default)]
pub struct FakeTokenGenerator {
    next_link: AtomicU64,
    next_session: AtomicU64,
    next_localpart: AtomicU64,
    next_password: AtomicU64,
}

impl FakeTokenGenerator {
    /// Creates a generator with all counters at the start.
    pub fn new() -> Self {
        Self::default()
    }

    fn next(counter: &AtomicU64) -> u64 {
        counter.fetch_add(1, Ordering::SeqCst) + 1
    }
}

impl TokenGenerator for FakeTokenGenerator {
    fn link_token(&self) -> LinkToken {
        let n = Self::next(&self.next_link);
        LinkToken::parse(&format!("link{n:018}")).expect("fake link token must be valid")
    }

    fn session_id(&self) -> SessionId {
        let n = Self::next(&self.next_session);
        SessionId::parse(&format!("sess{n:018}")).expect("fake session id must be valid")
    }

    fn guest_localpart(&self) -> GuestLocalpart {
        let n = Self::next(&self.next_localpart);
        GuestLocalpart::parse(&format!("guest_{n:016x}"))
            .expect("fake guest localpart must be valid")
    }

    fn guest_password(&self) -> GuestPassword {
        let n = Self::next(&self.next_password);
        GuestPassword::new(format!("fake-guest-password-{n}"))
    }
}

/// Homeserver operation whose scripted failure can be set with
/// [`FakeHomeserver::set_failure`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Operation {
    /// [`HomeserverPort::user_power_level`].
    UserPowerLevel,
    /// [`HomeserverPort::bot_can_invite`].
    BotCanInvite,
    /// [`HomeserverPort::bot_power_level`].
    BotPowerLevel,
    /// [`HomeserverPort::required_call_member_power_level`].
    RequiredCallMemberPowerLevel,
    /// [`HomeserverPort::power_levels_modification_level`].
    PowerLevelsModificationLevel,
    /// [`HomeserverPort::allow_call_member_state`].
    AllowCallMemberState,
    /// [`HomeserverPort::call_state`].
    CallState,
    /// [`HomeserverPort::register_user`].
    RegisterUser,
    /// [`HomeserverPort::invite`].
    Invite,
    /// [`HomeserverPort::join`].
    Join,
    /// [`HomeserverPort::ensure_power_level`].
    EnsurePowerLevel,
    /// [`HomeserverPort::login`].
    Login,
    /// [`HomeserverPort::deactivate`].
    Deactivate,
    /// [`HomeserverPort::whoami`] (for unscripted tokens only).
    Whoami,
    /// [`HomeserverPort::send_text`].
    SendText,
}

/// A call observed by [`FakeHomeserver`], recorded in invocation order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Call {
    /// `user_power_level(room, user)`.
    UserPowerLevel {
        /// Room queried.
        room: RoomId,
        /// User queried.
        user: MatrixUserId,
    },
    /// `bot_can_invite(room)`.
    BotCanInvite {
        /// Room queried.
        room: RoomId,
    },
    /// `bot_power_level(room)`.
    BotPowerLevel {
        /// Room queried.
        room: RoomId,
    },
    /// `required_call_member_power_level(room)`.
    RequiredCallMemberPowerLevel {
        /// Room queried.
        room: RoomId,
    },
    /// `power_levels_modification_level(room)`.
    PowerLevelsModificationLevel {
        /// Room queried.
        room: RoomId,
    },
    /// `allow_call_member_state(room)`.
    AllowCallMemberState {
        /// Room updated.
        room: RoomId,
    },
    /// `call_state(room)`.
    CallState {
        /// Room queried.
        room: RoomId,
    },
    /// `register_user(localpart, password)`.
    RegisterUser {
        /// Requested localpart.
        localpart: GuestLocalpart,
        /// Requested password (redacted by `GuestPassword`'s `Debug`).
        password: GuestPassword,
    },
    /// `invite(room, user)`.
    Invite {
        /// Room the user was invited to.
        room: RoomId,
        /// Invited user.
        user: MatrixUserId,
    },
    /// `join(room, user)`.
    Join {
        /// Room joined.
        room: RoomId,
        /// Joining user.
        user: MatrixUserId,
    },
    /// `ensure_power_level(room, user, min_pl)`.
    EnsurePowerLevel {
        /// Room adjusted.
        room: RoomId,
        /// User whose power level was adjusted.
        user: MatrixUserId,
        /// Required minimum power level.
        min_pl: i64,
    },
    /// `login(user)`.
    Login {
        /// Logging-in user.
        user: MatrixUserId,
    },
    /// `deactivate(user, token, password)`.
    Deactivate {
        /// Deactivated user.
        user: MatrixUserId,
        /// Guest's own access token.
        token: AccessToken,
        /// Guest's password (redacted by `GuestPassword`'s `Debug`).
        password: GuestPassword,
    },
    /// `whoami(token)`.
    Whoami {
        /// Token inspected.
        token: AccessToken,
    },
    /// `send_text(room, body)`.
    SendText {
        /// Room receiving the message.
        room: RoomId,
        /// Message body.
        body: String,
    },
}

#[derive(Debug, Default)]
struct FakeHomeserverState {
    user_power_levels: HashMap<(RoomId, MatrixUserId), i64>,
    bot_can_invite: HashMap<RoomId, bool>,
    bot_power_levels: HashMap<RoomId, i64>,
    required_call_member_power_levels: HashMap<RoomId, i64>,
    power_levels_modification_levels: HashMap<RoomId, i64>,
    call_states: HashMap<RoomId, RoomCallState>,
    scripted_logins: HashMap<MatrixUserId, GuestLogin>,
    scripted_whoami: HashMap<AccessToken, Result<Whoami, HomeserverError>>,
    issued_tokens: HashMap<AccessToken, Whoami>,
    failures: HashMap<Operation, HomeserverError>,
    next_login_token: u64,
}

/// Scriptable homeserver double that records every invocation.
///
/// Defaults keep happy-path use cases working without configuration:
/// - `user_power_level` returns [`DEFAULT_USER_POWER_LEVEL`] (100);
/// - `bot_can_invite` returns `true`;
/// - `bot_power_level` returns [`DEFAULT_BOT_POWER_LEVEL`] (100);
/// - `required_call_member_power_level` returns
///   [`DEFAULT_REQUIRED_CALL_MEMBER_POWER_LEVEL`] (50);
/// - `power_levels_modification_level` returns
///   [`DEFAULT_POWER_LEVELS_MODIFICATION_LEVEL`] (50);
/// - `allow_call_member_state` records the call and succeeds;
/// - `call_state` returns a single non-expiring membership (active call);
/// - `register_user` returns `@<localpart>:example.com`;
/// - `login` issues sequential tokens `fake-access-token-1`, `-2`, ... with
///   devices `fake-device-1`, `-2`, ... and `whoami` resolves those tokens
///   back to the logged-in user and device;
/// - mutating calls succeed.
///
/// Every homeserver call is appended to the recorded call log before any
/// scripted failure is applied, so failed attempts stay visible in
/// [`FakeHomeserver::calls`].
pub struct FakeHomeserver {
    state: Mutex<FakeHomeserverState>,
    calls: Mutex<Vec<Call>>,
}

impl Default for FakeHomeserver {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeHomeserver {
    /// Creates a fake homeserver with default responses and no failures.
    pub fn new() -> Self {
        Self {
            state: Mutex::new(FakeHomeserverState::default()),
            calls: Mutex::new(Vec::new()),
        }
    }

    /// Returns a snapshot of all recorded calls in invocation order.
    pub async fn calls(&self) -> Vec<Call> {
        self.calls.lock().await.clone()
    }

    /// Sets the power level returned for `(room, user)`.
    pub async fn set_user_power_level(&self, room: &RoomId, user: &MatrixUserId, level: i64) {
        self.state
            .lock()
            .await
            .user_power_levels
            .insert((room.clone(), user.clone()), level);
    }

    /// Sets the result of `bot_can_invite` for `room`.
    pub async fn set_bot_can_invite(&self, room: &RoomId, allowed: bool) {
        self.state
            .lock()
            .await
            .bot_can_invite
            .insert(room.clone(), allowed);
    }

    /// Sets the bot's own power level returned for `room`.
    pub async fn set_bot_power_level(&self, room: &RoomId, level: i64) {
        self.state
            .lock()
            .await
            .bot_power_levels
            .insert(room.clone(), level);
    }

    /// Sets the required call-member power level returned for `room`.
    pub async fn set_required_call_member_power_level(&self, room: &RoomId, level: i64) {
        self.state
            .lock()
            .await
            .required_call_member_power_levels
            .insert(room.clone(), level);
    }

    /// Sets the power levels modification level returned for `room`.
    pub async fn set_power_levels_modification_level(&self, room: &RoomId, level: i64) {
        self.state
            .lock()
            .await
            .power_levels_modification_levels
            .insert(room.clone(), level);
    }

    /// Sets the call state returned for `room`.
    pub async fn set_call_state(&self, room: &RoomId, state: RoomCallState) {
        self.state
            .lock()
            .await
            .call_states
            .insert(room.clone(), state);
    }

    /// Makes `login(user)` return the scripted token and device.
    pub async fn script_login(
        &self,
        user: &MatrixUserId,
        token: &AccessToken,
        device_id: &DeviceId,
    ) {
        self.state.lock().await.scripted_logins.insert(
            user.clone(),
            GuestLogin {
                token: token.clone(),
                device_id: device_id.clone(),
            },
        );
    }

    /// Overrides `whoami(token)` with `result`.
    pub async fn script_whoami(
        &self,
        token: &AccessToken,
        result: Result<Whoami, HomeserverError>,
    ) {
        self.state
            .lock()
            .await
            .scripted_whoami
            .insert(token.clone(), result);
    }

    /// Makes `operation` fail with `error` until [`FakeHomeserver::clear_failure`].
    pub async fn set_failure(&self, operation: Operation, error: HomeserverError) {
        self.state.lock().await.failures.insert(operation, error);
    }

    /// Removes the scripted failure for `operation`.
    pub async fn clear_failure(&self, operation: Operation) {
        self.state.lock().await.failures.remove(&operation);
    }

    async fn record(&self, call: Call) {
        self.calls.lock().await.push(call);
    }
}

fn fail_if_scripted(
    state: &FakeHomeserverState,
    operation: Operation,
) -> Result<(), HomeserverError> {
    match state.failures.get(&operation) {
        Some(error) => Err(error.clone()),
        None => Ok(()),
    }
}

fn active_call_state() -> RoomCallState {
    RoomCallState {
        memberships: vec![Membership { expires: None }],
    }
}

#[async_trait]
impl HomeserverPort for FakeHomeserver {
    async fn user_power_level(
        &self,
        room: &RoomId,
        user: &MatrixUserId,
    ) -> Result<i64, HomeserverError> {
        self.record(Call::UserPowerLevel {
            room: room.clone(),
            user: user.clone(),
        })
        .await;
        let state = self.state.lock().await;
        fail_if_scripted(&state, Operation::UserPowerLevel)?;
        Ok(state
            .user_power_levels
            .get(&(room.clone(), user.clone()))
            .copied()
            .unwrap_or(DEFAULT_USER_POWER_LEVEL))
    }

    async fn bot_can_invite(&self, room: &RoomId) -> Result<bool, HomeserverError> {
        self.record(Call::BotCanInvite { room: room.clone() }).await;
        let state = self.state.lock().await;
        fail_if_scripted(&state, Operation::BotCanInvite)?;
        Ok(state.bot_can_invite.get(room).copied().unwrap_or(true))
    }

    async fn bot_power_level(&self, room: &RoomId) -> Result<i64, HomeserverError> {
        self.record(Call::BotPowerLevel { room: room.clone() })
            .await;
        let state = self.state.lock().await;
        fail_if_scripted(&state, Operation::BotPowerLevel)?;
        Ok(state
            .bot_power_levels
            .get(room)
            .copied()
            .unwrap_or(DEFAULT_BOT_POWER_LEVEL))
    }

    async fn required_call_member_power_level(
        &self,
        room: &RoomId,
    ) -> Result<i64, HomeserverError> {
        self.record(Call::RequiredCallMemberPowerLevel { room: room.clone() })
            .await;
        let state = self.state.lock().await;
        fail_if_scripted(&state, Operation::RequiredCallMemberPowerLevel)?;
        Ok(state
            .required_call_member_power_levels
            .get(room)
            .copied()
            .unwrap_or(DEFAULT_REQUIRED_CALL_MEMBER_POWER_LEVEL))
    }

    async fn power_levels_modification_level(&self, room: &RoomId) -> Result<i64, HomeserverError> {
        self.record(Call::PowerLevelsModificationLevel { room: room.clone() })
            .await;
        let state = self.state.lock().await;
        fail_if_scripted(&state, Operation::PowerLevelsModificationLevel)?;
        Ok(state
            .power_levels_modification_levels
            .get(room)
            .copied()
            .unwrap_or(DEFAULT_POWER_LEVELS_MODIFICATION_LEVEL))
    }

    async fn allow_call_member_state(&self, room: &RoomId) -> Result<(), HomeserverError> {
        self.record(Call::AllowCallMemberState { room: room.clone() })
            .await;
        let state = self.state.lock().await;
        fail_if_scripted(&state, Operation::AllowCallMemberState)
    }

    async fn call_state(&self, room: &RoomId) -> Result<RoomCallState, HomeserverError> {
        self.record(Call::CallState { room: room.clone() }).await;
        let state = self.state.lock().await;
        fail_if_scripted(&state, Operation::CallState)?;
        Ok(state
            .call_states
            .get(room)
            .cloned()
            .unwrap_or_else(active_call_state))
    }

    async fn register_user(
        &self,
        localpart: &GuestLocalpart,
        password: &GuestPassword,
    ) -> Result<MatrixUserId, HomeserverError> {
        self.record(Call::RegisterUser {
            localpart: localpart.clone(),
            password: password.clone(),
        })
        .await;
        let state = self.state.lock().await;
        fail_if_scripted(&state, Operation::RegisterUser)?;
        MatrixUserId::parse(&format!("@{}:{FAKE_SERVER_NAME}", localpart.as_str())).map_err(
            |error| HomeserverError::Api {
                status: 500,
                body: format!("fake homeserver could not build user id: {error}"),
            },
        )
    }

    async fn invite(&self, room: &RoomId, user: &MatrixUserId) -> Result<(), HomeserverError> {
        self.record(Call::Invite {
            room: room.clone(),
            user: user.clone(),
        })
        .await;
        let state = self.state.lock().await;
        fail_if_scripted(&state, Operation::Invite)
    }

    async fn join(&self, room: &RoomId, user: &MatrixUserId) -> Result<(), HomeserverError> {
        self.record(Call::Join {
            room: room.clone(),
            user: user.clone(),
        })
        .await;
        let state = self.state.lock().await;
        fail_if_scripted(&state, Operation::Join)
    }

    async fn ensure_power_level(
        &self,
        room: &RoomId,
        user: &MatrixUserId,
        min_pl: i64,
    ) -> Result<(), HomeserverError> {
        self.record(Call::EnsurePowerLevel {
            room: room.clone(),
            user: user.clone(),
            min_pl,
        })
        .await;
        let state = self.state.lock().await;
        fail_if_scripted(&state, Operation::EnsurePowerLevel)
    }

    async fn login(&self, user: &MatrixUserId) -> Result<GuestLogin, HomeserverError> {
        self.record(Call::Login { user: user.clone() }).await;
        let mut state = self.state.lock().await;
        fail_if_scripted(&state, Operation::Login)?;
        let scripted = state.scripted_logins.get(user).cloned();
        let login = match scripted {
            Some(login) => login,
            None => {
                state.next_login_token += 1;
                let token =
                    AccessToken::parse(&format!("fake-access-token-{}", state.next_login_token))
                        .map_err(|error| HomeserverError::Api {
                            status: 500,
                            body: format!("fake homeserver could not build access token: {error}"),
                        })?;
                let device_id = DeviceId::parse(&format!("fake-device-{}", state.next_login_token))
                    .map_err(|error| HomeserverError::Api {
                        status: 500,
                        body: format!("fake homeserver could not build device id: {error}"),
                    })?;
                GuestLogin { token, device_id }
            }
        };
        state.issued_tokens.insert(
            login.token.clone(),
            Whoami {
                user: user.clone(),
                device_id: Some(login.device_id.clone()),
            },
        );
        Ok(login)
    }

    async fn deactivate(
        &self,
        user: &MatrixUserId,
        token: &AccessToken,
        password: &GuestPassword,
    ) -> Result<(), HomeserverError> {
        self.record(Call::Deactivate {
            user: user.clone(),
            token: token.clone(),
            password: password.clone(),
        })
        .await;
        let state = self.state.lock().await;
        fail_if_scripted(&state, Operation::Deactivate)
    }

    async fn whoami(&self, token: &AccessToken) -> Result<Whoami, HomeserverError> {
        self.record(Call::Whoami {
            token: token.clone(),
        })
        .await;
        let state = self.state.lock().await;
        if let Some(scripted) = state.scripted_whoami.get(token) {
            return scripted.clone();
        }
        fail_if_scripted(&state, Operation::Whoami)?;
        match state.issued_tokens.get(token) {
            Some(session) => Ok(session.clone()),
            None => Err(HomeserverError::Api {
                status: 401,
                body: "M_UNKNOWN_TOKEN".to_owned(),
            }),
        }
    }

    async fn send_text(&self, room: &RoomId, body: &str) -> Result<(), HomeserverError> {
        self.record(Call::SendText {
            room: room.clone(),
            body: body.to_owned(),
        })
        .await;
        let state = self.state.lock().await;
        fail_if_scripted(&state, Operation::SendText)
    }
}

/// In-memory [`LinkRepository`] for tests.
///
/// `expired_with_guests` reads guests from a shared store; use
/// [`InMemoryLinks::with_guests`] to share it with an [`InMemoryGuests`].
/// A standalone `InMemoryLinks::new()` reports expired links with no guests.
/// Guests marked swept through a shared [`InMemoryGuests`] are omitted from
/// `expired_with_guests`, and links whose guests were all swept are dropped.
/// Revoked links are listed only while they still have unswept guests.
pub struct InMemoryLinks {
    links: Mutex<HashMap<LinkId, Link>>,
    guests: Arc<Mutex<HashMap<GuestId, Guest>>>,
    swept: Arc<Mutex<HashSet<GuestId>>>,
}

impl InMemoryLinks {
    /// Creates an empty link repository with its own empty guest view.
    pub fn new() -> Self {
        Self {
            links: Mutex::new(HashMap::new()),
            guests: Arc::new(Mutex::new(HashMap::new())),
            swept: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    /// Creates an empty link repository that reads guests from `guests`.
    pub fn with_guests(guests: &InMemoryGuests) -> Self {
        Self {
            links: Mutex::new(HashMap::new()),
            guests: Arc::clone(&guests.guests),
            swept: Arc::clone(&guests.swept),
        }
    }
}

impl Default for InMemoryLinks {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl LinkRepository for InMemoryLinks {
    async fn insert(&self, link: &Link) -> Result<(), RepoError> {
        self.links.lock().await.insert(link.id, link.clone());
        Ok(())
    }

    async fn find_by_token(&self, token: &LinkToken) -> Result<Option<Link>, RepoError> {
        let links = self.links.lock().await;
        Ok(links.values().find(|link| &link.token == token).cloned())
    }

    async fn find_active_by_room(&self, room: &RoomId) -> Result<Option<Link>, RepoError> {
        let links = self.links.lock().await;
        Ok(links
            .values()
            .find(|link| &link.room == room && link.status == LinkStatus::Active)
            .cloned())
    }

    async fn save(&self, link: &Link) -> Result<(), RepoError> {
        let mut links = self.links.lock().await;
        match links.get_mut(&link.id) {
            Some(existing) => {
                *existing = link.clone();
                Ok(())
            }
            None => Err(RepoError::Storage(format!("link {} not found", link.id.0))),
        }
    }

    async fn expired_with_guests(
        &self,
        now: DateTime<Utc>,
    ) -> Result<Vec<(Link, Vec<Guest>)>, RepoError> {
        let links = self.links.lock().await;
        let guest_store = self.guests.lock().await;
        let swept = self.swept.lock().await;
        let mut candidates: Vec<Link> = links
            .values()
            .filter(|link| match link.status {
                LinkStatus::Active => {
                    matches!(link.is_usable(now), LinkUsable::No(Reason::Expired))
                }
                LinkStatus::Revoked => true,
            })
            .cloned()
            .collect();
        candidates.sort_by_key(|link| (link.created_at, link.id.0));
        let expired_with_guests = candidates
            .into_iter()
            .filter_map(|link| {
                let existing = guest_store
                    .values()
                    .filter(|guest| guest.link == link.id)
                    .count();
                let mut guests: Vec<Guest> = guest_store
                    .values()
                    .filter(|guest| guest.link == link.id && !swept.contains(&guest.id))
                    .cloned()
                    .collect();
                if existing > 0 && guests.is_empty() {
                    return None;
                }
                if link.status == LinkStatus::Revoked && guests.is_empty() {
                    return None;
                }
                guests.sort_by_key(|guest| (guest.created_at, guest.id.0));
                Some((link, guests))
            })
            .collect();
        Ok(expired_with_guests)
    }
}

/// In-memory [`GuestRepository`] for tests.
///
/// Inserts behave like the storage uniqueness constraint on
/// `(link, session)`: inserting a guest with the same link and session as an
/// existing guest replaces that guest.
pub struct InMemoryGuests {
    guests: Arc<Mutex<HashMap<GuestId, Guest>>>,
    swept: Arc<Mutex<HashSet<GuestId>>>,
}

impl InMemoryGuests {
    /// Creates an empty guest repository.
    pub fn new() -> Self {
        Self {
            guests: Arc::new(Mutex::new(HashMap::new())),
            swept: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    /// Returns whether `guest` has been marked swept.
    pub async fn is_swept(&self, guest: &GuestId) -> bool {
        self.swept.lock().await.contains(guest)
    }
}

impl Default for InMemoryGuests {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl GuestRepository for InMemoryGuests {
    async fn insert(&self, guest: &Guest) -> Result<(), RepoError> {
        let mut guests = self.guests.lock().await;
        guests.retain(|_, existing| {
            !(existing.link == guest.link && existing.session == guest.session)
        });
        guests.insert(guest.id, guest.clone());
        Ok(())
    }

    async fn find_by_session_and_link(
        &self,
        session: &SessionId,
        link: &LinkId,
    ) -> Result<Option<Guest>, RepoError> {
        let guests = self.guests.lock().await;
        Ok(guests
            .values()
            .find(|guest| &guest.session == session && guest.link == *link)
            .cloned())
    }

    async fn count_by_link(&self, link: &LinkId) -> Result<u32, RepoError> {
        let guests = self.guests.lock().await;
        let count = guests.values().filter(|guest| guest.link == *link).count();
        u32::try_from(count)
            .map_err(|error| RepoError::Storage(format!("guest count overflow: {error}")))
    }

    async fn list_by_link(&self, link: &LinkId) -> Result<Vec<Guest>, RepoError> {
        let guests = self.guests.lock().await;
        let mut list: Vec<Guest> = guests
            .values()
            .filter(|guest| guest.link == *link)
            .cloned()
            .collect();
        list.sort_by_key(|guest| (guest.created_at, guest.id.0));
        Ok(list)
    }

    async fn mark_swept(&self, guest: &GuestId) -> Result<(), RepoError> {
        self.swept.lock().await.insert(*guest);
        Ok(())
    }
}

/// [`GuestRepository`] wrapper that fails `mark_swept` for one guest.
///
/// Delegates every operation to an inner [`InMemoryGuests`]; `mark_swept`
/// returns the configured error for `failing_guest` without marking it swept.
pub struct FailingMarkSwept {
    inner: InMemoryGuests,
    failing_guest: GuestId,
    error: RepoError,
}

impl FailingMarkSwept {
    /// Wraps a fresh in-memory store whose `mark_swept` fails for `failing_guest`.
    pub fn new(failing_guest: GuestId, error: RepoError) -> Self {
        Self {
            inner: InMemoryGuests::new(),
            failing_guest,
            error,
        }
    }

    /// Returns the wrapped in-memory guest store.
    pub fn inner(&self) -> &InMemoryGuests {
        &self.inner
    }

    /// Returns whether `guest` was marked swept through the inner store.
    pub async fn is_swept(&self, guest: &GuestId) -> bool {
        self.inner.is_swept(guest).await
    }
}

#[async_trait]
impl GuestRepository for FailingMarkSwept {
    async fn insert(&self, guest: &Guest) -> Result<(), RepoError> {
        self.inner.insert(guest).await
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
        if guest == &self.failing_guest {
            return Err(self.error.clone());
        }
        self.inner.mark_swept(guest).await
    }
}

/// In-memory [`CommandEvents`] deduplication store for tests.
#[derive(Default)]
pub struct InMemoryCommandEvents {
    seen: Mutex<HashSet<String>>,
}

impl InMemoryCommandEvents {
    /// Creates an empty command-events store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns whether `event_id` has already been marked seen.
    pub async fn is_seen(&self, event_id: &str) -> bool {
        self.seen.lock().await.contains(event_id)
    }
}

#[async_trait]
impl CommandEvents for InMemoryCommandEvents {
    async fn mark_command_seen(&self, event_id: &str) -> Result<bool, RepoError> {
        Ok(self.seen.lock().await.insert(event_id.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::time::Duration;

    use chrono::{DateTime, TimeDelta, Utc};
    use uuid::Uuid;

    use super::*;
    use crate::domain::ids::{
        AccessToken, GuestLocalpart, LinkToken, MatrixUserId, RoomId, SessionId,
    };

    fn at(seconds: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(seconds, 0).expect("valid timestamp should build")
    }

    fn room(raw: &str) -> RoomId {
        RoomId::parse(raw).expect("valid room id should parse")
    }

    fn user(raw: &str) -> MatrixUserId {
        MatrixUserId::parse(raw).expect("valid user id should parse")
    }

    #[test]
    fn fake_token_generator_is_unique() {
        let generator = FakeTokenGenerator::new();
        let mut links = HashSet::new();
        let mut sessions = HashSet::new();
        let mut localparts = HashSet::new();
        let mut passwords = HashSet::new();

        for _ in 0..16 {
            let link = generator.link_token();
            assert_eq!(link.as_str().len(), 22);
            assert!(links.insert(link));

            let session = generator.session_id();
            assert_eq!(session.as_str().len(), 22);
            assert!(sessions.insert(session));

            let localpart = generator.guest_localpart();
            assert!(localpart.as_str().starts_with("guest_"));
            assert_eq!(localpart.as_str().len(), 22);
            assert!(localparts.insert(localpart));

            let password = generator.guest_password();
            assert!(!password.expose_secret().is_empty());
            assert!(passwords.insert(password.expose_secret().to_owned()));
        }

        assert_eq!(links.len(), 16);
        assert_eq!(sessions.len(), 16);
        assert_eq!(localparts.len(), 16);
        assert_eq!(passwords.len(), 16);

        let fresh = FakeTokenGenerator::new();
        assert_eq!(fresh.link_token().as_str(), "link000000000000000001");
        assert_eq!(fresh.session_id().as_str(), "sess000000000000000001");
        assert_eq!(fresh.guest_localpart().as_str(), "guest_0000000000000001");
        assert_eq!(
            fresh.guest_password().expose_secret(),
            "fake-guest-password-1"
        );
        assert!(format!("{:?}", fresh.guest_password()).contains("REDACTED"));
    }

    #[test]
    fn fake_clock_advances_time() {
        let clock = FakeClock::new(at(1_000));

        assert_eq!(clock.now(), at(1_000));

        clock.advance(TimeDelta::seconds(60));

        assert_eq!(clock.now(), at(1_060));
    }

    #[tokio::test]
    async fn fake_homeserver_records_calls() {
        let hs = FakeHomeserver::new();
        let room_id = room("!room:example.com");
        let localpart = GuestLocalpart::parse("guest_0123456789abcdef")
            .expect("valid guest localpart should parse");
        let password = GuestPassword::new("guest-pw");

        let registered = hs
            .register_user(&localpart, &password)
            .await
            .expect("register should succeed");
        assert_eq!(registered.as_str(), "@guest_0123456789abcdef:example.com");
        hs.invite(&room_id, &registered)
            .await
            .expect("invite should succeed");
        hs.join(&room_id, &registered)
            .await
            .expect("join should succeed");
        hs.ensure_power_level(&room_id, &registered, 0)
            .await
            .expect("ensure_power_level should succeed");
        let login = hs.login(&registered).await.expect("login should succeed");
        let token = login.token.clone();
        assert_eq!(token.as_str(), "fake-access-token-1");
        assert_eq!(login.device_id.as_str(), "fake-device-1");
        assert_eq!(
            hs.whoami(&token).await.expect("whoami should succeed"),
            Whoami {
                user: registered.clone(),
                device_id: Some(login.device_id),
            }
        );
        assert_eq!(
            hs.user_power_level(&room_id, &registered)
                .await
                .expect("power level should succeed"),
            100
        );
        assert!(
            hs.bot_can_invite(&room_id)
                .await
                .expect("bot_can_invite should succeed")
        );
        assert!(
            hs.call_state(&room_id)
                .await
                .expect("call_state should succeed")
                .is_active(at(1_000))
        );
        hs.send_text(&room_id, "hello")
            .await
            .expect("send_text should succeed");

        let calls = hs.calls().await;
        assert!(matches!(
            calls.as_slice(),
            [
                Call::RegisterUser { localpart: l, password: p },
                Call::Invite { room: r1, user: u1 },
                Call::Join { room: r2, user: u2 },
                Call::EnsurePowerLevel { room: r3, user: u3, min_pl: 0 },
                Call::Login { user: u4 },
                Call::Whoami { token: t },
                Call::UserPowerLevel { room: r4, user: u5 },
                Call::BotCanInvite { room: r5 },
                Call::CallState { room: r6 },
                Call::SendText { room: r7, body },
            ] if l == &localpart
                && p.expose_secret() == "guest-pw"
                && r1 == &room_id && u1 == &registered
                && r2 == &room_id && u2 == &registered
                && r3 == &room_id && u3 == &registered
                && u4 == &registered
                && t == &token
                && r4 == &room_id && u5 == &registered
                && r5 == &room_id
                && r6 == &room_id
                && r7 == &room_id && body == "hello"
        ));
    }

    #[tokio::test]
    async fn fake_homeserver_models_power_configuration() {
        let hs = FakeHomeserver::new();
        let room_id = room("!room:example.com");

        assert_eq!(
            hs.power_levels_modification_level(&room_id).await,
            Ok(DEFAULT_POWER_LEVELS_MODIFICATION_LEVEL)
        );
        hs.set_power_levels_modification_level(&room_id, 80).await;
        assert_eq!(hs.power_levels_modification_level(&room_id).await, Ok(80));

        assert_eq!(hs.allow_call_member_state(&room_id).await, Ok(()));
        let error = HomeserverError::Api {
            status: 403,
            body: "M_FORBIDDEN".to_owned(),
        };
        hs.set_failure(Operation::AllowCallMemberState, error.clone())
            .await;
        assert_eq!(hs.allow_call_member_state(&room_id).await, Err(error));
        hs.clear_failure(Operation::AllowCallMemberState).await;
        assert_eq!(hs.allow_call_member_state(&room_id).await, Ok(()));

        assert_eq!(
            hs.calls().await,
            vec![
                Call::PowerLevelsModificationLevel {
                    room: room_id.clone(),
                },
                Call::PowerLevelsModificationLevel {
                    room: room_id.clone(),
                },
                Call::AllowCallMemberState {
                    room: room_id.clone(),
                },
                Call::AllowCallMemberState {
                    room: room_id.clone(),
                },
                Call::AllowCallMemberState { room: room_id },
            ]
        );
    }

    #[tokio::test]
    async fn fake_homeserver_scripts_responses_and_failures() {
        let hs = FakeHomeserver::new();
        let room_id = room("!room:example.com");
        let guest = user("@guest_0123456789abcdef:example.com");
        let error = HomeserverError::Api {
            status: 403,
            body: "M_FORBIDDEN".to_owned(),
        };

        hs.set_user_power_level(&room_id, &guest, 0).await;
        assert_eq!(hs.user_power_level(&room_id, &guest).await, Ok(0));

        hs.set_bot_can_invite(&room_id, false).await;
        assert_eq!(hs.bot_can_invite(&room_id).await, Ok(false));

        hs.set_bot_power_level(&room_id, 25).await;
        assert_eq!(hs.bot_power_level(&room_id).await, Ok(25));

        hs.set_required_call_member_power_level(&room_id, 0).await;
        assert_eq!(hs.required_call_member_power_level(&room_id).await, Ok(0));

        hs.set_call_state(
            &room_id,
            RoomCallState {
                memberships: vec![],
            },
        )
        .await;
        assert!(
            !hs.call_state(&room_id)
                .await
                .expect("call state")
                .is_active(at(1_000))
        );

        hs.set_failure(Operation::Invite, error.clone()).await;
        assert_eq!(hs.invite(&room_id, &guest).await, Err(error.clone()));
        hs.clear_failure(Operation::Invite).await;
        assert_eq!(hs.invite(&room_id, &guest).await, Ok(()));

        let scripted_token =
            AccessToken::parse("scripted-token").expect("valid access token should parse");
        let scripted_device =
            DeviceId::parse("SCRIPTEDDEVICE").expect("valid device id should parse");
        hs.script_login(&guest, &scripted_token, &scripted_device)
            .await;
        assert_eq!(
            hs.login(&guest).await,
            Ok(GuestLogin {
                token: scripted_token,
                device_id: scripted_device.clone(),
            })
        );

        let dead_token = AccessToken::parse("dead-token").expect("valid access token should parse");
        let other = user("@other:example.com");
        hs.script_whoami(
            &dead_token,
            Ok(Whoami {
                user: other.clone(),
                device_id: None,
            }),
        )
        .await;
        assert_eq!(
            hs.whoami(&dead_token).await,
            Ok(Whoami {
                user: other,
                device_id: None,
            })
        );

        let unknown = AccessToken::parse("unknown-token").expect("valid access token should parse");
        assert!(matches!(
            hs.whoami(&unknown).await,
            Err(HomeserverError::Api { status: 401, .. })
        ));
    }

    #[tokio::test]
    async fn in_memory_links_roundtrip() {
        let links = InMemoryLinks::new();
        let room_id = room("!room:example.com");
        let token =
            LinkToken::parse("link000000000000000001").expect("valid link token should parse");
        let created = at(1_000);
        let link = Link::new(
            room_id.clone(),
            token.clone(),
            created,
            Duration::from_secs(100),
            3,
        );

        links.insert(&link).await.expect("insert should succeed");
        assert_eq!(
            links
                .find_by_token(&token)
                .await
                .expect("lookup should succeed"),
            Some(link.clone())
        );
        assert_eq!(
            links
                .find_active_by_room(&room_id)
                .await
                .expect("lookup should succeed"),
            Some(link.clone())
        );

        let mut revoked = link.clone();
        revoked.revoke();
        links.save(&revoked).await.expect("save should succeed");
        assert_eq!(
            links
                .find_by_token(&token)
                .await
                .expect("lookup should succeed"),
            Some(revoked)
        );
        assert_eq!(
            links
                .find_active_by_room(&room_id)
                .await
                .expect("lookup should succeed"),
            None
        );
    }

    #[tokio::test]
    async fn in_memory_guests_roundtrip_and_upsert() {
        let guests = InMemoryGuests::new();
        let link_id = LinkId(Uuid::from_u128(1));
        let session =
            SessionId::parse("sess000000000000000001").expect("valid session id should parse");
        let guest_user = user("@guest_0123456789abcdef:example.com");
        let token =
            AccessToken::parse("fake-access-token-1").expect("valid access token should parse");
        let guest = Guest::new(
            link_id,
            session.clone(),
            guest_user.clone(),
            token.clone(),
            None,
            GuestPassword::new("pw-1"),
            at(1_000),
        );

        guests.insert(&guest).await.expect("insert should succeed");
        assert_eq!(
            guests
                .find_by_session_and_link(&session, &link_id)
                .await
                .expect("lookup should succeed"),
            Some(guest.clone())
        );
        assert_eq!(
            guests
                .count_by_link(&link_id)
                .await
                .expect("count should succeed"),
            1
        );
        assert_eq!(
            guests
                .list_by_link(&link_id)
                .await
                .expect("list should succeed"),
            vec![guest.clone()]
        );

        let replacement = Guest::new(
            link_id,
            session.clone(),
            guest_user,
            token,
            None,
            GuestPassword::new("pw-2"),
            at(1_001),
        );
        guests
            .insert(&replacement)
            .await
            .expect("replacement insert should succeed");
        assert_eq!(
            guests
                .find_by_session_and_link(&session, &link_id)
                .await
                .expect("lookup should succeed"),
            Some(replacement.clone())
        );
        assert_eq!(
            guests
                .count_by_link(&link_id)
                .await
                .expect("count should succeed"),
            1
        );
        assert_eq!(
            guests
                .list_by_link(&link_id)
                .await
                .expect("list should succeed"),
            vec![replacement]
        );
    }

    #[tokio::test]
    async fn in_memory_links_expired_with_guests_uses_shared_store() {
        let guests = InMemoryGuests::new();
        let links = InMemoryLinks::with_guests(&guests);
        let created = at(1_000);
        let expired = Link::new(
            room("!expired:example.com"),
            LinkToken::parse("link000000000000000001").expect("valid token"),
            created,
            Duration::from_secs(60),
            5,
        );
        let active = Link::new(
            room("!active:example.com"),
            LinkToken::parse("link000000000000000002").expect("valid token"),
            created,
            Duration::from_secs(600),
            5,
        );
        links.insert(&expired).await.expect("insert should succeed");
        links.insert(&active).await.expect("insert should succeed");

        let guest = Guest::new(
            expired.id,
            SessionId::parse("sess000000000000000001").expect("valid session"),
            user("@guest_0123456789abcdef:example.com"),
            AccessToken::parse("fake-access-token-1").expect("valid access token"),
            None,
            GuestPassword::new("pw"),
            created,
        );
        guests
            .insert(&guest)
            .await
            .expect("guest insert should succeed");

        let expired_links = links
            .expired_with_guests(at(1_100))
            .await
            .expect("sweep query should succeed");
        assert_eq!(expired_links, vec![(expired, vec![guest])]);
    }

    #[tokio::test]
    async fn in_memory_links_expired_with_guests_excludes_swept_guests() {
        let guests = InMemoryGuests::new();
        let links = InMemoryLinks::with_guests(&guests);
        let created = at(1_000);
        let expired = Link::new(
            room("!expired:example.com"),
            LinkToken::parse("link000000000000000001").expect("valid token"),
            created,
            Duration::from_secs(60),
            5,
        );
        links.insert(&expired).await.expect("insert should succeed");
        let first = Guest::new(
            expired.id,
            SessionId::parse("sess000000000000000001").expect("valid session"),
            user("@guest_0123456789abcdef:example.com"),
            AccessToken::parse("fake-access-token-1").expect("valid access token"),
            None,
            GuestPassword::new("pw-1"),
            created,
        );
        let second = Guest::new(
            expired.id,
            SessionId::parse("sess000000000000000002").expect("valid session"),
            user("@guest_fedcba9876543210:example.com"),
            AccessToken::parse("fake-access-token-2").expect("valid access token"),
            None,
            GuestPassword::new("pw-2"),
            created + TimeDelta::seconds(1),
        );
        guests.insert(&first).await.expect("insert should succeed");
        guests.insert(&second).await.expect("insert should succeed");

        guests
            .mark_swept(&first.id)
            .await
            .expect("mark swept should succeed");
        assert!(guests.is_swept(&first.id).await);
        assert!(!guests.is_swept(&second.id).await);
        assert_eq!(
            links
                .expired_with_guests(at(1_100))
                .await
                .expect("sweep query should succeed"),
            vec![(expired.clone(), vec![second.clone()])]
        );

        guests
            .mark_swept(&second.id)
            .await
            .expect("mark swept should succeed");
        assert!(
            links
                .expired_with_guests(at(1_100))
                .await
                .expect("sweep query should succeed")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn in_memory_links_includes_revoked_link_with_unswept_guest() {
        let guests = InMemoryGuests::new();
        let links = InMemoryLinks::with_guests(&guests);
        let created = at(1_000);
        let mut revoked = Link::new(
            room("!revoked:example.com"),
            LinkToken::parse("link000000000000000001").expect("valid token"),
            created,
            Duration::from_secs(3_600),
            5,
        );
        revoked.revoke();
        let mut revoked_swept = Link::new(
            room("!revoked-swept:example.com"),
            LinkToken::parse("link000000000000000002").expect("valid token"),
            created,
            Duration::from_secs(3_600),
            5,
        );
        revoked_swept.revoke();
        let mut revoked_empty = Link::new(
            room("!revoked-empty:example.com"),
            LinkToken::parse("link000000000000000003").expect("valid token"),
            created,
            Duration::from_secs(3_600),
            5,
        );
        revoked_empty.revoke();
        for stored in [&revoked, &revoked_swept, &revoked_empty] {
            links.insert(stored).await.expect("insert should succeed");
        }
        let unswept_guest = Guest::new(
            revoked.id,
            SessionId::parse("sess000000000000000001").expect("valid session"),
            user("@guest_0123456789abcdef:example.com"),
            AccessToken::parse("fake-access-token-1").expect("valid access token"),
            None,
            GuestPassword::new("pw-1"),
            created,
        );
        let swept_guest = Guest::new(
            revoked_swept.id,
            SessionId::parse("sess000000000000000002").expect("valid session"),
            user("@guest_fedcba9876543210:example.com"),
            AccessToken::parse("fake-access-token-2").expect("valid access token"),
            None,
            GuestPassword::new("pw-2"),
            created,
        );
        guests
            .insert(&unswept_guest)
            .await
            .expect("insert should succeed");
        guests
            .insert(&swept_guest)
            .await
            .expect("insert should succeed");
        guests
            .mark_swept(&swept_guest.id)
            .await
            .expect("mark swept should succeed");

        assert_eq!(
            links
                .expired_with_guests(created)
                .await
                .expect("sweep query should succeed"),
            vec![(revoked.clone(), vec![unswept_guest.clone()])]
        );

        guests
            .mark_swept(&unswept_guest.id)
            .await
            .expect("mark swept should succeed");
        assert!(
            links
                .expired_with_guests(created)
                .await
                .expect("sweep query should succeed")
                .is_empty()
        );
    }
}
