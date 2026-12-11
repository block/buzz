//! Command executor — transactional event processing for command kinds.
//!
//! Command kinds (41010–41012, 30620, 46020, 46030–46031) are processed
//! transactionally: validate → begin tx → insert event → execute mutations → commit.
//!
//! SECURITY: This module is only reachable AFTER the ingest pipeline has verified:
//! 1. Event signature (verify_event)
//! 2. Timestamp freshness (±15 min)
//! 3. Pubkey/auth identity match
//! 4. Per-kind scope authorization

use std::collections::HashMap;
use std::sync::Arc;

use chrono::Utc;
use nostr::Event;
use sha2::{Digest, Sha256};
use tracing::warn;
use uuid::Uuid;

use buzz_core::kind::*;
use buzz_core::tenant::{CommunityId, TenantContext};
use buzz_datastore_tracing::datastore_span;
use buzz_db::dm::{DmGrowMode, DmGrowth, MAX_DM_PEOPLE};
use buzz_db::workflow::{ApprovalStatus, RunStatus};
use buzz_db::{DbError, Scope};
use buzz_workflow::executor::TriggerContext;

use crate::state::AppState;
use crate::webhook_secret;

use super::discovery_repair::republish_missing_discovery;
use super::ingest::{extract_channel_id, IngestAuth, IngestError, IngestResult};
use super::side_effects::{
    emit_group_discovery_events, emit_membership_notification, emit_system_message,
    publish_dm_visibility_snapshot,
};

/// Route a command-kind event to the appropriate handler.
pub async fn handle_command(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    event: Event,
    auth: IngestAuth,
) -> Result<IngestResult, IngestError> {
    // Create the authenticated user's row on first use, as the REST handlers
    // did via extract_auth_context. Writers that reference this user (a
    // workflow's owner, for example) check the row in their own transaction
    // and fail with NotFound if it is missing, so a failure here is only
    // logged.
    let pubkey_bytes = auth.pubkey().to_bytes().to_vec();
    match state
        .db
        .ensure_user(Scope::Home(tenant.community()), &pubkey_bytes)
        .await
    {
        Ok(true) => {
            metrics::counter!(
                "buzz_users_created_total",
                "community" => tenant.host().to_owned()
            )
            .increment(1);
        }
        Ok(false) => {}
        Err(e) => {
            tracing::warn!("command_executor: ensure_user failed: {e}");
        }
    }

    let kind = event.kind.as_u16() as u32;
    match kind {
        KIND_DM_OPEN => handle_dm_open(tenant, state, &event, &auth).await,
        KIND_DM_ADD_MEMBER => handle_dm_add_member(tenant, state, &event, &auth).await,
        KIND_DM_HIDE => handle_dm_hide(tenant, state, &event, &auth).await,
        KIND_WORKFLOW_DEF => handle_workflow_def(tenant, state, &event, &auth).await,
        KIND_WORKFLOW_TRIGGER => handle_workflow_trigger(tenant, state, &event, &auth).await,
        KIND_APPROVAL_GRANT => handle_approval_grant(tenant, state, &event, &auth).await,
        KIND_APPROVAL_DENY => handle_approval_deny(tenant, state, &event, &auth).await,
        _ => Err(IngestError::Rejected(format!(
            "unknown command kind: {kind}"
        ))),
    }
}

/// Result of persisting a command event: either a duplicate (already processed)
/// or an open transaction that the handler must commit after executing mutations.
enum PersistResult {
    /// Event was already processed — return idempotent success.
    Duplicate,
    /// Event inserted — transaction is open, handler must commit after mutations.
    Inserted(Box<buzz_db::CommunityTx>),
}

/// Persist a command event inside a transaction. Returns the OPEN transaction
/// as an idempotency guard — if the event was already stored, `Duplicate` is
/// returned and the handler skips execution.
///
/// If the event is a duplicate (ON CONFLICT DO NOTHING), the transaction is
/// rolled back and `PersistResult::Duplicate` is returned — no mutations needed.
///
/// NOTE: Domain mutations (open_dm, upsert_workflow, etc.) execute on the
/// connection pool, NOT inside this transaction. The pattern is idempotent but
/// not strictly atomic: if a mutation succeeds but commit fails, the mutation
/// persists without the event record. On retry, the event INSERT succeeds
/// (no conflict), and the mutation re-executes — which is safe for idempotent
/// operations (open_dm, hide_dm, update_approval, upsert_workflow).
async fn persist_command_event(
    db: &buzz_db::Db,
    tenant: &TenantContext,
    event: &Event,
    channel: CommandChannel,
) -> Result<PersistResult, IngestError> {
    persist_command_event_traced(db, tenant, event, channel)
        .await
        .map_err(|error| error.response)
}

/// Where a command event is stored.
#[derive(Clone, Copy, Debug)]
enum CommandChannel {
    /// The channel in the event's `h` tag, or the community home without
    /// one. Only for commands that check that channel before persisting.
    FromHTag,
    /// This channel, whatever the event's `h` tag says.
    Channel(Uuid),
    /// The community home, whatever the event's `h` tag says. For commands
    /// that act on no channel: an `h` tag must not file them under one,
    /// where `#h` readers of that channel would see them.
    Home,
}

/// A command write's failure: the error the client gets, and the database
/// error behind it when one failed after checkout.
///
/// The response flattens a database error into `IngestError::Internal`
/// text, so without the cause the `persist_command_event` span could record
/// only `ingest_internal`, losing the class and SQLSTATE of a statement
/// timeout or constraint violation in the insert or replacement. A failure
/// to begin the transaction carries no cause here:
/// `begin_event_write_transaction` records it on its own span.
#[derive(Debug)]
struct PersistError {
    response: IngestError,
    cause: Option<buzz_db::DbError>,
}

impl PersistError {
    fn internal(context: &str, cause: buzz_db::DbError) -> Self {
        Self {
            response: IngestError::Internal(format!("error: {context}: {}", cause.kind())),
            cause: Some(cause),
        }
    }
}

impl From<IngestError> for PersistError {
    fn from(response: IngestError) -> Self {
        Self {
            response,
            cause: None,
        }
    }
}

impl buzz_db::error::DatastoreSpanError for PersistError {
    fn span_error_type(&self) -> &'static str {
        match &self.cause {
            Some(cause) => cause.span_error_type(),
            None => self.response.span_error_type(),
        }
    }

    fn span_db_error(&self) -> Option<&buzz_db::DbError> {
        self.cause.as_ref()
    }
}

#[datastore_span(name = "persist_command_event", system = "postgresql")]
async fn persist_command_event_traced(
    db: &buzz_db::Db,
    tenant: &TenantContext,
    event: &Event,
    channel: CommandChannel,
) -> Result<PersistResult, PersistError> {
    use buzz_db::replaceable::{ParameterizedReplacePrecondition, ParameterizedReplaceStatus};

    let channel_id = match channel {
        CommandChannel::FromHTag => extract_channel_id(event),
        CommandChannel::Channel(channel_id) => Some(channel_id),
        CommandChannel::Home => None,
    };
    let mut tx = db
        .begin_event_write_transaction(buzz_db::WriteScope::channel_or_home(
            tenant.community(),
            channel_id,
        ))
        .await
        .map_err(|error| match error {
            buzz_db::DbError::AccessDenied(_) => {
                IngestError::Rejected(format!("restricted: community writes are fenced: {error}"))
            }
            error => IngestError::Internal(format!("error: begin transaction: {error}")),
        })?;

    let d_tag = buzz_db::event::extract_d_tag(event);
    if let Some(d_tag) = d_tag.as_deref() {
        if d_tag.len() > buzz_db::event::D_TAG_MAX_LEN {
            return Err(IngestError::Rejected(format!(
                "invalid: d tag too long ({} bytes, max {})",
                d_tag.len(),
                buzz_db::event::D_TAG_MAX_LEN,
            ))
            .into());
        }

        let kind = event.kind.as_u16() as i32;
        let (expected_revision, revision_error) = match parse_expected_workflow_revision(
            kind,
            extract_tag(event, "expected-revision").as_deref(),
        ) {
            Ok(expected_revision) => (expected_revision, None),
            Err(error) => (None, Some(error)),
        };
        let precondition = if revision_error.is_some() {
            ParameterizedReplacePrecondition::ExactReplayOnly
        } else if let Some(expected_revision) = expected_revision.as_deref() {
            ParameterizedReplacePrecondition::ExpectedRevision(expected_revision)
        } else {
            ParameterizedReplacePrecondition::Unconditional
        };
        let result = db
            .replace_parameterized_event_in_transaction(
                Scope::channel_or_home(tx.community(), channel_id),
                &mut tx,
                event,
                d_tag,
                precondition,
            )
            .await
            .map_err(|e| PersistError::internal("replace parameterized event", e))?;

        let outcome = match result.status {
            ParameterizedReplaceStatus::Inserted => Ok(PersistResult::Inserted(Box::new(tx))),
            ParameterizedReplaceStatus::Duplicate => Ok(PersistResult::Duplicate),
            ParameterizedReplaceStatus::Superseded
                if kind == KIND_WORKFLOW_DEF as i32 && expected_revision.is_some() =>
            {
                Err(IngestError::Rejected(
                    "conflict: workflow update was superseded; refresh and try again".into(),
                ))
            }
            ParameterizedReplaceStatus::Superseded => Ok(PersistResult::Duplicate),
            ParameterizedReplaceStatus::RevisionMissing => Err(IngestError::Rejected(
                "conflict: workflow revision does not exist".into(),
            )),
            ParameterizedReplaceStatus::RevisionMismatch => Err(IngestError::Rejected(
                "conflict: workflow changed since it was loaded".into(),
            )),
            ParameterizedReplaceStatus::ReplayOnlyMiss => match revision_error {
                Some(error) => Err(error),
                None => Err(IngestError::Internal(
                    "error: replay-only replacement lacked a revision error".into(),
                )),
            },
        };
        return outcome.map_err(PersistError::from);
    }

    let (_, was_inserted) = buzz_db::event::insert_event_in_transaction(&mut tx, event, channel_id)
        .await
        .map_err(|e| PersistError::internal("insert event", e))?;
    if was_inserted {
        Ok(PersistResult::Inserted(Box::new(tx)))
    } else {
        Ok(PersistResult::Duplicate)
    }
}

fn parse_expected_workflow_revision(
    kind: i32,
    expected_revision: Option<&str>,
) -> Result<Option<Vec<u8>>, IngestError> {
    if kind != KIND_WORKFLOW_DEF as i32 {
        return Ok(None);
    }

    expected_revision
        .map(|expected| {
            let id = hex::decode(expected).map_err(|_| {
                IngestError::Rejected("invalid: bad expected workflow revision".into())
            })?;
            if id.len() != 32 {
                return Err(IngestError::Rejected(
                    "invalid: bad expected workflow revision".into(),
                ));
            }
            Ok(id)
        })
        .transpose()
}

/// Extract all `p` tag values (hex pubkeys) from an event.
fn extract_p_tags(event: &Event) -> Vec<String> {
    event
        .tags
        .iter()
        .filter_map(|t| {
            if t.kind().to_string() == "p" {
                t.content().map(|s| s.to_string())
            } else {
                None
            }
        })
        .collect()
}

/// Extract the first `h` tag value (channel UUID) from an event.
fn extract_h_tag(event: &Event) -> Option<String> {
    event.tags.iter().find_map(|t| {
        if t.kind().to_string() == "h" {
            t.content().map(|s| s.to_string())
        } else {
            None
        }
    })
}

/// Extract the first `d` tag value from an event.
fn extract_d_tag(event: &Event) -> Option<String> {
    event.tags.iter().find_map(|t| {
        if t.kind().to_string() == "d" {
            t.content().map(|s| s.to_string())
        } else {
            None
        }
    })
}

/// Extract the first `e` tag value from an event.
fn extract_e_tag(event: &Event) -> Option<String> {
    event.tags.iter().find_map(|t| {
        if t.kind().to_string() == "e" {
            t.content().map(|s| s.to_string())
        } else {
            None
        }
    })
}

/// Extract a tag value by name.
fn extract_tag(event: &Event, tag_name: &str) -> Option<String> {
    event.tags.iter().find_map(|t| {
        if t.kind().to_string() == tag_name {
            t.content().map(|s| s.to_string())
        } else {
            None
        }
    })
}

