//! The one place that says what user deletion does with every relay table.
//!
//! Every table in `schema/tables/public/` has exactly one entry in
//! [`TABLE_POLICIES`]. An entry names the stages that clean the table, or says
//! why no stage does. Each stage also declares the tables it cleans (derived
//! from its operation lists where it has them), and the unit tests below fail
//! when the registry, the stages and the schema disagree.
//!
//! Event kinds have their own registry in [`super::event_kinds`]; the `events`
//! entry here covers the table as a whole.

use serde::Serialize;
use serde_json::{json, Value};

/// What user deletion does with a table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// The listed stages clean the deleted user's rows.
    Handled,
    /// The listed stages clean some of the user's rows, and a known gap remains.
    Partial,
    /// No stage cleans this table yet; it needs work or a product decision.
    Pending,
    /// The table holds user data that deletion deliberately retains.
    Keep,
    /// The table never holds a user's data.
    NotUserData,
}

/// A user-deletion stage that cleans tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    /// `purge_media`: the user's uploader records and unshared stored files.
    PurgeMedia,
    /// `purge_content`: authored events, reactions, workflows and their side rows.
    PurgeContent,
    /// `purge_account`: community account records and personal settings.
    PurgeAccount,
    /// `purge_profile`: profile events, profile heads, archives and user rows.
    PurgeProfile,
    /// The standalone deployment-wide account command. The workflow never runs it.
    GlobalCommand,
}

/// One table's user-deletion policy.
#[derive(Debug, Serialize)]
pub struct TableEntry {
    /// Table name, exactly as in `schema/tables/public/<table>.sql`.
    pub table: &'static str,
    /// What deletion does with the table.
    pub status: Status,
    /// Stages that clean it; empty unless the status is handled or partial.
    pub stages: &'static [Stage],
    /// What happens to the user's rows, or why nothing does.
    pub note: &'static str,
}

const fn t(
    table: &'static str,
    status: Status,
    stages: &'static [Stage],
    note: &'static str,
) -> TableEntry {
    TableEntry {
        table,
        status,
        stages,
        note,
    }
}

use Stage::{GlobalCommand, PurgeAccount, PurgeContent, PurgeMedia, PurgeProfile};
use Status::{Handled, Keep, NotUserData, Partial, Pending};

