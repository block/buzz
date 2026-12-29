//! Thin `buzz-admin deletions` adapter.

pub use buzz_deletion::Command as DeletionsCommand;

/// Delegate to the shared durable deletion engine. Commands that delete
/// stored objects hold the backup lock shared, so no backup runs with them.
pub async fn run(command: DeletionsCommand) -> anyhow::Result<i32> {
    let _backup_lock = match command {
        DeletionsCommand::Run { .. } | DeletionsCommand::Drain { .. } => {
            Some(crate::backup::lock_for_deletion().await?)
        }
        _ => None,
    };
    buzz_deletion::run(command).await
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    #[test]
    fn continuous_worker_command_is_not_exposed() {
        let command = crate::Cli::try_parse_from(["buzz-admin", "deletions", "worker"]);
        assert!(command.is_err());
    }
}