/// Decode a hex pubkey string to 32 bytes.
fn decode_pubkey(hex_str: &str) -> Result<Vec<u8>, IngestError> {
    let bytes = hex::decode(hex_str)
        .map_err(|_| IngestError::Rejected(format!("invalid: bad pubkey hex: {hex_str}")))?;
    if bytes.len() != 32 {
        return Err(IngestError::Rejected(format!(
            "invalid: pubkey must be 32 bytes: {hex_str}"
        )));
    }
    Ok(bytes)
}

/// Compute SHA-256 hash of a string, returning raw bytes.
fn compute_definition_hash(json_str: &str) -> Vec<u8> {
    Sha256::digest(json_str.as_bytes()).to_vec()
}

/// Map a DM write's refusal to the client's error.
fn dm_write_error(e: DbError) -> IngestError {
    match e {
        DbError::AccessDenied(m) => IngestError::Rejected(format!("forbidden: {m}")),
        DbError::InvalidData(m) => IngestError::Rejected(format!("invalid: {m}")),
        DbError::ChannelNotFound(_) => IngestError::Rejected("invalid: DM not found".into()),
        e => IngestError::Internal(format!("error: db: {e}")),
    }
}

/// The side effects of members joining an existing DM (post-commit,
/// best-effort): membership caches, a `member_joined` system message each,
/// kind:39000/39002 and kind:44100.
async fn announce_dm_additions(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    channel_id: Uuid,
    actor: &[u8],
    added: &[Vec<u8>],
) {
    if added.is_empty() {
        return;
    }
    for pk in added {
        state.invalidate_membership(tenant, channel_id, pk);
    }
    let actor_hex = hex::encode(actor);
    for pk in added {
        if let Err(e) = emit_system_message(
            tenant,
            state,
            channel_id,
            serde_json::json!({
                "type": "member_joined",
                "actor": actor_hex,
                "target": hex::encode(pk),
            }),
            chrono::Utc::now(),
        )
        .await
        {
            warn!("DM add: system message failed: {e}");
        }
    }
    if let Err(e) = emit_group_discovery_events(tenant, state, channel_id).await {
        warn!(channel = %channel_id, "DM add: discovery emission failed: {e}");
    }
    for pk in added {
        if let Err(e) = emit_membership_notification(
            tenant,
            state,
            channel_id,
            pk,
            actor,
            KIND_MEMBER_ADDED_NOTIFICATION,
        )
        .await
        {
            warn!("DM add: membership notification failed: {e}");
        }
    }
}

/// The side effects of a newly created DM (post-commit, best-effort).
async fn announce_dm_created(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    channel_id: Uuid,
    actor: &[u8],
    participants: &[Vec<u8>],
) {
    metrics::counter!(
        "buzz_channels_created_total",
        "community" => tenant.host().to_owned(),
        "type" => "dm"
    )
    .increment(1);

    for pk in participants {
        state.invalidate_membership(tenant, channel_id, pk);
    }

    let participant_hexes: Vec<String> = participants.iter().map(hex::encode).collect();
    if let Err(e) = emit_system_message(
        tenant,
        state,
        channel_id,
        serde_json::json!({
            "type": "dm_created",
            "actor": hex::encode(actor),
            "participants": participant_hexes,
        }),
        chrono::Utc::now(),
    )
    .await
    {
        warn!("DM open: system message failed: {e}");
    }

    if let Err(e) = emit_group_discovery_events(tenant, state, channel_id).await {
        warn!(channel = %channel_id, "DM open: discovery emission failed: {e}");
    }

    for participant in participants {
        if let Err(e) = emit_membership_notification(
            tenant,
            state,
            channel_id,
            participant,
            actor,
            KIND_MEMBER_ADDED_NOTIFICATION,
        )
        .await
        {
            warn!("DM open: membership notification failed: {e}");
        }
    }
}

/// A DM command's `history` tag.
#[derive(Clone, Copy, PartialEq, Eq)]
enum History {
    /// No tag: DM commands behave as before members could join in place.
    Untagged,
    /// `["history", "include"]`: the caller has agreed to share an existing
    /// DM's history with whoever joins it.
    Include,
    /// `["history", "ask"]` (kind:41011 only): join as with `include` when the
    /// relay needs no choice, and refuse with [`NEEDS_HISTORY_CHOICE`] when
    /// people would join a DM of two or more people.
    Ask,
    /// `["history", "agents"]` (kind:41011 only): agents alone join this DM in
    /// place, with its history; an add that would bring anyone else in, here
    /// or in another DM, is refused with [`ONLY_AGENTS_JOIN`].
    Agents,
}

fn history_tag(event: &Event, ask_allowed: bool) -> Result<History, IngestError> {
    match extract_tag(event, "history").as_deref() {
        None => Ok(History::Untagged),
        Some("include") => Ok(History::Include),
        Some("ask") if ask_allowed => Ok(History::Ask),
        Some("agents") if ask_allowed => Ok(History::Agents),
        Some(other) => Err(IngestError::Rejected(format!(
            "invalid: history must be \"include\", got \"{other}\""
        ))),
    }
}

/// Why an add tagged `["history", "ask"]` was refused: people would join a DM
/// of two or more people, so the caller must choose whether they see its
/// history and send the add again tagged `include`, or untagged. Clients
/// match this exact text.
const NEEDS_HISTORY_CHOICE: &str = "needs-choice: history";

/// Why an add tagged `["history", "agents"]` was refused: someone it names
/// is not an agent, so it could not join this DM in place. Nothing changed.
/// Clients match this exact text.
const ONLY_AGENTS_JOIN: &str = "invalid: only agents join this DM in place";

/// Why the relay's moderation DM cannot take anyone else.
const MODERATION_DM_REFUSAL: &str = "invalid: this DM cannot be changed";

/// Why an agent cannot send the history tag: only people choose to share a
/// DM's history, or which DM their people share.
const ONLY_PEOPLE_SHARE_HISTORY: &str = "forbidden: only people can share a DM's history";

/// The agents among `pubkeys` (users with an owner): each one's
/// `channel_add_policy` and owner.
async fn dm_agents(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    pubkeys: &[Vec<u8>],
) -> Result<HashMap<Vec<u8>, (String, Vec<u8>)>, IngestError> {
    let policies = state
        .db
        .get_agent_channel_policies(Scope::Home(tenant.community()), pubkeys)
        .await
        .map_err(|e| IngestError::Internal(format!("error: agent lookup: {e}")))?;
    Ok(policies
        .into_iter()
        .filter_map(|(pubkey, (policy, owner))| owner.map(|owner| (pubkey, (policy, owner))))
        .collect())
}

/// Whether `actor` may put an agent, given its `channel_add_policy` and
/// owner, in a DM with others, as a kind:9000 add would decide. The DM writes
/// apply it to the agents actually joining, under the DM's lock.
fn agent_add_policy(actor: &[u8]) -> impl Fn(&str, &[u8]) -> Result<(), String> + Sync + '_ {
    move |policy, owner| {
        super::channel_authz::decide_channel_add_policy(policy, Some(owner), actor)
            .map_err(|e| e.to_string())
    }
}

async fn handle_dm_open(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    event: &Event,
    auth: &IngestAuth,
) -> Result<IngestResult, IngestError> {
    let self_bytes = auth.pubkey().to_bytes().to_vec();
    let include_history = history_tag(event, false)? == History::Include;

    // 1. Decode the other participants from `p` tags (deduplicated).
    let mut others: Vec<Vec<u8>> = Vec::new();
    for hex_str in &extract_p_tags(event) {
        let pk = decode_pubkey(hex_str)?;
        if pk != self_bytes && !others.contains(&pk) {
            others.push(pk);
        }
    }
    if others.is_empty() {
        return Err(IngestError::Rejected(
            "invalid: pubkeys must contain at least 1 other participant".into(),
        ));
    }

    // 2. The relay's moderation DM stays two-party. At most 9 people, the
    //    caller included; agents do not count. Only people share a DM's
    //    history.
    let relay_pubkey = state.relay_keypair.public_key().to_bytes();
    if others.len() > 1
        && others
            .iter()
            .any(|pk| pk.as_slice() == relay_pubkey.as_slice())
    {
        return Err(IngestError::Rejected(MODERATION_DM_REFUSAL.into()));
    }
    let mut all_bytes: Vec<Vec<u8>> = vec![self_bytes.clone()];
    all_bytes.extend(others);
    let agents = dm_agents(tenant, state, &all_bytes).await?;
    let people = all_bytes
        .iter()
        .filter(|pk| !agents.contains_key(*pk))
        .count();
    if people > MAX_DM_PEOPLE {
        return Err(IngestError::Rejected(format!(
            "invalid: a DM may hold at most {MAX_DM_PEOPLE} people; agents do not count"
        )));
    }
    if include_history && agents.contains_key(&self_bytes) {
        return Err(IngestError::Rejected(ONLY_PEOPLE_SHARE_HISTORY.into()));
    }

    // Persist the command event (idempotency) — returns open transaction
    let tx = match persist_command_event(&state.db, tenant, event, CommandChannel::Home).await? {
        PersistResult::Duplicate => {
            return Ok(IngestResult {
                event_id: event.id.to_hex(),
                accepted: true,
                message: "duplicate: already processed".into(),
            });
        }
        PersistResult::Inserted(tx) => *tx,
    };

    // 3. Execute. With history, open the DM of these people, bring it up to
    //    date and add any named agents it does not hold yet; without, the DM of
    //    exactly these members or, for people alone, their DM, which agents may
    //    have joined. Each agent that joins needs its policy. Only
    //    agents join a reopened DM: someone who left is not added back.
    let all_refs: Vec<&[u8]> = all_bytes.iter().map(|b| b.as_slice()).collect();
    let policy = agent_add_policy(&self_bytes);
    let (channel, was_created) = state
        .db
        .open_dm(
            Scope::Home(tenant.community()),
            &all_refs,
            &self_bytes,
            include_history,
            &policy,
        )
        .await
        .map_err(dm_write_error)?;
    let added = if was_created || !include_history {
        Vec::new()
    } else {
        let named_agents: Vec<Vec<u8>> = agents.into_keys().collect();
        grow_with_agents(tenant, state, channel.id, &self_bytes, &named_agents).await?
    };

    // Finalize the idempotency record after the separate mutation succeeds.
    tx.commit()
        .await
        .map_err(|e| IngestError::Internal(format!("error: commit transaction: {e}")))?;

    // 4. Side effects (post-commit, best-effort)
    if was_created {
        announce_dm_created(tenant, state, channel.id, &self_bytes, &all_bytes).await;
    } else {
        // Re-open of an existing DM cleared the caller's hidden_at; refresh
        // their NIP-DV snapshot so the DM reappears in the sidebar.
        if let Err(e) = publish_dm_visibility_snapshot(tenant, state, &self_bytes).await {
            warn!("DM re-open: visibility snapshot failed: {e}");
        }
        if added.is_empty() {
            // Additions publish discovery anyway. Otherwise a retry repairs
            // discovery that a failed post-commit emission left missing,
            // which clients need to confirm the DM's members.
            if let Err(e) =
                republish_missing_discovery(tenant, state, channel.id, "dm_reopen").await
            {
                warn!(channel = %channel.id, "DM re-open: discovery repair failed: {e}");
            }
        }
        announce_dm_additions(tenant, state, channel.id, &self_bytes, &added).await;
    }

    // 5. Return response
    Ok(IngestResult {
        event_id: event.id.to_hex(),
        accepted: true,
        message: format!(
            "response:{}",
            serde_json::json!({
                "channel_id": channel.id.to_string(),
                "created": was_created,
            })
        ),
    })
}

/// Bring the existing DM `channel_id` up to date and add `agents` to it in
/// place. Only people joining change which DM it is, so it cannot turn out to
/// be another one.
async fn grow_with_agents(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    channel_id: Uuid,
    actor: &[u8],
    agents: &[Vec<u8>],
) -> Result<Vec<Vec<u8>>, IngestError> {
    let refs: Vec<&[u8]> = agents.iter().map(Vec::as_slice).collect();
    let policy = agent_add_policy(actor);
    match state
        .db
        .grow_dm(
            Scope::Channel(tenant.community(), channel_id),
            actor,
            &refs,
            &policy,
            DmGrowMode::Include,
        )
        .await
        .map_err(dm_write_error)?
    {
        DmGrowth::Grown { added } => Ok(added),
        DmGrowth::Existing(_)
        | DmGrowth::PeopleStartNewDm
        | DmGrowth::NeedsChoice
        | DmGrowth::NotAllAgents => Err(IngestError::Internal(
            "error: adding agents changed the DM's people".into(),
        )),
    }
}

