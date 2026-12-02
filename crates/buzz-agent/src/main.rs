// Test code may use the production bans in clippy.toml.
#![cfg_attr(test, allow(clippy::disallowed_methods, clippy::disallowed_macros))]

fn main() {
    if let Err(e) = buzz_agent::run() {
        eprintln!("Error: {e}");
        std::process::exit(1);
    }
}
