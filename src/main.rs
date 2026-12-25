//! Guestcall appservice binary: loads configuration, composes adapters and
//! use cases, starts the expiry sweep worker, the E2EE bot sync loop and
//! serves the HTTP router.
#![recursion_limit = "512"]

use std::net::SocketAddr;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use guestcall::app::create_link::{CreateLink, LinkPolicy};
use guestcall::app::deactivate_expired::DeactivateExpired;
use guestcall::app::join_guest::JoinGuest;
use guestcall::app::ports::{
    Clock, CommandEvents, GuestRepository, HomeserverPort, LinkRepository, RandomTokenGenerator,
    TokenGenerator,
};
use guestcall::app::revoke_link::RevokeLink;
use guestcall::bot::{BOT_LOCALPART, BotClient, BotError};
use guestcall::config::Config;
use guestcall::domain::error::DomainError;
use guestcall::domain::ids::MatrixUserId;
use guestcall::http::{AppState, app_router};
use guestcall::infra::homeserver::{DEFAULT_HTTP_TIMEOUT, TuwunelHomeserver};
use guestcall::infra::sqlite::{
    SqliteCommandEvents, SqliteGuests, SqliteInitError, SqliteLinks, connect,
};
use tokio::net::TcpListener;
#[cfg(unix)]
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::task::JoinHandle;
use tracing_subscriber::EnvFilter;

#[derive(Debug, thiserror::Error)]
enum StartupError {
    #[error("could not initialise sqlite: {0}")]
    Sqlite(#[from] SqliteInitError),
    #[error("invalid bot user id: {0}")]
    BotUser(#[from] DomainError),
    #[error("could not start E2EE bot: {0}")]
    Bot(#[from] BotError),
    #[error("could not build HTTP client: {0}")]
    HttpClient(#[from] reqwest::Error),
    #[error("could not bind {addr}: {source}")]
    Bind {
        addr: SocketAddr,
        #[source]
        source: std::io::Error,
    },
    #[error("server error: {0}")]
    Serve(#[from] std::io::Error),
    #[error("could not install shutdown signal handler: {0}")]
    Signal(#[source] std::io::Error),
    #[error("sweep worker exited unexpectedly")]
    SweepWorker,
    #[error("bot worker exited unexpectedly")]
    BotWorker,
}

struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    init_tracing();

    let config = match Config::from_env() {
        Ok(config) => config,
        Err(error) => {
            tracing::error!(%error, "invalid configuration");
            return ExitCode::FAILURE;
        }
    };
    tracing::info!(bind = %config.bind, "configuration loaded");

    match run(config).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(%error, "service stopped with error");
            ExitCode::FAILURE
        }
    }
}

async fn run(config: Config) -> Result<(), StartupError> {
    let bind = config.bind;
    let sweep_interval = config.sweep_interval;
    let public_homeserver_url = config.public_homeserver_url.clone();

    let pool = connect(&sqlite_url(&config.db_path)).await?;
    let bot_user = MatrixUserId::parse(&format!("@{BOT_LOCALPART}:{}", config.server_name))?;

    let http_client = reqwest::Client::builder()
        .timeout(DEFAULT_HTTP_TIMEOUT)
        .build()?;
    let homeserver_adapter = TuwunelHomeserver::with_client(
        http_client,
        config.homeserver_url.clone(),
        config.as_token.clone(),
        bot_user.clone(),
    );

    let homeserver: Arc<dyn HomeserverPort> = Arc::new(homeserver_adapter);
    let links: Arc<dyn LinkRepository> = Arc::new(SqliteLinks::new(pool.clone()));
    let guests: Arc<dyn GuestRepository> = Arc::new(SqliteGuests::new(pool.clone()));
    let command_events: Arc<dyn CommandEvents> = Arc::new(SqliteCommandEvents::new(pool.clone()));
    let tokens: Arc<dyn TokenGenerator> = Arc::new(RandomTokenGenerator::new());
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);

    let policy = LinkPolicy {
        ttl: config.link_ttl,
        max_guests: config.max_guests,
        min_pl: config.create_min_power_level,
    };
    let create_link = Arc::new(CreateLink::new(
        homeserver.clone(),
        links.clone(),
        clock.clone(),
        tokens.clone(),
        policy,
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
        clock,
        tokens.clone(),
        public_homeserver_url,
    ));
    let sweep = Arc::new(DeactivateExpired::new(homeserver.clone(), links, guests));

    let mut bot_handle = if config.bot_sync {
        Some(
            BotClient::start(
                &config,
                homeserver.clone(),
                create_link.clone(),
                revoke_link.clone(),
                pool.clone(),
            )
            .await?,
        )
    } else {
        tracing::info!("E2EE bot sync disabled by configuration");
        None
    };

    let state = AppState {
        cfg: Arc::new(config),
        create_link,
        revoke_link,
        homeserver,
        pool,
        command_events,
        bot_user,
        join_guest,
        tokens,
    };
    let router = app_router(state);

    let listener = TcpListener::bind(bind)
        .await
        .map_err(|source| StartupError::Bind { addr: bind, source })?;
    tracing::info!(%bind, "listening");

    #[cfg(unix)]
    let sigterm = signal(SignalKind::terminate()).map_err(StartupError::Signal)?;
    #[cfg(unix)]
    let shutdown = shutdown_signal(sigterm);
    #[cfg(not(unix))]
    let shutdown = shutdown_signal();

    let mut sweep_handle = tokio::spawn(sweep_loop(sweep, sweep_interval));
    let server = axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown);
    let serve_result = tokio::select! {
        result = server => result,
        exited = &mut sweep_handle => {
            match exited {
                Ok(()) => tracing::error!("sweep worker exited unexpectedly"),
                Err(error) => tracing::error!(%error, "sweep worker terminated unexpectedly"),
            }
            return Err(StartupError::SweepWorker);
        }
        exited = wait_bot(&mut bot_handle) => {
            match exited {
                Ok(()) => tracing::error!("bot worker exited unexpectedly"),
                Err(error) => tracing::error!(%error, "bot worker terminated unexpectedly"),
            }
            return Err(StartupError::BotWorker);
        }
    };

    sweep_handle.abort();
    match sweep_handle.await {
        Ok(()) => tracing::info!("sweep worker stopped"),
        Err(error) if error.is_cancelled() => tracing::debug!("sweep worker cancelled"),
        Err(error) => tracing::error!(%error, "sweep worker join failed"),
    }
    if let Some(handle) = bot_handle {
        handle.abort();
        match handle.await {
            Ok(()) => tracing::info!("bot worker stopped"),
            Err(error) if error.is_cancelled() => tracing::debug!("bot worker cancelled"),
            Err(error) => tracing::error!(%error, "bot worker join failed"),
        }
    }
    serve_result?;
    Ok(())
}

async fn wait_bot(handle: &mut Option<JoinHandle<()>>) -> Result<(), tokio::task::JoinError> {
    match handle {
        Some(handle) => handle.await,
        None => std::future::pending().await,
    }
}

async fn sweep_loop(sweep: Arc<DeactivateExpired>, interval: Duration) {
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        ticker.tick().await;
        match sweep.execute(Utc::now()).await {
            Ok(count) if count > 0 => tracing::info!(count, "swept expired guest links"),
            Ok(_) => {}
            Err(error) => tracing::warn!(%error, "expired guest sweep failed; continuing"),
        }
    }
}

