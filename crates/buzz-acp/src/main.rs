// Test code may use the production bans in clippy.toml.
#![cfg_attr(test, allow(clippy::disallowed_methods, clippy::disallowed_macros))]

fn main() -> anyhow::Result<()> {
    buzz_acp::run()
}
