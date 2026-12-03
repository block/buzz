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
    #[expect(clippy::disallowed_macros)]
    let _ = || dbg!(());
    #[expect(clippy::disallowed_macros)]
    let _ = || -> () { todo!() };
    #[expect(clippy::disallowed_macros)]
    let _ = || -> () { unimplemented!() };
}