/// kind:41011: add people and agents to a DM.
///
/// With `["history", "include"]`, people and agents join in place, with the
/// DM's history. People move the DM's identity to the grown set of people, or,
/// if a DM of those people already exists, that DM is returned instead and
/// named agents join it there. People added to a DM of at most one person
/// start a new DM of its people and the additions (no history), or land in
/// the DM those people already have, which named agents join. Without the
/// tag, as older clients send, the add finds the DM of exactly this DM's
/// people and the additions (for people alone, their DM, which agents may
/// have joined) or makes one, and adds no one to an existing DM. With
/// `["history", "ask"]`, the relay adds agents alone and people to a DM of at
/// most one person as with `include`, and refuses people joining any other
/// DM with [`NEEDS_HISTORY_CHOICE`], changing nothing. With
/// `["history", "agents"]`, agents alone join this DM in place, and an add
/// naming anyone else is refused with [`ONLY_AGENTS_JOIN`], changing nothing,
/// so the add never lands in another DM. An agent cannot send any of them.
async fn handle_dm_add_member(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    event: &Event,
    auth: &IngestAuth,
) -> Result<IngestResult, IngestError> {
    let self_bytes = auth.pubkey().to_bytes().to_vec();

    // 1. Extract target channel from `h` tag, new member pubkeys from `p` tags
    let channel_id_str = extract_h_tag(event)
        .ok_or_else(|| IngestError::Rejected("invalid: missing h tag (channel_id)".into()))?;
    let channel_id = Uuid::parse_str(&channel_id_str)
        .map_err(|_| IngestError::Rejected("invalid: bad channel_id format".into()))?;

    let p_tags = extract_p_tags(event);
    if p_tags.is_empty() {
        return Err(IngestError::Rejected(
            "invalid: must specify at least 1 new participant in p tags".into(),
        ));
    }
    let history = history_tag(event, true)?;
    let include_history = history != History::Untagged;

    // 2. Validate caller is member of existing DM
    let is_member = state
        .is_member_cached(tenant.community(), channel_id, &self_bytes)
        .await
        .map_err(|e| IngestError::Internal(format!("error: membership check: {e}")))?;
    if !is_member {
        return Err(IngestError::Rejected(
            "forbidden: not a member of this DM".into(),
        ));
    }

    // 3. Validate channel is type "dm"
    let existing_channel = state
        .db
        .get_channel_for_event_write(Scope::Channel(tenant.community(), channel_id))
        .await
        .map_err(|_| IngestError::Rejected("invalid: DM not found".into()))?;
    if existing_channel.channel_type != "dm" {
        return Err(IngestError::Rejected("invalid: channel is not a DM".into()));
    }

    // 4. Read the current members. The relay's moderation DM stays two-party,
    //    and the relay joins no other DM.
    let members: Vec<Vec<u8>> = state
        .db
        .get_members_for_event_write(Scope::Channel(tenant.community(), channel_id))
        .await
        .map_err(|e| IngestError::Internal(format!("error: get members: {e}")))?
        .into_iter()
        .map(|m| m.pubkey)
        .collect();
    let relay_pubkey = state.relay_keypair.public_key().to_bytes();
    if members
        .iter()
        .any(|m| m.as_slice() == relay_pubkey.as_slice())
    {
        return Err(IngestError::Rejected(MODERATION_DM_REFUSAL.into()));
    }

    let mut additions: Vec<Vec<u8>> = Vec::new();
    for hex_str in &p_tags {
        let pk = decode_pubkey(hex_str)?;
        if pk.as_slice() == relay_pubkey.as_slice() {
            return Err(IngestError::Rejected(MODERATION_DM_REFUSAL.into()));
        }
        // Keep members named here: an agent in this DM still joins the DM the
        // add lands in. The write leaves out whoever is already there.
        if !additions.contains(&pk) {
            additions.push(pk);
        }
    }
    let actor_is_agent = !dm_agents(tenant, state, std::slice::from_ref(&self_bytes))
        .await?
        .is_empty();
    if include_history && actor_is_agent {
        return Err(IngestError::Rejected(ONLY_PEOPLE_SHARE_HISTORY.into()));
    }

    // Persist the command event — returns open transaction
    let tx = match persist_command_event(&state.db, tenant, event, CommandChannel::FromHTag).await?
    {
        PersistResult::Duplicate => {
            return Ok(IngestResult {
                event_id: event.id.to_hex(),
                accepted: true,
                message: "duplicate: already processed".into(),
            });
        }
        PersistResult::Inserted(tx) => *tx,
    };

    // 5. Execute. Each write reads the DM's members under its lock and checks
    //    the agents that actually join.
    let addition_refs: Vec<&[u8]> = additions.iter().map(Vec::as_slice).collect();
    let policy = agent_add_policy(&self_bytes);
    let growth = if include_history {
        // Grow this DM in place.
        Some(
            state
                .db
                .grow_dm(
                    Scope::Channel(tenant.community(), channel_id),
                    &self_bytes,
                    &addition_refs,
                    &policy,
                    match history {
                        History::Ask => DmGrowMode::Ask,
                        History::Agents => DmGrowMode::AgentsOnly,
                        _ => DmGrowMode::Include,
                    },
                )
                .await
                .map_err(dm_write_error)?,
        )
    } else {
        None
    };
    let (target, was_created, added, moved_elsewhere, participants) = match growth {
        Some(DmGrowth::NotAllAgents) => {
            return Err(IngestError::Rejected(ONLY_AGENTS_JOIN.into()));
        }
        // Dropping `tx` uncommitted forgets this command, so the add can be
        // sent again with the caller's choice.
        Some(DmGrowth::NeedsChoice) => {
            return Err(IngestError::Rejected(NEEDS_HISTORY_CHOICE.into()));
        }
        Some(DmGrowth::Grown { added }) => (channel_id, false, added, false, Vec::new()),
        // These people already have a DM: the agents join them there.
        Some(DmGrowth::Existing(other)) => {
            let agents: Vec<Vec<u8>> = dm_agents(tenant, state, &additions)
                .await?
                .into_keys()
                .collect();
            let added = grow_with_agents(tenant, state, other, &self_bytes, &agents).await?;
            (other, false, added, true, Vec::new())
        }
        // Start a new DM of its people and the additions (no history); this
        // DM and its agents stay put. A DM of at most one person never gains
        // people, even with the tag. With the tag (sent only by people), if
        // those people already have a DM, the caller lands there, and named
        // agents join it with its history, as agents do. Without it, as older
        // clients send, the add finds or makes a DM of exactly these members
        // and puts no one into a DM they weren't already in.
        Some(DmGrowth::PeopleStartNewDm) | None => {
            let (channel, created, participants) = state
                .db
                .fork_dm(
                    Scope::Channel(tenant.community(), channel_id),
                    &self_bytes,
                    &addition_refs,
                    include_history,
                    &policy,
                )
                .await
                .map_err(dm_write_error)?;
            let added = if created || !include_history {
                Vec::new()
            } else {
                let agents: Vec<Vec<u8>> = dm_agents(tenant, state, &additions)
                    .await?
                    .into_keys()
                    .collect();
                grow_with_agents(tenant, state, channel.id, &self_bytes, &agents).await?
            };
            (channel.id, created, added, !created, participants)
        }
    };

    // Finalize the idempotency record after the separate mutation succeeds.
    tx.commit()
        .await
        .map_err(|e| IngestError::Internal(format!("error: commit transaction: {e}")))?;

    // 6. Side effects (post-commit, best-effort)
    if was_created {
        announce_dm_created(tenant, state, target, &self_bytes, &participants).await;
    } else {
        if moved_elsewhere {
            // The caller lands in an existing DM; make sure they can see it.
            if let Err(e) = state
                .db
                .unhide_dm(Scope::Channel(tenant.community(), target), &self_bytes)
                .await
            {
                warn!("DM add: unhide failed: {e}");
            } else if let Err(e) = publish_dm_visibility_snapshot(tenant, state, &self_bytes).await
            {
                warn!("DM add: visibility snapshot failed: {e}");
            }
        }
        announce_dm_additions(tenant, state, target, &self_bytes, &added).await;
    }

    // 7. Return response
    Ok(IngestResult {
        event_id: event.id.to_hex(),
        accepted: true,
        message: format!(
            "response:{}",
            serde_json::json!({
                "channel_id": target.to_string(),
                "created": was_created,
            })
        ),
    })
}

async fn handle_dm_hide(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    event: &Event,
    auth: &IngestAuth,
) -> Result<IngestResult, IngestError> {
    let self_bytes = auth.pubkey().to_bytes().to_vec();

    // 1. Extract channel from `h` tag
    let channel_id_str = extract_h_tag(event)
        .ok_or_else(|| IngestError::Rejected("invalid: missing h tag (channel_id)".into()))?;
    let channel_id = Uuid::parse_str(&channel_id_str)
        .map_err(|_| IngestError::Rejected("invalid: bad channel_id format".into()))?;

    // 2. Validate caller is member of the DM
    let is_member = state
        .is_member_cached(tenant.community(), channel_id, &self_bytes)
        .await
        .map_err(|e| IngestError::Internal(format!("error: membership check: {e}")))?;
    if !is_member {
        return Err(IngestError::Rejected(
            "forbidden: not a member of this DM".into(),
        ));
    }

    // 3. Validate channel is type "dm"
    let channel = state
        .db
        .get_channel_for_event_write(Scope::Channel(tenant.community(), channel_id))
        .await
        .map_err(|_| IngestError::Rejected("invalid: DM not found".into()))?;
    if channel.channel_type != "dm" {
        return Err(IngestError::Rejected("invalid: channel is not a DM".into()));
    }

    // Persist the command event — returns open transaction
    let tx = match persist_command_event(&state.db, tenant, event, CommandChannel::FromHTag).await?
    {
        PersistResult::Duplicate => {
            return Ok(IngestResult {
                event_id: event.id.to_hex(),
                accepted: true,
                message: "duplicate: already processed".into(),
            });
        }
        PersistResult::Inserted(tx) => *tx,
    };

    // 4. Execute: hide_dm
    state
        .db
        .hide_dm(Scope::Channel(tenant.community(), channel_id), &self_bytes)
        .await
        .map_err(|e| IngestError::Internal(format!("error: db hide_dm: {e}")))?;

    // Finalize the idempotency record after the separate mutation succeeds.
    tx.commit()
        .await
        .map_err(|e| IngestError::Internal(format!("error: commit transaction: {e}")))?;

    // 5. Side effect (post-commit, best-effort): refresh the caller's NIP-DV
    // visibility snapshot so clients can filter this DM out of the sidebar.
    if let Err(e) = publish_dm_visibility_snapshot(tenant, state, &self_bytes).await {
        warn!("DM hide: visibility snapshot failed: {e}");
    }

    // 6. Return response
    Ok(IngestResult {
        event_id: event.id.to_hex(),
        accepted: true,
        message: "{}".into(),
    })
}

/// Caller attributes used to evaluate workflow edit and manual-trigger authorization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WorkflowActorContext {
    /// Caller is the workflow's `owner_pubkey`.
    is_owner: bool,
    /// Caller is the verified human owner of an agent-owned workflow.
    is_owner_agent_owner: bool,
    /// Caller is a verified agent owned by the workflow's owner.
    is_owners_agent: bool,
    /// Caller holds the channel `owner` or `admin` role.
    is_channel_admin: bool,
    /// Caller is an active channel member who can post (`role.can_post()`).
    can_post_in_channel: bool,
}

impl WorkflowActorContext {
    /// Workflow owner, or the verified human owner of an agent-owned workflow.
    fn is_principal_owner(&self) -> bool {
        self.is_owner || self.is_owner_agent_owner
    }

