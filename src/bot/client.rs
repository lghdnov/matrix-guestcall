//! E2EE-capable Matrix bot client backed by `matrix-sdk`.
//!
//! The bot logs in through the existing appservice login port, restores the
//! session into a persistent SQLite `matrix-sdk` store, runs a monitored sync
//! loop and routes decrypted room commands through the same use cases and
//! reply builder as the appservice transaction path.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use matrix_sdk::authentication::matrix::MatrixSession;
use matrix_sdk::config::SyncSettings;
use matrix_sdk::deserialized_responses::EncryptionInfo;
use matrix_sdk::event_handler::Ctx;
use matrix_sdk::ruma::events::room::message::{
    MessageType, RoomMessageEventContent, SyncRoomMessageEvent,
};
use matrix_sdk::ruma::{OwnedDeviceId, OwnedUserId};
use matrix_sdk::store::RoomLoadSettings;
use matrix_sdk::{Client, Room, SessionMeta, SessionTokens};
use sqlx::SqlitePool;
use tokio::task::JoinHandle;

use crate::app::create_link::CreateLink;
use crate::app::ports::{CommandEvents, HomeserverError, HomeserverPort};
use crate::app::revoke_link::RevokeLink;
use crate::bot::BOT_LOCALPART;
use crate::bot::commands::{CommandRoute, route_command};
use crate::config::Config;
use crate::domain::error::DomainError;
use crate::domain::ids::{DeviceId, MatrixUserId, RoomId};
use crate::http::as_api::run_room_command;
use crate::infra::sqlite::SqliteCommandEvents;

const SDK_STORE_DIR_NAME: &str = "bot-sdk";
const DEVICE_ID_FILE_NAME: &str = "bot-device-id";
const SYNC_INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const SYNC_MAX_BACKOFF: Duration = Duration::from_secs(60);

/// Errors produced while starting or running the bot.
#[derive(Debug, thiserror::Error)]
pub enum BotError {
    /// The configured bot user id could not be parsed.
    #[error("invalid bot user id: {0}")]
    BotUser(DomainError),
    /// The appservice login request failed.
    #[error("bot login failed: {0}")]
    Login(HomeserverError),
    /// A plaintext room reply through the homeserver port failed.
    #[error("plaintext send failed: {0}")]
    PlaintextSend(HomeserverError),
    /// Preparing or persisting bot files failed.
    #[error("bot store error: {0}")]
    Store(std::io::Error),
    /// The persisted bot device id is invalid.
    #[error("invalid stored bot device id: {0}")]
    DeviceId(DomainError),
    /// The bot user id was rejected by the Matrix SDK parser.
    #[error("invalid matrix sdk user id: {0}")]
    SdkUserId(matrix_sdk::IdParseError),
    /// Building the Matrix SDK client failed.
    #[error("could not build matrix sdk client: {0}")]
    Build(Box<matrix_sdk::ClientBuildError>),
    /// Restoring the Matrix SDK session failed.
    #[error("could not restore matrix session: {0}")]
    Restore(matrix_sdk::Error),
    /// Sending through the Matrix SDK failed.
    #[error("encrypted send failed: {0}")]
    Send(matrix_sdk::Error),
    /// The SDK does not know the target room.
    #[error("unknown room {0}")]
    UnknownRoom(String),
    /// The target room id is not valid for the Matrix SDK.
    #[error("invalid sdk room id: {0}")]
    InvalidRoomId(String),
}

/// Seam over the Matrix SDK for sending encrypted room replies.
///
/// The production implementation wraps the SDK client; tests substitute a
/// recording fake to assert which send path was selected.
#[async_trait]
pub trait BotSession: Send + Sync {
    /// Sends `body` through the SDK session, encrypting it when the room is
    /// encrypted.
    async fn send_encrypted(&self, room: &RoomId, body: &str) -> Result<(), BotError>;
}

