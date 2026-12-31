//! Operator commands: optional dual control for `Operators` actions.
//!
//! Every mutating action declares an [`ActionPolicy`]. A `Single` action runs
//! on one signer, as it always has. An `Operators` action runs directly only
//! in signer mode 1; in mode 2 its direct route answers 409
//! `dual_control_required` and the action runs only as a command here:
//! proposed by one explicit operator, approved by a second, executed in the
//! approving request. In mode 1 the proposal itself executes.
//!
//! The same handlers are mounted on the admin host (`/api/admin/v1/commands`)
//! and on the operator origin (`/operator/commands`); each mount
//! authenticates with its own NIP-98 check and passes the signer in. The
//! action and its receipt commit in one transaction
//! ([`CommandCompletion`]). An effect after commit (policy cache
//! invalidation, a members-only sweep, discovery publication) is recorded
//! with the receipt as `effects_pending` and cleared once it completes; a
//! replay returns the receipt and runs only an effect still outstanding,
//! re-evaluated against current state. A transfer's live membership-list
//! delivery is best effort and not persisted: the next fetch is correct.

mod deletion;
mod owner_grant;
mod rename;

use std::sync::Arc;

use axum::{
    body::Bytes,
    extract::{Path, RawQuery, State},
    http::{HeaderMap, StatusCode},
    Json,
};
use buzz_db::operator_commands::{
    CommandCompletion, CommandRefusal, NewCommand, OperatorCommand, Step,
};
use buzz_db::DbError;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::access::AccessSlot;
use crate::api::operator::{community_policy, membership_policy, nip_fi_allowlist, TransferIntent};
use crate::state::AppState;

type Error = (StatusCode, Json<Value>);

/// How many signers an action needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ActionPolicy {
    /// One signer in every mode.
    Single,
    /// One signer in mode 1; an approved command in mode 2.
    Operators,
}

/// Every mutating operator action: HTTP routes on the admin host and the
/// operator origin, command kinds, and the operator event privilege.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))] // Routes name only the gated actions.
pub(crate) enum Action {
    // Admin host.
    ReportResolve,
    ReportReopen,
    ReportCancel,
    FeedbackStatus,
    RosterUpsert,
    RosterRemove,
    MigrationWriteLimit,
    AgentRateTier,
    BackfillStart,
    BackfillPause,
    BackfillResume,
    BackfillRetry,
    BackfillValidate,
    MemberBan,
    MemberUnban,
    MemberTimeout,
    MemberUntimeout,
    EventDelete,
    // Operator origin.
    ProvisionCreateOnly,
    /// Legacy convergence provisioning with an initial owner: it may rotate
    /// an existing owner.
    ProvisionOwnerRotation,
    /// Legacy convergence provisioning without an owner.
    ProvisionLegacy,
    ListenerRegister,
    ListenerRemove,
    CommunityArchive,
    CommunityUnarchive,
    DeletionIntake,
    NipFiPolicy,
    NipFiAllowlist,
    MembershipPolicy,
    CommunityTransfer,
    InviteMint,
    MemberWrite,
    // Commands themselves and the actions only commands perform.
    CommandPropose,
    CommandApprove,
    CommandCancel,
    ServiceOperatorGrant,
    ServiceOperatorRevoke,
    SignerMode,
    CommunityDeletionApprove,
    UserDeletionApprove,
    /// The operator kind:9002 rename privilege.
    ChannelRename,
    /// Making a person a channel owner.
    ChannelOwnerGrant,
}

impl Action {
    /// The action's policy. Exhaustive: a new action must choose one.
    pub(crate) const fn policy(self) -> ActionPolicy {
        use Action::*;
        match self {
            RosterUpsert
            | RosterRemove
            | BackfillStart
            | ProvisionOwnerRotation
            | NipFiPolicy
            | NipFiAllowlist
            | MembershipPolicy
            | CommunityTransfer
            | ServiceOperatorGrant
            | ServiceOperatorRevoke
            | SignerMode
            | CommunityDeletionApprove
            | UserDeletionApprove
            | ChannelRename
            | ChannelOwnerGrant => ActionPolicy::Operators,
            ReportResolve | ReportReopen | ReportCancel | FeedbackStatus | MigrationWriteLimit
            | AgentRateTier | BackfillPause | BackfillResume | BackfillRetry | BackfillValidate
            | MemberBan | MemberUnban | MemberTimeout | MemberUntimeout | EventDelete
            | ProvisionCreateOnly | ProvisionLegacy | ListenerRegister | ListenerRemove
            | CommunityArchive | CommunityUnarchive | DeletionIntake | InviteMint | MemberWrite
            | CommandPropose | CommandApprove | CommandCancel => ActionPolicy::Single,
        }
    }
}

/// The message of every `dual_control_required` refusal.
pub(crate) const DUAL_CONTROL_REQUIRED: &str =
    "this relay requires two operators for this action: propose it as an operator command";

