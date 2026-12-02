// Test code may use the production bans in clippy.toml.
#![cfg_attr(test, allow(clippy::disallowed_methods, clippy::disallowed_macros))]

fn main() -> Result<(), Box<dyn std::error::Error>> {
    buzz_dev_mcp::run()
}
