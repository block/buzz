//! LiveKit control plane. Media travels directly between clients and LiveKit.

pub(crate) mod admission;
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

pub use config::LiveKitConfig;
pub use control::{Control, ControlError, GrantResponse};
pub use runtime::Runtime;

#[cfg(test)]
mod parent_tests;
#[cfg(test)]
mod postgres_tests;
#[cfg(test)]
mod sweep_tests;
#[cfg(test)]
mod test_support;

#[cfg(test)]
mod renewal_tests;

#[cfg(test)]
mod webhook_tests;

#[cfg(test)]
mod liveness_tests;

#[cfg(test)]
mod lifecycle_tests;

mod trace;

#[cfg(test)]
mod authorization_tests;