/// Refuse a direct `Operators` action in mode 2 with 409
/// `dual_control_required`. Mode 1, and every `Single` action, pass. This is
/// the early answer; each direct store write repeats the check under the mode
/// lock, so a mode raise committing after this read still refuses.
pub(crate) async fn require_single(state: &AppState, action: Action) -> Result<(), Error> {
    if action.policy() == ActionPolicy::Single {
        return Ok(());
    }
    let signers = state
        .db
        .control_plane()
        .operator_signer_mode()
        .await
        .map_err(|error| {
            tracing::error!(%error, "operator signer mode unavailable");
            refuse(
                StatusCode::SERVICE_UNAVAILABLE,
                "signer_mode_unavailable",
                "the operator signer mode could not be read",
            )
        })?;
    if signers > 1 {
        return Err(dual_control_required());
    }
    Ok(())
}

/// The 409 `dual_control_required` refusal: from [`require_single`], and for
/// [`DbError::DualControlRequired`], the same check repeated under the mode
/// lock inside a direct write's transaction.
pub(crate) fn dual_control_required() -> Error {
    refuse(
        StatusCode::CONFLICT,
        "dual_control_required",
        DUAL_CONTROL_REQUIRED,
    )
}

/// The command kinds, by wire name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    OperatorUpsert,
    OperatorRemove,
    ServiceOperatorGrant,
    ServiceOperatorRevoke,
    SignerMode,
    BackfillStart,
    NipFiPolicy,
    NipFiAllowlist,
    MembershipPolicy,
    CommunityTransfer,
    CommunityDeletionApprove,
    UserDeletionApprove,
    ChannelRename,
    ChannelOwnerGrant,
}

impl Kind {
    const ALL: [Kind; 14] = [
        Kind::OperatorUpsert,
        Kind::OperatorRemove,
        Kind::ServiceOperatorGrant,
        Kind::ServiceOperatorRevoke,
        Kind::SignerMode,
        Kind::BackfillStart,
        Kind::NipFiPolicy,
        Kind::NipFiAllowlist,
        Kind::MembershipPolicy,
        Kind::CommunityTransfer,
        Kind::CommunityDeletionApprove,
        Kind::UserDeletionApprove,
        Kind::ChannelRename,
        Kind::ChannelOwnerGrant,
    ];

    const fn as_str(self) -> &'static str {
        match self {
            Kind::OperatorUpsert => "operator_upsert",
            Kind::OperatorRemove => "operator_remove",
            Kind::ServiceOperatorGrant => "service_operator_grant",
            Kind::ServiceOperatorRevoke => "service_operator_revoke",
            Kind::SignerMode => "signer_mode",
            Kind::BackfillStart => "backfill_start",
            Kind::NipFiPolicy => "nip_fi_policy",
            Kind::NipFiAllowlist => "nip_fi_allowlist",
            Kind::MembershipPolicy => "membership_policy",
            Kind::CommunityTransfer => "community_transfer",
            Kind::CommunityDeletionApprove => "community_deletion_approve",
            Kind::UserDeletionApprove => "user_deletion_approve",
            Kind::ChannelRename => "channel_rename",
            Kind::ChannelOwnerGrant => "channel_owner_grant",
        }
    }

    fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == name)
    }

    /// The action a command of this kind performs.
    const fn action(self) -> Action {
        match self {
            Kind::OperatorUpsert => Action::RosterUpsert,
            Kind::OperatorRemove => Action::RosterRemove,
            Kind::ServiceOperatorGrant => Action::ServiceOperatorGrant,
            Kind::ServiceOperatorRevoke => Action::ServiceOperatorRevoke,
            Kind::SignerMode => Action::SignerMode,
            Kind::BackfillStart => Action::BackfillStart,
            Kind::NipFiPolicy => Action::NipFiPolicy,
            Kind::NipFiAllowlist => Action::NipFiAllowlist,
            Kind::MembershipPolicy => Action::MembershipPolicy,
            Kind::CommunityTransfer => Action::CommunityTransfer,
            Kind::CommunityDeletionApprove => Action::CommunityDeletionApprove,
            Kind::UserDeletionApprove => Action::UserDeletionApprove,
            Kind::ChannelRename => Action::ChannelRename,
            Kind::ChannelOwnerGrant => Action::ChannelOwnerGrant,
        }
    }
}

/// A refusal in the operator origin's flat envelope,
/// `{"error": "<message>", "code": "<code>"}`. The admin host nests it into
/// its own envelope (`admin::error::nested`).
pub(crate) fn refuse(status: StatusCode, code: &str, message: impl Into<String>) -> Error {
    (
        status,
        Json(json!({ "error": message.into(), "code": code })),
    )
}

fn bad_request(error: &str, message: impl Into<String>) -> Error {
    refuse(StatusCode::BAD_REQUEST, error, message)
}

