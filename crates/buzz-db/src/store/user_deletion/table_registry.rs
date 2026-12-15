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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// `purge_media`: the user's uploader records and unshared stored files.
    PurgeMedia,
    /// `purge_content`: authored events, reactions, workflows and their side rows.
    PurgeContent,
    /// `purge_account`: community account records and personal settings.
    PurgeAccount,
    /// `purge_profile`: profile events, profile heads, archives and user rows.
    PurgeProfile,
    /// `purge_global`: deployment-wide account rows. The standalone
    /// `account-batches --global` command runs the same operations.
    PurgeGlobal,
}

/// One table's user-deletion policy.
#[derive(Debug)]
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

use Stage::{PurgeAccount, PurgeContent, PurgeGlobal, PurgeMedia, PurgeProfile};
use Status::{Handled, Keep, NotUserData, Partial, Pending};

/// Every relay table and what user deletion does with it, sorted by table name.
#[rustfmt::skip]
pub const TABLE_POLICIES: &[TableEntry] = &[
    t("_operator_global_tables", NotUserData, &[],
        "Migration-lint registry of operator-global table names and scoping reasons."),
    t("agent_grant_admissions", Handled, &[PurgeAccount],
        "Delete identity-provider receipts for the user's agent role grants; content \
         cleanup has already deleted the grant events (kind 30181) they belong to."),
    t("api_tokens", Handled, &[PurgeAccount],
        "Delete tokens the user owns; clear revoked_by on other people's tokens."),
    t("archived_identities", Handled, &[PurgeAccount, PurgeProfile],
        "Account clears replaced_by; profile removes the user's archive rows."),
    t("artifact_heads", Pending, &[],
        "Pending a product decision. Artifact events (kind 45010) are not deleted, so their \
         heads stay. Either artifacts are shared work and stay, or they are the user's own \
         and their events and heads are deleted together."),
    t("artifact_revisions", Pending, &[],
        "Pending the artifact_heads decision; rows are keyed by artifact event ID."),
    t("audit_log", Keep, &[],
        "Hash-chained audit history. Media reads it to find the user's uploads."),
    t("backfill_audit", Keep, &[],
        "Operator audit of data backfills."),
    t("backfills", NotUserData, &[],
        "Backfill job state."),
    t("channel_heads", Handled, &[PurgeContent],
        "Content clears latest-message previews that point at deleted messages."),
    t("channel_import_event_map", NotUserData, &[],
        "Source-message to event-ID mapping for channel import deduplication and cross-batch thread resolution; contains no user identity columns."),
    t("channel_import_jobs", Keep, &[],
        "Channel import session history survives the requester, matching channels; requester_pubkey records who initiated the import."),
    t("channel_members", Handled, &[PurgeAccount],
        "Delete the user's memberships; clear invited_by and removed_by on others."),
    t("channels", Keep, &[],
        "Channels are shared and survive the user. created_by, topic_set_by and \
         purpose_set_by keep the user's key as attribution on that surviving channel."),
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
        "Each stage deletes the mention rows of the events it deletes. Account also deletes \
         the user's mention inbox: mentions of them in anyone's events, with their read \
         state. Mentions of other people on kept events stay with those events."),
    t("events", Partial, &[PurgeContent, PurgeAccount, PurgeProfile],
        "Each stage deletes the kinds event_kinds assigns it; kinds in NOT_DELETED stay."),
    t("git_grants", Keep, &[],
        "Rows copy repository grant events (kind 9062), which are kept with repository \
         governance (kinds 9060-9062). Deleting rows here alone would leave them out of \
         step with the events they copy."),
    t("git_repo_names", Keep, &[],
        "Repositories survive the user because other people use them; their names stay \
         registered to the owner's key."),
    t("join_policy_acceptances", Handled, &[PurgeAccount],
        "Delete the user's policy acceptances."),
    t("media_backfill_requests", NotUserData, &[],
        "Media backfill job state."),
    t("media_publications", NotUserData, &[],
        "Marks a file hash as published in a community; it has no user column."),
    t("media_uploaders", Handled, &[PurgeMedia],
        "Delete the user's uploader rows once shared or stored files are handled."),
    t("membership_authority_lists", Keep, &[],
        "A membership authority's accepted member lists (NIP-MA), kept for decision checks. \
         Their members arrays hold users' keys and are kept on purpose: the lists are \
         authority-signed, like its kind:39002, so a deleted key stays on them until the \
         authority republishes. Pruned as requests settle."),
    t("membership_authority_request_events", Pending, &[],
        "No membership request is stored yet; purge_content deletes a request's id with its event once requests are stored."),
    t("membership_authority_requests", Pending, &[],
        "No membership request is stored yet; purge_content deletes the user's requests \
         once requests are stored."),
    t("moderation_actions", Keep, &[],
        "Moderation and enforcement history."),
    t("moderation_reports", Keep, &[],
        "Moderation history (kind 1984 reports are stored here)."),
    t("nip_fi_command_replays", Keep, &[],
        "Replay protection for identity commands."),
    t("nip_fi_disconnects", Keep, &[],
        "Identity-provider enforcement state with its own retention sweep; deleting it \
         early could readmit an identity the provider disconnected."),
    t("nip_fi_profile_heads", Handled, &[PurgeProfile],
        "Delete the user's profile heads."),
    t("nip_fi_virtual_grants", Keep, &[],
        "Community-managed trust is independent of membership and ends on removal or community deletion."),
    t("nip_fi_virtual_replays", Keep, &[],
        "Allowlist command IDs prevent replay until expiry, independent of the signing account."),
    t("operator_listener_outbox", Handled, &[PurgeContent, PurgeAccount, PurgeProfile],
        "Each stage deletes queued listener deliveries for the events it deletes."),
    t("operator_listener_pubkeys", Handled, &[PurgeGlobal],
        "Delete registrations naming the user as listener or target."),
    t("outbox", Keep, &[],
        "Short-lived job queue: rows are deleted when done or swept after they finish. \
         Until then, moderation deliveries name the moderator and target."),
    t("parameterized_event_watermarks", Keep, &[],
        "Replay protection and deletion evidence."),
    t("personal_read_accounts", Handled, &[PurgeAccount],
        "Delete the user's read-state account row."),
    t("personal_read_frontiers", Handled, &[PurgeAccount],
        "Delete the user's read-state frontiers."),
    t("product_feedback", Handled, &[PurgeAccount, PurgeGlobal],
        "Account deletes the user's feedback in each community; global deletes the rest, \
         including feedback with no community."),
    t("pubkey_allowlist", Handled, &[PurgeAccount],
        "Delete the user's allowlist row; clear added_by on others."),
    t("push_gateway_challenges", NotUserData, &[],
        "Short-lived device attestation challenges."),
    t("push_gateway_delegations", Pending, &[],
        "Pending a device-ownership design: delegations are keyed by installation and \
         relay, not by user."),
    t("push_gateway_delivery_auth_replays", NotUserData, &[],
        "Push delivery replay protection."),
    t("push_gateway_delivery_request_replays", NotUserData, &[],
        "Push delivery replay protection."),
    t("push_gateway_endpoint_quotas", NotUserData, &[],
        "Push endpoint rate quotas."),
    t("push_gateway_installations", Pending, &[],
        "Pending a device-ownership design: no column links an installation to a user, \
         and one device can serve several accounts."),
    t("push_leases", Handled, &[PurgeContent],
        "Delete push leases the user authored."),
    t("push_match_queue", Handled, &[PurgeContent, PurgeAccount, PurgeProfile],
        "Each stage deletes queued push matches for the events it deletes."),
    t("push_wake_outbox", Handled, &[PurgeContent, PurgeAccount, PurgeProfile],
        "Each stage deletes queued push wakes for the events it deletes."),
    t("rate_limit_violations", Keep, &[],
        "Enforcement history, kept with bans, reports and moderation actions under the \
         account retention policy (docs/operator-user-account-retention.md)."),
    t("reactions", Handled, &[PurgeContent, PurgeProfile],
        "Content deletes the user's reactions; profile deletes reactions on profile events."),
    t("relay_admin_actions", Keep, &[],
        "Moderation and enforcement history."),
    t("relay_admin_outbox", Keep, &[],
        "Legacy moderation delivery queue, no longer written and dropped with the table. \
         Payloads name the moderator and target, as the kept relay_admin_actions do."),
    t("relay_invites", Handled, &[PurgeAccount],
        "Delete invites the user created."),
    t("relay_members", Handled, &[PurgeAccount],
        "Delete the user's community membership; clear added_by on others."),
    t("relay_operator_audit", Keep, &[],
        "Operator role audit history."),
    t("relay_operators", Handled, &[PurgeGlobal],
        "Global removes the user's database operator or moderator role, audited with the \
         relay key. Roles from relay configuration must be removed there first."),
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
    t("user_mentions", Handled, &[PurgeAccount],
        "Account deletes the user's own rows of the per-user mentions index; other users' \
         rows for deleted events are queued for cleanup with their event_mentions rows."),
    t("user_mentions_activation", NotUserData, &[],
        "Single row recording when the per-user mentions index was activated."),
    t("users", Handled, &[PurgeProfile],
        "Profile deletes the user and their owned agents' rows last."),
    t("workflow_approvals", Handled, &[PurgeContent],
        "Content erases notes the user wrote as an approver, in anyone's runs; \
         approver_pubkey stays."),
    t("workflow_runs", Handled, &[PurgeContent],
        "Content erases recorded personal trigger inputs."),
    t("workflows", Handled, &[PurgeContent],
        "Content deletes the user's unused workflows; profile blocks on the rest."),
];

