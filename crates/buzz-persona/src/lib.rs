// Test code may use the production bans in clippy.toml.
#![cfg_attr(test, allow(clippy::disallowed_methods, clippy::disallowed_macros))]

pub mod manifest;
pub mod merge;
pub mod pack;
pub mod persona;
pub mod resolve;
pub mod validate;
