//! NIP-SL scheduled sends: accepting `kind:30360` instructions and building
//! the `kind:30361` status the relay signs when a schedule ends. Releasing
//! them is [`super::scheduled_release`].

use std::sync::Arc;

use crate::settings::{flags::EvaluationContext, registry::Live};
use buzz_core::kind::KIND_SCHEDULE_STATUS;
use buzz_core::{CommunityId, StoredEvent, TenantContext};
use buzz_db::scheduled_send::{
    ActiveSchedule, InstructionOutcome, NipFiAdmissionContext, OwnerProvenance, ScheduleInstruction,
};
use buzz_pubsub::EventTopic;
use nostr::{Event, EventBuilder, Keys, Kind, PublicKey, Tag, Timestamp};
use serde::Deserialize;

use super::ingest::{DeferredActionAdmission, IngestAuth, IngestError};
use crate::state::AppState;

/// How far ahead a message may be scheduled, in seconds (120 days).
pub(crate) const MAX_NOT_BEFORE_DELTA: i64 = buzz_db::scheduled_send::MAX_NOT_BEFORE_DELTA_SECS;
/// Pending schedules one author may have in a community, and ended instructions kept.
pub(crate) const MAX_PENDING: i32 = 100;
/// How long after its time a message may still be released, in seconds (15 minutes).
/// Owned by `buzz-db` so disconnect-record retention for skipped write-fenced
/// communities and relay release/NIP-11 enforcement share one constant.
pub(crate) const RELEASE_WINDOW: i64 = buzz_db::scheduled_send::RELEASE_WINDOW_SECS;
/// How long the instruction of a failed or missed schedule stays readable (7 days).
pub(crate) const TEXT_RETENTION: i64 = 7 * 24 * 60 * 60;
/// How long a status stays readable (30 days).
pub(crate) const STATUS_RETENTION: i64 = 30 * 24 * 60 * 60;
/// Maximum length of instruction content, in bytes (384 KiB).
///
/// Covers typical UTF-8 inner messages up to 256 KiB (`MAX_EVENT_CONTENT_BYTES`)
/// plus tags and JSON structure while staying below `DEFAULT_MAX_FRAME_BYTES`
/// (512 KiB). Worst-case escape-heavy JSON-in-JSON payloads or lowered
/// `BUZZ_MAX_FRAME_BYTES` are still bounded fail-closed by the transport frame limit.
pub(crate) const MAX_CONTENT_LEN: usize = 384 * 1024;

/// Clock difference allowed between a client and the relay on a send now.
pub(crate) const PAST_TOLERANCE_SECS: i64 = 60;

// NIP-SL §Limits summary invariants:
// - `release_window` MUST exceed 60 and MUST NOT exceed the relay's `created_at`
//   tolerance for ordinary events (`MAX_TIMESTAMP_DRIFT_SECS`).
// - `status_retention` MUST exceed `text_retention`.
const _: () = {
    assert!(RELEASE_WINDOW > PAST_TOLERANCE_SECS);
    assert!(RELEASE_WINDOW <= super::ingest::MAX_TIMESTAMP_DRIFT_SECS);
    assert!(STATUS_RETENTION > TEXT_RETENTION);
};

/// The message kinds that may be scheduled.
pub const SCHEDULABLE_KINDS: &[u32] = &[buzz_core::kind::KIND_STREAM_MESSAGE];

/// Per-community switch enabling scheduled sends (releasing and cancelling).
/// Turning [`ACCEPTING_FLAG`] on implies this switch; turning [`ACCEPTING_FLAG`]
/// off while this switch stays on drains pending sends (`accepting: false`).
pub const ENABLED_FLAG: &Live<bool> = &crate::settings::SCHEDULED_SENDS_ENABLED;

/// Per-community switch for accepting active schedules (new sends and edits).
/// Implies [`ENABLED_FLAG`]; while it is off, cancels are still accepted.
pub const ACCEPTING_FLAG: &Live<bool> = &crate::settings::SCHEDULED_SENDS_ACCEPTING;

/// The NIP-11 `supported_extensions` entry that goes with the descriptor.
pub(crate) const EXTENSION: &str = "nip-sl";

/// Disconnect mode namespaces enforced by Send Later on this pod.
///
/// Always enforces `Enforce`; includes `Shadow` only on enforce pods with
/// `BUZZ_NIP_FI_ACCEPT_SHADOW_DISCONNECTS=true`, never on shadow pods.
pub(crate) fn deferred_disconnect_modes(
    state: &AppState,
) -> &'static [buzz_db::NipFiDisconnectMode] {
    if state.config.nip_fi.mode.enforces() && state.config.nip_fi.accept_shadow_disconnects {
        &[
            buzz_db::NipFiDisconnectMode::Enforce,
            buzz_db::NipFiDisconnectMode::Shadow,
        ]
    } else {
        &[buzz_db::NipFiDisconnectMode::Enforce]
    }
}

/// Whether this relay process meets the process-level prerequisites to run
/// Send Later: a configured NIP-11 `self` key (so statuses verify across pods
/// and restarts).
pub fn relay_can_run_send_later(state: &AppState) -> bool {
    state.config.relay_private_key.is_some()
}