/// Dependencies shared by the sync handler, the SDK session and unit tests.
pub struct BotDeps {
    /// Public base URL used to build guest links in replies.
    pub public_url: String,
    /// Bot's Matrix user id, used to suppress its own echoed messages.
    pub bot_user: MatrixUserId,
    /// Homeserver port used for plaintext replies and use-case operations.
    pub homeserver: Arc<dyn HomeserverPort>,
    /// Create-link use case.
    pub create_link: Arc<CreateLink>,
    /// Revoke-link use case.
    pub revoke_link: Arc<RevokeLink>,
    /// Command deduplication shared with the appservice transaction path.
    pub command_events: Arc<dyn CommandEvents>,
    /// Encrypted send path.
    pub session: Arc<dyn BotSession>,
}

/// A room message delivered to the bot sync handler.
#[derive(Debug, Clone, Copy)]
pub struct IncomingMessage<'a> {
    /// Matrix event id used for cross-path deduplication.
    pub event_id: &'a str,
    /// Room the message was sent in.
    pub room_id: &'a str,
    /// Sender of the message.
    pub sender: &'a str,
    /// Message body text.
    pub body: &'a str,
    /// Whether the room is encrypted; selects the encrypted reply path.
    pub encrypted_room: bool,
}

/// Entry point for a room message: routes, deduplicates, executes the command
/// and sends the reply through the selected path.
pub async fn handle_message(deps: &BotDeps, message: IncomingMessage<'_>) {
    let routed = match route_command(
        &deps.bot_user,
        message.sender,
        message.body,
        message.encrypted_room,
    ) {
        CommandRoute::Execute(routed) => routed,
        CommandRoute::Skip(reason) => {
            tracing::trace!(
                event_id = message.event_id,
                ?reason,
                "bot skipped room message"
            );
            return;
        }
    };
    let Ok(room) = RoomId::parse(message.room_id) else {
        tracing::warn!(
            room = message.room_id,
            "bot ignored message with invalid room id"
        );
        return;
    };
    let Ok(sender) = MatrixUserId::parse(message.sender) else {
        return;
    };

    match deps
        .command_events
        .mark_command_seen(message.event_id)
        .await
    {
        Ok(true) => {}
        Ok(false) => return,
        Err(error) => {
            tracing::warn!(
                %error,
                event_id = message.event_id,
                room = %room.as_str(),
                "failed to record command event; skipping"
            );
            return;
        }
    }

    let reply = run_room_command(
        &deps.create_link,
        &deps.revoke_link,
        &deps.public_url,
        &room,
        &sender,
        routed.command,
    )
    .await;
    let Some(reply) = reply else {
        return;
    };
    let result = if routed.encrypted_room {
        deps.session.send_encrypted(&room, &reply).await
    } else {
        deps.homeserver
            .send_text(&room, &reply)
            .await
            .map_err(BotError::PlaintextSend)
    };
    if let Err(error) = result {
        tracing::warn!(%error, room = %room.as_str(), "failed to send bot reply");
    }
}

/// E2EE-capable bot entry point.
pub struct BotClient;

impl BotClient {
    /// Starts the E2EE bot: logs in, restores the SDK session, registers the
    /// room message handler and spawns the monitored sync loop.
    pub async fn start(
        cfg: &Config,
        homeserver: Arc<dyn HomeserverPort>,
        create_link: Arc<CreateLink>,
        revoke_link: Arc<RevokeLink>,
        pool: SqlitePool,
    ) -> Result<JoinHandle<()>, BotError> {
        start_bot(cfg, homeserver, create_link, revoke_link, pool).await
    }
}

