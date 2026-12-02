// Test code may use the production bans in clippy.toml.
#![cfg_attr(test, allow(clippy::disallowed_methods, clippy::disallowed_macros))]

fn main() {
    std::process::exit(git_credential_nostr::run());
}