/// Whether send later is enabled (releasing pending sends) in `community`.
pub(crate) fn is_enabled(state: &AppState, community: CommunityId) -> bool {
    relay_can_run_send_later(state)
        && (enabled(state, ACCEPTING_FLAG, community) || enabled(state, ENABLED_FLAG, community))
}

/// Whether `community` accepts active schedule instructions (new sends and replacements).
pub(crate) fn is_accepting(state: &AppState, community: CommunityId) -> bool {
    relay_can_run_send_later(state) && enabled(state, ACCEPTING_FLAG, community)
}

/// The NIP-11 `send_later` descriptor of `community`, or `None` when send
/// later is not enabled in it, when the relay has no NIP-11 `self` key, or
/// when NIP-FI evaluates without deferred actions enabled.
pub(crate) fn descriptor(state: &AppState, community: CommunityId) -> Option<serde_json::Value> {
    if !relay_can_run_send_later(state) {
        return None;
    }
    let accepting = enabled(state, ACCEPTING_FLAG, community);
    if !accepting && !enabled(state, ENABLED_FLAG, community) {
        return None;
    }
    Some(serde_json::json!({
        "v": 1,
        "accepting": accepting,
        "kinds": SCHEDULABLE_KINDS,
        "limitation": {
            "max_not_before_delta": MAX_NOT_BEFORE_DELTA,
            "max_pending": MAX_PENDING,
            "release_window": RELEASE_WINDOW,
            "text_retention": TEXT_RETENTION,
            "status_retention": STATUS_RETENTION,
            "max_content_len": MAX_CONTENT_LEN,
        },
    }))
}

/// The `OK` message for an instruction that already is the head of its address.
pub(crate) const DUPLICATE: &str = "duplicate: already have this event";

const MALFORMED_SCHEDULE: &str = "invalid: malformed instruction";
const MALFORMED_NOT_BEFORE: &str = "invalid: malformed not_before";

/// What an instruction asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Form {
    /// Schedule, edit, reschedule or send now.
    Active {
        /// Release time `T`.
        not_before: i64,
    },
    /// The author's cancel.
    Cancel,
}

/// The public envelope of a `kind:30360` event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Instruction<'a> {
    /// The `d` tag: 32 lowercase hex characters.
    pub schedule_id: &'a str,
    /// The generation this instruction claims.
    pub generation: i64,
    /// Active or cancel form.
    pub form: Form,
}

/// Parse the tags of an instruction, or return the `OK` message that refuses it.
///
/// The tags are exactly one `d`, one `generation` and at most one `alt`, plus
/// one `not_before` in the active form. Each tag has one value.
/// Anything else is malformed, so an instruction never carries an `h`, `p` or
/// `e` tag that a channel, mention or thread query could match.
pub(crate) fn parse_instruction(
    event: &Event,
    max_content_len: usize,
) -> Result<Instruction<'_>, &'static str> {
    let (mut d, mut generation, mut not_before, mut alt) = (None, None, None, None);
    for tag in event.tags.iter() {
        let [name, value] = tag.as_slice() else {
            return Err(MALFORMED_SCHEDULE);
        };
        let slot = match name.as_str() {
            "d" => &mut d,
            "generation" => &mut generation,
            "not_before" => &mut not_before,
            "alt" => &mut alt,
            _ => return Err(MALFORMED_SCHEDULE),
        };
        if slot.replace(value.as_str()).is_some() {
            return Err(MALFORMED_SCHEDULE);
        }
    }
    let not_before = not_before
        .map(|value| decimal(value).ok_or(MALFORMED_NOT_BEFORE))
        .transpose()?;
    let schedule_id = d.filter(|d| is_schedule_id(d)).ok_or(MALFORMED_SCHEDULE)?;
    let generation = generation
        .and_then(decimal)
        .filter(|generation| *generation >= 1)
        .ok_or(MALFORMED_SCHEDULE)?;
    let form = match not_before {
        Some(not_before) if !event.content.is_empty() && event.content.len() <= max_content_len => {
            Form::Active { not_before }
        }
        None if event.content.is_empty() => Form::Cancel,
        _ => return Err(MALFORMED_SCHEDULE),
    };
    Ok(Instruction {
        schedule_id,
        generation,
        form,
    })
}

fn is_schedule_id(value: &str) -> bool {
    value.len() == 32
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The NIP-ER decimal grammar: ASCII digits only, no leading zero, at most
/// `Number.MAX_SAFE_INTEGER`.
fn decimal(value: &str) -> Option<i64> {
    super::ingest::validate_not_before(value)
        .ok()
        .and_then(|value| i64::try_from(value).ok())
}

/// The members of a signed event. A plaintext with a missing, repeated or
/// additional member does not deserialize.
/// Single-pass strict Nostr event JSON deserializer: any missing, repeated, or
/// extra JSON member is rejected by `deny_unknown_fields`, avoiding a double
/// parse of up to 384 KiB of JSON.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StrictSignedEvent {
    id: nostr::EventId,
    pubkey: PublicKey,
    created_at: Timestamp,
    kind: Kind,
    tags: nostr::Tags,
    content: String,
    sig: nostr::secp256k1::schnorr::Signature,
}