async fn start_bot(
    cfg: &Config,
    homeserver: Arc<dyn HomeserverPort>,
    create_link: Arc<CreateLink>,
    revoke_link: Arc<RevokeLink>,
    pool: SqlitePool,
) -> Result<JoinHandle<()>, BotError> {
    let bot_user = MatrixUserId::parse(&format!("@{BOT_LOCALPART}:{}", cfg.server_name))
        .map_err(BotError::BotUser)?;
    let store_dir = sdk_store_dir(&cfg.db_path);
    std::fs::create_dir_all(&store_dir).map_err(BotError::Store)?;

    let stored_device_id = read_device_id(&store_dir)?;
    let login = homeserver
        .login_with_device(&bot_user, stored_device_id.as_ref())
        .await
        .map_err(BotError::Login)?;
    tracing::info!(
        user = %bot_user.as_str(),
        device_id = %login.device_id.as_str(),
        "bot logged in"
    );
    std::fs::write(
        store_dir.join(DEVICE_ID_FILE_NAME),
        login.device_id.as_str(),
    )
    .map_err(BotError::Store)?;

    let client = Client::builder()
        .homeserver_url(cfg.homeserver_url.clone())
        .sqlite_store(&store_dir, None)
        .build()
        .await
        .map_err(|error| BotError::Build(Box::new(error)))?;

    let user_id = OwnedUserId::try_from(bot_user.as_str()).map_err(BotError::SdkUserId)?;
    let device_id = OwnedDeviceId::from(login.device_id.as_str());
    let session = MatrixSession {
        meta: SessionMeta { user_id, device_id },
        tokens: SessionTokens {
            access_token: login.token.as_str().to_owned(),
            refresh_token: None,
        },
    };
    client
        .matrix_auth()
        .restore_session(session, RoomLoadSettings::default())
        .await
        .map_err(BotError::Restore)?;
    tracing::info!(store = %store_dir.display(), "bot matrix-sdk session restored");

    let session: Arc<dyn BotSession> = Arc::new(SdkBotSession {
        client: client.clone(),
    });
    let deps = Arc::new(BotDeps {
        public_url: cfg.public_url.as_str().to_owned(),
        bot_user,
        homeserver,
        create_link,
        revoke_link,
        command_events: Arc::new(SqliteCommandEvents::new(pool)),
        session,
    });
    client.add_event_handler_context(deps);
    client.add_event_handler(on_room_message);

    Ok(tokio::spawn(run_sync_loop(client)))
}

/// Derives the persistent matrix-sdk store directory next to the app database.
pub fn sdk_store_dir(db_path: &Path) -> PathBuf {
    match db_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(SDK_STORE_DIR_NAME),
        _ => PathBuf::from(SDK_STORE_DIR_NAME),
    }
}

fn read_device_id(store_dir: &Path) -> Result<Option<DeviceId>, BotError> {
    let path = store_dir.join(DEVICE_ID_FILE_NAME);
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(BotError::Store(error)),
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    DeviceId::parse(trimmed)
        .map(Some)
        .map_err(BotError::DeviceId)
}

struct SdkBotSession {
    client: Client,
}

#[async_trait]
impl BotSession for SdkBotSession {
    async fn send_encrypted(&self, room: &RoomId, body: &str) -> Result<(), BotError> {
        let room_id = matrix_sdk::ruma::RoomId::parse(room.as_str())
            .map_err(|_| BotError::InvalidRoomId(room.as_str().to_owned()))?
            .to_owned();
        let sdk_room = self
            .client
            .get_room(&room_id)
            .ok_or_else(|| BotError::UnknownRoom(room.as_str().to_owned()))?;
        let content = RoomMessageEventContent::text_plain(body);
        sdk_room.send(content).await.map_err(BotError::Send)?;
        Ok(())
    }
}

async fn on_room_message(
    event: SyncRoomMessageEvent,
    room: Room,
    encryption_info: Option<EncryptionInfo>,
    deps: Ctx<Arc<BotDeps>>,
) {
    let Some(original) = event.as_original() else {
        tracing::debug!(room = %room.room_id(), "bot skipped undecryptable room message");
        return;
    };
    let MessageType::Text(text) = &original.content.msgtype else {
        return;
    };
    // A decrypted event proves the room is encrypted even if its state is
    // not known locally yet; never route a link reply through the plaintext
    // port in that case.
    let encrypted_room = room.encryption_state().is_encrypted() || encryption_info.is_some();
    tracing::debug!(
        room = %room.room_id(),
        sender = %original.sender,
        encrypted_event = encryption_info.is_some(),
        room_encrypted = encrypted_room,
        "bot received room message"
    );
    let event_id = original.event_id.to_string();
    handle_message(
        &deps.0,
        IncomingMessage {
            event_id: &event_id,
            room_id: room.room_id().as_str(),
            sender: original.sender.as_str(),
            body: &text.body,
            encrypted_room,
        },
    )
    .await;
}

