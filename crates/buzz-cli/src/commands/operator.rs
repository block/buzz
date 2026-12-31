//! `buzz operator`: relay operator commands under dual control, plus the
//! direct data backfill controls.
//!
//! Every call is one NIP-98 signed request with no automatic retry. Commands
//! are addressed by a caller-chosen UUID, so re-running a propose with the
//! same `--id` replays the stored command instead of acting twice.
//!
//! The base comes from `--origin` and `--api`:
//! - `--api operator` (default): `{origin}/operator/commands`, where `origin`
//!   is the relay's `RELAY_OPERATOR_API_ORIGIN`.
//! - `--api admin`: `{origin}/api/admin/v1/commands`, where `origin` is the
//!   relay's `BUZZ_ADMIN_HOST`. Backfill controls need this API.
use std::{path::PathBuf, time::Duration};

use clap::{Args, Subcommand, ValueEnum};
use reqwest::{Method, StatusCode};
use serde_json::{json, Value};
use url::Url;
use uuid::Uuid;

use crate::{credentials::Credentials, error::CliError};

const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const MAX_REQUEST_FILE_BYTES: u64 = 64 * 1024;

/// Relay operator commands (dual control) and data backfill controls.
#[derive(Debug, Args)]
pub struct OperatorCmd {
    /// Base origin without a path: the relay's RELAY_OPERATOR_API_ORIGIN for
    /// `--api operator`, or its BUZZ_ADMIN_HOST (with scheme) for `--api admin`.
    #[arg(long, env = "BUZZ_OPERATOR_ORIGIN")]
    origin: String,
    /// Which mount to call: `/operator/commands` or `/api/admin/v1/commands`.
    #[arg(long, value_enum, default_value = "operator")]
    api: Api,
    #[command(subcommand)]
    command: OperatorSub,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Api {
    Operator,
    Admin,
}

#[derive(Debug, Subcommand)]
enum OperatorSub {
    /// Propose a command. With one signer it runs now; with two it waits for
    /// another operator's approval.
    Propose(Propose),
    /// Approve and run another operator's pending command.
    Approve { id: Uuid },
    /// Cancel a pending command.
    Cancel { id: Uuid },
    /// Print one command.
    Show { id: Uuid },
    /// Print the pending commands, oldest first, and the signer mode.
    List,
    /// Inspect and control data backfills (admin API only). Start one with
    /// `propose backfill-start`.
    #[command(subcommand)]
    Backfill(BackfillSub),
    /// Read NIP-FI policy state (operator API only). Change it with
    /// `propose nip-fi-policy`.
    #[command(subcommand)]
    NipFiPolicy(NipFiPolicySub),
    /// Read a community's membership policy (operator API only). Change it
    /// with `propose membership-policy`.
    #[command(subcommand)]
    MembershipPolicy(MembershipPolicySub),
}

#[derive(Debug, Subcommand)]
enum NipFiPolicySub {
    /// Print one policy operation's receipt (exit 0 applied, 10 pending,
    /// 11 superseded, 12 unavailable), or a community's current policy.
    Status {
        /// The policy operation to read.
        #[arg(long, conflicts_with_all = ["community_id", "host"], required_unless_present = "community_id")]
        operation_id: Option<Uuid>,
        /// The community whose current policy to read; needs --host.
        #[arg(long, requires = "host")]
        community_id: Option<Uuid>,
        /// The community's canonical host, without a port.
        #[arg(long, requires = "community_id")]
        host: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum MembershipPolicySub {
    /// Print a community's stored and effective membership requirement.
    Status {
        #[arg(long)]
        community_id: Uuid,
        #[arg(long)]
        host: String,
    },
}

#[derive(Debug, Args)]
struct Propose {
    /// Command ID. Reuse the printed one to retry after a lost response; a
    /// new one is generated when omitted.
    #[arg(long, global = true)]
    id: Option<Uuid>,
    #[command(subcommand)]
    kind: ProposeKind,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Role {
    Operator,
    Moderator,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Toggle {
    Enable,
    Disable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Membership {
    /// Admit only roster members, and drop live non-member sessions.
    Close,
    /// Admit anyone the deployment admits.
    Open,
}

#[derive(Debug, Subcommand)]
enum ProposeKind {
    /// Add or change a relay operator roster entry.
    OperatorUpsert {
        #[arg(long)]
        pubkey: String,
        #[arg(long, value_enum)]
        role: Role,
    },
    /// Remove a relay operator roster entry.
    OperatorRemove {
        #[arg(long)]
        pubkey: String,
    },
    /// Grant service operator status.
    ServiceOperatorGrant {
        #[arg(long)]
        pubkey: String,
    },
    /// Revoke service operator status.
    ServiceOperatorRevoke {
        #[arg(long)]
        pubkey: String,
    },
    /// Require one or two operator signers per command.
    SignerMode {
        #[arg(long, value_parser = clap::value_parser!(u8).range(1..=2))]
        signers: u8,
    },
    /// Capture a data backfill's bound and begin execution.
    BackfillStart {
        /// Stable backfill ID.
        backfill_id: String,
    },
    /// Apply a saved NIP-FI policy request (the operator API body, verbatim).
    NipFiPolicy {
        #[arg(value_enum)]
        action: Toggle,
        /// Saved request JSON; its `requires_nip_fi` must match the action.
        #[arg(long)]
        request: PathBuf,
    },
    /// Turn a community's NIP-FI Nostr issuer allowlist on or off.
    NipFiAllowlist {
        #[arg(value_enum)]
        action: Toggle,
        #[arg(long)]
        community_id: Uuid,
        #[arg(long)]
        host: String,
    },
    /// Open or close a community to non-members.
    MembershipPolicy {
        #[arg(value_enum)]
        action: Membership,
        #[arg(long)]
        community_id: Uuid,
        #[arg(long)]
        host: String,
    },
    /// Transfer a community to a new owner.
    CommunityTransfer {
        #[arg(long)]
        community_id: Uuid,
        #[arg(long)]
        new_owner_pubkey: String,
        #[arg(long)]
        expected_owner_pubkey: String,
    },
    /// Approve a whole-community deletion request.
    CommunityDeletionApprove {
        #[arg(long)]
        request_id: Uuid,
        #[arg(long)]
        inventory_digest: String,
    },
    /// Approve a user deletion request.
    UserDeletionApprove {
        #[arg(long)]
        request_id: Uuid,
        #[arg(long)]
        inventory_digest: String,
    },
    /// Rename a channel. The signer that completes it signs the kind:9002.
    ChannelRename {
        #[arg(long)]
        community_host: String,
        #[arg(long)]
        channel_id: Uuid,
        #[arg(long)]
        expected_name: String,
        #[arg(long)]
        new_name: String,
    },
    /// Make a person an owner of a channel. Give both the channel's ID and
    /// its current name: the relay refuses the grant if the channel no
    /// longer has that name when the command runs.
    ChannelOwnerGrant {
        #[arg(long)]
        community_host: String,
        #[arg(long)]
        channel_id: Uuid,
        #[arg(long)]
        channel_name: String,
        /// The person to make owner.
        #[arg(long)]
        pubkey: String,
        /// Public reason, shown in the channel notice.
        #[arg(long)]
        reason: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum BackfillSub {
    /// Print every backfill.
    List,
    /// Print one backfill.
    Show { id: String },
    /// Stop execution, keeping progress.
    Pause(Control),
    /// Continue a paused backfill.
    Resume(Control),
    /// Leave `blocked` or `failed` with fresh attempt accounting.
    Retry(Control),
    /// Run read-only validation and record its outcome.
    Validate(Control),
}

#[derive(Debug, Args)]
struct Control {
    /// Stable backfill ID.
    id: String,
    /// Request ID. Reuse the printed one to recover a lost response; a new
    /// one is generated when omitted.
    #[arg(long)]
    request_id: Option<Uuid>,
}

pub async fn dispatch(cmd: OperatorCmd, credentials: &Credentials) -> Result<(), CliError> {
    let api = Origin::new(&cmd.origin, cmd.api)?;
    match cmd.command {
        OperatorSub::Propose(propose) => {
            let id = propose.id.unwrap_or_else(Uuid::new_v4);
            ensure(!id.is_nil(), "--id must not be nil")?;
            let (kind, intent) = intent(&propose.kind)?;
            let mut body = json!({ "kind": kind, "intent": intent });
            if kind == "channel_rename" {
                body["event"] = rename_event(credentials, &intent).await?;
            }
            // Printed before sending, so a lost response can be retried.
            eprintln!("command id: {id}");
            let value = api
                .call(
                    credentials,
                    &api.command(Some(id), Some("propose"))?,
                    Some(body),
                    id,
                )
                .await?;
            conclude_command(id, value)
        }
        OperatorSub::Approve { id } => {
            let url = api.command(Some(id), None)?;
            let command = api.call(credentials, &url, None, id).await?;
            let mut body = json!({});
            if command["kind"] == "channel_rename" {
                body["event"] = rename_event(credentials, &command["intent"]).await?;
            }
            let value = api
                .call(
                    credentials,
                    &api.command(Some(id), Some("approve"))?,
                    Some(body),
                    id,
                )
                .await?;
            conclude_command(id, value)
        }
        OperatorSub::Cancel { id } => print(
            api.call(
                credentials,
                &api.command(Some(id), Some("cancel"))?,
                Some(json!({})),
                id,
            )
            .await?,
        ),
        OperatorSub::Show { id } => print(
            api.call(credentials, &api.command(Some(id), None)?, None, id)
                .await?,
        ),
        OperatorSub::List => {
            let mut url = api.command(None, None)?;
            url.query_pairs_mut().append_pair("status", "pending");
            print(api.call(credentials, &url, None, Uuid::nil()).await?)
        }
        OperatorSub::Backfill(sub) => {
            ensure(api.api == Api::Admin, "backfill controls need --api admin")?;
            backfill(&api, credentials, sub).await
        }
        OperatorSub::NipFiPolicy(NipFiPolicySub::Status {
            operation_id,
            community_id,
            host,
        }) => {
            ensure(api.api == Api::Operator, "policy reads need --api operator")?;
            let target = match (operation_id, community_id, host) {
                (Some(id), None, None) => PolicyTarget::Operation(id),
                (None, Some(id), Some(host)) => PolicyTarget::Community(id, host),
                _ => {
                    return Err(CliError::Usage(
                        "status needs --operation-id, or --community-id and --host".into(),
                    ))
                }
            };
            let url = api.nip_fi_status(&target)?;
            let value = api.call(credentials, &url, None, Uuid::nil()).await?;
            let code = nip_fi_status_code(&value, &target, &credentials.public_key().to_hex())?;
            print(value)?;
            exit_with(code)
        }
        OperatorSub::MembershipPolicy(MembershipPolicySub::Status { community_id, host }) => {
            ensure(api.api == Api::Operator, "policy reads need --api operator")?;
            let url = api.membership_status(community_id, &host)?;
            let value = api.call(credentials, &url, None, Uuid::nil()).await?;
            ensure_membership_status(&value, community_id, &host)?;
            print(value)
        }
    }
}

/// What a NIP-FI status read addresses.
enum PolicyTarget {
    Operation(Uuid),
    Community(Uuid, String),
}

/// The exit code for a NIP-FI status answer, after checking it answers the
/// request: an operation receipt maps its state to 0 (applied), 10 (pending),
/// 11 (superseded) or 12 (unavailable); a current-policy read is 0.
fn nip_fi_status_code(
    value: &Value,
    target: &PolicyTarget,
    operator: &str,
) -> Result<i32, CliError> {
    let invalid = |what: &str| CliError::Protocol(format!("unconfirmed: invalid {what}"));
    match target {
        PolicyTarget::Operation(id) => {
            let receipt = &value["receipt"];
            if receipt["operation_id"].as_str() != Some(id.to_string().as_str())
                || receipt["operator_pubkey"].as_str() != Some(operator)
                || !receipt["policy_generation"].as_i64().is_some_and(|g| g > 0)
                || !receipt["requires_nip_fi"].is_boolean()
            {
                return Err(invalid("policy receipt"));
            }
            match (
                receipt["state"].as_str(),
                receipt["requires_nip_fi"].as_bool(),
            ) {
                (Some("applied"), Some(false)) => Ok(0),
                (Some("pending"), Some(true)) => Ok(10),
                (Some("superseded"), _) => Ok(11),
                (Some("unavailable"), _) => Ok(12),
                _ => Err(invalid("policy state")),
            }
        }
        PolicyTarget::Community(id, host) => {
            if value["community_id"].as_str() != Some(id.to_string().as_str())
                || value["expected_host"].as_str() != Some(host.as_str())
                || !value["expected_policy_generation"]
                    .as_i64()
                    .is_some_and(|g| g >= 0)
                || !value["expected_requires_nip_fi"].is_boolean()
            {
                return Err(invalid("current policy"));
            }
            Ok(0)
        }
    }
}

fn ensure_membership_status(value: &Value, id: Uuid, host: &str) -> Result<(), CliError> {
    if value["community_id"].as_str() == Some(id.to_string().as_str())
        && value["expected_host"].as_str() == Some(host)
        && value["require_relay_membership"].is_boolean()
        && value["effective_require_relay_membership"].is_boolean()
    {
        Ok(())
    } else {
        Err(CliError::Protocol(
            "unconfirmed: invalid membership policy response".into(),
        ))
    }
}

/// End the process with a policy state code; 0 returns normally.
fn exit_with(code: i32) -> Result<(), CliError> {
    if code != 0 {
        use std::io::Write;
        let _ = std::io::stdout().flush();
        std::process::exit(code);
    }
    Ok(())
}

/// The command kind and intent JSON for a propose subcommand.
fn intent(kind: &ProposeKind) -> Result<(&'static str, Value), CliError> {
    Ok(match kind {
        ProposeKind::OperatorUpsert { pubkey, role } => (
            "operator_upsert",
            json!({ "pubkey": hex64(pubkey)?, "role": match role {
                Role::Operator => "operator",
                Role::Moderator => "moderator",
            }}),
        ),
        ProposeKind::OperatorRemove { pubkey } => {
            ("operator_remove", json!({ "pubkey": hex64(pubkey)? }))
        }
        ProposeKind::ServiceOperatorGrant { pubkey } => (
            "service_operator_grant",
            json!({ "pubkey": hex64(pubkey)? }),
        ),
        ProposeKind::ServiceOperatorRevoke { pubkey } => (
            "service_operator_revoke",
            json!({ "pubkey": hex64(pubkey)? }),
        ),
        ProposeKind::SignerMode { signers } => ("signer_mode", json!({ "signers": signers })),
        ProposeKind::BackfillStart { backfill_id } => {
            backfill_id_ok(backfill_id)?;
            ("backfill_start", json!({ "id": backfill_id }))
        }
        ProposeKind::NipFiPolicy { action, request } => (
            "nip_fi_policy",
            nip_fi_request(&read_request(request)?, *action)?,
        ),
        ProposeKind::NipFiAllowlist {
            action,
            community_id,
            host,
        } => {
            ensure(!community_id.is_nil(), "--community-id must not be nil")?;
            canonical_host(host)?;
            (
                "nip_fi_allowlist",
                json!({
                    "community_id": community_id,
                    "expected_host": host,
                    "enabled": *action == Toggle::Enable,
                }),
            )
        }
        ProposeKind::MembershipPolicy {
            action,
            community_id,
            host,
        } => {
            ensure(!community_id.is_nil(), "--community-id must not be nil")?;
            canonical_host(host)?;
            (
                "membership_policy",
                json!({
                    "community_id": community_id,
                    "expected_host": host,
                    "require_relay_membership": *action == Membership::Close,
                }),
            )
        }
        ProposeKind::CommunityTransfer {
            community_id,
            new_owner_pubkey,
            expected_owner_pubkey,
        } => {
            ensure(!community_id.is_nil(), "--community-id must not be nil")?;
            (
                "community_transfer",
                json!({
                    "community_id": community_id,
                    "new_owner_pubkey": hex64(new_owner_pubkey)?,
                    "expected_owner_pubkey": hex64(expected_owner_pubkey)?,
                }),
            )
        }
        ProposeKind::CommunityDeletionApprove {
            request_id,
            inventory_digest,
        } => (
            "community_deletion_approve",
            json!({ "request_id": request_id, "inventory_digest": hex64(inventory_digest)? }),
        ),
        ProposeKind::UserDeletionApprove {
            request_id,
            inventory_digest,
        } => (
            "user_deletion_approve",
            json!({ "request_id": request_id, "inventory_digest": hex64(inventory_digest)? }),
        ),
        ProposeKind::ChannelRename {
            community_host,
            channel_id,
            expected_name,
            new_name,
        } => {
            canonical_host(community_host)?;
            ensure(!channel_id.is_nil(), "--channel-id must not be nil")?;
            (
                "channel_rename",
                json!({
                    "community_host": community_host,
                    "channel_id": channel_id,
                    "expected_name": expected_name,
                    "new_name": new_name,
                }),
            )
        }
        ProposeKind::ChannelOwnerGrant {
            community_host,
            channel_id,
            channel_name,
            pubkey,
            reason,
        } => {
            canonical_host(community_host)?;
            ensure(!channel_id.is_nil(), "--channel-id must not be nil")?;
            let mut intent = json!({
                "community_host": community_host,
                "channel_id": channel_id,
                "channel_name": channel_name,
                "pubkey": hex64(pubkey)?,
            });
            if let Some(reason) = reason {
                intent["reason"] = json!(reason);
            }
            ("channel_owner_grant", intent)
        }
    })
}

/// The signed kind:9002 that sets exactly the rename intent's new name.
async fn rename_event(credentials: &Credentials, intent: &Value) -> Result<Value, CliError> {
    let channel = intent["channel_id"]
        .as_str()
        .and_then(|id| Uuid::parse_str(id).ok());
    let (Some(channel), Some(name)) = (channel, intent["new_name"].as_str()) else {
        return Err(CliError::Protocol("invalid channel_rename intent".into()));
    };
    let builder = buzz_sdk::build_update_channel(
        channel,
        Some(name),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .map_err(|e| CliError::Usage(format!("invalid rename: {e}")))?;
    let event = credentials.sign(builder).await?;
    serde_json::from_str(&nostr::JsonUtil::as_json(&event))
        .map_err(|e| CliError::Other(format!("event serialization failed: {e}")))
}

async fn backfill(
    api: &Origin,
    credentials: &Credentials,
    sub: BackfillSub,
) -> Result<(), CliError> {
    let (id, action, control) = match &sub {
        BackfillSub::List => (None, None, None),
        BackfillSub::Show { id } => (Some(id), None, None),
        BackfillSub::Pause(c) => (Some(&c.id), Some("pause"), Some(c)),
        BackfillSub::Resume(c) => (Some(&c.id), Some("resume"), Some(c)),
        BackfillSub::Retry(c) => (Some(&c.id), Some("retry"), Some(c)),
        BackfillSub::Validate(c) => (Some(&c.id), Some("validate"), Some(c)),
    };
    let url = api.backfill(id.map(String::as_str), action)?;
    let request_id = control.map(|c| c.request_id.unwrap_or_else(Uuid::new_v4));
    let body = match request_id {
        Some(request_id) => {
            ensure(!request_id.is_nil(), "--request-id must not be nil")?;
            eprintln!("request_id: {request_id}");
            Some(json!({ "requestId": request_id }))
        }
        None => None,
    };
    let (status, value) = signed_exchange(credentials, &url, body)
        .await
        .map_err(|e| match request_id {
            Some(id) => unconfirmed(e, &format!("--request-id {id}")),
            None => e,
        })?;
    // A non-JSON control answer carries no request ID, so it concludes as
    // delivery unknown; a non-JSON read error keeps its status.
    let value = match (value, request_id) {
        (Some(value), _) => value,
        (None, Some(_)) => Value::Null,
        (None, None) if !status.is_success() => return Err(command_error(status, None)),
        (None, None) => {
            return Err(CliError::Protocol(format!(
                "invalid JSON response (HTTP {})",
                status.as_u16()
            )))
        }
    };
    let (shown, concluded) = backfill_report(status, value, request_id);
    if let Some(value) = shown {
        print(value)?;
    }
    concluded
}

/// What a backfill answer prints and how the command ends. A control answer
/// whose request ID matches carries the backfill's current state, so it prints
/// on every outcome, conflicts and failed validations included.
fn backfill_report(
    status: StatusCode,
    value: Value,
    request_id: Option<Uuid>,
) -> (Option<Value>, Result<(), CliError>) {
    let concluded = conclude_backfill(status, &value, request_id);
    let shown = match &concluded {
        Ok(()) => true,
        Err(CliError::DeliveryUnknown(_)) => false,
        Err(_) => request_id.is_some(),
    };
    (shown.then_some(value), concluded)
}

/// Print a propose or approve answer. Executed is not successful: an
/// executed `backfill_start` exits as its backfill answer would, nonzero
/// with the diagnostic when the start failed.
fn conclude_command(id: Uuid, value: Value) -> Result<(), CliError> {
    let start = (value["status"] == "executed" && value["kind"] == "backfill_start")
        .then(|| value["receipt"].clone());
    print(value)?;
    match start {
        Some(receipt) => conclude_backfill(StatusCode::OK, &receipt, Some(id)),
        None => Ok(()),
    }
}

/// Accept a backfill answer, or report why it is not a clean one.
fn conclude_backfill(
    status: StatusCode,
    value: &Value,
    request_id: Option<Uuid>,
) -> Result<(), CliError> {
    let code = value["error"]["code"].as_str();
    if let Some(request_id) = request_id {
        let typed = value["requestId"].as_str() == Some(request_id.to_string().as_str())
            && value["outcome"].is_string();
        if !typed {
            return Err(CliError::DeliveryUnknown(format!(
                "HTTP {} ({}); retry with --request-id {request_id}",
                status.as_u16(),
                known_backfill_code(code)
            )));
        }
        return match value["outcome"].as_str() {
            Some("applied" | "unchanged" | "success") => Ok(()),
            Some("reused") => Err(CliError::Conflict(format!(
                "request_id {request_id} belongs to another actor, action or backfill; use a new --request-id"
            ))),
            // The diagnostic is JSON-quoted, so relay text cannot drive the
            // terminal.
            Some(outcome) => Err(CliError::Conflict(match value["detail"].as_str() {
                Some(detail) => format!("outcome: {outcome}: {}", Value::from(detail)),
                None => format!("outcome: {outcome}"),
            })),
            None => unreachable!("typed above"),
        };
    }
    match (status.is_success(), code) {
        (true, None) => Ok(()),
        (_, Some("backfill_not_found")) => Err(CliError::NotFound("backfill_not_found".into())),
        _ => Err(CliError::Relay {
            status: status.as_u16(),
            body: known_backfill_code(code).into(),
        }),
    }
}

/// A machine-readable backfill error code, without echoing other text.
fn known_backfill_code(code: Option<&str>) -> &'static str {
    match code {
        Some("invalid_request") => "invalid_request",
        Some("backfill_not_found") => "backfill_not_found",
        Some("backfill_conflict") => "backfill_conflict",
        Some("request_id_reused") => "request_id_reused",
        Some("backfills_unavailable") => "backfills_unavailable",
        Some("unauthorized") => "unauthorized",
        Some("forbidden") => "forbidden",
        Some(_) => "unrecognized error code",
        None => "no error code",
    }
}

/// A validated base origin and the mount to call on it.
struct Origin {
    base: Url,
    api: Api,
}

impl Origin {
    fn new(origin: &str, api: Api) -> Result<Self, CliError> {
        let base =
            Url::parse(origin).map_err(|e| CliError::Usage(format!("invalid --origin: {e}")))?;
        ensure(
            matches!(base.scheme(), "http" | "https")
                && base.host_str().is_some()
                && base.username().is_empty()
                && base.password().is_none()
                && base.path() == "/"
                && base.query().is_none()
                && base.fragment().is_none(),
            "--origin must be an HTTP(S) origin without credentials, path, query or fragment",
        )?;
        Ok(Self { base, api })
    }

    /// `{base}`, `{base}/{id}` or `{base}/{id}/{action}`, one encoded segment each.
    fn command(&self, id: Option<Uuid>, action: Option<&str>) -> Result<Url, CliError> {
        let prefix: &[&str] = match self.api {
            Api::Operator => &["operator", "commands"],
            Api::Admin => &["api", "admin", "v1", "commands"],
        };
        let id = id.map(|id| id.to_string());
        self.join(prefix.iter().copied().chain(id.as_deref()).chain(action))
    }

    fn backfill(&self, id: Option<&str>, action: Option<&str>) -> Result<Url, CliError> {
        if let Some(id) = id {
            backfill_id_ok(id)?;
        }
        self.join(
            ["api", "admin", "v1", "backfills"]
                .into_iter()
                .chain(id)
                .chain(action),
        )
    }

    /// `/operator/communities/nip-fi-policy` with the status query.
    fn nip_fi_status(&self, target: &PolicyTarget) -> Result<Url, CliError> {
        let mut url = self.join(["operator", "communities", "nip-fi-policy"])?;
        match target {
            PolicyTarget::Operation(id) => {
                ensure(!id.is_nil(), "--operation-id must not be nil")?;
                url.query_pairs_mut()
                    .append_pair("operation_id", &id.to_string());
            }
            PolicyTarget::Community(id, host) => {
                ensure(!id.is_nil(), "--community-id must not be nil")?;
                canonical_host(host)?;
                ensure(!host.contains(':'), "--host must not have a port")?;
                url.query_pairs_mut()
                    .append_pair("community_id", &id.to_string())
                    .append_pair("expected_host", host);
            }
        }
        Ok(url)
    }

    /// `/operator/communities/membership-policy` with the status query.
    fn membership_status(&self, id: Uuid, host: &str) -> Result<Url, CliError> {
        ensure(!id.is_nil(), "--community-id must not be nil")?;
        canonical_host(host)?;
        let mut url = self.join(["operator", "communities", "membership-policy"])?;
        url.query_pairs_mut()
            .append_pair("community_id", &id.to_string())
            .append_pair("expected_host", host);
        Ok(url)
    }

    fn join<'a>(&self, segments: impl IntoIterator<Item = &'a str>) -> Result<Url, CliError> {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .map_err(|()| CliError::Usage("invalid --origin".into()))?
            .clear()
            .extend(segments);
        Ok(url)
    }

    /// One command call: the parsed answer, or an error naming the contract's code.
    async fn call(
        &self,
        credentials: &Credentials,
        url: &Url,
        body: Option<Value>,
        id: Uuid,
    ) -> Result<Value, CliError> {
        let mutation = body.is_some();
        let (status, value) = signed_exchange(credentials, url, body).await.map_err(|e| {
            if mutation {
                unconfirmed(e, &format!("command id {id}"))
            } else {
                e
            }
        })?;
        // A gateway may answer for a write the relay already ran.
        if mutation && value.is_none() && (status.is_success() || status.is_server_error()) {
            return Err(CliError::DeliveryUnknown(format!(
                "non-JSON response (HTTP {}); retry with the same command id {id}",
                status.as_u16()
            )));
        }
        if status.is_success() {
            return value.ok_or_else(|| {
                CliError::Protocol(format!("invalid JSON response (HTTP {})", status.as_u16()))
            });
        }
        Err(command_error(status, value.as_ref()))
    }
}

/// Map a command API error answer to a CLI error with its code and message.
/// The admin host nests `{"error":{"code","message"}}`; the operator origin
/// answers flat `{"error":"<message>","code"}`.
fn command_error(status: StatusCode, value: Option<&Value>) -> CliError {
    let detail = match value {
        Some(value) => {
            let error = &value["error"];
            let (code, message) = if error.is_object() {
                (error["code"].as_str(), error["message"].as_str())
            } else {
                (value["code"].as_str(), error.as_str())
            };
            let code = code.unwrap_or("no error code");
            match message {
                Some(message) => format!("{code}: {message}"),
                None => code.to_owned(),
            }
        }
        None => "non-JSON error response".into(),
    };
    match status {
        StatusCode::NOT_FOUND => CliError::NotFound(detail),
        StatusCode::CONFLICT => CliError::Conflict(detail),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => CliError::Auth(detail),
        _ => CliError::Relay {
            status: status.as_u16(),
            body: detail,
        },
    }
}

/// A transport failure after a mutation may have reached the relay.
fn unconfirmed(error: CliError, retry: &str) -> CliError {
    match error {
        CliError::Network(e) => {
            CliError::DeliveryUnknown(format!("{e}; retry with the same {retry}"))
        }
        other => other,
    }
}

/// Send one NIP-98 signed request (POST with a JSON body, else GET), with no
/// retry, and return its status and its body parsed as JSON when it is JSON.
async fn signed_exchange(
    credentials: &Credentials,
    url: &Url,
    body: Option<Value>,
) -> Result<(StatusCode, Option<Value>), CliError> {
    let body = body
        .map(|b| serde_json::to_vec(&b))
        .transpose()
        .map_err(|e| CliError::Other(format!("body serialization failed: {e}")))?;
    let (method, auth) = authorization(credentials, url, body.as_deref()).await?;
    let client = buzz_core::http::client_builder()
        .retry(reqwest::retry::never())
        .timeout(Duration::from_secs(30))
        .build()?;
    let mut call = client
        .request(method, url.clone())
        .header("Authorization", auth);
    if let Some(body) = body {
        call = call.header("Content-Type", "application/json").body(body);
    }
    let mut response = call.send().await?;
    let status = response.status();
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if bytes.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err(CliError::Protocol("response exceeds size limit".into()));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok((status, serde_json::from_slice(&bytes).ok()))
}

/// The method and `Authorization` header value for one request.
async fn authorization(
    credentials: &Credentials,
    url: &Url,
    body: Option<&[u8]>,
) -> Result<(Method, String), CliError> {
    let method = if body.is_some() {
        Method::POST
    } else {
        Method::GET
    };
    let token = credentials
        .nip98(method.as_str(), url.as_str(), body)
        .await?;
    Ok((method, format!("Nostr {token}")))
}

fn print(value: Value) -> Result<(), CliError> {
    println!(
        "{}",
        serde_json::to_string_pretty(&value).map_err(|e| CliError::Other(e.to_string()))?
    );
    Ok(())
}

fn ensure(condition: bool, message: &str) -> Result<(), CliError> {
    if condition {
        Ok(())
    } else {
        Err(CliError::Usage(message.into()))
    }
}

/// 64 lowercase hex characters: a public key or digest.
fn hex64(value: &str) -> Result<&str, CliError> {
    ensure(
        value.len() == 64
            && value
                .bytes()
                .all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')),
        "public keys and digests must be 64 lowercase hex characters",
    )?;
    Ok(value)
}

/// A backfill ID is one lowercase path segment that cannot be a dot segment.
fn backfill_id_ok(id: &str) -> Result<(), CliError> {
    ensure(
        !id.is_empty()
            && id != "."
            && id != ".."
            && id
                .bytes()
                .all(|c| matches!(c, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-')),
        "invalid backfill id",
    )
}

/// A canonical lowercase host authority: optional non-default port, no
/// trailing dot, as the relay stores it.
fn canonical_host(host: &str) -> Result<(), CliError> {
    let bare =
        !host.contains(['/', '?', '#', '@']) && buzz_core::tenant::normalize_host(host) == host;
    let parsed = bare
        .then(|| Url::parse(&format!("http://{host}/")).ok())
        .flatten();
    let canonical = parsed.and_then(|url| {
        let host_str = url.host_str()?.to_owned();
        Some(match url.port() {
            Some(port) => format!("{host_str}:{port}"),
            None => host_str,
        })
    });
    ensure(
        canonical.as_deref() == Some(host),
        "host must be a canonical lowercase authority",
    )
}

fn read_request(path: &PathBuf) -> Result<Value, CliError> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|f| f.take(MAX_REQUEST_FILE_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|e| CliError::Usage(format!("cannot read {}: {e}", path.display())))?;
    ensure(
        bytes.len() as u64 <= MAX_REQUEST_FILE_BYTES,
        "request file exceeds size limit",
    )?;
    serde_json::from_slice(&bytes)
        .map_err(|e| CliError::Usage(format!("invalid request JSON: {e}")))
}

/// Check a saved NIP-FI policy request against the action and return it unchanged.
fn nip_fi_request(request: &Value, action: Toggle) -> Result<Value, CliError> {
    const FIELDS: [&str; 9] = [
        "operation_id",
        "community_id",
        "expected_host",
        "actor_pubkey",
        "expected_owner_pubkey",
        "expected_issuer",
        "requires_nip_fi",
        "expected_policy_generation",
        "expected_requires_nip_fi",
    ];
    let object = request
        .as_object()
        .ok_or_else(|| CliError::Usage("request must be a JSON object".into()))?;
    ensure(
        object.keys().all(|k| FIELDS.contains(&k.as_str())),
        "request has an unknown field",
    )?;
    let desired = action == Toggle::Enable;
    ensure(
        request["requires_nip_fi"].as_bool() == Some(desired),
        "saved requires_nip_fi does not match the command",
    )?;
    ensure(
        request["expected_requires_nip_fi"].is_boolean(),
        "expected_requires_nip_fi must be a boolean",
    )?;
    ensure(
        request["expected_policy_generation"]
            .as_i64()
            .is_some_and(|g| g >= 0),
        "generation must be nonnegative",
    )?;
    let issuer = request.get("expected_issuer");
    ensure(
        if desired {
            issuer
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
        } else {
            issuer.is_none()
        },
        "enable requires expected_issuer; disable must omit it",
    )?;
    for field in ["operation_id", "community_id"] {
        let id = request[field]
            .as_str()
            .and_then(|s| Uuid::parse_str(s).ok());
        ensure(
            id.is_some_and(|id| !id.is_nil()),
            "UUIDs must be present and not nil",
        )?;
    }
    let host = request["expected_host"].as_str().unwrap_or_default();
    canonical_host(host)?;
    ensure(
        !host.contains(':'),
        "expected_host must be canonical lowercase without a port",
    )?;
    for field in ["actor_pubkey", "expected_owner_pubkey"] {
        hex64(request[field].as_str().unwrap_or_default())?;
    }
    Ok(request.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use clap::Parser;
    use nostr::Keys;

    #[derive(Parser)]
    struct TestCli {
        #[command(flatten)]
        cmd: OperatorCmd,
    }

    fn parse(args: &[&str]) -> OperatorCmd {
        let mut argv = vec!["buzz", "--origin", "https://ops.example"];
        argv.extend_from_slice(args);
        TestCli::try_parse_from(argv).unwrap().cmd
    }

    fn propose(args: &[&str]) -> (Option<Uuid>, &'static str, Value) {
        let mut argv = vec!["propose"];
        argv.extend_from_slice(args);
        match parse(&argv).command {
            OperatorSub::Propose(p) => {
                let (kind, intent) = intent(&p.kind).unwrap();
                (p.id, kind, intent)
            }
            _ => panic!("not a propose"),
        }
    }

    fn propose_err(args: &[&str]) -> CliError {
        let mut argv = vec!["propose"];
        argv.extend_from_slice(args);
        match parse(&argv).command {
            OperatorSub::Propose(p) => intent(&p.kind).unwrap_err(),
            _ => panic!("not a propose"),
        }
    }

    #[test]
    fn each_propose_maps_its_flags_to_the_contract_intent() {
        let key = "a".repeat(64);
        let other = "b".repeat(64);
        let uuid = Uuid::new_v4().to_string();
        let cases: Vec<(Vec<&str>, &str, Value)> = vec![
            (
                vec!["operator-upsert", "--pubkey", &key, "--role", "moderator"],
                "operator_upsert",
                json!({"pubkey": key, "role": "moderator"}),
            ),
            (
                vec!["operator-remove", "--pubkey", &key],
                "operator_remove",
                json!({"pubkey": key}),
            ),
            (
                vec!["service-operator-grant", "--pubkey", &key],
                "service_operator_grant",
                json!({"pubkey": key}),
            ),
            (
                vec!["service-operator-revoke", "--pubkey", &key],
                "service_operator_revoke",
                json!({"pubkey": key}),
            ),
            (
                vec!["signer-mode", "--signers", "2"],
                "signer_mode",
                json!({"signers": 2}),
            ),
            (
                vec!["backfill-start", "example.backfill"],
                "backfill_start",
                json!({"id": "example.backfill"}),
            ),
            (
                vec![
                    "membership-policy",
                    "close",
                    "--community-id",
                    &uuid,
                    "--host",
                    "localhost:3000",
                ],
                "membership_policy",
                json!({"community_id": uuid, "expected_host": "localhost:3000", "require_relay_membership": true}),
            ),
            (
                vec![
                    "community-transfer",
                    "--community-id",
                    &uuid,
                    "--new-owner-pubkey",
                    &other,
                    "--expected-owner-pubkey",
                    &key,
                ],
                "community_transfer",
                json!({"community_id": uuid, "new_owner_pubkey": other, "expected_owner_pubkey": key}),
            ),
            (
                vec![
                    "community-deletion-approve",
                    "--request-id",
                    &uuid,
                    "--inventory-digest",
                    &key,
                ],
                "community_deletion_approve",
                json!({"request_id": uuid, "inventory_digest": key}),
            ),
            (
                vec![
                    "user-deletion-approve",
                    "--request-id",
                    &uuid,
                    "--inventory-digest",
                    &key,
                ],
                "user_deletion_approve",
                json!({"request_id": uuid, "inventory_digest": key}),
            ),
            (
                vec![
                    "channel-rename",
                    "--community-host",
                    "team.example.org",
                    "--channel-id",
                    &uuid,
                    "--expected-name",
                    "old",
                    "--new-name",
                    "new",
                ],
                "channel_rename",
                json!({"community_host": "team.example.org", "channel_id": uuid, "expected_name": "old", "new_name": "new"}),
            ),
            (
                vec![
                    "channel-owner-grant",
                    "--community-host",
                    "team.example.org",
                    "--channel-id",
                    &uuid,
                    "--channel-name",
                    "general",
                    "--pubkey",
                    &key,
                ],
                "channel_owner_grant",
                json!({"community_host": "team.example.org", "channel_id": uuid, "channel_name": "general", "pubkey": key}),
            ),
            (
                vec![
                    "channel-owner-grant",
                    "--community-host",
                    "team.example.org",
                    "--channel-id",
                    &uuid,
                    "--channel-name",
                    "general",
                    "--pubkey",
                    &key,
                    "--reason",
                    "keeps it running",
                ],
                "channel_owner_grant",
                json!({"community_host": "team.example.org", "channel_id": uuid, "channel_name": "general", "pubkey": key, "reason": "keeps it running"}),
            ),
        ];
        for (args, kind, expected) in cases {
            let (id, got_kind, got) = propose(&args);
            assert_eq!(id, None);
            assert_eq!(got_kind, kind);
            assert_eq!(got, expected, "{kind}");
        }
        let (_, _, open) = propose(&[
            "membership-policy",
            "open",
            "--community-id",
            &uuid,
            "--host",
            "[::1]:8443",
        ]);
        assert_eq!(open["require_relay_membership"], false);
    }

    #[test]
    fn propose_takes_a_reusable_id_on_either_side_of_the_kind() {
        let id = Uuid::new_v4();
        let key = "a".repeat(64);
        for args in [
            vec!["--id", &id.to_string(), "operator-remove", "--pubkey", &key],
            vec!["operator-remove", "--pubkey", &key, "--id", &id.to_string()],
        ] {
            assert_eq!(propose(&args).0, Some(id));
        }
    }

    #[test]
    fn invalid_flags_are_refused_before_signing() {
        let uuid = Uuid::new_v4().to_string();
        for args in [
            vec!["operator-remove", "--pubkey", "ABC"],
            vec![
                "membership-policy",
                "close",
                "--community-id",
                &uuid,
                "--host",
                "Localhost:3000",
            ],
            vec![
                "membership-policy",
                "close",
                "--community-id",
                &uuid,
                "--host",
                "relay.example:443",
            ],
            vec!["backfill-start", ".."],
        ] {
            assert!(matches!(propose_err(&args), CliError::Usage(_)), "{args:?}");
        }
        let mut argv = vec![
            "buzz",
            "--origin",
            "https://ops.example",
            "propose",
            "signer-mode",
            "--signers",
            "3",
        ];
        assert!(TestCli::try_parse_from(&argv).is_err());
        argv[6] = "0";
        assert!(TestCli::try_parse_from(&argv).is_err());
    }

    fn nip_fi_saved(desired: bool) -> Value {
        let mut request = json!({
            "operation_id": Uuid::new_v4(),
            "community_id": Uuid::new_v4(),
            "expected_host": "team.communities.example.org",
            "actor_pubkey": "a".repeat(64),
            "expected_owner_pubkey": "a".repeat(64),
            "requires_nip_fi": desired,
            "expected_policy_generation": 0,
            "expected_requires_nip_fi": false,
        });
        if desired {
            request["expected_issuer"] = "https://issuer.example.org".into();
        }
        request
    }

    #[test]
    fn nip_fi_policy_sends_the_saved_request_verbatim() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("request.json");
        let path = file.to_str().unwrap();
        for (desired, action) in [(true, "enable"), (false, "disable")] {
            let saved = nip_fi_saved(desired);
            std::fs::write(&file, serde_json::to_vec(&saved).unwrap()).unwrap();
            let (_, kind, intent) = propose(&["nip-fi-policy", action, "--request", path]);
            assert_eq!(kind, "nip_fi_policy");
            assert_eq!(intent, saved);
        }
    }

    #[test]
    fn nip_fi_policy_checks_action_and_preconditions() {
        for (change, action, expected) in [
            ("", Toggle::Enable, "does not match"),
            ("generation", Toggle::Disable, "generation"),
            ("issuer", Toggle::Disable, "omit"),
            ("host", Toggle::Disable, "canonical"),
            ("dot", Toggle::Disable, "canonical"),
            ("port", Toggle::Disable, "port"),
            ("key", Toggle::Disable, "hex"),
            ("nil", Toggle::Disable, "nil"),
            ("unknown", Toggle::Disable, "unknown"),
        ] {
            let mut request = nip_fi_saved(false);
            match change {
                "generation" => request["expected_policy_generation"] = (-1).into(),
                "issuer" => request["expected_issuer"] = "https://issuer.example.org".into(),
                "host" => request["expected_host"] = "TEAM.communities.example.org".into(),
                "dot" => request["expected_host"] = "team.communities.example.org.".into(),
                "port" => request["expected_host"] = "team.communities.example.org:8443".into(),
                "key" => request["actor_pubkey"] = "A".repeat(64).into(),
                "nil" => request["community_id"] = Uuid::nil().to_string().into(),
                "unknown" => request["extra"] = true.into(),
                _ => (),
            }
            let error = nip_fi_request(&request, action).unwrap_err().to_string();
            assert!(error.contains(expected), "{change}: {error}");
        }
    }

    #[test]
    fn origins_select_the_command_mount() {
        let id = Uuid::new_v4();
        let operator = Origin::new("https://ops.example", Api::Operator).unwrap();
        assert_eq!(
            operator
                .command(Some(id), Some("approve"))
                .unwrap()
                .as_str(),
            format!("https://ops.example/operator/commands/{id}/approve")
        );
        let admin = Origin::new("https://admin.example", Api::Admin).unwrap();
        assert_eq!(
            admin.command(None, None).unwrap().as_str(),
            "https://admin.example/api/admin/v1/commands"
        );
        for origin in [
            "https://user:password@example.org",
            "https://example.org/wrong",
            "https://example.org/?q=x",
            "https://example.org/#fragment",
            "file:///tmp/key",
        ] {
            assert!(
                Origin::new(origin, Api::Operator).is_err(),
                "accepted {origin}"
            );
        }
    }

    #[test]
    fn policy_status_reads_build_their_operator_queries() {
        let origin = Origin::new("https://ops.example", Api::Operator).unwrap();
        let id = Uuid::new_v4();
        assert_eq!(
            origin
                .nip_fi_status(&PolicyTarget::Operation(id))
                .unwrap()
                .as_str(),
            format!("https://ops.example/operator/communities/nip-fi-policy?operation_id={id}")
        );
        assert_eq!(
            origin
                .nip_fi_status(&PolicyTarget::Community(id, "team.example.org".into()))
                .unwrap()
                .as_str(),
            format!("https://ops.example/operator/communities/nip-fi-policy?community_id={id}&expected_host=team.example.org")
        );
        assert_eq!(
            origin.membership_status(id, "team.example.org").unwrap().as_str(),
            format!("https://ops.example/operator/communities/membership-policy?community_id={id}&expected_host=team.example.org")
        );
        for host in ["TEAM.example.org", "team.example.org:8443", "a/b"] {
            assert!(
                origin
                    .nip_fi_status(&PolicyTarget::Community(id, host.into()))
                    .is_err(),
                "{host}"
            );
        }
        assert!(origin
            .nip_fi_status(&PolicyTarget::Operation(Uuid::nil()))
            .is_err());
        assert!(origin
            .membership_status(Uuid::nil(), "team.example.org")
            .is_err());
        assert!(origin.membership_status(id, "Team.example.org").is_err());
    }

    #[test]
    fn policy_status_flags_need_one_target() {
        use clap::Parser;
        #[derive(Parser)]
        struct Cli {
            #[command(flatten)]
            cmd: OperatorCmd,
        }
        let id = Uuid::new_v4().to_string();
        let base = [
            "buzz",
            "--origin",
            "https://ops.example",
            "nip-fi-policy",
            "status",
        ];
        let parse = |extra: &[&str]| Cli::try_parse_from(base.iter().chain(extra)).is_ok();
        assert!(parse(&["--operation-id", &id]));
        assert!(parse(&[
            "--community-id",
            &id,
            "--host",
            "team.example.org"
        ]));
        assert!(!parse(&[]));
        assert!(!parse(&["--community-id", &id]));
        assert!(!parse(&[
            "--operation-id",
            &id,
            "--community-id",
            &id,
            "--host",
            "h.org"
        ]));
    }

    #[test]
    fn nip_fi_receipt_states_map_to_exit_codes() {
        let id = Uuid::new_v4();
        let me = "a".repeat(64);
        let receipt = |state: &str, requires: bool| {
            json!({ "receipt": {
                "operation_id": id, "operator_pubkey": me, "policy_generation": 1,
                "requires_nip_fi": requires, "state": state,
            }})
        };
        let target = PolicyTarget::Operation(id);
        for (state, requires, code) in [
            ("applied", false, 0),
            ("pending", true, 10),
            ("superseded", true, 11),
            ("unavailable", false, 12),
        ] {
            assert_eq!(
                nip_fi_status_code(&receipt(state, requires), &target, &me).unwrap(),
                code
            );
        }
        for bad in [
            receipt("applied", true),
            receipt("pending", false),
            receipt("odd", true),
        ] {
            assert!(nip_fi_status_code(&bad, &target, &me).is_err());
        }
        assert!(nip_fi_status_code(&receipt("applied", false), &target, &"b".repeat(64)).is_err());
        assert!(nip_fi_status_code(
            &receipt("applied", false),
            &PolicyTarget::Operation(Uuid::new_v4()),
            &me
        )
        .is_err());

        let community = PolicyTarget::Community(id, "team.example.org".into());
        let current = json!({
            "community_id": id, "expected_host": "team.example.org",
            "expected_policy_generation": 0, "expected_requires_nip_fi": false,
        });
        assert_eq!(nip_fi_status_code(&current, &community, &me).unwrap(), 0);
        let mut other = current.clone();
        other["expected_host"] = "other.example.org".into();
        assert!(nip_fi_status_code(&other, &community, &me).is_err());
    }

    #[test]
    fn membership_status_must_answer_the_request() {
        let id = Uuid::new_v4();
        let value = json!({
            "community_id": id, "expected_host": "team.example.org",
            "require_relay_membership": true, "effective_require_relay_membership": true,
        });
        assert!(ensure_membership_status(&value, id, "team.example.org").is_ok());
        assert!(ensure_membership_status(&value, Uuid::new_v4(), "team.example.org").is_err());
        assert!(ensure_membership_status(&json!({}), id, "team.example.org").is_err());
    }

    #[test]
    fn each_backfill_command_names_its_admin_route() {
        let origin = Origin::new("https://admin.example", Api::Admin).unwrap();
        for (id, action, url) in [
            (None, None, "https://admin.example/api/admin/v1/backfills"),
            (
                Some("example.backfill"),
                None,
                "https://admin.example/api/admin/v1/backfills/example.backfill",
            ),
            (
                Some("example.backfill"),
                Some("pause"),
                "https://admin.example/api/admin/v1/backfills/example.backfill/pause",
            ),
        ] {
            assert_eq!(origin.backfill(id, action).unwrap().as_str(), url);
        }
        for id in [".", "..", "../operators", "Example"] {
            assert!(origin.backfill(Some(id), None).is_err(), "{id}");
        }
    }

    #[test]
    fn an_executed_backfill_start_command_fails_when_its_start_failed() {
        let id = Uuid::new_v4();
        let command = |outcome: &str| {
            json!({
                "id": id, "kind": "backfill_start", "status": "executed",
                "receipt": { "requestId": id, "outcome": outcome, "detail": "capture\u{1b}[2J timed out" },
            })
        };
        assert!(conclude_command(id, command("applied")).is_ok());
        let Err(CliError::Conflict(message)) = conclude_command(id, command("failed")) else {
            panic!("a failed start exits nonzero");
        };
        assert!(message.contains("outcome: failed"), "{message}");
        assert!(
            message.contains("timed out") && !message.contains('\u{1b}'),
            "{message}"
        );
        let pending = json!({ "id": id, "kind": "backfill_start", "status": "pending" });
        assert!(conclude_command(id, pending).is_ok());
        let other = json!({ "id": id, "kind": "signer_mode", "status": "executed", "receipt": {} });
        assert!(conclude_command(id, other).is_ok());
    }

    #[test]
    fn backfill_answers_exit_cleanly_only_for_clean_outcomes() {
        let id = Uuid::new_v4();
        for (outcome, ok) in [
            ("applied", true),
            ("unchanged", true),
            ("success", true),
            ("conflict", false),
            ("failed", false),
            ("reused", false),
        ] {
            let value = json!({ "requestId": id, "outcome": outcome });
            assert_eq!(
                conclude_backfill(StatusCode::OK, &value, Some(id)).is_ok(),
                ok,
                "{outcome}"
            );
        }
        let other = json!({ "requestId": Uuid::new_v4(), "outcome": "applied" });
        assert!(matches!(
            conclude_backfill(StatusCode::OK, &other, Some(id)),
            Err(CliError::DeliveryUnknown(_))
        ));
        let not_found = json!({ "error": { "code": "backfill_not_found" } });
        assert!(matches!(
            conclude_backfill(StatusCode::NOT_FOUND, &not_found, None),
            Err(CliError::NotFound(_))
        ));
        assert!(conclude_backfill(StatusCode::OK, &json!({ "backfills": [] }), None).is_ok());
        assert_eq!(
            known_backfill_code(Some("<script>")),
            "unrecognized error code"
        );
    }

    #[test]
    fn command_errors_read_the_nested_admin_shape() {
        let same = json!({ "error": {
            "code": "same_signer",
            "message": "the approver must differ from the proposer",
            "requestId": "r1",
        } });
        assert!(matches!(
            command_error(StatusCode::CONFLICT, Some(&same)),
            CliError::Conflict(d) if d == "same_signer: the approver must differ from the proposer"
        ));
        let denied = json!({ "error": { "code": "forbidden", "message": "not an operator" } });
        assert!(matches!(
            command_error(StatusCode::FORBIDDEN, Some(&denied)),
            CliError::Auth(d) if d == "forbidden: not an operator"
        ));
    }

    #[test]
    fn command_errors_keep_the_contract_code() {
        let reused = json!({ "error": "different intent", "code": "command_id_reused" });
        assert!(matches!(
            command_error(StatusCode::CONFLICT, Some(&reused)),
            CliError::Conflict(m) if m == "command_id_reused: different intent"
        ));
        assert!(matches!(
            command_error(StatusCode::NOT_FOUND, Some(&json!({ "code": "not_found" }))),
            CliError::NotFound(m) if m == "not_found"
        ));
        assert!(matches!(
            command_error(StatusCode::BAD_GATEWAY, None),
            CliError::Relay { status: 502, .. }
        ));
    }

    #[tokio::test]
    async fn authorization_is_a_valid_nip98_header_bound_to_the_body() {
        let keys = Keys::generate();
        let credentials = Credentials::from_keys(keys.clone());
        let url = Url::parse("https://ops.example/operator/commands/x/propose").unwrap();
        let body = br#"{"kind":"signer_mode"}"#;
        let (method, header) = authorization(&credentials, &url, Some(body)).await.unwrap();
        assert_eq!(method, Method::POST);
        let event = String::from_utf8(
            base64::engine::general_purpose::STANDARD
                .decode(header.strip_prefix("Nostr ").unwrap())
                .unwrap(),
        )
        .unwrap();
        let signer =
            buzz_auth::verify_nip98_event(&event, url.as_str(), "POST", Some(body)).unwrap();
        assert_eq!(signer, keys.public_key());
        assert!(
            buzz_auth::verify_nip98_event(&event, url.as_str(), "POST", Some(b"changed")).is_err()
        );
        let (method, header) = authorization(&credentials, &url, None).await.unwrap();
        assert_eq!(method, Method::GET);
        let event = String::from_utf8(
            base64::engine::general_purpose::STANDARD
                .decode(header.strip_prefix("Nostr ").unwrap())
                .unwrap(),
        )
        .unwrap();
        buzz_auth::verify_nip98_event(&event, url.as_str(), "GET", None).unwrap();
    }

    #[tokio::test]
    async fn rename_event_is_a_signed_kind_9002_setting_exactly_the_name() {
        let keys = Keys::generate();
        let credentials = Credentials::from_keys(keys.clone());
        let channel = Uuid::new_v4();
        let intent = json!({"community_host": "team.example.org", "channel_id": channel, "expected_name": "old", "new_name": "new"});
        let event = rename_event(&credentials, &intent).await.unwrap();
        assert_eq!(event["kind"], 9002);
        assert_eq!(event["pubkey"], keys.public_key().to_hex());
        assert_eq!(
            event["tags"],
            json!([["h", channel.to_string()], ["name", "new"]])
        );
        let parsed: nostr::Event = nostr::JsonUtil::from_json(event.to_string()).unwrap();
        parsed.verify().unwrap();
    }
}
