// Test code may use the production bans in clippy.toml.
#![cfg_attr(test, allow(clippy::disallowed_methods, clippy::disallowed_macros))]

#[tokio::main]
async fn main() {
    std::process::exit(buzz_cli::run_from_args(std::env::args()).await);
}