fn not_found() -> Error {
    refuse(
        StatusCode::NOT_FOUND,
        "not_found",
        "no such operator command",
    )
}

fn internal() -> Error {
    refuse(
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_error",
        "request failed",
    )
}

/// The answer for a store error: a refused command step is a 409 with its
/// code, an unknown id a 404.
fn db_error(error: DbError) -> Error {
    match error {
        DbError::OperatorCommand(refusal) => {
            let code = match refusal {
                CommandRefusal::IdReused => "command_id_reused",
                CommandRefusal::Cancelled => "cancelled",
                CommandRefusal::Executed => "executed",
                CommandRefusal::SameSigner => "same_signer",
                CommandRefusal::NotQuiet => "not_quiet",
                CommandRefusal::Quorum => "quorum",
            };
            refuse(StatusCode::CONFLICT, code, refusal.to_string())
        }
        DbError::NotFound(_) => not_found(),
        DbError::LastOperator => refuse(
            StatusCode::CONFLICT,
            "last_operator",
            "operation would remove the last relay operator — add a replacement operator first",
        ),
        DbError::AccessDenied(message) => refuse(StatusCode::CONFLICT, "conflict", message),
        DbError::DualControlRequired => dual_control_required(),
        error => {
            tracing::error!(%error, "operator command store error");
            internal()
        }
    }
}

/// The signer may propose, approve or cancel: an explicit operator (config
/// key or `operator` roster row, no owner fallback) and not a service
/// operator.
async fn check_eligible(state: &AppState, pubkey: &[u8]) -> Result<(), Error> {
    let key: [u8; 32] = pubkey.try_into().map_err(|_| internal())?;
    let explicit = crate::api::admin::is_explicit_relay_operator(state, key)
        .await
        .map_err(|_| internal())?;
    let service = state
        .db
        .control_plane()
        .is_service_operator(pubkey)
        .await
        .map_err(db_error)?;
    if explicit && !service {
        Ok(())
    } else {
        Err(not_operator())
    }
}

fn not_operator() -> Error {
    refuse(
        StatusCode::FORBIDDEN,
        "not_operator",
        "operator commands need an explicit relay operator",
    )
}

fn proposer_ineligible() -> Error {
    refuse(
        StatusCode::CONFLICT,
        "proposer_ineligible",
        "the proposer is no longer an explicit relay operator; cancel this command",
    )
}

/// `RELAY_OPERATOR_PUBKEYS` as bytes, counted by the quorum check.
fn config_keys(state: &AppState) -> Vec<Vec<u8>> {
    state
        .config
        .relay_operator_pubkeys
        .iter()
        .filter_map(|key| hex::decode(key).ok())
        .collect()
}

/// Render a command for the API, reading the current signer mode and, for an
/// executed `nip_fi_policy`, the policy's live state.
async fn render_one(state: &AppState, command: &OperatorCommand) -> Value {
    let signers = state.db.control_plane().operator_signer_mode().await.ok();
    let live = match (Kind::parse(&command.kind), &command.receipt) {
        (Some(Kind::NipFiPolicy), Some(_)) => {
            let operator = hex::encode(&command.proposed_by);
            community_policy::live_readback(state, &command.intent, &operator).await
        }
        _ => None,
    };
    let target = deletion::pending_targets(state, &[command])
        .await
        .remove(&command.id);
    render(command, signers, live, target)
}

/// Render a command for the API. `receipt` is the result saved at execution
/// (history); `live`, when present, is the current state of what it changed.
fn render(
    command: &OperatorCommand,
    signers: Option<u8>,
    live: Option<Value>,
    target: Option<Value>,
) -> Value {
    let mut rendered = json!({
        "id": command.id,
        "kind": command.kind,
        "intent": command.intent,
        "target_community": command.target_community,
        "proposed_by": hex::encode(&command.proposed_by),
        "proposed_at": command.proposed_at,
        "approved_by": command.approved_by.as_deref().map(hex::encode),
        "approved_at": command.approved_at,
        "cancelled_by": command.cancelled_by.as_deref().map(hex::encode),
        "cancelled_at": command.cancelled_at,
        "executed_at": command.executed_at,
        "receipt": command.receipt,
        "effects_pending": command.effects_pending,
        "status": command.status().as_str(),
        "signers_required": signers,
        // What a pending deletion approval would delete; see
        // [`deletion::pending_targets`].
        "target": target,
    });
    if let Some(live) = live {
        rendered["live"] = live;
    }
    rendered
}

fn parse_id(id: &str) -> Result<Uuid, Error> {
    Uuid::parse_str(id).map_err(|_| not_found())
}