async fn run_sync_loop(client: Client) {
    let mut backoff = SYNC_INITIAL_BACKOFF;
    loop {
        match client.sync(SyncSettings::default()).await {
            Ok(()) => {
                tracing::warn!("bot sync loop ended; restarting");
                backoff = SYNC_INITIAL_BACKOFF;
            }
            Err(error) => {
                tracing::warn!(%error, "bot sync failed; retrying");
            }
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(SYNC_MAX_BACKOFF);
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use chrono::{DateTime, Utc};
    use tokio::sync::Mutex;

    use super::*;
    use crate::app::create_link::LinkPolicy;
    use crate::app::ports::LinkRepository;
    use crate::app::testing::{
        Call, FakeClock, FakeHomeserver, FakeTokenGenerator, InMemoryCommandEvents, InMemoryGuests,
        InMemoryLinks,
    };

    const BOT: &str = "@guestcall:example.com";
    const ALICE: &str = "@alice:example.com";
    const ROOM: &str = "!room:example.com";

    #[derive(Default)]
    struct RecordingSession {
        sent: Mutex<Vec<(RoomId, String)>>,
    }

    #[async_trait]
    impl BotSession for RecordingSession {
        async fn send_encrypted(&self, room: &RoomId, body: &str) -> Result<(), BotError> {
            self.sent.lock().await.push((room.clone(), body.to_owned()));
            Ok(())
        }
    }

    struct Fixture {
        deps: BotDeps,
        homeserver: Arc<FakeHomeserver>,
        links: Arc<InMemoryLinks>,
        command_events: Arc<InMemoryCommandEvents>,
        session: Arc<RecordingSession>,
    }

    fn created_at() -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000, 0).expect("valid timestamp")
    }

    fn room() -> RoomId {
        RoomId::parse(ROOM).expect("valid room id")
    }

    fn fixture() -> Fixture {
        let homeserver = Arc::new(FakeHomeserver::new());
        let links = Arc::new(InMemoryLinks::new());
        let guests = Arc::new(InMemoryGuests::new());
        let command_events = Arc::new(InMemoryCommandEvents::new());
        let tokens = Arc::new(FakeTokenGenerator::new());
        let create_link = Arc::new(CreateLink::new(
            homeserver.clone(),
            links.clone(),
            Arc::new(FakeClock::new(created_at())),
            tokens,
            LinkPolicy {
                ttl: Duration::from_secs(8 * 60 * 60),
                max_guests: 5,
                min_pl: 50,
            },
        ));
        let revoke_link = Arc::new(RevokeLink::new(homeserver.clone(), links.clone(), guests));
        let session = Arc::new(RecordingSession::default());
        let session_port: Arc<dyn BotSession> = session.clone();
        let deps = BotDeps {
            public_url: "https://guest.example.com/".to_owned(),
            bot_user: MatrixUserId::parse(BOT).expect("valid bot user"),
            homeserver: homeserver.clone(),
            create_link,
            revoke_link,
            command_events: command_events.clone(),
            session: session_port,
        };
        Fixture {
            deps,
            homeserver,
            links,
            command_events,
            session,
        }
    }

    fn sent_texts(calls: &[Call]) -> Vec<(RoomId, String)> {
        calls
            .iter()
            .filter_map(|call| match call {
                Call::SendText { room, body } => Some((room.clone(), body.clone())),
                _ => None,
            })
            .collect()
    }

    fn incoming<'a>(
        event_id: &'a str,
        sender: &'a str,
        body: &'a str,
        encrypted_room: bool,
    ) -> IncomingMessage<'a> {
        IncomingMessage {
            event_id,
            room_id: ROOM,
            sender,
            body,
            encrypted_room,
        }
    }

    #[tokio::test]
    async fn should_send_encrypted_reply_through_sdk_session_in_encrypted_room() {
        // Arrange
        let fx = fixture();

        // Act
        handle_message(
            &fx.deps,
            incoming("$event-create-encrypted", ALICE, "!guestcall create", true),
        )
        .await;

        // Assert
        let sent = fx.session.sent.lock().await.clone();
        assert_eq!(
            sent,
            vec![(
                room(),
                "Guest link: https://guest.example.com/g/link000000000000000001".to_owned()
            )]
        );
        let calls = fx.homeserver.calls().await;
        assert!(
            sent_texts(&calls).is_empty(),
            "encrypted room must never use the plaintext port: {calls:?}"
        );
        assert!(
            fx.links
                .find_active_by_room(&room())
                .await
                .expect("lookup should succeed")
                .is_some()
        );
    }

    #[tokio::test]
    async fn should_send_plaintext_reply_through_homeserver_port_in_plaintext_room() {
        // Arrange
        let fx = fixture();

        // Act
        handle_message(
            &fx.deps,
            incoming("$event-create-plain", ALICE, "!guestcall create", false),
        )
        .await;

        // Assert
        let calls = fx.homeserver.calls().await;
        assert_eq!(
            sent_texts(&calls),
            vec![(
                room(),
                "Guest link: https://guest.example.com/g/link000000000000000001".to_owned()
            )]
        );
        assert!(
            fx.session.sent.lock().await.is_empty(),
            "plaintext room must not use the SDK encrypted path"
        );
    }

    #[tokio::test]
    async fn should_execute_command_once_when_sync_delivers_event_twice() {
        // Arrange
        let fx = fixture();
        let message = incoming("$event-dup", ALICE, "!guestcall create", true);

        // Act
        handle_message(&fx.deps, message).await;
        handle_message(&fx.deps, message).await;

        // Assert
        assert_eq!(
            fx.session.sent.lock().await.len(),
            1,
            "duplicate event id must execute once"
        );
        assert!(fx.command_events.is_seen("$event-dup").await);
    }

    #[tokio::test]
    async fn should_send_revoke_reply_through_encrypted_path() {
        // Arrange
        let fx = fixture();
        handle_message(
            &fx.deps,
            incoming("$event-create", ALICE, "!guestcall create", true),
        )
        .await;

        // Act
        handle_message(
            &fx.deps,
            incoming("$event-revoke", ALICE, "!guestcall revoke", true),
        )
        .await;

        // Assert
        assert_eq!(
            fx.session.sent.lock().await.clone(),
            vec![
                (
                    room(),
                    "Guest link: https://guest.example.com/g/link000000000000000001".to_owned()
                ),
                (room(), "Link revoked".to_owned()),
            ]
        );
        assert!(
            fx.links
                .find_active_by_room(&room())
                .await
                .expect("lookup should succeed")
                .is_none()
        );
    }

    #[tokio::test]
    async fn should_skip_bot_echo_guest_senders_and_non_commands() {
        // Arrange
        let fx = fixture();

        // Act
        handle_message(&fx.deps, incoming("$echo", BOT, "!guestcall create", true)).await;
        handle_message(
            &fx.deps,
            incoming(
                "$guest",
                "@guest_0123456789abcdef:example.com",
                "!guestcall create",
                true,
            ),
        )
        .await;
        handle_message(&fx.deps, incoming("$chat", ALICE, "hello", true)).await;

        // Assert
        assert!(fx.session.sent.lock().await.is_empty());
        assert!(fx.homeserver.calls().await.is_empty());
        assert!(
            fx.links
                .find_active_by_room(&room())
                .await
                .expect("lookup should succeed")
                .is_none()
        );
    }

    #[test]
    fn should_derive_sdk_store_dir_next_to_database() {
        assert_eq!(
            sdk_store_dir(Path::new("/var/lib/guestcall/state.db")),
            PathBuf::from("/var/lib/guestcall/bot-sdk")
        );
        assert_eq!(
            sdk_store_dir(Path::new("./guestcall.db")),
            PathBuf::from("./bot-sdk")
        );
        assert_eq!(
            sdk_store_dir(Path::new("guestcall.db")),
            PathBuf::from("bot-sdk")
        );
    }

    #[test]
    fn should_read_persisted_device_id_or_ignore_missing_file() {
        let dir = tempfile::tempdir().expect("temp dir");
        assert!(
            read_device_id(dir.path())
                .expect("missing device file should be fine")
                .is_none()
        );
        std::fs::write(dir.path().join(DEVICE_ID_FILE_NAME), "BOTDEVICE\n")
            .expect("device file should be written");
        assert_eq!(
            read_device_id(dir.path())
                .expect("persisted device id should parse")
                .map(|id| id.as_str().to_owned()),
            Some("BOTDEVICE".to_owned())
        );
    }
}
