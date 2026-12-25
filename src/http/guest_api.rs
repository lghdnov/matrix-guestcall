//! Guest HTTP API (join and session reuse).
//!
//! Consumers are browsers running the guest SPA. `POST /api/join` takes a
//! link token, creates or reuses a guest session and sets an opaque
//! `gc_session` cookie; `GET /api/session` revalidates an existing cookie.
//! Errors never distinguish unknown, expired and revoked link tokens.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::Request as AxumRequest;
use axum::extract::{ConnectInfo, FromRequestParts, RawQuery, State};
use axum::http::header::{COOKIE, SET_COOKIE};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::{Value, json};
use url::form_urlencoded;

use crate::app::join_guest::{JoinError, JoinGuestRequest, JoinOutcome};
use crate::domain::ids::{LinkToken, SessionId};
use crate::http::as_api::{AppState, as_api_router};
use crate::http::rate_limit::{RateLimiter, client_ip};
use crate::http::static_files::attach_static;

const JOINS_ROUTE: &str = "/api/join";
const SESSION_ROUTE: &str = "/api/session";
const SESSION_COOKIE: &str = "gc_session";
const SESSION_COOKIE_ATTRIBUTES: &str = "HttpOnly; Secure; SameSite=Lax; Path=/";

#[derive(Clone)]
struct GuestApiState {
    app: AppState,
    limiter: Arc<RateLimiter>,
}

struct ClientAddress(Option<SocketAddr>);

impl<S> FromRequestParts<S> for ClientAddress
where
    S: Send + Sync,
{
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let address = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|info| info.0);
        Ok(Self(address))
    }
}

/// Builds the browser-facing guest API router.
pub fn guest_api_router(state: AppState) -> Router {
    let limiter = Arc::new(RateLimiter::new(state.cfg.join_rate_limit));
    let guest_state = GuestApiState {
        app: state,
        limiter,
    };
    Router::new()
        .route(JOINS_ROUTE, post(join))
        .route(SESSION_ROUTE, get(get_session))
        .with_state(guest_state)
}

/// Builds the full application router: appservice API, guest API and the
/// static SPA with tracing spans per request.
pub fn app_router(state: AppState) -> Router {
    let routes = as_api_router(state.clone())
        .merge(guest_api_router(state.clone()))
        .route("/healthz", get(healthz));
    let router = attach_static(routes, &state.cfg.static_dir);
    router.layer(middleware::from_fn(request_span))
}

async fn healthz() -> Json<Value> {
    Json(json!({"status": "ok"}))
}

async fn request_span(request: AxumRequest, next: Next) -> Response {
    use tracing::Instrument;

    let request_id = uuid::Uuid::new_v4();
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    let span = tracing::info_span!("http_request", %request_id, %method, %path);
    next.run(request).instrument(span).await
}

async fn join(
    State(state): State<GuestApiState>,
    ClientAddress(connect_addr): ClientAddress,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let ip = client_ip(&headers, connect_addr);
    if !state.limiter.check(&ip) {
        tracing::info!("join rate limit exceeded");
        return error_response(StatusCode::TOO_MANY_REQUESTS, "rate limit exceeded");
    }
    let Some(link_token) = parse_link_token(&body) else {
        return error_response(StatusCode::BAD_REQUEST, "invalid request");
    };
    let session = session_from_cookie(&headers).unwrap_or_else(|| state.app.tokens.session_id());
    let request = JoinGuestRequest {
        link_token,
        session: session.clone(),
    };
    match state.app.join_guest.execute(request).await {
        Ok(outcome) => joined_response(outcome, Some(&session)),
        Err(error) => join_error_response(error),
    }
}

