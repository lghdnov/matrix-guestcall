//! Matrix appservice HTTP API.
//!
//! Handles homeserver-pushed transactions (token authentication, transaction
//! deduplication and room command execution) plus the user and room query
//! endpoints. JSON payloads are interpreted with `serde_json::Value` only at
//! this boundary; the domain and application layers stay JSON-free.

use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::DefaultBodyLimit;
use axum::extract::RawQuery;
use axum::http::header::AUTHORIZATION;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use axum::{
    Json,
    extract::{Path, State},
};
use chrono::Utc;
use serde_json::{Value, json};
use sqlx::SqlitePool;
use subtle::ConstantTimeEq;
use url::form_urlencoded;

use crate::app::create_link::{CreateLink, CreateLinkError, CreateLinkRequest};
use crate::app::join_guest::JoinGuest;
use crate::app::ports::{CommandEvents, HomeserverPort, TokenGenerator};
use crate::app::revoke_link::{RevokeError, RevokeLink};
use crate::config::Config;
use crate::domain::ids::{MatrixUserId, RoomId};
use crate::http::commands::{Command, parse_command};
use crate::infra::sqlite::mark_txn_seen;

const BEARER_SCHEME: &str = "Bearer";
const TRANSACTIONS_ROUTE: &str = "/_matrix/app/v1/transactions/{txn_id}";
const USERS_ROUTE: &str = "/_matrix/app/v1/users/{user_id}";
const ROOMS_ROUTE: &str = "/_matrix/app/v1/rooms/{room_id}";
/// Generic room reply for internal failures; details stay in logs.
pub(crate) const INTERNAL_ERROR_REPLY: &str = "Internal error, please check the service logs.";
/// Request body cap for appservice transactions. Homeserver transaction
/// batches can grow well past axum's 2 MiB default (long-lived rooms queue
/// events while the appservice is unreachable), so the limit is raised to
/// make oversized batches fail explicitly rather than silently truncating.
const MAX_TRANSACTION_BODY_BYTES: usize = 8 * 1024 * 1024;

/// Shared state for the appservice HTTP API.
#[derive(Clone)]
pub struct AppState {
    /// Validated runtime configuration.
    pub cfg: Arc<Config>,
    /// Creates guest links for room commands.
    pub create_link: Arc<CreateLink>,
    /// Revokes guest links for room commands.
    pub revoke_link: Arc<RevokeLink>,
    /// Bot-facing homeserver operations (replies, power levels, invites).
    pub homeserver: Arc<dyn HomeserverPort>,
    /// SQLite pool used for transaction deduplication.
    pub pool: SqlitePool,
    /// Shared deduplication store for executed room commands.
    pub command_events: Arc<dyn CommandEvents>,
    /// Bot's own Matrix user id, used to ignore its echoed messages.
    pub bot_user: MatrixUserId,
    /// Guest join use case backing the browser API.
    pub join_guest: Arc<JoinGuest>,
    /// Token generator used to mint opaque browser session ids.
    pub tokens: Arc<dyn TokenGenerator>,
}

/// Builds the appservice HTTP router.
pub fn as_api_router(state: AppState) -> Router {
    Router::new()
        .route(TRANSACTIONS_ROUTE, put(put_transaction))
        .route(USERS_ROUTE, get(get_query))
        .route(ROOMS_ROUTE, get(get_query))
        .layer(DefaultBodyLimit::max(MAX_TRANSACTION_BODY_BYTES))
        .with_state(state)
}

async fn put_transaction(
    State(state): State<AppState>,
    Path(txn_id): Path<String>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
    body: Bytes,
) -> Response {
    if !is_authorized(&headers, raw_query.as_deref(), &state.cfg.hs_token) {
        return unauthorized();
    }

    match mark_txn_seen(&state.pool, &txn_id, Utc::now()).await {
        Ok(true) => {}
        Ok(false) => return empty_ok(),
        Err(error) => {
            tracing::warn!(
                %error,
                txn_id = %txn_id,
                "failed to record transaction id; returning 500 so the homeserver retries"
            );
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"errcode": "M_UNKNOWN", "error": "internal server error"})),
            )
                .into_response();
        }
    }

    let payload: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(error) => {
            tracing::warn!(%error, txn_id = %txn_id, "ignoring malformed transaction payload");
            return empty_ok();
        }
    };
    let Some(events) = payload.get("events").and_then(Value::as_array) else {
        tracing::warn!(txn_id = %txn_id, "transaction payload has no events array");
        return empty_ok();
    };

    for event in events {
        process_event(&state, event).await;
    }

    empty_ok()
}

