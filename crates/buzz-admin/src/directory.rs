//! Explicit single-community directory maintenance and opt-in test data.
use anyhow::{bail, Context, Result};
use buzz_db::{
    directory_profiles::{DirectoryAdmission, DirectoryCleanup},
    Scope,
};
use clap::Subcommand;

#[derive(Subcommand)]
pub enum Command {
    /// Purge (empty fields) or strip fields removed from this issuer's allowlist.
    /// Stop old writers first. Repeat using the printed cursor until scanned=0.
    #[command(group(clap::ArgGroup::new("cleanup_mode").required(true).args(["fields","purge"])))]
    Cleanup {
        #[arg(long)]
        issuer: String,
        #[arg(long, value_delimiter = ',')]
        fields: Vec<String>,
        /// Explicitly purge all directory fields for this issuer/community.
        #[arg(long)]
        purge: bool,
        #[arg(long, default_value = "")]
        after: String,
    },
    /// Publish synthetic fields for an existing verified staging subject only.
    /// Also requires BUZZ_DIRECTORY_TEST_SEED=true. Never use for production data.
    Seed {
        #[arg(long)]
        issuer: String,
        #[arg(long)]
        pubkey: String,
        /// JSON object using the protocol's directory vocabulary.
        #[arg(long)]
        fields_json: String,
        #[arg(long)]
        acknowledge_test_data: bool,
    },
}

pub async fn run(command: Command) -> Result<i32> {
    let (db, pubsub, keys) = super::connect_member_services().await?;
    let tenant = super::resolve_admin_tenant(&db).await?;
    let scope = Scope::Home(tenant.community());
    match command {
        Command::Cleanup {
            issuer,
            mut fields,
            purge,
            after,
        } => {
            if fields
                .iter()
                .any(|f| !buzz_auth::nip_fi::directory::valid_field_name(f))
            {
                bail!("invalid allowlist field");
            }
            if fields.is_empty() && !purge {
                bail!("cleanup requires --fields or --purge");
            }
            fields.sort();
            fields.dedup();
            let result = db
                .cleanup_directory_profiles(
                    scope,
                    DirectoryCleanup {
                        issuer: &issuer,
                        fields: &fields,
                        after: &after,
                    },
                    &keys,
                )
                .await?;
            for event in &result.events {
                pubsub
                    .publish_event(&tenant, buzz_pubsub::EventTopic::Global, event)
                    .await?;
            }
            println!(
                "{}",
                serde_json::json!({"scanned":result.scanned,"after":result.after,"published":result.events.len(),"deleted":result.deleted,"complete":result.scanned==0})
            );
        }
        Command::Seed {
            issuer,
            pubkey,
            fields_json,
            acknowledge_test_data,
        } => {
            if !acknowledge_test_data
                || std::env::var("BUZZ_DIRECTORY_TEST_SEED").as_deref() != Ok("true")
            {
                bail!("seed requires --acknowledge-test-data and BUZZ_DIRECTORY_TEST_SEED=true on an isolated test community");
            }
            let pubkey = nostr::PublicKey::parse(&pubkey)
                .context("invalid subject pubkey")?
                .to_hex();
            let exists = db
                .directory_seed_subject(Scope::Home(tenant.community()), &pubkey, &issuer)
                .await?;
            if !exists {
                bail!("test subject must already have a verified profile from this issuer");
            }
            if fields_json.len() > 32768 {
                bail!("seed JSON exceeds 32 KiB");
            }
            let value: serde_json::Value = serde_json::from_str(&fields_json)?;
            let claim = buzz_auth::nip_fi::directory::DirectoryClaim::from_value(&value);
            if !claim.rejected.is_empty() || claim.fields.is_empty() {
                bail!("seed contains invalid fields or is empty");
            }
            let now = chrono::Utc::now();
            let event = db
                .seed_directory_profile(
                    scope,
                    DirectoryAdmission {
                        issuer: &issuer,
                        pubkey: &pubkey,
                        issued_at: now,
                        admitted_at: now,
                        fields: &claim.fields,
                        enabled: true,
                        membership_required: true,
                    },
                    &keys,
                )
                .await?;
            if let Some(event) = event {
                pubsub
                    .publish_event(&tenant, buzz_pubsub::EventTopic::Global, &event)
                    .await?;
                println!("{}", serde_json::json!({"published":event.id.to_hex()}));
            } else {
                println!("{}", serde_json::json!({"published":null}));
            }
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    #[test]
    fn cleanup_requires_an_explicit_mode() {
        let prefix = [
            "buzz-admin",
            "directory",
            "cleanup",
            "--issuer",
            "https://issuer.example.org",
        ];
        assert!(super::super::Cli::try_parse_from(prefix).is_err());
        assert!(super::super::Cli::try_parse_from(prefix.into_iter().chain(["--purge"])).is_ok());
        assert!(
            super::super::Cli::try_parse_from(prefix.into_iter().chain(["--fields", "title"]))
                .is_ok()
        );
        assert!(super::super::Cli::try_parse_from(
            prefix.into_iter().chain(["--fields", "title", "--purge"])
        )
        .is_err());
    }
}