    /// Whether this actor matches the workflow's `editors` policy (independent
    /// of elevated action checks).
    fn matches_editors(&self, editors: buzz_workflow::WorkflowEditors) -> bool {
        match editors {
            buzz_workflow::WorkflowEditors::Owner => self.is_principal_owner(),
            buzz_workflow::WorkflowEditors::OwnerAndAgents => {
                self.is_principal_owner() || self.is_owners_agent
            }
            buzz_workflow::WorkflowEditors::ChannelAdmins => {
                self.is_principal_owner() || self.is_channel_admin
            }
            buzz_workflow::WorkflowEditors::ChannelMembers => {
                self.is_principal_owner() || self.can_post_in_channel
            }
        }
    }
}

/// Pure authorization decision for updating an existing workflow definition.
fn authorize_workflow_edit(
    actor: WorkflowActorContext,
    existing_def: &buzz_workflow::WorkflowDef,
    new_def: &buzz_workflow::WorkflowDef,
    owner_is_channel_admin: bool,
) -> Result<(), &'static str> {
    if !actor.can_post_in_channel || !actor.matches_editors(existing_def.editors) {
        return Err("forbidden: workflow belongs to a different owner or channel");
    }
    if new_def.editors != existing_def.editors && !actor.is_principal_owner() {
        return Err("forbidden: only the workflow owner may change workflow editors");
    }
    if new_def.requires_elevated_authority() {
        if !actor.is_channel_admin {
            return Err(
                "forbidden: workflows with call_webhook or send_dm actions require the channel owner or admin role",
            );
        }
        if !actor.is_owner && !owner_is_channel_admin {
            return Err(
                "forbidden: workflows with call_webhook or send_dm actions require the workflow owner to hold the channel owner or admin role",
            );
        }
    } else if existing_def.requires_elevated_authority()
        && !actor.is_principal_owner()
        && !actor.is_channel_admin
    {
        return Err(
            "forbidden: workflows with call_webhook or send_dm actions require the channel owner or admin role",
        );
    }
    Ok(())
}

/// Pure authorization decision for manually triggering an existing workflow.
///
/// Returns [`WORKFLOW_NOT_FOUND`] whenever the caller is neither the owner nor
/// an authorized channel editor, so unauthorized callers cannot probe workflow
/// UUID existence.
fn authorize_workflow_trigger(
    actor: WorkflowActorContext,
    def: &buzz_workflow::WorkflowDef,
) -> Result<(), &'static str> {
    if actor.is_owner {
        return Ok(());
    }
    if !actor.can_post_in_channel || !actor.matches_editors(def.editors) {
        return Err(WORKFLOW_NOT_FOUND);
    }
    if def.requires_elevated_authority() && !actor.is_channel_admin {
        return Err(
            "forbidden: workflows with call_webhook or send_dm actions require the channel owner or admin role",
        );
    }
    Ok(())
}

async fn load_workflow_actor_context(
    state: &Arc<AppState>,
    community_id: buzz_core::CommunityId,
    owner_pubkey: &[u8],
    actor_pubkey: &[u8],
    caller_role: Option<&str>,
    editors: buzz_workflow::WorkflowEditors,
) -> Result<WorkflowActorContext, IngestError> {
    let is_owner = owner_pubkey == actor_pubkey;
    let is_channel_admin = matches!(caller_role, Some("owner") | Some("admin"));
    let can_post_in_channel = caller_role
        .and_then(|r| r.parse::<buzz_db::channel::MemberRole>().ok())
        .is_some_and(|r| r.can_post());

    let is_owner_agent_owner = if is_owner {
        false
    } else {
        state
            .db
            .is_agent_owner(Scope::Home(community_id), owner_pubkey, actor_pubkey)
            .await
            .map_err(|e| IngestError::Internal(format!("error: agent owner check: {e}")))?
    };
    let is_owners_agent = if is_owner
        || is_owner_agent_owner
        || editors != buzz_workflow::WorkflowEditors::OwnerAndAgents
    {
        false
    } else {
        state
            .db
            .is_agent_owner(Scope::Home(community_id), actor_pubkey, owner_pubkey)
            .await
            .map_err(|e| IngestError::Internal(format!("error: agent owner check: {e}")))?
    };

    Ok(WorkflowActorContext {
        is_owner,
        is_owner_agent_owner,
        is_owners_agent,
        is_channel_admin,
        can_post_in_channel,
    })
}

async fn validate_existing_workflow_edit(
    state: &Arc<AppState>,
    community_id: buzz_core::CommunityId,
    channel_id: Uuid,
    existing: &buzz_db::workflow::WorkflowRecord,
    new_def: &buzz_workflow::WorkflowDef,
    actor_pubkey: &[u8],
    caller_role: Option<&str>,
) -> Result<Vec<u8>, IngestError> {
    if existing.channel_id != Some(channel_id) {
        return Err(IngestError::Rejected(
            "forbidden: workflow belongs to a different owner or channel".into(),
        ));
    }
    let existing_def: buzz_workflow::WorkflowDef =
        serde_json::from_value(existing.definition.clone()).map_err(|e| {
            IngestError::Internal(format!("error: corrupt workflow definition: {e}"))
        })?;
    let actor = load_workflow_actor_context(
        state,
        community_id,
        &existing.owner_pubkey,
        actor_pubkey,
        caller_role,
        existing_def.editors,
    )
    .await?;
    let owner_is_channel_admin = if new_def.requires_elevated_authority() && !actor.is_owner {
        let owner_role = state
            .db
            .get_member_role(
                Scope::Channel(community_id, channel_id),
                &existing.owner_pubkey,
            )
            .await
            .map_err(|e| IngestError::Internal(format!("error: owner role check: {e}")))?;
        matches!(owner_role.as_deref(), Some("owner") | Some("admin"))
    } else {
        actor.is_channel_admin
    };
    authorize_workflow_edit(actor, &existing_def, new_def, owner_is_channel_admin)
        .map_err(|msg| IngestError::Rejected(msg.into()))?;
    Ok(existing.owner_pubkey.clone())
}

async fn handle_workflow_def(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    event: &Event,
    auth: &IngestAuth,
) -> Result<IngestResult, IngestError> {
    let self_bytes = auth.pubkey().to_bytes().to_vec();
    let community_id = tenant.community();

    // 1. Extract channel and the canonical workflow UUID from the NIP-33 d-tag.
    let channel_id_str = extract_h_tag(event)
        .ok_or_else(|| IngestError::Rejected("invalid: missing h tag (channel_id)".into()))?;
    let channel_id = Uuid::parse_str(&channel_id_str)
        .map_err(|_| IngestError::Rejected("invalid: bad channel_id format".into()))?;

    let workflow_id_str = extract_d_tag(event)
        .ok_or_else(|| IngestError::Rejected("invalid: missing d tag (workflow_id)".into()))?;
    let workflow_id = Uuid::parse_str(&workflow_id_str)
        .map_err(|_| IngestError::Rejected("invalid: bad workflow_id format".into()))?;

    // 2. Validate caller has channel access (minimum: is a member)
    let is_member = state
        .is_member_cached(community_id, channel_id, &self_bytes)
        .await
        .map_err(|e| IngestError::Internal(format!("error: membership check: {e}")))?;
    if !is_member {
        return Err(IngestError::Rejected(
            "forbidden: not a member of this channel".into(),
        ));
    }
    // A workflow acts as its owner in this channel, so saving one is a write:
    // a guest may not. Every run-creation door rechecks the same rule
    // (`check_owner_authority`), so a later demotion also stops the runs.
    let caller_role = state
        .db
        .get_member_role(Scope::Channel(community_id, channel_id), &self_bytes)
        .await
        .map_err(|e| IngestError::Internal(format!("error: role check: {e}")))?;
    let may_write = caller_role
        .as_deref()
        .and_then(|r| r.parse::<buzz_db::channel::MemberRole>().ok())
        .is_some_and(|r| r.can_post());
    if !may_write {
        return Err(IngestError::Rejected(
            "restricted: only members can post in this channel".into(),
        ));
    }

    // 3. Parse YAML from event.content
    let (def, definition_json_str) = buzz_workflow::WorkflowEngine::parse_yaml(&event.content)
        .map_err(|e| IngestError::Rejected(format!("invalid: workflow YAML parse error: {e}")))?;
    let workflow_name = extract_tag(event, "name").unwrap_or_else(|| def.name.clone());

    // SEC-006: definitions with exfiltration-capable actions (call_webhook or send_dm)
    // require elevated channel authority to save — plain membership is not
    // enough, because the workflow will forward channel content outward with
    // the owner's standing authority. Fail-closed on lookup errors.
    if def.requires_elevated_authority()
        && !matches!(caller_role.as_deref(), Some("owner") | Some("admin"))
    {
        return Err(IngestError::Rejected(
            "forbidden: workflows with call_webhook or send_dm actions require the channel owner or admin role"
                .into(),
        ));
    }

    // Pre-lock authorization fast path: reject unauthorized edits before
    // opening a write transaction or modifying the events table.
    match state
        .db
        .get_workflow(Scope::Community(community_id), workflow_id)
        .await
    {
        Ok(workflow) => {
            validate_existing_workflow_edit(
                state,
                community_id,
                channel_id,
                &workflow,
                &def,
                &self_bytes,
                caller_role.as_deref(),
            )
            .await?;
        }
        Err(DbError::NotFound(_)) => {}
        Err(e) => {
            return Err(IngestError::Internal(format!(
                "error: db get_workflow: {e}"
            )));
        }
    }

    // Persist the command event — acquires the workflow-scoped advisory lock
    // on `tx` across all authors for this `d` UUID.
    let tx = match persist_command_event(&state.db, tenant, event, CommandChannel::FromHTag).await?
    {
        PersistResult::Duplicate => {
            return Ok(IngestResult {
                event_id: event.id.to_hex(),
                accepted: true,
                message: "duplicate: already processed".into(),
            });
        }
        PersistResult::Inserted(tx) => *tx,
    };

    // Re-read and re-authorize under the advisory lock held by `tx` so a
    // concurrent `editors` narrowing or creation race cannot bypass checks
    // (dropping `tx` on error rolls back the event replacement cleanly).
    let existing_workflow = match state
        .db
        .get_workflow(Scope::Community(community_id), workflow_id)
        .await
    {
        Ok(workflow) => Some(workflow),
        Err(DbError::NotFound(_)) => None,
        Err(e) => {
            return Err(IngestError::Internal(format!(
                "error: db get_workflow: {e}"
            )));
        }
    };
    let effective_owner_pubkey = match existing_workflow.as_ref() {
        Some(workflow) => {
            validate_existing_workflow_edit(
                state,
                community_id,
                channel_id,
                workflow,
                &def,
                &self_bytes,
                caller_role.as_deref(),
            )
            .await?
        }
        None => self_bytes.clone(),
    };

    let mut definition_json: serde_json::Value = serde_json::from_str(&definition_json_str)
        .map_err(|e| IngestError::Internal(format!("error: json parse of definition: {e}")))?;

    // Preserve the existing webhook secret across updates. A new secret is
    // returned only when the workflow first gains a webhook trigger.
    let webhook_secret = if matches!(def.trigger, buzz_workflow::TriggerDef::Webhook) {
        let existing_secret = existing_workflow
            .as_ref()
            .and_then(|workflow| webhook_secret::extract_secret(&workflow.definition));
        let secret = existing_secret.unwrap_or_else(webhook_secret::generate_webhook_secret);
        webhook_secret::inject_secret(&mut definition_json, &secret);
        if existing_workflow
            .as_ref()
            .and_then(|workflow| webhook_secret::extract_secret(&workflow.definition))
            .is_none()
        {
            Some(secret)
        } else {
            None
        }
    } else {
        None
    };

    // Compute hash AFTER secret injection
    let definition_json_final = serde_json::to_string(&definition_json)
        .map_err(|e| IngestError::Internal(format!("error: json serialize: {e}")))?;
    let hash = compute_definition_hash(&definition_json_final);

    // 4. Execute: upsert by the NIP-33 d-tag UUID, preserving the original
    // `owner_pubkey` so co-editor or agent-owner saves never silently transfer
    // workflow ownership. The workflow's community is the request's
    // server-bound tenant — never re-derived from the (client-supplied) channel
    // id. `community_of_channel(channel_id)` is ambiguous when the same channel
    // UUID exists in two communities and could mint the workflow under the wrong
    // tenant; `tenant.community()` is the authoritative owner. We then verify the
    // channel actually exists *inside that community* (scoped `get_channel`),
    // which fails closed if the client named a channel that belongs to a
    // different community — the same guarantee the `(community_id, channel_id)`
    // composite FK enforces on insert, surfaced here as a clean rejection.
    let channel = state
        .db
        .get_channel_for_event_write(Scope::Channel(community_id, channel_id))
        .await
        .map_err(|_| IngestError::Rejected("invalid: workflow channel not found".into()))?;
    // A group takes no posts, and a workflow posts as its owner. Dropping the
    // open transaction rolls the command event back.
    if super::groups::is_group(&channel.channel_type) {
        return Err(IngestError::Rejected(format!(
            "invalid: {}",
            super::groups::GROUP_TAKES_NO_POSTS
        )));
    }

    state
        .db
        .upsert_workflow(
            Scope::Channel(community_id, channel_id),
            workflow_id,
            &effective_owner_pubkey,
            &workflow_name,
            &definition_json_final,
            &hash,
        )
        .await
        .map_err(|e| match e {
            DbError::AccessDenied(_) => IngestError::Rejected(
                "forbidden: workflow belongs to a different owner or channel".into(),
            ),
            other => IngestError::Internal(format!("error: db upsert_workflow: {other}")),
        })?;

    // Drop the trigger-path cache entry so the new/updated definition fires on
    // the next matching event instead of after the cache TTL.
    state
        .workflow_engine
        .invalidate_channel_workflows(community_id, channel_id);

    // Commit the event transaction after the idempotent workflow upsert succeeds.
    tx.commit()
        .await
        .map_err(|e| IngestError::Internal(format!("error: commit transaction: {e}")))?;

    // 5. Return response
    let mut resp = serde_json::json!({
        "workflow_id": workflow_id.to_string(),
    });
    if let Some(secret) = webhook_secret {
        resp["webhook_secret"] = serde_json::Value::String(secret);
    }

    Ok(IngestResult {
        event_id: event.id.to_hex(),
        accepted: true,
        message: format!("response:{}", resp),
    })
}