async fn get_query(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> Response {
    if !is_authorized(&headers, raw_query.as_deref(), &state.cfg.hs_token) {
        return unauthorized();
    }
    empty_ok()
}

async fn process_event(state: &AppState, event: &Value) {
    let Some(event_type) = event.get("type").and_then(Value::as_str) else {
        return;
    };
    if event_type == "m.room.member" {
        handle_membership_event(state, event).await;
        return;
    }
    if event_type != "m.room.message" {
        // Other state events (including org.matrix.msc3401.call.member) are
        // ignored: join-time call_state reads are authoritative.
        return;
    }
    if event.get("state_key").is_some() {
        return;
    }
    let Some(room_raw) = event.get("room_id").and_then(Value::as_str) else {
        return;
    };
    let Ok(room) = RoomId::parse(room_raw) else {
        tracing::warn!(room = %room_raw, "ignoring event with invalid room id");
        return;
    };
    let Some(sender_raw) = event.get("sender").and_then(Value::as_str) else {
        return;
    };
    let Ok(sender) = MatrixUserId::parse(sender_raw) else {
        tracing::warn!(sender = %sender_raw, "ignoring event with invalid sender id");
        return;
    };
    let Some(content) = event.get("content") else {
        return;
    };
    if content.get("msgtype").and_then(Value::as_str) != Some("m.text") {
        return;
    }
    let Some(body) = content.get("body").and_then(Value::as_str) else {
        return;
    };
    let Some(command) = parse_command(body) else {
        return;
    };
    if sender == state.bot_user || sender.is_guest_namespace() {
        return;
    }
    let Some(event_id) = event.get("event_id").and_then(Value::as_str) else {
        tracing::warn!(room = %room.as_str(), "ignoring command event without event_id");
        return;
    };
    match state.command_events.mark_command_seen(event_id).await {
        Ok(true) => {}
        Ok(false) => return,
        Err(error) => {
            tracing::warn!(
                %error,
                event_id = %event_id,
                room = %room.as_str(),
                "failed to record command event; skipping"
            );
            return;
        }
    }

    let reply = run_room_command(
        &state.create_link,
        &state.revoke_link,
        state.cfg.public_url.as_str(),
        &room,
        &sender,
        command,
    )
    .await;
    if let Some(reply) = reply {
        send_reply(state, &room, &reply).await;
    }
}

async fn handle_membership_event(state: &AppState, event: &Value) {
    let Some(state_key) = event.get("state_key").and_then(Value::as_str) else {
        return;
    };
    if state_key != state.bot_user.as_str() {
        return;
    }
    let Some(membership) = event
        .get("content")
        .and_then(|content| content.get("membership"))
        .and_then(Value::as_str)
    else {
        return;
    };
    if membership != "invite" {
        // The bot's own leave/ban events need no action.
        return;
    }
    let Some(room_raw) = event.get("room_id").and_then(Value::as_str) else {
        return;
    };
    let Ok(room) = RoomId::parse(room_raw) else {
        tracing::warn!(room = %room_raw, "ignoring room invite with invalid room id");
        return;
    };
    let Some(sender_raw) = event.get("sender").and_then(Value::as_str) else {
        return;
    };
    let Ok(sender) = MatrixUserId::parse(sender_raw) else {
        tracing::warn!(sender = %sender_raw, "ignoring room invite with invalid sender id");
        return;
    };
    if sender.is_guest_namespace() {
        return;
    }

    match state.homeserver.join(&room, &state.bot_user).await {
        Ok(()) => {
            tracing::info!(
                room = %room.as_str(),
                sender = %sender.as_str(),
                "accepted room invite"
            );
        }
        Err(error) => {
            tracing::warn!(
                %error,
                room = %room.as_str(),
                sender = %sender.as_str(),
                "failed to accept room invite"
            );
        }
    }
}

/// Executes a parsed room command and returns the reply body, if any.
///
/// Shared by the appservice transaction path and the E2EE bot sync path so
/// both produce byte-identical replies. `SenderIsGuest` yields `None`: guest
/// commands are suppressed silently without a room reply.
pub(crate) async fn run_room_command(
    create_link: &CreateLink,
    revoke_link: &RevokeLink,
    public_url: &str,
    room: &RoomId,
    sender: &MatrixUserId,
    command: Command,
) -> Option<String> {
    match command {
        Command::Create => run_create(create_link, public_url, room, sender).await,
        Command::Revoke => run_revoke(revoke_link, room).await,
    }
}

async fn run_create(
    create_link: &CreateLink,
    public_url: &str,
    room: &RoomId,
    sender: &MatrixUserId,
) -> Option<String> {
    let request = CreateLinkRequest {
        room: room.clone(),
        sender: sender.clone(),
    };
    match create_link.execute(request).await {
        Ok(outcome) => {
            let base = public_url.trim_end_matches('/');
            Some(format!(
                "Guest link: {base}/g/{}",
                outcome.link.token.as_str()
            ))
        }
        Err(CreateLinkError::SenderIsGuest) => None,
        Err(
            error @ (CreateLinkError::SenderBelowMinPowerLevel { .. }
            | CreateLinkError::BotCannotInvite
            | CreateLinkError::BotCannotConfigureRoom { .. }),
        ) => Some(error.to_string()),
        Err(error @ (CreateLinkError::Repo(_) | CreateLinkError::Homeserver(_))) => {
            tracing::warn!(%error, room = %room.as_str(), "create link command failed");
            Some(INTERNAL_ERROR_REPLY.to_owned())
        }
    }
}

async fn run_revoke(revoke_link: &RevokeLink, room: &RoomId) -> Option<String> {
    match revoke_link.execute(room).await {
        Ok(()) => Some("Link revoked".to_owned()),
        Err(RevokeError::NoActiveLink) => Some("No active guest link in this room".to_owned()),
        Err(error @ RevokeError::Repo(_)) => {
            tracing::warn!(%error, room = %room.as_str(), "revoke link command failed");
            Some(INTERNAL_ERROR_REPLY.to_owned())
        }
    }
}

async fn send_reply(state: &AppState, room: &RoomId, body: &str) {
    if let Err(error) = state.homeserver.send_text(room, body).await {
        tracing::warn!(%error, room = %room.as_str(), "failed to send bot reply");
    }
}

fn is_authorized(headers: &HeaderMap, raw_query: Option<&str>, expected: &str) -> bool {
    let header_ok = bearer_token(headers).is_some_and(|token| constant_time_eq(token, expected));
    let query_ok = query_token(raw_query)
        .as_deref()
        .is_some_and(|token| constant_time_eq(token, expected));
    header_ok || query_ok
}

fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case(BEARER_SCHEME) {
        return None;
    }
    let token = token.trim();
    (!token.is_empty()).then_some(token)
}

fn query_token(raw_query: Option<&str>) -> Option<String> {
    let raw = raw_query?;
    form_urlencoded::parse(raw.as_bytes())
        .find(|(key, _)| key == "access_token")
        .map(|(_, value)| value.into_owned())
}

fn constant_time_eq(provided: &str, expected: &str) -> bool {
    provided.as_bytes().ct_eq(expected.as_bytes()).into()
}

