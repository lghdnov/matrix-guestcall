//! Application layer: ports (traits) for external dependencies and test fakes.

pub mod create_link;
pub mod deactivate_expired;
pub(crate) mod deactivation;
pub mod join_guest;
pub mod ports;
pub mod revoke_link;
pub mod testing;