/// Trigger rejection for a missing workflow and for one the sender does not own.
const WORKFLOW_NOT_FOUND: &str = "invalid: workflow not found or not triggerable by you";

async fn handle_workflow_trigger(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    event: &Event,
    auth: &IngestAuth,
) -> Result<IngestResult, IngestError> {
    let self_bytes = auth.pubkey().to_bytes().to_vec();

    // 1. Extract workflow reference from `d` tag or `e` tag
    let workflow_id_str = extract_d_tag(event)
        .or_else(|| extract_e_tag(event))
        .ok_or_else(|| {
            IngestError::Rejected("invalid: missing workflow reference (d or e tag)".into())
        })?;
    let workflow_id = Uuid::parse_str(&workflow_id_str)
        .map_err(|_| IngestError::Rejected("invalid: bad workflow_id format".into()))?;

    // 2. Validate workflow exists — scoped to the caller's community. The same
    // workflow UUID can exist in another community; a bare-id lookup could load
    // B's workflow and then satisfy the membership check below against B's
    // colliding channel, letting B trigger A's workflow.
    let community_id = tenant.community();
    let workflow = state
        .db
        .get_workflow(Scope::Community(community_id), workflow_id)
        .await
        .map_err(|_| IngestError::Rejected(WORKFLOW_NOT_FOUND.into()))?;

    let def: buzz_workflow::WorkflowDef = serde_json::from_value(workflow.definition.clone())
        .map_err(|e| IngestError::Internal(format!("error: corrupt workflow definition: {e}")))?;

    // 3. Manual triggers execute with the workflow owner's authority, so only
    // the owner, an agent-owned workflow's verified human owner, or an
    // authorized editor under `def.editors` may start them. Anyone else is
    // told the workflow is not found, so the response never reveals whether a
    // workflow ID exists.
    if workflow.owner_pubkey != self_bytes {
        let Some(wf_channel_id) = workflow.channel_id else {
            return Err(IngestError::Rejected(WORKFLOW_NOT_FOUND.into()));
        };
        let is_member = state
            .is_member_cached(community_id, wf_channel_id, &self_bytes)
            .await
            .map_err(|e| IngestError::Internal(format!("error: membership check: {e}")))?;
        if !is_member {
            return Err(IngestError::Rejected(WORKFLOW_NOT_FOUND.into()));
        }
        let caller_role = state
            .db
            .get_member_role(Scope::Channel(community_id, wf_channel_id), &self_bytes)
            .await
            .map_err(|e| IngestError::Internal(format!("error: role check: {e}")))?;
        let actor = load_workflow_actor_context(
            state,
            community_id,
            &workflow.owner_pubkey,
            &self_bytes,
            caller_role.as_deref(),
            def.editors,
        )
        .await?;
        authorize_workflow_trigger(actor, &def).map_err(|msg| IngestError::Rejected(msg.into()))?;
    }

    // SEC-006: manual triggers must honor the workflow's lifecycle state and
    // recheck the owner's *current* channel authority before creating a run.
    // Without this, a disabled workflow — including one disabled because its
    // owner was removed from the channel — could still be fired by the owner.
    if !workflow.enabled || workflow.status != buzz_db::workflow::WorkflowStatus::Active {
        return Err(IngestError::Rejected(
            "forbidden: workflow is disabled or inactive".into(),
        ));
    }
    let Some(wf_channel_id) = workflow.channel_id else {
        // No channel scope means no channel authority to verify — fail closed.
        return Err(IngestError::Rejected(
            "forbidden: workflow has no channel scope".into(),
        ));
    };
    state
        .workflow_engine
        .check_owner_authority(community_id, wf_channel_id, &workflow.owner_pubkey, &def)
        .await
        .map_err(|_| {
            IngestError::Rejected("forbidden: not authorized to trigger this workflow".into())
        })?;

    // Persist the command event under the workflow channel even though the
    // trigger event itself only carries the workflow UUID. Storing channel
    // triggers as global events leaks workflow IDs to unrelated relay members.
    let tx = match persist_command_event(
        &state.db,
        tenant,
        event,
        CommandChannel::Channel(wf_channel_id),
    )
    .await?
    {
        PersistResult::Duplicate => {
            return Ok(IngestResult {
                event_id: event.id.to_hex(),
                accepted: true,
                message: "duplicate: already processed".into(),
            });
        }
        PersistResult::Inserted(tx) => *tx,
    };

    // 4. Execute: create workflow run
    let mut trigger_ctx = TriggerContext {
        channel_id: wf_channel_id.to_string(),
        author: hex::encode(&self_bytes),
        ..Default::default()
    };
    if !event.content.is_empty() {
        if let Ok(serde_json::Value::Object(map)) = serde_json::from_str(&event.content) {
            for (k, v) in map {
                let val_str = match v {
                    serde_json::Value::String(s) => s,
                    other => other.to_string(),
                };
                trigger_ctx.webhook_fields.insert(k, val_str);
            }
        }
    }
    let trigger_ctx_json = serde_json::to_value(&trigger_ctx).ok();

    let event_id_bytes = event.id.as_bytes().to_vec();
    let run_id = state
        .db
        .create_workflow_run(
            workflow.scope(),
            workflow_id,
            Some(&event_id_bytes),
            trigger_ctx_json.as_ref(),
            &buzz_db::workflow::RunCause::Manual(self_bytes.clone()),
        )
        .await
        .map_err(|e| IngestError::Internal(format!("error: db create_workflow_run: {e}")))?;

    // Finalize the idempotency record after the separate run creation succeeds.
    tx.commit()
        .await
        .map_err(|e| IngestError::Internal(format!("error: commit transaction: {e}")))?;

    // 5. Spawn workflow execution
    let engine = Arc::clone(&state.workflow_engine);
    let db = state.db.clone();
    let def_value = workflow.definition.clone();
    let trigger_ctx_clone = trigger_ctx.clone();
    tokio::spawn(async move {
        let def: buzz_workflow::WorkflowDef = match serde_json::from_value(def_value) {
            Ok(d) => d,
            Err(e) => {
                tracing::error!("workflow_trigger: failed to parse definition: {e}");
                if let Err(db_err) = db
                    .update_workflow_run(
                        Scope::Community(community_id),
                        run_id,
                        RunStatus::Failed,
                        0,
                        &serde_json::json!([]),
                        Some(buzz_db::workflow::WorkflowRunFailure {
                            code: "invalid_definition",
                            message: &format!("definition parse error: {e}"),
                        }),
                    )
                    .await
                {
                    tracing::error!("workflow_trigger: failed to mark run as failed: {db_err}");
                }
                return;
            }
        };

        let result = buzz_workflow::executor::execute_run(
            &engine,
            community_id,
            run_id,
            &def,
            &trigger_ctx_clone,
        )
        .await;
        engine
            .finalize_run(community_id, run_id, result, None)
            .await;
    });

    // 6. Return response
    Ok(IngestResult {
        event_id: event.id.to_hex(),
        accepted: true,
        message: format!(
            "response:{}",
            serde_json::json!({
                "run_id": run_id.to_string(),
            })
        ),
    })
}

/// Enforce the approver_spec field against the requesting pubkey.
///
/// Accepted specs:
/// - `""` or `"any"` — any authenticated user may approve.
/// - 64-char lowercase hex string — only that exact pubkey may approve.
///
/// All other formats are rejected (fail-closed).
fn check_approver_spec(approver_spec: &str, requester_hex: &str) -> Result<(), IngestError> {
    let spec = approver_spec.trim();

    // Empty or "any" — anyone may approve
    if spec.is_empty() || spec == "any" {
        return Ok(());
    }

    // Exact pubkey match (64-char hex, case-insensitive)
    if spec.len() == 64 && spec.chars().all(|c| c.is_ascii_hexdigit()) {
        if requester_hex.to_lowercase() == spec.to_lowercase() {
            return Ok(());
        }
        return Err(IngestError::Rejected(
            "forbidden: not the designated approver for this request".into(),
        ));
    }

    // Role-based or unrecognised — fail closed
    Err(IngestError::Rejected(format!(
        "forbidden: approver spec '{}' is not yet supported",
        spec
    )))
}

/// Where an approval grant or deny is stored: its workflow's channel, so
/// only that channel's readers see the approver's note, whatever channel the
/// event's `h` names. A workflow with no channel keeps it in the community
/// home, where the workflow itself lives.
async fn approval_channel(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    workflow_id: Uuid,
) -> Result<CommandChannel, IngestError> {
    let workflow = state
        .db
        .get_workflow(Scope::Community(tenant.community()), workflow_id)
        .await
        .map_err(|e| match e {
            buzz_db::DbError::NotFound(_) => {
                IngestError::Rejected("invalid: approval's workflow not found".into())
            }
            e => IngestError::Internal(format!("error: db get_workflow: {e}")),
        })?;
    Ok(workflow
        .channel_id
        .map_or(CommandChannel::Home, CommandChannel::Channel))
}