async fn get_session(
    State(state): State<GuestApiState>,
    ClientAddress(connect_addr): ClientAddress,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let ip = client_ip(&headers, connect_addr);
    if !state.limiter.check(&ip) {
        tracing::info!("session rate limit exceeded");
        return error_response(StatusCode::TOO_MANY_REQUESTS, "rate limit exceeded");
    }
    let Some(link_token) = query_link_token(raw_query.as_deref()) else {
        return error_response(StatusCode::BAD_REQUEST, "invalid request");
    };
    let Some(session) = session_from_cookie(&headers) else {
        return error_response(StatusCode::UNAUTHORIZED, "no session");
    };
    let request = JoinGuestRequest {
        link_token,
        session,
    };
    match state.app.join_guest.execute(request).await {
        Ok(outcome) => joined_response(outcome, None),
        Err(error) => join_error_response(error),
    }
}

fn parse_link_token(body: &[u8]) -> Option<LinkToken> {
    let payload: Value = serde_json::from_slice(body).ok()?;
    let raw = payload.get("link_token")?.as_str()?;
    LinkToken::parse(raw).ok()
}

fn query_link_token(raw_query: Option<&str>) -> Option<LinkToken> {
    let raw = raw_query?;
    form_urlencoded::parse(raw.as_bytes())
        .find(|(key, _)| key == "link_token")
        .and_then(|(_, value)| LinkToken::parse(&value).ok())
}

