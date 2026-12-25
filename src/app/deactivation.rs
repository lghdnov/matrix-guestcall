//! Shared best-effort guest account deactivation.
//!
//! Deactivation requires the guest's own access token and password. The
//! stored token may already be dead, so a failed deactivation falls back to a
//! compensating password `login` that mints a fresh token first. Cleanup is
//! best-effort: failures are logged without secrets and never propagated.

use crate::app::ports::HomeserverPort;
use crate::domain::guest::GuestPassword;
use crate::domain::ids::{AccessToken, MatrixUserId};

/// Attempts to deactivate a guest user, falling back to a compensating login
/// when the known token is absent or no longer accepted.
pub(crate) async fn deactivate_guest(
    homeserver: &dyn HomeserverPort,
    user: &MatrixUserId,
    password: &GuestPassword,
    known_token: Option<&AccessToken>,
) {
    if let Some(token) = known_token {
        match homeserver.deactivate(user, token, password).await {
            Ok(()) => return,
            Err(error) => tracing::warn!(
                guest_user = user.as_str(),
                %error,
                "deactivating guest with stored token failed; retrying with a fresh token"
            ),
        }
    }

    let fresh_token = match homeserver.login(user).await {
        Ok(login) => login.token,
        Err(error) => {
            tracing::warn!(
                guest_user = user.as_str(),
                %error,
                "compensating login failed; registered guest user could not be deactivated"
            );
            return;
        }
    };
    if let Err(error) = homeserver.deactivate(user, &fresh_token, password).await {
        tracing::warn!(
            guest_user = user.as_str(),
            %error,
            "could not deactivate registered guest user"
        );
    }
}