async fn handle_approval_grant(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    event: &Event,
    auth: &IngestAuth,
) -> Result<IngestResult, IngestError> {
    let self_bytes = auth.pubkey().to_bytes().to_vec();
    let self_hex = hex::encode(&self_bytes);

    // 1. Extract approval reference from `e` tag (references the approval-requested event)
    //    or `d` tag (contains the token hash hex)
    let token_hash_hex = extract_d_tag(event)
        .or_else(|| extract_e_tag(event))
        .ok_or_else(|| {
            IngestError::Rejected("invalid: missing approval reference (d or e tag)".into())
        })?;

    let token_hash = hex::decode(&token_hash_hex)
        .map_err(|_| IngestError::Rejected("invalid: bad approval token hash hex".into()))?;

    // 2. Look up the approval record
    let approval = state
        .db
        .get_approval_by_stored_hash(Scope::Community(tenant.community()), &token_hash)
        .await
        .map_err(|_| IngestError::Rejected("invalid: approval not found".into()))?;

    // 3. Validate approval is pending and not expired
    if approval.status != ApprovalStatus::Pending {
        return Err(IngestError::Rejected(format!(
            "invalid: approval already {}",
            approval.status
        )));
    }
    if Utc::now() > approval.expires_at {
        return Err(IngestError::Rejected(
            "invalid: approval token has expired".into(),
        ));
    }

    // 4. Validate caller is authorized approver
    check_approver_spec(&approval.approver_spec, &self_hex)?;

    // Persist the command event — returns open transaction
    let channel = approval_channel(state, tenant, approval.workflow_id).await?;
    let tx = match persist_command_event(&state.db, tenant, event, channel).await? {
        PersistResult::Duplicate => {
            return Ok(IngestResult {
                event_id: event.id.to_hex(),
                accepted: true,
                message: "duplicate: already processed".into(),
            });
        }
        PersistResult::Inserted(tx) => *tx,
    };

    // 5. Execute: update approval status to granted
    let note = if event.content.is_empty() {
        None
    } else {
        Some(event.content.as_str())
    };

    let updated = state
        .db
        .update_approval_by_stored_hash(
            Scope::Community(tenant.community()),
            &token_hash,
            ApprovalStatus::Granted,
            Some(&self_bytes),
            note,
        )
        .await
        .map_err(|e| IngestError::Internal(format!("error: db update_approval: {e}")))?;

    if !updated {
        return Err(IngestError::Rejected(
            "invalid: approval already acted on (race)".into(),
        ));
    }

    // Finalize the idempotency record after the separate approval update succeeds.
    tx.commit()
        .await
        .map_err(|e| IngestError::Internal(format!("error: commit transaction: {e}")))?;

    // 6. Resume workflow execution (post-commit, async)
    let community_id = tenant.community();
    let run_id = approval.run_id;
    let workflow_id = approval.workflow_id;
    let resume_index = approval.step_index as usize + 1;
    let engine = Arc::clone(&state.workflow_engine);
    let db = state.db.clone();

    tokio::spawn(async move {
        resume_workflow_after_approval(engine, db, community_id, run_id, workflow_id, resume_index)
            .await;
    });

    // 7. Return response
    Ok(IngestResult {
        event_id: event.id.to_hex(),
        accepted: true,
        message: format!(
            "response:{}",
            serde_json::json!({
                "status": "granted",
                "run_id": run_id.to_string(),
            })
        ),
    })
}

async fn handle_approval_deny(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    event: &Event,
    auth: &IngestAuth,
) -> Result<IngestResult, IngestError> {
    let self_bytes = auth.pubkey().to_bytes().to_vec();
    let self_hex = hex::encode(&self_bytes);

    // 1. Extract approval reference
    let token_hash_hex = extract_d_tag(event)
        .or_else(|| extract_e_tag(event))
        .ok_or_else(|| {
            IngestError::Rejected("invalid: missing approval reference (d or e tag)".into())
        })?;

    let token_hash = hex::decode(&token_hash_hex)
        .map_err(|_| IngestError::Rejected("invalid: bad approval token hash hex".into()))?;

    // 2. Look up the approval record
    let approval = state
        .db
        .get_approval_by_stored_hash(Scope::Community(tenant.community()), &token_hash)
        .await
        .map_err(|_| IngestError::Rejected("invalid: approval not found".into()))?;

    // 3. Validate approval is pending and not expired
    if approval.status != ApprovalStatus::Pending {
        return Err(IngestError::Rejected(format!(
            "invalid: approval already {}",
            approval.status
        )));
    }
    if Utc::now() > approval.expires_at {
        return Err(IngestError::Rejected(
            "invalid: approval token has expired".into(),
        ));
    }

    // 4. Validate caller is authorized approver
    check_approver_spec(&approval.approver_spec, &self_hex)?;

    // Persist the command event — returns open transaction
    let channel = approval_channel(state, tenant, approval.workflow_id).await?;
    let tx = match persist_command_event(&state.db, tenant, event, channel).await? {
        PersistResult::Duplicate => {
            return Ok(IngestResult {
                event_id: event.id.to_hex(),
                accepted: true,
                message: "duplicate: already processed".into(),
            });
        }
        PersistResult::Inserted(tx) => *tx,
    };

    // 5. Execute: update approval status to denied
    let note = if event.content.is_empty() {
        None
    } else {
        Some(event.content.as_str())
    };

    let updated = state
        .db
        .update_approval_by_stored_hash(
            Scope::Community(tenant.community()),
            &token_hash,
            ApprovalStatus::Denied,
            Some(&self_bytes),
            note,
        )
        .await
        .map_err(|e| IngestError::Internal(format!("error: db update_approval: {e}")))?;

    if !updated {
        return Err(IngestError::Rejected(
            "invalid: approval already acted on (race)".into(),
        ));
    }

    // Finalize the idempotency record after the separate approval denial succeeds.
    tx.commit()
        .await
        .map_err(|e| IngestError::Internal(format!("error: commit transaction: {e}")))?;

    // 6. Cancel the workflow run (post-commit, async)
    let community_id = tenant.community();
    let run_id = approval.run_id;
    let pubkey_hex = self_hex.clone();
    let db = state.db.clone();

    tokio::spawn(async move {
        let run = match db
            .get_workflow_run(Scope::Community(community_id), run_id)
            .await
        {
            Ok(r) => r,
            Err(e) => {
                tracing::error!("approval_deny: failed to fetch run {run_id}: {e}");
                return;
            }
        };

        if run.status != RunStatus::WaitingApproval {
            tracing::warn!(
                "approval_deny: run {run_id} has status '{}', expected 'waiting_approval'",
                run.status
            );
            return;
        }

        let cancel_msg = format!("workflow cancelled: approval denied by {pubkey_hex}");
        if let Err(e) = db
            .update_workflow_run(
                Scope::Community(community_id),
                run_id,
                RunStatus::Cancelled,
                run.current_step,
                &run.execution_trace,
                Some(buzz_db::workflow::WorkflowRunFailure {
                    code: "approval_denied",
                    message: &cancel_msg,
                }),
            )
            .await
        {
            tracing::error!("approval_deny: failed to cancel run {run_id}: {e}");
        }
    });

    // 7. Return response
    Ok(IngestResult {
        event_id: event.id.to_hex(),
        accepted: true,
        message: format!(
            "response:{}",
            serde_json::json!({
                "status": "denied",
                "run_id": run_id.to_string(),
            })
        ),
    })
}

/// Resume a suspended workflow run after an approval gate has been granted.
pub(crate) async fn resume_workflow_after_approval(
    engine: Arc<buzz_workflow::WorkflowEngine>,
    db: buzz_db::Db,
    community_id: CommunityId,
    run_id: Uuid,
    workflow_id: Uuid,
    resume_index: usize,
) {
    let run = match db
        .get_workflow_run(Scope::Community(community_id), run_id)
        .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("resume_workflow: failed to fetch run {run_id}: {e}");
            return;
        }
    };

    // Guard: only resume runs that are actually waiting for approval
    if run.status != RunStatus::WaitingApproval {
        tracing::warn!(
            "resume_workflow: run {run_id} has status '{}', expected 'waiting_approval'",
            run.status
        );
        return;
    }

    let workflow = match db
        .get_workflow(Scope::Community(community_id), workflow_id)
        .await
    {
        Ok(w) => w,
        Err(e) => {
            tracing::error!("resume_workflow: failed to fetch workflow {workflow_id}: {e}");
            return;
        }
    };

    let def: buzz_workflow::WorkflowDef = match serde_json::from_value(workflow.definition.clone())
    {
        Ok(d) => d,
        Err(e) => {
            tracing::error!("resume_workflow: failed to parse workflow definition: {e}");
            if let Err(db_err) = db
                .update_workflow_run(
                    workflow.scope(),
                    run_id,
                    RunStatus::Failed,
                    run.current_step,
                    &run.execution_trace,
                    Some(buzz_db::workflow::WorkflowRunFailure {
                        code: "invalid_definition",
                        message: &format!("definition parse error: {e}"),
                    }),
                )
                .await
            {
                tracing::error!("resume_workflow: failed to mark run as failed: {db_err}");
            }
            return;
        }
    };

    // Reconstruct step_outputs from execution trace for template resolution
    let mut initial_outputs: std::collections::HashMap<String, serde_json::Value> =
        std::collections::HashMap::new();
    if let Some(trace_arr) = run.execution_trace.as_array() {
        for entry in trace_arr {
            if let (Some(step_id), Some(output)) = (
                entry.get("step_id").and_then(|v| v.as_str()),
                entry.get("output"),
            ) {
                initial_outputs.insert(step_id.to_string(), output.clone());
            }
        }
    }

    // Restore trigger context for {{trigger.*}} templates
    let trigger_ctx: TriggerContext = run
        .trigger_context
        .as_ref()
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();

    // Execute remaining steps
    let existing_trace = run.execution_trace.as_array().cloned();
    let result = buzz_workflow::executor::execute_from_step(
        &engine,
        community_id,
        run_id,
        &def,
        &trigger_ctx,
        resume_index,
        Some(initial_outputs),
    )
    .await;
    engine
        .finalize_run(community_id, run_id, result, existing_trace)
        .await;
}