/// Every relay table and what user deletion does with it, sorted by table name.
pub const TABLE_POLICIES: &[TableEntry] = &[
    t("_operator_global_tables", Keep, &[],
        "Migration-lint registry of operator-global table names and scoping reasons."),
    t("api_tokens", Handled, &[PurgeAccount],
        "Delete tokens the user owns; clear revoked_by on other people's tokens."),
    t("archived_identities", Handled, &[PurgeAccount, PurgeProfile],
        "Account clears replaced_by; profile removes the user's archive rows."),
    t("artifact_heads", Pending, &[],
        "Artifact events (kind 45010) are not deleted, so their heads stay."),
    t("artifact_revisions", Pending, &[],
        "Keyed by artifact event ID; follows the artifact kind 45010 gap."),
    t("audit_log", Keep, &[],
        "Hash-chained audit history. Media reads it to find the user's uploads."),
    t("backfill_audit", Keep, &[],
        "Operator audit of data backfills."),
    t("backfills", NotUserData, &[],
        "Backfill job state."),
    t("channel_heads", Handled, &[PurgeContent],
        "Content clears latest-message previews that point at deleted messages."),
    t("channel_members", Handled, &[PurgeAccount],
        "Delete the user's memberships; clear invited_by and removed_by on others."),
    t("channels", Pending, &[],
        "Channels survive; created_by, topic_set_by and purpose_set_by keep the user's key."),
    t("communities", Keep, &[],
        "Community records. Owned communities go through delete_owned_community."),
    t("community_auth_upgrades", Keep, &[],
        "Operator audit of community authentication upgrades."),
    t("community_bans", Keep, &[],
        "Moderation and enforcement history."),
    t("community_deletion_approvals", Keep, &[],
        "Audit record of community deletion approvals."),
    t("community_deletion_checkpoints", NotUserData, &[],
        "Community deletion executor progress."),
    t("community_deletion_executor_heartbeats", NotUserData, &[],
        "Community deletion executor liveness."),
    t("community_deletion_manifest_keys", NotUserData, &[],
        "Community deletion manifest keys."),
    t("community_deletion_requests", Keep, &[],
        "Audit record of community deletion requests."),
    t("community_nip_fi_issuers", NotUserData, &[],
        "Per-community identity issuer configuration."),
    t("community_serving_write_leases", Keep, &[],
        "Short-lived write leases with the operator who took them."),
    t("entity_deletion_approvals", Keep, &[],
        "Deletion evidence: who approved the request."),
    t("entity_deletion_requests", Keep, &[],
        "Deletion evidence: the request itself."),
    t("entity_deletion_stage_history", Keep, &[],
        "Deletion evidence: each stage's saved result."),
    t("event_mentions", Handled, &[PurgeContent, PurgeAccount, PurgeProfile],
        "Each stage deletes the mention rows of the events it deletes."),
    t("events", Partial, &[PurgeContent, PurgeAccount, PurgeProfile],
        "Each stage deletes the kinds event_kinds assigns it; kinds in NOT_DELETED stay."),
    t("git_grants", Pending, &[],
        "Grants owned by, given to, or revoked by the user or their agents stay."),
    t("git_repo_names", Pending, &[],
        "Repository names owned by the user stay."),
    t("join_policy_acceptances", Handled, &[PurgeAccount],
        "Delete the user's policy acceptances."),
    t("media_backfill_requests", NotUserData, &[],
        "Media backfill job state."),
    t("media_publications", Pending, &[],
        "Per-community published file hashes; not changed by media cleanup."),
    t("media_uploaders", Handled, &[PurgeMedia],
        "Delete the user's uploader rows once shared or stored files are handled."),
    t("moderation_actions", Keep, &[],
        "Moderation and enforcement history."),
    t("moderation_reports", Keep, &[],
        "Moderation history (kind 1984 reports are stored here)."),
    t("nip_fi_command_replays", Keep, &[],
        "Replay protection for identity commands."),
    t("nip_fi_disconnects", Pending, &[],
        "Identity disconnect records naming the user stay."),
    t("nip_fi_profile_heads", Handled, &[PurgeProfile],
        "Delete the user's profile heads."),
    t("operator_listener_outbox", Handled, &[PurgeContent, PurgeAccount, PurgeProfile],
        "Each stage deletes queued listener deliveries for the events it deletes."),
    t("operator_listener_pubkeys", Partial, &[GlobalCommand],
        "Only the standalone global command deletes these; the workflow never runs it."),
    t("outbox", Pending, &[],
        "Delivery queue; its payloads may contain user data."),
    t("parameterized_event_watermarks", Keep, &[],
        "Replay protection and deletion evidence."),
    t("personal_read_accounts", Handled, &[PurgeAccount],
        "Delete the user's read-state account row."),
    t("personal_read_frontiers", Handled, &[PurgeAccount],
        "Delete the user's read-state frontiers."),
    t("product_feedback", Handled, &[PurgeAccount, GlobalCommand],
        "Account deletes the user's feedback in each community; the global command deletes the rest."),
    t("pubkey_allowlist", Handled, &[PurgeAccount],
        "Delete the user's allowlist row; clear added_by on others."),
    t("push_gateway_challenges", NotUserData, &[],
        "Short-lived device attestation challenges."),
    t("push_gateway_delegations", Pending, &[],
        "Device delegations; device ownership is not attributed to users yet."),
    t("push_gateway_delivery_auth_replays", NotUserData, &[],
        "Push delivery replay protection."),
    t("push_gateway_delivery_request_replays", NotUserData, &[],
        "Push delivery replay protection."),
    t("push_gateway_endpoint_quotas", NotUserData, &[],
        "Push endpoint rate quotas."),
    t("push_gateway_installations", Pending, &[],
        "Device installations; device ownership is not attributed to users yet."),
    t("push_leases", Handled, &[PurgeContent],
        "Delete push leases the user authored."),
    t("push_match_queue", Handled, &[PurgeContent, PurgeAccount, PurgeProfile],
        "Each stage deletes queued push matches for the events it deletes."),
    t("push_wake_outbox", Handled, &[PurgeContent, PurgeAccount, PurgeProfile],
        "Each stage deletes queued push wakes for the events it deletes."),
    t("rate_limit_violations", Pending, &[],
        "Rate-limit violation records for the user stay."),
    t("reactions", Handled, &[PurgeContent, PurgeProfile],
        "Content deletes the user's reactions; profile deletes reactions on profile events."),
    t("relay_admin_actions", Keep, &[],
        "Moderation and enforcement history."),
    t("relay_admin_outbox", NotUserData, &[],
        "Admin task queue."),
    t("relay_invites", Handled, &[PurgeAccount],
        "Delete invites the user created."),
    t("relay_members", Handled, &[PurgeAccount],
        "Delete the user's community membership; clear added_by on others."),
    t("relay_operator_audit", Keep, &[],
        "Operator role audit history."),
    t("relay_operators", Partial, &[GlobalCommand],
        "Only the standalone global command removes operator roles; the workflow never runs it."),
    t("replica_heartbeat", NotUserData, &[],
        "Single replication heartbeat row."),
    t("scheduled_sends", Handled, &[PurgeContent],
        "Delete the user's scheduled sends."),
    t("scheduled_workflow_fires", Handled, &[PurgeContent],
        "Delete fire records of the user's deleted workflows."),
    t("search_backfill", NotUserData, &[],
        "Search backfill cursor."),
    t("search_index_generations", NotUserData, &[],
        "Search index generation state."),
    t("search_outbox", Handled, &[PurgeContent],
        "Content queues index updates for messages it deletes or erases."),
    t("storage_accounting_snapshots", NotUserData, &[],
        "Deployment storage accounting."),
    t("storage_taxonomy_sweeps", NotUserData, &[],
        "Storage sweep state."),
    t("thread_heads", Handled, &[PurgeContent],
        "Content clears thread activity previews that point at deleted messages."),
    t("thread_metadata", Handled, &[PurgeContent],
        "Content deletes metadata of deleted messages and repairs reply counts."),
    t("user_deletion_fences", Keep, &[],
        "Deletion evidence: blocks the user while deletion runs."),
    t("users", Handled, &[PurgeProfile],
        "Profile deletes the user and their owned agents' rows last."),
    t("workflow_approvals", Handled, &[PurgeContent],
        "Content erases recorded approval notes in the user's workflow runs."),
    t("workflow_runs", Handled, &[PurgeContent],
        "Content erases recorded personal trigger inputs."),
    t("workflows", Handled, &[PurgeContent],
        "Content deletes the user's unused workflows; profile blocks on the rest."),
];

