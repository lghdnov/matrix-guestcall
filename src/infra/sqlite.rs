//! SQLite persistence adapters for links, guests and transaction deduplication.
//!
//! All timestamps are stored as RFC3339 strings and identifiers as UUID or
//! opaque token strings. Queries are always parameterized; stored secrets
//! (`guests.password`, `guests.access_token`) are never included in error
//! messages or logs.
//!
//! Concurrency note: the guest-limit check in `JoinGuest` runs before the new
//! guest row is written, so two concurrent mints for the same link can both
//! observe a count below `max_guests` and overshoot the limit. This adapter
//! does not enforce the limit; the TOCTOU lives at the application layer.

use std::str::FromStr;

use chrono::{DateTime, SecondsFormat, Utc};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteRow};
use sqlx::{Row, SqlitePool};
use uuid::Uuid;

use crate::app::ports::{CommandEvents, GuestRepository, LinkRepository, RepoError};
use crate::domain::guest::{Guest, GuestId, GuestPassword};
use crate::domain::ids::{AccessToken, DeviceId, LinkToken, MatrixUserId, RoomId, SessionId};
use crate::domain::link::{Link, LinkId, LinkStatus, LinkUsable, Reason};

const MAX_POOL_CONNECTIONS: u32 = 5;

const LINK_COLUMNS: &str = "id, room_id, token, created_at, expires_at, max_guests, status";
const GUEST_COLUMNS: &str =
    "id, link_id, session_id, user_id, access_token, device_id, password, created_at, swept_at";

/// Errors produced while opening or migrating the SQLite database.
#[derive(Debug, thiserror::Error)]
pub enum SqliteInitError {
    /// Opening the database or running connection setup failed.
    #[error("could not open sqlite database: {0}")]
    Connect(#[from] sqlx::Error),
    /// Applying the embedded migrations failed.
    #[error("could not apply sqlite migrations: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),
}

/// Opens a SQLite pool with WAL journaling and foreign keys enabled, then
/// applies the embedded migrations.
pub async fn connect(database_url: &str) -> Result<SqlitePool, SqliteInitError> {
    let options = SqliteConnectOptions::from_str(database_url)?
        .create_if_missing(true)
        .foreign_keys(true)
        .journal_mode(SqliteJournalMode::Wal);
    let pool = SqlitePoolOptions::new()
        .max_connections(MAX_POOL_CONNECTIONS)
        .connect_with(options)
        .await?;
    sqlx::migrate!("./migrations").run(&pool).await?;
    Ok(pool)
}

/// Records `txn_id` as seen at `now`.
///
/// Returns `Ok(true)` when the transaction id was new and `Ok(false)` when
/// it had already been recorded.
pub async fn mark_txn_seen(
    pool: &SqlitePool,
    txn_id: &str,
    now: DateTime<Utc>,
) -> Result<bool, RepoError> {
    let result = sqlx::query(
        "INSERT INTO seen_txns (txn_id, seen_at) VALUES (?, ?) \
         ON CONFLICT (txn_id) DO NOTHING",
    )
    .bind(txn_id)
    .bind(format_timestamp(now))
    .execute(pool)
    .await
    .map_err(storage_error)?;
    Ok(result.rows_affected() > 0)
}

/// Records `event_id` as a seen command event at `now`.
///
/// Returns `Ok(true)` when the event id was new and `Ok(false)` when it had
/// already been recorded.
pub async fn mark_command_seen(
    pool: &SqlitePool,
    event_id: &str,
    now: DateTime<Utc>,
) -> Result<bool, RepoError> {
    let result = sqlx::query(
        "INSERT INTO command_events (event_id, seen_at) VALUES (?, ?) \
         ON CONFLICT (event_id) DO NOTHING",
    )
    .bind(event_id)
    .bind(format_timestamp(now))
    .execute(pool)
    .await
    .map_err(storage_error)?;
    Ok(result.rows_affected() > 0)
}

/// SQLite adapter for [`CommandEvents`].
#[derive(Debug, Clone)]
pub struct SqliteCommandEvents {
    pool: SqlitePool,
}

impl SqliteCommandEvents {
    /// Creates the adapter over a shared connection pool.
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }
}

#[async_trait::async_trait]
impl CommandEvents for SqliteCommandEvents {
    async fn mark_command_seen(&self, event_id: &str) -> Result<bool, RepoError> {
        mark_command_seen(&self.pool, event_id, Utc::now()).await
    }
}

/// SQLite adapter for [`LinkRepository`].
#[derive(Debug, Clone)]
pub struct SqliteLinks {
    pool: SqlitePool,
}

impl SqliteLinks {
    /// Creates the adapter over a shared connection pool.
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// Records `txn_id` as seen at `now`; see [`mark_txn_seen`].
    pub async fn mark_txn_seen(&self, txn_id: &str, now: DateTime<Utc>) -> Result<bool, RepoError> {
        mark_txn_seen(&self.pool, txn_id, now).await
    }
}