fn empty_ok() -> Response {
    (StatusCode::OK, Json(json!({}))).into_response()
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({"errcode": "M_FORBIDDEN", "error": "invalid hs_token"})),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use async_trait::async_trait;
    use axum::Router;
    use axum::body::Body;
    use axum::http::header::{AUTHORIZATION, CONTENT_TYPE};
    use axum::http::{Request, StatusCode};
    use chrono::{DateTime, Utc};
    use http_body_util::BodyExt;
    use serde_json::{Value, json};
    use sqlx::SqlitePool;
    use tempfile::TempDir;
    use tower::ServiceExt;
    use url::Url;

    use super::*;
    use crate::app::create_link::{CreateLink, LinkPolicy};
    use crate::app::join_guest::JoinGuest;
    use crate::app::ports::{HomeserverError, LinkRepository, RepoError, TokenGenerator};
    use crate::app::revoke_link::RevokeLink;
    use crate::app::testing::{
        Call, FakeClock, FakeHomeserver, FakeTokenGenerator, InMemoryCommandEvents, InMemoryGuests,
        InMemoryLinks, Operation,
    };
    use crate::bot::client::BotError;
    use crate::bot::client::{BotDeps, BotSession, IncomingMessage, handle_message};
    use crate::config::Config;
    use crate::domain::guest::Guest;
    use crate::domain::ids::{LinkToken, MatrixUserId, RoomId};
    use crate::domain::link::{Link, LinkStatus};

    const HS_TOKEN: &str = "hs-secret-token";
    const ROOM: &str = "!room:example.com";
    const BOT: &str = "@guestcall:example.com";
    const ALICE: &str = "@alice:example.com";
    const GUEST: &str = "@guest_0123456789abcdef:example.com";

    fn created_at() -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000, 0).expect("valid timestamp should build")
    }

    fn room() -> RoomId {
        RoomId::parse(ROOM).expect("valid room id should parse")
    }

    fn user(raw: &str) -> MatrixUserId {
        MatrixUserId::parse(raw).expect("valid user id should parse")
    }

    fn make_config() -> Config {
        Config {
            bind: "127.0.0.1:0".parse().expect("valid bind address"),
            public_url: Url::parse("https://guest.example.com/").expect("valid public url"),
            homeserver_url: "http://localhost:6167".to_owned(),
            public_homeserver_url: "http://localhost:6167".to_owned(),
            server_name: "example.com".to_owned(),
            as_token: "as-secret-token".to_owned(),
            hs_token: HS_TOKEN.to_owned(),
            link_ttl: Duration::from_secs(8 * 60 * 60),
            max_guests: 5,
            create_min_power_level: 50,
            db_path: PathBuf::from("unused.db"),
            static_dir: PathBuf::from("unused-static"),
            join_rate_limit: 10,
            sweep_interval: Duration::from_secs(60),
            bot_sync: true,
        }
    }

    async fn temp_db() -> (SqlitePool, TempDir) {
        let dir = tempfile::tempdir().expect("temp dir should be created");
        let url = format!("sqlite://{}", dir.path().join("test.db").display());
        let pool = crate::infra::sqlite::connect(&url)
            .await
            .expect("temp database should connect");
        (pool, dir)
    }

    fn link_policy() -> LinkPolicy {
        LinkPolicy {
            ttl: Duration::from_secs(8 * 60 * 60),
            max_guests: 5,
            min_pl: 50,
        }
    }

    struct Fixture {
        router: Router,
        homeserver: Arc<FakeHomeserver>,
        links: Arc<InMemoryLinks>,
        guests: Arc<InMemoryGuests>,
        command_events: Arc<InMemoryCommandEvents>,
        pool: SqlitePool,
        _dir: TempDir,
    }

    impl Fixture {
        async fn new() -> Self {
            let homeserver = Arc::new(FakeHomeserver::new());
            let links = Arc::new(InMemoryLinks::new());
            let guests = Arc::new(InMemoryGuests::new());
            let command_events = Arc::new(InMemoryCommandEvents::new());
            let tokens: Arc<dyn TokenGenerator> = Arc::new(FakeTokenGenerator::new());
            let create_link = Arc::new(CreateLink::new(
                homeserver.clone(),
                links.clone(),
                Arc::new(FakeClock::new(created_at())),
                tokens.clone(),
                link_policy(),
            ));
            let revoke_link = Arc::new(RevokeLink::new(
                homeserver.clone(),
                links.clone(),
                guests.clone(),
            ));
            let join_guest = Arc::new(JoinGuest::new(
                homeserver.clone(),
                guests.clone(),
                links.clone(),
                Arc::new(FakeClock::new(created_at())),
                tokens.clone(),
                "https://matrix.example.com".to_owned(),
            ));
            let (pool, dir) = temp_db().await;
            let router = as_api_router(AppState {
                cfg: Arc::new(make_config()),
                create_link,
                revoke_link,
                homeserver: homeserver.clone(),
                pool: pool.clone(),
                command_events: command_events.clone(),
                bot_user: user(BOT),
                join_guest,
                tokens,
            });
            Self {
                router,
                homeserver,
                links,
                guests,
                command_events,
                pool,
                _dir: dir,
            }
        }

        fn bot_deps(&self) -> BotDeps {
            self.bot_deps_with_session().0
        }

        fn bot_deps_with_session(&self) -> (BotDeps, Arc<RecordingSession>) {
            let tokens: Arc<dyn TokenGenerator> = Arc::new(FakeTokenGenerator::new());
            let create_link = Arc::new(CreateLink::new(
                self.homeserver.clone(),
                self.links.clone(),
                Arc::new(FakeClock::new(created_at())),
                tokens.clone(),
                link_policy(),
            ));
            let revoke_link = Arc::new(RevokeLink::new(
                self.homeserver.clone(),
                self.links.clone(),
                self.guests.clone(),
            ));
            let session = Arc::new(RecordingSession::default());
            let deps = BotDeps {
                public_url: "https://guest.example.com/".to_owned(),
                bot_user: user(BOT),
                homeserver: self.homeserver.clone(),
                create_link,
                revoke_link,
                command_events: self.command_events.clone(),
                session: session.clone(),
            };
            (deps, session)
        }
    }

    #[derive(Default)]
    struct RecordingSession {
        sent: tokio::sync::Mutex<Vec<(RoomId, String)>>,
    }

    impl RecordingSession {
        async fn snapshot(&self) -> Vec<(RoomId, String)> {
            self.sent.lock().await.clone()
        }
    }

    #[async_trait]
    impl BotSession for RecordingSession {
        async fn send_encrypted(&self, room: &RoomId, body: &str) -> Result<(), BotError> {
            self.sent.lock().await.push((room.clone(), body.to_owned()));
            Ok(())
        }
    }

    static NEXT_EVENT_ID: AtomicU64 = AtomicU64::new(1);

    fn next_event_id() -> String {
        format!("$event-{}", NEXT_EVENT_ID.fetch_add(1, Ordering::SeqCst))
    }

    fn message_event(room_id: &str, sender: &str, msgtype: &str, body: &str) -> Value {
        message_event_with_id(&next_event_id(), room_id, sender, msgtype, body)
    }

    fn message_event_with_id(
        event_id: &str,
        room_id: &str,
        sender: &str,
        msgtype: &str,
        body: &str,
    ) -> Value {
        json!({
            "type": "m.room.message",
            "event_id": event_id,
            "room_id": room_id,
            "sender": sender,
            "content": {"msgtype": msgtype, "body": body},
        })
    }

    fn member_event(sender: &str, state_key: &str, membership: &str) -> Value {
        json!({
            "type": "m.room.member",
            "room_id": ROOM,
            "sender": sender,
            "state_key": state_key,
            "content": {"membership": membership},
        })
    }

    fn txn(events: Vec<Value>) -> Value {
        json!({"events": events})
    }

    fn create_txn() -> Value {
        txn(vec![message_event(
            ROOM,
            ALICE,
            "m.text",
            "!guestcall create",
        )])
    }

    fn put_txn(txn_id: &str, payload: &Value) -> Request<Body> {
        put_txn_with_bearer(txn_id, payload, Some(HS_TOKEN))
    }

    fn put_txn_with_bearer(txn_id: &str, payload: &Value, token: Option<&str>) -> Request<Body> {
        let mut builder = Request::builder()
            .method("PUT")
            .uri(format!("/_matrix/app/v1/transactions/{txn_id}"))
            .header(CONTENT_TYPE, "application/json");
        if let Some(token) = token {
            builder = builder.header(AUTHORIZATION, format!("Bearer {token}"));
        }
        builder
            .body(Body::from(payload.to_string()))
            .expect("request should build")
    }

    fn put_txn_query_token(txn_id: &str, payload: &Value, token: &str) -> Request<Body> {
        Request::builder()
            .method("PUT")
            .uri(format!(
                "/_matrix/app/v1/transactions/{txn_id}?access_token={token}"
            ))
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(payload.to_string()))
            .expect("request should build")
    }

    fn get_request(path: &str) -> Request<Body> {
        get_request_with_bearer(path, Some(HS_TOKEN))
    }

    fn get_request_with_bearer(path: &str, token: Option<&str>) -> Request<Body> {
        let mut builder = Request::builder().method("GET").uri(path);
        if let Some(token) = token {
            builder = builder.header(AUTHORIZATION, format!("Bearer {token}"));
        }
        builder.body(Body::empty()).expect("request should build")
    }

    async fn send(router: &Router, request: Request<Body>) -> (StatusCode, Value) {
        let response = router
            .clone()
            .oneshot(request)
            .await
            .expect("router should respond");
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body should collect")
            .to_bytes();
        let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, json)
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

    #[tokio::test]
    async fn should_reject_wrong_hs_token_with_401() {
        // Arrange
        let fx = Fixture::new().await;
        let wrong_header = put_txn_with_bearer("txn-wrong-header", &create_txn(), Some("wrong"));
        let wrong_query = put_txn_query_token("txn-wrong-query", &create_txn(), "wrong");

        // Act
        let (header_status, _) = send(&fx.router, wrong_header).await;
        let (query_status, _) = send(&fx.router, wrong_query).await;

        // Assert
        assert_eq!(header_status, StatusCode::UNAUTHORIZED);
        assert_eq!(query_status, StatusCode::UNAUTHORIZED);
        assert!(fx.homeserver.calls().await.is_empty());
        assert!(
            fx.links
                .find_active_by_room(&room())
                .await
                .expect("lookup should succeed")
                .is_none()
        );
    }

    #[tokio::test]
    async fn should_reject_missing_token_with_401() {
        // Arrange
        let fx = Fixture::new().await;
        let txn_request = put_txn_with_bearer("txn-missing", &create_txn(), None);
        let query_request =
            get_request_with_bearer("/_matrix/app/v1/users/@alice:example.com", None);

        // Act
        let (txn_status, _) = send(&fx.router, txn_request).await;
        let (query_status, _) = send(&fx.router, query_request).await;

        // Assert
        assert_eq!(txn_status, StatusCode::UNAUTHORIZED);
        assert_eq!(query_status, StatusCode::UNAUTHORIZED);
        assert!(fx.homeserver.calls().await.is_empty());
    }

    #[tokio::test]
    async fn should_create_link_and_reply_on_create_command() {
        // Arrange
        let fx = Fixture::new().await;
        fx.homeserver
            .set_user_power_level(&room(), &user(ALICE), 50)
            .await;

        // Act
        let (status, body) = send(&fx.router, put_txn("txn-create", &create_txn())).await;

        // Assert
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({}));
        assert_eq!(
            fx.homeserver.calls().await,
            vec![
                Call::UserPowerLevel {
                    room: room(),
                    user: user(ALICE),
                },
                Call::BotCanInvite { room: room() },
                Call::BotPowerLevel { room: room() },
                Call::PowerLevelsModificationLevel { room: room() },
                Call::AllowCallMemberState { room: room() },
                Call::SendText {
                    room: room(),
                    body: "Guest link: https://guest.example.com/g/link000000000000000001"
                        .to_owned(),
                },
            ]
        );
        let active = fx
            .links
            .find_active_by_room(&room())
            .await
            .expect("lookup should succeed")
            .expect("active link should exist");
        assert_eq!(active.token.as_str(), "link000000000000000001");
    }

    #[tokio::test]
    async fn should_revoke_link_on_revoke_command() {
        // Arrange
        let fx = Fixture::new().await;
        let active = Link::new(
            room(),
            LinkToken::parse("link000000000000000009").expect("valid token"),
            created_at(),
            Duration::from_secs(3_600),
            5,
        );
        fx.links
            .insert(&active)
            .await
            .expect("link insert should succeed");
        let payload = txn(vec![message_event(
            ROOM,
            ALICE,
            "m.text",
            "!guestcall revoke",
        )]);

        // Act
        let (status, body) = send(&fx.router, put_txn("txn-revoke", &payload)).await;

        // Assert
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({}));
        assert_eq!(
            fx.homeserver.calls().await,
            vec![Call::SendText {
                room: room(),
                body: "Link revoked".to_owned(),
            }]
        );
        assert!(
            fx.links
                .find_active_by_room(&room())
                .await
                .expect("lookup should succeed")
                .is_none()
        );
        let stored = fx
            .links
            .find_by_token(&active.token)
            .await
            .expect("lookup should succeed")
            .expect("link should remain stored");
        assert_eq!(stored.status, LinkStatus::Revoked);
    }

    #[tokio::test]
    async fn should_ignore_duplicate_txn_id() {
        // Arrange
        let fx = Fixture::new().await;

        // Act
        let (first_status, _) = send(&fx.router, put_txn("txn-dup", &create_txn())).await;
        let (second_status, second_body) =
            send(&fx.router, put_txn("txn-dup", &create_txn())).await;

        // Assert
        assert_eq!(first_status, StatusCode::OK);
        assert_eq!(second_status, StatusCode::OK);
        assert_eq!(second_body, json!({}));
        let calls = fx.homeserver.calls().await;
        let texts = sent_texts(&calls);
        assert_eq!(
            texts.len(),
            1,
            "duplicate txn must not reply twice: {calls:?}"
        );
        assert_eq!(
            texts[0].1,
            "Guest link: https://guest.example.com/g/link000000000000000001"
        );
    }

    #[tokio::test]
    async fn should_ignore_commands_from_guest_users() {
        // Arrange
        let fx = Fixture::new().await;
        fx.homeserver
            .set_user_power_level(&room(), &user(GUEST), 100)
            .await;
        let payload = txn(vec![
            message_event(ROOM, GUEST, "m.text", "!guestcall create"),
            message_event(ROOM, GUEST, "m.text", "!guestcall revoke"),
        ]);

        // Act
        let (status, body) = send(&fx.router, put_txn("txn-guest", &payload)).await;

        // Assert
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({}));
        assert!(fx.homeserver.calls().await.is_empty());
        assert!(
            fx.links
                .find_active_by_room(&room())
                .await
                .expect("lookup should succeed")
                .is_none()
        );
    }

    #[tokio::test]
    async fn should_ignore_bot_own_messages() {
        // Arrange
        let fx = Fixture::new().await;
        let payload = txn(vec![
            message_event(ROOM, BOT, "m.text", "!guestcall create"),
            message_event(ROOM, BOT, "m.text", "!guestcall revoke"),
        ]);

        // Act
        let (status, body) = send(&fx.router, put_txn("txn-bot", &payload)).await;

        // Assert
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({}));
        assert!(fx.homeserver.calls().await.is_empty());
    }

    #[tokio::test]
    async fn should_answer_user_and_room_queries_with_empty_json() {
        // Arrange
        let fx = Fixture::new().await;

        // Act
        let (user_status, user_body) = send(
            &fx.router,
            get_request("/_matrix/app/v1/users/@alice:example.com"),
        )
        .await;
        let (room_status, room_body) = send(
            &fx.router,
            get_request("/_matrix/app/v1/rooms/!room:example.com"),
        )
        .await;
        let query_room = Request::builder()
            .method("GET")
            .uri(format!(
                "/_matrix/app/v1/rooms/!room:example.com?access_token={HS_TOKEN}"
            ))
            .body(Body::empty())
            .expect("request should build");
        let (query_status, query_body) = send(&fx.router, query_room).await;

        // Assert
        assert_eq!(user_status, StatusCode::OK);
        assert_eq!(user_body, json!({}));
        assert_eq!(room_status, StatusCode::OK);
        assert_eq!(room_body, json!({}));
        assert_eq!(query_status, StatusCode::OK);
        assert_eq!(query_body, json!({}));
        assert!(fx.homeserver.calls().await.is_empty());
    }

    #[tokio::test]
    async fn should_accept_hs_token_via_query_param() {
        // Arrange
        let fx = Fixture::new().await;

        // Act
        let request = put_txn_query_token("txn-query-token", &create_txn(), HS_TOKEN);
        let (status, body) = send(&fx.router, request).await;

        // Assert
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({}));
        assert_eq!(
            sent_texts(&fx.homeserver.calls().await),
            vec![(
                room(),
                "Guest link: https://guest.example.com/g/link000000000000000001".to_owned(),
            )]
        );
    }

    #[tokio::test]
    async fn should_reply_with_required_power_level_when_sender_below_min() {
        // Arrange
        let fx = Fixture::new().await;
        fx.homeserver
            .set_user_power_level(&room(), &user(ALICE), 25)
            .await;

        // Act
        let (status, body) = send(&fx.router, put_txn("txn-low-pl", &create_txn())).await;

        // Assert
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({}));
        let texts = sent_texts(&fx.homeserver.calls().await);
        assert_eq!(texts.len(), 1);
        assert_eq!(texts[0].0, room());
        assert!(
            texts[0].1.contains("50") && texts[0].1.contains("25"),
            "reply should explain required and actual power levels: {}",
            texts[0].1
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
    async fn should_reply_friendly_when_bot_cannot_invite() {
        // Arrange
        let fx = Fixture::new().await;
        fx.homeserver.set_bot_can_invite(&room(), false).await;

        // Act
        let (status, body) = send(&fx.router, put_txn("txn-no-invite", &create_txn())).await;

        // Assert
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({}));
        let texts = sent_texts(&fx.homeserver.calls().await);
        assert_eq!(texts.len(), 1);
        assert!(
            texts[0].1.contains("admin"),
            "reply should tell the room admin what to do: {}",
            texts[0].1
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
    async fn should_reply_friendly_when_bot_cannot_configure_room() {
        // Arrange
        let fx = Fixture::new().await;
        fx.homeserver.set_bot_power_level(&room(), 0).await;
        fx.homeserver
            .set_power_levels_modification_level(&room(), 100)
            .await;

        // Act
        let (status, body) = send(&fx.router, put_txn("txn-no-configure", &create_txn())).await;

        // Assert
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({}));
        let calls = fx.homeserver.calls().await;
        let texts = sent_texts(&calls);
        assert_eq!(texts.len(), 1);
        assert!(
            texts[0].1.contains("admin") && texts[0].1.contains("100"),
            "reply should tell the room admin the real required power level: {}",
            texts[0].1
        );
        assert!(
            !calls
                .iter()
                .any(|call| matches!(call, Call::AllowCallMemberState { .. })),
            "failed pre-flight must not update power levels: {calls:?}"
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
    async fn should_hide_homeserver_error_details_in_room_reply() {
        // Arrange
        let fx = Fixture::new().await;
        fx.homeserver
            .set_failure(
                Operation::UserPowerLevel,
                HomeserverError::Api {
                    status: 403,
                    body: "M_FORBIDDEN secret detail".to_owned(),
                },
            )
            .await;

        // Act
        let (status, body) = send(&fx.router, put_txn("txn-hs-error", &create_txn())).await;

        // Assert
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({}));
        let texts = sent_texts(&fx.homeserver.calls().await);
        assert_eq!(texts.len(), 1);
        let reply = &texts[0].1;
        assert!(
            reply.to_lowercase().contains("internal error"),
            "reply should be generic: {reply}"
        );
        for leaked in ["M_FORBIDDEN", "403", "secret detail", "homeserver"] {
            assert!(
                !reply.contains(leaked),
                "reply must not leak adapter detail {leaked:?}: {reply}"
            );
        }
    }

    #[tokio::test]
    async fn should_reply_with_no_active_link_on_revoke_when_none() {
        // Arrange
        let fx = Fixture::new().await;
        let payload = txn(vec![message_event(
            ROOM,
            ALICE,
            "m.text",
            "!guestcall revoke",
        )]);

        // Act
        let (status, body) = send(&fx.router, put_txn("txn-no-link", &payload)).await;

        // Assert
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({}));
        assert_eq!(
            sent_texts(&fx.homeserver.calls().await),
            vec![(room(), "No active guest link in this room".to_owned(),)]
        );
    }

    enum LinkFailure {
        Insert,
        FindActive,
    }

    struct FailingLinks {
        inner: InMemoryLinks,
        failure: LinkFailure,
    }

    impl FailingLinks {
        fn error(&self) -> RepoError {
            match self.failure {
                LinkFailure::Insert => {
                    RepoError::Storage("SQLITE_BUSY secret-detail-xyz".to_owned())
                }
                LinkFailure::FindActive => {
                    RepoError::Storage("db-down secret-detail-xyz".to_owned())
                }
            }
        }
    }

    #[async_trait]
    impl LinkRepository for FailingLinks {
        async fn insert(&self, link: &Link) -> Result<(), RepoError> {
            match self.failure {
                LinkFailure::Insert => Err(self.error()),
                LinkFailure::FindActive => self.inner.insert(link).await,
            }
        }

        async fn find_by_token(&self, token: &LinkToken) -> Result<Option<Link>, RepoError> {
            self.inner.find_by_token(token).await
        }

        async fn find_active_by_room(&self, room: &RoomId) -> Result<Option<Link>, RepoError> {
            match self.failure {
                LinkFailure::FindActive => Err(self.error()),
                LinkFailure::Insert => self.inner.find_active_by_room(room).await,
            }
        }

        async fn save(&self, link: &Link) -> Result<(), RepoError> {
            self.inner.save(link).await
        }

        async fn expired_with_guests(
            &self,
            now: DateTime<Utc>,
        ) -> Result<Vec<(Link, Vec<Guest>)>, RepoError> {
            self.inner.expired_with_guests(now).await
        }
    }

    async fn fixture_with_failing_links(
        failure: LinkFailure,
    ) -> (Router, Arc<FakeHomeserver>, TempDir) {
        let homeserver = Arc::new(FakeHomeserver::new());
        let links: Arc<dyn LinkRepository> = Arc::new(FailingLinks {
            inner: InMemoryLinks::new(),
            failure,
        });
        let guests = Arc::new(InMemoryGuests::new());
        let tokens: Arc<dyn TokenGenerator> = Arc::new(FakeTokenGenerator::new());
        let create_link = Arc::new(CreateLink::new(
            homeserver.clone(),
            links.clone(),
            Arc::new(FakeClock::new(created_at())),
            tokens.clone(),
            link_policy(),
        ));
        let revoke_link = Arc::new(RevokeLink::new(
            homeserver.clone(),
            links.clone(),
            guests.clone(),
        ));
        let join_guest = Arc::new(JoinGuest::new(
            homeserver.clone(),
            guests,
            links,
            Arc::new(FakeClock::new(created_at())),
            tokens.clone(),
            "https://matrix.example.com".to_owned(),
        ));
        let (pool, dir) = temp_db().await;
        let router = as_api_router(AppState {
            cfg: Arc::new(make_config()),
            create_link,
            revoke_link,
            homeserver: homeserver.clone(),
            pool,
            command_events: Arc::new(InMemoryCommandEvents::new()),
            bot_user: user(BOT),
            join_guest,
            tokens,
        });
        (router, homeserver, dir)
    }

    #[tokio::test]
    async fn should_hide_repo_error_details_in_create_reply() {
        // Arrange
        let (router, homeserver, _dir) = fixture_with_failing_links(LinkFailure::Insert).await;

        // Act
        let (status, body) = send(&router, put_txn("txn-repo-error", &create_txn())).await;

        // Assert
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({}));
        let texts = sent_texts(&homeserver.calls().await);
        assert_eq!(texts.len(), 1);
        let reply = &texts[0].1;
        assert!(
            reply.to_lowercase().contains("internal error"),
            "reply should be generic: {reply}"
        );
        for leaked in ["SQLITE_BUSY", "secret-detail-xyz", "storage"] {
            assert!(
                !reply.contains(leaked),
                "reply must not leak storage detail {leaked:?}: {reply}"
            );
        }
    }

    #[tokio::test]
    async fn should_hide_repo_error_details_in_revoke_reply() {
        // Arrange
        let (router, homeserver, _dir) = fixture_with_failing_links(LinkFailure::FindActive).await;
        let payload = txn(vec![message_event(
            ROOM,
            ALICE,
            "m.text",
            "!guestcall revoke",
        )]);

        // Act
        let (status, body) = send(&router, put_txn("txn-revoke-error", &payload)).await;

        // Assert
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({}));
        let texts = sent_texts(&homeserver.calls().await);
        assert_eq!(texts.len(), 1);
        let reply = &texts[0].1;
        assert!(
            reply.to_lowercase().contains("internal error"),
            "reply should be generic: {reply}"
        );
        for leaked in ["db-down", "secret-detail-xyz", "storage"] {
            assert!(
                !reply.contains(leaked),
                "reply must not leak storage detail {leaked:?}: {reply}"
            );
        }
    }

    #[tokio::test]
    async fn should_return_500_when_txn_dedup_storage_fails() {
        // Arrange
        let fx = Fixture::new().await;
        sqlx::query("DROP TABLE seen_txns")
            .execute(&fx.pool)
            .await
            .expect("dropping seen_txns should succeed");

        // Act
        let (status, _) = send(&fx.router, put_txn("txn-dedup-error", &create_txn())).await;

        // Assert
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(
            fx.homeserver.calls().await.is_empty(),
            "transaction must not be processed when dedup storage fails"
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
    async fn should_ignore_state_events_entirely() {
        // Arrange
        let fx = Fixture::new().await;
        let payload = txn(vec![
            json!({
                "type": "org.matrix.msc3401.call.member",
                "state_key": "@alice:example.com",
                "room_id": ROOM,
                "sender": ALICE,
                "content": {"membership": "join"},
            }),
            json!({
                "type": "m.room.message",
                "state_key": "",
                "room_id": ROOM,
                "sender": ALICE,
                "content": {"msgtype": "m.text", "body": "!guestcall create"},
            }),
        ]);

        // Act
        let (status, body) = send(&fx.router, put_txn("txn-state", &payload)).await;

        // Assert
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({}));
        assert!(fx.homeserver.calls().await.is_empty());
        assert!(
            fx.links
                .find_active_by_room(&room())
                .await
                .expect("lookup should succeed")
                .is_none()
        );
    }

    #[tokio::test]
    async fn should_accept_room_invite_for_bot() {
        // Arrange
        let fx = Fixture::new().await;
        let payload = txn(vec![member_event(ALICE, BOT, "invite")]);

        // Act
        let (status, body) = send(&fx.router, put_txn("txn-bot-invite", &payload)).await;

        // Assert
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({}));
        assert_eq!(
            fx.homeserver.calls().await,
            vec![Call::Join {
                room: room(),
                user: user(BOT),
            }]
        );
    }

    #[tokio::test]
    async fn should_ignore_invite_from_guest_sender() {
        // Arrange
        let fx = Fixture::new().await;
        let payload = txn(vec![member_event(GUEST, BOT, "invite")]);

        // Act
        let (status, body) = send(&fx.router, put_txn("txn-guest-invite", &payload)).await;

        // Assert
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({}));
        assert!(fx.homeserver.calls().await.is_empty());
    }

    #[tokio::test]
    async fn should_keep_ignoring_other_state_events() {
        // Arrange
        let fx = Fixture::new().await;
        let payload = txn(vec![
            json!({
                "type": "org.matrix.msc3401.call.member",
                "state_key": ALICE,
                "room_id": ROOM,
                "sender": ALICE,
                "content": {"membership": "join"},
            }),
            member_event(ALICE, BOT, "leave"),
            member_event(ALICE, BOT, "ban"),
        ]);

        // Act
        let (status, body) = send(&fx.router, put_txn("txn-other-state", &payload)).await;

        // Assert
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({}));
        assert!(fx.homeserver.calls().await.is_empty());
    }

    #[tokio::test]
    async fn should_not_fail_transaction_when_join_fails() {
        // Arrange
        let fx = Fixture::new().await;
        fx.homeserver
            .set_failure(
                Operation::Join,
                HomeserverError::Api {
                    status: 500,
                    body: "M_UNKNOWN".to_owned(),
                },
            )
            .await;
        let payload = txn(vec![member_event(ALICE, BOT, "invite")]);

        // Act
        let (status, body) = send(&fx.router, put_txn("txn-join-fail", &payload)).await;

        // Assert
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({}));
        assert_eq!(
            fx.homeserver.calls().await,
            vec![Call::Join {
                room: room(),
                user: user(BOT),
            }]
        );
    }

    #[tokio::test]
    async fn should_ignore_non_text_and_non_command_messages() {
        // Arrange
        let fx = Fixture::new().await;
        let payload = txn(vec![
            message_event(ROOM, ALICE, "m.notice", "!guestcall create"),
            message_event(ROOM, ALICE, "m.text", "hello !guestcall create"),
            message_event(ROOM, ALICE, "m.text", "!guestcall Create"),
            message_event(ROOM, ALICE, "m.text", "!guestcall createx"),
            message_event(ROOM, ALICE, "m.image", "!guestcall revoke"),
        ]);

        // Act
        let (status, body) = send(&fx.router, put_txn("txn-ignored", &payload)).await;

        // Assert
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({}));
        assert!(fx.homeserver.calls().await.is_empty());
    }

    #[tokio::test]
    async fn should_still_return_200_when_bot_reply_fails() {
        // Arrange
        let fx = Fixture::new().await;
        fx.homeserver
            .set_failure(
                Operation::SendText,
                HomeserverError::Api {
                    status: 500,
                    body: "M_UNKNOWN".to_owned(),
                },
            )
            .await;

        // Act
        let (status, body) = send(&fx.router, put_txn("txn-reply-fail", &create_txn())).await;

        // Assert
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({}));
        assert!(
            fx.links
                .find_active_by_room(&room())
                .await
                .expect("lookup should succeed")
                .is_some(),
            "link should still be created when send_text fails"
        );
    }

    #[tokio::test]
    async fn should_return_200_on_malformed_or_eventless_payload() {
        // Arrange
        let fx = Fixture::new().await;
        let malformed = Request::builder()
            .method("PUT")
            .uri("/_matrix/app/v1/transactions/txn-malformed")
            .header(AUTHORIZATION, format!("Bearer {HS_TOKEN}"))
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from("{not json"))
            .expect("request should build");
        let no_events = put_txn("txn-no-events", &json!({"other": []}));

        // Act
        let (malformed_status, malformed_body) = send(&fx.router, malformed).await;
        let (no_events_status, no_events_body) = send(&fx.router, no_events).await;

        // Assert
        assert_eq!(malformed_status, StatusCode::OK);
        assert_eq!(malformed_body, json!({}));
        assert_eq!(no_events_status, StatusCode::OK);
        assert_eq!(no_events_body, json!({}));
        assert!(fx.homeserver.calls().await.is_empty());
    }

    #[tokio::test]
    async fn should_reject_oversized_transaction_body_with_413() {
        // Arrange
        let fx = Fixture::new().await;
        let oversized = Request::builder()
            .method("PUT")
            .uri("/_matrix/app/v1/transactions/txn-oversized")
            .header(AUTHORIZATION, format!("Bearer {HS_TOKEN}"))
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(vec![b' '; MAX_TRANSACTION_BODY_BYTES + 1]))
            .expect("request should build");

        // Act
        let response = fx
            .router
            .clone()
            .oneshot(oversized)
            .await
            .expect("router should respond");

        // Assert
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn should_ignore_duplicate_command_event_across_transactions() {
        // Arrange
        let fx = Fixture::new().await;
        let payload = txn(vec![message_event_with_id(
            "$dup-command-event",
            ROOM,
            ALICE,
            "m.text",
            "!guestcall create",
        )]);

        // Act
        let (first_status, _) = send(&fx.router, put_txn("txn-dup-a", &payload)).await;
        let (second_status, _) = send(&fx.router, put_txn("txn-dup-b", &payload)).await;

        // Assert
        assert_eq!(first_status, StatusCode::OK);
        assert_eq!(second_status, StatusCode::OK);
        let calls = fx.homeserver.calls().await;
        let texts = sent_texts(&calls);
        assert_eq!(
            texts.len(),
            1,
            "same event id delivered in a new txn must execute once: {calls:?}"
        );
        assert_eq!(
            texts[0].1,
            "Guest link: https://guest.example.com/g/link000000000000000001"
        );
    }

    #[tokio::test]
    async fn should_execute_command_once_when_delivered_twice_across_as_and_bot_paths() {
        // Arrange: transaction path first, then the same event via the bot path.
        let fx = Fixture::new().await;
        let event_id = "$shared-event";
        let payload = txn(vec![message_event_with_id(
            event_id,
            ROOM,
            ALICE,
            "m.text",
            "!guestcall create",
        )]);
        let deps = fx.bot_deps();

        // Act
        let (as_status, _) = send(&fx.router, put_txn("txn-shared", &payload)).await;
        handle_message(
            &deps,
            IncomingMessage {
                event_id,
                room_id: ROOM,
                sender: ALICE,
                body: "!guestcall create",
                encrypted_room: true,
            },
        )
        .await;

        // Assert
        assert_eq!(as_status, StatusCode::OK);
        let calls = fx.homeserver.calls().await;
        let texts = sent_texts(&calls);
        assert_eq!(
            texts.len(),
            1,
            "event delivered through both paths must execute once: {calls:?}"
        );
        assert!(fx.command_events.is_seen(event_id).await);
        assert!(
            fx.links
                .find_active_by_room(&room())
                .await
                .expect("lookup should succeed")
                .is_some()
        );
    }

    #[tokio::test]
    async fn should_execute_command_once_when_bot_sees_event_before_as_transaction() {
        // Arrange: bot path first, then the same event via the transaction path.
        let fx = Fixture::new().await;
        let event_id = "$shared-event-bot-first";
        let deps = fx.bot_deps();
        let payload = txn(vec![message_event_with_id(
            event_id,
            ROOM,
            ALICE,
            "m.text",
            "!guestcall create",
        )]);

        // Act
        handle_message(
            &deps,
            IncomingMessage {
                event_id,
                room_id: ROOM,
                sender: ALICE,
                body: "!guestcall create",
                encrypted_room: false,
            },
        )
        .await;
        let (as_status, _) = send(&fx.router, put_txn("txn-shared-b", &payload)).await;

        // Assert
        assert_eq!(as_status, StatusCode::OK);
        let calls = fx.homeserver.calls().await;
        let texts = sent_texts(&calls);
        assert_eq!(
            texts.len(),
            1,
            "event delivered through both paths must execute once: {calls:?}"
        );
        assert_eq!(
            texts[0].1,
            "Guest link: https://guest.example.com/g/link000000000000000001"
        );
    }

    #[tokio::test]
    async fn should_produce_identical_create_reply_in_as_and_bot_paths() {
        // Arrange
        let as_fx = Fixture::new().await;
        let bot_fx = Fixture::new().await;
        let as_payload = txn(vec![message_event_with_id(
            "$as-reply-event",
            ROOM,
            ALICE,
            "m.text",
            "!guestcall create",
        )]);
        let (bot_deps, bot_session) = bot_fx.bot_deps_with_session();

        // Act
        send(&as_fx.router, put_txn("txn-reply", &as_payload)).await;
        handle_message(
            &bot_deps,
            IncomingMessage {
                event_id: "$bot-reply-event",
                room_id: ROOM,
                sender: ALICE,
                body: "!guestcall create",
                encrypted_room: true,
            },
        )
        .await;

        // Assert
        let as_texts = sent_texts(&as_fx.homeserver.calls().await);
        let expected = vec![(
            room(),
            "Guest link: https://guest.example.com/g/link000000000000000001".to_owned(),
        )];
        assert_eq!(as_texts, expected);
        assert_eq!(bot_session.snapshot().await, expected);
        assert!(
            sent_texts(&bot_fx.homeserver.calls().await).is_empty(),
            "encrypted room reply must not fall back to the plaintext port"
        );
    }
}
