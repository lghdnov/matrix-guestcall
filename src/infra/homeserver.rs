//! Tuwunel homeserver adapter implementing [`HomeserverPort`].
//!
//! Wire shapes follow the appservice spike findings
//! (`docs/superpowers/specs/2026-12-24-tuwunel-spike-findings.md`): requests
//! authenticated with the appservice token use `Authorization: Bearer
//! <as_token>` and act as the bot unless `?user_id=<mxid>` impersonates a
//! namespaced user. Tuwunel v1.9.0 cannot deactivate a virtual user with the
//! appservice token, so deactivation authenticates with the guest's own access
//! token and a password UIAA block.
//!
//! Secrets (the appservice token, guest passwords and guest access tokens) are
//! placed only in request headers or bodies; they never appear in logs or
//! error messages.

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use reqwest::Method;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::app::ports::{GuestLogin, HomeserverError, HomeserverPort, Whoami};
use crate::domain::call::{Membership, RoomCallState};
use crate::domain::guest::GuestPassword;
use crate::domain::ids::{AccessToken, DeviceId, GuestLocalpart, MatrixUserId, RoomId};

const CLIENT_API_PREFIX: &str = "/_matrix/client/v3";
const APPLICATION_SERVICE_LOGIN_TYPE: &str = "m.login.application_service";
const CALL_MEMBER_STATE_EVENT_TYPE: &str = "org.matrix.msc3401.call.member";
const STABLE_CALL_MEMBER_STATE_EVENT_TYPE: &str = "m.call.member";
/// Values at or above this are absolute epoch ms; smaller values are durations relative to `created_ts`.
const ABSOLUTE_EPOCH_MS_THRESHOLD: i64 = 1_000_000_000_000;
const POWER_LEVELS_STATE_EVENT_TYPE: &str = "m.room.power_levels";
const DEFAULT_USERS_DEFAULT_POWER_LEVEL: i64 = 0;
const DEFAULT_INVITE_POWER_LEVEL: i64 = 50;
const DEFAULT_STATE_DEFAULT_POWER_LEVEL: i64 = 50;
/// Timeout applied to every homeserver HTTP request.
pub const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(30);

/// Adapter for a Tuwunel homeserver over the Matrix client-server API.
///
/// Cloning shares the underlying [`reqwest::Client`] connection pool.
#[derive(Clone)]
pub struct TuwunelHomeserver {
    client: reqwest::Client,
    base_url: String,
    as_token: String,
    bot_user: MatrixUserId,
}

impl fmt::Debug for TuwunelHomeserver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TuwunelHomeserver")
            .field("base_url", &self.base_url)
            .field("as_token", &"REDACTED")
            .field("bot_user", &self.bot_user)
            .finish()
    }
}

impl TuwunelHomeserver {
    /// Creates the adapter.
    ///
    /// `base_url` is the homeserver root such as `http://localhost:6167`;
    /// trailing slashes are trimmed. `as_token` authenticates the appservice
    /// and `bot_user` is the sender used for default appservice-authenticated
    /// requests.
    pub fn new(base_url: impl Into<String>, as_token: String, bot_user: MatrixUserId) -> Self {
        let client = reqwest::Client::builder()
            .timeout(DEFAULT_HTTP_TIMEOUT)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self::with_client(client, base_url, as_token, bot_user)
    }

    /// Creates the adapter from a preconfigured HTTP client.
    pub fn with_client(
        client: reqwest::Client,
        base_url: impl Into<String>,
        as_token: String,
        bot_user: MatrixUserId,
    ) -> Self {
        Self {
            client,
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            as_token,
            bot_user,
        }
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        bearer: &str,
        body: Option<&Value>,
    ) -> Result<String, HomeserverError> {
        let mut builder = self
            .client
            .request(method, self.api_url(path))
            .bearer_auth(bearer);
        if !query.is_empty() {
            builder = builder.query(query);
        }
        if let Some(body) = body {
            builder = builder.json(body);
        }

        let response = builder.send().await.map_err(transport_error)?;
        let status = response.status();
        let body = response.text().await.map_err(transport_error)?;
        if !status.is_success() {
            return Err(HomeserverError::Api {
                status: status.as_u16(),
                body,
            });
        }
        Ok(body)
    }

    async fn request_as_bot(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Result<String, HomeserverError> {
        self.request(method, path, query, &self.as_token, body)
            .await
    }

    fn api_url(&self, path: &str) -> String {
        format!("{}{CLIENT_API_PREFIX}{path}", self.base_url)
    }

    fn room_path(room: &RoomId, suffix: &str) -> String {
        format!("/rooms/{}/{suffix}", room.as_str())
    }

    fn room_state_path(room: &RoomId, event_type: &str) -> String {
        format!("/rooms/{}/state/{event_type}", room.as_str())
    }

    async fn power_levels_content(&self, room: &RoomId) -> Result<Value, HomeserverError> {
        let path = Self::room_state_path(room, POWER_LEVELS_STATE_EVENT_TYPE);
        let body = self.request_as_bot(Method::GET, &path, &[], None).await?;
        parse_json(&body, "power levels")
    }

    async fn appservice_login(
        &self,
        user: &MatrixUserId,
        device_id: Option<&DeviceId>,
    ) -> Result<GuestLogin, HomeserverError> {
        let mut body = json!({
            "type": APPLICATION_SERVICE_LOGIN_TYPE,
            "identifier": {
                "type": "m.id.user",
                "user": user.as_str(),
            },
        });
        if let Some(device_id) = device_id {
            body["device_id"] = json!(device_id.as_str());
        }
        let response = self
            .request_as_bot(Method::POST, "/login", &[], Some(&body))
            .await?;
        let parsed = parse_json(&response, "login")?;
        let token = required_str(&parsed, "access_token", "login")?;
        let token = AccessToken::parse(token).map_err(|_| {
            HomeserverError::Transport(
                "login response contained an invalid access token".to_owned(),
            )
        })?;
        let device = required_str(&parsed, "device_id", "login")?;
        let device_id = DeviceId::parse(device).map_err(|_| {
            HomeserverError::Transport("login response contained an invalid device_id".to_owned())
        })?;
        Ok(GuestLogin { token, device_id })
    }
}

#[async_trait]
impl HomeserverPort for TuwunelHomeserver {
    async fn user_power_level(
        &self,
        room: &RoomId,
        user: &MatrixUserId,
    ) -> Result<i64, HomeserverError> {
        let content = self.power_levels_content(room).await?;
        Ok(effective_power_level(&content, user))
    }

    async fn bot_can_invite(&self, room: &RoomId) -> Result<bool, HomeserverError> {
        let content = self.power_levels_content(room).await?;
        let bot_level = effective_power_level(&content, &self.bot_user);
        let invite_level = content
            .get("invite")
            .and_then(Value::as_i64)
            .unwrap_or(DEFAULT_INVITE_POWER_LEVEL);
        Ok(bot_level >= invite_level)
    }

    async fn required_call_member_power_level(
        &self,
        room: &RoomId,
    ) -> Result<i64, HomeserverError> {
        let content = self.power_levels_content(room).await?;
        Ok(required_call_member_level(&content))
    }