/// Parse the plaintext JSON message of an active instruction and check it
/// against the instruction that carries it (NIP-SL §Instruction).
///
/// Returns the scheduled message and the channel its one `h` tag names, or the
/// `OK` message that refuses the instruction. The checks a live send of the
/// message would meet are the caller's.
pub(crate) fn open_scheduled_message(
    instruction: &Event,
    not_before: i64,
) -> Result<(Event, uuid::Uuid), String> {
    let plaintext = instruction.content.as_str();
    let refuse = |reason: &str| format!("invalid: message: {reason}");
    let strict: StrictSignedEvent =
        serde_json::from_str(plaintext).map_err(|_| refuse("not one signed event"))?;
    let message = Event::new(
        strict.id,
        strict.pubkey,
        strict.created_at,
        strict.kind,
        strict.tags,
        strict.content,
        strict.sig,
    );
    if message.verify().is_err() {
        return Err(refuse("bad id or signature"));
    }
    if message.pubkey != instruction.pubkey {
        return Err(refuse("signed by another key"));
    }
    if i64::try_from(message.created_at.as_secs()) != Ok(not_before) {
        return Err(refuse("created_at differs from not_before"));
    }
    if !SCHEDULABLE_KINDS.contains(&u32::from(message.kind.as_u16())) {
        return Err(refuse("kind cannot be scheduled"));
    }
    let mut channels = message.tags.iter().filter_map(|tag| match tag.as_slice() {
        [name, value, ..] if name == "h" => Some(value.as_str()),
        _ => None,
    });
    let channel = match (channels.next(), channels.next()) {
        (Some(channel), None) => uuid::Uuid::parse_str(channel).ok(),
        _ => None,
    }
    .ok_or_else(|| refuse("needs exactly one h tag naming a channel"))?;
    Ok((message, channel))
}

/// Typed failure returned by [`open_and_verify_scheduled_message`] so callers
/// distinguish permanent owner/auth violations from malformed payloads and
/// task-join errors without matching error strings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OpenScheduledMessageError {
    /// Inner JSON, signature, kind, timestamp, or `h`-tag validation failed.
    Invalid(String),
    /// NIP-OA owner credential or inner `auth`-tag validation failed.
    OwnerAuth(&'static str),
    /// `spawn_blocking` task panicked or was cancelled.
    Internal(String),
}

/// Run CPU-bound inner JSON parsing, inner Schnorr verification, and NIP-OA
/// owner verification on Tokio's blocking pool so 384 KiB payloads do not
/// starve async WS heartbeats.
pub(crate) async fn open_and_verify_scheduled_message(
    instruction: Event,
    not_before: i64,
    stored_owner: Option<PublicKey>,
    admitted_nip_oa_auth_tag: Option<String>,
) -> Result<(Event, uuid::Uuid), OpenScheduledMessageError> {
    tokio::task::spawn_blocking(move || {
        let (message, channel) = open_scheduled_message(&instruction, not_before)
            .map_err(OpenScheduledMessageError::Invalid)?;
        verify_scheduled_message_owner(
            &message,
            stored_owner,
            admitted_nip_oa_auth_tag.as_deref(),
            not_before as u64,
        )
        .map_err(OpenScheduledMessageError::OwnerAuth)?;
        Ok((message, channel))
    })
    .await
    .map_err(|e| {
        OpenScheduledMessageError::Internal(format!("error: verification task failed: {e}"))
    })?
}

/// Enforce NIP-SL §Acceptance checks owner-credential time bounds (evaluated
/// against `not_before`):
///
/// 1. If a NIP-OA `auth` tag proved the stored owner at acceptance, its
///    `created_at` conditions MUST hold at `T`.
/// 2. Any `auth` tag on the inner message MUST name the stored owner and MUST
///    be valid with its `created_at` conditions evaluated against `T` (both at
///    acceptance and at release).
pub(crate) fn verify_scheduled_message_owner(
    message: &Event,
    stored_owner: Option<PublicKey>,
    admitting_nip_oa_tag: Option<&str>,
    not_before: u64,
) -> Result<(), &'static str> {
    if let Some(tag_json) = admitting_nip_oa_tag {
        buzz_sdk::nip_oa::verify_auth_tag_for_auth_event(tag_json, &message.pubkey, not_before)
            .map_err(|_| "owner credential does not cover scheduled time")?;
    }

    let mut auth_tags = message
        .tags
        .iter()
        .filter(|tag| tag.as_slice().first().map(String::as_str) == Some("auth"));
    let Some(first_auth) = auth_tags.next() else {
        return Ok(());
    };
    if auth_tags.next().is_some() {
        return Err("multiple auth tags");
    }
    let tag_json =
        serde_json::to_string(first_auth.as_slice()).map_err(|_| "malformed auth tag")?;
    let tag_owner = buzz_sdk::nip_oa::verify_auth_tag_for_event(
        &tag_json,
        &message.pubkey,
        u32::from(message.kind.as_u16()),
        not_before,
    )
    .map_err(|_| "auth tag invalid for scheduled message")?;
    if stored_owner != Some(tag_owner) {
        return Err("auth tag owner does not match stored owner");
    }
    Ok(())
}