/// `GET {base}?status=pending`: pending commands, oldest first.
pub(crate) async fn list(
    state: &AppState,
    _signer: &nostr::PublicKey,
    query: Option<&str>,
) -> Result<Json<Value>, Error> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Query {
        status: Option<String>,
    }
    let query: Query = serde_urlencoded::from_str(query.unwrap_or_default())
        .map_err(|_| bad_request("invalid_request", "invalid query"))?;
    if query.status.as_deref().is_some_and(|s| s != "pending") {
        return Err(bad_request("invalid_request", "status must be pending"));
    }
    let cp = state.db.control_plane();
    let signers = cp.operator_signer_mode().await.map_err(db_error)?;
    let pending = cp
        .list_pending_operator_commands()
        .await
        .map_err(db_error)?;
    let mut targets = deletion::pending_targets(state, &pending.iter().collect::<Vec<_>>()).await;
    // Pending commands have no receipt, so nothing live to read.
    let commands: Vec<Value> = pending
        .iter()
        .map(|command| render(command, Some(signers), None, targets.remove(&command.id)))
        .collect();
    Ok(Json(json!({ "signers": signers, "commands": commands })))
}

/// `GET {base}/{id}`.
pub(crate) async fn get(
    state: &AppState,
    _signer: &nostr::PublicKey,
    id: &str,
) -> Result<Json<Value>, Error> {
    let command = state
        .db
        .control_plane()
        .get_operator_command(parse_id(id)?)
        .await
        .map_err(db_error)?
        .ok_or_else(not_found)?;
    Ok(Json(render_one(state, &command).await))
}