#[async_trait::async_trait]
impl LinkRepository for SqliteLinks {
    async fn insert(&self, link: &Link) -> Result<(), RepoError> {
        sqlx::query(
            "INSERT INTO links (id, room_id, token, created_at, expires_at, max_guests, status) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(link.id.0.to_string())
        .bind(link.room.as_str())
        .bind(link.token.as_str())
        .bind(format_timestamp(link.created_at))
        .bind(format_timestamp(link.expires_at))
        .bind(i64::from(link.max_guests))
        .bind(status_str(link.status))
        .execute(&self.pool)
        .await
        .map_err(storage_error)?;
        Ok(())
    }

    async fn find_by_token(&self, token: &LinkToken) -> Result<Option<Link>, RepoError> {
        let row = sqlx::query(&format!("SELECT {LINK_COLUMNS} FROM links WHERE token = ?"))
            .bind(token.as_str())
            .fetch_optional(&self.pool)
            .await
            .map_err(storage_error)?;
        row.as_ref().map(map_link).transpose()
    }

    async fn find_active_by_room(&self, room: &RoomId) -> Result<Option<Link>, RepoError> {
        let row = sqlx::query(&format!(
            "SELECT {LINK_COLUMNS} FROM links \
             WHERE room_id = ? AND status = 'active' \
             ORDER BY created_at DESC, id DESC LIMIT 1"
        ))
        .bind(room.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(storage_error)?;
        row.as_ref().map(map_link).transpose()
    }

    async fn save(&self, link: &Link) -> Result<(), RepoError> {
        let result = sqlx::query(
            "UPDATE links \
             SET room_id = ?, token = ?, created_at = ?, expires_at = ?, max_guests = ?, status = ? \
             WHERE id = ?",
        )
        .bind(link.room.as_str())
        .bind(link.token.as_str())
        .bind(format_timestamp(link.created_at))
        .bind(format_timestamp(link.expires_at))
        .bind(i64::from(link.max_guests))
        .bind(status_str(link.status))
        .bind(link.id.0.to_string())
        .execute(&self.pool)
        .await
        .map_err(storage_error)?;
        if result.rows_affected() == 0 {
            return Err(RepoError::Storage(format!("link {} not found", link.id.0)));
        }
        Ok(())
    }

    async fn expired_with_guests(
        &self,
        now: DateTime<Utc>,
    ) -> Result<Vec<(Link, Vec<Guest>)>, RepoError> {
        let rows = sqlx::query(&format!("SELECT {LINK_COLUMNS} FROM links"))
            .fetch_all(&self.pool)
            .await
            .map_err(storage_error)?;
        let mut candidates = Vec::new();
        for row in &rows {
            let link = map_link(row)?;
            let needs_sweep = match link.status {
                LinkStatus::Active => {
                    matches!(link.is_usable(now), LinkUsable::No(Reason::Expired))
                }
                LinkStatus::Revoked => true,
            };
            if needs_sweep {
                candidates.push(link);
            }
        }
        candidates.sort_by_key(|link| (link.created_at, link.id.0));

        let mut result = Vec::with_capacity(candidates.len());
        for link in candidates {
            let guest_rows = sqlx::query(&format!(
                "SELECT {GUEST_COLUMNS} FROM guests WHERE link_id = ?"
            ))
            .bind(link.id.0.to_string())
            .fetch_all(&self.pool)
            .await
            .map_err(storage_error)?;
            let mut guests = Vec::new();
            for row in &guest_rows {
                let guest = map_guest(row)?;
                let swept = read_optional_text(row, "swept_at")?;
                if swept.is_none() {
                    guests.push(guest);
                }
            }
            if guests.is_empty() {
                // An expired active link that never had guests keeps reporting
                // an empty guest list; a revoked link with no unswept guests or
                // a link whose guests were all swept is excluded.
                let keep_empty = link.status == LinkStatus::Active && guest_rows.is_empty();
                if !keep_empty {
                    continue;
                }
            }
            guests.sort_by_key(|guest| (guest.created_at, guest.id.0));
            result.push((link, guests));
        }
        Ok(result)
    }
}

/// SQLite adapter for [`GuestRepository`].
#[derive(Debug, Clone)]
pub struct SqliteGuests {
    pool: SqlitePool,
}

impl SqliteGuests {
    /// Creates the adapter over a shared connection pool.
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }
}

#[async_trait::async_trait]
impl GuestRepository for SqliteGuests {
    async fn insert(&self, guest: &Guest) -> Result<(), RepoError> {
        sqlx::query(
            "INSERT INTO guests \
             (id, link_id, session_id, user_id, access_token, device_id, password, created_at, swept_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, NULL) \
             ON CONFLICT (link_id, session_id) DO UPDATE SET \
               id = excluded.id, user_id = excluded.user_id, \
               access_token = excluded.access_token, device_id = excluded.device_id, \
               password = excluded.password, created_at = excluded.created_at, swept_at = NULL",
        )
        .bind(guest.id.0.to_string())
        .bind(guest.link.0.to_string())
        .bind(guest.session.as_str())
        .bind(guest.user.as_str())
        .bind(guest.token.as_str())
        .bind(guest.device_id.as_ref().map(DeviceId::as_str))
        .bind(guest.password.expose_secret())
        .bind(format_timestamp(guest.created_at))
        .execute(&self.pool)
        .await
        .map_err(storage_error)?;
        Ok(())
    }