#[cfg(unix)]
async fn shutdown_signal(mut sigterm: Signal) {
    let ctrl_c = async {
        match tokio::signal::ctrl_c().await {
            Ok(()) => tracing::info!("SIGINT received; stopping server"),
            Err(error) => {
                tracing::warn!(
                    %error,
                    "could not install SIGINT handler; relying on SIGTERM or process termination"
                );
                std::future::pending::<()>().await;
            }
        }
    };
    tokio::select! {
        _ = ctrl_c => {}
        _ = sigterm.recv() => tracing::info!("SIGTERM received; stopping server"),
    }
}

#[cfg(not(unix))]
async fn shutdown_signal() {
    match tokio::signal::ctrl_c().await {
        Ok(()) => tracing::info!("SIGINT received; stopping server"),
        Err(error) => {
            tracing::warn!(
                %error,
                "could not install shutdown signal handler; relying on process termination"
            );
            std::future::pending::<()>().await;
        }
    }
}

fn sqlite_url(db_path: &Path) -> String {
    format!("sqlite://{}", db_path.display())
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let builder = tracing_subscriber::fmt().with_env_filter(filter);

    #[cfg(debug_assertions)]
    {
        builder.pretty().init();
    }

    #[cfg(not(debug_assertions))]
    {
        builder.json().init();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use async_trait::async_trait;
    use chrono::{DateTime, Utc};
    use guestcall::app::deactivate_expired::DeactivateExpired;
    use guestcall::app::ports::{LinkRepository, RepoError};
    use guestcall::app::testing::{FakeHomeserver, InMemoryGuests};
    use guestcall::domain::guest::Guest;
    use guestcall::domain::ids::{LinkToken, RoomId};
    use guestcall::domain::link::Link;

    use super::{sqlite_url, sweep_loop};

    #[derive(Default)]
    struct FailingLinks {
        attempts: AtomicUsize,
    }

    #[async_trait]
    impl LinkRepository for FailingLinks {
        async fn insert(&self, _link: &Link) -> Result<(), RepoError> {
            Ok(())
        }

        async fn find_by_token(&self, _token: &LinkToken) -> Result<Option<Link>, RepoError> {
            Ok(None)
        }

        async fn find_active_by_room(&self, _room: &RoomId) -> Result<Option<Link>, RepoError> {
            Ok(None)
        }

        async fn save(&self, _link: &Link) -> Result<(), RepoError> {
            Ok(())
        }

        async fn expired_with_guests(
            &self,
            _now: DateTime<Utc>,
        ) -> Result<Vec<(Link, Vec<Guest>)>, RepoError> {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            Err(RepoError::Storage("database unavailable".to_owned()))
        }
    }

    #[tokio::test]
    async fn should_keep_sweeping_after_errors() {
        // Arrange
        let links = Arc::new(FailingLinks::default());
        let guests = Arc::new(InMemoryGuests::new());
        let homeserver = Arc::new(FakeHomeserver::new());
        let sweep = Arc::new(DeactivateExpired::new(homeserver, links.clone(), guests));

        // Act
        let handle = tokio::spawn(sweep_loop(sweep, Duration::from_millis(10)));
        tokio::time::sleep(Duration::from_millis(80)).await;
        let attempts = links.attempts.load(Ordering::SeqCst);
        handle.abort();

        // Assert
        let joined = handle.await;
        assert!(
            attempts >= 2,
            "sweep worker must keep running after errors, attempts={attempts}"
        );
        assert!(
            joined.is_err_and(|error| error.is_cancelled()),
            "worker should stop only when cancelled"
        );
    }

    #[test]
    fn should_build_sqlite_url_for_absolute_and_relative_paths() {
        assert_eq!(
            sqlite_url(std::path::Path::new("/var/lib/guestcall/state.db")),
            "sqlite:///var/lib/guestcall/state.db"
        );
        assert_eq!(
            sqlite_url(std::path::Path::new("./guestcall.db")),
            "sqlite://./guestcall.db"
        );
    }
}