    async fn power_levels_modification_level(&self, room: &RoomId) -> Result<i64, HomeserverError> {
        let content = self.power_levels_content(room).await?;
        Ok(power_levels_modification_level(&content))
    }

    async fn allow_call_member_state(&self, room: &RoomId) -> Result<(), HomeserverError> {
        let mut content = self.power_levels_content(room).await?;
        let needs_override = [
            CALL_MEMBER_STATE_EVENT_TYPE,
            STABLE_CALL_MEMBER_STATE_EVENT_TYPE,
        ]
        .into_iter()
        .any(|event_type| effective_state_event_level(&content, event_type) > 0);
        if !needs_override {
            return Ok(());
        }

        let root = content.as_object_mut().ok_or_else(|| {
            HomeserverError::Transport("power levels content is not a JSON object".to_owned())
        })?;
        let events = root.entry("events").or_insert_with(|| json!({}));
        let events = events.as_object_mut().ok_or_else(|| {
            HomeserverError::Transport("power levels events field is not a JSON object".to_owned())
        })?;
        events.insert(CALL_MEMBER_STATE_EVENT_TYPE.to_owned(), json!(0));
        events.insert(STABLE_CALL_MEMBER_STATE_EVENT_TYPE.to_owned(), json!(0));

        let path = Self::room_state_path(room, POWER_LEVELS_STATE_EVENT_TYPE);
        self.request_as_bot(Method::PUT, &path, &[], Some(&content))
            .await?;
        Ok(())
    }

    async fn bot_power_level(&self, room: &RoomId) -> Result<i64, HomeserverError> {
        let content = self.power_levels_content(room).await?;
        Ok(effective_power_level(&content, &self.bot_user))
    }

    async fn call_state(&self, room: &RoomId) -> Result<RoomCallState, HomeserverError> {
        let path = Self::room_path(room, "state");
        let body = self.request_as_bot(Method::GET, &path, &[], None).await?;
        let state = parse_json(&body, "room state")?;
        Ok(RoomCallState {
            memberships: parse_room_state_memberships(&state, Utc::now()),
        })
    }

    async fn register_user(
        &self,
        localpart: &GuestLocalpart,
        password: &GuestPassword,
    ) -> Result<MatrixUserId, HomeserverError> {
        let body = json!({
            "username": localpart.as_str(),
            "password": password.expose_secret(),
            "type": APPLICATION_SERVICE_LOGIN_TYPE,
            "inhibit_login": true,
        });
        let response = self
            .request_as_bot(Method::POST, "/register", &[("kind", "user")], Some(&body))
            .await?;
        let parsed = parse_json(&response, "register")?;
        let user_id = required_str(&parsed, "user_id", "register")?;
        MatrixUserId::parse(user_id).map_err(|_| {
            HomeserverError::Transport(format!("invalid user_id in register response: {user_id:?}"))
        })
    }

    async fn invite(&self, room: &RoomId, user: &MatrixUserId) -> Result<(), HomeserverError> {
        let body = json!({"user_id": user.as_str()});
        let path = Self::room_path(room, "invite");
        self.request_as_bot(Method::POST, &path, &[], Some(&body))
            .await?;
        Ok(())
    }

    async fn join(&self, room: &RoomId, user: &MatrixUserId) -> Result<(), HomeserverError> {
        let path = Self::room_path(room, "join");
        self.request_as_bot(
            Method::POST,
            &path,
            &[("user_id", user.as_str())],
            Some(&json!({})),
        )
        .await?;
        Ok(())
    }

    async fn ensure_power_level(
        &self,
        room: &RoomId,
        user: &MatrixUserId,
        min_pl: i64,
    ) -> Result<(), HomeserverError> {
        let mut content = self.power_levels_content(room).await?;
        if effective_power_level(&content, user) >= min_pl {
            return Ok(());
        }

        let root = content.as_object_mut().ok_or_else(|| {
            HomeserverError::Transport("power levels content is not a JSON object".to_owned())
        })?;
        let users = root.entry("users").or_insert_with(|| json!({}));
        let users = users.as_object_mut().ok_or_else(|| {
            HomeserverError::Transport("power levels users field is not a JSON object".to_owned())
        })?;
        users.insert(user.as_str().to_owned(), json!(min_pl));

        let path = Self::room_state_path(room, POWER_LEVELS_STATE_EVENT_TYPE);
        self.request_as_bot(Method::PUT, &path, &[], Some(&content))
            .await?;
        Ok(())
    }

    async fn login(&self, user: &MatrixUserId) -> Result<GuestLogin, HomeserverError> {
        self.appservice_login(user, None).await
    }

    async fn login_with_device(
        &self,
        user: &MatrixUserId,
        device_id: Option<&DeviceId>,
    ) -> Result<GuestLogin, HomeserverError> {
        self.appservice_login(user, device_id).await
    }

    async fn deactivate(
        &self,
        user: &MatrixUserId,
        token: &AccessToken,
        password: &GuestPassword,
    ) -> Result<(), HomeserverError> {
        let body = json!({
            "auth": {
                "type": "m.login.password",
                "identifier": {
                    "type": "m.id.user",
                    "user": user.as_str(),
                },
                "password": password.expose_secret(),
            },
        });
        self.request(
            Method::POST,
            "/account/deactivate",
            &[],
            token.as_str(),
            Some(&body),
        )
        .await?;
        Ok(())
    }

    async fn whoami(&self, token: &AccessToken) -> Result<Whoami, HomeserverError> {
        let response = self
            .request(Method::GET, "/account/whoami", &[], token.as_str(), None)
            .await?;
        let parsed = parse_json(&response, "whoami")?;
        let user_id = required_str(&parsed, "user_id", "whoami")?;
        let user = MatrixUserId::parse(user_id).map_err(|_| {
            HomeserverError::Transport(format!("invalid user_id in whoami response: {user_id:?}"))
        })?;
        let device_id = match parsed.get("device_id") {
            None | Some(Value::Null) => None,
            Some(Value::String(raw)) => Some(DeviceId::parse(raw).map_err(|_| {
                HomeserverError::Transport(
                    "whoami response contained an invalid device_id".to_owned(),
                )
            })?),
            Some(_) => {
                return Err(HomeserverError::Transport(
                    "whoami response contained a non-string device_id".to_owned(),
                ));
            }
        };
        Ok(Whoami { user, device_id })
    }

    async fn send_text(&self, room: &RoomId, body: &str) -> Result<(), HomeserverError> {
        let txn_id = Uuid::new_v4();
        let path = Self::room_path(room, &format!("send/m.room.message/{txn_id}"));
        let payload = json!({"msgtype": "m.text", "body": body});
        self.request_as_bot(Method::PUT, &path, &[], Some(&payload))
            .await?;
        Ok(())
    }
}

fn transport_error(error: reqwest::Error) -> HomeserverError {
    HomeserverError::Transport(error.without_url().to_string())
}

fn parse_json(body: &str, context: &str) -> Result<Value, HomeserverError> {
    serde_json::from_str(body).map_err(|error| {
        HomeserverError::Transport(format!("invalid JSON in {context} response: {error}"))
    })
}

fn required_str<'a>(
    value: &'a Value,
    field: &str,
    context: &str,
) -> Result<&'a str, HomeserverError> {
    value.get(field).and_then(Value::as_str).ok_or_else(|| {
        HomeserverError::Transport(format!(
            "missing string field `{field}` in {context} response"
        ))
    })
}