#[cfg(test)]
mod postgres_tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};

    async fn persistence_test_context() -> (buzz_db::Db, TenantContext) {
        let url = std::env::var("BUZZ_TEST_DATABASE_URL")
            .or_else(|_| std::env::var("DATABASE_URL"))
            .unwrap_or_else(|_| "postgres://buzz:buzz_dev@localhost:5432/buzz".to_string()); // sadscan:disable np.postgres.1 -- local test-only credentials
        let pool = sqlx::PgPool::connect(&url)
            .await
            .expect("connect workflow persistence test database");
        let db = buzz_db::Db::from_pool(pool);
        if std::env::var("BUZZ_TEST_SCHEMA_MODE").as_deref() != Ok("desired") {
            db.migrate()
                .await
                .expect("migrate workflow persistence test database");
        }
        let host = format!("workflow-cas-{}.example", Uuid::new_v4().simple());
        let community = db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("create workflow persistence test community")
            .id;
        (db, TenantContext::resolved(community, host))
    }

    fn workflow_event(
        keys: &Keys,
        workflow_id: Uuid,
        created_at: u64,
        expected_revision: Option<&str>,
        name: &str,
    ) -> Event {
        let workflow_id = workflow_id.to_string();
        let channel_id = Uuid::new_v4().to_string();
        let mut tags = vec![
            Tag::parse(["d", workflow_id.as_str()]).expect("d tag"),
            Tag::parse(["h", channel_id.as_str()]).expect("h tag"),
        ];
        if let Some(revision) = expected_revision {
            tags.push(Tag::parse(["expected-revision", revision]).expect("revision tag"));
        }
        EventBuilder::new(
            Kind::Custom(KIND_WORKFLOW_DEF as u16),
            format!("name: {name}\ntrigger:\n  on: message_posted\nsteps: []\n"),
        )
        .tags(tags)
        .custom_created_at(Timestamp::from(created_at))
        .sign_with_keys(keys)
        .expect("workflow event")
    }

    fn rejection_message(result: Result<Option<Vec<u8>>, IngestError>) -> String {
        match result {
            Err(IngestError::Rejected(message)) => message,
            Err(IngestError::CanvasConflict(message)) => {
                panic!("unexpected canvas conflict: {message}")
            }
            Err(IngestError::AuthFailed(message)) => panic!("unexpected auth failure: {message}"),
            Err(IngestError::Internal(message)) => panic!("unexpected internal failure: {message}"),
            Err(IngestError::Migration(refusal)) => {
                panic!("unexpected migration refusal: {refusal:?}")
            }
            Err(error @ (IngestError::Ban { .. } | IngestError::NipFiDenied(_))) => {
                panic!("unexpected ban/nip-fi refusal: {error:?}")
            }
            Ok(_) => panic!("expected revision parsing to fail"),
        }
    }

    #[test]
    fn workflow_revision_parser_accepts_create_and_valid_update() {
        let revision = [0x42; 32];
        assert_eq!(
            parse_expected_workflow_revision(KIND_WORKFLOW_DEF as i32, None)
                .expect("tagless workflow"),
            None
        );
        assert_eq!(
            parse_expected_workflow_revision(
                KIND_WORKFLOW_DEF as i32,
                Some(&hex::encode(revision)),
            )
            .expect("valid revision"),
            Some(revision.to_vec())
        );
    }

    #[test]
    fn workflow_revision_parser_rejects_malformed_values() {
        for malformed in ["not-hex", "42"] {
            assert_eq!(
                rejection_message(parse_expected_workflow_revision(
                    KIND_WORKFLOW_DEF as i32,
                    Some(malformed),
                )),
                "invalid: bad expected workflow revision",
            );
        }
    }

    #[test]
    fn revision_tag_does_not_change_other_command_kinds() {
        assert_eq!(
            parse_expected_workflow_revision(KIND_DM_OPEN as i32, Some("not-hex"))
                .expect("non-workflow revision tag"),
            None
        );
    }

    fn test_workflow_def(
        editors: buzz_workflow::WorkflowEditors,
        elevated: bool,
    ) -> buzz_workflow::WorkflowDef {
        let editors_yaml = match editors {
            buzz_workflow::WorkflowEditors::Owner => "owner",
            buzz_workflow::WorkflowEditors::OwnerAndAgents => "owner_and_agents",
            buzz_workflow::WorkflowEditors::ChannelAdmins => "channel_admins",
            buzz_workflow::WorkflowEditors::ChannelMembers => "channel_members",
        };
        let step_yaml = if elevated {
            "  - id: s1\n    action: call_webhook\n    url: https://example.com/hook\n"
        } else {
            "  - id: s1\n    action: send_message\n    text: hello\n"
        };
        buzz_workflow::WorkflowEngine::parse_yaml(&format!(
            "name: test\neditors: {editors_yaml}\ntrigger:\n  on: message_posted\nsteps:\n{step_yaml}"
        ))
        .expect("parse test workflow")
        .0
    }

    fn actor_ctx(
        is_owner: bool,
        is_owner_agent_owner: bool,
        is_owners_agent: bool,
        is_channel_admin: bool,
        can_post_in_channel: bool,
    ) -> WorkflowActorContext {
        WorkflowActorContext {
            is_owner,
            is_owner_agent_owner,
            is_owners_agent,
            is_channel_admin,
            can_post_in_channel,
        }
    }

    #[test]
    fn workflow_edit_authorization_matrix() {
        use buzz_workflow::WorkflowEditors::{
            ChannelAdmins, ChannelMembers, Owner, OwnerAndAgents,
        };

        let owner = actor_ctx(true, false, false, false, true);
        let agent_owner = actor_ctx(false, true, false, false, true);
        let owners_agent = actor_ctx(false, false, true, false, true);
        let admin = actor_ctx(false, false, false, true, true);
        let member = actor_ctx(false, false, false, false, true);
        let guest = actor_ctx(false, false, false, false, false);

        for (editors, allowed) in [
            (
                Owner,
                vec![
                    (owner, true),
                    (agent_owner, true),
                    (owners_agent, false),
                    (admin, false),
                    (member, false),
                    (guest, false),
                ],
            ),
            (
                OwnerAndAgents,
                vec![
                    (owner, true),
                    (agent_owner, true),
                    (owners_agent, true),
                    (admin, false),
                    (member, false),
                    (guest, false),
                ],
            ),
            (
                ChannelAdmins,
                vec![
                    (owner, true),
                    (agent_owner, true),
                    (owners_agent, false),
                    (admin, true),
                    (member, false),
                    (guest, false),
                ],
            ),
            (
                ChannelMembers,
                vec![
                    (owner, true),
                    (agent_owner, true),
                    (owners_agent, true),
                    (admin, true),
                    (member, true),
                    (guest, false),
                ],
            ),
        ] {
            let def = test_workflow_def(editors, false);
            for (actor, expect_ok) in allowed {
                let res = authorize_workflow_edit(actor, &def, &def, false);
                assert_eq!(
                    res.is_ok(),
                    expect_ok,
                    "editors={editors:?}, actor={actor:?}, res={res:?}"
                );
            }
        }
    }

    #[test]
    fn workflow_edit_editors_change_restricted_to_principal_owner() {
        use buzz_workflow::WorkflowEditors::{
            ChannelAdmins, ChannelMembers, Owner, OwnerAndAgents,
        };

        let owner = actor_ctx(true, false, false, false, true);
        let agent_owner = actor_ctx(false, true, false, false, true);
        let owners_agent = actor_ctx(false, false, true, false, true);
        let admin = actor_ctx(false, false, false, true, true);
        let member = actor_ctx(false, false, false, false, true);

        let owner_def = test_workflow_def(Owner, false);
        let agents_def = test_workflow_def(OwnerAndAgents, false);
        let admins_def = test_workflow_def(ChannelAdmins, false);
        let members_def = test_workflow_def(ChannelMembers, false);

        // Owner and agent's human owner may change editors.
        assert!(authorize_workflow_edit(owner, &owner_def, &admins_def, false).is_ok());
        assert!(authorize_workflow_edit(agent_owner, &owner_def, &members_def, false).is_ok());
        assert!(authorize_workflow_edit(agent_owner, &members_def, &owner_def, false).is_ok());

        // Non-owner editors may not widen or narrow editors.
        for (actor, existing, incoming) in [
            (admin, &admins_def, &members_def),
            (admin, &admins_def, &owner_def),
            (member, &members_def, &owner_def),
            (owners_agent, &agents_def, &members_def),
        ] {
            let err = authorize_workflow_edit(actor, existing, incoming, false)
                .expect_err("co-editor must not change editors");
            assert_eq!(
                err,
                "forbidden: only the workflow owner may change workflow editors"
            );
        }
    }

    #[test]
    fn workflow_edit_elevated_authority_checks() {
        use buzz_workflow::WorkflowEditors::{ChannelAdmins, ChannelMembers, OwnerAndAgents};

        let owner_member = actor_ctx(true, false, false, false, true);
        let admin = actor_ctx(false, false, false, true, true);
        let member = actor_ctx(false, false, false, false, true);
        let owners_agent_member = actor_ctx(false, false, true, false, true);

        let plain_members = test_workflow_def(ChannelMembers, false);
        let elevated_members = test_workflow_def(ChannelMembers, true);
        let elevated_admins = test_workflow_def(ChannelAdmins, true);
        let plain_admins = test_workflow_def(ChannelAdmins, false);
        let elevated_agents = test_workflow_def(OwnerAndAgents, true);

        // Admin co-editor editing admin-owned elevated workflow is allowed.
        assert!(authorize_workflow_edit(admin, &elevated_admins, &elevated_admins, true).is_ok());

        // Non-admin co-editor cannot add elevated actions.
        assert!(authorize_workflow_edit(member, &plain_members, &elevated_members, true).is_err());

        // Non-admin co-editor cannot modify an existing elevated workflow (even to remove the action).
        assert!(authorize_workflow_edit(member, &elevated_members, &plain_members, true).is_err());
        assert!(authorize_workflow_edit(
            owners_agent_member,
            &elevated_agents,
            &elevated_agents,
            true
        )
        .is_err());

        // Admin co-editor cannot add elevated actions to a non-admin owner's workflow.
        let err = authorize_workflow_edit(admin, &plain_admins, &elevated_admins, false)
            .expect_err("elevated workflow requires owner to hold admin/owner role");
        assert!(err.contains("workflow owner"), "unexpected err: {err}");

        // Demoted principal owner can still remove an elevated action to downgrade the workflow.
        assert!(
            authorize_workflow_edit(owner_member, &elevated_members, &plain_members, false).is_ok()
        );
    }

    #[test]
    fn workflow_trigger_authorization_matrix() {
        use buzz_workflow::WorkflowEditors::{
            ChannelAdmins, ChannelMembers, Owner, OwnerAndAgents,
        };

        let owner = actor_ctx(true, false, false, false, true);
        let agent_owner = actor_ctx(false, true, false, false, true);
        let agent_owner_guest = actor_ctx(false, true, false, false, false);
        let owners_agent = actor_ctx(false, false, true, false, true);
        let admin = actor_ctx(false, false, false, true, true);
        let member = actor_ctx(false, false, false, false, true);

        let owner_def = test_workflow_def(Owner, false);
        let agents_def = test_workflow_def(OwnerAndAgents, false);
        let admins_def = test_workflow_def(ChannelAdmins, false);
        let members_def = test_workflow_def(ChannelMembers, false);
        let elevated_members = test_workflow_def(ChannelMembers, true);

        // Owner always passes.
        assert!(authorize_workflow_trigger(owner, &owner_def).is_ok());
        // Agent owner in channel can trigger agent's workflow; guest/non-member cannot.
        assert!(authorize_workflow_trigger(agent_owner, &owner_def).is_ok());
        assert_eq!(
            authorize_workflow_trigger(agent_owner_guest, &owner_def),
            Err(WORKFLOW_NOT_FOUND)
        );
        // Owner's agent can trigger OwnerAndAgents, not Owner.
        assert_eq!(
            authorize_workflow_trigger(owners_agent, &owner_def),
            Err(WORKFLOW_NOT_FOUND)
        );
        assert!(authorize_workflow_trigger(owners_agent, &agents_def).is_ok());
        // Channel admin / member follow editors policy and get WORKFLOW_NOT_FOUND when excluded.
        assert_eq!(
            authorize_workflow_trigger(admin, &owner_def),
            Err(WORKFLOW_NOT_FOUND)
        );
        assert!(authorize_workflow_trigger(admin, &admins_def).is_ok());
        assert_eq!(
            authorize_workflow_trigger(member, &admins_def),
            Err(WORKFLOW_NOT_FOUND)
        );
        assert!(authorize_workflow_trigger(member, &members_def).is_ok());
        // Elevated workflows require admin/owner role even for channel_members co-editors.
        let err = authorize_workflow_trigger(member, &elevated_members)
            .expect_err("non-admin must not trigger elevated workflow");
        assert!(
            err.contains("channel owner or admin"),
            "unexpected err: {err}"
        );
        assert!(authorize_workflow_trigger(admin, &elevated_members).is_ok());
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn workflow_persistence_supports_cross_author_cas_updates() {
        let (db, tenant) = persistence_test_context().await;
        let owner_keys = Keys::generate();
        let editor_keys = Keys::generate();
        let workflow_id = Uuid::new_v4();
        let created_at = Timestamp::now().as_secs();

        let create = workflow_event(&owner_keys, workflow_id, created_at, None, "create");
        let PersistResult::Inserted(tx) =
            persist_command_event(&db, &tenant, &create, CommandChannel::FromHTag)
                .await
                .expect("persist owner create")
        else {
            panic!("first create must insert");
        };
        tx.commit().await.expect("commit owner create");

        // Co-editor updates using the owner's revision as expected-revision.
        let editor_update = workflow_event(
            &editor_keys,
            workflow_id,
            created_at + 1,
            Some(&create.id.to_hex()),
            "co-editor-update",
        );
        let PersistResult::Inserted(tx) =
            persist_command_event(&db, &tenant, &editor_update, CommandChannel::FromHTag)
                .await
                .expect("persist co-editor CAS update")
        else {
            panic!("co-editor update must insert");
        };
        tx.commit().await.expect("commit co-editor update");

        // Owner trying to update against the stale pre-editor revision fails CAS.
        let stale_owner_update = workflow_event(
            &owner_keys,
            workflow_id,
            created_at + 2,
            Some(&create.id.to_hex()),
            "stale-owner-update",
        );
        let err = match persist_command_event(
            &db,
            &tenant,
            &stale_owner_update,
            CommandChannel::FromHTag,
        )
        .await
        {
            Err(err) => err,
            Ok(_) => panic!("stale revision must fail CAS"),
        };
        assert!(matches!(
            err,
            IngestError::Rejected(ref message)
                if message == "conflict: workflow changed since it was loaded"
        ));

        // Owner updating against the co-editor's revision succeeds.
        let fresh_owner_update = workflow_event(
            &owner_keys,
            workflow_id,
            created_at + 2,
            Some(&editor_update.id.to_hex()),
            "fresh-owner-update",
        );
        let PersistResult::Inserted(tx) =
            persist_command_event(&db, &tenant, &fresh_owner_update, CommandChannel::FromHTag)
                .await
                .expect("persist owner CAS update after co-editor")
        else {
            panic!("owner update against co-editor revision must insert");
        };
        tx.commit().await.expect("commit fresh owner update");
    }

    /// A command write that fails after checkout exports the database
    /// error's class and SQLSTATE on `persist_command_event`, not only the
    /// `ingest_internal` it is mapped into, and never the error's text. Here
    /// a workflow update waits on the replacement lock another write holds
    /// until its session's statement timeout cancels it.
    ///
    /// Fails if `persist_command_event` maps the replacement (or insert)
    /// error to `IngestError` before its datastore span records it.
    #[tokio::test(flavor = "current_thread")]
    #[ignore = "requires Postgres"]
    async fn post_checkout_statement_timeout_exports_sqlstate_on_command_persistence() {
        use opentelemetry::trace::TracerProvider as _;
        use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider};
        use tracing_subscriber::prelude::*;

        let (db, tenant) = persistence_test_context().await;
        let keys = Keys::generate();
        let workflow_id = Uuid::new_v4();
        let created_at = Timestamp::now().as_secs();
        let holder = workflow_event(&keys, workflow_id, created_at, None, "holder");
        // Holds the workflow's replacement lock until it is dropped.
        let PersistResult::Inserted(held) =
            persist_command_event(&db, &tenant, &holder, CommandChannel::FromHTag)
                .await
                .expect("persist the lock holder")
        else {
            panic!("the first workflow write must insert");
        };

        let url = std::env::var("BUZZ_TEST_DATABASE_URL")
            .or_else(|_| std::env::var("DATABASE_URL"))
            .unwrap_or_else(|_| "postgres://buzz:buzz_dev@localhost:5432/buzz".to_string()); // sadscan:disable np.postgres.1 -- local test-only credentials
        let options: sqlx::postgres::PgConnectOptions = url.parse().expect("test database url");
        let timed_out_pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_with(options.options([("statement_timeout", "300")]))
            .await
            .expect("connect the statement-timeout pool");
        let timed_out_db = buzz_db::Db::from_pool(timed_out_pool);
        const SECRET_NAME: &str = "blocked-update-secret-name";
        let blocked = workflow_event(&keys, workflow_id, created_at + 1, None, SECRET_NAME);

        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let subscriber = tracing_subscriber::registry()
            .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("command-span-test")));
        let result = {
            let _guard = tracing::subscriber::set_default(subscriber);
            persist_command_event(&timed_out_db, &tenant, &blocked, CommandChannel::FromHTag).await
        };
        drop(held);
        let error = match result {
            Err(error) => error,
            Ok(_) => panic!("a write blocked past its statement timeout must fail"),
        };
        // The response the client receives is unchanged.
        assert!(
            matches!(error, IngestError::Internal(ref message)
                if message.starts_with("error: replace parameterized event: ")),
            "{error:?}"
        );

        provider.force_flush().expect("spans flush");
        let spans = exporter.get_finished_spans().expect("exported spans");
        let persist = spans
            .iter()
            .find(|span| span.name == "persist_command_event")
            .expect("persist_command_event datastore span");
        assert_eq!(
            super::span_tests::attribute(persist, "error.type").as_deref(),
            Some("database"),
            "{persist:?}"
        );
        assert_eq!(
            super::span_tests::attribute(persist, "db.response.status_code").as_deref(),
            Some("57014"),
            "{persist:?}"
        );
        let exported = format!("{spans:?}");
        assert!(!exported.contains("canceling statement"), "{exported}");
        assert!(!exported.contains(SECRET_NAME), "{exported}");
    }

    /// The open transaction a command write returns is admitted for the
    /// channel the event is written to: the override, else its `h` tag, else
    /// the community's home.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn command_persistence_admits_the_written_channel_scope() {
        let (db, tenant) = persistence_test_context().await;
        let community = tenant.community();
        let keys = Keys::generate();
        let now = Timestamp::now().as_secs();
        let scope_of = |result: PersistResult| match result {
            PersistResult::Inserted(tx) => buzz_db::Scope::from(tx.scope()),
            PersistResult::Duplicate => panic!("command must insert"),
        };

        let tagged = workflow_event(&keys, Uuid::new_v4(), now, None, "tagged");
        let tagged_channel = extract_channel_id(&tagged).expect("h tag");
        let result = persist_command_event(&db, &tenant, &tagged, CommandChannel::FromHTag)
            .await
            .expect("persist tagged");
        assert_eq!(scope_of(result), Scope::Channel(community, tagged_channel));

        let override_channel = Uuid::new_v4();
        let overridden = workflow_event(&keys, Uuid::new_v4(), now, None, "override");
        let result = persist_command_event(
            &db,
            &tenant,
            &overridden,
            CommandChannel::Channel(override_channel),
        )
        .await
        .expect("persist override");
        assert_eq!(
            scope_of(result),
            Scope::Channel(community, override_channel)
        );

        let channel_less = EventBuilder::new(Kind::Custom(41010), "")
            .sign_with_keys(&keys)
            .expect("sign");
        let result = persist_command_event(&db, &tenant, &channel_less, CommandChannel::FromHTag)
            .await
            .expect("persist channel-less");
        assert_eq!(scope_of(result), Scope::Home(community));
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn workflow_persistence_preserves_replays_and_rejects_dominated_cas_updates() {
        let (db, tenant) = persistence_test_context().await;
        let keys = Keys::generate();
        let workflow_id = Uuid::new_v4();
        let created_at = Timestamp::now().as_secs();
        let create = workflow_event(&keys, workflow_id, created_at, None, "create");

        let missing_revision = hex::encode([0x24; 32]);
        let missing_revision_update = workflow_event(
            &keys,
            Uuid::new_v4(),
            created_at,
            Some(&missing_revision),
            "missing-revision",
        );
        let error = match persist_command_event(
            &db,
            &tenant,
            &missing_revision_update,
            CommandChannel::FromHTag,
        )
        .await
        {
            Err(error) => error,
            Ok(_) => panic!("missing revision must not create a workflow"),
        };
        assert!(matches!(
            error,
            IngestError::Rejected(ref message)
                if message == "conflict: workflow revision does not exist"
        ));

        let PersistResult::Inserted(tx) =
            persist_command_event(&db, &tenant, &create, CommandChannel::FromHTag)
                .await
                .expect("persist create")
        else {
            panic!("first create must insert");
        };
        tx.commit().await.expect("commit create");
        assert!(matches!(
            persist_command_event(&db, &tenant, &create, CommandChannel::FromHTag)
                .await
                .expect("replay create"),
            PersistResult::Duplicate
        ));

        let create_revision = create.id.to_hex();
        // Event IDs are hashes, so keep sampling instead of imposing a finite
        // cutoff that makes this same-second ordering check probabilistic.
        let mut updates = (0_u64..).map(|index| {
            workflow_event(
                &keys,
                workflow_id,
                created_at,
                Some(&create_revision),
                &format!("update-{index}"),
            )
        });
        let update = updates
            .find(|candidate| candidate.id.as_bytes() < create.id.as_bytes())
            .expect("find same-second update that wins NIP-33 ordering");
        let dominated_update = (64_u64..)
            .map(|index| {
                workflow_event(
                    &keys,
                    workflow_id,
                    created_at,
                    Some(&update.id.to_hex()),
                    &format!("update-{index}"),
                )
            })
            .find(|candidate| candidate.id.as_bytes() > update.id.as_bytes())
            .expect("find same-second CAS-matching update dominated by current head");

        let PersistResult::Inserted(tx) =
            persist_command_event(&db, &tenant, &update, CommandChannel::FromHTag)
                .await
                .expect("persist update")
        else {
            panic!("matching update must insert");
        };
        tx.commit().await.expect("commit update");
        assert!(matches!(
            persist_command_event(&db, &tenant, &update, CommandChannel::FromHTag)
                .await
                .expect("replay update"),
            PersistResult::Duplicate
        ));

        let stale_revision_update = workflow_event(
            &keys,
            workflow_id,
            created_at + 1,
            Some(&create_revision),
            "stale-revision",
        );
        let error = match persist_command_event(
            &db,
            &tenant,
            &stale_revision_update,
            CommandChannel::FromHTag,
        )
        .await
        {
            Err(error) => error,
            Ok(_) => panic!("stale revision must not replace the current workflow"),
        };
        assert!(matches!(
            error,
            IngestError::Rejected(ref message)
                if message == "conflict: workflow changed since it was loaded"
        ));

        let error =
            match persist_command_event(&db, &tenant, &dominated_update, CommandChannel::FromHTag)
                .await
            {
                Err(error) => error,
                Ok(_) => panic!("distinct dominated CAS update must not report duplicate success"),
            };
        assert!(matches!(
            error,
            IngestError::Rejected(ref message)
                if message == "conflict: workflow update was superseded; refresh and try again"
        ));
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn workflow_persistence_replays_legacy_malformed_revision_before_validation() {
        let (db, tenant) = persistence_test_context().await;
        let keys = Keys::generate();
        let workflow_id = Uuid::new_v4();
        let created_at = Timestamp::now().as_secs();
        let legacy = workflow_event(
            &keys,
            workflow_id,
            created_at,
            Some("not-hex"),
            "legacy-malformed",
        );

        let mut tx = db
            .begin_event_write_transaction(buzz_db::WriteScope::Community(tenant.community()))
            .await
            .expect("begin legacy seed");
        let (_, was_inserted) = buzz_db::event::insert_event_in_transaction(
            &mut tx,
            &legacy,
            extract_channel_id(&legacy),
        )
        .await
        .expect("seed legacy workflow event");
        assert!(was_inserted);
        tx.commit().await.expect("commit legacy seed");

        assert!(matches!(
            persist_command_event(&db, &tenant, &legacy, CommandChannel::FromHTag)
                .await
                .expect("exact legacy replay must remain idempotent"),
            PersistResult::Duplicate
        ));

        let distinct = workflow_event(
            &keys,
            workflow_id,
            created_at + 1,
            Some("not-hex"),
            "distinct-malformed",
        );
        let error =
            match persist_command_event(&db, &tenant, &distinct, CommandChannel::FromHTag).await {
                Err(error) => error,
                Ok(_) => panic!("distinct malformed revision must remain rejected"),
            };
        assert!(matches!(
            error,
            IngestError::Rejected(ref message)
                if message == "invalid: bad expected workflow revision"
        ));
    }
}