/// Operator warning printed with [`coverage_gaps`].
pub const COVERAGE_GAPS_MESSAGE: &str = "Automated cleanup has known gaps in these tables. \
     We haven't checked whether this user has data there.";

/// Note on global tables a saved plan without `purge_global` leaves behind.
pub const GLOBAL_NOT_IN_PLAN_NOTE: &str = "This saved plan does not include global cleanup. \
     Run `buzz-admin user-deletions account-batches --global` for this user.";

/// Tables whose coverage is partial or pending, for the operator warning on a
/// plan that includes `purge_global`.
///
/// This lists known gaps in automated cleanup. It does not check whether the
/// user being deleted has rows in those tables.
pub fn coverage_gaps() -> Value {
    coverage_gaps_for(true)
}

/// The operator warning for a plan. A saved plan without `purge_global`
/// (`global_cleanup` false) also lists the deployment-wide tables it skips.
pub fn coverage_gaps_for(global_cleanup: bool) -> Value {
    let mut tables: Vec<Value> = TABLE_POLICIES
        .iter()
        .filter(|entry| matches!(entry.status, Status::Partial | Status::Pending))
        .map(|entry| json!({"table": entry.table, "status": entry.status, "note": entry.note}))
        .collect();
    if !global_cleanup {
        tables.extend(
            TABLE_POLICIES
                .iter()
                .filter(|entry| entry.stages.contains(&Stage::PurgeGlobal))
                .filter(|entry| !matches!(entry.status, Status::Partial | Status::Pending))
                .map(|entry| {
                    json!({"table": entry.table, "status": "not_in_plan", "note": GLOBAL_NOT_IN_PLAN_NOTE})
                }),
        );
    }
    json!({"message": COVERAGE_GAPS_MESSAGE, "tables": tables})
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    /// Table names in a `schema/tables/public` directory. The migration lint
    /// requires each `<table>.sql` there to create exactly that table, so the
    /// file names are the table names however the SQL is spelled.
    fn schema_tables_in(dir: &std::path::Path) -> BTreeSet<String> {
        let mut tables = BTreeSet::new();
        for file in std::fs::read_dir(dir).unwrap() {
            let path = file.unwrap().path();
            if path.extension().and_then(|ext| ext.to_str()) == Some("sql") {
                let name = path.file_stem().and_then(|stem| stem.to_str()).unwrap();
                tables.insert(name.to_owned());
            }
        }
        assert!(!tables.is_empty(), "no tables found in {}", dir.display());
        tables
    }

    fn schema_tables() -> BTreeSet<String> {
        schema_tables_in(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../schema/tables/public"),
        )
    }

    /// Schema tables with no `TABLE_POLICIES` entry.
    fn missing_entries(schema: &BTreeSet<String>) -> Vec<String> {
        schema.difference(&registry_tables()).cloned().collect()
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
        let missing = missing_entries(&schema);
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

    /// A new table file is caught however its `CREATE TABLE` is laid out.
    #[test]
    fn a_table_without_an_entry_is_missing_whatever_its_sql_layout() {
        for (case, sql) in [
            ("one_line", "CREATE TABLE saved_prompts (id bigint);\n"),
            ("line_break", "CREATE\nTABLE saved_prompts (id bigint);\n"),
        ] {
            let dir = std::env::temp_dir()
                .join(format!("buzz-table-registry-{}-{case}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("api_tokens.sql"),
                "CREATE TABLE api_tokens (id bigint);\n",
            )
            .unwrap();
            std::fs::write(dir.join("saved_prompts.sql"), sql).unwrap();
            let missing = missing_entries(&schema_tables_in(&dir));
            std::fs::remove_dir_all(&dir).unwrap();
            assert_eq!(missing, ["saved_prompts"], "{case}");
        }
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
            Stage::PurgeGlobal => super::super::account_batches::global_cleaned_tables(),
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
            Stage::PurgeGlobal,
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
        assert!(tables.contains(&"artifact_heads"));
        assert!(!tables.contains(&"channels"));
        assert!(!tables.contains(&"api_tokens"));
        assert!(!tables.contains(&"audit_log"));
        assert!(!tables.contains(&"relay_operators"));
        assert_eq!(gaps["message"], COVERAGE_GAPS_MESSAGE);
    }

    #[test]
    fn plans_without_global_cleanup_warn_about_global_tables() {
        let gaps = coverage_gaps_for(false);
        let skipped: Vec<&str> = gaps["tables"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|gap| gap["status"] == "not_in_plan")
            .map(|gap| gap["table"].as_str().unwrap())
            .collect();
        assert_eq!(
            skipped,
            [
                "operator_listener_pubkeys",
                "product_feedback",
                "relay_operators"
            ]
        );
    }
}