fn effective_power_level(content: &Value, user: &MatrixUserId) -> i64 {
    content
        .get("users")
        .and_then(|users| users.get(user.as_str()))
        .and_then(Value::as_i64)
        .or_else(|| content.get("users_default").and_then(Value::as_i64))
        .unwrap_or(DEFAULT_USERS_DEFAULT_POWER_LEVEL)
}

fn power_levels_modification_level(content: &Value) -> i64 {
    content
        .get("events")
        .and_then(|events| events.get(POWER_LEVELS_STATE_EVENT_TYPE))
        .and_then(Value::as_i64)
        .or_else(|| content.get("state_default").and_then(Value::as_i64))
        .unwrap_or(DEFAULT_STATE_DEFAULT_POWER_LEVEL)
}

fn effective_state_event_level(content: &Value, event_type: &str) -> i64 {
    content
        .get("events")
        .and_then(|events| events.get(event_type))
        .and_then(Value::as_i64)
        .or_else(|| content.get("state_default").and_then(Value::as_i64))
        .unwrap_or(DEFAULT_STATE_DEFAULT_POWER_LEVEL)
}

fn required_call_member_level(content: &Value) -> i64 {
    let explicit = content.get("events").and_then(|events| {
        [
            CALL_MEMBER_STATE_EVENT_TYPE,
            STABLE_CALL_MEMBER_STATE_EVENT_TYPE,
        ]
        .into_iter()
        .filter_map(|event_type| events.get(event_type).and_then(Value::as_i64))
        .min()
    });
    explicit
        .or_else(|| content.get("state_default").and_then(Value::as_i64))
        .unwrap_or(DEFAULT_STATE_DEFAULT_POWER_LEVEL)
}

fn parse_room_state_memberships(state: &Value, now: DateTime<Utc>) -> Vec<Membership> {
    let Some(events) = state.as_array() else {
        return Vec::new();
    };
    let mut memberships = Vec::new();
    for event in events {
        let Some(event) = event.as_object() else {
            continue;
        };
        let event_type = event.get("type").and_then(Value::as_str);
        if !matches!(
            event_type,
            Some(CALL_MEMBER_STATE_EVENT_TYPE | STABLE_CALL_MEMBER_STATE_EVENT_TYPE)
        ) {
            continue;
        }
        let Some(content) = event.get("content") else {
            continue;
        };
        collect_memberships(content, now, &mut memberships);
    }
    memberships
}

fn collect_memberships(content: &Value, now: DateTime<Utc>, out: &mut Vec<Membership>) {
    let Some(entries) = content.as_object() else {
        return;
    };
    if entries.contains_key("expires") {
        push_if_current(parse_membership(content), now, out);
        return;
    }
    for entry in entries.values() {
        let Value::Array(items) = entry else {
            continue;
        };
        for item in items {
            push_if_current(parse_membership(item), now, out);
        }
    }
}

fn parse_membership(value: &Value) -> Option<Membership> {
    let object = value.as_object()?;
    match object.get("expires") {
        None | Some(Value::Null) => Some(Membership { expires: None }),
        Some(Value::Number(number)) => {
            let expires_ms = number.as_i64()?;
            let expires = if expires_ms >= ABSOLUTE_EPOCH_MS_THRESHOLD {
                Some(DateTime::from_timestamp_millis(expires_ms)?)
            } else {
                object
                    .get("created_ts")
                    .and_then(Value::as_i64)
                    .and_then(|created_ts| created_ts.checked_add(expires_ms))
                    .and_then(DateTime::from_timestamp_millis)
            };
            Some(Membership { expires })
        }
        Some(_) => None,
    }
}

fn push_if_current(membership: Option<Membership>, now: DateTime<Utc>, out: &mut Vec<Membership>) {
    let Some(membership) = membership else {
        return;
    };
    if membership.expires.is_none_or(|expires| expires > now) {
        out.push(membership);
    }
}

#[cfg(test)]
mod tests {
    use chrono::{Duration, Utc};
    use serde_json::json;
    use wiremock::matchers::{
        bearer_token, body_json, method, path, path_regex, query_param, query_param_is_missing,
    };
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::app::ports::{HomeserverError, HomeserverPort};
    use crate::domain::guest::GuestPassword;
    use crate::domain::ids::{AccessToken, GuestLocalpart, MatrixUserId, RoomId};

    const AS_TOKEN: &str = "as-secret-token";
    const BOT_USER: &str = "@guestcall:example.com";
    const ROOM: &str = "!room:example.com";
    const GUEST_USER: &str = "@guest_0123456789abcdef:example.com";
    const GUEST_LOCALPART: &str = "guest_0123456789abcdef";
    const CALL_MEMBER_EVENT_TYPE: &str = "org.matrix.msc3401.call.member";
    const STABLE_CALL_MEMBER_EVENT_TYPE: &str = "m.call.member";
    const ROOM_STATE_PATH: &str = "/_matrix/client/v3/rooms/!room:example.com/state";

    fn homeserver(server: &MockServer) -> TuwunelHomeserver {
        TuwunelHomeserver::new(
            server.uri(),
            AS_TOKEN.to_owned(),
            MatrixUserId::parse(BOT_USER).expect("bot user should parse"),
        )
    }

    fn guest_user() -> MatrixUserId {
        MatrixUserId::parse(GUEST_USER).expect("guest user should parse")
    }

    fn room() -> RoomId {
        RoomId::parse(ROOM).expect("room id should parse")
    }

    fn power_levels_path(room: &RoomId) -> String {
        format!(
            "/_matrix/client/v3/rooms/{}/state/m.room.power_levels",
            room.as_str()
        )
    }

    #[tokio::test]
    async fn should_register_user_with_as_token() {
        let server = MockServer::start().await;
        let localpart = GuestLocalpart::parse(GUEST_LOCALPART).expect("localpart should parse");
        let password = GuestPassword::new("guest-password");

        Mock::given(method("POST"))
            .and(path("/_matrix/client/v3/register"))
            .and(query_param("kind", "user"))
            .and(bearer_token(AS_TOKEN))
            .and(body_json(json!({
                "username": GUEST_LOCALPART,
                "password": "guest-password",
                "type": "m.login.application_service",
                "inhibit_login": true,
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"user_id": GUEST_USER})))
            .expect(1)
            .mount(&server)
            .await;

        let hs = homeserver(&server);
        let registered = hs
            .register_user(&localpart, &password)
            .await
            .expect("register should succeed");

        assert_eq!(registered, guest_user());
        server.verify().await;
    }

