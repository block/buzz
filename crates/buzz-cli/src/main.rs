// Test code may use the production bans in clippy.toml.
#![cfg_attr(test, allow(clippy::disallowed_methods, clippy::disallowed_macros))]

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    #[cfg(unix)]
    if args
        .first()
        .and_then(|a| std::path::Path::new(a).file_stem())
        .is_some_and(|stem| stem == "git-remote-buzz")
    {
        let code = buzz_cli::git_carrier::remote_helper(args)
            .await
            .unwrap_or_else(|why| {
                eprintln!("git-remote-buzz: {why}");
                128
            });
        std::process::exit(code);
    }
    std::process::exit(buzz_cli::run_from_args(args).await);
}
