use std::process::ExitCode;

use guestcall::config::Config;
use tracing_subscriber::EnvFilter;

fn main() -> ExitCode {
    init_tracing();

    match Config::from_env() {
        Ok(config) => {
            tracing::info!(bind = %config.bind, "configuration loaded");
            ExitCode::SUCCESS
        }
        Err(error) => {
            tracing::error!(%error, "invalid configuration");
            ExitCode::FAILURE
        }
    }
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