    #[tokio::test]
    async fn should_login_via_application_service_flow() {
        let server = MockServer::start().await;
        let user = guest_user();

        Mock::given(method("POST"))
            .and(path("/_matrix/client/v3/login"))
            .and(bearer_token(AS_TOKEN))
            .and(body_json(json!({
                "type": "m.login.application_service",
                "identifier": {
                    "type": "m.id.user",
                    "user": GUEST_USER,
                },
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "user_id": GUEST_USER,
                "access_token": "guest-access-token",
                "home_server": "example.com",
                "device_id": "GUESTDEVICE",
            })))
            .expect(1)
            .mount(&server)
            .await;

        let hs = homeserver(&server);
        let login = hs.login(&user).await.expect("login should succeed");

        assert_eq!(login.token.as_str(), "guest-access-token");
        assert_eq!(login.device_id.as_str(), "GUESTDEVICE");
        server.verify().await;
    }

    #[tokio::test]
    async fn should_reuse_requested_device_id_when_logging_in_as_bot() {
        let server = MockServer::start().await;
        let bot = MatrixUserId::parse("@guestcall:example.com").expect("valid bot user");
        let device = DeviceId::parse("BOTDEVICE").expect("valid device id");

        Mock::given(method("POST"))
            .and(path("/_matrix/client/v3/login"))
            .and(bearer_token(AS_TOKEN))
            .and(body_json(json!({
                "type": "m.login.application_service",
                "identifier": {
                    "type": "m.id.user",
                    "user": "@guestcall:example.com",
                },
                "device_id": "BOTDEVICE",
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "user_id": "@guestcall:example.com",
                "access_token": "bot-access-token",
                "home_server": "example.com",
                "device_id": "BOTDEVICE",
            })))
            .expect(1)
            .mount(&server)
            .await;

        let hs = homeserver(&server);
        let login = hs
            .login_with_device(&bot, Some(&device))
            .await
            .expect("bot login should succeed");

        assert_eq!(login.token.as_str(), "bot-access-token");
        assert_eq!(login.device_id.as_str(), "BOTDEVICE");
        server.verify().await;
    }