/// Operator warning printed with [`coverage_gaps`].
pub const COVERAGE_GAPS_MESSAGE: &str = "Automated cleanup has known gaps in these tables. \
     We haven't checked whether this user has data there.";

/// Tables whose coverage is partial or pending, for the operator warning.
///
/// This lists known gaps in automated cleanup. It does not check whether the
/// user being deleted has rows in those tables.
pub fn coverage_gaps() -> Value {
    let tables: Vec<Value> = TABLE_POLICIES
        .iter()
        .filter(|entry| matches!(entry.status, Status::Partial | Status::Pending))
        .map(|entry| json!({"table": entry.table, "status": entry.status, "note": entry.note}))
        .collect();
    json!({"message": COVERAGE_GAPS_MESSAGE, "tables": tables})
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    /// Table names declared by `CREATE TABLE` in `schema/tables/public/`.
    fn schema_tables() -> BTreeSet<String> {
        let dir =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../schema/tables/public");
        let mut tables = BTreeSet::new();
        for file in std::fs::read_dir(&dir).unwrap() {
            let path = file.unwrap().path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("sql") {
                continue;
            }
            let sql = std::fs::read_to_string(&path).unwrap();
            for line in sql.lines() {
                let Some(rest) = line.trim_start().strip_prefix("CREATE TABLE ") else {
                    continue;
                };
                let rest = rest.trim_start_matches("IF NOT EXISTS ");
                let name = rest
                    .split(|c: char| c.is_whitespace() || c == '(')
                    .next()
                    .unwrap();
                let name = name.trim_start_matches("public.").trim_matches('"');
                assert!(
                    tables.insert(name.to_owned()),
                    "table {name} is declared twice in schema/tables/public"
                );
            }
        }
        assert!(!tables.is_empty(), "no tables found in {}", dir.display());
        tables
    }

    fn registry_tables() -> BTreeSet<String> {
        let mut tables = BTreeSet::new();
        for entry in TABLE_POLICIES {
            assert!(
                tables.insert(entry.table.to_owned()),
                "table {} has more than one entry in user_deletion/table_registry.rs",
                entry.table
            );
        }
        tables
    }

    #[test]
    fn every_schema_table_has_one_entry() {
        let schema = schema_tables();
        let registry = registry_tables();
        let missing: Vec<_> = schema.difference(&registry).collect();
        assert!(
            missing.is_empty(),
            "tables {missing:?} have no user-deletion entry; add each to TABLE_POLICIES in \
             user_deletion/table_registry.rs with a status and note"
        );
        let stale: Vec<_> = registry.difference(&schema).collect();
        assert!(
            stale.is_empty(),
            "TABLE_POLICIES lists {stale:?}, which are not in schema/tables/public; remove them"
        );
    }

    #[test]
    fn entries_follow_the_status_rules() {
        for entry in TABLE_POLICIES {
            let name = entry.table;
            assert!(!entry.note.trim().is_empty(), "{name} needs a note");
            match entry.status {
                Status::Handled | Status::Partial => assert!(
                    !entry.stages.is_empty(),
                    "{name} is {:?} but lists no stage",
                    entry.status
                ),
                Status::Pending | Status::Keep | Status::NotUserData => assert!(
                    entry.stages.is_empty(),
                    "{name} is {:?} and must not list stages",
                    entry.status
                ),
            }
            let unique: BTreeSet<_> = entry.stages.iter().map(|s| *s as u8).collect();
            assert_eq!(unique.len(), entry.stages.len(), "{name} repeats a stage");
        }
        let names: Vec<_> = TABLE_POLICIES.iter().map(|entry| entry.table).collect();
        let mut sorted = names.clone();
        sorted.sort_unstable();
        assert_eq!(names, sorted, "keep TABLE_POLICIES sorted by table name");
    }

    /// The tables each stage's own code says it cleans.
    fn declared(stage: Stage) -> BTreeSet<&'static str> {
        let tables: Vec<&'static str> = match stage {
            Stage::PurgeMedia => super::super::media::CLEANED_TABLES.to_vec(),
            Stage::PurgeContent => super::super::content_batches::cleaned_tables(),
            Stage::PurgeAccount => super::super::account_batches::cleaned_tables(),
            Stage::PurgeProfile => super::super::profile_batches::cleaned_tables(),
            Stage::GlobalCommand => super::super::account_batches::global_cleaned_tables(),
        };
        tables.into_iter().collect()
    }

    #[test]
    fn stage_declarations_match_the_registry() {
        for stage in [
            Stage::PurgeMedia,
            Stage::PurgeContent,
            Stage::PurgeAccount,
            Stage::PurgeProfile,
            Stage::GlobalCommand,
        ] {
            let declared = declared(stage);
            let registered: BTreeSet<&str> = TABLE_POLICIES
                .iter()
                .filter(|entry| entry.stages.contains(&stage))
                .map(|entry| entry.table)
                .collect();
            let unregistered: Vec<_> = declared.difference(&registered).collect();
            assert!(
                unregistered.is_empty(),
                "{stage:?} cleans {unregistered:?}, but TABLE_POLICIES does not list {stage:?} \
                 for them; add the stage to each entry"
            );
            let undeclared: Vec<_> = registered.difference(&declared).collect();
            assert!(
                undeclared.is_empty(),
                "TABLE_POLICIES says {stage:?} cleans {undeclared:?}, but {stage:?} does not \
                 declare them; add them to the stage's table list or fix the entry"
            );
        }
    }

    #[test]
    fn coverage_gaps_lists_partial_and_pending_tables() {
        let gaps = coverage_gaps();
        let tables: Vec<&str> = gaps["tables"]
            .as_array()
            .unwrap()
            .iter()
            .map(|gap| gap["table"].as_str().unwrap())
            .collect();
        assert!(tables.contains(&"events"));
        assert!(tables.contains(&"channels"));
        assert!(!tables.contains(&"api_tokens"));
        assert!(!tables.contains(&"audit_log"));
        assert_eq!(gaps["message"], COVERAGE_GAPS_MESSAGE);
    }
}
