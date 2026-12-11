//! One banned call per `clippy.toml` ban, each under `#[expect]`.
//!
//! Clippy only warns when it cannot resolve a ban's path, and that warning
//! does not fail `-D warnings`, so a misspelled or renamed ban would pass CI
//! while banning nothing. Here a broken ban leaves its expectation unfulfilled,
//! which does fail. Add a line for every new ban.

#![allow(dead_code)]

fn witness() {
    #[expect(clippy::disallowed_methods)]
    let _ = reqwest::Client::new;
    #[expect(clippy::disallowed_methods)]
    let _ = reqwest::get::<&str>;
    #[expect(clippy::disallowed_methods)]
    let _ = reqwest::Client::builder;
    #[expect(clippy::disallowed_methods)]
    let _ = reqwest::ClientBuilder::new;
    #[expect(clippy::disallowed_methods)]
    let _ = redis::Client::open::<&str>;
    #[expect(clippy::disallowed_methods)]
    let _ = tokio::sync::mpsc::unbounded_channel::<()>;
    #[expect(clippy::disallowed_methods)]
    let _ = std::thread::sleep;
    #[expect(clippy::disallowed_methods)]
    let _ = std::env::var::<&str>;
    #[expect(clippy::disallowed_methods)]
    let _ = std::env::var_os::<&str>;
    #[expect(clippy::disallowed_methods)]
    let _ = std::env::vars;
    #[expect(clippy::disallowed_methods)]
    let _ = std::env::vars_os;
    #[expect(clippy::disallowed_macros)]
    let _ = || dbg!(());
    #[expect(clippy::disallowed_macros)]
    let _ = || -> () { todo!() };
    #[expect(clippy::disallowed_macros)]
    let _ = || -> () { unimplemented!() };
}

/// Clippy reads only the nearest clippy.toml, so the relay's copy must keep
/// every root ban: outside its env-read block it matches the root file.
#[test]
fn relay_clippy_toml_matches_the_root() {
    let root = include_str!("../../../clippy.toml");
    let relay = include_str!("../clippy.toml");
    let (header, rest) = relay
        .split_once("\n\n")
        .expect("the relay file starts with its own header");
    assert!(header.starts_with('#'), "{header}");
    let (before, after) = rest
        .split_once("\n    # BEGIN buzz-relay env-read ban\n")
        .expect("BEGIN marker");
    let (_, after) = after
        .split_once("    # END buzz-relay env-read ban\n")
        .expect("END marker");
    assert_eq!(format!("{before}{after}"), root);
}