/// How a schedule ended, as its status reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome<'a> {
    /// The message is stored under this id.
    Sent(&'a nostr::EventId),
    /// A release check refused it for good; the reason code says which.
    Failed(&'a str),
    /// The release window passed.
    Missed,
    /// The relay cancelled it; the reason code says why.
    Cancelled(&'a str),
}

/// Build and sign the one `kind:30361` status of a schedule.
pub(crate) fn status_event(
    executor: &Keys,
    author: &PublicKey,
    schedule_id: &str,
    generation: i64,
    outcome: Outcome<'_>,
    now: u64,
    status_retention: i64,
) -> Result<Event, nostr::event::builder::Error> {
    let author = author.to_hex();
    let (status, extra) = match outcome {
        Outcome::Sent(message) => ("sent", Some(["e".to_string(), message.to_hex()])),
        Outcome::Failed(reason) => ("failed", Some(["reason".to_string(), reason.to_string()])),
        Outcome::Missed => ("missed", None),
        Outcome::Cancelled(reason) => (
            "cancelled",
            Some(["reason".to_string(), reason.to_string()]),
        ),
    };
    let expiration = now.saturating_add(status_retention.max(0) as u64);
    let mut tags = vec![
        ["d".to_string(), format!("{author}:{schedule_id}")],
        ["p".to_string(), author],
        ["status".to_string(), status.to_string()],
        ["generation".to_string(), generation.to_string()],
    ];
    tags.extend(extra);
    tags.push(["expiration".to_string(), expiration.to_string()]);
    EventBuilder::new(Kind::Custom(KIND_SCHEDULE_STATUS as u16), "")
        .tags(
            tags.into_iter()
                .map(|[name, value]| Tag::custom(nostr::TagKind::custom(name), [value])),
        )
        .custom_created_at(Timestamp::from(now))
        .sign_with_keys(executor)
}

pub(crate) fn enabled(state: &AppState, flag: &Live<bool>, community: CommunityId) -> bool {
    state
        .feature_flags
        .settings()
        .get(flag, &EvaluationContext::for_community(community))
}

fn internal(error: buzz_db::DbError) -> IngestError {
    IngestError::Internal(format!("error: database error: {}", error.kind()))
}

fn refused(message: &str) -> IngestError {
    IngestError::Rejected(message.to_string())
}

/// Whether an instruction was newly stored (`true`) or already was the head of
/// its address (`false`), or the `OK` message that refuses it.
fn accepted(outcome: InstructionOutcome) -> Result<bool, IngestError> {
    match outcome {
        InstructionOutcome::Stored => Ok(true),
        InstructionOutcome::Duplicate => Ok(false),
        InstructionOutcome::Ended => Err(refused("invalid: send ended")),
        InstructionOutcome::StaleGeneration => Err(refused("invalid: stale generation")),
        InstructionOutcome::StaleReplacement => Err(refused("invalid: stale replacement")),
        InstructionOutcome::NoSuchSchedule => Err(refused("invalid: no such send")),
        InstructionOutcome::QuotaExceeded => Err(refused("restricted: send later quota exceeded")),
        InstructionOutcome::Disconnected => Err(IngestError::NipFiDenied(
            "restricted: authorization denied".into(),
        )),
    }
}

/// A check that refuses a live send of the scheduled message refuses the
/// instruction that carries it, for the same reason:
/// - [`IngestError::Internal`] transient storage/runtime failures pass through
///   unchanged so clients do not mistake them for permanent refusals.
/// - `invalid:` validity failures (NIP-SL check 10) keep the `invalid: message: <reason>`
///   prefix, except channel-state refusals (`channel is archived`, `channel not found`)
///   which NIP-SL check 11 classifies under `restricted: message: <reason>`.
/// - policy/permission refusals (NIP-SL check 11) use `restricted: message: <reason>`.
fn scheduled_message_refusal(error: IngestError) -> IngestError {
    let reword = |message: String| -> String {
        let (prefix, reason) = match message.split_once(": ") {
            Some(("invalid", reason))
                if !matches!(reason, "channel is archived" | "channel not found") =>
            {
                ("invalid", reason)
            }
            Some((_, reason)) => ("restricted", reason),
            None => ("restricted", message.as_str()),
        };
        format!("{prefix}: message: {reason}")
    };
    match error {
        IngestError::Rejected(message) | IngestError::CanvasConflict(message) => {
            IngestError::Rejected(reword(message))
        }
        IngestError::AuthFailed(message) => IngestError::AuthFailed(reword(message)),
        error @ (IngestError::Internal(_)
        | IngestError::Migration(_)
        | IngestError::Ban { .. }
        | IngestError::NipFiDenied(_)) => error,
    }
}

/// Accept a `kind:30360` instruction that ingest has verified and
/// authenticated as written by its author, applying the checks in the order
/// NIP-SL gives them.
///
/// Returns whether the instruction was newly stored; `false` means it already
/// was the head of its address.
pub(crate) async fn accept(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    tracer: &Arc<dyn buzz_conformance::Tracer>,
    event: &Event,
    auth: &IngestAuth,
    deferred: Option<&DeferredActionAdmission>,
    now: i64,
) -> Result<bool, IngestError> {
    let community = tenant.community();
    let author = event.pubkey.to_bytes();

    // Cheap in-memory gate before touching the writer pool: refuse active
    // instructions immediately when the relay cannot run Send Later or when
    // Send Later is completely off for this community (preserving empty-content
    // cancels per NIP-SL check 8 and drain-mode duplicate resends).
    if !event.content.is_empty()
        && (!relay_can_run_send_later(state) || !is_enabled(state, community))
    {
        return Err(refused("restricted: send later disabled"));
    }

    // Check 2 (NIP-SL): a resent instruction that already is the instruction
    // stored at its address is confirmed whatever its age, ahead of timestamp
    // drift (check 3). Skip the DB read when content exceeds `MAX_CONTENT_LEN`
    // since no stored head can match it; check 3 then check 4 will refuse in
    // spec order.
    let d_tag = (event.content.len() <= MAX_CONTENT_LEN)
        .then(|| {
            event.tags.iter().find_map(|tag| match tag.as_slice() {
                [name, value] if name == "d" && is_schedule_id(value) => Some(value.as_str()),
                _ => None,
            })
        })
        .flatten();
    let head = match d_tag {
        Some(schedule_id) => state
            .db
            .schedule_head(community, &author, schedule_id)
            .await
            .map_err(internal)?,
        None => None,
    };
    if head
        .as_ref()
        .is_some_and(|head| head.instruction_stored && head.instruction_id == event.id.as_bytes())
    {
        return Ok(false);
    }

    // Check 3: `created_at` within the relay's ±900 s tolerance.
    if (event.created_at.as_secs() as i64 - now).abs() > super::ingest::MAX_TIMESTAMP_DRIFT_SECS {
        return Err(refused("invalid: event timestamp too far from server time"));
    }

    // Check 4: tags and content length.
    let instruction = parse_instruction(event, MAX_CONTENT_LEN).map_err(refused)?;

    // Checks 5 and 6: what the stored head decides comes before every later check.
    // The store decides it again inside the locked transaction.
    if let Some(outcome) = InstructionOutcome::decided_by_head(
        head.as_ref(),
        event,
        instruction.generation,
        instruction.form != Form::Cancel,
    ) {
        return accepted(outcome);
    }

    // Only query `get_agent_channel_policy` when `admitted_owner` is absent AND
    // the owner is actually needed (active instructions or NIP-FI cancels).
    let admitted_owner = deferred.and_then(|d| d.admitted_owner);
    let need_owner =
        instruction.form != Form::Cancel || deferred.and_then(|d| d.nip_fi.as_ref()).is_some();
    let stored_owner = if admitted_owner.is_some() || !need_owner {
        admitted_owner
    } else {
        state
            .db
            .get_agent_channel_policy(buzz_db::Scope::Home(community), &author)
            .await
            .map_err(internal)?
            .and_then(|(_, owner)| owner)
            .and_then(|owner| <[u8; 32]>::try_from(owner).ok())
    };

    let active = match instruction.form {
        Form::Cancel => None,
        Form::Active { not_before } => {
            // NIP-SL §Federated identity / §Status / NIP-FI §Deferred actions:
            // never accept deferred actions unless the relay has a configured
            // `self` key, NIP-FI deferred-action enforcement is on (when NIP-FI
            // evaluates), and the community's accepting flag is enabled.
            if !is_accepting(state, community) {
                return Err(refused("restricted: send later disabled"));
            }
            if not_before < now - PAST_TOLERANCE_SECS {
                return Err(refused("invalid: not_before in the past"));
            }
            if not_before > now + MAX_NOT_BEFORE_DELTA {
                return Err(refused("invalid: not_before too far"));
            }
            let stored_owner_pk = stored_owner
                .as_ref()
                .and_then(|bytes| PublicKey::from_slice(bytes).ok());
            let (message, channel) = open_and_verify_scheduled_message(
                event.clone(),
                not_before,
                stored_owner_pk,
                deferred.and_then(|d| d.nip_oa_auth_tag.clone()),
            )
            .await
            .map_err(|err| match err {
                OpenScheduledMessageError::Invalid(reason) => IngestError::Rejected(reason),
                OpenScheduledMessageError::OwnerAuth(reason) => {
                    IngestError::Rejected(format!("invalid: message: {reason}"))
                }
                OpenScheduledMessageError::Internal(internal_err) => {
                    IngestError::Internal(internal_err)
                }
            })?;
            super::ingest::check_scheduled_message(state, tracer, tenant, message, auth.clone())
                .await
                .map_err(scheduled_message_refusal)?;
            let owner_provenance = if deferred
                .and_then(|d| d.nip_fi.as_ref())
                .is_some_and(|fi| fi.owner.is_some() && fi.owner == stored_owner)
            {
                OwnerProvenance::NipFi
            } else if deferred.is_some_and(|d| {
                d.nip_oa_auth_tag.is_some()
                    && d.admitted_owner.is_some()
                    && d.admitted_owner == stored_owner
            }) {
                OwnerProvenance::NipOa
            } else {
                OwnerProvenance::None
            };
            Some(ActiveSchedule {
                not_before,
                channel_id: channel,
                owner: stored_owner,
                owner_provenance,
            })
        }
    };
    let nip_fi = match deferred.and_then(|d| d.nip_fi.as_ref()) {
        Some(fi) => {
            let admission = if let Some((secs, nanos)) = fi.admitted_at_storage {
                buzz_db::scheduled_send::NipFiAdmissionTime::Exact(secs, nanos)
            } else if let Some(admitted_at_mono) = fi.admitted_at_mono {
                buzz_db::scheduled_send::NipFiAdmissionTime::Monotonic(admitted_at_mono)
            } else {
                // Fail closed: never accept a NIP-FI deferred action without a
                // recorded admission instant.
                return Err(IngestError::Internal(
                    "error: missing NIP-FI admission instant".into(),
                ));
            };
            // Fail closed: a virtual-issuer admission must carry the grant
            // generation it read, or nothing would fence its work.
            if fi.virtual_issuer && fi.grant_generation.is_none() {
                return Err(IngestError::Internal(
                    "error: missing NIP-FI virtual grant generation".into(),
                ));
            }
            Some(NipFiAdmissionContext {
                issuer: fi.issuer.as_str(),
                iat_secs: fi.iat_secs,
                iat_nanos: fi.iat_nanos,
                admission,
                admission_owner: fi.owner.or(stored_owner),
                grant_generation: fi.grant_generation,
            })
        }
        None => None,
    };
    let outcome = state
        .db
        .store_schedule_instruction(
            community,
            &ScheduleInstruction {
                event,
                schedule_id: instruction.schedule_id,
                generation: instruction.generation,
                active,
                nip_fi,
                disconnect_modes: deferred_disconnect_modes(state),
                max_pending: MAX_PENDING,
            },
            now,
        )
        .await
        .map_err(internal)?;
    if outcome == InstructionOutcome::Ended {
        // If `store_schedule_instruction` durably cancelled a fenced-but-unswept
        // pending head, nudge the release leader so its `kind:30361` status
        // publishes promptly.
        state.notify_scheduled_send_wake();
    }
    let stored = accepted(outcome)?;
    if stored {
        if let Form::Active { not_before } = instruction.form {
            if not_before <= now + 5 {
                state.notify_scheduled_send_wake();
            }
        }
        deliver(tenant, state, event).await;
    }
    Ok(stored)
}

/// Send a stored schedule event to the live subscriptions that may read it,
/// on this process and, through pub/sub, on the others.
pub(crate) async fn deliver(tenant: &TenantContext, state: &Arc<AppState>, event: &Event) {
    let stored = StoredEvent::new(event.clone(), None);
    super::artifact_sync::publish_reliably(state, tenant, EventTopic::Global, &stored).await;
    super::event::fan_out_event_to_local_subscribers(state, tenant.community(), &stored).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use buzz_core::kind::KIND_SCHEDULE_INSTRUCTION;

    const ID: &str = "a3f8c2e1b4d79600e5d2f1a8c3b6094d";
    const T: i64 = 1_900_000_000;

    fn event(keys: &Keys, kind: u32, created_at: i64, tags: &[&[&str]], content: &str) -> Event {
        EventBuilder::new(Kind::Custom(kind as u16), content)
            .tags(
                tags.iter()
                    .map(|tag| Tag::parse(tag.iter().copied()).expect("tag")),
            )
            .custom_created_at(Timestamp::from(created_at as u64))
            .sign_with_keys(keys)
            .expect("signed event")
    }

    fn instruction(tags: &[&[&str]], content: &str) -> Event {
        event(
            &Keys::generate(),
            KIND_SCHEDULE_INSTRUCTION,
            T - 100,
            tags,
            content,
        )
    }

    const ACTIVE: &[&[&str]] = &[
        &["d", ID],
        &["not_before", "1900000000"],
        &["generation", "1"],
    ];

    #[test]
    fn both_forms_parse_and_alt_is_optional() {
        let active = instruction(ACTIVE, "{}");
        assert_eq!(
            parse_instruction(&active, 64),
            Ok(Instruction {
                schedule_id: ID,
                generation: 1,
                form: Form::Active { not_before: T },
            })
        );
        let cancel = instruction(&[&["generation", "3"], &["alt", "x"], &["d", ID]], "");
        assert_eq!(
            parse_instruction(&cancel, 64),
            Ok(Instruction {
                schedule_id: ID,
                generation: 3,
                form: Form::Cancel,
            })
        );
    }

    #[test]
    fn anything_outside_the_two_forms_is_malformed() {
        const D: &[&str] = &["d", ID];
        const NB: &[&str] = &["not_before", "1900000000"];
        const G: &[&str] = &["generation", "1"];
        let cases: &[(&str, &[&[&str]], &str)] = &[
            ("channel tag", &[D, NB, G, &["h", "x"]], "c"),
            ("mention tag", &[D, NB, G, &["p", "x"]], "c"),
            ("legacy exec tag", &[D, NB, G, &["exec", "2026-11"]], "c"),
            ("repeated tag", &[D, NB, G, D], "c"),
            ("extra tag value", &[&["d", ID, "x"], NB, G], "c"),
            ("tag without a value", &[D, NB, G, &["alt"]], "c"),
            ("no d", &[NB, G], "c"),
            (
                "uppercase d",
                &[&["d", "A3F8C2E1B4D79600E5D2F1A8C3B6094D"], NB, G],
                "c",
            ),
            ("short d", &[&["d", "a3f8"], NB, G], "c"),
            ("no generation", &[D, NB], "c"),
            ("generation zero", &[D, NB, &["generation", "0"]], "c"),
            (
                "generation with a sign",
                &[D, NB, &["generation", "+1"]],
                "c",
            ),
            ("active form without content", ACTIVE, ""),
            ("content over the limit", ACTIVE, "cccccc"),
            ("cancel with content", &[D, &["generation", "2"]], "c"),
        ];
        for (name, tags, content) in cases {
            assert_eq!(
                parse_instruction(&instruction(tags, content), 5),
                Err(MALFORMED_SCHEDULE),
                "{name}"
            );
        }
        for value in [
            "01900000000",
            "1.9e9",
            " 1900000000",
            "9007199254740992",
            "",
        ] {
            let tags: &[&[&str]] = &[D, &["not_before", value], G];
            assert_eq!(
                parse_instruction(&instruction(tags, "c"), 5),
                Err(MALFORMED_NOT_BEFORE),
                "{value:?}"
            );
        }
    }

    /// An instruction from `author` whose content is `plaintext`.
    fn wrapped(author: &Keys, plaintext: &str) -> Event {
        event(
            author,
            KIND_SCHEDULE_INSTRUCTION,
            T - 100,
            ACTIVE,
            plaintext,
        )
    }

    #[test]
    fn the_scheduled_message_must_match_its_instruction() {
        use nostr::JsonUtil as _;

        let author = Keys::generate();
        let channel = uuid::Uuid::new_v4();
        let h = channel.to_string();
        let message = |keys: &Keys, kind: u32, at: i64, tags: &[&[&str]]| {
            event(keys, kind, at, tags, "see you Monday").as_json()
        };
        let open = |plaintext: &str| open_scheduled_message(&wrapped(&author, plaintext), T);

        let good = message(&author, 9, T, &[&["h", &h], &["p", &"1".repeat(64)]]);
        let (opened, opened_channel) = open(&good).expect("a well-formed scheduled message");
        assert_eq!(opened.as_json(), good);
        assert_eq!(opened_channel, channel);

        let mut tampered: serde_json::Value = serde_json::from_str(&good).expect("json");
        tampered["content"] = "see you never".into();
        let mut extra: serde_json::Value = serde_json::from_str(&good).expect("json");
        extra["wrapper"] = true.into();
        let repeated = good.replacen('{', r#"{"kind":9,"#, 1);
        let cases = [
            ("not json", "hello".to_string(), "not one signed event"),
            ("an array", format!("[{good}]"), "not one signed event"),
            (
                "an additional member",
                extra.to_string(),
                "not one signed event",
            ),
            ("a repeated member", repeated, "not one signed event"),
            (
                "a changed content",
                tampered.to_string(),
                "bad id or signature",
            ),
            (
                "another signer",
                message(&Keys::generate(), 9, T, &[&["h", &h]]),
                "signed by another key",
            ),
            (
                "another time",
                message(&author, 9, T + 1, &[&["h", &h]]),
                "created_at differs from not_before",
            ),
            (
                "another kind",
                message(&author, 1, T, &[&["h", &h]]),
                "kind cannot be scheduled",
            ),
            (
                "no channel",
                message(&author, 9, T, &[]),
                "needs exactly one h tag naming a channel",
            ),
            (
                "two channels",
                message(&author, 9, T, &[&["h", &h], &["h", &h]]),
                "needs exactly one h tag naming a channel",
            ),
            (
                "a channel that is not an id",
                message(&author, 9, T, &[&["h", "general"]]),
                "needs exactly one h tag naming a channel",
            ),
        ];
        for (name, plaintext, reason) in cases {
            assert_eq!(
                open(&plaintext).map(|_| ()),
                Err(format!("invalid: message: {reason}")),
                "{name}"
            );
        }
    }

    #[test]
    fn a_status_names_its_schedule_author_and_outcome() {
        let (executor, author) = (Keys::generate(), Keys::generate().public_key());
        let message = nostr::EventId::all_zeros();
        let tags = |outcome| {
            let status =
                status_event(&executor, &author, ID, 2, outcome, 1_000, 30).expect("status");
            assert_eq!(status.pubkey, executor.public_key());
            assert_eq!(status.content, "");
            assert!(status.verify().is_ok());
            status
                .tags
                .iter()
                .map(|tag| tag.as_slice().join("="))
                .collect::<Vec<_>>()
        };
        let head = [
            format!("d={}:{ID}", author.to_hex()),
            format!("p={}", author.to_hex()),
        ];
        let expect = |middle: &[&str]| {
            let mut all = head.to_vec();
            all.extend(middle.iter().map(|tag| tag.to_string()));
            all.push("expiration=1030".to_string());
            all
        };
        assert_eq!(
            tags(Outcome::Sent(&message)),
            expect(&[
                "status=sent",
                "generation=2",
                &format!("e={}", message.to_hex())
            ])
        );
        assert_eq!(
            tags(Outcome::Failed("archived")),
            expect(&["status=failed", "generation=2", "reason=archived"])
        );
        assert_eq!(
            tags(Outcome::Missed),
            expect(&["status=missed", "generation=2"])
        );
        assert_eq!(
            tags(Outcome::Cancelled("banned")),
            expect(&["status=cancelled", "generation=2", "reason=banned"])
        );
    }

    #[test]
    fn nip_oa_owner_credential_bounds_scheduled_time_and_matches_stored_owner() {
        let (owner, other_owner, agent) = (Keys::generate(), Keys::generate(), Keys::generate());
        let channel = uuid::Uuid::new_v4().to_string();
        let make_tag = |signer: &Keys, cond: &str| {
            buzz_sdk::nip_oa::compute_auth_tag(signer, &agent.public_key(), cond).expect("auth tag")
        };
        let msg_with = |tag_json: Option<&str>| {
            let mut extra: Vec<String> = Vec::new();
            let h = ["h", channel.as_str()];
            if let Some(json) = tag_json {
                extra = serde_json::from_str(json).expect("auth tag json");
            }
            let auth_refs: Vec<&str> = extra.iter().map(String::as_str).collect();
            let mut tags: Vec<&[&str]> = vec![&h];
            if !auth_refs.is_empty() {
                tags.push(&auth_refs);
            }
            event(&agent, 9, T, &tags, "hello")
        };

        let expired = make_tag(&owner, &format!("created_at<{T}"));
        let valid = make_tag(&owner, &format!("created_at<{}", T + 1));
        let wrong_owner = make_tag(&other_owner, "");
        let kind9 = make_tag(&owner, &format!("kind=9&created_at<{}", T + 60));

        // Admitting NIP-OA credential bounds T even when inner message omits `auth`.
        let plain = msg_with(None);
        assert!(verify_scheduled_message_owner(
            &plain,
            Some(owner.public_key()),
            Some(&expired),
            T as u64
        )
        .is_err());
        assert!(verify_scheduled_message_owner(
            &plain,
            Some(owner.public_key()),
            Some(&valid),
            T as u64
        )
        .is_ok());

        // Inner `auth` tag: expired time, wrong/missing owner, and wrong kind all fail closed.
        assert!(verify_scheduled_message_owner(
            &msg_with(Some(&expired)),
            Some(owner.public_key()),
            None,
            T as u64
        )
        .is_err());
        let wrong_msg = msg_with(Some(&wrong_owner));
        assert!(verify_scheduled_message_owner(
            &wrong_msg,
            Some(owner.public_key()),
            None,
            T as u64
        )
        .is_err());
        assert!(verify_scheduled_message_owner(&wrong_msg, None, None, T as u64).is_err());

        for wrong_kind in [
            "kind=22242",
            "kind=1",
            &format!("kind=1&created_at<{}", T + 60),
        ] {
            let tag = make_tag(&owner, wrong_kind);
            assert!(
                verify_scheduled_message_owner(
                    &msg_with(Some(&tag)),
                    Some(owner.public_key()),
                    None,
                    T as u64
                )
                .is_err(),
                "expected inner kind:9 with {wrong_kind} to be rejected"
            );
        }

        // Valid inner `kind=9` and matching owner+time succeed.
        assert!(verify_scheduled_message_owner(
            &msg_with(Some(&kind9)),
            Some(owner.public_key()),
            None,
            T as u64
        )
        .is_ok());
        assert!(verify_scheduled_message_owner(
            &msg_with(Some(&valid)),
            Some(owner.public_key()),
            Some(&valid),
            T as u64
        )
        .is_ok());
    }

    #[test]
    fn scheduled_message_refusal_preserves_invalid_and_transient_error() {
        assert!(matches!(
            scheduled_message_refusal(IngestError::Rejected(
                "invalid: content exceeds maximum size of 262144 bytes".into()
            )),
            IngestError::Rejected(msg) if msg == "invalid: message: content exceeds maximum size of 262144 bytes"
        ));
        assert!(matches!(
            scheduled_message_refusal(IngestError::Rejected(
                "restricted: not a member of channel".into()
            )),
            IngestError::Rejected(msg) if msg == "restricted: message: not a member of channel"
        ));
        assert!(matches!(
            scheduled_message_refusal(IngestError::AuthFailed(
                "blocked: author is timed out".into()
            )),
            IngestError::AuthFailed(msg) if msg == "restricted: message: author is timed out"
        ));
        assert!(matches!(
            scheduled_message_refusal(IngestError::Internal(
                "error: database error: pool timed out".into()
            )),
            IngestError::Internal(msg) if msg == "error: database error: pool timed out"
        ));
    }
}