    #[tokio::test]
    async fn should_join_as_impersonated_user() {
        let server = MockServer::start().await;
        let user = guest_user();

        Mock::given(method("POST"))
            .and(path("/_matrix/client/v3/rooms/!room:example.com/join"))
            .and(query_param("user_id", GUEST_USER))
            .and(bearer_token(AS_TOKEN))
            .and(body_json(json!({})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"room_id": ROOM})))
            .expect(1)
            .mount(&server)
            .await;

        let hs = homeserver(&server);
        hs.join(&room(), &user).await.expect("join should succeed");

        server.verify().await;
    }

    #[tokio::test]
    async fn should_read_per_device_call_member_state() {
        let server = MockServer::start().await;
        let future_ms = (Utc::now() + Duration::hours(1)).timestamp_millis();

        Mock::given(method("GET"))
            .and(path(ROOM_STATE_PATH))
            .and(bearer_token(AS_TOKEN))
            .and(query_param_is_missing("user_id"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {
                    "type": CALL_MEMBER_EVENT_TYPE,
                    "state_key": "_@mitya:aaal.ooo_ClCAnAyq7B_m.call",
                    "content": {
                        "application": "m.call",
                        "call_id": "",
                        "device_id": "ClCAnAyq7B",
                        "expires": future_ms,
                        "foci_preferred": [],
                        "focus_active": {"type": "application"},
                        "m.call.intent": "audio",
                        "membershipID": "@mitya:aaal.ooo:ClCAnAyq7B",
                        "scope": "m.room",
                    },
                },
                {
                    "type": "m.room.member",
                    "state_key": "@mitya:aaal.ooo",
                    "content": {"membership": "join"},
                },
            ])))
            .expect(1)
            .mount(&server)
            .await;

        let hs = homeserver(&server);
        let state = hs
            .call_state(&room())
            .await
            .expect("call state should parse");

        assert_eq!(state.memberships.len(), 1);
        assert_eq!(
            state.memberships[0].expires,
            DateTime::from_timestamp_millis(future_ms)
        );
        assert!(state.is_active(Utc::now()));
        server.verify().await;
    }

    #[tokio::test]
    async fn should_report_inactive_when_all_memberships_expired() {
        let server = MockServer::start().await;
        let past_ms = (Utc::now() - Duration::hours(1)).timestamp_millis();

        Mock::given(method("GET"))
            .and(path(ROOM_STATE_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {
                    "type": CALL_MEMBER_EVENT_TYPE,
                    "state_key": "_@mitya:aaal.ooo_ClCAnAyq7B_m.call",
                    "content": {
                        "application": "m.call",
                        "device_id": "ClCAnAyq7B",
                        "expires": past_ms,
                        "scope": "m.room",
                    },
                },
            ])))
            .expect(1)
            .mount(&server)
            .await;

        let hs = homeserver(&server);
        let state = hs
            .call_state(&room())
            .await
            .expect("call state should parse");

        assert_eq!(state.memberships.len(), 0);
        assert!(!state.is_active(Utc::now()));
        server.verify().await;
    }

    #[tokio::test]
    async fn should_ignore_left_marker_state() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path(ROOM_STATE_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {
                    "type": CALL_MEMBER_EVENT_TYPE,
                    "state_key": "_@mitya:aaal.ooo_ClCAnAyq7B_m.call",
                    "content": {},
                },
            ])))
            .expect(1)
            .mount(&server)
            .await;

        let hs = homeserver(&server);
        let state = hs
            .call_state(&room())
            .await
            .expect("left marker should parse");

        assert!(state.memberships.is_empty());
        assert!(!state.is_active(Utc::now()));
        server.verify().await;
    }

    #[tokio::test]
    async fn should_read_legacy_user_keyed_state() {
        let server = MockServer::start().await;
        let future_ms = (Utc::now() + Duration::hours(1)).timestamp_millis();

        Mock::given(method("GET"))
            .and(path(ROOM_STATE_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {
                    "type": CALL_MEMBER_EVENT_TYPE,
                    "state_key": "@user:dom",
                    "content": {
                        "@user:dom": [
                            {
                                "application": "m.call",
                                "device_id": "DEVICE",
                                "expires": future_ms,
                            },
                        ],
                    },
                },
            ])))
            .expect(1)
            .mount(&server)
            .await;

        let hs = homeserver(&server);
        let state = hs
            .call_state(&room())
            .await
            .expect("legacy call state should parse");

        assert_eq!(state.memberships.len(), 1);
        assert!(state.is_active(Utc::now()));
        server.verify().await;
    }

    #[tokio::test]
    async fn should_read_ec_duration_expires() {
        let server = MockServer::start().await;
        let now_ms = Utc::now().timestamp_millis();

        Mock::given(method("GET"))
            .and(path(ROOM_STATE_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {
                    "type": CALL_MEMBER_EVENT_TYPE,
                    "state_key": "_@mitya:aaal.ooo_ClCAnAyq7B_m.call",
                    "content": {
                        "application": "m.call",
                        "call_id": "",
                        "created_ts": now_ms,
                        "device_id": "ClCAnAyq7B",
                        "expires": 15_001_000,
                        "m.call.intent": "audio",
                        "scope": "m.room",
                    },
                },
            ])))
            .expect(1)
            .mount(&server)
            .await;

        let hs = homeserver(&server);
        let state = hs
            .call_state(&room())
            .await
            .expect("duration expires should parse");

        assert_eq!(state.memberships.len(), 1);
        assert!(state.is_active(Utc::now()));
        server.verify().await;
    }

    #[tokio::test]
    async fn should_treat_stale_duration_membership_as_expired() {
        let server = MockServer::start().await;
        let stale_ms = (Utc::now() - Duration::hours(5)).timestamp_millis();

        Mock::given(method("GET"))
            .and(path(ROOM_STATE_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {
                    "type": CALL_MEMBER_EVENT_TYPE,
                    "state_key": "_@mitya:aaal.ooo_ClCAnAyq7B_m.call",
                    "content": {
                        "application": "m.call",
                        "created_ts": stale_ms,
                        "device_id": "ClCAnAyq7B",
                        "expires": 14_400_000,
                        "scope": "m.room",
                    },
                },
            ])))
            .expect(1)
            .mount(&server)
            .await;

        let hs = homeserver(&server);
        let state = hs
            .call_state(&room())
            .await
            .expect("stale duration should parse");

        assert!(state.memberships.is_empty());
        assert!(!state.is_active(Utc::now()));
        server.verify().await;
    }

    #[tokio::test]
    async fn should_treat_duration_without_created_ts_as_active() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path(ROOM_STATE_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {
                    "type": CALL_MEMBER_EVENT_TYPE,
                    "state_key": "_@mitya:aaal.ooo_ClCAnAyq7B_m.call",
                    "content": {
                        "application": "m.call",
                        "device_id": "ClCAnAyq7B",
                        "expires": 14_400_000,
                        "scope": "m.room",
                    },
                },
            ])))
            .expect(1)
            .mount(&server)
            .await;

        let hs = homeserver(&server);
        let state = hs
            .call_state(&room())
            .await
            .expect("duration without created_ts should parse");

        assert_eq!(state.memberships.len(), 1);
        assert_eq!(state.memberships[0].expires, None);
        assert!(state.is_active(Utc::now()));
        server.verify().await;
    }

    #[tokio::test]
    async fn should_read_legacy_duration_expires() {
        let server = MockServer::start().await;
        let now_ms = Utc::now().timestamp_millis();

        Mock::given(method("GET"))
            .and(path(ROOM_STATE_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {
                    "type": CALL_MEMBER_EVENT_TYPE,
                    "state_key": "@user:dom",
                    "content": {
                        "@user:dom": [
                            {
                                "application": "m.call",
                                "created_ts": now_ms,
                                "device_id": "DEVICE",
                                "expires": 14_400_000,
                            },
                        ],
                    },
                },
            ])))
            .expect(1)
            .mount(&server)
            .await;

        let hs = homeserver(&server);
        let state = hs
            .call_state(&room())
            .await
            .expect("legacy duration state should parse");

        assert_eq!(state.memberships.len(), 1);
        assert!(state.is_active(Utc::now()));
        server.verify().await;
    }

    #[tokio::test]
    async fn should_merge_stable_and_unstable_event_types() {
        let server = MockServer::start().await;
        let future_ms = (Utc::now() + Duration::hours(1)).timestamp_millis();

        Mock::given(method("GET"))
            .and(path(ROOM_STATE_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {
                    "type": STABLE_CALL_MEMBER_EVENT_TYPE,
                    "state_key": "_@a:example.com_DEV1_m.call",
                    "content": {
                        "application": "m.call",
                        "device_id": "DEV1",
                        "expires": future_ms,
                    },
                },
                {
                    "type": CALL_MEMBER_EVENT_TYPE,
                    "state_key": "_@b:example.com_DEV2_m.call",
                    "content": {
                        "application": "m.call",
                        "device_id": "DEV2",
                        "expires": future_ms,
                    },
                },
            ])))
            .expect(1)
            .mount(&server)
            .await;

        let hs = homeserver(&server);
        let state = hs
            .call_state(&room())
            .await
            .expect("mixed event types should parse");

        assert_eq!(state.memberships.len(), 2);
        server.verify().await;
    }

    #[tokio::test]
    async fn should_read_call_member_state() {
        let server = MockServer::start().await;
        let future_ms = (Utc::now() + Duration::hours(1)).timestamp_millis();
        let past_ms = (Utc::now() - Duration::hours(1)).timestamp_millis();

        Mock::given(method("GET"))
            .and(path(ROOM_STATE_PATH))
            .and(bearer_token(AS_TOKEN))
            .and(query_param_is_missing("user_id"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {
                    "type": CALL_MEMBER_EVENT_TYPE,
                    "state_key": "@host:example.com",
                    "content": {
                        "@host:example.com": [
                            {
                                "application": "m.call",
                                "call_id": "call-1",
                                "device_id": "HOSTDEVICE",
                                "expires": future_ms,
                                "membership": "join",
                            },
                            {
                                "application": "m.call",
                                "call_id": "call-1",
                                "device_id": "OLDDEVICE",
                                "expires": past_ms,
                                "membership": "leave",
                            },
                        ],
                    },
                },
            ])))
            .expect(1)
            .mount(&server)
            .await;

        let hs = homeserver(&server);
        let state = hs
            .call_state(&room())
            .await
            .expect("call state should parse");

        assert_eq!(state.memberships.len(), 1);
        assert_eq!(
            state.memberships[0].expires,
            DateTime::from_timestamp_millis(future_ms)
        );
        assert!(state.is_active(Utc::now()));
        server.verify().await;
    }

    #[tokio::test]
    async fn should_parse_call_member_state_defensively() {
        let server = MockServer::start().await;
        let future_ms = (Utc::now() + Duration::hours(1)).timestamp_millis();

        Mock::given(method("GET"))
            .and(path(ROOM_STATE_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {
                    "type": CALL_MEMBER_EVENT_TYPE,
                    "state_key": "_@host:example.com_HOSTDEVICE_m.call",
                    "content": {
                        "application": "m.call",
                        "device_id": "HOSTDEVICE",
                        "expires": future_ms,
                    },
                },
                {
                    "type": CALL_MEMBER_EVENT_TYPE,
                    "state_key": "@guest_other:example.com",
                    "content": {
                        "@guest_other:example.com": [
                            {"application": "m.call", "device_id": "GUESTDEVICE"},
                        ],
                    },
                },
                {
                    "type": CALL_MEMBER_EVENT_TYPE,
                    "state_key": "@junk_string:example.com",
                    "content": "not-a-membership",
                },
                {
                    "type": CALL_MEMBER_EVENT_TYPE,
                    "state_key": "@junk_array:example.com",
                    "content": {
                        "@junk_array:example.com": [
                            null,
                            42,
                            {"expires": "tomorrow"},
                            {"expires": future_ms},
                            [],
                        ],
                    },
                },
                {
                    "type": CALL_MEMBER_EVENT_TYPE,
                    "state_key": "_@junk_object:example.com_DEV_m.call",
                    "content": {"expires": {"bad": true}},
                },
                {
                    "type": CALL_MEMBER_EVENT_TYPE,
                    "state_key": "@junk_expired:example.com",
                    "content": {
                        "@junk_expired:example.com": [
                            {
                                "expires": (Utc::now() - Duration::hours(1)).timestamp_millis(),
                            },
                        ],
                    },
                },
                {
                    "type": CALL_MEMBER_EVENT_TYPE,
                    "state_key": "",
                    "content": {},
                },
                {
                    "type": "m.room.member",
                    "state_key": "@ignored:example.com",
                    "content": {"expires": future_ms},
                },
                "not-an-event",
                null,
            ])))
            .expect(1)
            .mount(&server)
            .await;

        let hs = homeserver(&server);
        let state = hs
            .call_state(&room())
            .await
            .expect("unknown shapes should be skipped, not rejected");

        assert_eq!(state.memberships.len(), 3);
        assert!(state.memberships.iter().any(|m| m.expires.is_none()));
        assert!(
            state
                .memberships
                .iter()
                .all(|m| m.expires.is_none_or(|expires| expires > Utc::now()))
        );
        assert!(state.is_active(Utc::now()));
        server.verify().await;
    }

    #[tokio::test]
    async fn should_treat_empty_call_state_as_inactive() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path(ROOM_STATE_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .expect(1)
            .mount(&server)
            .await;

        let hs = homeserver(&server);
        let state = hs
            .call_state(&room())
            .await
            .expect("empty call state should parse");

        assert!(state.memberships.is_empty());
        assert!(!state.is_active(Utc::now()));
        server.verify().await;
    }

    #[tokio::test]
    async fn should_treat_empty_membership_events_as_inactive() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path(ROOM_STATE_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {
                    "type": CALL_MEMBER_EVENT_TYPE,
                    "state_key": "_@mitya:aaal.ooo_ClCAnAyq7B_m.call",
                    "content": {},
                },
                {
                    "type": STABLE_CALL_MEMBER_EVENT_TYPE,
                    "state_key": "_@mitya:aaal.ooo_OtherDev_m.call",
                    "content": {},
                },
            ])))
            .expect(1)
            .mount(&server)
            .await;

        let hs = homeserver(&server);
        let state = hs
            .call_state(&room())
            .await
            .expect("empty memberships should mean no active call");

        assert!(state.memberships.is_empty());
        assert!(!state.is_active(Utc::now()));
        server.verify().await;
    }

    #[tokio::test]
    async fn should_error_on_non_2xx_call_state() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path(ROOM_STATE_PATH))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "errcode": "M_FORBIDDEN",
                "error": "not allowed",
            })))
            .expect(1)
            .mount(&server)
            .await;

        let hs = homeserver(&server);
        let error = hs
            .call_state(&room())
            .await
            .expect_err("non-2xx errors must still fail");

        match error {
            HomeserverError::Api { status, body } => {
                assert_eq!(status, 403);
                assert!(body.contains("M_FORBIDDEN"));
            }
            other => panic!("expected Api error, got {other:?}"),
        }
        server.verify().await;
    }

    #[tokio::test]
    async fn should_skip_non_object_call_state_body() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path(ROOM_STATE_PATH))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!([null, 42, "junk", {"type": 123}])),
            )
            .expect(1)
            .mount(&server)
            .await;

        let hs = homeserver(&server);
        let state = hs
            .call_state(&room())
            .await
            .expect("unexpected body shape should yield empty state");

        assert!(state.memberships.is_empty());
        assert!(!state.is_active(Utc::now()));
        server.verify().await;
    }

    #[tokio::test]
    async fn should_detect_invite_right_from_power_levels() {
        let server = MockServer::start().await;
        let denied_room = RoomId::parse("!denied:example.com").expect("room id should parse");
        let allowed_room = RoomId::parse("!allowed:example.com").expect("room id should parse");

        Mock::given(method("GET"))
            .and(path(power_levels_path(&denied_room)))
            .and(bearer_token(AS_TOKEN))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "users": {"@host:example.com": 100},
                "users_default": 0,
                "invite": 50,
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(power_levels_path(&allowed_room)))
            .and(bearer_token(AS_TOKEN))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "users": {
                    "@host:example.com": 100,
                    "@guestcall:example.com": 50,
                },
                "users_default": 0,
                "invite": 50,
            })))
            .expect(1)
            .mount(&server)
            .await;

        let hs = homeserver(&server);
        assert!(
            !hs.bot_can_invite(&denied_room)
                .await
                .expect("power levels should parse")
        );
        assert!(
            hs.bot_can_invite(&allowed_room)
                .await
                .expect("power levels should parse")
        );
        server.verify().await;
    }

    #[tokio::test]
    async fn should_compute_required_call_member_level_from_state_default() {
        let server = MockServer::start().await;
        let explicit_room =
            RoomId::parse("!state-default:example.com").expect("room id should parse");
        let implicit_room =
            RoomId::parse("!implicit-default:example.com").expect("room id should parse");

        Mock::given(method("GET"))
            .and(path(power_levels_path(&explicit_room)))
            .and(bearer_token(AS_TOKEN))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "users": {"@host:example.com": 100},
                "state_default": 50,
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(power_levels_path(&implicit_room)))
            .and(bearer_token(AS_TOKEN))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "users": {"@host:example.com": 100},
            })))
            .expect(1)
            .mount(&server)
            .await;

        let hs = homeserver(&server);
        assert_eq!(
            hs.required_call_member_power_level(&explicit_room)
                .await
                .expect("power levels should parse"),
            50
        );
        assert_eq!(
            hs.required_call_member_power_level(&implicit_room)
                .await
                .expect("power levels should parse"),
            50
        );
        server.verify().await;
    }

    #[tokio::test]
    async fn should_prefer_event_override() {
        let server = MockServer::start().await;
        let room = RoomId::parse("!override:example.com").expect("room id should parse");

        Mock::given(method("GET"))
            .and(path(power_levels_path(&room)))
            .and(bearer_token(AS_TOKEN))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "state_default": 50,
                "events": {"m.call.member": 0},
            })))
            .expect(1)
            .mount(&server)
            .await;

        let hs = homeserver(&server);
        assert_eq!(
            hs.required_call_member_power_level(&room)
                .await
                .expect("power levels should parse"),
            0
        );
        server.verify().await;
    }

    #[tokio::test]
    async fn should_take_min_of_present_overrides() {
        let server = MockServer::start().await;
        let room = RoomId::parse("!min-override:example.com").expect("room id should parse");

        Mock::given(method("GET"))
            .and(path(power_levels_path(&room)))
            .and(bearer_token(AS_TOKEN))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "state_default": 50,
                "events": {
                    "org.matrix.msc3401.call.member": 50,
                    "m.call.member": 0,
                },
            })))
            .expect(1)
            .mount(&server)
            .await;

        let hs = homeserver(&server);
        assert_eq!(
            hs.required_call_member_power_level(&room)
                .await
                .expect("power levels should parse"),
            0
        );
        server.verify().await;
    }

    #[tokio::test]
    async fn should_compute_power_levels_modification_level_from_events_override() {
        let server = MockServer::start().await;
        let room = RoomId::parse("!mod-override:example.com").expect("room id should parse");

        Mock::given(method("GET"))
            .and(path(power_levels_path(&room)))
            .and(bearer_token(AS_TOKEN))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "state_default": 50,
                "events": {"m.room.power_levels": 75},
            })))
            .expect(1)
            .mount(&server)
            .await;

        let hs = homeserver(&server);
        assert_eq!(
            hs.power_levels_modification_level(&room)
                .await
                .expect("power levels should parse"),
            75
        );
        server.verify().await;
    }

    #[tokio::test]
    async fn should_fall_back_to_state_default_for_modification_level() {
        let server = MockServer::start().await;
        let explicit_room =
            RoomId::parse("!mod-state-default:example.com").expect("room id should parse");
        let implicit_room =
            RoomId::parse("!mod-implicit:example.com").expect("room id should parse");

        Mock::given(method("GET"))
            .and(path(power_levels_path(&explicit_room)))
            .and(bearer_token(AS_TOKEN))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "state_default": 40,
                "events": {"m.call.member": 0},
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(power_levels_path(&implicit_room)))
            .and(bearer_token(AS_TOKEN))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "users": {"@host:example.com": 100},
            })))
            .expect(1)
            .mount(&server)
            .await;

        let hs = homeserver(&server);
        assert_eq!(
            hs.power_levels_modification_level(&explicit_room)
                .await
                .expect("power levels should parse"),
            40
        );
        assert_eq!(
            hs.power_levels_modification_level(&implicit_room)
                .await
                .expect("power levels should parse"),
            50
        );
        server.verify().await;
    }

    #[tokio::test]
    async fn should_set_call_member_overrides_when_required_above_zero() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path(power_levels_path(&room())))
            .and(bearer_token(AS_TOKEN))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "users": {"@host:example.com": 100},
                "users_default": 0,
                "state_default": 50,
                "events": {
                    "m.room.power_levels": 100,
                    "org.matrix.msc3401.call.member": 50,
                },
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path(power_levels_path(&room())))
            .and(bearer_token(AS_TOKEN))
            .and(query_param_is_missing("user_id"))
            .and(body_json(json!({
                "users": {"@host:example.com": 100},
                "users_default": 0,
                "state_default": 50,
                "events": {
                    "m.room.power_levels": 100,
                    "org.matrix.msc3401.call.member": 0,
                    "m.call.member": 0,
                },
            })))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"event_id": "$power-levels"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let hs = homeserver(&server);
        hs.allow_call_member_state(&room())
            .await
            .expect("enabling call member state should succeed");

        server.verify().await;
    }

    #[tokio::test]
    async fn should_skip_put_when_overrides_already_zero() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path(power_levels_path(&room())))
            .and(bearer_token(AS_TOKEN))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "users": {"@host:example.com": 100},
                "state_default": 50,
                "events": {
                    "org.matrix.msc3401.call.member": 0,
                    "m.call.member": 0,
                },
            })))
            .expect(1)
            .mount(&server)
            .await;

        let hs = homeserver(&server);
        hs.allow_call_member_state(&room())
            .await
            .expect("already-enabled room should be a no-op");

        let requests = server
            .received_requests()
            .await
            .expect("requests should be recorded");
        assert_eq!(requests.len(), 1, "no state PUT should be sent");
        assert_eq!(requests[0].method, Method::GET);
        server.verify().await;
    }

    #[tokio::test]
    async fn should_never_raise_or_drop_other_fields() {
        let server = MockServer::start().await;
        let original = json!({
            "users": {
                "@host:example.com": 100,
                "@guestcall:example.com": 75,
            },
            "users_default": 10,
            "events_default": 5,
            "state_default": 60,
            "ban": 55,
            "kick": 45,
            "invite": 35,
            "redact": 65,
            "notifications": {"room": 70},
            "events": {
                "m.room.power_levels": 100,
                "m.room.name": 50,
                "org.matrix.msc3401.call.member": 60,
                "m.call.member": 60,
            },
            "custom_top_level": {"nested": [1, 2, 3], "flag": true},
        });
        let mut expected = original.clone();
        expected["events"]["org.matrix.msc3401.call.member"] = json!(0);
        expected["events"]["m.call.member"] = json!(0);

        Mock::given(method("GET"))
            .and(path(power_levels_path(&room())))
            .and(bearer_token(AS_TOKEN))
            .respond_with(ResponseTemplate::new(200).set_body_json(original))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path(power_levels_path(&room())))
            .and(bearer_token(AS_TOKEN))
            .and(query_param_is_missing("user_id"))
            .and(body_json(expected.clone()))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"event_id": "$power-levels"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let hs = homeserver(&server);
        hs.allow_call_member_state(&room())
            .await
            .expect("override should preserve unrelated fields");

        server.verify().await;
        let requests = server
            .received_requests()
            .await
            .expect("requests should be recorded");
        let put = requests.last().expect("PUT request should be recorded");
        let body: Value = serde_json::from_slice(&put.body).expect("PUT body should be JSON");
        assert_eq!(body, expected);
    }

    #[tokio::test]
    async fn should_apply_power_level_defaults() {
        let server = MockServer::start().await;
        let explicit_room = RoomId::parse("!explicit:example.com").expect("room id should parse");
        let default_room = RoomId::parse("!defaults:example.com").expect("room id should parse");
        let host = MatrixUserId::parse("@host:example.com").expect("user id should parse");

        Mock::given(method("GET"))
            .and(path(power_levels_path(&explicit_room)))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "users": {"@host:example.com": 75},
                "users_default": 20,
                "invite": 50,
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(power_levels_path(&default_room)))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "users": {"@guestcall:example.com": 50},
            })))
            .mount(&server)
            .await;

        let hs = homeserver(&server);
        assert_eq!(
            hs.user_power_level(&explicit_room, &host)
                .await
                .expect("power level should parse"),
            75
        );
        assert_eq!(
            hs.user_power_level(&explicit_room, &guest_user())
                .await
                .expect("power level should parse"),
            20
        );
        assert_eq!(
            hs.user_power_level(&default_room, &guest_user())
                .await
                .expect("power level should parse"),
            0
        );
        assert!(
            hs.bot_can_invite(&default_room)
                .await
                .expect("power levels should parse")
        );
    }

    #[tokio::test]
    async fn should_raise_power_level_and_preserve_other_levels() {
        let server = MockServer::start().await;
        let guest = guest_user();

        Mock::given(method("GET"))
            .and(path(power_levels_path(&room())))
            .and(bearer_token(AS_TOKEN))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "users": {
                    "@host:example.com": 100,
                    "@guestcall:example.com": 50,
                },
                "users_default": 0,
                "invite": 50,
                "state_default": 50,
                "events": {"org.matrix.msc3401.call.member": 50},
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path(power_levels_path(&room())))
            .and(bearer_token(AS_TOKEN))
            .and(query_param_is_missing("user_id"))
            .and(body_json(json!({
                "users": {
                    "@host:example.com": 100,
                    "@guestcall:example.com": 50,
                    "@guest_0123456789abcdef:example.com": 50,
                },
                "users_default": 0,
                "invite": 50,
                "state_default": 50,
                "events": {"org.matrix.msc3401.call.member": 50},
            })))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"event_id": "$power-levels"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let hs = homeserver(&server);
        hs.ensure_power_level(&room(), &guest, 50)
            .await
            .expect("raising power level should succeed");

        server.verify().await;
    }

    #[tokio::test]
    async fn should_skip_power_level_update_when_already_sufficient() {
        let server = MockServer::start().await;
        let guest = guest_user();

        Mock::given(method("GET"))
            .and(path(power_levels_path(&room())))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "users": {"@guest_0123456789abcdef:example.com": 50},
                "users_default": 0,
            })))
            .expect(1)
            .mount(&server)
            .await;

        let hs = homeserver(&server);
        hs.ensure_power_level(&room(), &guest, 50)
            .await
            .expect("sufficient power level should be a no-op");

        let requests = server
            .received_requests()
            .await
            .expect("requests should be recorded");
        assert_eq!(requests.len(), 1, "no state PUT should be sent");
        server.verify().await;
    }

    #[tokio::test]
    async fn should_surface_forbidden_power_level_update_as_api_error() {
        let server = MockServer::start().await;
        let guest = guest_user();

        Mock::given(method("GET"))
            .and(path(power_levels_path(&room())))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "users": {},
                "users_default": 0,
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path(power_levels_path(&room())))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "errcode": "M_FORBIDDEN",
                "error": "M_FORBIDDEN: sender does not have enough power to change power levels",
            })))
            .expect(1)
            .mount(&server)
            .await;

        let hs = homeserver(&server);
        let error = hs
            .ensure_power_level(&room(), &guest, 50)
            .await
            .expect_err("forbidden state update should fail");

        match error {
            HomeserverError::Api { status, body } => {
                assert_eq!(status, 403);
                assert!(body.contains("M_FORBIDDEN"));
            }
            other => panic!("expected Api error, got {other:?}"),
        }
        server.verify().await;
    }

    #[tokio::test]
    async fn should_invite_as_bot() {
        let server = MockServer::start().await;
        let user = guest_user();

        Mock::given(method("POST"))
            .and(path("/_matrix/client/v3/rooms/!room:example.com/invite"))
            .and(bearer_token(AS_TOKEN))
            .and(query_param_is_missing("user_id"))
            .and(body_json(json!({"user_id": GUEST_USER})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let hs = homeserver(&server);
        hs.invite(&room(), &user)
            .await
            .expect("invite should succeed");

        server.verify().await;
    }

    #[tokio::test]
    async fn should_send_text_as_bot() {
        let server = MockServer::start().await;

        Mock::given(method("PUT"))
            .and(path_regex(
                r"^/_matrix/client/v3/rooms/!room:example\.com/send/m\.room\.message/[^/]+$",
            ))
            .and(bearer_token(AS_TOKEN))
            .and(query_param_is_missing("user_id"))
            .and(body_json(
                json!({"msgtype": "m.text", "body": "hello guest"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"event_id": "$message"})))
            .expect(2)
            .mount(&server)
            .await;

        let hs = homeserver(&server);
        hs.send_text(&room(), "hello guest")
            .await
            .expect("first message should send");
        hs.send_text(&room(), "hello guest")
            .await
            .expect("second message should send");

        let requests = server
            .received_requests()
            .await
            .expect("requests should be recorded");
        assert_eq!(requests.len(), 2);
        let paths: std::collections::HashSet<String> = requests
            .iter()
            .map(|request| request.url.path().to_owned())
            .collect();
        assert_eq!(paths.len(), 2, "each message needs a fresh txn id");
        server.verify().await;
    }

    #[tokio::test]
    async fn should_deactivate_with_guest_token_and_password_auth() {
        let server = MockServer::start().await;
        let user = guest_user();
        let token = AccessToken::parse("guest-access-token").expect("token should parse");
        let password = GuestPassword::new("guest-password");

        Mock::given(method("POST"))
            .and(path("/_matrix/client/v3/account/deactivate"))
            .and(bearer_token("guest-access-token"))
            .and(body_json(json!({
                "auth": {
                    "type": "m.login.password",
                    "identifier": {
                        "type": "m.id.user",
                        "user": GUEST_USER,
                    },
                    "password": "guest-password",
                },
            })))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"id_server_unbind_result": "no-support"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let hs = homeserver(&server);
        hs.deactivate(&user, &token, &password)
            .await
            .expect("deactivate should succeed");

        server.verify().await;
    }

    #[tokio::test]
    async fn should_read_whoami_with_guest_token() {
        let server = MockServer::start().await;
        let token = AccessToken::parse("guest-access-token").expect("token should parse");

        Mock::given(method("GET"))
            .and(path("/_matrix/client/v3/account/whoami"))
            .and(bearer_token("guest-access-token"))
            .and(query_param_is_missing("user_id"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "user_id": GUEST_USER,
                "device_id": "GUESTDEVICE",
            })))
            .expect(1)
            .mount(&server)
            .await;

        let hs = homeserver(&server);
        let resolved = hs.whoami(&token).await.expect("whoami should succeed");

        assert_eq!(
            resolved,
            Whoami {
                user: guest_user(),
                device_id: Some(DeviceId::parse("GUESTDEVICE").expect("device id should parse")),
            }
        );
        server.verify().await;
    }

    #[tokio::test]
    async fn should_treat_missing_whoami_device_id_as_none() {
        let server = MockServer::start().await;
        let token = AccessToken::parse("guest-access-token").expect("token should parse");

        Mock::given(method("GET"))
            .and(path("/_matrix/client/v3/account/whoami"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "user_id": GUEST_USER,
                "device_id": null,
            })))
            .expect(1)
            .mount(&server)
            .await;

        let hs = homeserver(&server);
        let resolved = hs.whoami(&token).await.expect("whoami should succeed");

        assert_eq!(
            resolved,
            Whoami {
                user: guest_user(),
                device_id: None,
            }
        );
        server.verify().await;
    }

    #[tokio::test]
    async fn should_error_on_non_2xx() {
        let server = MockServer::start().await;

        Mock::given(method("PUT"))
            .and(path_regex(
                r"^/_matrix/client/v3/rooms/!room:example\.com/send/m\.room\.message/[^/]+$",
            ))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "errcode": "M_FORBIDDEN",
                "error": "M_FORBIDDEN: sender does not have enough power",
            })))
            .expect(1)
            .mount(&server)
            .await;

        let hs = homeserver(&server);
        let error = hs
            .send_text(&room(), "hello guest")
            .await
            .expect_err("non-2xx should fail");

        match error {
            HomeserverError::Api { status, body } => {
                assert_eq!(status, 403);
                assert!(body.contains("M_FORBIDDEN"));
            }
            other => panic!("expected Api error, got {other:?}"),
        }
        server.verify().await;
    }

    #[tokio::test]
    async fn should_report_malformed_success_body_as_transport_error() {
        let server = MockServer::start().await;
        let token = AccessToken::parse("guest-access-token").expect("token should parse");

        Mock::given(method("GET"))
            .and(path("/_matrix/client/v3/account/whoami"))
            .respond_with(ResponseTemplate::new(200).set_body_string("not json"))
            .expect(1)
            .mount(&server)
            .await;

        let hs = homeserver(&server);
        let error = hs
            .whoami(&token)
            .await
            .expect_err("malformed body should fail");

        assert!(matches!(error, HomeserverError::Transport(_)));
        server.verify().await;
    }
}