    async fn find_by_session_and_link(
        &self,
        session: &SessionId,
        link: &LinkId,
    ) -> Result<Option<Guest>, RepoError> {
        let row = sqlx::query(&format!(
            "SELECT {GUEST_COLUMNS} FROM guests WHERE session_id = ? AND link_id = ? LIMIT 1"
        ))
        .bind(session.as_str())
        .bind(link.0.to_string())
        .fetch_optional(&self.pool)
        .await
        .map_err(storage_error)?;
        row.as_ref().map(map_guest).transpose()
    }

    async fn count_by_link(&self, link: &LinkId) -> Result<u32, RepoError> {
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM guests WHERE link_id = ?")
            .bind(link.0.to_string())
            .fetch_one(&self.pool)
            .await
            .map_err(storage_error)?;
        u32::try_from(count)
            .map_err(|error| RepoError::Storage(format!("guest count overflow: {error}")))
    }

    async fn list_by_link(&self, link: &LinkId) -> Result<Vec<Guest>, RepoError> {
        let rows = sqlx::query(&format!(
            "SELECT {GUEST_COLUMNS} FROM guests WHERE link_id = ?"
        ))
        .bind(link.0.to_string())
        .fetch_all(&self.pool)
        .await
        .map_err(storage_error)?;
        let mut guests = Vec::with_capacity(rows.len());
        for row in &rows {
            guests.push(map_guest(row)?);
        }
        guests.sort_by_key(|guest| (guest.created_at, guest.id.0));
        Ok(guests)
    }

    async fn mark_swept(&self, guest: &GuestId) -> Result<(), RepoError> {
        sqlx::query("UPDATE guests SET swept_at = COALESCE(swept_at, ?) WHERE id = ?")
            .bind(format_timestamp(Utc::now()))
            .bind(guest.0.to_string())
            .execute(&self.pool)
            .await
            .map_err(storage_error)?;
        Ok(())
    }
}

fn storage_error(error: sqlx::Error) -> RepoError {
    RepoError::Storage(format!("sqlite operation failed: {error}"))
}

fn format_timestamp(value: DateTime<Utc>) -> String {
    value.to_rfc3339_opts(SecondsFormat::AutoSi, true)
}

fn column_text(row: &SqliteRow, column: &str) -> Result<String, RepoError> {
    row.try_get::<String, _>(column)
        .map_err(|error| RepoError::Storage(format!("could not read column `{column}`: {error}")))
}

fn read_optional_text(row: &SqliteRow, column: &str) -> Result<Option<String>, RepoError> {
    row.try_get::<Option<String>, _>(column)
        .map_err(|error| RepoError::Storage(format!("could not read column `{column}`: {error}")))
}

fn parse_timestamp(raw: &str, column: &str) -> Result<DateTime<Utc>, RepoError> {
    DateTime::parse_from_rfc3339(raw)
        .map(|parsed| parsed.with_timezone(&Utc))
        .map_err(|error| {
            RepoError::Storage(format!("invalid RFC3339 timestamp in `{column}`: {error}"))
        })
}

fn parse_uuid(raw: &str, column: &str) -> Result<Uuid, RepoError> {
    Uuid::parse_str(raw)
        .map_err(|error| RepoError::Storage(format!("invalid uuid in `{column}`: {error}")))
}

fn parse_status(raw: &str) -> Result<LinkStatus, RepoError> {
    match raw {
        "active" => Ok(LinkStatus::Active),
        "revoked" => Ok(LinkStatus::Revoked),
        _ => Err(RepoError::Storage("invalid stored link status".to_owned())),
    }
}

fn status_str(status: LinkStatus) -> &'static str {
    match status {
        LinkStatus::Active => "active",
        LinkStatus::Revoked => "revoked",
    }
}

fn map_link(row: &SqliteRow) -> Result<Link, RepoError> {
    let max_guests_raw = row.try_get::<i64, _>("max_guests").map_err(|error| {
        RepoError::Storage(format!("could not read column `max_guests`: {error}"))
    })?;
    let max_guests = u32::try_from(max_guests_raw)
        .map_err(|_| RepoError::Storage("stored max_guests out of range".to_owned()))?;
    Ok(Link {
        id: LinkId(parse_uuid(&column_text(row, "id")?, "id")?),
        room: RoomId::parse(&column_text(row, "room_id")?)
            .map_err(|error| RepoError::Storage(format!("invalid stored room id: {error}")))?,
        token: LinkToken::parse(&column_text(row, "token")?)
            .map_err(|error| RepoError::Storage(format!("invalid stored link token: {error}")))?,
        created_at: parse_timestamp(&column_text(row, "created_at")?, "created_at")?,
        expires_at: parse_timestamp(&column_text(row, "expires_at")?, "expires_at")?,
        max_guests,
        status: parse_status(&column_text(row, "status")?)?,
    })
}

