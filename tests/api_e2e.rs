//! End-to-end HTTP tests over the fully composed router: real SQLite
//! adapters, fake homeserver, fake clock and fake token generator.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::header::{CONTENT_TYPE, COOKIE, SET_COOKIE};
use axum::http::{HeaderMap, Request, StatusCode};
use chrono::{DateTime, Utc};
use guestcall::app::create_link::{CreateLink, LinkPolicy};
use guestcall::app::join_guest::JoinGuest;
use guestcall::app::ports::{
    Clock, GuestRepository, HomeserverPort, LinkRepository, TokenGenerator,
};
use guestcall::app::revoke_link::RevokeLink;
use guestcall::app::testing::{
    FakeClock, FakeHomeserver, FakeTokenGenerator, InMemoryCommandEvents,
};
use guestcall::config::Config;
use guestcall::domain::guest::{Guest, GuestPassword};
use guestcall::domain::ids::{AccessToken, LinkToken, MatrixUserId, RoomId, SessionId};
use guestcall::domain::link::Link;
use guestcall::http::{AppState, app_router};
use guestcall::infra::sqlite::{SqliteGuests, SqliteLinks, connect};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::SqlitePool;
use tempfile::TempDir;
use tower::ServiceExt;
use url::Url;

const ROOM: &str = "!room:example.com";
const LINK_TOKEN: &str = "link000000000000000001";
const HOMESERVER_URL: &str = "https://matrix.example.com";
const CLIENT_IP: &str = "203.0.113.5";
const TTL: Duration = Duration::from_secs(8 * 60 * 60);

fn created_at() -> DateTime<Utc> {
    DateTime::from_timestamp(1_700_000_000, 0).expect("valid timestamp should build")
}

fn room() -> RoomId {
    RoomId::parse(ROOM).expect("valid room id should parse")
}

fn link_token(raw: &str) -> LinkToken {
    LinkToken::parse(raw).expect("valid link token should parse")
}

struct Fixture {
    router: Router,
    pool: SqlitePool,
    links: Arc<SqliteLinks>,
    guests: Arc<SqliteGuests>,
    _homeserver: Arc<FakeHomeserver>,
    _dir: TempDir,
}

impl Fixture {
    async fn new() -> Self {
        let dir = tempfile::tempdir().expect("temp dir should be created");
        let db_url = format!("sqlite://{}", dir.path().join("e2e.db").display());
        let pool = connect(&db_url)
            .await
            .expect("temp database should connect");
        let static_dir = dir.path().join("dist");
        std::fs::create_dir_all(&static_dir).expect("static dir should be created");
        std::fs::write(static_dir.join("index.html"), "<html>guestcall-spa</html>")
            .expect("index should be written");

        let links = Arc::new(SqliteLinks::new(pool.clone()));
        let guests = Arc::new(SqliteGuests::new(pool.clone()));
        let homeserver = Arc::new(FakeHomeserver::new());
        homeserver
            .set_required_call_member_power_level(&room(), 0)
            .await;
        let clock = Arc::new(FakeClock::new(created_at()));
        let tokens = Arc::new(FakeTokenGenerator::new());

        let link_repo: Arc<dyn LinkRepository> = links.clone();
        let guest_repo: Arc<dyn GuestRepository> = guests.clone();
        let homeserver_port: Arc<dyn HomeserverPort> = homeserver.clone();
        let clock_port: Arc<dyn Clock> = clock;
        let token_port: Arc<dyn TokenGenerator> = tokens;

        let cfg = Config {
            bind: "127.0.0.1:0".parse().expect("valid bind address"),
            public_url: Url::parse("https://guest.example.com/").expect("valid public url"),
            homeserver_url: "http://tuwunel:6167".to_owned(),
            public_homeserver_url: HOMESERVER_URL.to_owned(),
            server_name: "example.com".to_owned(),
            as_token: "as-secret-token".to_owned(),
            hs_token: "hs-secret-token".to_owned(),
            link_ttl: TTL,
            max_guests: 5,
            create_min_power_level: 50,
            db_path: dir.path().join("e2e.db"),
            static_dir,
            join_rate_limit: 10,
            sweep_interval: Duration::from_secs(60),
            bot_sync: true,
        };
        let create_link = Arc::new(CreateLink::new(
            homeserver_port.clone(),
            link_repo.clone(),
            clock_port.clone(),
            token_port.clone(),
            LinkPolicy {
                ttl: cfg.link_ttl,
                max_guests: cfg.max_guests,
                min_pl: cfg.create_min_power_level,
            },
        ));
        let revoke_link = Arc::new(RevokeLink::new(
            homeserver_port.clone(),
            link_repo.clone(),
            guest_repo.clone(),
        ));
        let join_guest = Arc::new(JoinGuest::new(
            homeserver_port.clone(),
            guest_repo,
            link_repo,
            clock_port,
            token_port.clone(),
            cfg.public_homeserver_url.clone(),
        ));
        let state = AppState {
            cfg: Arc::new(cfg),
            create_link,
            revoke_link,
            homeserver: homeserver_port,
            pool: pool.clone(),
            command_events: Arc::new(InMemoryCommandEvents::new()),
            bot_user: MatrixUserId::parse("@guestcall:example.com")
                .expect("valid bot user should parse"),
            join_guest,
            tokens: token_port,
        };
        let router = app_router(state);
        Self {
            router,
            pool,
            links,
            guests,
            _homeserver: homeserver,
            _dir: dir,
        }
    }