/// `POST {base}/{id}/{action}`.
pub(crate) async fn act(
    state: &Arc<AppState>,
    signer: &nostr::PublicKey,
    id: &str,
    action: &str,
    body: &[u8],
) -> Result<Json<Value>, Error> {
    let id = parse_id(id)?;
    match action {
        "propose" => propose(state, signer, id, body).await,
        "approve" => approve(state, signer, id, body).await,
        "cancel" => cancel(state, signer, id, body).await,
        _ => Err(not_found()),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProposeBody {
    kind: String,
    intent: Value,
    #[serde(default)]
    event: Option<nostr::Event>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct ApproveBody {
    #[serde(default)]
    event: Option<nostr::Event>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct CancelBody {}

fn parse_body<T: serde::de::DeserializeOwned + Default>(body: &[u8]) -> Result<T, Error> {
    if body.is_empty() {
        return Ok(T::default());
    }
    serde_json::from_slice(body).map_err(|e| bad_request("invalid_request", e.to_string()))
}

async fn propose(
    state: &Arc<AppState>,
    signer: &nostr::PublicKey,
    id: Uuid,
    body: &[u8],
) -> Result<Json<Value>, Error> {
    let body: ProposeBody =
        serde_json::from_slice(body).map_err(|e| bad_request("invalid_request", e.to_string()))?;
    let kind = Kind::parse(&body.kind)
        .ok_or_else(|| bad_request("invalid_kind", format!("unknown kind {}", body.kind)))?;
    if body.event.is_some() && kind != Kind::ChannelRename {
        return Err(bad_request(
            "invalid_request",
            "only channel_rename carries an event",
        ));
    }
    let proposer = signer.to_bytes();
    check_eligible(state, &proposer).await?;
    // A retried rename or grant keeps its stored target: its community may
    // have been archived since, and the store refuses any other kind, intent
    // or proposer.
    let stored = match kind {
        Kind::ChannelRename | Kind::ChannelOwnerGrant => state
            .db
            .control_plane()
            .get_operator_command(id)
            .await
            .map_err(db_error)?,
        _ => None,
    };
    let target_community = match stored {
        Some(command) => command.target_community,
        None => validate_intent(state, kind, &body.intent).await?,
    };
    let step = state
        .db
        .control_plane()
        .propose_operator_command(NewCommand {
            id,
            kind: kind.as_str(),
            intent: &body.intent,
            target_community,
            proposed_by: &proposer,
        })
        .await
        .map_err(db_error)?;
    complete(state, kind, step, body.event.as_ref(), signer).await
}

async fn approve(
    state: &Arc<AppState>,
    signer: &nostr::PublicKey,
    id: Uuid,
    body: &[u8],
) -> Result<Json<Value>, Error> {
    let body: ApproveBody = parse_body(body)?;
    let approver = signer.to_bytes();
    check_eligible(state, &approver).await?;
    let cp = state.db.control_plane();
    let command = cp
        .get_operator_command(id)
        .await
        .map_err(db_error)?
        .ok_or_else(not_found)?;
    let kind = Kind::parse(&command.kind).ok_or_else(internal)?;
    if command.status() == buzz_db::operator_commands::CommandStatus::Pending {
        // Every signer's eligibility is current at execution: a proposal
        // whose author has left can only be cancelled. The early answer;
        // `execute` re-checks under the roster lock.
        check_eligible(state, &command.proposed_by)
            .await
            .map_err(|_| proposer_ineligible())?;
    }
    let step = cp
        .approve_operator_command(id, &approver)
        .await
        .map_err(db_error)?;
    complete(state, kind, step, body.event.as_ref(), signer).await
}

async fn cancel(
    state: &Arc<AppState>,
    signer: &nostr::PublicKey,
    id: Uuid,
    body: &[u8],
) -> Result<Json<Value>, Error> {
    let CancelBody {} = parse_body(body)?;
    let by = signer.to_bytes();
    check_eligible(state, &by).await?;
    let command = state
        .db
        .control_plane()
        .cancel_operator_command(id, &by)
        .await
        .map_err(db_error)?;
    Ok(Json(render_one(state, &command).await))
}

/// Finish a propose or approve step: execute a completed quorum, then run
/// its effects after commit. A replayed (already executed) command runs only
/// an effect still outstanding.
async fn complete(
    state: &Arc<AppState>,
    kind: Kind,
    step: Step,
    event: Option<&nostr::Event>,
    signer: &nostr::PublicKey,
) -> Result<Json<Value>, Error> {
    let command = match step {
        Step::Pending(command) => return Ok(Json(render_one(state, &command).await)),
        Step::Done(mut command) => {
            run_pending_effects(state, &mut command, true).await?;
            command
        }
        Step::Execute(completion) => {
            let (mut command, snapshot) = execute(state, kind, completion, event, signer).await?;
            if let (Kind::CommunityTransfer, Some(community)) = (kind, command.target_community) {
                crate::api::operator::deliver_membership_list(
                    state,
                    buzz_core::CommunityId::from_uuid(community),
                    snapshot,
                )
                .await;
            }
            run_pending_effects(state, &mut command, false).await?;
            command
        }
    };
    Ok(Json(render_one(state, &command).await))
}

/// Check an intent's shape before it is stored, and name its community.
async fn validate_intent(
    state: &AppState,
    kind: Kind,
    intent: &Value,
) -> Result<Option<Uuid>, Error> {
    let invalid = |message: &str| bad_request("invalid_intent", message);
    let pubkey_of = || {
        intent["pubkey"]
            .as_str()
            .filter(|key| key.len() == 64 && hex::decode(key).is_ok())
            .ok_or_else(|| invalid("pubkey must be a 64-char hex pubkey"))
    };
    let exact_keys = |keys: &[&str]| {
        intent.as_object().is_some_and(|object| {
            object.len() == keys.len() && keys.iter().all(|k| object.contains_key(*k))
        })
    };
    match kind {
        Kind::OperatorUpsert => {
            pubkey_of()?;
            if !exact_keys(&["pubkey", "role"])
                || !matches!(intent["role"].as_str(), Some("operator" | "moderator"))
            {
                return Err(invalid("role must be operator|moderator"));
            }
            Ok(None)
        }
        Kind::OperatorRemove | Kind::ServiceOperatorGrant | Kind::ServiceOperatorRevoke => {
            pubkey_of()?;
            if !exact_keys(&["pubkey"]) {
                return Err(invalid("intent takes only pubkey"));
            }
            Ok(None)
        }
        Kind::SignerMode => {
            if !exact_keys(&["signers"]) || !matches!(intent["signers"].as_u64(), Some(1 | 2)) {
                return Err(invalid("signers must be 1 or 2"));
            }
            Ok(None)
        }
        Kind::BackfillStart => {
            let valid = exact_keys(&["id"])
                && intent["id"]
                    .as_str()
                    .is_some_and(|id| buzz_db::backfill::BackfillId::new(id.to_owned()).is_ok());
            if !valid {
                return Err(invalid("id must be a backfill id"));
            }
            Ok(None)
        }
        Kind::NipFiPolicy => community_policy::command_target(intent)
            .map(|(id, _)| Some(id))
            .ok_or_else(|| invalid("intent must be a nip-fi-policy request body")),
        Kind::NipFiAllowlist => nip_fi_allowlist::command_target(intent)
            .map(|(id, _)| Some(id))
            .ok_or_else(|| invalid("intent must be a nip-fi-allowlist request body")),
        Kind::MembershipPolicy => membership_policy::command_target(intent)
            .map(Some)
            .ok_or_else(|| invalid("intent must be a membership-policy request body")),
        Kind::CommunityTransfer => {
            let body = serde_json::to_vec(intent).map_err(|_| internal())?;
            let transfer = TransferIntent::parse(&body)
                .map_err(|_| invalid("intent must be a transfer request body"))?;
            Ok(Some(*transfer.community.as_uuid()))
        }
        Kind::CommunityDeletionApprove | Kind::UserDeletionApprove => {
            let valid = exact_keys(&["request_id", "inventory_digest"])
                && intent["request_id"]
                    .as_str()
                    .is_some_and(|id| Uuid::parse_str(id).is_ok())
                && intent["inventory_digest"]
                    .as_str()
                    .is_some_and(|d| d.len() == 64 && hex::decode(d).is_ok());
            if !valid {
                return Err(invalid(
                    "intent takes request_id (uuid) and inventory_digest (hex64)",
                ));
            }
            Ok(None)
        }
        Kind::ChannelRename | Kind::ChannelOwnerGrant => {
            let channel_valid = intent["channel_id"]
                .as_str()
                .is_some_and(|id| Uuid::parse_str(id).is_ok());
            let (valid, keys) = if kind == Kind::ChannelRename {
                (
                    channel_valid
                        && exact_keys(&[
                            "community_host",
                            "channel_id",
                            "expected_name",
                            "new_name",
                        ])
                        && intent["expected_name"].is_string()
                        && intent["new_name"].is_string(),
                    "community_host, channel_id, expected_name and new_name",
                )
            } else {
                (
                    channel_valid && owner_grant::valid_intent(intent),
                    "community_host, channel_id, channel_name, pubkey and an optional reason",
                )
            };
            let Some(host) = intent["community_host"].as_str().filter(|_| valid) else {
                return Err(invalid(&format!("intent takes {keys}")));
            };
            // Resolve the host the way execution binds it, and require a
            // target: an untargeted command would escape the community purge.
            let host = buzz_core::tenant::normalize_host(host);
            let record = state
                .db
                .lookup_community_by_host(buzz_db::Scope::Fleet, &host)
                .await
                .map_err(db_error)?
                .ok_or_else(|| {
                    bad_request(
                        "unknown_community_host",
                        "no community is served at this host",
                    )
                })?;
            Ok(Some(*record.id.as_uuid()))
        }
    }
}

/// Run a completed command's action on its transaction and commit it with
/// the receipt. A refusal drops the completion: nothing commits and the
/// command stays pending. Returns the executed command and, for an ownership
/// transfer, the membership list to deliver.
async fn execute(
    state: &Arc<AppState>,
    kind: Kind,
    completion: Box<CommandCompletion>,
    event: Option<&nostr::Event>,
    signer: &nostr::PublicKey,
) -> Result<(OperatorCommand, Option<buzz_core::StoredEvent>), Error> {
    debug_assert_eq!(kind.action().policy(), ActionPolicy::Operators);
    let mut completion = completion;
    check_signers_still_eligible(state, &mut completion).await?;
    let intent = completion.command.intent.clone();
    let mut snapshot = None;
    let mut effects = None;
    let receipt = match kind {
        Kind::OperatorUpsert => roster_upsert(state, &mut completion, &intent).await?,
        Kind::OperatorRemove => roster_remove(state, &mut completion, &intent).await?,
        Kind::ServiceOperatorGrant => {
            let pubkey = intent_pubkey(&intent)?;
            // A config-backed key already has full operator access.
            reject_config_backed(state, &pubkey)?;
            let granted = completion
                .grant_service_operator(&pubkey, &config_keys(state))
                .await
                .map_err(|error| match error {
                    DbError::AccessDenied(message) => {
                        refuse(StatusCode::CONFLICT, "service_operator_conflict", message)
                    }
                    error => db_error(error),
                })?;
            json!({ "pubkey": hex::encode(&pubkey), "granted": granted })
        }
        Kind::ServiceOperatorRevoke => {
            let pubkey = intent_pubkey(&intent)?;
            let revoked = completion
                .revoke_service_operator(&pubkey)
                .await
                .map_err(db_error)?;
            json!({ "pubkey": hex::encode(&pubkey), "revoked": revoked })
        }
        Kind::SignerMode => {
            let signers = intent["signers"]
                .as_u64()
                .and_then(|s| u8::try_from(s).ok())
                .ok_or_else(internal)?;
            completion
                .set_signer_mode(signers, &config_keys(state))
                .await
                .map_err(db_error)?;
            json!({ "signers": signers })
        }
        Kind::BackfillStart => {
            let (done, receipt) =
                crate::api::admin::start_backfill_for_command(state, completion, &intent).await?;
            completion = done;
            receipt
        }
        Kind::NipFiPolicy => {
            let operator = hex::encode(&completion.command.proposed_by);
            let receipt =
                community_policy::execute_command(state, &mut completion, &intent, operator)
                    .await?;
            effects = Some(json!({ "effect": EFFECT_INVALIDATE_POLICY }));
            receipt
        }
        Kind::NipFiAllowlist => {
            let (receipt, switch) =
                nip_fi_allowlist::execute_command(state, &mut completion, &intent).await?;
            effects = Some(json!({
                "effect": EFFECT_ALLOWLIST,
                "enabled": switch.enabled,
                "retired": switch.retired.map(|r| json!({ "issuer": r.issuer, "through": r.through })),
            }));
            receipt
        }
        Kind::MembershipPolicy => {
            let (receipt, changed) =
                membership_policy::execute_command(state, &mut completion, &intent).await?;
            effects = Some(json!({ "effect": EFFECT_MEMBERSHIP, "changed": changed }));
            receipt
        }
        Kind::CommunityTransfer => {
            let (done, receipt, list) = transfer(state, completion, &intent).await?;
            completion = done;
            snapshot = list;
            receipt
        }
        Kind::CommunityDeletionApprove => {
            deletion::approve_community(state, &mut completion, &intent, signer).await?
        }
        Kind::UserDeletionApprove => {
            deletion::approve_user(state, &mut completion, &intent, signer).await?
        }
        Kind::ChannelRename => {
            let (done, receipt) = rename::rename(state, completion, &intent, event, signer).await?;
            completion = done;
            effects = Some(json!({ "effect": EFFECT_PUBLISH_DISCOVERY }));
            receipt
        }
        Kind::ChannelOwnerGrant => {
            let (done, receipt) = owner_grant::grant(state, completion, &intent).await?;
            completion = done;
            receipt
        }
    };
    let command = completion
        .finish_with_effects(&receipt, effects.as_ref())
        .await
        .map_err(db_error)?;
    Ok((command, snapshot))
}

/// Re-check, inside the completion and under the roster lock, that every
/// signer is still an eligible operator: the request-level checks read the
/// roster before the command row was locked, and a removal or service grant
/// may have committed since.
pub(crate) async fn check_signers_still_eligible(
    state: &AppState,
    completion: &mut CommandCompletion,
) -> Result<(), Error> {
    let keys = config_keys(state);
    let proposer = completion.command.proposed_by.clone();
    if !completion
        .signer_eligible(&proposer, &keys)
        .await
        .map_err(db_error)?
    {
        return Err(proposer_ineligible());
    }
    if let Some(approver) = completion.command.approved_by.clone() {
        if !completion
            .signer_eligible(&approver, &keys)
            .await
            .map_err(db_error)?
        {
            return Err(not_operator());
        }
    }
    Ok(())
}

/// `effects_pending` names: drop the community's cached policy.
const EFFECT_INVALIDATE_POLICY: &str = "invalidate_policy_cache";
/// Drop the cached policy when `changed`, and while the community is still
/// members-only, this pod's live non-member sockets.
const EFFECT_MEMBERSHIP: &str = "membership_policy";
/// Trace the allowlist switch and close a retired issuer's sockets.
const EFFECT_ALLOWLIST: &str = "nip_fi_allowlist";
/// Publish the renamed channel's discovery events.
const EFFECT_PUBLISH_DISCOVERY: &str = "publish_discovery";

/// Run an executed command's outstanding effect, then clear it. A failed
/// effect stays outstanding for the next replay. On `replay`, the effect is
/// re-evaluated against current state: a members-only sweep whose policy
/// has since reopened is superseded and only cleared.
async fn run_pending_effects(
    state: &Arc<AppState>,
    command: &mut OperatorCommand,
    replay: bool,
) -> Result<(), Error> {
    let (Some(effects), Some(receipt)) = (&command.effects_pending, &command.receipt) else {
        return Ok(());
    };
    let done = match effects["effect"].as_str() {
        Some(EFFECT_INVALIDATE_POLICY) => {
            if let Some((id, host)) = community_policy::command_target(&command.intent) {
                community_policy::after_commit(state, id, &host);
            }
            true
        }
        Some(EFFECT_MEMBERSHIP) => {
            let changed = effects["changed"].as_bool().unwrap_or(true);
            membership_policy::after_commit(state, receipt, changed, replay).await?;
            true
        }
        Some(EFFECT_ALLOWLIST) => {
            let Some((_, host)) = nip_fi_allowlist::command_target(&command.intent) else {
                return Err(internal());
            };
            let retired = effects["retired"].as_object().and_then(|r| {
                Some(buzz_db::nip_fi_virtual::RetiredIssuer {
                    issuer: r.get("issuer")?.as_str()?.to_owned(),
                    through: r.get("through")?.as_i64()?,
                })
            });
            let switch = buzz_db::nip_fi_virtual::AllowlistSwitch {
                enabled: effects["enabled"].as_bool().ok_or_else(internal)?,
                retired,
            };
            nip_fi_allowlist::after_commit(state, &host, &switch, !replay);
            true
        }
        Some(EFFECT_PUBLISH_DISCOVERY) => rename::after_commit(state, receipt).await,
        other => {
            tracing::error!(command = %command.id, effect = ?other, "unknown pending effect");
            false
        }
    };
    if done {
        state
            .db
            .control_plane()
            .clear_operator_command_effects(command.id)
            .await
            .map_err(db_error)?;
        command.effects_pending = None;
    }
    Ok(())
}

fn intent_pubkey(intent: &Value) -> Result<Vec<u8>, Error> {
    intent["pubkey"]
        .as_str()
        .and_then(|key| hex::decode(key).ok())
        .filter(|key| key.len() == 32)
        .ok_or_else(|| bad_request("invalid_intent", "pubkey must be a 64-char hex pubkey"))
}

/// Refuse a roster change to a config-backed key, as the direct routes do.
fn reject_config_backed(state: &AppState, pubkey: &[u8]) -> Result<(), Error> {
    if crate::api::admin::is_config_backed_pubkey(&state.config, &hex::encode(pubkey)) {
        return Err(refuse(
            StatusCode::CONFLICT,
            "config_backed",
            "pubkey is backed by config (RELAY_OPERATOR_PUBKEYS or owner fallback) — immutable through the API",
        ));
    }
    Ok(())
}

async fn roster_upsert(
    state: &AppState,
    completion: &mut CommandCompletion,
    intent: &Value,
) -> Result<Value, Error> {
    let pubkey = intent_pubkey(intent)?;
    reject_config_backed(state, &pubkey)?;
    let role = intent["role"].as_str().ok_or_else(internal)?;
    completion
        .upsert_operator(
            &pubkey,
            role,
            crate::api::admin::config_operator_exists(&state.config),
            &config_keys(state),
        )
        .await
        .map_err(db_error)?;
    // The `/operators` entry shape the direct PUT answers.
    Ok(json!({
        "pubkey": hex::encode(&pubkey),
        "effectiveRole": role,
        "sources": ["db"],
    }))
}

async fn roster_remove(
    state: &AppState,
    completion: &mut CommandCompletion,
    intent: &Value,
) -> Result<Value, Error> {
    let pubkey = intent_pubkey(intent)?;
    reject_config_backed(state, &pubkey)?;
    let removed = completion
        .remove_operator(
            &pubkey,
            crate::api::admin::config_operator_exists(&state.config),
            &config_keys(state),
        )
        .await
        .map_err(db_error)?;
    if !removed {
        return Err(refuse(
            StatusCode::NOT_FOUND,
            "not_found",
            "no roster row for this pubkey",
        ));
    }
    Ok(json!({ "deleted": hex::encode(&pubkey) }))
}

type TransferDone = (
    Box<CommandCompletion>,
    Value,
    Option<buzz_core::StoredEvent>,
);

/// The `community_transfer` command: today's transfer body as `intent`.
async fn transfer(
    state: &AppState,
    completion: Box<CommandCompletion>,
    intent: &Value,
) -> Result<TransferDone, Error> {
    let body = serde_json::to_vec(intent).map_err(|_| internal())?;
    let request = TransferIntent::parse(&body)?;
    let CommandCompletion {
        tx,
        command,
        signers,
    } = *completion;
    let (tx, write) = state
        .db
        .transfer_ownership_in_transaction(
            tx,
            buzz_db::Scope::Home(request.community),
            &request.new_owner_pubkey,
            &request.expected_owner_pubkey,
            &state.relay_keypair,
        )
        .await
        .map_err(|error| {
            tracing::error!(%error, "transfer ownership command failed");
            internal()
        })?;
    let receipt = request.response(write.outcome)?;
    Ok((
        Box::new(CommandCompletion {
            tx,
            command,
            signers,
        }),
        receipt,
        write.snapshot,
    ))
}

// ── Operator-origin mount: `/operator/commands` ─────────────────────────────

const OPERATOR_BASE: &str = "/operator/commands";

async fn operator_signer(
    state: &Arc<AppState>,
    slot: &AccessSlot,
    headers: &HeaderMap,
    method: &str,
    path: &str,
    query: Option<&str>,
    body: Option<&[u8]>,
) -> Result<nostr::PublicKey, Error> {
    crate::api::operator::authorize_operator_request(
        state, slot, headers, method, path, query, body,
    )
    .await
    .map(|operator| operator.pubkey())
}

/// `GET /operator/commands?status=pending`.
pub async fn operator_list(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Result<Json<Value>, Error> {
    let signer = operator_signer(
        &state,
        &slot,
        &headers,
        "GET",
        OPERATOR_BASE,
        query.as_deref(),
        None,
    )
    .await?;
    list(&state, &signer, query.as_deref()).await
}

/// `GET /operator/commands/{id}`.
pub async fn operator_get(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, Error> {
    let path = format!("{OPERATOR_BASE}/{id}");
    let signer = operator_signer(&state, &slot, &headers, "GET", &path, None, None).await?;
    get(&state, &signer, &id).await
}

/// `POST /operator/commands/{id}/{propose|approve|cancel}`.
pub async fn operator_act(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    Path((id, action)): Path<(String, String)>,
    body: Bytes,
) -> Result<Json<Value>, Error> {
    let path = format!("{OPERATOR_BASE}/{id}/{action}");
    let signer = operator_signer(&state, &slot, &headers, "POST", &path, None, Some(&body)).await?;
    act(&state, &signer, &id, &action, &body).await
}

#[cfg(test)]
mod policy_tests;

#[cfg(test)]
mod postgres_tests;