fn map_guest(row: &SqliteRow) -> Result<Guest, RepoError> {
    Ok(Guest {
        id: GuestId(parse_uuid(&column_text(row, "id")?, "id")?),
        link: LinkId(parse_uuid(&column_text(row, "link_id")?, "link_id")?),
        session: SessionId::parse(&column_text(row, "session_id")?)
            .map_err(|error| RepoError::Storage(format!("invalid stored session id: {error}")))?,
        user: MatrixUserId::parse(&column_text(row, "user_id")?).map_err(|error| {
            RepoError::Storage(format!("invalid stored matrix user id: {error}"))
        })?,
        token: AccessToken::parse(&column_text(row, "access_token")?)
            .map_err(|error| RepoError::Storage(format!("invalid stored access token: {error}")))?,
        device_id: read_optional_text(row, "device_id")?
            .map(|raw| {
                DeviceId::parse(&raw).map_err(|error| {
                    RepoError::Storage(format!("invalid stored device id: {error}"))
                })
            })
            .transpose()?,
        password: GuestPassword::new(column_text(row, "password")?),
        created_at: parse_timestamp(&column_text(row, "created_at")?, "created_at")?,
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use chrono::{DateTime, Utc};
    use sqlx::SqlitePool;
    use tempfile::TempDir;

    use super::*;
    use crate::app::ports::{GuestRepository, LinkRepository, RepoError};
    use crate::domain::guest::{Guest, GuestPassword};
    use crate::domain::ids::{AccessToken, DeviceId, LinkToken, MatrixUserId, RoomId, SessionId};
    use crate::domain::link::{Link, LinkId, LinkStatus};

    struct TestDb {
        pool: SqlitePool,
        _dir: TempDir,
    }

    async fn test_db() -> TestDb {
        let dir = tempfile::tempdir().expect("temp dir should be created");
        let url = format!("sqlite://{}", dir.path().join("test.db").display());
        let pool = connect(&url).await.expect("database should connect");
        TestDb { pool, _dir: dir }
    }

    fn room(raw: &str) -> RoomId {
        RoomId::parse(raw).expect("valid room id should parse")
    }

    fn created_at() -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000, 123_456_789).expect("valid timestamp should build")
    }

    fn link(raw_room: &str, raw_token: &str, at: DateTime<Utc>, ttl_secs: u64, max: u32) -> Link {
        Link::new(
            room(raw_room),
            LinkToken::parse(raw_token).expect("valid link token should parse"),
            at,
            Duration::from_secs(ttl_secs),
            max,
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

    #[tokio::test]
    async fn should_roundtrip_link() {
        // Arrange
        let db = test_db().await;
        let links = SqliteLinks::new(db.pool.clone());
        let created = created_at();
        let token = LinkToken::parse("link000000000000000001").expect("valid token");
        let stored = Link::new(
            room("!room:example.com"),
            token.clone(),
            created,
            Duration::from_secs(3_600),
            7,
        );

        // Act
        links.insert(&stored).await.expect("insert should succeed");
        let by_token = links
            .find_by_token(&token)
            .await
            .expect("lookup should succeed")
            .expect("link should exist");
        let active = links
            .find_active_by_room(&room("!room:example.com"))
            .await
            .expect("lookup should succeed");

        // Assert
        assert_eq!(by_token, stored);
        assert_eq!(by_token.id, stored.id);
        assert_eq!(by_token.created_at, created);
        assert_eq!(by_token.expires_at, stored.expires_at);
        assert_eq!(by_token.max_guests, 7);
        assert_eq!(by_token.status, LinkStatus::Active);
        assert_eq!(active, Some(stored.clone()));

        let raw_created: String =
            sqlx::query_scalar("SELECT created_at FROM links WHERE token = ?")
                .bind(token.as_str())
                .fetch_one(&db.pool)
                .await
                .expect("raw timestamp should be readable");
        let parsed =
            DateTime::parse_from_rfc3339(&raw_created).expect("stored timestamp should be RFC3339");
        assert_eq!(parsed.with_timezone(&Utc), created);

        let mut revoked = stored.clone();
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
                .find_active_by_room(&room("!room:example.com"))
                .await
                .expect("lookup should succeed"),
            None
        );

        let missing = Link::new(
            room("!missing:example.com"),
            LinkToken::parse("link000000000000000099").expect("valid token"),
            created,
            Duration::from_secs(60),
            1,
        );
        assert!(matches!(
            links.save(&missing).await,
            Err(RepoError::Storage(_))
        ));
    }

    #[tokio::test]
    async fn should_find_active_by_room_excluding_revoked() {
        // Arrange
        let db = test_db().await;
        let links = SqliteLinks::new(db.pool.clone());
        let created = created_at();
        let active = link(
            "!room-a:example.com",
            "link000000000000000001",
            created,
            600,
            5,
        );
        let mut revoked_same_room = link(
            "!room-a:example.com",
            "link000000000000000002",
            created,
            600,
            5,
        );
        revoked_same_room.revoke();
        let mut revoked_only = link(
            "!room-c:example.com",
            "link000000000000000003",
            created,
            600,
            5,
        );
        revoked_only.revoke();
        links.insert(&active).await.expect("insert should succeed");
        links
            .insert(&revoked_same_room)
            .await
            .expect("insert should succeed");
        links
            .insert(&revoked_only)
            .await
            .expect("insert should succeed");

        // Act
        let found = links
            .find_active_by_room(&room("!room-a:example.com"))
            .await
            .expect("lookup should succeed");
        let none = links
            .find_active_by_room(&room("!room-c:example.com"))
            .await
            .expect("lookup should succeed");

        // Assert
        assert_eq!(found, Some(active));
        assert_eq!(none, None);
    }

    #[tokio::test]
    async fn should_count_guests_per_link() {
        // Arrange
        let db = test_db().await;
        let links = SqliteLinks::new(db.pool.clone());
        let guests = SqliteGuests::new(db.pool.clone());
        let created = created_at();
        let first_link = link(
            "!room-a:example.com",
            "link000000000000000001",
            created,
            600,
            5,
        );
        let second_link = link(
            "!room-b:example.com",
            "link000000000000000002",
            created,
            600,
            5,
        );
        links
            .insert(&first_link)
            .await
            .expect("insert should succeed");
        links
            .insert(&second_link)
            .await
            .expect("insert should succeed");

        let first = guest(
            &first_link,
            "sess000000000000000001",
            "@guest_0000000000000001:example.com",
            "stored-token-1",
            "pw-1",
            created,
        );
        let second = guest(
            &first_link,
            "sess000000000000000002",
            "@guest_0000000000000002:example.com",
            "stored-token-2",
            "pw-2",
            created + chrono::TimeDelta::seconds(1),
        );
        let third = guest(
            &second_link,
            "sess000000000000000001",
            "@guest_0000000000000003:example.com",
            "stored-token-3",
            "pw-3",
            created,
        );
        for stored in [&first, &second, &third] {
            guests.insert(stored).await.expect("insert should succeed");
        }
        let unlinked = Guest::new(
            LinkId(uuid::Uuid::from_u128(42)),
            SessionId::parse("sess000000000000000009").expect("valid session"),
            MatrixUserId::parse("@guest_0000000000000009:example.com").expect("valid user"),
            AccessToken::parse("stored-token-9").expect("valid token"),
            None,
            GuestPassword::new("pw-9"),
            created,
        );

        // Act
        let first_count = guests
            .count_by_link(&first_link.id)
            .await
            .expect("count should succeed");
        let second_count = guests
            .count_by_link(&second_link.id)
            .await
            .expect("count should succeed");
        let other_count = guests
            .count_by_link(&LinkId(uuid::Uuid::from_u128(99)))
            .await
            .expect("count should succeed");
        let lookup = guests
            .find_by_session_and_link(
                &SessionId::parse("sess000000000000000002").expect("valid session"),
                &first_link.id,
            )
            .await
            .expect("lookup should succeed");
        let listed = guests
            .list_by_link(&first_link.id)
            .await
            .expect("list should succeed");
        let foreign_key_error = guests.insert(&unlinked).await;

        // Assert
        assert_eq!(first_count, 2);
        assert_eq!(second_count, 1);
        assert_eq!(other_count, 0);
        assert_eq!(lookup, Some(second.clone()));
        assert_eq!(listed, vec![first.clone(), second.clone()]);
        assert_eq!(listed[0].password, GuestPassword::new("pw-1"));
        assert!(matches!(foreign_key_error, Err(RepoError::Storage(_))));
    }

    #[tokio::test]
    async fn should_upsert_guest_unique_per_session_and_link() {
        // Arrange
        let db = test_db().await;
        let links = SqliteLinks::new(db.pool.clone());
        let guests = SqliteGuests::new(db.pool.clone());
        let created = created_at();
        let first_link = link(
            "!room-a:example.com",
            "link000000000000000001",
            created,
            600,
            5,
        );
        let second_link = link(
            "!room-b:example.com",
            "link000000000000000002",
            created,
            600,
            5,
        );
        links
            .insert(&first_link)
            .await
            .expect("insert should succeed");
        links
            .insert(&second_link)
            .await
            .expect("insert should succeed");
        let session = SessionId::parse("sess000000000000000001").expect("valid session");
        let original = guest(
            &first_link,
            session.as_str(),
            "@guest_0000000000000001:example.com",
            "stored-token-1",
            "pw-1",
            created,
        );
        guests
            .insert(&original)
            .await
            .expect("insert should succeed");
        let replacement = Guest::new(
            first_link.id,
            session.clone(),
            MatrixUserId::parse("@guest_0000000000000002:example.com").expect("valid user"),
            AccessToken::parse("stored-token-2").expect("valid token"),
            None,
            GuestPassword::new("pw-2"),
            created + chrono::TimeDelta::seconds(5),
        );
        let other_link = guest(
            &second_link,
            session.as_str(),
            "@guest_0000000000000003:example.com",
            "stored-token-3",
            "pw-3",
            created,
        );

        // Act
        guests
            .insert(&replacement)
            .await
            .expect("replacement insert should succeed");
        guests
            .insert(&other_link)
            .await
            .expect("other link insert should succeed");
        let found = guests
            .find_by_session_and_link(&session, &first_link.id)
            .await
            .expect("lookup should succeed");
        let first_list = guests
            .list_by_link(&first_link.id)
            .await
            .expect("list should succeed");
        let second_list = guests
            .list_by_link(&second_link.id)
            .await
            .expect("list should succeed");
        let first_count = guests
            .count_by_link(&first_link.id)
            .await
            .expect("count should succeed");
        let second_count = guests
            .count_by_link(&second_link.id)
            .await
            .expect("count should succeed");

        // Assert
        assert_eq!(found, Some(replacement.clone()));
        assert_eq!(first_list, vec![replacement]);
        assert_eq!(second_list, vec![other_link]);
        assert_eq!(first_count, 1);
        assert_eq!(second_count, 1);
        assert_ne!(original.id, first_list[0].id);
    }

    #[tokio::test]
    async fn should_list_expired_links_with_guests() {
        // Arrange
        let db = test_db().await;
        let links = SqliteLinks::new(db.pool.clone());
        let guests = SqliteGuests::new(db.pool.clone());
        let created = created_at();
        let now = created + chrono::TimeDelta::seconds(600);
        let first_expired = link(
            "!expired-a:example.com",
            "link000000000000000001",
            created,
            60,
            5,
        );
        let second_expired = link(
            "!expired-b:example.com",
            "link000000000000000002",
            created + chrono::TimeDelta::seconds(1),
            60,
            5,
        );
        let active = link(
            "!active:example.com",
            "link000000000000000003",
            created,
            3_600,
            5,
        );
        let mut revoked_expired = link(
            "!revoked:example.com",
            "link000000000000000004",
            created,
            60,
            5,
        );
        revoked_expired.revoke();
        for stored in [&first_expired, &second_expired, &active, &revoked_expired] {
            links.insert(stored).await.expect("insert should succeed");
        }
        let first_guest = guest(
            &first_expired,
            "sess000000000000000001",
            "@guest_0000000000000001:example.com",
            "stored-token-1",
            "pw-1",
            created,
        );
        let second_guest = guest(
            &first_expired,
            "sess000000000000000002",
            "@guest_0000000000000002:example.com",
            "stored-token-2",
            "pw-2",
            created + chrono::TimeDelta::seconds(1),
        );
        let third_guest = guest(
            &second_expired,
            "sess000000000000000003",
            "@guest_0000000000000003:example.com",
            "stored-token-3",
            "pw-3",
            created,
        );
        let active_guest = guest(
            &active,
            "sess000000000000000004",
            "@guest_0000000000000004:example.com",
            "stored-token-4",
            "pw-4",
            created,
        );
        let revoked_guest = guest(
            &revoked_expired,
            "sess000000000000000005",
            "@guest_0000000000000005:example.com",
            "stored-token-5",
            "pw-5",
            created,
        );
        for stored in [
            &first_guest,
            &second_guest,
            &third_guest,
            &active_guest,
            &revoked_guest,
        ] {
            guests.insert(stored).await.expect("insert should succeed");
        }
        guests
            .mark_swept(&revoked_guest.id)
            .await
            .expect("mark swept should succeed");

        // Act: before expiry nothing is swept
        let before_expiry = links
            .expired_with_guests(created)
            .await
            .expect("sweep query should succeed");
        let swept_initial = links
            .expired_with_guests(now)
            .await
            .expect("sweep query should succeed");

        // Assert
        assert!(before_expiry.is_empty());
        assert_eq!(
            swept_initial,
            vec![
                (
                    first_expired.clone(),
                    vec![first_guest.clone(), second_guest.clone()]
                ),
                (second_expired.clone(), vec![third_guest.clone()]),
            ]
        );

        // Act: mark one link's guests swept; its link disappears but the other stays
        guests
            .mark_swept(&first_guest.id)
            .await
            .expect("mark swept should succeed");
        guests
            .mark_swept(&first_guest.id)
            .await
            .expect("repeat mark swept should be idempotent");
        guests
            .mark_swept(&second_guest.id)
            .await
            .expect("mark swept should succeed");
        let after_first_link_swept = links
            .expired_with_guests(now)
            .await
            .expect("sweep query should succeed");

        // Assert
        assert_eq!(
            after_first_link_swept,
            vec![(second_expired.clone(), vec![third_guest.clone()])]
        );
        let raw_swept: Option<String> =
            sqlx::query_scalar("SELECT swept_at FROM guests WHERE id = ?")
                .bind(first_guest.id.0.to_string())
                .fetch_one(&db.pool)
                .await
                .expect("swept_at should be readable");
        let raw_swept = raw_swept.expect("swept_at should be set");
        assert!(DateTime::parse_from_rfc3339(&raw_swept).is_ok());
        assert_eq!(
            guests
                .list_by_link(&first_expired.id)
                .await
                .expect("list should succeed"),
            vec![first_guest.clone(), second_guest.clone()]
        );
        assert_eq!(
            guests
                .count_by_link(&first_expired.id)
                .await
                .expect("count should succeed"),
            2
        );

        // Act: sweep remaining link
        guests
            .mark_swept(&third_guest.id)
            .await
            .expect("mark swept should succeed");
        let all_swept = links
            .expired_with_guests(now)
            .await
            .expect("sweep query should succeed");

        // Assert
        assert!(all_swept.is_empty());
    }

    #[tokio::test]
    async fn should_list_revoked_links_with_unswept_guests() {
        // Arrange
        let db = test_db().await;
        let links = SqliteLinks::new(db.pool.clone());
        let guests = SqliteGuests::new(db.pool.clone());
        let created = created_at();
        let mut revoked = link(
            "!revoked:example.com",
            "link000000000000000001",
            created,
            3_600,
            5,
        );
        revoked.revoke();
        let mut revoked_swept = link(
            "!revoked-swept:example.com",
            "link000000000000000002",
            created,
            3_600,
            5,
        );
        revoked_swept.revoke();
        let mut revoked_empty = link(
            "!revoked-empty:example.com",
            "link000000000000000003",
            created,
            3_600,
            5,
        );
        revoked_empty.revoke();
        let active = link(
            "!active:example.com",
            "link000000000000000004",
            created,
            3_600,
            5,
        );
        for stored in [&revoked, &revoked_swept, &revoked_empty, &active] {
            links.insert(stored).await.expect("insert should succeed");
        }
        let unswept_guest = guest(
            &revoked,
            "sess000000000000000001",
            "@guest_0000000000000001:example.com",
            "stored-token-1",
            "pw-1",
            created,
        );
        let swept_guest = guest(
            &revoked_swept,
            "sess000000000000000002",
            "@guest_0000000000000002:example.com",
            "stored-token-2",
            "pw-2",
            created,
        );
        let active_guest = guest(
            &active,
            "sess000000000000000003",
            "@guest_0000000000000003:example.com",
            "stored-token-3",
            "pw-3",
            created,
        );
        for stored in [&unswept_guest, &swept_guest, &active_guest] {
            guests.insert(stored).await.expect("insert should succeed");
        }
        guests
            .mark_swept(&swept_guest.id)
            .await
            .expect("mark swept should succeed");

        // Act
        let unswept = links
            .expired_with_guests(created)
            .await
            .expect("sweep query should succeed");

        // Assert
        assert_eq!(
            unswept,
            vec![(revoked.clone(), vec![unswept_guest.clone()])]
        );

        // Act: once the remaining guest is swept the revoked link disappears
        guests
            .mark_swept(&unswept_guest.id)
            .await
            .expect("mark swept should succeed");
        let all_swept = links
            .expired_with_guests(created)
            .await
            .expect("sweep query should succeed");

        // Assert
        assert!(all_swept.is_empty());
    }

    #[tokio::test]
    async fn should_dedup_seen_txns() {
        // Arrange
        let db = test_db().await;
        let links = SqliteLinks::new(db.pool.clone());
        let now = created_at();

        // Act
        let first = mark_txn_seen(&db.pool, "$txn-1", now)
            .await
            .expect("insert should succeed");
        let second = mark_txn_seen(&db.pool, "$txn-1", now)
            .await
            .expect("repeat insert should succeed");
        let third = links
            .mark_txn_seen("$txn-2", now)
            .await
            .expect("insert should succeed");
        let fourth = links
            .mark_txn_seen("$txn-2", now)
            .await
            .expect("repeat insert should succeed");

        // Assert
        assert!(first);
        assert!(!second);
        assert!(third);
        assert!(!fourth);
        let seen_at: String = sqlx::query_scalar("SELECT seen_at FROM seen_txns WHERE txn_id = ?")
            .bind("$txn-2")
            .fetch_one(&db.pool)
            .await
            .expect("seen_at should be readable");
        assert!(DateTime::parse_from_rfc3339(&seen_at).is_ok());
    }

    #[tokio::test]
    async fn should_dedup_command_events_through_free_fn_and_adapter() {
        // Arrange
        let db = test_db().await;
        let events = SqliteCommandEvents::new(db.pool.clone());
        let now = created_at();

        // Act
        let first = mark_command_seen(&db.pool, "$event-1", now)
            .await
            .expect("insert should succeed");
        let second = mark_command_seen(&db.pool, "$event-1", now)
            .await
            .expect("repeat insert should succeed");
        let third = events
            .mark_command_seen("$event-2")
            .await
            .expect("adapter insert should succeed");
        let fourth = events
            .mark_command_seen("$event-2")
            .await
            .expect("adapter repeat insert should succeed");

        // Assert
        assert!(first);
        assert!(!second);
        assert!(third);
        assert!(!fourth);
        let seen_at: String =
            sqlx::query_scalar("SELECT seen_at FROM command_events WHERE event_id = ?")
                .bind("$event-2")
                .fetch_one(&db.pool)
                .await
                .expect("seen_at should be readable");
        assert!(DateTime::parse_from_rfc3339(&seen_at).is_ok());
    }

    #[tokio::test]
    async fn should_apply_command_events_migration_to_existing_database() {
        // Arrange: a database at the schema before 0003
        let dir = tempfile::tempdir().expect("temp dir should be created");
        let url = format!("sqlite://{}", dir.path().join("legacy.db").display());
        let options = SqliteConnectOptions::from_str(&url)
            .expect("sqlite options should parse")
            .create_if_missing(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(MAX_POOL_CONNECTIONS)
            .connect_with(options)
            .await
            .expect("legacy database should connect");
        sqlx::raw_sql(include_str!("../../migrations/0001_init.sql"))
            .execute(&pool)
            .await
            .expect("initial migration should apply");
        sqlx::raw_sql(include_str!("../../migrations/0002_guest_device_id.sql"))
            .execute(&pool)
            .await
            .expect("device_id migration should apply");

        // Act
        sqlx::raw_sql(include_str!("../../migrations/0003_command_events.sql"))
            .execute(&pool)
            .await
            .expect("command_events migration should apply on existing database");
        let first = mark_command_seen(&pool, "$event-1", created_at())
            .await
            .expect("insert after migration should succeed");
        let second = mark_command_seen(&pool, "$event-1", created_at())
            .await
            .expect("repeat insert after migration should succeed");

        // Assert
        assert!(first);
        assert!(!second);
        pool.close().await;
    }

    #[tokio::test]
    async fn should_persist_guest_device_id() {
        // Arrange
        let db = test_db().await;
        let links = SqliteLinks::new(db.pool.clone());
        let guests = SqliteGuests::new(db.pool.clone());
        let created = created_at();
        let owner = link(
            "!room:example.com",
            "link000000000000000001",
            created,
            600,
            5,
        );
        links
            .insert(&owner)
            .await
            .expect("link insert should succeed");
        let device_id = DeviceId::parse("GUESTDEVICE").expect("valid device id should parse");
        let stored = Guest::new(
            owner.id,
            SessionId::parse("sess000000000000000001").expect("valid session id should parse"),
            MatrixUserId::parse("@guest_0000000000000001:example.com")
                .expect("valid user id should parse"),
            AccessToken::parse("stored-token-1").expect("valid access token should parse"),
            Some(device_id.clone()),
            GuestPassword::new("pw-1"),
            created,
        );

        // Act
        guests
            .insert(&stored)
            .await
            .expect("guest insert should succeed");
        let found = guests
            .find_by_session_and_link(
                &SessionId::parse("sess000000000000000001").expect("valid session id"),
                &owner.id,
            )
            .await
            .expect("lookup should succeed")
            .expect("guest should exist");
        let raw: Option<String> = sqlx::query_scalar("SELECT device_id FROM guests WHERE id = ?")
            .bind(stored.id.0.to_string())
            .fetch_one(&db.pool)
            .await
            .expect("device_id column should be readable");

        // Assert
        assert_eq!(found.device_id, Some(device_id));
        assert_eq!(raw.as_deref(), Some("GUESTDEVICE"));
    }

    #[tokio::test]
    async fn should_apply_device_id_migration_to_existing_guest_rows() {
        // Arrange: a database at the initial schema with an existing guest row
        let dir = tempfile::tempdir().expect("temp dir should be created");
        let url = format!("sqlite://{}", dir.path().join("legacy.db").display());
        let options = SqliteConnectOptions::from_str(&url)
            .expect("sqlite options should parse")
            .create_if_missing(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(MAX_POOL_CONNECTIONS)
            .connect_with(options)
            .await
            .expect("legacy database should connect");
        sqlx::raw_sql(include_str!("../../migrations/0001_init.sql"))
            .execute(&pool)
            .await
            .expect("initial migration should apply");
        sqlx::query(
            "INSERT INTO links \
             (id, room_id, token, created_at, expires_at, max_guests, status) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(uuid::Uuid::from_u128(1).to_string())
        .bind("!room:example.com")
        .bind("link000000000000000001")
        .bind(format_timestamp(created_at()))
        .bind(format_timestamp(
            created_at() + chrono::TimeDelta::seconds(600),
        ))
        .bind(5_i64)
        .bind("active")
        .execute(&pool)
        .await
        .expect("legacy link should insert");
        sqlx::query(
            "INSERT INTO guests \
             (id, link_id, session_id, user_id, access_token, password, created_at, swept_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, NULL)",
        )
        .bind(uuid::Uuid::from_u128(2).to_string())
        .bind(uuid::Uuid::from_u128(1).to_string())
        .bind("sess000000000000000001")
        .bind("@guest_0000000000000001:example.com")
        .bind("stored-token-1")
        .bind("pw-1")
        .bind(format_timestamp(created_at()))
        .execute(&pool)
        .await
        .expect("legacy guest should insert");

        // Act
        sqlx::raw_sql(include_str!("../../migrations/0002_guest_device_id.sql"))
            .execute(&pool)
            .await
            .expect("device_id migration should apply on existing rows");
        let guests = SqliteGuests::new(pool.clone());
        let found = guests
            .find_by_session_and_link(
                &SessionId::parse("sess000000000000000001").expect("valid session id"),
                &LinkId(uuid::Uuid::from_u128(1)),
            )
            .await
            .expect("lookup should succeed")
            .expect("existing guest should remain readable");

        // Assert
        assert_eq!(found.device_id, None);
        pool.close().await;
    }

    #[tokio::test]
    async fn should_configure_wal_and_foreign_keys() {
        // Arrange
        let db = test_db().await;

        // Act
        let journal_mode: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(&db.pool)
            .await
            .expect("journal_mode should be readable");
        let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(&db.pool)
            .await
            .expect("foreign_keys should be readable");

        // Assert
        assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
        assert_eq!(foreign_keys, 1);
    }
}