    async fn insert_link(&self, raw_token: &str, max_guests: u32, revoked: bool) -> Link {
        let mut link = Link::new(room(), link_token(raw_token), created_at(), TTL, max_guests);
        if revoked {
            link.revoke();
        }
        self.links
            .insert(&link)
            .await
            .expect("link insert should succeed");
        link
    }
}

fn join_request(token: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/api/join")
        .header(CONTENT_TYPE, "application/json")
        .header("x-forwarded-for", CLIENT_IP)
        .body(Body::from(json!({"link_token": token}).to_string()))
        .expect("request should build")
}

fn session_request(token: &str, cookie: &str) -> Request<Body> {
    Request::builder()
        .method("GET")
        .uri(format!("/api/session?link_token={token}"))
        .header(COOKIE, cookie)
        .body(Body::empty())
        .expect("request should build")
}

async fn send(router: &Router, request: Request<Body>) -> (StatusCode, HeaderMap, Value) {
    let response = router
        .clone()
        .oneshot(request)
        .await
        .expect("router should respond");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body should collect")
        .to_bytes();
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, headers, json)
}

#[tokio::test]
async fn should_join_and_reuse_session_end_to_end() {
    // Arrange
    let fx = Fixture::new().await;
    fx.insert_link(LINK_TOKEN, 5, false).await;

    // Act: cold join
    let (join_status, join_headers, join_body) = send(&fx.router, join_request(LINK_TOKEN)).await;

    // Assert: join response and cookie
    assert_eq!(join_status, StatusCode::OK);
    assert_eq!(
        join_body,
        json!({
            "user_id": "@guest_0000000000000001:example.com",
            "room_id": ROOM,
            "access_token": "fake-access-token-1",
            "device_id": "fake-device-1",
            "homeserver": HOMESERVER_URL,
        })
    );
    let cookie = join_headers
        .get(SET_COOKIE)
        .expect("set-cookie header should be present")
        .to_str()
        .expect("cookie should be ascii")
        .to_owned();
    assert_eq!(
        cookie,
        "gc_session=sess000000000000000001; HttpOnly; Secure; SameSite=Lax; Path=/"
    );

    // Act: warm session reuse through SQLite
    let (reuse_status, _, reuse_body) = send(
        &fx.router,
        session_request(LINK_TOKEN, "gc_session=sess000000000000000001"),
    )
    .await;

    // Assert: same response body and single persisted guest
    assert_eq!(reuse_status, StatusCode::OK);
    assert_eq!(reuse_body, join_body);
    let session =
        SessionId::parse("sess000000000000000001").expect("valid session id should parse");
    let link = fx
        .links
        .find_by_token(&link_token(LINK_TOKEN))
        .await
        .expect("lookup should succeed")
        .expect("link should exist");
    let stored = fx
        .guests
        .find_by_session_and_link(&session, &link.id)
        .await
        .expect("lookup should succeed")
        .expect("guest should be persisted in sqlite");
    assert_eq!(stored.user.as_str(), "@guest_0000000000000001:example.com");
    assert_eq!(
        stored.device_id.as_ref().map(|id| id.as_str()),
        Some("fake-device-1")
    );
    let guest_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM guests")
        .fetch_one(&fx.pool)
        .await
        .expect("guest count should succeed");
    assert_eq!(guest_count, 1);

    // Act: unknown SPA route falls through to index.html
    let spa_request = Request::builder()
        .method("GET")
        .uri(format!("/g/{LINK_TOKEN}"))
        .body(Body::empty())
        .expect("request should build");
    let spa_response = fx
        .router
        .clone()
        .oneshot(spa_request)
        .await
        .expect("router should respond");
    let spa_status = spa_response.status();
    let spa_body = spa_response
        .into_body()
        .collect()
        .await
        .expect("body should collect")
        .to_bytes();

    // Assert: static fallback serves the SPA shell
    assert_eq!(spa_status, StatusCode::OK);
    assert_eq!(&spa_body[..], b"<html>guestcall-spa</html>");
}

#[tokio::test]
async fn should_return_409_when_guest_limit_reached_end_to_end() {
    // Arrange
    let fx = Fixture::new().await;
    let link = fx.insert_link(LINK_TOKEN, 1, false).await;
    let existing = Guest::new(
        link.id,
        SessionId::parse("sess000000000000000009").expect("valid session id should parse"),
        MatrixUserId::parse("@guest_0000000000000009:example.com")
            .expect("valid user id should parse"),
        AccessToken::parse("stored-access-token").expect("valid token should parse"),
        None,
        GuestPassword::new("stored-password"),
        created_at(),
    );
    fx.guests
        .insert(&existing)
        .await
        .expect("guest insert should succeed");

    // Act
    let (status, _, body) = send(&fx.router, join_request(LINK_TOKEN)).await;

    // Assert
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body, json!({"error": "guest limit reached"}));
}

#[tokio::test]
async fn should_return_uniform_404_for_revoked_and_unknown_links_end_to_end() {
    // Arrange
    let fx = Fixture::new().await;
    let revoked_token = "link000000000000000003";
    fx.insert_link(revoked_token, 5, true).await;

    // Act
    let (revoked_status, _, revoked_body) = send(&fx.router, join_request(revoked_token)).await;
    let (unknown_status, _, unknown_body) =
        send(&fx.router, join_request("link000000000000000099")).await;

    // Assert
    assert_eq!(revoked_status, StatusCode::NOT_FOUND);
    assert_eq!(unknown_status, StatusCode::NOT_FOUND);
    assert_eq!(revoked_body, json!({"error": "not found"}));
    assert_eq!(revoked_body, unknown_body);
}
