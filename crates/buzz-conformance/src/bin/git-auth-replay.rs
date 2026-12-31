//! Replay a Desktop enforce-mode lap using two independently captured JSONL files.
use buzz_conformance::git_auth::{check_git_auth, GitAuthRecord};
use std::{env, error::Error, fs, process::ExitCode};

fn read(path: &str) -> Result<Vec<GitAuthRecord>, Box<dyn Error>> {
    fs::read_to_string(path)?
        .lines()
        .enumerate()
        .map(|(index, line)| {
            serde_json::from_str(line).map_err(|e| format!("{path} line {}: {e}", index + 1).into())
        })
        .collect()
}

fn run() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = env::args().skip(1).collect();
    let [provider, relay, count] = args.as_slice() else {
        return Err("usage: git-auth-replay PROVIDER_JSONL RELAY_JSONL EXPECTED_REQUESTS".into());
    };
    check_git_auth(&read(provider)?, &read(relay)?, count.parse()?)?;
    println!("Replayed {count} upstream Git requests.");
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