fn session_from_cookie(headers: &HeaderMap) -> Option<SessionId> {
    headers
        .get_all(COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .find_map(|pair| {
            let (name, value) = pair.trim().split_once('=')?;
            (name.trim() == SESSION_COOKIE)
                .then(|| SessionId::parse(value.trim()).ok())
                .flatten()
        })
}

fn joined_response(outcome: JoinOutcome, session: Option<&SessionId>) -> Response {
    let mut response = (
        StatusCode::OK,
        Json(json!({
            "user_id": outcome.user.as_str(),
            "room_id": outcome.room.as_str(),
            "access_token": outcome.token.as_str(),
            "device_id": outcome.device_id.as_str(),
            "homeserver": outcome.homeserver,
        })),
    )
        .into_response();
    if let Some(session) = session {
        let cookie = format!(
            "{SESSION_COOKIE}={}; {SESSION_COOKIE_ATTRIBUTES}",
            session.as_str()
        );
        match HeaderValue::from_str(&cookie) {
            Ok(value) => {
                response.headers_mut().insert(SET_COOKIE, value);
            }
            Err(_) => tracing::warn!("could not build session cookie header"),
        }
    }
    response
}

fn join_error_response(error: JoinError) -> Response {
    match error {
        JoinError::LinkNotFound => error_response(StatusCode::NOT_FOUND, "not found"),
        JoinError::GuestLimitReached => error_response(StatusCode::CONFLICT, "guest limit reached"),
        JoinError::CallNotActive => error_response(StatusCode::CONFLICT, "call not active"),
        JoinError::RoomNotConfigured => {
            error_response(StatusCode::CONFLICT, "room not configured for guest calls")
        }
        error @ (JoinError::Repo(_) | JoinError::Homeserver(_)) => {
            tracing::warn!(%error, "guest join failed");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
    }
}

fn error_response(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    use axum::Router;
    use axum::body::Body;
    use axum::http::header::{CONTENT_TYPE, COOKIE, SET_COOKIE};
    use axum::http::{HeaderMap, Request, StatusCode};
    use chrono::{DateTime, TimeDelta, Utc};
    use http_body_util::BodyExt;
    use serde_json::{Value, json};
    use tempfile::TempDir;
    use tower::ServiceExt;
    use url::Url;

    use super::*;
    use crate::app::create_link::{CreateLink, LinkPolicy};
    use crate::app::join_guest::JoinGuest;
    use crate::app::ports::{GuestRepository, HomeserverError, LinkRepository, TokenGenerator};
    use crate::app::revoke_link::RevokeLink;
    use crate::app::testing::{
        Call, FakeClock, FakeHomeserver, FakeTokenGenerator, InMemoryCommandEvents, InMemoryGuests,
        InMemoryLinks, Operation,
    };
    use crate::config::Config;
    use crate::domain::call::RoomCallState;
    use crate::domain::guest::{Guest, GuestPassword};
    use crate::domain::ids::{AccessToken, LinkToken, MatrixUserId, RoomId, SessionId};
    use crate::domain::link::Link;
    use crate::http::as_api::AppState;

    const ROOM: &str = "!room:example.com";
    const LINK_TOKEN: &str = "link000000000000000001";
    const SESSION: &str = "sess000000000000000001";
    const HOMESERVER_URL: &str = "https://matrix.example.com";
    const TTL: Duration = Duration::from_secs(8 * 60 * 60);
    const CLIENT_IP: &str = "203.0.113.5";
    const OTHER_IP: &str = "198.51.100.7";

    fn created_at() -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000, 0).expect("valid timestamp should build")
    }

    fn room() -> RoomId {
        RoomId::parse(ROOM).expect("valid room id should parse")
    }

    fn link_token(raw: &str) -> LinkToken {
        LinkToken::parse(raw).expect("valid link token should parse")
    }

    fn make_config(join_rate_limit: u32) -> Config {
        Config {
            bind: "127.0.0.1:0".parse().expect("valid bind address"),
            public_url: Url::parse("https://guest.example.com/").expect("valid public url"),
            homeserver_url: HOMESERVER_URL.to_owned(),
            public_homeserver_url: HOMESERVER_URL.to_owned(),
            server_name: "example.com".to_owned(),
            as_token: "as-secret-token".to_owned(),
            hs_token: "hs-secret-token".to_owned(),
            link_ttl: TTL,
            max_guests: 5,
            create_min_power_level: 50,
            db_path: PathBuf::from("unused.db"),
            static_dir: PathBuf::from("unused-static"),
            join_rate_limit,
            sweep_interval: Duration::from_secs(60),
            bot_sync: true,
        }
    }

    async fn temp_db() -> (sqlx::SqlitePool, TempDir) {
        let dir = tempfile::tempdir().expect("temp dir should be created");
        let url = format!("sqlite://{}", dir.path().join("test.db").display());
        let pool = crate::infra::sqlite::connect(&url)
            .await
            .expect("temp database should connect");
        (pool, dir)
    }

    struct Fixture {
        router: Router,
        app: Router,
        homeserver: Arc<FakeHomeserver>,
        links: Arc<InMemoryLinks>,
        guests: Arc<InMemoryGuests>,
        clock: Arc<FakeClock>,
        _dir: TempDir,
    }

    impl Fixture {
        async fn new() -> Self {
            Self::with_rate_limit(10).await
        }

        async fn with_rate_limit(join_rate_limit: u32) -> Self {
            let homeserver = Arc::new(FakeHomeserver::new());
            homeserver
                .set_required_call_member_power_level(&room(), 0)
                .await;
            let links = Arc::new(InMemoryLinks::new());
            let guests = Arc::new(InMemoryGuests::new());
            let clock = Arc::new(FakeClock::new(created_at()));
            let tokens: Arc<dyn TokenGenerator> = Arc::new(FakeTokenGenerator::new());
            let create_link = Arc::new(CreateLink::new(
                homeserver.clone(),
                links.clone(),
                clock.clone(),
                tokens.clone(),
                LinkPolicy {
                    ttl: TTL,
                    max_guests: 5,
                    min_pl: 50,
                },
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
                clock.clone(),
                tokens.clone(),
                HOMESERVER_URL.to_owned(),
            ));
            let (pool, dir) = temp_db().await;
            let state = AppState {
                cfg: Arc::new(make_config(join_rate_limit)),
                create_link,
                revoke_link,
                homeserver: homeserver.clone(),
                pool,
                command_events: Arc::new(InMemoryCommandEvents::new()),
                bot_user: MatrixUserId::parse("@guestcall:example.com")
                    .expect("valid bot user should parse"),
                join_guest,
                tokens,
            };
            let router = guest_api_router(state.clone());
            let app = app_router(state);
            Self {
                router,
                app,
                homeserver,
                links,
                guests,
                clock,
                _dir: dir,
            }
        }

        async fn insert_link(&self, raw_token: &str, max_guests: u32) -> Link {
            let link = Link::new(room(), link_token(raw_token), created_at(), TTL, max_guests);
            self.links
                .insert(&link)
                .await
                .expect("link insert should succeed");
            link
        }
    }

    fn join_request(token: &str, ip: &str) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri("/api/join")
            .header(CONTENT_TYPE, "application/json")
            .header("x-forwarded-for", ip)
            .body(Body::from(json!({"link_token": token}).to_string()))
            .expect("request should build")
    }

    fn session_request(token: &str, cookie: Option<&str>) -> Request<Body> {
        session_request_from(token, cookie, CLIENT_IP)
    }

    fn session_request_from(token: &str, cookie: Option<&str>, ip: &str) -> Request<Body> {
        let mut builder = Request::builder()
            .method("GET")
            .uri(format!("/api/session?link_token={token}"))
            .header("x-forwarded-for", ip);
        if let Some(cookie) = cookie {
            builder = builder.header(COOKIE, cookie);
        }
        builder.body(Body::empty()).expect("request should build")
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

    fn set_cookie(headers: &HeaderMap) -> &str {
        headers
            .get(SET_COOKIE)
            .expect("set-cookie header should be present")
            .to_str()
            .expect("cookie header should be ascii")
    }

    #[tokio::test]
    async fn should_serve_healthz_unauthenticated() {
        // Arrange
        let fx = Fixture::with_rate_limit(2).await;

        // Act & Assert
        for _ in 0..5 {
            let response = fx
                .app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri("/healthz")
                        .body(Body::empty())
                        .expect("request should build"),
                )
                .await
                .expect("router should respond");
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = response
                .into_body()
                .collect()
                .await
                .expect("body should collect")
                .to_bytes();
            assert_eq!(
                String::from_utf8(bytes.to_vec()).expect("body should be utf8"),
                r#"{"status":"ok"}"#
            );
        }
    }

    #[tokio::test]
    async fn should_join_with_valid_link_token_and_set_cookie() {
        // Arrange
        let fx = Fixture::new().await;
        fx.insert_link(LINK_TOKEN, 5).await;

        // Act
        let (status, headers, body) = send(&fx.router, join_request(LINK_TOKEN, CLIENT_IP)).await;

        // Assert
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({
                "user_id": "@guest_0000000000000001:example.com",
                "room_id": ROOM,
                "access_token": "fake-access-token-1",
                "device_id": "fake-device-1",
                "homeserver": HOMESERVER_URL,
            })
        );
        assert_eq!(
            set_cookie(&headers),
            format!("gc_session={SESSION}; HttpOnly; Secure; SameSite=Lax; Path=/")
        );
        let stored = fx
            .guests
            .find_by_session_and_link(
                &SessionId::parse(SESSION).expect("valid session id should parse"),
                &fx.links
                    .find_by_token(&link_token(LINK_TOKEN))
                    .await
                    .expect("lookup should succeed")
                    .expect("link should exist")
                    .id,
            )
            .await
            .expect("lookup should succeed")
            .expect("guest should be stored under the cookie session");
        assert_eq!(stored.user.as_str(), "@guest_0000000000000001:example.com");
        assert_eq!(
            stored.device_id.as_ref().map(|id| id.as_str()),
            Some("fake-device-1")
        );
    }

    #[tokio::test]
    async fn should_return_404_for_unknown_expired_and_revoked_tokens() {
        // Arrange
        let fx = Fixture::new().await;
        let expired_token = "link000000000000000002";
        fx.insert_link(expired_token, 5).await;
        fx.clock
            .advance(TimeDelta::seconds(TTL.as_secs() as i64 + 1));
        let revoked_token = "link000000000000000003";
        let mut revoked = Link::new(room(), link_token(revoked_token), created_at(), TTL, 5);
        revoked.revoke();
        fx.links
            .insert(&revoked)
            .await
            .expect("revoked link insert should succeed");

        // Act
        let unknown = send(
            &fx.router,
            join_request("link000000000000000099", CLIENT_IP),
        )
        .await;
        let expired = send(&fx.router, join_request(expired_token, CLIENT_IP)).await;
        let revoked = send(&fx.router, join_request(revoked_token, CLIENT_IP)).await;

        // Assert
        for (status, _, body) in [&unknown, &expired, &revoked] {
            assert_eq!(*status, StatusCode::NOT_FOUND);
            assert_eq!(body, &json!({"error": "not found"}));
        }
        assert_eq!(expired.2, unknown.2);
        assert_eq!(revoked.2, unknown.2);
        assert!(fx.homeserver.calls().await.is_empty());
    }

    #[tokio::test]
    async fn should_return_409_when_call_not_active() {
        // Arrange
        let fx = Fixture::new().await;
        fx.insert_link(LINK_TOKEN, 5).await;
        fx.homeserver
            .set_call_state(
                &room(),
                RoomCallState {
                    memberships: vec![],
                },
            )
            .await;

        // Act
        let (status, _, body) = send(&fx.router, join_request(LINK_TOKEN, CLIENT_IP)).await;

        // Assert
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body, json!({"error": "call not active"}));
        assert_eq!(
            fx.guests
                .count_by_link(
                    &fx.links
                        .find_by_token(&link_token(LINK_TOKEN))
                        .await
                        .expect("lookup should succeed")
                        .expect("link should exist")
                        .id
                )
                .await
                .expect("count should succeed"),
            0
        );
    }

    #[tokio::test]
    async fn should_return_409_when_room_not_configured() {
        // Arrange
        let fx = Fixture::new().await;
        fx.insert_link(LINK_TOKEN, 5).await;
        fx.homeserver
            .set_required_call_member_power_level(&room(), 50)
            .await;

        // Act
        let (status, _, body) = send(&fx.router, join_request(LINK_TOKEN, CLIENT_IP)).await;

        // Assert
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(
            body,
            json!({"error": "room not configured for guest calls"})
        );
        assert_eq!(
            fx.homeserver.calls().await,
            vec![
                Call::CallState { room: room() },
                Call::RequiredCallMemberPowerLevel { room: room() },
            ]
        );
        assert_eq!(
            fx.guests
                .count_by_link(
                    &fx.links
                        .find_by_token(&link_token(LINK_TOKEN))
                        .await
                        .expect("lookup should succeed")
                        .expect("link should exist")
                        .id
                )
                .await
                .expect("count should succeed"),
            0
        );
    }

    #[tokio::test]
    async fn should_return_409_when_guest_limit_reached() {
        // Arrange
        let fx = Fixture::new().await;
        let link = fx.insert_link(LINK_TOKEN, 1).await;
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
        let (status, _, body) = send(&fx.router, join_request(LINK_TOKEN, CLIENT_IP)).await;

        // Assert
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body, json!({"error": "guest limit reached"}));
    }

    #[tokio::test]
    async fn should_reuse_session_cookie_on_session_endpoint() {
        // Arrange
        let fx = Fixture::new().await;
        fx.insert_link(LINK_TOKEN, 5).await;
        let (join_status, join_headers, join_body) =
            send(&fx.router, join_request(LINK_TOKEN, CLIENT_IP)).await;
        assert_eq!(join_status, StatusCode::OK);
        let cookie = format!("gc_session={SESSION}");

        // Act
        let (reuse_status, _, reuse_body) =
            send(&fx.router, session_request(LINK_TOKEN, Some(&cookie))).await;
        let (missing_status, _, missing_body) =
            send(&fx.router, session_request(LINK_TOKEN, None)).await;
        let (invalid_status, _, invalid_body) = send(
            &fx.router,
            session_request(LINK_TOKEN, Some("gc_session=not-a-session")),
        )
        .await;

        // Assert
        assert_eq!(
            set_cookie(&join_headers),
            format!("gc_session={SESSION}; HttpOnly; Secure; SameSite=Lax; Path=/")
        );
        assert_eq!(reuse_status, StatusCode::OK);
        assert_eq!(reuse_body, join_body);
        assert_eq!(missing_status, StatusCode::UNAUTHORIZED);
        assert_eq!(missing_body, json!({"error": "no session"}));
        assert_eq!(invalid_status, StatusCode::UNAUTHORIZED);
        assert_eq!(invalid_body, json!({"error": "no session"}));
        let calls = fx.homeserver.calls().await;
        assert_eq!(
            calls.len(),
            9,
            "reuse must only add call_state, required level check and whoami"
        );
        assert!(matches!(
            calls.last(),
            Some(Call::Whoami { token })
                if token == &AccessToken::parse("fake-access-token-1").expect("valid token")
        ));
    }

    #[tokio::test]
    async fn should_rate_limit_join() {
        // Arrange
        let fx = Fixture::with_rate_limit(1).await;
        fx.insert_link(LINK_TOKEN, 5).await;

        // Act
        let (first_status, _, _) = send(&fx.router, join_request(LINK_TOKEN, CLIENT_IP)).await;
        let calls_after_first = fx.homeserver.calls().await.len();
        let (second_status, _, second_body) =
            send(&fx.router, join_request(LINK_TOKEN, CLIENT_IP)).await;
        let other_ip = send(&fx.router, join_request(LINK_TOKEN, OTHER_IP)).await;

        // Assert
        assert_eq!(first_status, StatusCode::OK);
        assert_eq!(second_status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(second_body, json!({"error": "rate limit exceeded"}));
        assert_eq!(fx.homeserver.calls().await.len(), calls_after_first + 6);
        assert_eq!(other_ip.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn should_rate_limit_session() {
        // Arrange
        let fx = Fixture::with_rate_limit(1).await;
        fx.insert_link(LINK_TOKEN, 5).await;
        let cookie = format!("gc_session={SESSION}");

        // Act
        let (first_status, _, _) =
            send(&fx.router, session_request(LINK_TOKEN, Some(&cookie))).await;
        let calls_after_first = fx.homeserver.calls().await.len();
        let (second_status, _, second_body) =
            send(&fx.router, session_request(LINK_TOKEN, Some(&cookie))).await;
        let other_ip = send(
            &fx.router,
            session_request_from(LINK_TOKEN, Some(&cookie), OTHER_IP),
        )
        .await;

        // Assert
        assert_eq!(first_status, StatusCode::OK);
        assert_eq!(second_status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(second_body, json!({"error": "rate limit exceeded"}));
        assert_eq!(fx.homeserver.calls().await.len(), calls_after_first + 3);
        assert_eq!(other_ip.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn should_return_500_without_details_on_homeserver_failure() {
        // Arrange
        let fx = Fixture::new().await;
        fx.insert_link(LINK_TOKEN, 5).await;
        fx.homeserver
            .set_failure(
                Operation::CallState,
                HomeserverError::Api {
                    status: 403,
                    body: "M_FORBIDDEN secret-detail-xyz".to_owned(),
                },
            )
            .await;

        // Act
        let (status, _, body) = send(&fx.router, join_request(LINK_TOKEN, CLIENT_IP)).await;

        // Assert
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body, json!({"error": "internal error"}));
        assert!(
            !body.to_string().contains("secret-detail-xyz"),
            "internal errors must not leak adapter details: {body}"
        );
    }

    #[tokio::test]
    async fn should_reject_malformed_bodies_with_400() {
        // Arrange
        let fx = Fixture::new().await;
        let malformed = Request::builder()
            .method("POST")
            .uri("/api/join")
            .header(CONTENT_TYPE, "application/json")
            .header("x-forwarded-for", CLIENT_IP)
            .body(Body::from("{not json"))
            .expect("request should build");

        // Act
        let malformed_response = send(&fx.router, malformed).await;
        let bad_token_response = send(&fx.router, join_request("too-short", CLIENT_IP)).await;
        let no_cookie_response = send(&fx.router, session_request(LINK_TOKEN, None)).await;

        // Assert
        assert_eq!(malformed_response.0, StatusCode::BAD_REQUEST);
        assert_eq!(malformed_response.2, json!({"error": "invalid request"}));
        assert_eq!(bad_token_response.0, StatusCode::BAD_REQUEST);
        assert_eq!(bad_token_response.2, json!({"error": "invalid request"}));
        assert_eq!(no_cookie_response.0, StatusCode::UNAUTHORIZED);
    }
}