#[cfg(test)]
mod span_tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Kind};
    use opentelemetry::trace::TracerProvider as _;
    use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider};
    use tracing_subscriber::prelude::*;

    /// The exported value of attribute `key`; panics if it is repeated.
    pub(super) fn attribute(
        span: &opentelemetry_sdk::trace::SpanData,
        key: &str,
    ) -> Option<String> {
        let mut values = span
            .attributes
            .iter()
            .filter(|attribute| attribute.key.as_str() == key)
            .map(|attribute| attribute.value.to_string());
        let value = values.next();
        assert!(values.next().is_none(), "{key} exported twice: {span:?}");
        value
    }

    /// A command write whose writer pool cannot hand out a connection must
    /// export the pool timeout, not only the `IngestError` it is mapped into.
    /// Fails if `Db::begin_event_write_transaction` loses its datastore span,
    /// or if `persist_command_event` stops going through it.
    #[tokio::test(flavor = "current_thread")]
    async fn writer_acquire_timeout_exports_pool_timed_out_on_command_persistence() {
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let subscriber = tracing_subscriber::registry()
            .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("command-span-test")));
        let _guard = tracing::subscriber::set_default(subscriber);

        // Nothing listens on port 1, so every dial is refused and the pool
        // keeps retrying until its acquire budget runs out.
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(100))
            .connect_lazy("postgres://u@127.0.0.1:1/db?sslmode=disable")
            .expect("lazy test pool");
        let db = buzz_db::Db::from_pool(pool);
        let tenant = TenantContext::resolved(
            CommunityId::from_uuid(Uuid::new_v4()),
            "command-span.example".to_owned(),
        );
        let event = EventBuilder::new(Kind::Custom(KIND_DM_OPEN as u16), "")
            .sign_with_keys(&Keys::generate())
            .expect("command event");

        let error =
            match persist_command_event(&db, &tenant, &event, CommandChannel::FromHTag).await {
                Err(error) => error,
                Ok(_) => panic!("an unreachable writer must fail the write"),
            };
        // The response the client receives is unchanged.
        assert!(
            matches!(error, IngestError::Internal(ref message)
                if message.starts_with("error: begin transaction: ")),
            "{error:?}"
        );

        provider.force_flush().expect("spans flush");
        let spans = exporter.get_finished_spans().expect("exported spans");
        let begin = spans
            .iter()
            .find(|span| span.name == "begin_event_write_transaction")
            .expect("begin_event_write_transaction exports its own datastore span");
        assert_eq!(
            attribute(begin, "error.type").as_deref(),
            Some("pool_timed_out")
        );
        assert_eq!(attribute(begin, "db.pool.role").as_deref(), Some("writer"));

        let persist = spans
            .iter()
            .find(|span| span.name == "persist_command_event")
            .expect("persist_command_event datastore span");
        assert_eq!(
            attribute(persist, "error.type").as_deref(),
            Some("ingest_internal")
        );
    }
}
