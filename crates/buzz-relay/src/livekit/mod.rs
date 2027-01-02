//! LiveKit control plane. Media travels directly between clients and LiveKit.

pub(crate) mod admission;
mod closes;
mod config;
mod control;
mod hooks;
pub(crate) mod http;
mod leave;
mod lifecycle;
mod liveness;
mod presence;
mod renew;
mod runtime;
mod side;
mod sweep;
mod transaction;
pub(crate) mod webhook;

pub use closes::Closes;
pub use config::LiveKitConfig;
pub use control::{Control, ControlError, GrantResponse};
pub use runtime::Runtime;

#[cfg(test)]
#[path = "parent_tests.rs"]
mod parent_postgres_tests;
#[cfg(test)]
mod postgres_tests;
#[cfg(test)]
#[path = "sweep_tests.rs"]
mod sweep_postgres_tests;
#[cfg(test)]
mod test_support;

#[cfg(test)]
#[path = "renewal_tests.rs"]
mod renewal_postgres_tests;

#[cfg(test)]
mod webhook_tests;

#[cfg(test)]
mod liveness_tests;

#[cfg(test)]
mod lifecycle_tests;

mod trace;

#[cfg(test)]
#[path = "authorization_tests.rs"]
mod authorization_postgres_tests;
