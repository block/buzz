//! Transport-neutral event ingestion pipeline.
//!
//! Both WebSocket `["EVENT", ...]` and HTTP `POST /events` feed into
//! [`ingest_event`] — two doors, one room.

use std::sync::Arc;

use chrono::Utc;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use buzz_auth::Scope;
use buzz_core::kind::{
    event_kind_u32, is_identity_archive_request_kind, is_parameterized_replaceable,
    is_relay_admin_kind, KIND_AGENT_ENGRAM, KIND_AGENT_PROFILE, KIND_AGENT_ROLE_GRANT,
    KIND_AGENT_TURN_METRIC, KIND_APPROVAL_DENY, KIND_APPROVAL_GRANT, KIND_AUTH, KIND_BOOKMARK_LIST,
    KIND_BOOKMARK_SET, KIND_CANVAS, KIND_CONTACT_LIST, KIND_DELETION, KIND_DM_ADD_MEMBER,
    KIND_DM_HIDE, KIND_DM_OPEN, KIND_EMOJI_ENTRY, KIND_EMOJI_LIST, KIND_EMOJI_SET,
    KIND_EVENT_REMINDER, KIND_FOLLOW_SET, KIND_FORUM_COMMENT, KIND_FORUM_POST, KIND_FORUM_VOTE,
    KIND_GIFT_WRAP, KIND_GIT_ISSUE, KIND_GIT_PATCH, KIND_GIT_PR_UPDATE, KIND_GIT_PULL_REQUEST,
    KIND_GIT_REPO_ANNOUNCEMENT, KIND_GIT_REPO_STATE, KIND_GIT_STATUS_CLOSED, KIND_GIT_STATUS_DRAFT,
    KIND_GIT_STATUS_MERGED, KIND_GIT_STATUS_OPEN, KIND_HUDDLE_ENDED, KIND_HUDDLE_GUIDELINES,
    KIND_HUDDLE_PARTICIPANT_JOINED, KIND_HUDDLE_PARTICIPANT_LEFT, KIND_HUDDLE_STARTED,
    KIND_IA_ARCHIVE_REQUEST, KIND_IA_UNARCHIVE_REQUEST, KIND_LONG_FORM, KIND_MANAGED_AGENT,
    KIND_MEMBER_ADDED_NOTIFICATION, KIND_MEMBER_REMOVED_NOTIFICATION, KIND_MODERATION_BAN,
    KIND_MODERATION_RESOLVE_REPORT, KIND_MODERATION_TIMEOUT, KIND_MODERATION_UNBAN,
    KIND_MODERATION_UNTIMEOUT, KIND_MUTE_LIST, KIND_NIP29_CREATE_GROUP, KIND_NIP29_DELETE_EVENT,
    KIND_NIP29_DELETE_GROUP, KIND_NIP29_EDIT_METADATA, KIND_NIP29_GROUP_MEMBERS,
    KIND_NIP29_JOIN_REQUEST, KIND_NIP29_LEAVE_REQUEST, KIND_NIP29_PUT_USER, KIND_NIP29_REMOVE_USER,
    KIND_NIP43_LEAVE_REQUEST, KIND_NIP65_RELAY_LIST_METADATA, KIND_PERSONA, KIND_PIN_LIST,
    KIND_PIN_MESSAGE, KIND_PRESENCE_UPDATE, KIND_PRIVATE_MANAGED_AGENT, KIND_PRODUCT_FEEDBACK,
    KIND_PROFILE, KIND_PROJECT, KIND_REACTION, KIND_READ_STATE, KIND_REPORT, KIND_SOLO_MEMBER_ROLE,
    KIND_STREAM_MESSAGE, KIND_STREAM_MESSAGE_BOOKMARKED, KIND_STREAM_MESSAGE_DIFF,
    KIND_STREAM_MESSAGE_EDIT, KIND_STREAM_MESSAGE_PINNED, KIND_STREAM_MESSAGE_SCHEDULED,
    KIND_STREAM_MESSAGE_V2, KIND_STREAM_REMINDER, KIND_TEAM, KIND_TEAM_CATALOG, KIND_TEXT_NOTE,
    KIND_UNPIN_MESSAGE, KIND_USER_STATUS, KIND_WORKFLOW_DEF, KIND_WORKFLOW_TRIGGER,
    RELAY_ADMIN_ADD_MEMBER, RELAY_ADMIN_CHANGE_ROLE, RELAY_ADMIN_REMOVE_MEMBER,
    RELAY_ADMIN_SET_GRANT, RELAY_ADMIN_SET_WORKSPACE_PROFILE,
};
use buzz_core::tenant::TenantContext;
use buzz_core::verification::verify_event;
use buzz_core::CommunityId;
use nostr::Event;

use crate::state::AppState;

use super::event::dispatch_persistent_event;

use crate::conformance::{
    self as conf, channel_label, claimed_community_from_event, emit, msg_id_label,
    state_for_request, EmitGuard, TraceAction, Verdict,
};

fn huddle_backing_channel_id(event: &Event) -> Result<Uuid, IngestError> {
    let content: serde_json::Value = serde_json::from_str(&event.content).map_err(|_| {
        IngestError::Rejected("invalid: Huddle event content must be a JSON object".into())
    })?;
    let channel_id = content
        .get("ephemeral_channel_id")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            IngestError::Rejected("invalid: Huddle event must name an ephemeral_channel_id".into())
        })?;
    channel_id.parse::<Uuid>().map_err(|_| {
        IngestError::Rejected("invalid: Huddle ephemeral_channel_id must be a UUID".into())
    })
}

fn map_huddle_backing_channel_error(error: buzz_db::DbError) -> IngestError {
    match error {
        buzz_db::DbError::ChannelNotFound(_) => {
            IngestError::Rejected("invalid: Huddle backing channel not found".into())
        }
        error => IngestError::Internal(format!("error: loading Huddle backing channel: {error}")),
    }
}

fn expected_huddle_backing_ttl(ephemeral_ttl_override: Option<i32>) -> i32 {
    ephemeral_ttl_override.unwrap_or(3600)
}

async fn validate_huddle_lifecycle_event(
    tenant: &TenantContext,
    state: &AppState,
    event: &Event,
    kind: u32,
) -> Result<(), IngestError> {
    if kind != KIND_HUDDLE_STARTED && kind != KIND_HUDDLE_ENDED {
        return Ok(());
    }

    let backing_channel_id = huddle_backing_channel_id(event)?;
    let backing = state
        .db
        .get_channel_for_event_write(buzz_db::Scope::Channel(
            tenant.community(),
            backing_channel_id,
        ))
        .await
        .map_err(map_huddle_backing_channel_error)?;
    let signer = event.pubkey.to_bytes();
    let relay = state.relay_keypair.public_key().to_bytes();
    let signer_created_backing = backing.created_by.as_slice() == signer.as_slice();

    if kind == KIND_HUDDLE_STARTED {
        let expected_ttl = expected_huddle_backing_ttl(state.config.ephemeral_ttl_override);
        if !signer_created_backing
            || backing.channel_type != "stream"
            || backing.visibility != "private"
            || backing.ttl_seconds != Some(expected_ttl)
            || backing.archived_at.is_some()
        {
            return Err(IngestError::Rejected(
                "invalid: Huddle start must reference the signer's active private ephemeral stream"
                    .into(),
            ));
        }
    } else {
        if !signer_created_backing && signer.as_slice() != relay.as_slice() {
            return Err(IngestError::Rejected(
                "invalid: only the Huddle creator or relay may end it".into(),
            ));
        }
        let parent_channel_id = extract_channel_id(event).ok_or_else(|| {
            IngestError::Rejected("invalid: Huddle end must name its parent channel".into())
        })?;
        let linked = state
            .db
            .huddle_started_link_exists_for_event_write(
                buzz_db::Scope::Channel(tenant.community(), parent_channel_id),
                backing_channel_id,
                &backing.created_by,
            )
            .await
            .map_err(|error| {
                IngestError::Internal(format!("error: checking Huddle start linkage: {error}"))
            })?;
        if !linked {
            return Err(IngestError::Rejected(
                "invalid: Huddle end does not match a creator-signed start in this channel".into(),
            ));
        }
    }

    Ok(())
}

fn validate_custom_emoji_tags(event: &Event) -> Result<(), IngestError> {
    for tag in event.tags.iter() {
        let parts = tag.as_slice();
        if parts.first().map(String::as_str) != Some("emoji") {
            continue;
        }
        let shortcode = parts.get(1).ok_or_else(|| {
            IngestError::Rejected("invalid: emoji tag must include a shortcode".into())
        })?;
        buzz_sdk::normalize_custom_emoji_shortcode(shortcode)
            .map_err(|err| IngestError::Rejected(format!("invalid: {err}")))?;
    }
    Ok(())
}

/// Validate a kind:30180 custom emoji entry (see `docs/nips/NIP-CE.md`).
///
/// Requires exactly one `d` tag, exactly one `emoji` tag, no `h` tag, a `d` equal
/// to the normalized shortcode in the `emoji` tag, an `http(s)` image URL, and
/// `content` equal to [`buzz_sdk::emoji_entry_search_text`] of that shortcode.
fn validate_emoji_entry(event: &Event) -> Result<(), IngestError> {
    let reject = |message: &str| IngestError::Rejected(format!("invalid: {message}"));
    let mut d_tags = Vec::new();
    let mut emoji_tags = Vec::new();
    for tag in event.tags.iter() {
        match tag.as_slice().first().map(String::as_str) {
            Some("h") => return Err(reject("emoji entry must not carry an h tag")),
            Some("d") => d_tags.push(tag.as_slice()),
            Some("emoji") => emoji_tags.push(tag.as_slice()),
            _ => {}
        }
    }
    let [d_tag] = d_tags.as_slice() else {
        return Err(reject("emoji entry must have exactly one d tag"));
    };
    let [emoji_tag] = emoji_tags.as_slice() else {
        return Err(reject("emoji entry must have exactly one emoji tag"));
    };
    let (Some(d), Some(shortcode), Some(url)) = (d_tag.get(1), emoji_tag.get(1), emoji_tag.get(2))
    else {
        return Err(reject(
            "emoji entry emoji tag must be [emoji, shortcode, url]",
        ));
    };
    let normalized = buzz_sdk::normalize_custom_emoji_shortcode(shortcode)
        .map_err(|err| reject(&err.to_string()))?;
    if *d != normalized || *shortcode != normalized {
        return Err(reject(
            "emoji entry d tag and emoji shortcode must equal the normalized shortcode",
        ));
    }
    buzz_sdk::check_custom_emoji_url(url).map_err(|err| reject(&err.to_string()))?;
    if event.content != buzz_sdk::emoji_entry_search_text(&normalized) {
        return Err(reject(
            "emoji entry content must equal the shortcode with _ and - replaced by spaces",
        ));
    }
    Ok(())
}

fn validate_reaction_emoji(event: &Event, emoji: &str) -> Result<(), IngestError> {
    let emoji_char_count = emoji.chars().count();
    if emoji_char_count <= 64 {
        return Ok(());
    }

    let Some(shortcode) = emoji
        .strip_prefix(':')
        .and_then(|value| value.strip_suffix(':'))
    else {
        return Err(IngestError::Rejected(format!(
            "invalid: reaction emoji exceeds 64 characters (got {emoji_char_count})"
        )));
    };
    let normalized = buzz_sdk::normalize_custom_emoji_shortcode(shortcode)
        .map_err(|err| IngestError::Rejected(format!("invalid: {err}")))?;
    if shortcode != normalized {
        return Err(IngestError::Rejected(
            "invalid: long custom emoji reaction shortcode must be canonical lowercase".into(),
        ));
    }
    let has_matching_tag = event.tags.iter().any(|tag| {
        let parts = tag.as_slice();
        parts.first().map(String::as_str) == Some("emoji")
            && parts.get(1).is_some_and(|value| value == shortcode)
    });
    if !has_matching_tag || emoji_char_count > buzz_sdk::MAX_CUSTOM_EMOJI_REACTION_LEN {
        return Err(IngestError::Rejected(format!(
            "invalid: reaction emoji exceeds 64 characters (got {emoji_char_count})"
        )));
    }
    Ok(())
}

/// A validated canvas `expected-revision` precondition.
///
/// The tag value is either the literal `none` (expect no canvas head yet) or a
/// 64-hex event ID (expect the live head to match it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CanvasRevisionSpec {
    /// Literal `none` — the writer expects no canvas head to exist.
    NoHead,
    /// A 32-byte event ID the live canvas head must equal.
    Head(Vec<u8>),
}

/// Parse the optional canvas `expected-revision` precondition from an event.
///
/// Returns `Ok(None)` when the tag is absent (backward-compatible unconditional
/// append). The tag shape is exactly `["expected-revision", value]`: a
/// one-element `["expected-revision"]` or any three-or-more-element form is
/// malformed and rejects `invalid:` — it is never treated as absent. At most
/// one `expected-revision` tag may be present. A single well-formed tag yields
/// `Some(spec)`.
pub(crate) fn parse_canvas_expected_revision(
    event: &Event,
) -> Result<Option<CanvasRevisionSpec>, IngestError> {
    let mut tags = event
        .tags
        .iter()
        .map(nostr::Tag::as_slice)
        .filter(|parts| parts.first().map(String::as_str) == Some("expected-revision"));

    let Some(tag) = tags.next() else {
        return Ok(None);
    };
    if tags.next().is_some() {
        return Err(IngestError::Rejected(
            "invalid: duplicate expected-revision tag".into(),
        ));
    }
    if tag.len() != 2 {
        return Err(IngestError::Rejected(
            "invalid: expected-revision tag must have exactly one value".into(),
        ));
    }
    let value = tag[1].as_str();

    if value == "none" {
        return Ok(Some(CanvasRevisionSpec::NoHead));
    }
    let bytes = hex::decode(value)
        .ok()
        .filter(|bytes| bytes.len() == 32)
        .ok_or_else(|| IngestError::Rejected("invalid: bad expected canvas revision".into()))?;
    Ok(Some(CanvasRevisionSpec::Head(bytes)))
}

/// How the HTTP caller authenticated (for [`IngestAuth::Http`]).
#[derive(Debug, Clone)]
pub enum HttpAuthMethod {
    /// `Authorization: Nostr <base64>` — NIP-98 HTTP Auth.
    Nip98,
    /// `X-Pubkey: <hex>` dev-mode header (backward compat during transition).
    DevPubkey,
}

/// Authentication context for event ingestion — transport-neutral.
#[derive(Debug, Clone)]
pub enum IngestAuth {
    /// WebSocket NIP-42 authenticated connection.
    Nip42 {
        /// The authenticated Nostr public key.
        pubkey: nostr::PublicKey,
        /// Permission scopes granted to this connection.
        scopes: Vec<Scope>,
        /// Token-level channel restriction, if the WebSocket auth used an API token.
        channel_ids: Option<Vec<Uuid>>,
        /// WebSocket connection identifier.
        conn_id: Uuid,
        /// The verifier's class for `pubkey` from a live NIP-FI assertion, if any.
        issuer: Option<buzz_auth::ActorClass>,
    },
    /// HTTP bridge authenticated request (NIP-98 or dev X-Pubkey).
    Http {
        /// The authenticated Nostr public key.
        pubkey: nostr::PublicKey,
        /// Permission scopes granted to this request.
        scopes: Vec<Scope>,
        /// How the HTTP request was authenticated.
        auth_method: HttpAuthMethod,
        /// The verifier's class for `pubkey` from a verified NIP-FI assertion, if any.
        issuer: Option<buzz_auth::ActorClass>,
    },
    /// The relay releasing a scheduled message for its author (NIP-SL). The
    /// author's signatures on the instruction and on the message stand in
    /// for a live session.
    Scheduled {
        /// The author of the scheduled message.
        pubkey: nostr::PublicKey,
    },
}

impl IngestAuth {
    /// The authenticated public key.
    pub fn pubkey(&self) -> &nostr::PublicKey {
        match self {
            Self::Nip42 { pubkey, .. } | Self::Http { pubkey, .. } | Self::Scheduled { pubkey } => {
                pubkey
            }
        }
    }

    /// Pubkey used for principal-scoped accounting and policy lookups.
    pub fn principal_pubkey_bytes(&self) -> Vec<u8> {
        self.pubkey().to_bytes().to_vec()
    }

    /// Permission scopes for this auth context.
    pub fn scopes(&self) -> &[Scope] {
        match self {
            Self::Nip42 { scopes, .. } | Self::Http { scopes, .. } => scopes,
            Self::Scheduled { .. } => &[Scope::MessagesWrite],
        }
    }

    /// WebSocket connection ID (Nip42 only).
    pub fn conn_id(&self) -> Option<Uuid> {
        match self {
            Self::Nip42 { conn_id, .. } => Some(*conn_id),
            Self::Http { .. } | Self::Scheduled { .. } => None,
        }
    }

    /// Token-level channel restriction (WS connections with scoped tokens — legacy).
    /// In pure Nostr mode this always returns None; channel access is enforced
    /// via NIP-29 membership checks instead.
    pub fn channel_ids(&self) -> Option<&[Uuid]> {
        match self {
            Self::Nip42 {
                channel_ids: Some(ids),
                ..
            } => Some(ids),
            _ => None,
        }
    }

    /// The class a verified NIP-FI assertion paired to `pubkey` states.
    pub fn issuer(&self) -> Option<buzz_auth::ActorClass> {
        match self {
            Self::Nip42 { issuer, .. } | Self::Http { issuer, .. } => *issuer,
            Self::Scheduled { .. } => None,
        }
    }

    /// Whether this auth context is an HTTP request (not WebSocket).
    pub fn is_http(&self) -> bool {
        matches!(self, Self::Http { .. })
    }
}

fn emit_product_feedback_success(
    tracer: &Arc<dyn buzz_conformance::Tracer>,
    tenant: &TenantContext,
    event: &Event,
    auth: &IngestAuth,
) {
    emit(
        tracer,
        TraceAction::WriteInsertGlobal {
            msg_id: msg_id_label(event.id.as_bytes()),
            claimed_community: claimed_community_from_event(event),
        },
        state_for_request(tenant, auth.pubkey()),
    );
}

/// Increment the rejection counter with a bounded reason and transport label.
///
/// Shared by the WS `EVENT` handler and the HTTP `POST /events` handler so
/// both transports feed the same series — `transport` distinguishes them so
/// existing WS-only dashboards aren't silently diluted by HTTP volume.
/// `reason` is one of a small closed set ("auth", "invalid", "scope",
/// "error") — bounded, no cardinality risk.
pub fn reject_with_transport(transport: &'static str, reason: &'static str) {
    metrics::counter!(
        "buzz_events_rejected_total",
        "transport" => transport,
        "reason" => reason
    )
    .increment(1);
}

fn valid_link_preview_text(value: &str, max: usize, allow_newlines: bool) -> bool {
    value.len() <= max
        && !value
            .chars()
            .any(|character| character.is_control() && !(allow_newlines && character == '\n'))
}

fn validate_link_preview_tags(event: &Event, media_base_url: &str) -> Result<(), String> {
    const MAX_SNAPSHOTS: usize = 8;
    const MAX_TITLE: usize = 300;
    const MAX_SITE: usize = 100;
    const MAX_DESCRIPTION: usize = 1000;

    let mut count = 0;
    let mut suppressed = false;
    let mut seen = std::collections::HashSet::new();
    for tag in event.tags.iter() {
        let parts = tag.as_slice();
        if parts.first().map(String::as_str) != Some("link-preview") {
            continue;
        }
        count += 1;
        if parts == ["link-preview", "none"] {
            if count > 1 {
                return Err("link-preview suppression cannot include snapshots".into());
            }
            suppressed = true;
            continue;
        }
        if suppressed
            || count > MAX_SNAPSHOTS
            || parts.len() != 11
            || parts[1] != "snapshot"
            || parts[2] != "1"
        {
            return Err("invalid link-preview snapshot tag".into());
        }
        let canonical =
            url::Url::parse(&parts[3]).map_err(|_| "invalid link-preview canonical URL")?;
        if canonical.scheme() != "https"
            || !canonical.username().is_empty()
            || canonical.password().is_some()
            || canonical.fragment().is_some()
            || !seen.insert(parts[3].clone())
            || !event.content.contains(&parts[3])
        {
            return Err("invalid link-preview canonical URL".into());
        }
        for (value, max, allow_newlines) in [
            (&parts[4], MAX_TITLE, false),
            (&parts[5], MAX_SITE, false),
            (&parts[6], MAX_DESCRIPTION, true),
        ] {
            if !valid_link_preview_text(value, max, allow_newlines) {
                return Err("invalid link-preview snapshot text".into());
            }
        }
        if !super::imeta::validate_local_image_media_pair(&parts[7], &parts[8], media_base_url)
            || !super::imeta::validate_local_image_media_pair(&parts[9], &parts[10], media_base_url)
        {
            return Err("link-preview media must reference matching local image blobs".into());
        }
    }
    Ok(())
}

/// Successful ingestion result.
pub struct IngestResult {
    /// Hex-encoded event ID.
    pub event_id: String,
    /// Whether the event was accepted.
    pub accepted: bool,
    /// Optional message (e.g. "duplicate:" for dedup).
    pub message: String,
}

/// Ingestion error — the caller maps this to their transport's error format.
#[derive(Debug)]
pub enum IngestError {
    /// Client error (bad event) — WS: OK false, HTTP: 400.
    Rejected(String),
    /// Canvas CAS precondition failure — WS: OK false, HTTP: 409.
    ///
    /// Emitted when a canvas write's `expected-revision` tag no longer matches
    /// the relay's canonical head: the revision is missing, has changed, or the
    /// new event does not supersede the current one.  Kept separate from
    /// [`IngestError::Rejected`] so the HTTP bridge can map it to
    /// `409 CONFLICT` while generic client mistakes remain `400 BAD_REQUEST`.
    CanvasConflict(String),
    /// Auth/scope error — WS: OK false, HTTP: 401/403.
    AuthFailed(String),
    /// Server error — WS: OK false, HTTP: 500.
    Internal(String),
    /// Shared migration admission refusal. HTTP returns 429 or 503 with Retry-After.
    Migration(crate::admission::migration::Refusal),
    /// A durable community-ban refusal, or the failed lookup that decides
    /// one. This is an admission refusal, so HTTP answers a verified agent
    /// token with NIP-FI's fixed denial. WS and token-less HTTP get `legacy`
    /// exactly as before.
    Ban {
        /// Whether the principal is banned or the lookup failed.
        refusal: BanRefusal,
        /// The error every non-NIP-FI response is built from.
        legacy: Box<IngestError>,
    },
    /// A NIP-FI deferred-action fence refusal (`NIP-FI.md` §Deferred actions):
    /// HTTP returns `403 text/plain` (`authorization denied\n`), while WS
    /// returns `OK false` with the carried `"restricted: authorization denied"` text.
    NipFiDenied(String),
}

/// Datastore spans record only the variant: every payload is response text
/// that can quote the event or the database error.
impl buzz_db::error::DatastoreSpanError for IngestError {
    fn span_error_type(&self) -> &'static str {
        match self {
            Self::Rejected(_) => "ingest_rejected",
            Self::CanvasConflict(_) => "ingest_canvas_conflict",
            Self::AuthFailed(_) => "ingest_auth_failed",
            Self::Internal(_) => "ingest_internal",
            Self::Migration(_) => "ingest_migration",
            Self::Ban { .. } => "ingest_ban",
            Self::NipFiDenied(_) => "ingest_nip_fi_denied",
        }
    }
}

/// Which admission outcome an [`IngestError::Ban`] carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BanRefusal {
    /// The principal is banned; the source says whose row decided it.
    Banned(crate::handlers::auth::BanSource),
    /// The restriction lookup failed, so no ban decision could be made.
    Unavailable,
}

impl BanRefusal {
    /// The ban refusal for a banned restriction snapshot.
    pub(crate) fn banned(restriction: &buzz_db::moderation::RestrictionState) -> Self {
        Self::Banned(crate::handlers::auth::BanSource::of(restriction))
    }
}

impl IngestError {
    /// A ban refusal answered with `legacy` outside NIP-FI agent HTTP.
    pub(crate) fn ban(refusal: BanRefusal, legacy: IngestError) -> Self {
        Self::Ban {
            refusal,
            legacy: Box::new(legacy.into_legacy()),
        }
    }

    /// The error every pre-existing transport mapping sees: a ban refusal
    /// becomes its legacy error, a NIP-FI deferred-action denial becomes
    /// `AuthFailed` for WS `OK`, and everything else is unchanged. Never
    /// returns [`Self::Ban`] or [`Self::NipFiDenied`].
    pub(crate) fn into_legacy(self) -> Self {
        match self {
            Self::Ban { legacy, .. } => *legacy,
            Self::NipFiDenied(msg) => Self::AuthFailed(msg),
            other => other,
        }
    }
}

/// Map the durable community write-fence lookup onto the ingest error taxonomy.
///
/// An inactive community is an authorization decision and keeps the exact
/// `restricted:` wire text the ephemeral path uses. A lookup outage is a
/// server fault and fails closed as `error:`/500 — a Postgres blip can
/// neither admit a write past the fence nor read as a client mistake.
pub(crate) fn map_serving_fence_state(
    active: Result<bool, buzz_db::DbError>,
) -> Result<(), IngestError> {
    match active {
        Ok(true) => Ok(()),
        Ok(false) => Err(IngestError::Rejected(
            "restricted: community writes are fenced".into(),
        )),
        Err(error) => Err(IngestError::Internal(format!(
            "error: checking community write fence: {error}"
        ))),
    }
}

fn map_relay_admin_error(error: super::relay_admin::RelayAdminError) -> IngestError {
    use super::relay_admin::RelayAdminError;
    match error {
        // Same wire prefix and HTTP status (403) as every other durable
        // restriction refusal — see the write-path gate below and `auth.rs`.
        RelayAdminError::Banned(source) => IngestError::ban(
            BanRefusal::Banned(source),
            IngestError::AuthFailed("blocked: you are banned from this community".to_string()),
        ),
        RelayAdminError::Rejected(reason) => IngestError::Rejected(format!("invalid: {reason}")),
        RelayAdminError::GrantWriteFailed => {
            IngestError::Internal("error: failed to set grant".to_string())
        }
        // Only the restriction lookup produces this arm.
        RelayAdminError::Internal(reason) => IngestError::ban(
            BanRefusal::Unavailable,
            IngestError::Internal(format!("error: {reason}")),
        ),
    }
}

fn map_push_accept_error(error: super::push_lease::AcceptError) -> IngestError {
    match error {
        super::push_lease::AcceptError::Validation(reason) => {
            IngestError::Rejected(format!("invalid: {reason}"))
        }
        super::push_lease::AcceptError::Internal(reason) => IngestError::Internal(reason),
    }
}

/// Determine the required scope for a given event kind.
///
/// Returns `Err` for unknown kinds — the relay rejects them.
fn required_scope_for_kind(kind: u32, event: &Event) -> Result<Scope, &'static str> {
    match kind {
        buzz_core::kind::KIND_GOVERNANCE_COMMAND
        | buzz_core::kind::KIND_GIT_EVIDENCE
        | buzz_core::kind::KIND_GIT_GRANT => Ok(Scope::ReposWrite),
        KIND_PROFILE => Ok(Scope::UsersWrite),
        KIND_TEXT_NOTE | KIND_LONG_FORM | buzz_core::kind::KIND_ARTIFACT => Ok(Scope::MessagesWrite),
        KIND_CONTACT_LIST | KIND_READ_STATE | KIND_USER_STATUS | KIND_AGENT_ENGRAM
        | KIND_EVENT_REMINDER | KIND_PERSONA | KIND_TEAM | KIND_MANAGED_AGENT
        | KIND_PRIVATE_MANAGED_AGENT | KIND_TEAM_CATALOG | super::push_lease::KIND_PUSH_LEASE
        | KIND_AGENT_ROLE_GRANT
        | buzz_core::kind::KIND_SCHEDULE_INSTRUCTION => Ok(Scope::UsersWrite),
        // NIP-AM: agent turn metrics are agent-authored global events (encrypted to owner).
        KIND_AGENT_TURN_METRIC => Ok(Scope::MessagesWrite),
        // NIP-56 reports are ordinary member writes into the mod-only queue.
        // Ingest persists them to `moderation_reports` and suppresses public
        // storage/fanout; reports are signals, never enforcement triggers.
        KIND_REPORT | KIND_PRODUCT_FEEDBACK => Ok(Scope::MessagesWrite),
        // Community moderation commands are direct, mod-authz-gated writes.
        // Scope only proves the transport can submit message writes; the
        // command handler owns role/capability authorization.
        k if buzz_core::kind::is_moderation_command_kind(k) => Ok(Scope::MessagesWrite),
        // NIP-51 standard lists and NIP-65 relay list — user-owned global state,
        // same ownership shape as kind:3 (contacts) and kind:0 (profile).
        KIND_MUTE_LIST
        | KIND_PIN_LIST
        | KIND_NIP65_RELAY_LIST_METADATA
        | KIND_BOOKMARK_LIST
        | KIND_FOLLOW_SET
        | KIND_BOOKMARK_SET
        // NIP-30/NIP-51: per-user custom emoji set (30030) and emoji list (10030).
        // User-owned global state, keyed by (pubkey, kind[, d_tag]); the workspace
        // palette is the client-side union of every member's own set.
        | KIND_EMOJI_SET
        | KIND_EMOJI_LIST
        // One entry per emoji (30180), keyed by (pubkey, kind, d_tag).
        | KIND_EMOJI_ENTRY
        | KIND_AGENT_PROFILE => Ok(Scope::UsersWrite),
        KIND_DELETION
        | KIND_REACTION
        | KIND_GIFT_WRAP
        | KIND_STREAM_MESSAGE
        | KIND_STREAM_MESSAGE_V2
        | KIND_NIP29_DELETE_EVENT
        | KIND_STREAM_MESSAGE_EDIT
        | KIND_STREAM_MESSAGE_PINNED
        | KIND_STREAM_MESSAGE_BOOKMARKED
        | KIND_STREAM_MESSAGE_SCHEDULED
        | KIND_STREAM_REMINDER
        | KIND_STREAM_MESSAGE_DIFF
        | KIND_PIN_MESSAGE
        | KIND_UNPIN_MESSAGE
        | KIND_FORUM_POST
        | KIND_FORUM_VOTE
        | KIND_FORUM_COMMENT => Ok(Scope::MessagesWrite),
        KIND_NIP29_PUT_USER
        | KIND_NIP29_REMOVE_USER
        | KIND_NIP29_DELETE_GROUP
        | buzz_core::kind::KIND_NIP29_REQUEST_DECISION
        | KIND_SOLO_MEMBER_ROLE => {
            Ok(Scope::AdminChannels)
        }
        // NIP-43: relay membership admin commands (9030–9032) + Buzz
        // community admin commands (9033, 9034).
        k if is_relay_admin_kind(k) => Ok(Scope::AdminUsers),
        // NIP-IA: identity archive/unarchive requests (9035/9036).
        // Scope is intentionally UsersWrite, not AdminUsers: NIP-IA's self and
        // owner-of-agent paths are open to ordinary users (a user retiring their
        // own key, or an owner archiving their agent). Real authorization is the
        // consent-path check inside handle_identity_archive_event — the relay
        // verifies self / admin-role / owner-via-live-kind:0 there. This gate
        // only ensures the actor can write user-scoped state, which any
        // profile-publishing user already holds.
        KIND_IA_ARCHIVE_REQUEST | KIND_IA_UNARCHIVE_REQUEST => Ok(Scope::UsersWrite),
        KIND_NIP29_EDIT_METADATA => {
            // kind:9002 scope split: archived or auto_join tag → AdminChannels,
            // else ChannelsWrite
            let has_admin_tag = event.tags.iter().any(|t| {
                let k = t.kind().to_string();
                k == "archived" || k == "auto_join"
            });
            if has_admin_tag {
                Ok(Scope::AdminChannels)
            } else {
                Ok(Scope::ChannelsWrite)
            }
        }
        KIND_NIP29_CREATE_GROUP | KIND_CANVAS => Ok(Scope::ChannelsWrite),
        KIND_NIP29_JOIN_REQUEST | KIND_NIP29_LEAVE_REQUEST | KIND_NIP43_LEAVE_REQUEST => {
            Ok(Scope::ChannelsRead)
        }
        // Huddle lifecycle events + guidelines
        KIND_HUDDLE_STARTED
        | KIND_HUDDLE_PARTICIPANT_JOINED
        | KIND_HUDDLE_PARTICIPANT_LEFT
        | KIND_HUDDLE_ENDED
        | KIND_HUDDLE_GUIDELINES => Ok(Scope::ChannelsWrite),
        // NIP-34: Git repository events
        KIND_GIT_REPO_ANNOUNCEMENT | KIND_GIT_REPO_STATE => Ok(Scope::ReposWrite),
        // NIP-MP: a project is repository metadata — grouping repositories needs
        // the same scope as announcing them.
        KIND_PROJECT => Ok(Scope::ReposWrite),
        KIND_GIT_PATCH
        | KIND_GIT_PULL_REQUEST
        | KIND_GIT_PR_UPDATE
        | KIND_GIT_ISSUE
        | KIND_GIT_STATUS_OPEN
        | KIND_GIT_STATUS_MERGED
        | KIND_GIT_STATUS_CLOSED
        | KIND_GIT_STATUS_DRAFT => Ok(Scope::MessagesWrite),
        // Command kinds — DM management, workflows, approvals
        KIND_DM_OPEN | KIND_DM_ADD_MEMBER | KIND_DM_HIDE => Ok(Scope::MessagesWrite),
        KIND_WORKFLOW_DEF | KIND_WORKFLOW_TRIGGER => Ok(Scope::MessagesWrite),
        KIND_APPROVAL_GRANT | KIND_APPROVAL_DENY => Ok(Scope::MessagesWrite),
        _ => Err("restricted: unknown event kind"),
    }
}

/// Refuse an event whose `h` tag names the all-zero UUID.
///
/// The all-zero UUID is the relay's home id: the value stored for rows that
/// belong to no channel. It is never a channel a client can name, so an `h`
/// tag carrying it must not reach the store, where it would read back as a
/// channel-less row.
fn reject_home_id_h_tag(event: &Event) -> Result<(), IngestError> {
    let names_home_id = event.tags.iter().any(|tag| {
        tag.kind().to_string() == "h"
            && tag
                .content()
                .and_then(|val| val.parse::<Uuid>().ok())
                .is_some_and(|id| id.is_nil())
    });
    if names_home_id {
        return Err(IngestError::Rejected(
            "invalid: channel ID is reserved".into(),
        ));
    }
    Ok(())
}

/// Extract a channel UUID from the `"h"` NIP-29 group tag.
pub(crate) fn extract_channel_id(event: &Event) -> Option<Uuid> {
    for tag in event.tags.iter() {
        if tag.kind().to_string() == "h" {
            if let Some(val) = tag.content() {
                if let Ok(id) = val.parse::<Uuid>() {
                    return Some(id);
                }
            }
        }
    }
    None
}

/// Result of resolving a reaction's target channel.
pub(crate) enum ReactionChannelResult {
    Channel(Uuid),
    NoChannel,
    /// Missing, soft-deleted, or not readable by the reactor.
    NotFound,
    NoTarget,
    DbError(String),
}

/// Rejection for a reaction whose target is missing or unusable by the sender.
/// Every such target gets this text, so it never reveals whether, or where,
/// the target exists.
const REACTION_TARGET_NOT_FOUND: &str = "reaction target event not found";

/// Derive channel_id from the target event for NIP-25 reactions. A target
/// `reader` may not read resolves as `NotFound`.
pub(crate) async fn derive_reaction_channel(
    community_id: CommunityId,
    db: &buzz_db::Db,
    event: &Event,
    reader: &[u8],
) -> ReactionChannelResult {
    let target_hex = match event.tags.iter().rev().find_map(|tag| {
        if tag.kind().to_string() == "e" {
            tag.content().and_then(|v| {
                if v.len() == 64 && v.chars().all(|c| c.is_ascii_hexdigit()) {
                    Some(v.to_string())
                } else {
                    None
                }
            })
        } else {
            None
        }
    }) {
        Some(h) => h,
        None => return ReactionChannelResult::NoTarget,
    };

    let id_bytes = match hex::decode(&target_hex) {
        Ok(b) if b.len() == 32 => b,
        _ => return ReactionChannelResult::NoTarget,
    };

    match db
        .get_event_by_id_for_event_write(buzz_db::Scope::Community(community_id), &id_bytes)
        .await
    {
        Ok(Some(target)) if !super::req::event_visible_to_reader(&target.event, reader) => {
            ReactionChannelResult::NotFound
        }
        Ok(Some(target)) => match target.channel_id {
            Some(ch_id) => ReactionChannelResult::Channel(ch_id),
            None => ReactionChannelResult::NoChannel,
        },
        Ok(None) => ReactionChannelResult::NotFound,
        Err(e) => ReactionChannelResult::DbError(e.to_string()),
    }
}

/// Kinds that are always global (`channel_id = NULL`).
///
/// If a client includes a stray `h` tag on these kinds, the ingest pipeline
/// sets `channel_id = None` — these events are never channel-scoped.
///
/// Note: the raw `h` tag remains on the stored event (Nostr events are signed,
/// so tags cannot be stripped without invalidating the signature). The read-path
/// filter matching in `filter.rs` treats explicit `h` tags as authoritative,
/// which means a stray `h` tag can still match `#h` queries. This is a known
/// limitation affecting all global-only kinds and should be addressed in the
/// filter layer as a follow-up.
pub(crate) fn is_global_only_kind(kind: u32) -> bool {
    matches!(
        kind,
        KIND_PROFILE
            | KIND_TEXT_NOTE
            | KIND_CONTACT_LIST
            | KIND_LONG_FORM
            | KIND_USER_STATUS
            | KIND_READ_STATE
            // NIP-51 standard lists + sets and NIP-65 relay list — user-owned global state.
            // Same as kind:3 (contacts): keyed by (pubkey, kind) or (pubkey, kind, d_tag),
            // never channel-scoped. A stray `h` tag must not channel-scope them.
            | KIND_MUTE_LIST
            | KIND_PIN_LIST
            | KIND_NIP65_RELAY_LIST_METADATA
            | KIND_BOOKMARK_LIST
            | KIND_FOLLOW_SET
            | KIND_BOOKMARK_SET
            // NIP-30 custom emoji set (30030) + emoji list (10030): user-owned,
            // keyed by (pubkey, kind[, d_tag]). A stray `h` tag must not channel-scope them.
            | KIND_EMOJI_SET
            | KIND_EMOJI_LIST
            // Custom emoji entry (30180): same ownership shape, never channel-scoped.
            | KIND_EMOJI_ENTRY
            // NIP-AE agent engrams are addressed by (pubkey_a, kind, d_tag); never channel-scoped.
            | KIND_AGENT_ENGRAM
            // NIP-ER event reminders are addressed by (pubkey, kind, d_tag); never channel-scoped.
            | KIND_EVENT_REMINDER
            // Agent profile (10100): user-owned replaceable, keyed by pubkey.
            | KIND_AGENT_PROFILE
            // NIP-AP: persona definitions (30175): owner-authored, keyed by (pubkey, kind, d_tag).
            | KIND_PERSONA
            // NIP-AP: team (30176) + managed-agent (30177) definitions and the
            // team-catalog projection (30178): owner-authored, keyed by
            // (pubkey, kind, d_tag). A stray `h` tag must not channel-scope them.
            | KIND_TEAM
            | KIND_MANAGED_AGENT
            | KIND_PRIVATE_MANAGED_AGENT
            | KIND_TEAM_CATALOG
            // NIP-OA role grants (30181): owner-signed, keyed by (owner, kind, d_tag).
            | KIND_AGENT_ROLE_GRANT
            // NIP-34: git events use `a` tags (repo reference), not `h` tags (channel scope).
            // Parameterized replaceable kinds are keyed by (pubkey, kind, d_tag).
            | KIND_GIT_REPO_ANNOUNCEMENT
            | KIND_GIT_REPO_STATE
            | KIND_GIT_PATCH
            | KIND_GIT_PULL_REQUEST
            | KIND_GIT_PR_UPDATE
            | KIND_GIT_ISSUE
            | KIND_GIT_STATUS_OPEN
            | KIND_GIT_STATUS_MERGED
            | KIND_GIT_STATUS_CLOSED
            | KIND_GIT_STATUS_DRAFT
            // NIP-MP: projects are addressed by (pubkey, kind, d_tag). The
            // `buzz-channel` tag is a metadata reference, not a routing directive,
            // so a project's state is never channel-scoped.
            | KIND_PROJECT
            // Community moderation commands (9040–9044): community-global
            // direct commands, same model as the NIP-43 9030-series. A stray
            // `h` tag must never channel-scope them (pinned contract —
            // handlers/moderation_commands.rs routing docs).
            | buzz_core::kind::KIND_GOVERNANCE_COMMAND
            | buzz_core::kind::KIND_GIT_EVIDENCE
            | buzz_core::kind::KIND_GIT_GRANT
            | KIND_MODERATION_BAN
            | KIND_MODERATION_UNBAN
            | KIND_MODERATION_TIMEOUT
            | KIND_MODERATION_UNTIMEOUT
            | KIND_MODERATION_RESOLVE_REPORT
            // NIP-43: relay admin commands and leave requests are global — they
            // must never be channel-scoped, even if the event carries a stray `h` tag.
            | RELAY_ADMIN_ADD_MEMBER
            | RELAY_ADMIN_REMOVE_MEMBER
            | RELAY_ADMIN_CHANGE_ROLE
            | RELAY_ADMIN_SET_WORKSPACE_PROFILE
            | RELAY_ADMIN_SET_GRANT
            | KIND_NIP43_LEAVE_REQUEST
            // NIP-IA: identity archive/unarchive requests drive relay-global
            // archive state (8002/8003/13535) and are audited as global request
            // events. A stray `h` tag must not channel-scope them.
            | KIND_IA_ARCHIVE_REQUEST
            | KIND_IA_UNARCHIVE_REQUEST
            // NIP-AM: agent turn metrics are owner-scoped global events.
            // Channel identity is encrypted inside the payload — no `h` tag.
            | KIND_AGENT_TURN_METRIC
            // NIP-PL leases are author-owned, addressable global state.
            | super::push_lease::KIND_PUSH_LEASE
            // NIP-SL instructions are author-owned and carry no `h` tag.
            | buzz_core::kind::KIND_SCHEDULE_INSTRUCTION
    )
}

/// Kinds that require an `h` tag for channel scoping.
pub(crate) fn requires_h_channel_scope(kind: u32) -> bool {
    matches!(
        kind,
        KIND_STREAM_MESSAGE
            | KIND_STREAM_MESSAGE_V2
            | KIND_STREAM_MESSAGE_EDIT
            | KIND_STREAM_MESSAGE_PINNED
            | KIND_STREAM_MESSAGE_BOOKMARKED
            | KIND_STREAM_MESSAGE_SCHEDULED
            | KIND_STREAM_REMINDER
            | KIND_STREAM_MESSAGE_DIFF
            | KIND_PIN_MESSAGE
            | KIND_UNPIN_MESSAGE
            | KIND_CANVAS
            | KIND_FORUM_POST
            | KIND_FORUM_VOTE
            | KIND_FORUM_COMMENT
            // NIP-29 admin kinds (except CREATE_GROUP which creates the channel)
            | KIND_NIP29_PUT_USER
            | KIND_NIP29_REMOVE_USER
            | KIND_NIP29_EDIT_METADATA
            | KIND_NIP29_DELETE_EVENT
            | KIND_NIP29_DELETE_GROUP
            | KIND_NIP29_LEAVE_REQUEST
            | buzz_core::kind::KIND_NIP29_REQUEST_DECISION
            | KIND_SOLO_MEMBER_ROLE
            // Huddle lifecycle events + guidelines
            | KIND_HUDDLE_STARTED
            | KIND_HUDDLE_PARTICIPANT_JOINED
            | KIND_HUDDLE_PARTICIPANT_LEFT
            | KIND_HUDDLE_ENDED
            | KIND_HUDDLE_GUIDELINES
    )
}

/// Which channel-write rule an event must pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChannelWrite {
    /// What a [`buzz_db::channel::MemberRole::Writer`] may do: post a chat
    /// message or a thread reply, react, and edit or delete its own events.
    /// Members whose role may post ([`buzz_db::channel::MemberRole::can_post`]),
    /// never guests; and non-members only in an open channel with
    /// `join_role = member` and `admin_adds` off.
    Chat,
    /// Every other content or channel-state write (artifacts, canvas, forum,
    /// pins, huddles, topic, typing, diffs and so on). Members whose role may
    /// write in the channel
    /// ([`buzz_db::channel::MemberRole::can_write_channel`]), never guests or
    /// writers; and non-members only in an open channel with
    /// `join_role = member` and `admin_adds` off.
    Post,
    /// Membership changes (put-user, remove-user, leave, Solo member role).
    /// Any active member, writer included, or anyone in an open channel. The
    /// role table does not apply here: a guest or writer must still be able to
    /// leave, and `decide_put_user` owns who may add whom.
    Membership,
}

impl ChannelWrite {
    /// The rule for an event kind that passes the generic channel gate.
    ///
    /// Only the kinds below are open to a writer. Every other kind needs a
    /// poster with full channel authority, so a kind added later is denied to
    /// writers until someone decides otherwise here. Deliberately not open to
    /// writers: forum posts, comments and votes, message diffs, pins,
    /// bookmarks, scheduled messages and reminders, typing indicators,
    /// artifacts, canvas, and huddle events.
    pub(crate) fn for_kind(kind: u32) -> Self {
        match kind {
            KIND_NIP29_PUT_USER
            | KIND_NIP29_REMOVE_USER
            | KIND_NIP29_LEAVE_REQUEST
            | KIND_SOLO_MEMBER_ROLE => Self::Membership,
            // Chat messages, thread replies (the same kinds), reactions, and
            // edits and deletions (each validated as the author's own).
            KIND_STREAM_MESSAGE
            | KIND_STREAM_MESSAGE_V2
            | KIND_STREAM_MESSAGE_EDIT
            | KIND_REACTION
            | KIND_DELETION
            | KIND_NIP29_DELETE_EVENT => Self::Chat,
            _ => Self::Post,
        }
    }

    /// The rule for an author editing or deleting its own event of `kind`.
    /// A chat target needs a [`Self::Chat`] write; any other target needs the
    /// authority to post it again ([`Self::Post`]), so a writer cannot edit a
    /// forum post or delete an artifact revision it wrote as a member.
    pub(crate) fn for_own_target_kind(kind: u32) -> Self {
        match Self::for_kind(kind) {
            Self::Chat => Self::Chat,
            Self::Post | Self::Membership => Self::Post,
        }
    }
}

const NOT_A_CHANNEL_MEMBER: &str = "restricted: not a channel member";
const MEMBERS_ONLY_POSTING: &str = "restricted: only members can post in this channel";

/// The channel write gate: member OR open-visibility channel, plus, for
/// [`ChannelWrite::Chat`] and [`ChannelWrite::Post`], the role-table write rule
/// ([`may_post`]).
///
/// Read and write authority differ here. `is_member_cached` is **read**
/// authority and is false for a writer; a writer's write authority comes from
/// its role row ([`may_post`]). `ChannelWrite::Membership` accepts any active
/// member, so a writer can leave.
///
/// `channel` is the request's already-fetched channel row, when the caller has
/// one (E1 within-request threading; correctness ruling §4.8). Callers without
/// a row pass `None` and the gate reads the DB directly when it needs the row.
///
/// Returns `Ok(())` if allowed, `Err(reason)` if denied.
pub(crate) async fn check_channel_membership(
    community_id: CommunityId,
    state: &AppState,
    ch_id: Uuid,
    pubkey_bytes: &[u8],
    channel: Option<&buzz_db::channel::ChannelRecord>,
    write: ChannelWrite,
) -> Result<(), IngestError> {
    let is_member = state
        .is_member_cached(community_id, ch_id, pubkey_bytes)
        .await
        .map_err(|e| IngestError::Internal(format!("error: database error: {e}")))?;
    if is_member && write == ChannelWrite::Membership {
        return Ok(());
    }
    let fetched;
    let channel = match channel {
        Some(ch) => ch,
        None => match state
            .db
            .get_channel_for_event_write(buzz_db::Scope::Channel(community_id, ch_id))
            .await
        {
            Ok(ch) => {
                fetched = ch;
                &fetched
            }
            Err(_) if !is_member => {
                return Err(IngestError::Rejected(NOT_A_CHANNEL_MEMBER.to_string()))
            }
            Err(buzz_db::DbError::ChannelNotFound(_)) => {
                return Err(IngestError::Rejected(
                    "invalid: channel not found".to_string(),
                ));
            }
            Err(e) => return Err(IngestError::Internal(format!("error: database error: {e}"))),
        },
    };
    if write == ChannelWrite::Membership {
        // Not a reader. An active writer is still a member for leaving.
        if !is_member
            && channel.visibility != "open"
            && !is_active_writer(state, community_id, ch_id, pubkey_bytes)
                .await
                .map_err(|e| IngestError::Internal(format!("error: database error: {e}")))?
        {
            return Err(IngestError::Rejected(NOT_A_CHANNEL_MEMBER.to_string()));
        }
        return Ok(());
    }
    if !is_member && channel.visibility != "open" {
        // A private channel admits a non-reader only as a writer, and only for
        // what a writer may do.
        if write != ChannelWrite::Chat
            || !is_active_writer(state, community_id, ch_id, pubkey_bytes)
                .await
                .map_err(|e| IngestError::Internal(format!("error: database error: {e}")))?
        {
            return Err(IngestError::Rejected(NOT_A_CHANNEL_MEMBER.to_string()));
        }
        return Ok(());
    }
    if !may_post(
        state,
        community_id,
        ch_id,
        pubkey_bytes,
        channel,
        is_member,
        write,
    )
    .await
    .map_err(|e| IngestError::Internal(format!("error: database error: {e}")))?
    {
        return Err(IngestError::Rejected(MEMBERS_ONLY_POSTING.to_string()));
    }
    Ok(())
}

/// Whether `pubkey` holds an active `writer` row in the channel. This is the
/// only way a non-reader gets write authority; a point read on the writer, so
/// callers reach it only when the membership snapshot already said "not a
/// reader" and the answer can change the outcome.
async fn is_active_writer(
    state: &AppState,
    community_id: CommunityId,
    ch_id: Uuid,
    pubkey_bytes: &[u8],
) -> Result<bool, buzz_db::DbError> {
    let role = state
        .db
        .get_member_role(buzz_db::Scope::Channel(community_id, ch_id), pubkey_bytes)
        .await?;
    Ok(role.as_deref() == Some(buzz_db::channel::MemberRole::Writer.as_str()))
}

/// The role-table write rule, for an actor that already passed the
/// read/membership gate of `channel`. `write` is [`ChannelWrite::Chat`] or
/// [`ChannelWrite::Post`].
///
/// Roles mean the same thing in every channel: an active member may write
/// when its role may do so ([`buzz_db::channel::MemberRole::can_post`] for
/// `Chat`, [`buzz_db::channel::MemberRole::can_write_channel`] for `Post`), so
/// a guest never may, and a writer only for `Chat`. A non-member may write only
/// where joining would give a role that can write: an open channel with
/// `join_role = member` and `admin_adds` off, unless it holds a writer row,
/// which keeps the writer rule even there. An unknown stored `join_role` fails
/// closed to `guest`.
///
/// `is_member` is read authority (the membership snapshot), so it is false for
/// a writer; a non-member that is not a writer takes the open-channel rule.
pub(crate) async fn may_post(
    state: &AppState,
    community_id: CommunityId,
    ch_id: Uuid,
    pubkey_bytes: &[u8],
    channel: &buzz_db::channel::ChannelRecord,
    is_member: bool,
    write: ChannelWrite,
) -> Result<bool, buzz_db::DbError> {
    if !is_member {
        let open_for_all =
            non_member_may_post(&channel.visibility, &channel.join_role, channel.admin_adds);
        if open_for_all && write == ChannelWrite::Chat {
            // Allowed whether or not the actor is a writer: skip the read.
            return Ok(true);
        }
        // A writer keeps the writer rule in an open channel. Only open
        // channels reach here without a writer row being the sole way in.
        if is_active_writer(state, community_id, ch_id, pubkey_bytes).await? {
            return Ok(write == ChannelWrite::Chat);
        }
        return Ok(open_for_all);
    }
    let role = state
        .db
        .get_member_role(buzz_db::Scope::Channel(community_id, ch_id), pubkey_bytes)
        .await?;
    Ok(role_may_post(role.as_deref(), write))
}

/// [`may_post`] for an active member whose stored role is `role`. A missing
/// or unknown role cannot post.
pub(crate) fn role_may_post(role: Option<&str>, write: ChannelWrite) -> bool {
    role.and_then(|r| r.parse::<buzz_db::channel::MemberRole>().ok())
        .is_some_and(|r| match write {
            ChannelWrite::Chat => r.can_post(),
            ChannelWrite::Post => r.can_write_channel(),
            // Not a role-table rule: any active role may leave.
            ChannelWrite::Membership => true,
        })
}

/// [`may_post`] for a non-member: only an open channel whose `join_role`
/// (failing closed to `guest`) is `member`, and that a non-member may join:
/// not one with `admin_adds` on.
pub(crate) fn non_member_may_post(visibility: &str, join_role: &str, admin_adds: bool) -> bool {
    use buzz_db::channel::ChannelJoinRole;
    visibility == "open"
        && !admin_adds
        && ChannelJoinRole::parse_fail_closed(join_role) == ChannelJoinRole::Member
}

/// The kind-9 channel write gates (token scope, membership or open channel,
/// not archived) for a channel other than the event's own `h`.
pub(crate) async fn check_channel_write(
    tenant: &TenantContext,
    state: &AppState,
    auth: &IngestAuth,
    ch_id: Uuid,
) -> Result<(), IngestError> {
    check_token_channel_access(auth, ch_id).map_err(IngestError::Rejected)?;
    let channel = load_channel_for_write(tenant, state, ch_id).await?;
    check_channel_membership(
        tenant.community(),
        state,
        ch_id,
        &auth.pubkey().to_bytes(),
        channel.as_ref(),
        ChannelWrite::Post,
    )
    .await?;
    if channel.is_some_and(|ch| ch.archived_at.is_some()) {
        return Err(IngestError::Rejected("invalid: channel is archived".into()));
    }
    Ok(())
}

/// Load the channel row for the write gates. A missing row is `Ok(None)`, and
/// callers keep their missing-row behavior. Any other lookup error is returned
/// as an internal error, so the write is denied instead of silently skipping
/// the archive check.
pub(crate) async fn load_channel_for_write(
    tenant: &TenantContext,
    state: &AppState,
    ch_id: Uuid,
) -> Result<Option<buzz_db::channel::ChannelRecord>, IngestError> {
    match state
        .db
        .get_channel_for_event_write(buzz_db::Scope::Channel(tenant.community(), ch_id))
        .await
    {
        Ok(channel) => Ok(Some(channel)),
        Err(buzz_db::DbError::ChannelNotFound(_)) => Ok(None),
        Err(e) => Err(IngestError::Internal(format!("error: database error: {e}"))),
    }
}

fn check_token_channel_access(auth: &IngestAuth, channel_id: Uuid) -> Result<(), String> {
    if let Some(allowed) = auth.channel_ids() {
        if !allowed.contains(&channel_id) {
            return Err("restricted: token does not have access to this channel".to_string());
        }
    }
    Ok(())
}

/// Owned thread metadata for the DB insert.
pub(crate) struct ThreadMetadataOwned {
    pub event_id: Vec<u8>,
    pub event_created_at: chrono::DateTime<Utc>,
    pub channel_id: Uuid,
    pub parent_event_id: Vec<u8>,
    pub parent_event_created_at: chrono::DateTime<Utc>,
    pub root_event_id: Vec<u8>,
    pub root_event_created_at: chrono::DateTime<Utc>,
    pub depth: i32,
    pub broadcast: bool,
}

impl ThreadMetadataOwned {
    pub fn as_params(&self) -> buzz_db::event::ThreadMetadataParams<'_> {
        buzz_db::event::ThreadMetadataParams {
            event_id: &self.event_id,
            event_created_at: self.event_created_at,
            channel_id: self.channel_id,
            parent_event_id: Some(&self.parent_event_id),
            parent_event_created_at: Some(self.parent_event_created_at),
            root_event_id: Some(&self.root_event_id),
            root_event_created_at: Some(self.root_event_created_at),
            depth: self.depth,
            broadcast: self.broadcast,
        }
    }
}

/// Whether `target` is in `channel_id` and readable by `reader`. Write paths
/// that reference an event reject a target failing this exactly as a missing
/// one, so the rejection never reveals whether, or where, the target exists.
///
/// A NIP-PM pin or unpin command is never such a target. Account erasure
/// removes a command without keeping it as a thread ancestor.
fn target_readable_in_channel(
    target: &buzz_core::StoredEvent,
    channel_id: Uuid,
    reader: &[u8],
) -> bool {
    target.channel_id == Some(channel_id)
        && !matches!(
            event_kind_u32(&target.event),
            KIND_PIN_MESSAGE | KIND_UNPIN_MESSAGE
        )
        && super::req::event_visible_to_reader(&target.event, reader)
}

/// Resolve NIP-10 thread ancestry from e-tags.
pub(crate) async fn resolve_nip10_thread_meta(
    community_id: CommunityId,
    event: &Event,
    channel_id: Uuid,
    state: &AppState,
) -> Result<Option<ThreadMetadataOwned>, IngestError> {
    let markers = buzz_core::nip10::parse_thread_markers(&event.tags);

    let (root_hex, parent_hex) = match markers.resolve() {
        Some(pair) => pair,
        None => return Ok(None),
    };

    let parent_bytes = hex::decode(&parent_hex)
        .map_err(|_| IngestError::Rejected("invalid: invalid parent event ID hex".to_string()))?;

    let (parent_event_result, parent_meta_result) = tokio::join!(
        state.db.get_event_by_id_for_event_write(
            buzz_db::Scope::Channel(community_id, channel_id),
            &parent_bytes
        ),
        state.db.get_thread_metadata_by_event(
            buzz_db::Scope::Channel(community_id, channel_id),
            &parent_bytes
        ),
    );

    let reader = effective_message_author(event, &state.relay_keypair.public_key());
    let parent_event = parent_event_result
        .map_err(|e| IngestError::Internal(format!("error: db error looking up parent: {e}")))?
        .filter(|parent| target_readable_in_channel(parent, channel_id, &reader))
        .ok_or_else(|| IngestError::Rejected("invalid: reply parent not found".to_string()))?;

    let parent_created =
        chrono::DateTime::from_timestamp(parent_event.event.created_at.as_secs() as i64, 0)
            .unwrap_or_else(Utc::now);

    let client_root_bytes = hex::decode(&root_hex)
        .map_err(|_| IngestError::Rejected("invalid: invalid root event ID hex".to_string()))?;

    let parent_meta = parent_meta_result.map_err(|e| {
        IngestError::Internal(format!("error: db error looking up thread metadata: {e}"))
    })?;

    let (final_root_bytes, root_created, depth) = match parent_meta {
        Some(meta) => {
            let effective_root = meta.root_event_id.unwrap_or_else(|| parent_bytes.clone());
            if client_root_bytes != effective_root {
                return Err(IngestError::Rejected(
                    "invalid: root tag does not match thread ancestry".to_string(),
                ));
            }
            let root_ts = if let Ok(Some(root_ev)) = state
                .db
                .get_event_by_id_for_event_write(
                    buzz_db::Scope::Channel(community_id, channel_id),
                    &effective_root,
                )
                .await
            {
                chrono::DateTime::from_timestamp(root_ev.event.created_at.as_secs() as i64, 0)
                    .unwrap_or(parent_created)
            } else {
                parent_created
            };
            let depth = meta.depth + 1;
            if depth > 100 {
                return Err(IngestError::Rejected(
                    "invalid: thread depth limit exceeded".to_string(),
                ));
            }
            (effective_root, root_ts, depth)
        }
        None => {
            let (parent_root, root_created, depth) = derive_ancestry_from_parent_tags(
                community_id,
                &parent_event.event,
                &parent_bytes,
                parent_created,
                state,
            )
            .await;

            if client_root_bytes != parent_root {
                return Err(IngestError::Rejected(
                    "invalid: root tag does not match thread ancestry".to_string(),
                ));
            }
            (parent_root, root_created, depth)
        }
    };

    let broadcast = event.tags.iter().any(|t| {
        let parts = t.as_slice();
        parts.len() >= 2 && parts[0] == "broadcast" && parts[1] == "1"
    });

    let event_created_at = chrono::DateTime::from_timestamp(event.created_at.as_secs() as i64, 0)
        .unwrap_or_else(Utc::now);

    Ok(Some(ThreadMetadataOwned {
        event_id: event.id.as_bytes().to_vec(),
        event_created_at,
        channel_id,
        parent_event_id: parent_bytes,
        parent_event_created_at: parent_created,
        root_event_id: final_root_bytes,
        root_event_created_at: root_created,
        depth,
        broadcast,
    }))
}

/// Recover a reply's thread ancestry from its *parent's* NIP-10 tags when the
/// parent has **no** `thread_metadata` row (legacy or not-yet-indexed events).
///
/// The parent's markers are first collapsed through `ThreadMarkers::resolve()`:
/// a `root`+`reply` parent carries its marked root, a `reply`-only parent carries
/// its reply target as root, and a root-only/malformed/unmarked parent is itself
/// top-level and its own root. Depth is 1 when the parent is the root and 2
/// otherwise — a reply to a nested-but-unindexed parent must not be mistaken for
/// a top-level reply.
///
/// Shared by [`resolve_nip10_thread_meta`] (client path) and
/// [`resolve_relay_reply_thread_meta`] (workflow path) so the two cannot
/// diverge. Returns `(root_event_id, root_event_created_at, depth)`.
async fn derive_ancestry_from_parent_tags(
    community_id: CommunityId,
    parent_event: &Event,
    parent_bytes: &[u8],
    parent_created: chrono::DateTime<Utc>,
    state: &AppState,
) -> (Vec<u8>, chrono::DateTime<Utc>, i32) {
    let marked_ancestor = |id_hex: &str| hex::decode(id_hex).ok().filter(|b| b.len() == 32);
    let markers = buzz_core::nip10::parse_thread_markers(&parent_event.tags);
    let parent_root = markers
        .resolve()
        .map(|(root, _)| root)
        .as_deref()
        .and_then(marked_ancestor)
        .unwrap_or_else(|| parent_bytes.to_vec());

    if parent_root.as_slice() == parent_bytes {
        (parent_root, parent_created, 1)
    } else {
        // The root id comes from the legacy parent's tags, so the root can be
        // in any channel: this lookup by id stays cross-scope. Lookups by id
        // read only the community key today, so a test can't yet tell `Home`
        // from `Channel(parent)` here. That check waits until routing reads
        // the channel key.
        let root_created = if let Ok(Some(root_ev)) = state
            .db
            .get_event_by_id_for_event_write(buzz_db::Scope::Community(community_id), &parent_root)
            .await
        {
            chrono::DateTime::from_timestamp(root_ev.event.created_at.as_secs() as i64, 0)
                .unwrap_or(parent_created)
        } else {
            parent_created
        };
        (parent_root, root_created, 2)
    }
}

/// Resolved thread ancestry for a relay-built reply (workflow path).
///
/// Carries the parent and root identifiers plus the reply's depth, so the
/// caller can both emit matching NIP-10 `root`/`reply` tags and persist thread
/// metadata for the signed reply event.
pub(crate) struct ReplyAncestry {
    pub parent_event_id: Vec<u8>,
    pub parent_event_created_at: chrono::DateTime<Utc>,
    pub root_event_id: Vec<u8>,
    pub root_event_created_at: chrono::DateTime<Utc>,
    pub depth: i32,
}

impl ReplyAncestry {
    /// Root event ID as lowercase hex, for the NIP-10 `root` tag.
    pub fn root_hex(&self) -> String {
        hex::encode(&self.root_event_id)
    }

    /// Parent event ID as lowercase hex, for the NIP-10 `reply` tag.
    pub fn parent_hex(&self) -> String {
        hex::encode(&self.parent_event_id)
    }

    /// Build the DB thread-metadata params for the signed reply event.
    pub fn into_thread_meta(
        self,
        reply_event_id: Vec<u8>,
        reply_created_at: chrono::DateTime<Utc>,
        channel_id: Uuid,
    ) -> ThreadMetadataOwned {
        ThreadMetadataOwned {
            event_id: reply_event_id,
            event_created_at: reply_created_at,
            channel_id,
            parent_event_id: self.parent_event_id,
            parent_event_created_at: self.parent_event_created_at,
            root_event_id: self.root_event_id,
            root_event_created_at: self.root_event_created_at,
            depth: self.depth,
            broadcast: false,
        }
    }
}

/// Resolve thread ancestry for a reply built by the relay (workflow path).
///
/// Unlike [`resolve_nip10_thread_meta`], which validates client-supplied NIP-10
/// `e` tags, this derives ancestry from a known `parent_hex` (the triggering
/// event) and *computes* the correct root and depth. Enforces the same-channel
/// invariant and the depth limit that the ingest path applies.
pub(crate) async fn resolve_relay_reply_thread_meta(
    community_id: CommunityId,
    parent_hex: &str,
    channel_id: Uuid,
    reader: &[u8],
    state: &AppState,
) -> Result<ReplyAncestry, String> {
    let parent_bytes =
        hex::decode(parent_hex).map_err(|_| "invalid parent event ID hex".to_string())?;

    let (parent_event_result, parent_meta_result) = tokio::join!(
        state.db.get_event_by_id_for_event_write(
            buzz_db::Scope::Channel(community_id, channel_id),
            &parent_bytes
        ),
        state.db.get_thread_metadata_by_event(
            buzz_db::Scope::Channel(community_id, channel_id),
            &parent_bytes
        ),
    );

    let parent_event = parent_event_result
        .map_err(|e| format!("db error looking up parent: {e}"))?
        .filter(|parent| target_readable_in_channel(parent, channel_id, reader))
        .ok_or_else(|| "reply parent not found".to_string())?;

    let parent_created =
        chrono::DateTime::from_timestamp(parent_event.event.created_at.as_secs() as i64, 0)
            .unwrap_or_else(Utc::now);

    let parent_meta =
        parent_meta_result.map_err(|e| format!("db error looking up thread metadata: {e}"))?;

    // Root = parent's root if the parent is itself a reply, else the parent.
    // Depth = parent depth + 1 (a direct reply to a top-level message is depth 1).
    let (root_bytes, root_created, depth) = match parent_meta {
        Some(meta) => {
            let effective_root = meta.root_event_id.unwrap_or_else(|| parent_bytes.clone());
            let root_ts = if effective_root == parent_bytes {
                parent_created
            } else if let Ok(Some(root_ev)) = state
                .db
                .get_event_by_id_for_event_write(
                    buzz_db::Scope::Channel(community_id, channel_id),
                    &effective_root,
                )
                .await
            {
                chrono::DateTime::from_timestamp(root_ev.event.created_at.as_secs() as i64, 0)
                    .unwrap_or(parent_created)
            } else {
                parent_created
            };
            (effective_root, root_ts, meta.depth + 1)
        }
        // No metadata row ⇒ recover the parent's ancestry from its own NIP-10
        // tags. A marked (but not-yet-indexed) nested parent yields depth 2, not
        // a false top-level depth 1.
        None => {
            derive_ancestry_from_parent_tags(
                community_id,
                &parent_event.event,
                &parent_bytes,
                parent_created,
                state,
            )
            .await
        }
    };

    if depth > 100 {
        return Err("thread depth limit exceeded".to_string());
    }

    Ok(ReplyAncestry {
        parent_event_id: parent_bytes,
        parent_event_created_at: parent_created,
        root_event_id: root_bytes,
        root_event_created_at: root_created,
        depth,
    })
}

/// Count all `e` tags regardless of content validity.
fn count_e_tags(event: &Event) -> usize {
    event
        .tags
        .iter()
        .filter(|t| t.kind().to_string() == "e")
        .count()
}

/// Extract the effective author of a stored event (handles workflow-generated and
/// legacy relay-signed attributed events).
pub(crate) fn effective_message_author(event: &Event, relay_pubkey: &nostr::PublicKey) -> Vec<u8> {
    if event.pubkey == *relay_pubkey {
        // Workflow-generated or legacy relay-signed attributed event — real author
        // in "actor" or "p" tag.
        if let Some(hex) = event.tags.iter().find_map(|t| {
            if t.kind().to_string() == "actor" {
                t.content().map(|s| s.to_string())
            } else {
                None
            }
        }) {
            if let Ok(bytes) = hex::decode(&hex) {
                if bytes.len() == 32 {
                    return bytes;
                }
            }
        }
        for tag in event.tags.iter() {
            if tag.kind().to_string() == "p" {
                if let Some(hex) = tag.content() {
                    if let Ok(bytes) = hex::decode(hex) {
                        if bytes.len() == 32 {
                            return bytes;
                        }
                    }
                }
            }
        }
    }
    event.pubkey.to_bytes().to_vec()
}

/// Rejection for an edit whose target is missing or not editable by the
/// sender, so the error never reveals whether, or where, the target exists.
const EDIT_TARGET_DENIED: &str = "edit target not found or not editable by you";

/// Resolve the sole valid target for a newly admitted edit.
fn single_edit_target(event: &Event) -> Result<Vec<u8>, String> {
    if count_e_tags(event) != 1 {
        return Err(EDIT_TARGET_DENIED.to_string());
    }
    buzz_core::media::first_edit_target(event).ok_or_else(|| EDIT_TARGET_DENIED.to_string())
}

/// Whether events of `kind` skip ingest's generic membership gate.
/// kind:9021 (join) needs no prior membership, and for kind:9007 (create)
/// the channel does not exist yet; its creator becomes the owner. For
/// kind:40003, 9002, 9005 and 9008 the per-kind validators are the
/// authority: each enforces its own authorization and fails closed, so the
/// owning human can act on a private agent channel without being a member
/// (see `validate_edit_ownership` and `validate_admin_event`).
fn skips_membership_gate(kind: u32) -> bool {
    matches!(
        kind,
        KIND_NIP29_JOIN_REQUEST
            | KIND_NIP29_CREATE_GROUP
            | KIND_STREAM_MESSAGE_EDIT
            | KIND_NIP29_EDIT_METADATA
            | KIND_NIP29_DELETE_EVENT
            | KIND_NIP29_DELETE_GROUP
    )
}

/// Validate kind:40003 edit ownership — event.pubkey must match target's effective author,
/// or the actor must be the owning human of the agent that authored the target message.
async fn validate_edit_ownership(
    community_id: CommunityId,
    event: &Event,
    state: &AppState,
) -> Result<(), String> {
    let target_bytes = single_edit_target(event)?;
    // Kind 40003 skips the generic membership gate, so this validator is the
    // only authority: a target outside the edit's `h` channel, unreadable, or
    // not the actor's to edit is denied exactly like a missing one.
    let edit_channel_id =
        extract_channel_id(event).ok_or_else(|| "missing h tag for edit".to_string())?;
    let actor = event.pubkey.to_bytes().to_vec();
    let target_event = state
        .db
        .get_event_by_id_for_event_write(
            buzz_db::Scope::Channel(community_id, edit_channel_id),
            &target_bytes,
        )
        .await
        .map_err(|e| format!("db error: {e}"))?
        .filter(|target| target_readable_in_channel(target, edit_channel_id, &actor))
        .ok_or_else(|| EDIT_TARGET_DENIED.to_string())?;

    let author = effective_message_author(&target_event.event, &state.relay_keypair.public_key());
    if author == actor {
        // Author editing their own message: re-gate on the channel write gate so that
        // a removed private-channel member cannot mutate old messages after access is revoked.
        // A guest may not edit what they wrote before they became a guest, nor
        // a writer a non-chat event it wrote before it became a writer.
        if let Some(ch_id) = target_event.channel_id {
            // A refused write is denied exactly like a missing target;
            // database errors keep their own message.
            let write = ChannelWrite::for_own_target_kind(target_event.event.kind.as_u16().into());
            check_channel_membership(community_id, state, ch_id, &actor, None, write)
                .await
                .map_err(|error| match error {
                    IngestError::Internal(msg) => msg,
                    _ => EDIT_TARGET_DENIED.to_string(),
                })?;
        }
    } else {
        // Allow the owning human to edit messages authored by their agent.
        let is_owner = state
            .db
            .is_agent_owner(buzz_db::Scope::Home(community_id), &author, &actor)
            .await
            .map_err(|e| format!("db error checking agent ownership: {e}"))?;
        if !is_owner {
            return Err(EDIT_TARGET_DENIED.to_string());
        }
    }
    Ok(())
}

/// Validate kind:45002 vote targets a forum post (45001) or comment (45003).
async fn validate_forum_vote_target(
    community_id: CommunityId,
    event: &Event,
    state: &AppState,
) -> Result<(), String> {
    let target_hex = event
        .tags
        .iter()
        .find_map(|t| {
            if t.kind().to_string() == "e" {
                t.content().and_then(|v| {
                    if v.len() == 64 && v.chars().all(|c| c.is_ascii_hexdigit()) {
                        Some(v.to_string())
                    } else {
                        None
                    }
                })
            } else {
                None
            }
        })
        .ok_or_else(|| "missing e tag for vote target".to_string())?;
    let vote_channel_id =
        extract_channel_id(event).ok_or_else(|| "missing h tag for vote".to_string())?;
    let reader = effective_message_author(event, &state.relay_keypair.public_key());

    let target_bytes =
        hex::decode(&target_hex).map_err(|_| "invalid target event ID".to_string())?;
    let target_event = state
        .db
        .get_event_by_id_for_event_write(
            buzz_db::Scope::Channel(community_id, vote_channel_id),
            &target_bytes,
        )
        .await
        .map_err(|e| format!("db error: {e}"))?
        // Readability first: the kind diagnostic below would otherwise reveal
        // an inaccessible event's existence and kind.
        .filter(|target| target_readable_in_channel(target, vote_channel_id, &reader))
        .ok_or_else(|| "vote target event not found".to_string())?;

    let target_kind = event_kind_u32(&target_event.event);
    if target_kind != KIND_FORUM_POST && target_kind != KIND_FORUM_COMMENT {
        return Err("vote target must be a forum post or comment".to_string());
    }
    Ok(())
}

/// Validate kind:40008 diff event metadata tags.
fn validate_diff_event(event: &Event) -> Result<(), String> {
    // Content max 60KB
    if event.content.len() > 61_440 {
        return Err(format!(
            "diff content exceeds 60KB limit (got {} bytes)",
            event.content.len()
        ));
    }

    let mut has_repo = false;
    let mut has_commit = false;

    for tag in event.tags.iter() {
        let parts = tag.as_slice();
        if parts.len() < 2 {
            continue;
        }
        match parts[0].as_str() {
            "repo" => {
                let url = &parts[1];
                if !url.starts_with("http://") && !url.starts_with("https://") {
                    return Err("repo URL must be http or https".to_string());
                }
                has_repo = true;
            }
            "commit" => {
                let sha = &parts[1];
                if sha.len() < 7 || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
                    return Err("commit SHA must be at least 7 hex characters".to_string());
                }
                has_commit = true;
            }
            "parent-commit" => {
                let sha = &parts[1];
                if sha.len() < 7 || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
                    return Err("parent-commit SHA must be at least 7 hex characters".to_string());
                }
            }
            "branch" if (parts.len() < 3 || parts[1].is_empty() || parts[2].is_empty()) => {
                return Err("branch tag requires both source and target".to_string());
            }
            "pr" if parts[1].parse::<u32>().map(|n| n == 0).unwrap_or(true) => {
                return Err("pr number must be a positive integer".to_string());
            }
            _ => {}
        }
    }

    if !has_repo {
        return Err("diff event requires a repo tag".to_string());
    }
    if !has_commit {
        return Err("diff event requires a commit tag".to_string());
    }
    Ok(())
}

/// Validate the public envelope of a NIP-AE `kind:30174` event before it
/// reaches NIP-33 parameterized replacement.
///
/// We deliberately do this here (not in the d-tag length check downstream)
/// because a malformed envelope can otherwise *replace* a valid head in
/// storage and then be invisible to readers querying `#p`. The relay sees
/// no plaintext, but it can — and must — enforce the public tag shape:
///
/// * exactly one `d` tag with a 64-hex value (`d_tag = lower_hex(HMAC...)`),
/// * exactly one `p` tag with a 64-hex pubkey (the owner counterparty).
///
/// Content is opaque NIP-44 ciphertext; we do not parse it.
fn validate_engram_envelope(event: &Event) -> Result<(), String> {
    let mut d_tags: Vec<&str> = Vec::new();
    let mut p_tags: Vec<&str> = Vec::new();
    for tag in event.tags.iter() {
        let parts = tag.as_slice();
        if parts.len() < 2 {
            continue;
        }
        match parts[0].as_str() {
            "d" => d_tags.push(&parts[1]),
            "p" => p_tags.push(&parts[1]),
            _ => {}
        }
    }
    if d_tags.len() != 1 {
        return Err(format!(
            "agent-engram event must have exactly one `d` tag (got {})",
            d_tags.len()
        ));
    }
    if p_tags.len() != 1 {
        return Err(format!(
            "agent-engram event must have exactly one `p` tag (got {})",
            p_tags.len()
        ));
    }
    let d = d_tags[0];
    if d.len() != 64
        || !d
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err("agent-engram `d` tag must be 64 lowercase hex chars".to_string());
    }
    let p = p_tags[0];
    // Lowercase-only: readers query `#p` with `owner.to_hex()` (lowercase) and
    // Nostr tag matching is byte-exact. Accepting uppercase here would let a
    // submitter replace the lowercase head with an event that subsequent
    // lowercase-`#p` queries cannot see — silently bricking the slug.
    if p.len() != 64
        || !p
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err("agent-engram `p` tag must be 64 lowercase hex chars (pubkey)".to_string());
    }
    // Content must be a syntactically plausible NIP-44 v2 payload. We do not
    // (and cannot) verify the MAC at the relay, but we can reject obvious
    // garbage so a malformed event cannot supersede a valid head via NIP-33
    // replacement and then be silently discarded by readers.
    validate_engram_nip44_content(&event.content)?;
    Ok(())
}

/// Enforce the `shared`-tag shape shared by every kind in
/// [`buzz_core::kind::SHARED_GATED_KINDS`]: at most one `shared` tag, and if
/// present it must be exactly `["shared", "true"]`.
///
/// This ensures no ambiguous heads: either an event has no `shared` tag
/// (author-only) or exactly `["shared", "true"]` (community-readable). Any
/// other value (`"false"`, `"1"`, extra elements, duplicate tags) is rejected
/// at ingest so read-path helpers — including the SQL-level `tags @>
/// '[["shared","true"]]'` containment clause, which would otherwise match a
/// three-element superset — can treat stored events as unambiguously one or the
/// other.
///
/// `label` names the kind in error messages (e.g. `"persona event"`).
fn validate_shared_tag(event: &Event, label: &str) -> Result<(), String> {
    let mut shared_count = 0usize;
    for tag in event.tags.iter() {
        let parts = tag.as_slice();
        if !parts.is_empty() && parts[0].as_str() == "shared" {
            if parts.len() != 2 || parts[1].as_str() != "true" {
                return Err(format!(
                    "{label} `shared` tag must be exactly [\"shared\",\"true\"] (got {:?})",
                    parts.iter().map(|s| s.as_str()).collect::<Vec<_>>()
                ));
            }
            shared_count += 1;
        }
    }
    if shared_count > 1 {
        return Err(format!(
            "{label} must have at most one `shared` tag (got {shared_count})"
        ));
    }
    Ok(())
}

/// Return the event's single `d` tag value, requiring exactly one tag whose
/// value is non-empty, at most 64 characters, and free of Unicode control
/// characters and whitespace.
///
/// Without this check an empty `d` tag collapses every event of the kind into
/// the `(pubkey, kind, "")` slot — last-write-wins data loss. The character
/// bound keeps the value usable as a NIP-33 coordinate (`<kind>:<pubkey>:<d>`)
/// and as a log field: an embedded newline or tab would break line-oriented
/// consumers of both.
///
/// Tags are counted by their first element alone, so a valueless `["d"]`
/// counts. Skipping it would let `["d"]` plus `["d", "team-1"]` pass the
/// exactly-one rule, and a NIP-33 consumer that reads `["d"]` as an
/// empty-valued first `d` tag would then address the event at `""` where this
/// relay addresses it at `"team-1"`.
///
/// `label` names the kind in error messages (e.g. `"persona event"`).
fn single_bounded_d_tag<'a>(event: &'a Event, label: &str) -> Result<&'a str, String> {
    let d_tags: Vec<Option<&str>> = event
        .tags
        .iter()
        .filter_map(|tag| {
            let parts = tag.as_slice();
            (parts.first().map(|name| name.as_str()) == Some("d"))
                .then(|| parts.get(1).map(|value| value.as_str()))
        })
        .collect();
    if d_tags.len() != 1 {
        return Err(format!(
            "{label} must have exactly one `d` tag (got {})",
            d_tags.len()
        ));
    }
    let d = d_tags[0].unwrap_or_default();
    if d.is_empty() {
        return Err(format!("{label} `d` tag must not be empty"));
    }
    let char_count = d.chars().count();
    if char_count > 64 {
        return Err(format!(
            "{label} `d` tag too long ({char_count} chars, max 64)"
        ));
    }
    if d.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(format!(
            "{label} `d` tag must not contain control characters or whitespace"
        ));
    }
    Ok(d)
}

/// Validate the envelope of a kind:30175 persona event.
///
/// Enforces the shared-gated `shared`-tag shape ([`validate_shared_tag`]) plus
/// exactly one `d` tag matching the persona slug grammar
/// `^[a-z0-9][a-z0-9_-]{0,63}$`.
fn validate_persona_envelope(event: &Event) -> Result<(), String> {
    const LABEL: &str = "persona event";
    validate_shared_tag(event, LABEL)?;
    let d = single_bounded_d_tag(event, LABEL)?;
    // Slug grammar: ^[a-z0-9][a-z0-9_-]{0,63}$
    let bytes = d.as_bytes();
    if !bytes[0].is_ascii_lowercase() && !bytes[0].is_ascii_digit() {
        return Err(format!(
            "{LABEL} `d` tag must start with a lowercase letter or digit"
        ));
    }
    if !bytes[1..]
        .iter()
        .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
    {
        return Err(format!(
            "{LABEL} `d` tag must match [a-z0-9_-] after the first character"
        ));
    }
    Ok(())
}

/// Validate the envelope of a kind:30178 team-catalog event.
///
/// Enforces the shared-gated `shared`-tag shape ([`validate_shared_tag`]) plus
/// exactly one non-empty, bounded `d` tag.
///
/// Deliberately NOT the persona slug grammar: a team's `d` tag is its stable
/// local id, which is either a UUID or a built-in identifier such as
/// `builtin-team:welcome` — the colon is not slug-legal, and rewriting ids to
/// fit would break NIP-33 addressing against the team's own kind:30176 head.
fn validate_team_catalog_envelope(event: &Event) -> Result<(), String> {
    const LABEL: &str = "team-catalog event";
    validate_shared_tag(event, LABEL)?;
    single_bounded_d_tag(event, LABEL)?;
    Ok(())
}

/// Maximum number of member `a` tags on a kind:30621 project.
///
/// Counted over raw tags, not distinct coordinates: a duplicate-heavy event
/// naming one coordinate thousands of times would otherwise be bounded only by
/// the relay frame limit (`config.rs`), so the cap must be checked before any
/// set proportional to the tag list is built.
const PROJECT_MEMBER_CAP: usize = 64;

/// Maximum byte length of a project `name` tag value.
const PROJECT_NAME_MAX_LEN: usize = 256;

/// Maximum byte length of a project `description` tag value.
const PROJECT_DESCRIPTION_MAX_LEN: usize = 2048;

/// Maximum byte length of `buzz-channel` and `buzz-visibility` tag values.
///
/// Both are opaque strings at the relay layer; the bound exists only so an
/// unbounded value cannot ride into storage on a tag ingest does not interpret.
const PROJECT_METADATA_TAG_MAX_LEN: usize = 256;

/// Metadata tags a project may carry at most once each.
///
/// Duplicates would make the effective value reader-dependent — one client
/// taking the first, another the last.
const PROJECT_SINGLETON_METADATA_TAGS: [&str; 4] =
    ["name", "description", "buzz-channel", "buzz-visibility"];

/// The kind segment every project member coordinate must carry: a project groups
/// repository *announcements*, so a coordinate naming any other kind (notably
/// kind:30618 repository state) is malformed.
const PROJECT_MEMBER_KIND_SEGMENT: &str = "30617";
const _: () = assert!(KIND_GIT_REPO_ANNOUNCEMENT == 30617);

/// A validation failure from [`validate_project_envelope`] or
/// [`parse_project_member_coordinate`].
///
/// Carries the stable NIP-MP rule identifier alongside the human-readable
/// rejection message. The rule ID allows the fixture oracle and any future
/// cross-implementation conformance test to assert *which* rule fired, not just
/// that rejection occurred — an implementation cannot pass a reject fixture by
/// refusing for an unrelated reason.
///
/// The eight IDs match the `reject_rules` strings in `NIP-MP.fixtures.json`
/// exactly: `d-cardinality`, `d-empty`, `member-cap`, `member-tag-arity`,
/// `member-coordinate-malformed`, `member-duplicate`, `metadata-cardinality`,
/// `metadata-length`.
#[derive(Debug)]
struct ProjectRejection {
    /// Stable rule identifier matching the fixture file's `reject_rules` set.
    rule: &'static str,
    /// Human-readable explanation forwarded to the client's NOTICE/OK message.
    message: String,
}

impl std::fmt::Display for ProjectRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[{}] {}", self.rule, self.message)
    }
}

impl ProjectRejection {
    fn new(rule: &'static str, message: impl Into<String>) -> Self {
        Self {
            rule,
            message: message.into(),
        }
    }
}

/// Validate the envelope of a kind:30621 NIP-MP project event.
///
/// Enforces the structural contract in `docs/nips/NIP-MP.md` — exactly one
/// non-empty `d` tag, at most [`PROJECT_MEMBER_CAP`] member `a` tags each
/// holding a canonical `30617:<lowercase-64-hex-owner>:<non-empty-d>`
/// coordinate with no duplicates, and bounded metadata.
///
/// Deliberately absent: any membership authorization. The signer may reference
/// any repository coordinate, including another owner's, because membership
/// grants nothing — push policy reads the repository's own kind:30617
/// (`api/git/policy.rs`) and never a project. Owner-only replacement comes free
/// from NIP-33 addressing.
///
/// Duplicates are rejected rather than deduped: a relay cannot rewrite tags
/// inside a signed event without invalidating its id and signature, so the
/// choice is reject or force every consumer to apply a first-wins rule.
fn validate_project_envelope(event: &Event) -> Result<(), ProjectRejection> {
    let mut d_tags: Vec<&str> = Vec::new();
    let mut members: Vec<&str> = Vec::new();
    let mut name: Option<&str> = None;
    let mut description: Option<&str> = None;
    let mut buzz_channel: Option<&str> = None;
    let mut buzz_visibility: Option<&str> = None;
    let mut singleton_counts = [0usize; PROJECT_SINGLETON_METADATA_TAGS.len()];

    for tag in event.tags.iter() {
        let parts = tag.as_slice();
        let Some(tag_name) = parts.first().map(|s| s.as_str()) else {
            continue;
        };
        let value = parts.get(1).map(|s| s.as_str()).unwrap_or("");
        match tag_name {
            "d" => d_tags.push(value),
            "a" => members.push(value),
            _ => {
                if let Some(i) = PROJECT_SINGLETON_METADATA_TAGS
                    .iter()
                    .position(|k| *k == tag_name)
                {
                    singleton_counts[i] += 1;
                    match tag_name {
                        "name" => name = Some(value),
                        "description" => description = Some(value),
                        "buzz-channel" => buzz_channel = Some(value),
                        "buzz-visibility" => buzz_visibility = Some(value),
                        _ => {}
                    }
                }
            }
        }
    }

    // `d-cardinality` / `d-empty`: under NIP-33 a missing `d` is treated as
    // empty, which collapses every such project into the `(pubkey, 30621, "")`
    // slot where unrelated projects silently overwrite each other. Several `d`
    // tags make the address reader-dependent. Length is bounded by the generic
    // `D_TAG_MAX_LEN` check the ingest pipeline already applies.
    if d_tags.len() != 1 {
        return Err(ProjectRejection::new(
            "d-cardinality",
            format!(
                "project event must have exactly one `d` tag (got {})",
                d_tags.len()
            ),
        ));
    }
    if d_tags[0].is_empty() {
        return Err(ProjectRejection::new(
            "d-empty",
            "project event `d` tag must not be empty",
        ));
    }

    // `member-cap` before `member-coordinate-malformed` and `member-duplicate`:
    // refuse on count before doing per-tag work.
    if members.len() > PROJECT_MEMBER_CAP {
        return Err(ProjectRejection::new(
            "member-cap",
            format!(
                "project event must have at most {PROJECT_MEMBER_CAP} member `a` tags (got {})",
                members.len()
            ),
        ));
    }
    // `member-tag-arity`: every member `a` tag has exactly 2 or 3 elements per
    // NIP-01's `a` tag grammar. A one-element tag names no coordinate; a fourth
    // element has no defined meaning, and accepting it would let a writer park
    // unbounded unvalidated data in a position no consumer reads.
    for tag in event.tags.iter() {
        let parts = tag.as_slice();
        if parts.first().map(|s| s.as_str()) == Some("a") && !(2..=3).contains(&parts.len()) {
            return Err(ProjectRejection::new(
                "member-tag-arity",
                format!(
                    "project event member `a` tag must have exactly 2 or 3 elements (got {})",
                    parts.len()
                ),
            ));
        }
    }
    let mut seen = std::collections::HashSet::with_capacity(members.len());
    for member in &members {
        parse_project_member_coordinate(member)?;
        if !seen.insert(*member) {
            return Err(ProjectRejection::new(
                "member-duplicate",
                format!("project event has duplicate member coordinate {member:?}"),
            ));
        }
    }

    for (i, count) in singleton_counts.iter().enumerate() {
        if *count > 1 {
            return Err(ProjectRejection::new(
                "metadata-cardinality",
                format!(
                    "project event must have at most one `{}` tag (got {count})",
                    PROJECT_SINGLETON_METADATA_TAGS[i]
                ),
            ));
        }
    }
    if let Some(name) = name {
        if name.len() > PROJECT_NAME_MAX_LEN {
            return Err(ProjectRejection::new(
                "metadata-length",
                format!(
                    "project event `name` tag too long ({} bytes, max {PROJECT_NAME_MAX_LEN})",
                    name.len()
                ),
            ));
        }
    }
    if let Some(description) = description {
        if description.len() > PROJECT_DESCRIPTION_MAX_LEN {
            return Err(ProjectRejection::new(
                "metadata-length",
                format!(
                    "project event `description` tag too long ({} bytes, max {PROJECT_DESCRIPTION_MAX_LEN})",
                    description.len()
                ),
            ));
        }
    }
    if let Some(buzz_channel) = buzz_channel {
        if buzz_channel.len() > PROJECT_METADATA_TAG_MAX_LEN {
            return Err(ProjectRejection::new(
                "metadata-length",
                format!(
                    "project event `buzz-channel` tag too long ({} bytes, max {PROJECT_METADATA_TAG_MAX_LEN})",
                    buzz_channel.len()
                ),
            ));
        }
    }
    if let Some(buzz_visibility) = buzz_visibility {
        if buzz_visibility.len() > PROJECT_METADATA_TAG_MAX_LEN {
            return Err(ProjectRejection::new(
                "metadata-length",
                format!(
                    "project event `buzz-visibility` tag too long ({} bytes, max {PROJECT_METADATA_TAG_MAX_LEN})",
                    buzz_visibility.len()
                ),
            ));
        }
    }
    Ok(())
}

/// Check that `coordinate` is a canonical repository-announcement address.
///
/// Splits on the first two colons only, matching how NIP-09 deletion handling
/// parses coordinates (`side_effects.rs`), so a repository whose `d` tag
/// contains a colon stays addressable and a project can never disagree with a
/// deletion about where the `d` value begins.
fn parse_project_member_coordinate(coordinate: &str) -> Result<(), ProjectRejection> {
    let malformed = || {
        ProjectRejection::new(
            "member-coordinate-malformed",
            format!(
                "project event member `a` tag must be \
                 `{PROJECT_MEMBER_KIND_SEGMENT}:<lowercase-64-hex-owner>:<repo-d>` (got {coordinate:?})"
            ),
        )
    };
    let mut segments = coordinate.splitn(3, ':');
    let (Some(kind), Some(owner), Some(repo_d)) =
        (segments.next(), segments.next(), segments.next())
    else {
        return Err(malformed());
    };
    if kind != PROJECT_MEMBER_KIND_SEGMENT {
        return Err(malformed());
    }
    // Lowercase-only: `#a` filter matching is byte-exact, so an uppercase-owner
    // head would be invisible to the lowercase-coordinate queries readers issue.
    if owner.len() != 64
        || !owner
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err(malformed());
    }
    if repo_d.is_empty() {
        return Err(malformed());
    }
    Ok(())
}

/// Validate that `content` is a syntactically plausible NIP-44 v2 ciphertext.
///
/// Checks:
/// - Non-empty.
/// - Standard base64 alphabet only (A-Z, a-z, 0-9, +, /, =), with padding only
///   at the end and total length a multiple of 4.
/// - Decoded length >= 99 bytes (1 version + 32 nonce + 32 MAC + minimum 34
///   bytes of length-prefixed padded ciphertext required by NIP-44 v2).
/// - First decoded byte is `0x02` (NIP-44 version 2).
///
/// This is an envelope sanity check, not full validation: the MAC and actual
/// decryption happen at the reader. The intent is to refuse obvious junk so a
/// malformed event cannot win NIP-33 replacement against a valid head and then
/// be silently skipped by `validate_and_decrypt`. Mirrors the validator in
/// `buzz-pair-relay::validate_nip44_content`.
fn validate_engram_nip44_content(content: &str) -> Result<(), String> {
    if content.is_empty() {
        return Err("agent-engram content must not be empty (NIP-44 ciphertext)".to_string());
    }
    let bytes = content.as_bytes();
    let len = bytes.len();
    if !len.is_multiple_of(4) {
        return Err("agent-engram content is not valid base64 (length)".to_string());
    }
    let mut pad_count = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/' => {
                if pad_count > 0 {
                    return Err("agent-engram content is not valid base64".to_string());
                }
            }
            b'=' => {
                if i < len - 2 {
                    return Err("agent-engram content is not valid base64".to_string());
                }
                pad_count += 1;
                if pad_count > 2 {
                    return Err("agent-engram content is not valid base64".to_string());
                }
            }
            _ => return Err("agent-engram content is not valid base64".to_string()),
        }
    }
    let decoded_len = (len / 4) * 3 - pad_count;
    if decoded_len < 99 {
        return Err("agent-engram content too short for NIP-44 v2".to_string());
    }
    let b64_val = |c: u8| -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let v0 =
        b64_val(bytes[0]).ok_or_else(|| "agent-engram content is not valid base64".to_string())?;
    let v1 =
        b64_val(bytes[1]).ok_or_else(|| "agent-engram content is not valid base64".to_string())?;
    let first_byte = (v0 << 2) | (v1 >> 4);
    if first_byte != 0x02 {
        return Err(
            "agent-engram content is not NIP-44 v2 (expected 0x02 version prefix)".to_string(),
        );
    }
    Ok(())
}

/// Validate the public envelope of a NIP-AM `kind:44200` event.
///
/// Enforces (without touching the encrypted payload):
/// - Exactly one `p` tag: 64 lowercase hex chars (the owner pubkey).
/// - Exactly one `agent` tag: 64 lowercase hex chars equal to `event.pubkey`.
/// - No `h` tag (channel identity belongs inside the encrypted payload).
/// - Content syntactically resembles NIP-44 v2 ciphertext (delegated to
///   `validate_engram_nip44_content`, which does the same length/base64/version check).
///
/// Ownership (`is_agent_owner`) is an async DB check performed separately in
/// `ingest_event_inner` after this synchronous envelope check.
fn validate_agent_turn_metric_envelope(event: &nostr::Event) -> Result<(), String> {
    let event_pubkey_hex = event.pubkey.to_hex();
    let mut p_tags: Vec<&str> = Vec::new();
    let mut agent_tags: Vec<&str> = Vec::new();
    let mut has_h_tag = false;

    for tag in event.tags.iter() {
        let parts = tag.as_slice();
        if parts.len() < 2 {
            continue;
        }
        match parts[0].as_str() {
            "p" => p_tags.push(&parts[1]),
            "agent" => agent_tags.push(&parts[1]),
            "h" => has_h_tag = true,
            _ => {}
        }
    }

    if has_h_tag {
        return Err(
            "agent-turn-metric event must not have an `h` tag (channel identity belongs inside the encrypted payload)".to_string(),
        );
    }

    if p_tags.len() != 1 {
        return Err(format!(
            "agent-turn-metric event must have exactly one `p` tag (got {})",
            p_tags.len()
        ));
    }
    let p = p_tags[0];
    if p.len() != 64
        || !p
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err("agent-turn-metric `p` tag must be 64 lowercase hex chars".to_string());
    }

    if agent_tags.len() != 1 {
        return Err(format!(
            "agent-turn-metric event must have exactly one `agent` tag (got {})",
            agent_tags.len()
        ));
    }
    let agent = agent_tags[0];
    if agent.len() != 64
        || !agent
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err("agent-turn-metric `agent` tag must be 64 lowercase hex chars".to_string());
    }
    if agent != event_pubkey_hex {
        return Err("agent-turn-metric `agent` tag must equal event pubkey".to_string());
    }

    // Content must look like a NIP-44 v2 ciphertext (length, base64, version prefix).
    validate_engram_nip44_content(&event.content)
        .map_err(|e| e.replace("agent-engram", "agent-turn-metric"))?;

    Ok(())
}

/// Parse a NIP-ER `not_before` tag value into a Unix timestamp.
///
/// The value MUST be a decimal integer string containing only ASCII digits, with
/// no sign, whitespace, decimal point, or leading zero (except the literal `"0"`),
/// and MUST be in the range 0..=9007199254740991 (`Number.MAX_SAFE_INTEGER`, the
/// interoperable JSON integer bound the spec mandates). Parsing is exact integer
/// parsing — never lossy floating-point — so values that overflow are malformed.
pub(crate) fn validate_not_before(tag_value: &str) -> Result<u64, &'static str> {
    const MAX_NOT_BEFORE: u64 = 9_007_199_254_740_991;

    if tag_value.is_empty() || !tag_value.bytes().all(|b| b.is_ascii_digit()) {
        return Err("malformed not_before");
    }
    // Reject leading zeros (e.g. "007") so each timestamp has one canonical form.
    // "0" itself is the only value allowed to begin with '0'.
    if tag_value.len() > 1 && tag_value.starts_with('0') {
        return Err("malformed not_before");
    }
    // Exact integer parse — `u64::from_str` rejects overflow rather than rounding,
    // so values that would lose precision as f64 are caught before the range check.
    let value: u64 = tag_value.parse().map_err(|_| "malformed not_before")?;
    if value > MAX_NOT_BEFORE {
        return Err("malformed not_before");
    }
    Ok(value)
}

/// Validate the public tag envelope of a NIP-ER `kind:30300` event before it
/// reaches NIP-33 parameterized replacement.
///
/// The relay never decrypts the reminder; it only enforces the public schedule
/// tags. A reminder carries at most one `not_before` (omitted on terminal
/// states), and — when both `not_before` and an optional NIP-40 `expiration`
/// are present — `expiration` MUST be strictly after `not_before` (an
/// `expiration <= not_before` window would expire the reminder before it ever
/// became due).
fn validate_event_reminder(event: &Event, max_delta: u64) -> Result<(), &'static str> {
    let mut not_before: Option<u64> = None;
    let mut expiration: Option<&str> = None;
    let mut d_count = 0u8;
    let mut d_empty = false;

    for tag in event.tags.iter() {
        let parts = tag.as_slice();
        if parts.len() < 2 {
            continue;
        }
        match parts[0].as_str() {
            "not_before" => {
                // Spec (NIP-ER line 60) collapses invalid and duplicate
                // `not_before` into one wire string clients may match on.
                if not_before.is_some() {
                    return Err("malformed not_before");
                }
                not_before = Some(validate_not_before(&parts[1])?);
            }
            "expiration" => expiration = Some(&parts[1]),
            "d" => {
                d_count = d_count.saturating_add(1);
                if parts[1].is_empty() {
                    d_empty = true;
                }
            }
            _ => {}
        }
    }

    // d-tag: must have exactly one, non-empty
    if d_count == 0 {
        return Err("missing d tag");
    }
    if d_count > 1 {
        return Err("duplicate d tag");
    }
    if d_empty {
        return Err("empty d tag");
    }

    // `not_before` is optional — terminal states (done/cancelled) and bookmarks
    // omit it. The ordering check only applies when both are present.
    if let Some(nb) = not_before {
        // Reject reminders scheduled beyond the configured horizon. The same
        // SPROUT_MAX_NOT_BEFORE_DELTA env var is advertised in NIP-11.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        if nb > now + max_delta {
            return Err("not_before too far in future");
        }

        if let Some(exp) = expiration {
            if let Ok(exp) = exp.parse::<u64>() {
                if exp <= nb {
                    return Err("expiration before not_before");
                }
            }
        }
    }

    Ok(())
}

/// The bytes an author chose for an event: its content plus every tag
/// string. The fixed-size envelope (id, pubkey, signature, kind and
/// timestamp) is left out, so the value tracks what a client or integration
/// can grow.
fn event_payload_bytes(event: &Event) -> usize {
    event.content.len()
        + event
            .tags
            .iter()
            .flat_map(|tag| tag.as_slice())
            .map(String::len)
            .sum::<usize>()
}

/// Resolve the `author_type` metric label (`"agent"` / `"human"`) for an
/// event author, from `users.agent_owner_pubkey IS NOT NULL` via a
/// per-community cache. Metric-labeling only — never used for authorization.
/// Unknown pubkeys and lookup errors count as "human" (the label must not
/// add a failure path to ingest).
async fn author_type_label(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    author_pubkey_bytes: Vec<u8>,
) -> &'static str {
    let key = (tenant.community(), author_pubkey_bytes);
    let cached = state.author_type_cache.get(&key);
    let is_agent = match cached {
        Some(v) => v,
        None => {
            let v = match state
                .db
                .get_agent_channel_policy(buzz_db::Scope::Home(key.0), &key.1)
                .await
            {
                Ok(Some((_, owner))) => owner.is_some(),
                Ok(None) | Err(_) => false,
            };
            state.author_type_cache.insert(key, v);
            v
        }
    };
    crate::metrics::actor_type(Some(is_agent))
}

/// Kinds a timed-out principal may still write: reports (so abuse can be
/// signalled during a write-block), the moderation commands that lift a
/// restriction, and schedule instructions (a timeout must not stop a cancel;
/// the message inside an active instruction meets this gate as a message).
/// Kind 30181 retirements are exempted by the event-specific ingest check.
/// Bans exempt nothing.
fn allowed_while_timed_out(kind: u32) -> bool {
    matches!(
        kind,
        KIND_REPORT
            | buzz_core::kind::KIND_SCHEDULE_INSTRUCTION
            | buzz_core::kind::KIND_MODERATION_UNBAN
            | buzz_core::kind::KIND_MODERATION_UNTIMEOUT
    )
}

/// The write-path verdict for a restriction snapshot, or `None` to admit.
fn write_restriction_denial(
    allowed_during_timeout: bool,
    restriction: &buzz_db::moderation::RestrictionState,
    now: chrono::DateTime<Utc>,
) -> Option<IngestError> {
    if restriction.banned {
        return Some(IngestError::ban(
            BanRefusal::banned(restriction),
            IngestError::AuthFailed("blocked: you are banned from this community".to_string()),
        ));
    }
    match restriction.muted_until {
        Some(until) if until > now && !allowed_during_timeout => Some(IngestError::AuthFailed(
            format!("restricted: you are timed out until {}", until.timestamp()),
        )),
        _ => None,
    }
}

/// Community ban / timeout write-block (COMMUNITY_MODERATION_PLAN.md §0
/// decision 4), shared by ingest and the WebSocket ephemeral and observer
/// paths that never reach ingest.
///
/// The restriction state is effective: an agent is blocked by its own row and
/// by its owner's (`users.agent_owner_pubkey`). A ban is normally enforced by
/// the auth seam and the live disconnect; this gate is the durable backstop
/// for a missed disconnect and for HTTP writes. A timeout has no auth-seam
/// presence, so this is where it is enforced. It runs per write, so it reads
/// through [`AppState::restriction_state_cached`]: a restriction change takes
/// effect when its write invalidates the cache, or within
/// [`crate::state::RESTRICTION_CACHE_MAX_AGE`] on a pod that misses that
/// notification. The verdict is
/// still taken at `now`, so a cached timeout lifts on time. Fails closed on a
/// DB error.
pub(crate) async fn enforce_write_restriction(
    state: &AppState,
    tenant: &TenantContext,
    kind: u32,
    pubkey: &nostr::PublicKey,
) -> Result<(), IngestError> {
    enforce_write_restriction_for_action(state, tenant, pubkey, allowed_while_timed_out(kind)).await
}

async fn enforce_write_restriction_for_action(
    state: &AppState,
    tenant: &TenantContext,
    pubkey: &nostr::PublicKey,
    allowed_during_timeout: bool,
) -> Result<(), IngestError> {
    #[cfg(test)]
    crate::nip_fi_test_hooks::before_write_ban_check(tenant.community()).await;
    let restriction = state
        .restriction_state_cached(tenant.community(), pubkey.as_bytes())
        .await
        .map_err(|e| {
            IngestError::ban(
                BanRefusal::Unavailable,
                IngestError::Internal(format!(
                    "error: internal error checking restriction state: {e}"
                )),
            )
        })?;
    write_restriction_denial(allowed_during_timeout, &restriction, Utc::now()).map_or(Ok(()), Err)
}

/// Admission metadata carried from the WS session or HTTP request into
/// deferred-action acceptance (NIP-FI §Deferred actions).
#[derive(Clone, Debug, Default)]
pub(crate) struct DeferredActionAdmission {
    /// Verified NIP-FI assertion and durable-storage admission instant, if
    /// admitted under NIP-FI.
    pub nip_fi: Option<DeferredNipFi>,
    /// NIP-OA `auth` tag JSON that proved the agent's owner on the admitting
    /// NIP-42 or NIP-98 event, if any.
    pub nip_oa_auth_tag: Option<String>,
    /// Verified owner pubkey proven by NIP-FI or NIP-OA on the admitting
    /// session/request, if any.
    pub admitted_owner: Option<[u8; 32]>,
}

/// NIP-FI fields extracted from a verified assertion + durable-storage
/// admission time for deferred-action fencing and cancellation.
#[derive(Clone, Debug)]
pub(crate) struct DeferredNipFi {
    pub issuer: String,
    pub iat_secs: i64,
    pub iat_nanos: i32,
    /// Local monotonic instant captured no later than the NIP-FI deny-set check
    /// (fallback when `admitted_at_storage` is unavailable).
    pub admitted_at_mono: Option<std::time::Instant>,
    /// Frozen storage-clock admission timestamp projected at admission from the
    /// process's calibrated anchor, keeping the early-bias margin constant
    /// (`<= 70 ms`) across the entire session lifetime.
    pub admitted_at_storage: Option<(i64, i32)>,
    pub owner: Option<[u8; 32]>,
    /// Whether a virtual issuer admitted the session or request.
    pub virtual_issuer: bool,
    /// Grant generation that virtual-issuer admission captured.
    pub grant_generation: Option<i64>,
    /// Earliest upstream authority deadline `(secs, nanos)` from the verified assertion.
    pub authority_deadline: Option<(i64, i32)>,
}

impl DeferredNipFi {
    pub(crate) fn from_assertion(
        assertion: &buzz_auth::VerifiedAssertion,
        admitted_at_mono: Option<std::time::Instant>,
        admitted_at_storage: Option<(i64, i32)>,
    ) -> Self {
        let iat = assertion.issued_at();
        let deadline = assertion.upstream_authority_deadline();
        Self {
            issuer: assertion.identity().issuer().to_string(),
            iat_secs: iat.timestamp(),
            iat_nanos: iat.timestamp_subsec_nanos() as i32,
            admitted_at_mono,
            admitted_at_storage,
            owner: assertion.owner().map(|pk| pk.to_bytes()),
            virtual_issuer: assertion.is_virtual_issuer(),
            grant_generation: assertion.grant_generation(),
            authority_deadline: Some((
                deadline.timestamp(),
                deadline.timestamp_subsec_nanos() as i32,
            )),
        }
    }

    pub(super) fn admission_context(
        &self,
        fallback_owner: Option<[u8; 32]>,
    ) -> Result<buzz_db::scheduled_send::NipFiAdmissionContext<'_>, IngestError> {
        use buzz_db::scheduled_send::{NipFiAdmissionContext, NipFiAdmissionTime};

        let admission = if let Some((secs, nanos)) = self.admitted_at_storage {
            NipFiAdmissionTime::Exact(secs, nanos)
        } else if let Some(admitted_at_mono) = self.admitted_at_mono {
            NipFiAdmissionTime::Monotonic(admitted_at_mono)
        } else {
            return Err(IngestError::Internal(
                "error: missing NIP-FI admission instant".into(),
            ));
        };
        if self.virtual_issuer && self.grant_generation.is_none() {
            return Err(IngestError::Internal(
                "error: missing NIP-FI virtual grant generation".into(),
            ));
        }
        Ok(NipFiAdmissionContext {
            grant_generation: self.grant_generation,
            authority_deadline: self.authority_deadline,
            issuer: &self.issuer,
            iat_secs: self.iat_secs,
            iat_nanos: self.iat_nanos,
            admission,
            admission_owner: self.owner.or(fallback_owner),
        })
    }
}

/// Ingest a signed Nostr event through the full validation pipeline.
///
/// Shared by WebSocket and HTTP transports. The caller constructs [`IngestAuth`]
/// from their transport-specific auth mechanism and maps the result to their
/// transport-specific response format.
///
/// Builds a [`crate::conformance::EmitGuard`] around the actual ingest
/// logic so the trace seam has fail-closed coverage: any exit path that
/// doesn't emit a Write*/SanitizedError action will be caught by the
/// guard's Drop → `ImplBug` → CoverageBreach. The wrapper also maps
/// `IngestError` → SanitizedError in one place, sparing every individual
/// `return Err(...)` from having to emit explicitly. See
/// `crates/buzz-relay/src/conformance/mod.rs` and
/// `docs/spec/MultiTenantRelay.tla`.
pub async fn ingest_event(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    event: Event,
    auth: IngestAuth,
) -> Result<IngestResult, IngestError> {
    ingest_event_with_deferred_admission(state, tenant, event, auth, None).await
}

/// Like [`ingest_event`], carrying session/request admission context needed by
/// NIP-SL deferred actions.
pub(crate) async fn ingest_event_with_deferred_admission(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    event: Event,
    auth: IngestAuth,
    deferred: Option<DeferredActionAdmission>,
) -> Result<IngestResult, IngestError> {
    // Captured before `event` moves into the inner fn: the stored-events
    // counter below is emitted at this shared seam so WebSocket and HTTP
    // transports are counted identically.
    let kind_label = super::event::bounded_kind_label(event_kind_u32(&event));
    let payload_bytes = event_payload_bytes(&event);
    // Classify the authenticated principal, not the event envelope signer:
    // NIP-59 gift wraps deliberately use an unrelated ephemeral pubkey.
    let author_pubkey_bytes = auth.principal_pubkey_bytes();

    let abstract_state = state_for_request(tenant, auth.pubkey());
    let (_guard, tracer) = EmitGuard::arm(
        state.tracer.clone(),
        abstract_state.clone(),
        "ingest_event_exited_without_trace",
    );

    let result = Box::pin(ingest_event_in_mode(
        state,
        &tracer,
        tenant,
        event,
        auth,
        IngestMode::Live,
        deferred.as_ref(),
    ))
    .await;

    // Fleet-wide stored counter: kind + author_type only, no community tag
    // (see the cardinality rationale on buzz_events_received_total —
    // author_type is a 2-value label so it merely doubles the kind series).
    // Emitted here rather than per-transport so HTTP bridge ingests count too.
    if let Ok(r) = &result {
        if r.accepted {
            let author_type = author_type_label(state, tenant, author_pubkey_bytes).await;
            metrics::histogram!(
                "buzz_event_payload_bytes",
                "kind" => kind_label.clone(),
                "author_type" => author_type
            )
            .record(payload_bytes as f64);
            metrics::counter!(
                "buzz_events_stored_total",
                "kind" => kind_label,
                "author_type" => author_type
            )
            .increment(1);
        }
    }

    // Map terminal error variants onto the closed SanitizedReason
    // alphabet (spec line 778). The inner fn's success path emits
    // WriteInsert/WriteInsertGlobal/WriteDuplicate explicitly at its
    // dispatch points — so on Ok we don't emit here.
    if let Err(err) = &result {
        let reason = conf::sanitized_reason_for(err);
        emit(
            &tracer,
            TraceAction::SanitizedError { reason },
            abstract_state.clone(),
        );
    }

    // _guard drops here. If `tracer` received no records during the
    // request (a panic before the first emit, or a future new exit
    // path that forgets to emit), Drop records an ImplBug step on
    // the underlying tracer — the checker treats that as
    // CoverageBreach.
    result
}

/// Why an event is in the ingest pipeline.
#[derive(Clone, Copy)]
enum IngestMode<'a> {
    /// Its author submitted it to be stored now.
    Live,
    /// It is the message inside a schedule instruction: it meets every check
    /// a live send meets except the timestamp window, and is not stored.
    ScheduledCheck,
    /// It is a scheduled message whose time has come: it meets the same
    /// checks, and is stored in the change that ends its schedule as sent.
    ScheduledRelease(&'a super::scheduled_release::Release<'a>),
}

/// Run the message inside a schedule instruction through the checks a live
/// send by `auth` would meet now, storing nothing.
pub(crate) async fn check_scheduled_message(
    state: &Arc<AppState>,
    tracer: &Arc<dyn buzz_conformance::Tracer>,
    tenant: &TenantContext,
    message: Event,
    auth: IngestAuth,
) -> Result<(), IngestError> {
    ingest_scheduled_message(
        state,
        tracer,
        tenant,
        message,
        auth,
        IngestMode::ScheduledCheck,
    )
    .await
    .map(drop)
}

/// Send a scheduled message whose time has come as its author would send
/// it now: every check and side effect of a live send, with the message
/// stored in the change that ends `release`'s schedule as sent.
///
/// `accepted` is `false` when the schedule was no longer pending at that
/// generation, and then nothing is stored.
pub(crate) async fn release_scheduled_message(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    message: Event,
    release: &super::scheduled_release::Release<'_>,
) -> Result<IngestResult, IngestError> {
    let auth = IngestAuth::Scheduled {
        pubkey: message.pubkey,
    };
    ingest_scheduled_message(
        state,
        &state.tracer,
        tenant,
        message,
        auth,
        IngestMode::ScheduledRelease(release),
    )
    .await
}

async fn ingest_scheduled_message(
    state: &Arc<AppState>,
    tracer: &Arc<dyn buzz_conformance::Tracer>,
    tenant: &TenantContext,
    message: Event,
    auth: IngestAuth,
    mode: IngestMode<'_>,
) -> Result<IngestResult, IngestError> {
    // The scheduled modes change the path of these kinds only; other kinds
    // write on paths that do not look at the mode.
    if !super::scheduled_send::SCHEDULABLE_KINDS.contains(&event_kind_u32(&message)) {
        return Err(IngestError::Rejected(
            "invalid: kind cannot be scheduled".into(),
        ));
    }
    Box::pin(ingest_event_in_mode(
        state, tracer, tenant, message, auth, mode, None,
    ))
    .await
}

/// Maximum allowed drift between an ordinary event's `created_at` and server
/// time, in seconds (±15 minutes). NIP-SL requires `RELEASE_WINDOW <=` this.
/// Activity repair relies on this bound to find a message whose hand-off to
/// its writer was lost (`LATE_ARRIVAL` in buzz-db's activity fill); keep the
/// two in step.
pub(crate) const MAX_TIMESTAMP_DRIFT_SECS: i64 = 900;

/// Maximum seconds in the future a kind:40100 canvas event may be timestamped.
/// Tighter than the general ±900 s drift window to prevent a ceiling-timestamped
/// head from producing a write at `head + 1` that the relay would accept (the
/// boundary head itself is within ±900 s) but that permanently stalls all later
/// legitimate writes behind an inflated floor. Invariant:
///   client ceiling (60 s, CANVAS_MAX_FUTURE_SKEW_SECS) < canvas relay bound (300 s) < relay general bound (900 s)
const CANVAS_MAX_INGEST_FUTURE_SECS: i64 = 300;

/// Returns `Ok(())` if the canvas event timestamp is within the allowed future
/// window, or `Err` with a rejection message otherwise.
///
/// Extracted as a pure function so the boundary can be regression-tested without
/// a live database or HTTP stack.
fn validate_canvas_future_timestamp(event_ts: i64, now: i64) -> Result<(), &'static str> {
    if event_ts - now > CANVAS_MAX_INGEST_FUTURE_SECS {
        return Err("invalid: canvas event timestamp too far in the future");
    }
    Ok(())
}

/// A validated kind:9007 whose channel is created when the event is stored.
struct ChannelCreateRequest {
    channel_id: Uuid,
    name: String,
    channel_type: buzz_db::channel::ChannelType,
    visibility: buzz_db::channel::ChannelVisibility,
    description: Option<String>,
    ttl_seconds: Option<i32>,
    labels: Vec<String>,
    unlisted: bool,
    admin_adds: bool,
    /// The handle the kind:9007 named; a group without one gets its default.
    handle: Option<String>,
    mentionable: bool,
    /// The key that signs the channel's member list (NIP-MA), when the create
    /// names one and the relay honors it.
    membership_authority: Option<Vec<u8>>,
    members: Vec<Vec<u8>>,
}

pub(crate) async fn validate_event_imeta(
    tenant: &TenantContext,
    state: &AppState,
    event: &Event,
    tenant_media_base: &str,
) -> Result<(), IngestError> {
    let imeta_tags: Vec<Vec<String>> = event
        .tags
        .iter()
        .filter(|t| t.kind().to_string() == "imeta")
        .map(|t| t.as_slice().iter().map(|s| s.to_string()).collect())
        .collect();
    if !imeta_tags.is_empty() {
        crate::api::validate_imeta_tags(&imeta_tags, tenant_media_base)
            .map_err(|e| IngestError::Rejected(format!("invalid: {e}")))?;
        crate::api::verify_imeta_blobs(tenant, &imeta_tags, &state.media_storage)
            .await
            .map_err(|e| match e {
                crate::api::ImetaBlobError::Invalid(reason) => {
                    IngestError::Rejected(format!("invalid: {reason}"))
                }
                crate::api::ImetaBlobError::Storage(reason) => {
                    IngestError::Internal(format!("error: {reason}"))
                }
            })?;
    }
    Ok(())
}

#[cfg(test)]
async fn ingest_event_inner(
    state: &Arc<AppState>,
    tracer: &Arc<dyn buzz_conformance::Tracer>,
    tenant: &TenantContext,
    event: Event,
    auth: IngestAuth,
) -> Result<IngestResult, IngestError> {
    ingest_event_in_mode(state, tracer, tenant, event, auth, IngestMode::Live, None).await
}

/// Await the future `make` builds, built in a frame of its own. An unoptimised
/// build keeps every future an `.await` creates in the awaiting function's
/// poll frame, and the large ones here (a database write, a command, a side
/// effect: 13 to 20 KiB each) add up to hundreds of KiB for
/// [`ingest_event_in_mode`], which a scheduled send nests twice on a 2 MiB
/// worker stack. Building the future inside this function and awaiting it boxed
/// keeps it off that frame; wrapping the call in `Box::pin` at the call site
/// would not, as the future is built there first.
fn boxed<'a, R, F>(
    make: impl FnOnce() -> F,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = R> + Send + 'a>>
where
    F: std::future::Future<Output = R> + Send + 'a,
{
    Box::pin(make())
}

/// The kind:39002 routing and acceptance of an authority's member list
/// (NIP-MA), kept outside [`ingest_event_in_mode`] and boxed in a function of
/// their own. An unoptimised build lays out a call's future as a temporary in
/// the caller's poll frame, and that frame is already hundreds of KiB, twice on
/// the stack when a scheduled send ingests its inner event: building these
/// futures inside `ingest_event_in_mode` costs every ingest the size of the
/// largest one.
type IngestFuture<'a, T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<T, IngestError>> + Send + 'a>>;

/// Boxed here, not built in `ingest_event_in_mode`: its opt-level-0 frame, nested in a scheduled send.
fn route_authority_list<'a>(
    tenant: &'a TenantContext,
    state: &'a Arc<AppState>,
    event: &'a Event,
) -> IngestFuture<'a, Uuid> {
    Box::pin(super::membership_authority::list_channel(
        tenant, state, event,
    ))
}

/// Boxed here, not built in `ingest_event_in_mode`: its opt-level-0 frame, nested in a scheduled send.
fn ingest_authority_list<'a>(
    tenant: &'a TenantContext,
    state: &'a Arc<AppState>,
    tracer: &'a Arc<dyn buzz_conformance::Tracer>,
    auth: &'a IngestAuth,
    event: &'a Event,
    channel: Uuid,
) -> IngestFuture<'a, IngestResult> {
    Box::pin(async move {
        check_token_channel_access(auth, channel).map_err(IngestError::AuthFailed)?;
        let accepted =
            super::membership_authority::accept_list(tenant, state, event, channel).await?;
        emit(
            tracer,
            TraceAction::WriteInsert {
                msg_id: msg_id_label(event.id.as_bytes()),
                channel: channel_label(channel),
                claimed_community: claimed_community_from_event(event),
            },
            state_for_request(tenant, auth.pubkey()),
        );
        Ok(accepted)
    })
}

/// The channel of a kind:5's targets and whether it takes back only its sender's own pending
/// membership requests (which needs no channel membership).
struct DeletionTargets {
    channel_id: Option<Uuid>,
    withdraws_own_request: bool,
}

/// Boxed here, not built in `ingest_event_in_mode`: its opt-level-0 frame, nested in a scheduled send.
fn deletion_targets<'a>(
    tenant: &'a TenantContext,
    state: &'a Arc<AppState>,
    event: &'a Event,
) -> IngestFuture<'a, DeletionTargets> {
    Box::pin(async move {
        let target_ids = crate::handlers::side_effects::extract_target_event_ids(event);
        if target_ids.is_empty() {
            return Ok(DeletionTargets {
                channel_id: None,
                withdraws_own_request: false,
            });
        }
        let actor = effective_message_author(event, &state.relay_keypair.public_key());
        let mut targets = Vec::with_capacity(target_ids.len());
        for target_id in &target_ids {
            targets.push(
                crate::handlers::side_effects::authorized_standard_deletion_target(
                    tenant, state, &actor, target_id,
                )
                .await
                .map_err(|e| {
                    IngestError::Internal(format!("error: looking up deletion target: {e}"))
                })?
                .ok_or_else(|| {
                    IngestError::Rejected(format!(
                        "invalid: {}",
                        crate::handlers::side_effects::DELETION_TARGET_DENIED
                    ))
                })?,
            );
        }
        let withdraws_own_request = super::membership_authority::withdraws_only_own_requests(
            state,
            tenant.community(),
            &targets,
            &actor,
        )
        .await
        .map_err(|e| IngestError::Internal(format!("error: looking up deletion target: {e}")))?;
        Ok(DeletionTargets {
            channel_id: targets[0].channel_id,
            withdraws_own_request,
        })
    })
}

/// Boxed here, not built in `ingest_event_in_mode`: its opt-level-0 frame, nested in a scheduled send.
fn community_moderator<'a>(
    tenant: &'a TenantContext,
    state: &'a Arc<AppState>,
    actor: &'a [u8],
) -> IngestFuture<'a, bool> {
    Box::pin(super::membership_request::is_community_moderator(
        tenant, state, actor,
    ))
}

/// What storing a membership request left to do.
enum RequestStored {
    /// The request is stored as pending, or was stored before (`inserted` is false).
    Pending {
        stored: Box<buzz_core::StoredEvent>,
        inserted: bool,
    },
    /// Answered with this message instead of being stored.
    Answered(String),
}

/// Boxed here, not built in `ingest_event_in_mode`: its opt-level-0 frame, nested in a scheduled send.
fn store_membership_request<'a>(
    tenant: &'a TenantContext,
    state: &'a Arc<AppState>,
    event: &'a Event,
    channel_id: Option<Uuid>,
    channel: Option<&'a buzz_db::channel::ChannelRecord>,
    moderator: Option<bool>,
) -> IngestFuture<'a, RequestStored> {
    Box::pin(async move {
        let (Some(ch_id), Some(channel)) = (channel_id, channel) else {
            return Err(IngestError::Rejected("invalid: channel not found".into()));
        };
        debug_assert_eq!(channel.id, ch_id);
        Ok(
            match super::membership_request::store(tenant, state, event, channel, moderator).await?
            {
                super::membership_request::Outcome::Pending { stored, inserted } => {
                    RequestStored::Pending { stored, inserted }
                }
                super::membership_request::Outcome::NoOp => RequestStored::Answered(String::new()),
                // A retry after a lost receipt is told what the first answer was.
                super::membership_request::Outcome::AlreadyPending(stored) => {
                    RequestStored::Answered(super::membership_request::pending_message(&stored))
                }
            },
        )
    })
}

/// Boxed here, not built in `ingest_event_in_mode`: its opt-level-0 frame, nested in a scheduled send.
fn ingest_authority_decision<'a>(
    tenant: &'a TenantContext,
    state: &'a Arc<AppState>,
    tracer: &'a Arc<dyn buzz_conformance::Tracer>,
    auth: &'a IngestAuth,
    event: &'a Event,
) -> IngestFuture<'a, IngestResult> {
    Box::pin(async move {
        let decision = super::membership_authority::parse(event)?;
        let channel = decision.channel;
        check_token_channel_access(auth, channel).map_err(IngestError::AuthFailed)?;
        let accepted =
            super::membership_authority::accept_decision(tenant, state, event, &decision).await?;
        if accepted.message.is_empty() {
            emit(
                tracer,
                TraceAction::WriteInsert {
                    msg_id: msg_id_label(event.id.as_bytes()),
                    channel: channel_label(channel),
                    claimed_community: claimed_community_from_event(event),
                },
                state_for_request(tenant, auth.pubkey()),
            );
        }
        Ok(accepted)
    })
}

async fn ingest_event_in_mode(
    state: &Arc<AppState>,
    tracer: &Arc<dyn buzz_conformance::Tracer>,
    tenant: &TenantContext,
    event: Event,
    auth: IngestAuth,
    mode: IngestMode<'_>,
    deferred: Option<&DeferredActionAdmission>,
) -> Result<IngestResult, IngestError> {
    let event_id_hex = event.id.to_hex();
    let kind_u32 = event_kind_u32(&event);
    debug!(event_id = %event_id_hex, kind = kind_u32, "ingest_event");

    // Durable community write fence: persistent ingest is a DB write the
    // deletion engine cannot exclude via serving-write leases (those cover
    // external side effects only), so the shared WS/HTTP seam must refuse
    // writes once the community leaves the active lifecycle state. Row churn
    // inside the remaining race window is swept by the destructive DB stage.
    let deletion = buzz_deletion::store(&state.db);
    map_serving_fence_state(boxed(|| deletion.is_serving_active(tenant.community())).await)?;

    if matches!(
        kind_u32,
        buzz_core::kind::KIND_NIP_FI_ALLOWLIST_ADD | buzz_core::kind::KIND_NIP_FI_ALLOWLIST_REMOVE
    ) {
        return Err(IngestError::Rejected(
            "invalid: allowlist commands require the allowlist management endpoint".into(),
        ));
    }

    if kind_u32 == buzz_core::kind::KIND_NIP_FI_ASSERTION {
        return Err(IngestError::Rejected(
            "invalid: NIP-FI assertions cannot be published".into(),
        ));
    }
    if kind_u32 == KIND_AUTH {
        return Err(IngestError::Rejected(
            "invalid: AUTH events cannot be submitted".into(),
        ));
    }
    if kind_u32 == KIND_MEMBER_ADDED_NOTIFICATION || kind_u32 == KIND_MEMBER_REMOVED_NOTIFICATION {
        return Err(IngestError::Rejected(
            "invalid: membership notifications are relay-signed only".into(),
        ));
    }

    // Typing indicators (kind:20002) never reach this gate: the HTTP bridge
    // routes them to `publish_http_typing` before ingest.
    if auth.is_http()
        && (kind_u32 == KIND_GIFT_WRAP
            || kind_u32 == KIND_PRESENCE_UPDATE
            || kind_u32 == buzz_core::kind::KIND_AGENT_PRESENCE)
    {
        return Err(IngestError::Rejected(format!(
            "invalid: kind {kind_u32} is only accepted via WebSocket"
        )));
    }

    // Kind:39002 passes this gate so that an authority's member list can reach
    // its own route (NIP-MA), which runs after the signature check below and
    // refuses with this same message every list that is not one. The general
    // writers never see a kind:39002 from a client.
    if buzz_core::kind::is_relay_only_kind(kind_u32) && kind_u32 != KIND_NIP29_GROUP_MEMBERS {
        return Err(IngestError::Rejected("restricted: relay-only kind".into()));
    }

    // Before any store read or write: the all-zero id marks channel-less rows,
    // so a client may not name it as a channel.
    reject_home_id_h_tag(&event)?;

    // Scheduled inner messages were already verified by `open_scheduled_message`;
    // skip a second Schnorr verification on the check and release paths.
    let event = if matches!(mode, IngestMode::Live) {
        // Share the event with the verify task via Arc instead of deep-cloning it
        // (tags + up to 256 KB of content). spawn_blocking only needs 'static, not
        // ownership; once it completes its Arc is dropped, so try_unwrap returns
        // the original event without ever having copied it.
        let event = std::sync::Arc::new(event);
        let event_for_verify = std::sync::Arc::clone(&event);
        let verify_result =
            tokio::task::spawn_blocking(move || verify_event(&event_for_verify)).await;
        match verify_result {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                return Err(IngestError::Rejected(format!("invalid: {e}")));
            }
            Err(e) => {
                error!("spawn_blocking panicked: {e}");
                return Err(IngestError::Internal(
                    "error: internal verification error".into(),
                ));
            }
        }
        std::sync::Arc::try_unwrap(event).unwrap_or_else(|arc| (*arc).clone())
    } else {
        event
    };

    let artifact_channel = extract_channel_id(&event);
    if kind_u32 == buzz_core::kind::KIND_ARTIFACT
        && event.pubkey == *auth.pubkey()
        && boxed(|| {
            state.db.artifact_accepted(
                buzz_db::Scope::channel_or_home(tenant.community(), artifact_channel),
                event.id.as_bytes(),
            )
        })
        .await
        .map_err(|e| IngestError::Internal(e.to_string()))?
    {
        emit(
            tracer,
            TraceAction::WriteDuplicate {
                msg_id: msg_id_label(event.id.as_bytes()),
                channel: channel_label(
                    artifact_channel
                        .ok_or_else(|| IngestError::Rejected("invalid: missing home".into()))?,
                ),
                claimed_community: claimed_community_from_event(&event),
            },
            state_for_request(tenant, auth.pubkey()),
        );
        return Ok(IngestResult {
            event_id: event_id_hex,
            accepted: true,
            message: String::new(),
        });
    }

    let now = chrono::Utc::now().timestamp();
    let event_ts = event.created_at.as_secs() as i64;
    // Scheduled messages are dated at release time; kind:30360 checks timestamp
    // drift inside `scheduled_send::accept` right after its duplicate-head check.
    if matches!(mode, IngestMode::Live)
        && kind_u32 != buzz_core::kind::KIND_SCHEDULE_INSTRUCTION
        && (event_ts - now).abs() > MAX_TIMESTAMP_DRIFT_SECS
    {
        return Err(IngestError::Rejected(
            "invalid: event timestamp too far from server time".into(),
        ));
    }

    // kind:40100 canvas events carry a tighter future ceiling — see
    // `validate_canvas_future_timestamp` for the rationale and invariant.
    if kind_u32 == KIND_CANVAS {
        if let Err(msg) = validate_canvas_future_timestamp(event_ts, now) {
            return Err(IngestError::Rejected(msg.into()));
        }
    }

    const MAX_EVENT_CONTENT_BYTES: usize = 256 * 1024; // 256 KB
                                                       // `kind:30360` enforces its own `MAX_CONTENT_LEN` in NIP-SL check 4
                                                       // (`scheduled_send::parse_instruction`), after checks 2 and 3.
    if kind_u32 != buzz_core::kind::KIND_SCHEDULE_INSTRUCTION
        && event.content.len() > MAX_EVENT_CONTENT_BYTES
    {
        return Err(IngestError::Rejected(format!(
            "invalid: content exceeds maximum size of {} bytes (got {})",
            MAX_EVENT_CONTENT_BYTES,
            event.content.len()
        )));
    }

    let is_gift_wrap = kind_u32 == KIND_GIFT_WRAP;
    if event.pubkey != *auth.pubkey() && !is_gift_wrap {
        return Err(IngestError::AuthFailed(
            "invalid: event pubkey does not match authenticated identity".into(),
        ));
    }

    // A kind:39002 is only ever an authority's member list for a channel that
    // names that authority; anything else is the relay-only kind it always was.
    let authority_list_channel = if kind_u32 == KIND_NIP29_GROUP_MEMBERS {
        if !matches!(mode, IngestMode::Live) {
            return Err(IngestError::Rejected("restricted: relay-only kind".into()));
        }
        Some(route_authority_list(tenant, state, &event).await?)
    } else {
        None
    };

    // A key admitted only as a channel's named membership authority (NIP-MA)
    // publishes that channel's authority events and nothing else. The routing
    // above already limited a member list to a channel whose authority signs it.
    if crate::api::relay_members::is_authority_only(auth.scopes())
        && !super::membership_authority::authority_only_may_write(kind_u32)
    {
        return Err(IngestError::Rejected(
            super::membership_authority::NOT_A_RELAY_MEMBER.into(),
        ));
    }
    let pin_command = matches!(kind_u32, KIND_PIN_MESSAGE | KIND_UNPIN_MESSAGE);
    let required = match authority_list_channel {
        // A member list sets who is in the channel: the scope of kind:9000
        // and kind:9001.
        Some(_) => Scope::AdminChannels,
        None => match required_scope_for_kind(kind_u32, &event) {
            Ok(scope) => scope,
            Err(msg) => return Err(IngestError::Rejected(msg.into())),
        },
    };
    // NIP-43: relay admin commands are global — channel-scoped tokens cannot
    // issue them even if the event has no `h` tag (is_global_only_kind strips
    // channel_id, but we still need to reject the token itself).
    if is_relay_admin_kind(kind_u32) && auth.channel_ids().is_some() {
        return Err(IngestError::AuthFailed(
            "restricted: relay admin commands require a global token, not a channel-scoped token"
                .into(),
        ));
    }
    // NIP-43: leave requests are also global — channel-scoped tokens cannot
    // issue them.
    if kind_u32 == KIND_NIP43_LEAVE_REQUEST && auth.channel_ids().is_some() {
        return Err(IngestError::AuthFailed(
            "restricted: leave requests require a global token".into(),
        ));
    }
    // A key admitted only as a named authority holds no scope: the kind guard
    // above is its check.
    if !crate::api::relay_members::is_authority_only(auth.scopes())
        && !auth.scopes().contains(&required)
    {
        return Err(IngestError::AuthFailed(format!(
            "restricted: insufficient scope (need {})",
            required
        )));
    }

    // Ban / timeout write-block. Runs before every kind-specific branch below
    // (commands, feedback, reports, moderation) so no write returns ahead of it.
    let allowed_during_timeout = allowed_while_timed_out(kind_u32)
        || (kind_u32 == KIND_AGENT_ROLE_GRANT && super::agent_grant::is_retirement(&event));
    enforce_write_restriction_for_action(state, tenant, auth.pubkey(), allowed_during_timeout)
        .await?;

    // The authority's list takes its own route: it is no channel write by a
    // member (the authority need not be one), it is applied, not stored and
    // side-effected afterwards, and no channel gate below applies to it.
    if let Some(channel) = authority_list_channel {
        return ingest_authority_list(tenant, state, tracer, &auth, &event, channel).await;
    }

    // The authority's decision on a request takes its own route too: the
    // authority need not be a member, and the decision is stored and settles
    // its request in one transaction rather than going through the member
    // gates below.
    if kind_u32 == buzz_core::kind::KIND_NIP29_REQUEST_DECISION {
        if !matches!(mode, IngestMode::Live) {
            return Err(IngestError::Rejected(
                "invalid: a membership decision can't be scheduled".into(),
            ));
        }
        return ingest_authority_decision(tenant, state, tracer, &auth, &event).await;
    }

    let migration_write = matches!(kind_u32, KIND_NIP29_CREATE_GROUP | KIND_NIP29_PUT_USER)
        && crate::admission::migration::is_labeled(&event);
    // Outer `kind:30360` instructions defer media checks to NIP-SL check 11
    // (`IngestMode::ScheduledCheck`) so NIP-SL checks 2 to 10 and NIP-FI fencing
    // run in spec order. Both check-only acceptance and scheduled release
    // validate read-only here so uploader previews are not consumed before
    // `scheduled_release::store` commits `MarkSentOutcome::Sent`.
    if kind_u32 == buzz_core::kind::KIND_SCHEDULE_INSTRUCTION {
        // Validated on the opened inner message inside `scheduled_send::accept`.
    } else if matches!(
        mode,
        IngestMode::ScheduledCheck | IngestMode::ScheduledRelease(_)
    ) {
        super::media_access::check_media_references_readonly(tenant, state, &event).await?;
    } else if !migration_write {
        boxed(|| super::media_access::validate_media_references(tenant, state, &event)).await?;
    }

    // Command kinds are routed AFTER signature verification, timestamp check,
    // pubkey/auth match, and scope validation — never before.
    if buzz_core::kind::is_command_kind(kind_u32) {
        return boxed(|| super::command_executor::handle_command(tenant, state, event, auth)).await;
    }

    // Product feedback is sidecarred directly into its private deployment table.
    // It never enters ordinary event storage or subscription fan-out.
    if kind_u32 == KIND_PRODUCT_FEEDBACK {
        super::product_feedback::handle(tenant, &event, state)
            .await
            .map_err(IngestError::Rejected)?;
        // Feedback is a host-resolved, channel-less write. Although its row is
        // private to operator tooling rather than ordinary event reads, this is
        // the matching modeled success action at the ingest isolation seam.
        emit_product_feedback_success(tracer, tenant, &event, &auth);
        return Ok(IngestResult {
            event_id: event_id_hex,
            accepted: true,
            message: String::new(),
        });
    }

    // NIP-56 reports are persisted only to the mod queue. They are not stored in
    // the public events table and never fan out to subscribers. Reports remain
    // available while timed out so users can signal abuse during a write-block.
    // A banned actor in the rare missed-disconnect window may also submit a
    // report; that is tolerated because reports are non-actioning signals and
    // remain visible only to moderators.
    if kind_u32 == KIND_REPORT {
        super::report::handle_report_event(tenant, &event, state, auth.channel_ids())
            .await
            .map_err(IngestError::Rejected)?;
        return Ok(IngestResult {
            event_id: event_id_hex,
            accepted: true,
            message: String::new(),
        });
    }

    if matches!(
        kind_u32,
        buzz_core::kind::KIND_GOVERNANCE_COMMAND
            | buzz_core::kind::KIND_GIT_EVIDENCE
            | buzz_core::kind::KIND_GIT_GRANT
    ) {
        if auth.channel_ids().is_some() {
            return Err(IngestError::AuthFailed(
                "restricted: governance requires an unscoped credential".into(),
            ));
        }
        if kind_u32 == buzz_core::kind::KIND_GIT_EVIDENCE {
            super::governance::evidence(tenant, state, &event, auth.issuer()).await?;
        } else if kind_u32 == buzz_core::kind::KIND_GIT_GRANT {
            super::governance::grant_command(tenant, state, &event).await?;
        } else {
            super::governance::apply(tenant, state, &event).await?;
        }
        return Ok(IngestResult {
            event_id: event_id_hex,
            accepted: true,
            message: String::new(),
        });
    }

    // Community moderation commands (9040–9044) are direct, community-global
    // mutations. They are never stored or fanned out as ordinary events; the
    // handler writes the durable audit/enforcement rows after its own capability
    // authorization. These commands are intentionally routed before the
    // timeout/write-block gate below so a timed-out admin can lift a timeout.
    // The handler independently checks the durable ban state before executing
    // any command, which also covers NIP-98 and missed live disconnects.
    if buzz_core::kind::is_moderation_command_kind(kind_u32) {
        boxed(|| super::moderation_commands::handle_moderation_command(tenant, state, &event))
            .await?;
        return Ok(IngestResult {
            event_id: event_id_hex,
            accepted: true,
            message: String::new(),
        });
    }

    // NIP-09: kind:5 may reference targets via `e` tag (regular events) OR
    // `a` tag (addressable/parameterized-replaceable events like kind:30620).
    // Checked before any target lookup so every target faces the gates below.
    if kind_u32 == KIND_NIP29_DELETE_EVENT || kind_u32 == KIND_DELETION {
        let e_count = count_e_tags(&event);
        let a_count = event
            .tags
            .iter()
            .filter(|t| t.kind().to_string() == "a")
            .count();
        if (e_count + a_count) != 1 {
            return Err(IngestError::Rejected(format!(
                "invalid: deletion events must reference exactly one target via e or a tag (got e={e_count}, a={a_count})"
            )));
        }
    }

    // A reaction, or a kind 5 targeting an event, derives its channel from
    // that target, so every channel gate below would reveal the target's
    // existence or location. Their rejections all collapse to the kind's
    // not-found denial.
    let target_denial = if kind_u32 == KIND_REACTION {
        Some(REACTION_TARGET_NOT_FOUND)
    } else if kind_u32 == KIND_DELETION
        && !crate::handlers::side_effects::extract_target_event_ids(&event).is_empty()
    {
        Some(crate::handlers::side_effects::DELETION_TARGET_DENIED)
    } else {
        None
    };
    let target_denied = |reason: &str| IngestError::Rejected(format!("invalid: {reason}"));
    // Whether this kind:5 takes back only its sender's own pending membership
    // requests, which needs no channel membership.
    let mut withdraws_own_request = false;
    let mut channel_id = if kind_u32 == KIND_REACTION {
        let reader = effective_message_author(&event, &state.relay_keypair.public_key());
        match derive_reaction_channel(tenant.community(), &state.db, &event, &reader).await {
            ReactionChannelResult::Channel(ch_id) => Some(ch_id),
            ReactionChannelResult::NoChannel => None,
            ReactionChannelResult::NotFound => {
                return Err(target_denied(REACTION_TARGET_NOT_FOUND));
            }
            ReactionChannelResult::NoTarget => {
                return Err(IngestError::Rejected(
                    "invalid: reaction must reference a target event via e tag".into(),
                ));
            }
            ReactionChannelResult::DbError(e) => {
                return Err(IngestError::Internal(format!(
                    "error: internal error looking up reaction target: {e}"
                )));
            }
        }
    } else if is_gift_wrap {
        None
    } else if kind_u32 == KIND_DELETION {
        // Standard deletion (kind:5): decide authority over the target before
        // the channel gates below, whose errors would otherwise reveal whether
        // the target exists and where. The target's channel, soft-deleted or
        // not (kind:5 carries no h-tag), then faces the token-channel,
        // membership, and archived checks.
        let targets = deletion_targets(tenant, state, &event).await?;
        withdraws_own_request = targets.withdraws_own_request;
        targets.channel_id
    } else {
        extract_channel_id(&event)
    };

    if is_global_only_kind(kind_u32) {
        channel_id = None;
    }

    if requires_h_channel_scope(kind_u32) && channel_id.is_none() {
        return Err(IngestError::Rejected(
            "invalid: channel-scoped events must include an h tag".into(),
        ));
    }

    if let Some(ch_id) = channel_id {
        check_token_channel_access(&auth, ch_id).map_err(|e| match target_denial {
            Some(reason) => target_denied(reason),
            None => IngestError::AuthFailed(e),
        })?;
    } else if let (Some(reason), Some(_)) = (target_denial, auth.channel_ids()) {
        return Err(target_denied(reason));
    } else if auth.channel_ids().is_some() {
        // Channel-scoped tokens cannot publish global events — that would bypass
        // the token's channel restriction. This covers kind:1 (global text notes),
        // kind:3 (contact lists), kind:0 (profiles), and kind:9007 (create-group
        // without an h-tag, which the create path also refuses).
        return Err(IngestError::AuthFailed(
            "restricted: channel-scoped tokens cannot publish global events".into(),
        ));
    }

    let pubkey_bytes = auth.pubkey().to_bytes().to_vec();
    // E1 (§4.8): fetch the community-scoped channel row once per request and
    // thread it through the gates below (membership open-fallback, archived
    // check, join visibility) instead of re-SELECTing it at each. `None` when
    // the event is global or the channel doesn't exist yet (kind:9007 creates
    // it later in this request); each gate keeps its existing missing-row
    // behavior.
    let mut channel_row = match channel_id {
        Some(ch_id) => load_channel_for_write(tenant, state, ch_id).await?,
        None => None,
    };
    // E1 phase-2 (§4.8 phase-2 addendum): resolve the fan-out visibility once,
    // here, through the same `channel_visibility_cached` gate fan-out uses
    // (fence 2: cached `private` wins over the prefetched row; a `private`
    // read still populates the cache). The value travels to fan-out bundled
    // with the (community, channel) it was resolved under (fence 3). When the
    // row is missing (global event, kind:9007 pre-create) this is `None` and
    // fan-out performs its own fresh fail-closed lookup — `None` is never
    // "assume open" (fence 1).
    let threaded_visibility = match (channel_id, &channel_row) {
        (Some(ch_id), Some(row)) => state
            .channel_visibility_cached(tenant.community(), ch_id, Some(row))
            .await
            .ok()
            .map(|visibility| crate::state::ThreadedChannelVisibility {
                community_id: tenant.community(),
                channel_id: ch_id,
                visibility,
            }),
        _ => None,
    };
    // Whether the sender is a community moderator, once something asked.
    let mut moderator: Option<bool> = None;
    if let Some(ch_id) = channel_id {
        if !skips_membership_gate(kind_u32) && !withdraws_own_request {
            // Spec AuthCheck (line 794): emit the verdict at the actual
            // call site. claimed_community comes from the event's h tag
            // (recorded separately to bite M2 / M8 — claim or A-host
            // driving a B-channel verdict — at the checker). The verdict
            // basis is `tenant.community()` server-resolved, confirmed
            // at `check_channel_membership`'s `is_member_cached(tenant
            // .community(), …)` call (see crates/buzz-relay/src/handlers
            // /ingest.rs:424).
            let auth_result = check_channel_membership(
                tenant.community(),
                state,
                ch_id,
                &pubkey_bytes,
                channel_row.as_ref(),
                ChannelWrite::for_kind(kind_u32),
            )
            .await;
            // A community moderator may ask the authority to remove someone
            // from a channel it is not a member of (NIP-MA), so a removal
            // the gate refuses for that reason is let through when its sender
            // is one. The lookup runs only then.
            let auth_result = match auth_result {
                Err(IngestError::Rejected(reason))
                    if reason == NOT_A_CHANNEL_MEMBER
                        && kind_u32 == KIND_NIP29_REMOVE_USER
                        && channel_row
                            .as_ref()
                            .is_some_and(|channel| channel.membership_authority.is_some()) =>
                {
                    let is_moderator = community_moderator(tenant, state, &pubkey_bytes).await;
                    match is_moderator {
                        Ok(is_moderator) => {
                            moderator = Some(is_moderator);
                            if is_moderator {
                                Ok(())
                            } else {
                                Err(IngestError::Rejected(reason))
                            }
                        }
                        Err(error) => Err(error),
                    }
                }
                other => other,
            };
            let claimed = claimed_community_from_event(&event);
            let verdict = if auth_result.is_ok() {
                Verdict::Allow
            } else {
                Verdict::Deny
            };
            emit(
                tracer,
                TraceAction::AuthCheck {
                    channel: channel_label(ch_id),
                    claimed_community: claimed,
                    verdict,
                },
                state_for_request(tenant, auth.pubkey()),
            );
            auth_result.map_err(|e| match (target_denial, e) {
                (_, err @ IngestError::Internal(_)) => err,
                (Some(reason), _) => target_denied(reason),
                (None, err) => err,
            })?;
        }
    }

    // In a channel with a membership authority (NIP-MA), put user, remove
    // user, join and leave are requests: they run every gate the same event
    // runs in any channel, then are stored for the authority to decide and
    // never applied (see `membership_request`).
    let authority_request = matches!(
        kind_u32,
        KIND_NIP29_PUT_USER
            | KIND_NIP29_REMOVE_USER
            | KIND_NIP29_JOIN_REQUEST
            | KIND_NIP29_LEAVE_REQUEST
    ) && channel_row
        .as_ref()
        .is_some_and(|channel| channel.membership_authority.is_some());

    // Handled directly — these mutate relay_members and do NOT get stored.
    // The handler enforces the durable community ban itself: the write-path
    // gate above exempts relay-admin kinds so timed-out admins keep their
    // administrative capability, which leaves bans to the handler.
    if is_relay_admin_kind(event.kind.as_u16() as u32) {
        boxed(|| crate::handlers::relay_admin::handle_relay_admin_event(tenant, state, &event))
            .await
            .map_err(map_relay_admin_error)?;
        return Ok(IngestResult {
            event_id: event_id_hex,
            accepted: true,
            message: String::new(),
        });
    }

    // Handled directly — removes the sender from relay_members. NOT stored.
    if kind_u32 == KIND_NIP43_LEAVE_REQUEST {
        if !crate::members_only::for_tenant(state, tenant)
            .await
            .map_err(IngestError::Internal)?
        {
            return Err(IngestError::Rejected(
                "invalid: relay membership is not enabled".into(),
            ));
        }

        // Freshness check: reject events outside ±120s of now (same as admin commands).
        {
            let event_ts = event.created_at.as_secs() as i64;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            if (event_ts - now).abs() > 120 {
                return Err(IngestError::Rejected(format!(
                    "invalid: leave request timestamp out of range (delta={}s, max ±120s)",
                    event_ts - now
                )));
            }
        }

        // NIP-43 spec: "This event MUST include a NIP-70 `-` tag."
        let has_protected_tag = event
            .tags
            .iter()
            .any(|t| t.as_slice().first().map(|s| s.as_str()) == Some("-"));
        if !has_protected_tag {
            return Err(IngestError::Rejected(
                "invalid: leave request must include NIP-70 protected event tag [\"-\"]".into(),
            ));
        }

        let sender_hex = event.pubkey.to_hex();

        // remove_relay_member handles both the NotFound and IsOwner cases atomically.
        let write = state
            .db
            .remove_relay_member(
                buzz_db::Scope::Home(tenant.community()),
                &sender_hex,
                &state.relay_keypair,
            )
            .await
            .map_err(|e| IngestError::Internal(format!("database error: {e}")))?;

        match write.outcome {
            buzz_db::relay_members::RemoveResult::Removed => {}
            buzz_db::relay_members::RemoveResult::NotFound => {
                return Err(IngestError::Rejected(
                    "invalid: you are not a relay member".into(),
                ));
            }
            buzz_db::relay_members::RemoveResult::IsOwner => {
                return Err(IngestError::Rejected(
                    "invalid: relay owner cannot leave".into(),
                ));
            }
            buzz_db::relay_members::RemoveResult::RoleMismatch => {
                // remove_relay_member (no role filter) never returns RoleMismatch —
                // this arm is unreachable but exhaustiveness requires it.
                return Err(IngestError::Internal(
                    "unexpected RoleMismatch from remove_relay_member".into(),
                ));
            }
        }

        // Leaving ends access now, exactly like admin removal: close the
        // member's and their agents' live sessions on every pod.
        let revoked = state
            .revoke_live_access(
                tenant,
                &event.pubkey.to_bytes(),
                &event_id_hex,
                "restricted: you left this relay",
            )
            .await;

        // Publish NIP-43 announcements — fire-and-forget.
        if let Err(e) = boxed(|| {
            crate::handlers::side_effects::publish_nip43_member_removed(tenant, state, &sender_hex)
        })
        .await
        {
            warn!(error = %e, "failed to publish NIP-43 member removed event");
        }
        crate::handlers::side_effects::fan_out_nip43_membership_list(tenant, state, write.snapshot)
            .await;

        info!(pubkey = %sender_hex, "relay member left via NIP-43 leave request");
        revoked.map_err(|e| {
            IngestError::Internal(format!("left relay but live revoke incomplete: {e}"))
        })?;

        return Ok(IngestResult {
            event_id: event_id_hex,
            accepted: true,
            message: "info: you have left this relay".into(),
        });
    }

    validate_huddle_lifecycle_event(tenant, state, &event, kind_u32).await?;

    // kind:9000 is checked person by person; the plan carries each result
    // to `persist_put_user`, which stores the event and applies it.
    let put_user = if authority_request {
        // Checked once, under the channel's locks, when it is stored.
        None
    } else if kind_u32 == KIND_NIP29_PUT_USER {
        Some(
            crate::handlers::side_effects::validate_put_user(tenant, &event, state)
                .await
                .map_err(|e| IngestError::Rejected(format!("invalid: {e}")))?,
        )
    } else {
        if crate::handlers::side_effects::is_admin_kind(kind_u32) {
            crate::handlers::side_effects::validate_admin_event(tenant, kind_u32, &event, state)
                .await
                .map_err(|e| IngestError::Rejected(format!("invalid: {e}")))?;
        }
        None
    };

    // Processed here (verify consent, mutate archived_identities, emit the
    // relay-signed 8002/8003 delta + 13535 snapshot), then — unlike the
    // NIP-43 admin commands above — the request itself falls through to normal
    // storage so the delta's `["e", request_id]` audit reference resolves.
    if is_identity_archive_request_kind(kind_u32) {
        crate::handlers::identity_archive::handle_identity_archive_event(tenant, state, &event)
            .await
            .map_err(|e| IngestError::Rejected(format!("invalid: {e}")))?;
    }

    if kind_u32 == KIND_DELETION {
        // The target's archived channel blocks the deletion, so it must
        // reject before the validator's target-kind diagnostics.
        if let Some(reason) = target_denial {
            if channel_row
                .as_ref()
                .is_some_and(|ch| ch.archived_at.is_some())
            {
                return Err(target_denied(reason));
            }
        }
        crate::handlers::side_effects::validate_standard_deletion_event(tenant, &event, state)
            .await
            .map_err(|e| IngestError::Rejected(format!("invalid: {e}")))?;
    }

    if let Some(ch_id) = channel_id {
        // A channel missing at the first read may have been created since,
        // by a kind:9007 that committed while this request ran (its creator
        // and initial members pass the membership gate then). Read it again
        // so the archived and group gates below see it.
        if channel_row.is_none() && kind_u32 != KIND_NIP29_CREATE_GROUP {
            channel_row = load_channel_for_write(tenant, state, ch_id).await?;
            // A kind that skipped the membership gate had no read of its
            // channel there. One still missing now would reach its
            // validator unchecked by the gates below, and a group created
            // in between would take it.
            if channel_row.is_none() && skips_membership_gate(kind_u32) {
                return Err(match target_denial {
                    Some(reason) => target_denied(reason),
                    None => IngestError::Rejected("invalid: channel not found".into()),
                });
            }
        }

        // Metadata edits and Solo member role changes decide the
        // archive state under the channel row lock, after its duplicate
        // check, so a resend that races the first commit is a duplicate.
        let checks_archive_in_write =
            matches!(kind_u32, KIND_NIP29_EDIT_METADATA | KIND_SOLO_MEMBER_ROLE);

        // A member may still leave an archived channel by themselves.
        let is_self_departure = crate::handlers::side_effects::is_self_departure(&event);

        // A request is stored, not applied, so a leave is no exception: no
        // request is stored while the channel is archived.
        if !checks_archive_in_write && !(is_self_departure && !authority_request) {
            if let Some(channel) = &channel_row {
                if channel.archived_at.is_some() {
                    return Err(match target_denial {
                        Some(reason) => target_denied(reason),
                        None => IngestError::Rejected("invalid: channel is archived".into()),
                    });
                }
            }
        }

        // A group is a list, not a chat. It is open, so anything stored in
        // it would be readable by anyone who names it.
        if let Some(channel) = &channel_row {
            if super::groups::is_group(&channel.channel_type)
                && (!super::groups::takes_kind(kind_u32) || !event.content.is_empty())
            {
                return Err(match target_denial {
                    Some(reason) => target_denied(reason),
                    None => IngestError::Rejected(format!(
                        "invalid: {}",
                        super::groups::GROUP_TAKES_NO_POSTS
                    )),
                });
            }
        }
    }

    // An event that takes its channel from its target is stored in that
    // channel, but every read and fan-out matches its own `h` tags. One whose
    // `h` names another channel would never be delivered, yet it would use a
    // slot under the channel's history LIMIT, so a replay cut by the limit
    // could look complete. Refuse it with the kind's not-found denial. This
    // runs after the token, membership and archive gates: an earlier refusal
    // would skip their reads, and its timing would show a sender who cannot
    // read the target's channel whether a guessed `h` names it.
    if let (Some(reason), Some(target_channel)) = (target_denial, channel_id) {
        let target_channel = target_channel.to_string();
        let mut h_tags = event
            .tags
            .iter()
            .filter(|t| t.kind().to_string() == "h")
            .peekable();
        if h_tags.peek().is_some() && !h_tags.any(|t| t.content() == Some(target_channel.as_str()))
        {
            return Err(target_denied(reason));
        }
    }

    // Artifact revisions passed the same home-channel write gates as kind 9
    // above; they are stored and published without conversation side effects.
    if kind_u32 == buzz_core::kind::KIND_ARTIFACT {
        let base =
            crate::api::media::media_base_url_for_tenant(&state.config.relay_url, tenant.host());
        validate_event_imeta(tenant, state, &event, &base).await?;
        let result = boxed(|| super::artifact::accept(state, tenant, &event, &auth)).await?;
        if let Some(ch_id) = channel_id {
            emit(
                tracer,
                TraceAction::WriteInsert {
                    msg_id: msg_id_label(event.id.as_bytes()),
                    channel: channel_label(ch_id),
                    claimed_community: claimed_community_from_event(&event),
                },
                state_for_request(tenant, auth.pubkey()),
            );
        }
        return Ok(result);
    }

    if kind_u32 == KIND_STREAM_MESSAGE_EDIT {
        validate_edit_ownership(tenant.community(), &event, state)
            .await
            .map_err(|e| IngestError::Rejected(format!("invalid: {e}")))?;
    }

    if kind_u32 == KIND_FORUM_VOTE {
        validate_forum_vote_target(tenant.community(), &event, state)
            .await
            .map_err(|e| IngestError::Rejected(format!("invalid: {e}")))?;
    }

    if kind_u32 == KIND_STREAM_MESSAGE_DIFF {
        validate_diff_event(&event).map_err(|e| IngestError::Rejected(format!("invalid: {e}")))?;
    }

    if kind_u32 == KIND_AGENT_ENGRAM {
        validate_engram_envelope(&event)
            .map_err(|e| IngestError::Rejected(format!("invalid: {e}")))?;
    }

    if kind_u32 == KIND_AGENT_TURN_METRIC {
        validate_agent_turn_metric_envelope(&event)
            .map_err(|e| IngestError::Rejected(format!("invalid: {e}")))?;

        // Ownership check: `p` tag must be the registered owner of `event.pubkey`.
        // Tag shape is already verified above; these extractions are infallible.
        let owner_hex = event
            .tags
            .iter()
            .find_map(|t| {
                let parts = t.as_slice();
                if parts.len() >= 2 && parts[0].as_str() == "p" {
                    Some(parts[1].as_str())
                } else {
                    None
                }
            })
            .expect("p tag present (validated above)");
        let agent_bytes = event.pubkey.to_bytes().to_vec();
        let owner_bytes = hex::decode(owner_hex).expect("hex validated above");
        let is_owner = state
            .db
            .is_agent_owner(
                buzz_db::Scope::Home(tenant.community()),
                &agent_bytes,
                &owner_bytes,
            )
            .await
            .map_err(|e| {
                IngestError::Internal(format!(
                    "error: db error checking agent-turn-metric ownership: {e}"
                ))
            })?;
        if !is_owner {
            return Err(IngestError::AuthFailed(
                "restricted: agent-turn-metric `p` tag must be the registered owner of this agent"
                    .into(),
            ));
        }
    }

    if kind_u32 == KIND_EVENT_REMINDER {
        validate_event_reminder(
            &event,
            state
                .feature_flags
                .startup(&crate::settings::MAX_NOT_BEFORE_DELTA),
        )
        .map_err(|e| IngestError::Rejected(format!("invalid: {e}")))?;
    }

    if kind_u32 == KIND_PERSONA {
        validate_persona_envelope(&event)
            .map_err(|e| IngestError::Rejected(format!("invalid: {e}")))?;
    }

    if kind_u32 == KIND_TEAM_CATALOG {
        validate_team_catalog_envelope(&event)
            .map_err(|e| IngestError::Rejected(format!("invalid: {e}")))?;
    }

    if kind_u32 == KIND_PROJECT {
        validate_project_envelope(&event)
            .map_err(|e| IngestError::Rejected(format!("invalid: {e}")))?;
    }

    // A kind:9007 must carry the new channel's id in its `h` tag. It creates
    // its channel when it is stored, in the same transaction (see the storage
    // dispatch below).
    let mut channel_create: Option<ChannelCreateRequest> = None;

    if kind_u32 == KIND_NIP29_CREATE_GROUP {
        // Validate name tag is present and non-empty before any DB work.
        let create_name = event.tags.iter().find_map(|t| {
            if t.kind().to_string() == "name" {
                t.content().map(|s| s.to_string())
            } else {
                None
            }
        });
        let name_error = match create_name.as_deref() {
            Some(n) => buzz_core::channel::channel_name_error(n),
            None => Some("channel name is required"),
        };
        if let Some(error) = name_error {
            return Err(IngestError::Rejected(format!("invalid: {error}")));
        }

        // Validate visibility/channel_type for ALL kind:9007 events (with or without h-tag).
        // This runs pre-storage so invalid enums are rejected before the event is persisted.
        let channel_type = super::side_effects::create_channel_type(&event)
            .map_err(|e| IngestError::Rejected(format!("invalid: {e}")))?;
        let visibility: buzz_db::channel::ChannelVisibility =
            match event.tags.iter().find_map(|t| {
                if t.kind().to_string() == "visibility" {
                    t.content().map(|s| s.to_string())
                } else {
                    None
                }
            }) {
                Some(visibility_str) => visibility_str.parse().map_err(|_| {
                    IngestError::Rejected(format!("invalid visibility: {visibility_str}"))
                })?,
                None => channel_type.default_visibility(),
            };
        let labels = super::side_effects::channel_labels_from_tags(
            &event,
            channel_type == buzz_db::channel::ChannelType::Group,
        )
        .transpose()
        .map_err(|e| IngestError::Rejected(format!("invalid: {e}")))?
        .unwrap_or_default();
        let unlisted = super::side_effects::create_flag_from_tags(&event, "unlisted")
            .map_err(|e| IngestError::Rejected(format!("invalid: {e}")))?;
        let admin_adds = super::side_effects::create_flag_from_tags(&event, "admin_adds")
            .map_err(|e| IngestError::Rejected(format!("invalid: {e}")))?;
        let admin_adds = super::groups::create_admin_adds(channel_type, &event, admin_adds)
            .map_err(|e| IngestError::Rejected(format!("invalid: {e}")))?;
        let mention = super::groups::mention_settings(
            channel_type.as_str(),
            &event,
            state.config.mentionable_groups,
        )
        .map_err(|e| IngestError::Rejected(format!("invalid: {e}")))?;
        // Checked after the shape checks above, so each of those keeps its
        // own reason. Only creation is gated; existing groups keep every rule.
        if channel_type == buzz_db::channel::ChannelType::Group && !state.config.groups_enabled {
            return Err(IngestError::Rejected(format!(
                "invalid: {}",
                super::groups::GROUP_CREATION_OFF
            )));
        }

        let membership_authority = super::membership_authority::create_authority(
            &event,
            state.config.membership_authority_enabled,
            channel_type,
        )
        .map_err(|e| IngestError::Rejected(format!("invalid: {e}")))?;

        if let Some(client_uuid) = channel_id {
            let members = super::side_effects::initial_members(&event)
                .map_err(|e| IngestError::Rejected(format!("invalid: {e}")))?;
            channel_create = Some(ChannelCreateRequest {
                channel_id: client_uuid,
                name: create_name.unwrap_or_default(),
                channel_type,
                visibility,
                description: event.tags.iter().find_map(|t| {
                    if t.kind().to_string() == "about" {
                        t.content().map(|s| s.to_string())
                    } else {
                        None
                    }
                }),
                ttl_seconds: super::resolve_ttl(&event, state.config.ephemeral_ttl_override),
                labels,
                unlisted,
                admin_adds,
                handle: mention.handle,
                mentionable: mention.mentionable.unwrap_or(false),
                membership_authority,
                members,
            });
        } else {
            // The channel is created in the same commit as its event, so a
            // refused create (a taken name, for example) reaches the client.
            return Err(IngestError::Rejected(
                "invalid: create-group must include an h tag with the new channel id".into(),
            ));
        }
    }

    if kind_u32 == KIND_NIP29_JOIN_REQUEST {
        // A join without an h-tag is meaningless — reject early.
        if channel_id.is_none() {
            return Err(IngestError::Rejected(
                "invalid: join request must include an h tag".into(),
            ));
        }
        if channel_id.is_some() {
            match &channel_row {
                Some(ch) if ch.visibility == "private" => {
                    return Err(IngestError::Rejected(
                        "restricted: channel is private".into(),
                    ));
                }
                None => {
                    return Err(IngestError::Rejected("invalid: channel not found".into()));
                }
                _ => {} // open — OK
            }
        }
        // With `admin_adds` on, only a non-member's join is refused: an
        // active member's join changes nothing and succeeds. A group with
        // `admin_adds` on refuses every join: a member's would change nothing
        // but still be stored in the open group, where anyone who names it
        // reads it. With it off, a group follows the channel rules.
        if let (Some(ch_id), Some(ch)) = (channel_id, channel_row.as_ref()) {
            if ch.admin_adds
                && (super::groups::is_group(&ch.channel_type)
                    || !state
                        .is_member_cached(tenant.community(), ch_id, &event.pubkey.to_bytes())
                        .await
                        .map_err(|e| IngestError::Internal(format!("error: {}", e.kind())))?)
            {
                return Err(IngestError::Rejected(
                    "restricted: only owners and admins can add people to this channel".into(),
                ));
            }
            // A group's members are people, so its join gets the same check
            // as a kind:9000 (`put_error`).
            if super::groups::is_group(&ch.channel_type) {
                let refusal = super::groups::require_person_joining(
                    state,
                    tenant.community(),
                    &event.pubkey.to_bytes(),
                )
                .await
                .map_err(|e| {
                    warn!(error = %e, "group join people check failed");
                    IngestError::Internal("error: membership lookup failed".into())
                })?;
                if let Some(error) = refusal {
                    return Err(IngestError::Rejected(format!("invalid: {error}")));
                }
            }
        }
    }

    if kind_u32 == super::push_lease::KIND_PUSH_LEASE {
        let outcome = super::push_lease::accept(tenant, state, &event, now)
            .await
            .map_err(map_push_accept_error)?;
        match outcome {
            buzz_db::push::AcceptLeaseOutcome::Accepted => {}
            buzz_db::push::AcceptLeaseOutcome::StaleEvent => {
                return Err(IngestError::Rejected("invalid: stale replacement".into()));
            }
            buzz_db::push::AcceptLeaseOutcome::StaleGeneration => {
                return Err(IngestError::Rejected("invalid: stale generation".into()));
            }
            buzz_db::push::AcceptLeaseOutcome::EndpointAlreadyLeased => {
                return Err(IngestError::Rejected(
                    "invalid: endpoint already leased".into(),
                ));
            }
            buzz_db::push::AcceptLeaseOutcome::LeaseQuotaExceeded => {
                return Err(IngestError::Rejected(
                    "invalid: lease quota exceeded".into(),
                ));
            }
            buzz_db::push::AcceptLeaseOutcome::SourceEventCollision => {
                return Err(IngestError::Rejected(
                    "invalid: source event collision".into(),
                ));
            }
            buzz_db::push::AcceptLeaseOutcome::ConstraintViolation => {
                return Err(IngestError::Rejected(
                    "invalid: lease constraint violation".into(),
                ));
            }
        };
        emit(
            tracer,
            TraceAction::WriteInsertGlobal {
                msg_id: msg_id_label(event.id.as_bytes()),
                claimed_community: claimed_community_from_event(&event),
            },
            state_for_request(tenant, auth.pubkey()),
        );
        return Ok(IngestResult {
            event_id: event_id_hex,
            accepted: true,
            message: String::new(),
        });
    }

    if kind_u32 == buzz_core::kind::KIND_SCHEDULE_INSTRUCTION {
        let stored = Box::pin(super::scheduled_send::accept(
            tenant, state, tracer, &event, &auth, deferred, now,
        ))
        .await?;
        emit(
            tracer,
            TraceAction::WriteInsertGlobal {
                msg_id: msg_id_label(event.id.as_bytes()),
                claimed_community: claimed_community_from_event(&event),
            },
            state_for_request(tenant, auth.pubkey()),
        );
        return Ok(IngestResult {
            event_id: event_id_hex,
            accepted: true,
            message: if stored {
                String::new()
            } else {
                super::scheduled_send::DUPLICATE.into()
            },
        });
    }

    let tenant_media_base =
        crate::api::media::media_base_url_for_tenant(&state.config.relay_url, tenant.host());
    if kind_u32 == KIND_STREAM_MESSAGE {
        validate_link_preview_tags(&event, &tenant_media_base)
            .map_err(|e| IngestError::Rejected(format!("invalid: {e}")))?;
    }
    // A message's, edit's or forum post's `g` tags mention groups (NOSTR.md,
    // Mentionable groups). Other kinds keep `g` for other uses.
    // A group can stop taking mentions after a message that mentions it was
    // stored, and a message once stored is never reported as failed. So a
    // refused live retry of a stored message (its full stored key, a
    // soft-deleted row included) answers as a duplicate, and a refused
    // release carries the refusal into its transaction, which checks the key
    // there. A schedule's admission stays strict: nothing is stored for it.
    let mut group_refusal = None;
    if let Some(ch) = channel_id {
        if let Err(refusal) =
            super::groups::check_group_mentions(state, tenant.community(), &event).await
        {
            if !matches!(refusal, IngestError::Rejected(_)) {
                return Err(refusal);
            }
            match mode {
                IngestMode::ScheduledCheck => return Err(refusal),
                IngestMode::ScheduledRelease(_) => group_refusal = Some(refusal),
                IngestMode::Live => {
                    if !state
                        .db
                        .event_key_stored_for_event_write(tenant.community(), &event)
                        .await
                        .map_err(|e| IngestError::Internal(format!("error: {}", e.kind())))?
                    {
                        return Err(refusal);
                    }
                    emit(
                        tracer,
                        TraceAction::WriteDuplicate {
                            msg_id: msg_id_label(event.id.as_bytes()),
                            channel: channel_label(ch),
                            claimed_community: claimed_community_from_event(&event),
                        },
                        state_for_request(tenant, auth.pubkey()),
                    );
                    return Ok(IngestResult {
                        event_id: event_id_hex,
                        accepted: true,
                        message: "duplicate:".into(),
                    });
                }
            }
        }
    }

    let migration_media = if migration_write {
        Some(super::media_access::authorize_media_references(tenant, state, &event).await?)
    } else {
        None
    };
    validate_event_imeta(tenant, state, &event, &tenant_media_base).await?;

    // A pin command's `e` tag names its target, not a thread parent.
    let thread_meta = if kind_u32 != KIND_SOLO_MEMBER_ROLE
        && !pin_command
        && requires_h_channel_scope(kind_u32)
    {
        if let Some(ch_id) = channel_id {
            resolve_nip10_thread_meta(tenant.community(), &event, ch_id, state).await?
        } else {
            None
        }
    } else {
        None
    };

    // The message inside a schedule instruction has passed every check a live
    // send meets. Nothing has been written for it, and nothing is.
    if matches!(mode, IngestMode::ScheduledCheck) {
        return Ok(IngestResult {
            event_id: event_id_hex,
            accepted: true,
            message: String::new(),
        });
    }

    if let Some(hashes) = migration_media {
        // Confirm a committed retry even when the migration budget is paused.
        // The storage transactions still deduplicate concurrent arrivals.
        if state
            .db
            .live_event_exists_for_event_write(tenant.community(), &event)
            .await
            .map_err(|e| IngestError::Internal(format!("error: {}", e.kind())))?
        {
            if let Some(ch) = channel_id {
                emit(
                    tracer,
                    TraceAction::WriteDuplicate {
                        msg_id: msg_id_label(event.id.as_bytes()),
                        channel: channel_label(ch),
                        claimed_community: claimed_community_from_event(&event),
                    },
                    state_for_request(tenant, auth.pubkey()),
                );
            }
            return Ok(IngestResult {
                event_id: event_id_hex,
                accepted: true,
                message: "duplicate:".into(),
            });
        }
        // Publication markers consume previews. Keep the authorization reads
        // above and take a shared permit before writing any markers.
        let transport = if auth.is_http() { "http" } else { "websocket" };
        crate::admission::migration::admit_authorized_write(&state.redis_pool, transport)
            .await
            .map_err(IngestError::Migration)?;
        boxed(|| super::media_access::record_media_publications(tenant, state, hashes)).await?;
    }

    // Pre-validate kind:0 content before storage so we don't store an event
    // whose profile sync will silently fail in the side-effect handler.
    if kind_u32 == KIND_PROFILE
        && serde_json::from_str::<serde_json::Value>(&event.content).is_err()
    {
        return Err(IngestError::Rejected(
            "invalid: kind:0 content must be valid JSON".into(),
        ));
    }

    if kind_u32 == KIND_EMOJI_SET || kind_u32 == KIND_EMOJI_LIST {
        validate_custom_emoji_tags(&event)?;
    }
    if kind_u32 == KIND_EMOJI_ENTRY {
        validate_emoji_entry(&event)?;
    }

    // Resolve the target reference, then use one DB transaction to upsert the
    // reaction row (dedup via ON CONFLICT) with reaction_event_id already set and
    // store the kind:7 event. This replaces the post-storage side-effect handler.
    if kind_u32 == KIND_REACTION {
        // Extract target event hex from last e-tag (NIP-25).
        let target_hex = event
            .tags
            .iter()
            .rev()
            .find_map(|tag| {
                if tag.kind().to_string() == "e" {
                    tag.content().and_then(|v| {
                        if v.len() == 64 && v.chars().all(|c| c.is_ascii_hexdigit()) {
                            Some(v.to_string())
                        } else {
                            None
                        }
                    })
                } else {
                    None
                }
            })
            .ok_or_else(|| {
                IngestError::Rejected(
                    "invalid: reaction must reference a target event via e tag".into(),
                )
            })?;

        let target_id = hex::decode(&target_hex)
            .map_err(|_| IngestError::Rejected("invalid: malformed reaction target id".into()))?;

        let actor_bytes = effective_message_author(&event, &state.relay_keypair.public_key());
        let emoji = if event.content.is_empty() {
            "+"
        } else {
            &event.content
        };

        validate_reaction_emoji(&event, emoji)?;

        // Atomically upsert the reaction row with this kind:7 event id, then store
        // the event in the same transaction. Ordering is load-bearing: active
        // duplicate reactions must return before storing a duplicate kind:7 event.
        let thread_params = thread_meta.as_ref().map(|m| m.as_params());
        let (stored_event, was_inserted) = match state
            .db
            .insert_reaction_event_with_thread_metadata(
                channel_id.map_or_else(
                    || buzz_db::Scope::Home(tenant.community()),
                    |channel| buzz_db::Scope::Channel(tenant.community(), channel),
                ),
                &event,
                thread_params,
                &target_id,
                &actor_bytes,
                emoji,
            )
            .await
            .map_err(|e| IngestError::Internal(format!("error: {}", e.kind())))?
        {
            buzz_db::ReactionEventInsertOutcome::TargetMissing => {
                return Err(IngestError::Rejected(format!(
                    "invalid: {REACTION_TARGET_NOT_FOUND}"
                )));
            }
            buzz_db::ReactionEventInsertOutcome::Duplicate => {
                return Ok(IngestResult {
                    event_id: event_id_hex,
                    accepted: false,
                    message: "duplicate: reaction already exists".into(),
                });
            }
            buzz_db::ReactionEventInsertOutcome::Inserted {
                stored_event,
                was_inserted,
            } => (stored_event, was_inserted),
        };

        let pubkey_hex = auth.pubkey().to_hex();
        // Spec WriteInsert (line 514) / WriteDuplicate (line 606) /
        // WriteInsertGlobal (line 559): emit the abstract write action. The
        // persist API returns `was_inserted` (true → Insert/Global, false →
        // Duplicate). Reactions on project events (issue/PR roots and their
        // comments) carry no `h` tag, so `channel_id` can be `None` here —
        // mirror the message write's three-way split instead of asserting a
        // channel, which panicked the ingest worker on those events.
        let claimed = claimed_community_from_event(&event);
        let action = match (channel_id, was_inserted) {
            (Some(ch), true) => TraceAction::WriteInsert {
                msg_id: msg_id_label(event.id.as_bytes()),
                channel: channel_label(ch),
                claimed_community: claimed,
            },
            (Some(ch), false) => TraceAction::WriteDuplicate {
                msg_id: msg_id_label(event.id.as_bytes()),
                channel: channel_label(ch),
                claimed_community: claimed,
            },
            (None, _) => TraceAction::WriteInsertGlobal {
                msg_id: msg_id_label(event.id.as_bytes()),
                claimed_community: claimed,
            },
        };
        emit(tracer, action, state_for_request(tenant, auth.pubkey()));
        dispatch_persistent_event(
            tenant,
            state,
            &stored_event,
            kind_u32,
            &pubkey_hex,
            threaded_visibility.clone(),
        )
        .await;

        return Ok(IngestResult {
            event_id: event_id_hex,
            accepted: true,
            message: String::new(),
        });
    }

    // Parse a canvas `expected-revision` precondition once, ahead of the write
    // dispatch. Malformed or duplicate tags reject here (never reaching the DB);
    // an absent tag yields `None`, routing canvas writes to the generic append.
    let canvas_revision_spec = if kind_u32 == KIND_CANVAS {
        parse_canvas_expected_revision(&event)?
    } else {
        None
    };

    let workflow_deletion = crate::handlers::side_effects::is_workflow_deletion(&event);
    let atomic_deletion = crate::handlers::side_effects::is_atomic_deletion(kind_u32, &event);
    // A new message in a DM resurfaces it for members who hid it.
    let dm_message = match (channel_id, &channel_row) {
        (Some(ch_id), Some(channel))
            if channel.channel_type == "dm"
                && matches!(
                    kind_u32,
                    KIND_STREAM_MESSAGE | KIND_STREAM_MESSAGE_V2 | KIND_STREAM_MESSAGE_DIFF
                ) =>
        {
            Some(ch_id)
        }
        _ => None,
    };
    let mut dm_snapshots = Vec::new();
    let mut message = String::new();
    let mut repo_reservation = None;
    let mut co_owner = None;
    let (stored_event, was_inserted) = if let Some(create) = channel_create.as_ref() {
        let creator = event.pubkey.to_bytes();
        let channel = buzz_db::channel::NewChannel {
            name: &create.name,
            channel_type: create.channel_type,
            visibility: create.visibility,
            description: create.description.as_deref(),
            created_by: &creator,
            ttl_seconds: create.ttl_seconds,
            labels: &create.labels,
            unlisted: create.unlisted,
            admin_adds: create.admin_adds,
            handle: create.handle.as_deref(),
            mentionable: create.mentionable,
            membership_authority: create.membership_authority.as_deref(),
            members: &create.members,
        };
        match state
            .db
            .create_channel_with_event(
                buzz_db::Scope::Channel(tenant.community(), create.channel_id),
                channel,
                &event,
            )
            .await
            .map_err(|e| match e {
                buzz_db::DbError::ChannelNameTaken(_)
                | buzz_db::DbError::GroupNameTaken(_)
                | buzz_db::DbError::GroupHandleTaken(_) => {
                    IngestError::Rejected(format!("invalid: {e}"))
                }
                // A setting the create may not have (for example
                // `admin_adds` on a starter channel) is the client's error.
                buzz_db::DbError::AccessDenied(reason) => {
                    IngestError::Rejected(format!("invalid: {reason}"))
                }
                _ => IngestError::Internal(format!("error: {}", e.kind())),
            })? {
            buzz_db::channel::ChannelCreate::Created(stored, added_co_owner) => {
                co_owner = added_co_owner;
                metrics::counter!(
                    "buzz_channels_created_total",
                    "community" => tenant.host().to_owned(),
                    "type" => create.channel_type.to_string()
                )
                .increment(1);
                (*stored, true)
            }
            // Resending a create whose OK was lost confirms it. Anything else
            // for a taken UUID is refused. Neither writes anything, so the
            // create's side effects never run again.
            buzz_db::channel::ChannelCreate::Exists { resent } => {
                return Ok(IngestResult {
                    event_id: event_id_hex,
                    accepted: resent,
                    message: if resent {
                        "duplicate:".into()
                    } else {
                        "duplicate: channel already exists".into()
                    },
                });
            }
        }
    } else if workflow_deletion {
        // A single commit owns public acceptance, domain mutation, and dispatch.
        // Failure rolls everything back; identical concurrent requests cannot
        // divide insertion and repair ownership between two relay workers.
        crate::handlers::side_effects::persist_workflow_deletion(tenant, &event, state)
            .await
            .map_err(|e| IngestError::Internal(format!("error: workflow deletion failed: {e}")))?
    } else if atomic_deletion {
        // One commit stores the deletion and soft-deletes its targets, so an
        // accepted deletion never leaves its target live. Failure stores
        // nothing; the client is told and can resend.
        let thread_params = thread_meta.as_ref().map(|m| m.as_params());
        crate::handlers::side_effects::persist_deletion(
            tenant,
            &event,
            state,
            channel_id,
            thread_params,
        )
        .await
        .map_err(|e| IngestError::Internal(format!("error: deletion failed: {e}")))?
    } else if authority_request {
        // Stored for the authority to decide; nothing is applied and nobody is
        // told. A request that would change nothing is answered and dropped.
        match store_membership_request(
            tenant,
            state,
            &event,
            channel_id,
            channel_row.as_ref(),
            moderator,
        )
        .await?
        {
            RequestStored::Pending { stored, inserted } => {
                if inserted {
                    message = super::membership_request::pending_message(&stored.event.id);
                }
                (*stored, inserted)
            }
            RequestStored::Answered(message) => {
                return Ok(IngestResult {
                    event_id: event_id_hex,
                    accepted: true,
                    message,
                });
            }
        }
    } else if let Some(plan) = put_user {
        // One commit stores the event and applies its membership changes. A
        // failure stores nothing, so the client is told and can resend it.
        // Refusing everyone under the membership lock is the client's error;
        // anything else is ours.
        let thread_params = thread_meta.as_ref().map(|m| m.as_params());
        let (stored, inserted, ok_message) = boxed(|| {
            crate::handlers::side_effects::persist_put_user(
                tenant,
                &event,
                state,
                plan,
                thread_params,
            )
        })
        .await
        .map_err(|e| match e.downcast_ref::<buzz_db::DbError>() {
            Some(buzz_db::DbError::AccessDenied(reason)) => {
                IngestError::Rejected(format!("invalid: {reason}"))
            }
            _ => IngestError::Internal(format!("error: membership write failed: {e}")),
        })?;
        message = ok_message;
        (stored, inserted)
    } else if kind_u32 == KIND_AGENT_ROLE_GRANT {
        let nip_fi = deferred.and_then(|admission| admission.nip_fi.as_ref());
        super::agent_grant::persist(tenant, state, &event, nip_fi).await?
    } else if kind_u32 == KIND_SOLO_MEMBER_ROLE {
        super::solo_member_role::persist(tenant, state, &event).await?
    } else if pin_command {
        super::pins::persist(tenant, state, &event).await?
    } else if kind_u32 == KIND_NIP29_REMOVE_USER {
        let thread_params = thread_meta.as_ref().map(|m| m.as_params());
        boxed(|| {
            crate::handlers::side_effects::persist_remove_user(tenant, &event, state, thread_params)
        })
        .await
        .map_err(|e| match e.downcast_ref::<buzz_db::DbError>() {
            Some(buzz_db::DbError::AccessDenied(reason)) => {
                IngestError::Rejected(format!("invalid: {reason}"))
            }
            Some(buzz_db::DbError::SignerRestricted(restriction)) => {
                write_restriction_denial(false, restriction, Utc::now()).unwrap_or_else(|| {
                    IngestError::AuthFailed("restricted: you may not remove this owner".into())
                })
            }
            Some(buzz_db::DbError::SignerSeatRequired) => IngestError::AuthFailed(
                "relay_membership_required: You must be a relay member to access this relay".into(),
            ),
            Some(missing @ buzz_db::DbError::MemberNotFound(_)) => {
                IngestError::Rejected(format!("invalid: {missing}"))
            }
            _ => IngestError::Internal(format!("error: membership removal failed: {e}")),
        })?
    } else if kind_u32 == KIND_NIP29_EDIT_METADATA {
        // One commit stores the event and applies its channel changes. A
        // failure stores nothing, so the client is told and can resend it.
        // A refusal decided under the lock (for example, restoring a channel
        // that is not archived) is the client's error; anything else is ours.
        let group = channel_row
            .as_ref()
            .is_some_and(|channel| super::groups::is_group(&channel.channel_type));
        boxed(|| crate::handlers::side_effects::persist_edit_metadata(tenant, &event, state, group))
            .await
            .map_err(|e| match e.downcast_ref::<buzz_db::DbError>() {
                Some(buzz_db::DbError::AccessDenied(reason)) => {
                    IngestError::Rejected(format!("invalid: {reason}"))
                }
                Some(
                    taken @ (buzz_db::DbError::ChannelNameTaken(_)
                    | buzz_db::DbError::GroupNameTaken(_)
                    | buzz_db::DbError::GroupHandleTaken(_)),
                ) => IngestError::Rejected(format!("invalid: {taken}")),
                _ => IngestError::Internal(format!("error: channel update failed: {e}")),
            })?
    } else if buzz_core::kind::is_replaceable(kind_u32) {
        // NIP-16 replaceable event — atomic replace with stale-write protection.
        // channel_id is None for global kinds (0, 1, 3) due to step 5b above.
        state
            .db
            .replace_addressable_event(
                buzz_db::Scope::channel_or_home(tenant.community(), channel_id),
                &event,
            )
            .await
            .map_err(|e| IngestError::Internal(format!("error: {}", e.kind())))?
    } else if kind_u32 == KIND_GIT_REPO_ANNOUNCEMENT {
        use crate::api::git::binding::{resolve_repo_binding, RepoBinding};

        let repo_id = buzz_db::event::extract_d_tag(&event).unwrap_or_default();
        if !super::side_effects::validate_repo_id(&repo_id) {
            return Err(IngestError::Rejected(
                "invalid: repository identifier must be 1–64 letters, digits, dots, underscores \
                 or hyphens, with no leading dot, '..', or '.git' suffix"
                    .into(),
            ));
        }
        let announced = match resolve_repo_binding(&event) {
            RepoBinding::Bound(channel) => Some(channel),
            RepoBinding::NotBound | RepoBinding::Broken => None,
        };
        let stored_announcement = state
            .db
            .store_git_repo_announcement(
                tenant.community(),
                &event,
                &repo_id,
                announced,
                i64::from(state.config.git_max_repos_per_pubkey),
                super::side_effects::initial_ref_state(state, tenant, &event.pubkey, &repo_id),
            )
            .await
            .map_err(|e| match e {
                buzz_db::DbError::GitAnnouncementRejected(reason) => {
                    IngestError::Rejected(format!("invalid: {reason}"))
                }
                _ => IngestError::Internal(format!("error: {}", e.kind())),
            })?;
        repo_reservation = Some(super::side_effects::RepoReservation::from(
            &stored_announcement,
        ));
        (stored_announcement.event, stored_announcement.inserted)
    } else if is_parameterized_replaceable(kind_u32) {
        // NIP-33 parameterized replaceable — keyed by (kind, pubkey, d_tag).
        let d_tag = buzz_db::event::extract_d_tag(&event).unwrap_or_default();
        if d_tag.len() > buzz_db::event::D_TAG_MAX_LEN {
            return Err(IngestError::Rejected(format!(
                "invalid: d tag too long ({} bytes, max {})",
                d_tag.len(),
                buzz_db::event::D_TAG_MAX_LEN,
            )));
        }
        state
            .db
            .replace_parameterized_event(
                buzz_db::Scope::channel_or_home(tenant.community(), channel_id),
                &event,
                &d_tag,
            )
            .await
            .map_err(|e| IngestError::Internal(format!("error: {}", e.kind())))?
    } else if let Some(spec) = canvas_revision_spec.as_ref() {
        // Canvas write carrying an optimistic-concurrency precondition. Plain
        // canvas writes (no `expected-revision` tag) fall through to the generic
        // append path below, preserving unconditional behavior. The channel is
        // guaranteed present here: KIND_CANVAS requires an `h` tag and step 5b
        // resolved it into `channel_id`.
        let channel = channel_id
            .ok_or_else(|| IngestError::Rejected("invalid: canvas event missing channel".into()))?;
        let precondition = match spec {
            CanvasRevisionSpec::NoHead => buzz_db::ChannelHeadPrecondition::ExpectNoHead,
            CanvasRevisionSpec::Head(id) => buzz_db::ChannelHeadPrecondition::ExpectedHead(id),
        };
        let (stored_event, status) = state
            .db
            .insert_canvas_head_checked(
                buzz_db::Scope::Channel(tenant.community(), channel),
                &event,
                precondition,
            )
            .await
            .map_err(|e| IngestError::Internal(format!("error: {}", e.kind())))?;
        match status {
            buzz_db::ChannelHeadWriteStatus::RevisionMissing => {
                return Err(IngestError::CanvasConflict(
                    "conflict: canvas revision does not exist".into(),
                ));
            }
            buzz_db::ChannelHeadWriteStatus::RevisionMismatch => {
                return Err(IngestError::CanvasConflict(
                    "conflict: canvas changed since it was loaded".into(),
                ));
            }
            buzz_db::ChannelHeadWriteStatus::SupersedeFailed => {
                return Err(IngestError::CanvasConflict(
                    "conflict: canvas write does not supersede the current head".into(),
                ));
            }
            buzz_db::ChannelHeadWriteStatus::Inserted => (stored_event, true),
            buzz_db::ChannelHeadWriteStatus::Duplicate => (stored_event, false),
        }
    } else if let IngestMode::ScheduledRelease(release) = mode {
        // One commit stores the message and ends its schedule as sent, and it
        // applies only while the schedule is pending at the released generation.
        let thread_params = thread_meta.as_ref().map(|m| m.as_params());
        let (stored_event, inserted, snapshots) = match boxed(|| {
            super::scheduled_release::store(
                tenant,
                state,
                &event,
                channel_id,
                dm_message,
                thread_params,
                release,
                group_refusal,
            )
        })
        .await?
        {
            super::scheduled_release::StoreOutcome::Stored(stored_event, inserted, snapshots) => {
                (*stored_event, inserted, snapshots)
            }
            super::scheduled_release::StoreOutcome::AlreadyEnded => {
                return Ok(IngestResult {
                    event_id: event_id_hex,
                    accepted: false,
                    message: "schedule is no longer pending".into(),
                });
            }
            super::scheduled_release::StoreOutcome::Disconnected => {
                return Err(IngestError::NipFiDenied(
                    "restricted: authorization denied".into(),
                ));
            }
        };
        dm_snapshots = snapshots;
        (stored_event, inserted)
    } else if let Some(dm) = dm_message {
        // One commit stores the message and resurfaces the DM, so a failure
        // stores neither and the client's resend is not a duplicate.
        let thread_params = thread_meta.as_ref().map(|m| m.as_params());
        let (stored_event, inserted, snapshots) =
            crate::handlers::side_effects::persist_dm_message(
                tenant,
                state,
                &event,
                dm,
                thread_params,
            )
            .await
            .map_err(|e| {
                error!(event_id = %event_id_hex, "DM message write failed: {e}");
                match e.downcast_ref::<buzz_db::DbError>() {
                    Some(db) => {
                        IngestError::Internal(format!("error: database error: {}", db.kind()))
                    }
                    None => IngestError::Internal("error: database error".into()),
                }
            })?;
        dm_snapshots = snapshots;
        (stored_event, inserted)
    } else {
        let thread_params = thread_meta.as_ref().map(|m| m.as_params());
        match state
            .db
            .insert_event_with_thread_metadata(
                buzz_db::Scope::channel_or_home(tenant.community(), channel_id),
                &event,
                thread_params,
            )
            .await
        {
            Ok(result) => result,
            Err(e) => {
                return Err(match e {
                    buzz_db::DbError::AuthEventRejected => {
                        IngestError::Rejected("invalid: AUTH events cannot be stored".into())
                    }
                    other => {
                        IngestError::Internal(format!("error: database error: {}", other.kind()))
                    }
                });
            }
        }
    };

    if !was_inserted {
        return Ok(IngestResult {
            event_id: event_id_hex,
            accepted: true,
            message: "duplicate:".into(),
        });
    }

    // These commands applied their changes in the insert's own transaction.
    let persisted_atomically = workflow_deletion
        || atomic_deletion
        || authority_request
        || kind_u32 == KIND_NIP29_PUT_USER
        || kind_u32 == KIND_NIP29_REMOVE_USER
        || kind_u32 == KIND_NIP29_EDIT_METADATA
        || kind_u32 == KIND_SOLO_MEMBER_ROLE;
    if !persisted_atomically && crate::handlers::side_effects::is_side_effect_kind(kind_u32) {
        use super::side_effects::handle_side_effects;
        if let Err(e) = boxed(|| {
            handle_side_effects(tenant, kind_u32, &event, state, repo_reservation, co_owner)
        })
        .await
        {
            // error!, not warn!: the event was accepted but its side effects
            // (channel creation, git repo seeding, …) did not run — the relay
            // is now in a state the client believes it isn't. Production runs
            // RUST_LOG=error, so warn! made these failures invisible during
            // the #3527 triage.
            error!(event_id = %event_id_hex, kind = kind_u32, "Side effect failed: {e}");
        }
    }

    // A freshly inserted reply changed its thread's counters (updated in the
    // same transaction as the insert) — push a fresh relay-signed 39005 so
    // subscribed clients can update badge counts without refetching the head
    // window. Page responses recompute summaries independently, so this is
    // fan-out-only and best-effort.
    if let Some(meta) = &thread_meta {
        crate::handlers::side_effects::emit_live_thread_summary(
            tenant,
            state,
            meta.channel_id,
            meta.root_event_id.clone(),
        );
    }

    // The DM's resurfacing snapshots committed with the message, so a read
    // made on the message already sees the DM. Live subscribers get them too.
    for snapshot in &dm_snapshots {
        crate::handlers::side_effects::dispatch_dm_visibility_snapshot(tenant, state, snapshot)
            .await;
    }

    let pubkey_hex = auth.pubkey().to_hex();
    // Spec WriteInsert (line 514) / WriteInsertGlobal (line 559) /
    // WriteDuplicate (line 606): emit the abstract write at the trailing
    // dispatch site. `channel_id.is_some()` distinguishes channel-bearing
    // (Insert/Duplicate) from channel-less (InsertGlobal); `was_inserted`
    // distinguishes accepted-new (Insert/Global) from no-op-on-conflict
    // (Duplicate). The WriteInsertGlobal duplicate case is not modeled
    // separately in the spec (channel-less duplicates collapse to the
    // same observation shape as channel-less inserts at this seam);
    // see docs/spec/MultiTenantRelay.tla lines 559-595.
    {
        let claimed = claimed_community_from_event(&event);
        let action = match (channel_id, was_inserted) {
            (Some(ch), true) => TraceAction::WriteInsert {
                msg_id: msg_id_label(event.id.as_bytes()),
                channel: channel_label(ch),
                claimed_community: claimed,
            },
            (Some(ch), false) => TraceAction::WriteDuplicate {
                msg_id: msg_id_label(event.id.as_bytes()),
                channel: channel_label(ch),
                claimed_community: claimed,
            },
            (None, _) => TraceAction::WriteInsertGlobal {
                msg_id: msg_id_label(event.id.as_bytes()),
                claimed_community: claimed,
            },
        };
        emit(tracer, action, state_for_request(tenant, auth.pubkey()));
    }
    #[cfg(test)]
    if let Some(dm) = dm_message {
        crate::handlers::side_effects::notice_barrier::reached(dm, &event.pubkey.to_bytes()).await;
    }
    dispatch_persistent_event(
        tenant,
        state,
        &stored_event,
        kind_u32,
        &pubkey_hex,
        threaded_visibility.clone(),
    )
    .await;

    Ok(IngestResult {
        event_id: event_id_hex,
        accepted: true,
        message,
    })
}

#[cfg(test)]
mod writer_write_rule_tests {
    use super::*;
    use buzz_core::kind::{
        KIND_CANVAS, KIND_CHANNEL_PINS, KIND_FORUM_COMMENT, KIND_FORUM_POST,
        KIND_NIP29_DELETE_EVENT, KIND_NIP29_EDIT_METADATA, KIND_NIP29_PUT_USER, KIND_REACTION,
        KIND_STREAM_MESSAGE, KIND_STREAM_MESSAGE_DIFF, KIND_STREAM_MESSAGE_EDIT,
        KIND_STREAM_MESSAGE_PINNED, KIND_STREAM_MESSAGE_V2, KIND_TYPING_INDICATOR,
        KIND_WORKFLOW_DEF,
    };

    /// A writer may write chat only. A kind that is not listed needs full
    /// channel authority, so a kind added later is denied to writers until
    /// someone lists it here.
    ///
    /// Mutation: add a kind to the `Chat` arm of `ChannelWrite::for_kind`
    /// that is not chat (or default the `_` arm to `Chat`) and this fails.
    #[test]
    fn only_chat_kinds_are_open_to_a_writer() {
        let writer = Some("writer");
        for kind in [
            KIND_STREAM_MESSAGE,
            KIND_STREAM_MESSAGE_V2,
            KIND_STREAM_MESSAGE_EDIT,
            KIND_REACTION,
            KIND_DELETION,
            KIND_NIP29_DELETE_EVENT,
        ] {
            assert_eq!(ChannelWrite::for_kind(kind), ChannelWrite::Chat, "{kind}");
            assert!(
                role_may_post(writer, ChannelWrite::for_kind(kind)),
                "{kind}"
            );
        }
        for kind in [
            KIND_FORUM_POST,
            KIND_FORUM_COMMENT,
            KIND_STREAM_MESSAGE_DIFF,
            KIND_STREAM_MESSAGE_PINNED,
            KIND_CHANNEL_PINS,
            KIND_CANVAS,
            KIND_WORKFLOW_DEF,
            KIND_TYPING_INDICATOR,
            KIND_NIP29_EDIT_METADATA,
            45010,
            48101,
            9999,
        ] {
            assert_eq!(ChannelWrite::for_kind(kind), ChannelWrite::Post, "{kind}");
            assert!(
                !role_may_post(writer, ChannelWrite::for_kind(kind)),
                "a writer must not write kind {kind}"
            );
        }
        // Membership commands are decided by their own rules; any active role
        // may leave.
        assert_eq!(
            ChannelWrite::for_kind(KIND_NIP29_PUT_USER),
            ChannelWrite::Membership
        );
        assert!(role_may_post(writer, ChannelWrite::Membership));
        // Editing or deleting its own event: chat targets only.
        for kind in [KIND_STREAM_MESSAGE, KIND_STREAM_MESSAGE_V2, KIND_REACTION] {
            assert_eq!(ChannelWrite::for_own_target_kind(kind), ChannelWrite::Chat);
        }
        for kind in [
            KIND_FORUM_POST,
            KIND_FORUM_COMMENT,
            45010,
            KIND_NIP29_PUT_USER,
        ] {
            assert_eq!(
                ChannelWrite::for_own_target_kind(kind),
                ChannelWrite::Post,
                "{kind}"
            );
            assert!(!role_may_post(
                writer,
                ChannelWrite::for_own_target_kind(kind)
            ));
        }
    }

    /// Every other role keeps what it had: a guest never writes, and a member,
    /// bot, admin or owner writes everything.
    #[test]
    fn role_table_for_each_write_class() {
        for (role, chat, post) in [
            ("owner", true, true),
            ("admin", true, true),
            ("member", true, true),
            ("bot", true, true),
            ("guest", false, false),
            ("writer", true, false),
            ("superuser", false, false),
        ] {
            assert_eq!(
                role_may_post(Some(role), ChannelWrite::Chat),
                chat,
                "{role} chat"
            );
            assert_eq!(
                role_may_post(Some(role), ChannelWrite::Post),
                post,
                "{role} post"
            );
        }
        assert!(!role_may_post(None, ChannelWrite::Chat));
        assert!(!role_may_post(None, ChannelWrite::Post));
    }
}

#[cfg(test)]
mod postgres_tests {
    use std::sync::Mutex;

    use super::*;
    use buzz_conformance::{TraceStep, Tracer};
    use buzz_core::kind::{
        KIND_CANVAS, KIND_FORUM_COMMENT, KIND_FORUM_POST, KIND_FORUM_VOTE, KIND_LONG_FORM,
        KIND_MANAGED_AGENT, KIND_PERSONA, KIND_PRESENCE_UPDATE, KIND_STREAM_MESSAGE,
        KIND_STREAM_MESSAGE_DIFF, KIND_TEAM, KIND_USER_STATUS,
    };
    use nostr::{EventBuilder, Kind};

    /// A channel lookup failure must deny the write. Before, the error became
    /// "no row", which skipped the archive check while a cached membership
    /// still authorized the write.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn check_channel_write_denies_when_channel_lookup_fails() {
        let state = crate::state::tests::test_state_with_unreachable_database_url(
            "postgres://buzz:buzz_dev@127.0.0.1:1/buzz", // sadscan:disable np.postgres.1
        )
        .await;
        let community = buzz_core::tenant::CommunityId::from_uuid(Uuid::nil());
        let tenant = TenantContext::resolved(community, "archive.test");
        let keys = nostr::Keys::generate();
        let channel_id = Uuid::new_v4();
        state.membership_cache.seed_member(
            (community, channel_id, keys.public_key().to_bytes().to_vec()),
            true,
        );
        let auth = IngestAuth::Nip42 {
            pubkey: keys.public_key(),
            scopes: vec![],
            channel_ids: None,
            conn_id: Uuid::new_v4(),
            issuer: None,
        };

        let result = check_channel_write(&tenant, &state, &auth, channel_id).await;

        match result {
            Err(IngestError::Internal(err)) => {
                assert!(err.starts_with("error: database error"), "{err}")
            }
            other => panic!("a failed channel lookup must deny as internal, got {other:?}"),
        }
    }

    #[test]
    fn missing_huddle_backing_channel_is_a_client_rejection() {
        let channel_id = Uuid::new_v4();
        assert!(matches!(
            map_huddle_backing_channel_error(buzz_db::DbError::ChannelNotFound(channel_id)),
            IngestError::Rejected(message) if message.contains("backing channel not found")
        ));
    }

    #[test]
    fn huddle_backing_channel_lookup_outage_is_internal() {
        let error = sqlx::Error::Io(std::io::Error::other("database unavailable"));
        assert!(matches!(
            map_huddle_backing_channel_error(buzz_db::DbError::from(error)),
            IngestError::Internal(message) if message.contains("loading Huddle backing channel")
        ));
    }

    #[test]
    fn huddle_backing_ttl_honors_the_ephemeral_override() {
        assert_eq!(expected_huddle_backing_ttl(None), 3600);
        assert_eq!(expected_huddle_backing_ttl(Some(60)), 60);
    }

    #[test]
    fn huddle_lifecycle_requires_a_uuid_backing_channel() {
        let event = EventBuilder::new(
            Kind::Custom(KIND_HUDDLE_STARTED as u16),
            r#"{"ephemeral_channel_id":"not-a-uuid"}"#,
        )
        .sign_with_keys(&nostr::Keys::generate())
        .expect("sign Huddle event");

        assert!(matches!(
            huddle_backing_channel_id(&event),
            Err(IngestError::Rejected(message)) if message.contains("must be a UUID")
        ));
    }

    #[test]
    fn huddle_lifecycle_extracts_the_backing_channel() {
        let channel_id = Uuid::new_v4();
        let event = EventBuilder::new(
            Kind::Custom(KIND_HUDDLE_ENDED as u16),
            serde_json::json!({"ephemeral_channel_id": channel_id}).to_string(),
        )
        .sign_with_keys(&nostr::Keys::generate())
        .expect("sign Huddle event");

        assert_eq!(
            huddle_backing_channel_id(&event).expect("channel id"),
            channel_id
        );
    }

    #[test]
    fn reaction_validation_accepts_wrapped_max_shortcode() {
        let shortcode = "a".repeat(buzz_sdk::MAX_CUSTOM_EMOJI_SHORTCODE_LEN);
        let event = EventBuilder::new(Kind::Custom(KIND_REACTION as u16), format!(":{shortcode}:"))
            .tags([
                nostr::Tag::parse(["emoji", &shortcode, "https://example.com/max.png"])
                    .expect("emoji tag"),
            ])
            .sign_with_keys(&nostr::Keys::generate())
            .expect("sign reaction");

        assert!(validate_reaction_emoji(&event, &event.content).is_ok());
    }

    #[test]
    fn reaction_validation_rejects_mixed_case_max_shortcode() {
        let shortcode = "Ab".repeat(buzz_sdk::MAX_CUSTOM_EMOJI_SHORTCODE_LEN / 2);
        let event = EventBuilder::new(Kind::Custom(KIND_REACTION as u16), format!(":{shortcode}:"))
            .tags([
                nostr::Tag::parse(["emoji", &shortcode, "https://example.com/max.png"])
                    .expect("emoji tag"),
            ])
            .sign_with_keys(&nostr::Keys::generate())
            .expect("sign reaction");

        assert!(matches!(
            validate_reaction_emoji(&event, &event.content),
            Err(IngestError::Rejected(_))
        ));
    }

    #[test]
    fn reaction_validation_rejects_case_mismatched_tag() {
        let shortcode = "a".repeat(buzz_sdk::MAX_CUSTOM_EMOJI_SHORTCODE_LEN);
        let uppercase_shortcode = shortcode.to_uppercase();
        let event = EventBuilder::new(Kind::Custom(KIND_REACTION as u16), format!(":{shortcode}:"))
            .tags([nostr::Tag::parse([
                "emoji",
                &uppercase_shortcode,
                "https://example.com/max.png",
            ])
            .expect("emoji tag")])
            .sign_with_keys(&nostr::Keys::generate())
            .expect("sign reaction");

        assert!(matches!(
            validate_reaction_emoji(&event, &event.content),
            Err(IngestError::Rejected(_))
        ));
    }

    #[test]
    fn emoji_set_validation_enforces_shortcode_boundary() {
        let max_shortcode = "a".repeat(buzz_sdk::MAX_CUSTOM_EMOJI_SHORTCODE_LEN);
        let valid_event = EventBuilder::new(Kind::Custom(KIND_EMOJI_SET as u16), "")
            .tags([
                nostr::Tag::parse(["emoji", &max_shortcode, "https://example.com/max.png"])
                    .expect("emoji tag"),
            ])
            .sign_with_keys(&nostr::Keys::generate())
            .expect("sign valid emoji set");
        assert!(validate_custom_emoji_tags(&valid_event).is_ok());

        let shortcode = "a".repeat(buzz_sdk::MAX_CUSTOM_EMOJI_SHORTCODE_LEN + 1);
        let event = EventBuilder::new(Kind::Custom(KIND_EMOJI_SET as u16), "")
            .tags([
                nostr::Tag::parse(["emoji", &shortcode, "https://example.com/long.png"])
                    .expect("emoji tag"),
            ])
            .sign_with_keys(&nostr::Keys::generate())
            .expect("sign emoji set");

        assert!(matches!(
            validate_custom_emoji_tags(&event),
            Err(IngestError::Rejected(message)) if message.contains("exceeds 64 bytes")
        ));
    }

    fn emoji_entry_event(tags: &[&[&str]], content: &str) -> nostr::Event {
        EventBuilder::new(Kind::Custom(KIND_EMOJI_ENTRY as u16), content)
            .tags(
                tags.iter()
                    .map(|t| nostr::Tag::parse(t.iter().copied()).expect("tag")),
            )
            .sign_with_keys(&nostr::Keys::generate())
            .expect("sign emoji entry")
    }

    #[test]
    fn emoji_entry_validation_table() {
        const URL: &str = "https://example.com/p.gif";
        let ok_tags: &[&[&str]] = &[&["d", "party_parrot"], &["emoji", "party_parrot", URL]];
        assert!(validate_emoji_entry(&emoji_entry_event(ok_tags, "party parrot")).is_ok());
        let dashed_tags: &[&[&str]] =
            &[&["d", "party-parrot-2"], &["emoji", "party-parrot-2", URL]];
        assert!(validate_emoji_entry(&emoji_entry_event(dashed_tags, "party parrot 2")).is_ok());
        let max_shortcode = "a".repeat(buzz_sdk::MAX_CUSTOM_EMOJI_SHORTCODE_LEN);
        let max_tags: &[&[&str]] = &[&["d", &max_shortcode], &["emoji", &max_shortcode, URL]];
        assert!(validate_emoji_entry(&emoji_entry_event(max_tags, &max_shortcode)).is_ok());

        let cases: Vec<(&str, Vec<&[&str]>, &str, &str)> = vec![
            ("no d", vec![&["emoji", "a", URL]], "", "exactly one d tag"),
            (
                "two d",
                vec![&["d", "a"], &["d", "a"], &["emoji", "a", URL]],
                "",
                "exactly one d tag",
            ),
            ("no emoji", vec![&["d", "a"]], "", "exactly one emoji tag"),
            (
                "two emoji",
                vec![&["d", "a"], &["emoji", "a", URL], &["emoji", "b", URL]],
                "",
                "exactly one emoji tag",
            ),
            (
                "h tag",
                vec![&["d", "a"], &["emoji", "a", URL], &["h", "chan"]],
                "",
                "must not carry an h tag",
            ),
            (
                "emoji tag without url",
                vec![&["d", "a"], &["emoji", "a"]],
                "",
                "[emoji, shortcode, url]",
            ),
            (
                "bad shortcode",
                vec![&["d", "bad name"], &["emoji", "bad name", URL]],
                "",
                "may only contain",
            ),
            (
                "d differs from shortcode",
                vec![&["d", "other"], &["emoji", "a", URL]],
                "",
                "must equal the normalized shortcode",
            ),
            (
                "uppercase shortcode",
                vec![&["d", "a"], &["emoji", "A", URL]],
                "",
                "must equal the normalized shortcode",
            ),
            (
                "non-http url",
                vec![&["d", "a"], &["emoji", "a", "ftp://example.com/a.gif"]],
                "",
                "http:// or https://",
            ),
            (
                "arbitrary content",
                vec![&["d", "a"], &["emoji", "a", URL]],
                "x",
                "content must equal",
            ),
            (
                "empty content",
                vec![&["d", "party_parrot"], &["emoji", "party_parrot", URL]],
                "",
                "content must equal",
            ),
            (
                "keyword-stuffed content",
                vec![&["d", "party_parrot"], &["emoji", "party_parrot", URL]],
                "party parrot cat dog",
                "content must equal",
            ),
            (
                "content keeps underscores",
                vec![&["d", "party_parrot"], &["emoji", "party_parrot", URL]],
                "party_parrot",
                "content must equal",
            ),
        ];
        for (name, tags, content, needle) in cases {
            match validate_emoji_entry(&emoji_entry_event(&tags, content)) {
                Err(IngestError::Rejected(msg)) => assert!(
                    msg.starts_with("invalid: ") && msg.contains(needle),
                    "{name}: unexpected rejection {msg:?}"
                ),
                other => panic!("{name}: expected rejection, got {other:?}"),
            }
        }
    }

    #[test]
    fn emoji_entry_is_a_global_users_write_kind() {
        assert!(is_global_only_kind(KIND_EMOJI_ENTRY));
        assert!(!requires_h_channel_scope(KIND_EMOJI_ENTRY));
        let event = emoji_entry_event(&[], "");
        assert_eq!(
            required_scope_for_kind(KIND_EMOJI_ENTRY, &event).ok(),
            Some(Scope::UsersWrite)
        );
    }

    async fn publish_emoji_entry(
        state: &Arc<crate::state::AppState>,
        tenant: &TenantContext,
        keys: &nostr::Keys,
        tags: &[&[&str]],
        content: &str,
        created_at: u64,
    ) -> Result<IngestResult, IngestError> {
        let event = EventBuilder::new(Kind::Custom(KIND_EMOJI_ENTRY as u16), content)
            .tags(
                tags.iter()
                    .map(|t| nostr::Tag::parse(t.iter().copied()).expect("tag")),
            )
            .custom_created_at(nostr::Timestamp::from(created_at))
            .sign_with_keys(keys)
            .expect("sign emoji entry");
        let auth = IngestAuth::Http {
            pubkey: keys.public_key(),
            scopes: vec![Scope::UsersWrite],
            auth_method: HttpAuthMethod::Nip98,
            issuer: None,
        };
        ingest_event(state, tenant, event, auth).await
    }

    async fn publish_built_emoji_entry(
        state: &Arc<crate::state::AppState>,
        tenant: &TenantContext,
        keys: &nostr::Keys,
        shortcode: &str,
        url: &str,
        created_at: u64,
    ) -> Result<IngestResult, IngestError> {
        let event = buzz_sdk::build_emoji_entry(shortcode, url)
            .expect("build emoji entry")
            .custom_created_at(nostr::Timestamp::from(created_at))
            .sign_with_keys(keys)
            .expect("sign emoji entry");
        let auth = IngestAuth::Http {
            pubkey: keys.public_key(),
            scopes: vec![Scope::UsersWrite],
            auth_method: HttpAuthMethod::Nip98,
            issuer: None,
        };
        ingest_event(state, tenant, event, auth).await
    }

    async fn emoji_tenant(
        state: &Arc<crate::state::AppState>,
        keys: &[&nostr::Keys],
    ) -> TenantContext {
        let host = format!("emoji-entry-{}.test", Uuid::new_v4().simple());
        let community = state
            .db
            .ensure_configured_community(buzz_db::Scope::Fleet, &host)
            .await
            .expect("community")
            .id;
        for k in keys {
            state
                .db
                .ensure_user(buzz_db::Scope::Home(community), k.public_key().as_bytes())
                .await
                .expect("ensure user");
        }
        TenantContext::resolved(community, &host)
    }

    /// Production-path regression for kind:30180: invalid entries are refused by
    /// `ingest_event` and never stored; a valid entry is stored; a second publish
    /// under the same `d` leaves one live event (the newer one).
    /// Mutations: drop the `validate_emoji_entry` call, the `KIND_EMOJI_ENTRY`
    /// scope arm, or the replace path → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn emoji_entry_ingest_validates_and_replaces() {
        let state = ingest_state().await;
        let author = nostr::Keys::generate();
        let tenant = emoji_tenant(&state, &[&author]).await;
        let now = chrono::Utc::now().timestamp() as u64;
        const URL: &str = "https://example.com/p.gif";
        let url = URL;
        let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
            .await
            .expect("connect test Postgres");
        let live_count = |d: &'static str| {
            let pool = pool.clone();
            let community = *tenant.community().as_uuid();
            async move {
                sqlx::query_scalar::<_, i64>(
                    "SELECT count(*) FROM events WHERE community_id = $1 AND kind = $2 \
                     AND d_tag = $3 AND deleted_at IS NULL",
                )
                .bind(community)
                .bind(KIND_EMOJI_ENTRY as i32)
                .bind(d)
                .fetch_one(&pool)
                .await
                .expect("count")
            }
        };

        let rejected: Vec<(&str, Vec<&[&str]>)> = vec![
            (
                "bad shortcode",
                vec![&["d", "bad name"], &["emoji", "bad name", URL]],
            ),
            (
                "d != shortcode",
                vec![&["d", "other"], &["emoji", "party_parrot", URL]],
            ),
            (
                "h tag",
                vec![
                    &["d", "party_parrot"],
                    &["emoji", "party_parrot", URL],
                    &["h", "11111111-1111-1111-1111-111111111111"],
                ],
            ),
            (
                "non-http url",
                vec![
                    &["d", "party_parrot"],
                    &["emoji", "party_parrot", "javascript:alert(1)"],
                ],
            ),
        ];
        for (name, tags) in rejected {
            match publish_emoji_entry(&state, &tenant, &author, &tags, "party parrot", now).await {
                Err(IngestError::Rejected(msg)) => {
                    assert!(msg.starts_with("invalid: "), "{name}: {msg}")
                }
                Err(other) => panic!("{name}: expected Rejected, got {other:?}"),
                Ok(_) => panic!("{name}: must be rejected"),
            }
        }
        assert_eq!(
            live_count("party_parrot").await,
            0,
            "rejected entries are not stored"
        );

        let first =
            publish_built_emoji_entry(&state, &tenant, &author, "party_parrot", url, now - 10)
                .await
                .expect("first publish");
        assert!(first.accepted, "{}", first.message);
        assert_eq!(live_count("party_parrot").await, 1);

        let url2 = "https://example.com/p2.gif";
        let second = publish_built_emoji_entry(&state, &tenant, &author, "Party_Parrot", url2, now)
            .await
            .expect("second publish");
        assert!(second.accepted, "{}", second.message);
        assert_eq!(
            live_count("party_parrot").await,
            1,
            "same d keeps one live event"
        );
        let surviving: Vec<u8> = sqlx::query_scalar(
            "SELECT id FROM events WHERE community_id = $1 AND kind = $2 \
             AND d_tag = 'party_parrot' AND deleted_at IS NULL",
        )
        .bind(tenant.community().as_uuid())
        .bind(KIND_EMOJI_ENTRY as i32)
        .fetch_one(&pool)
        .await
        .expect("surviving id");
        assert_eq!(hex::encode(surviving), second.event_id);
    }

    /// Prefix search over kind:30180 content finds "party parrot" for "parr", and
    /// matches words at any position.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn emoji_entry_prefix_search_finds_by_word_prefix() {
        let state = ingest_state().await;
        let author = nostr::Keys::generate();
        let tenant = emoji_tenant(&state, &[&author]).await;
        let now = chrono::Utc::now().timestamp() as u64;
        let url = "https://example.com/p.gif";
        for shortcode in ["party_parrot", "sad-parrot", "bufo_joy", "cloud_nine"] {
            publish_built_emoji_entry(&state, &tenant, &author, shortcode, url, now)
                .await
                .unwrap_or_else(|e| panic!("publish {shortcode}: {e:?}"));
        }
        let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
            .await
            .expect("connect test Postgres");
        let indexed: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM events WHERE community_id = $1 AND kind = $2 \
             AND search_tsv IS NOT NULL",
        )
        .bind(tenant.community().as_uuid())
        .bind(KIND_EMOJI_ENTRY as i32)
        .fetch_one(&pool)
        .await
        .expect("count indexed entries");
        assert_eq!(
            indexed, 4,
            "events.search_tsv does not index kind 30180: this database uses the \
             positive FTS allowlist (migration 0008); run against the desired-state lane"
        );
        let search = |q: &str| {
            let service =
                buzz_search::SearchService::new(buzz_db::SearchStore::from_pool(pool.clone()));
            let query = buzz_search::SearchQuery {
                community: tenant.community(),
                q: q.to_owned(),
                channel_scope: buzz_search::ChannelScope::Any,
                kinds: Some(vec![KIND_EMOJI_ENTRY as i32]),
                authors: None,
                since: None,
                until: None,
                page: 1,
                per_page: 50,
                mode: buzz_search::SearchMode::Prefix,
                sort: buzz_search::SearchSort::Relevance,
                from: None,
                has: Vec::new(),
            };
            async move { service.search(&query).await.expect("search").hits.len() }
        };
        assert_eq!(search("parr").await, 2, "word-prefix finds both parrots");
        assert_eq!(search("party par").await, 1, "earlier words are exact");
        assert_eq!(search("joy").await, 1, "any word position matches");
        assert_eq!(search("zzz").await, 0);
    }

    /// A banned relay admin must be refused with the same wire prefix and
    /// transport status as every other durable-restriction refusal:
    /// `blocked:` and (via `bridge.rs`'s `AuthFailed` arm) HTTP 403 — never
    /// `invalid:`/400, which reads as "your request was malformed" and lets a
    /// client retry-loop against an authorization decision.
    #[test]
    fn relay_admin_ban_maps_to_blocked_auth_failure() {
        let mapped = map_relay_admin_error(super::super::relay_admin::RelayAdminError::Banned(
            crate::handlers::auth::BanSource::Own,
        ));
        assert!(matches!(
            mapped,
            IngestError::Ban {
                refusal: BanRefusal::Banned(crate::handlers::auth::BanSource::Own),
                ..
            }
        ));
        match mapped.into_legacy() {
            IngestError::AuthFailed(msg) => {
                assert_eq!(msg, "blocked: you are banned from this community");
            }
            other => panic!("banned admin must map to AuthFailed (HTTP 403), got {other:?}"),
        }
    }

    /// Validation/authorization failures keep the pre-existing `invalid:`
    /// prefix and 400 status — this is the arm the whole 9030-series relied on
    /// before the ban category existed, so it must not regress.
    #[test]
    fn relay_admin_rejection_keeps_invalid_prefix() {
        let mapped = map_relay_admin_error(super::super::relay_admin::RelayAdminError::Rejected(
            "actor not authorized: must be admin or owner".to_string(),
        ));
        match mapped {
            IngestError::Rejected(msg) => {
                assert_eq!(
                    msg, "invalid: actor not authorized: must be admin or owner",
                    "existing relay-admin rejections must keep their exact wire text"
                );
            }
            other => panic!("validation failure must map to Rejected, got {other:?}"),
        }
    }

    /// A restriction-lookup outage is a server fault, not a client one. It
    /// must fail closed as `error:`/500 so a Postgres blip can neither admit a
    /// banned admin nor be reported to an innocent one as a bad request.
    #[test]
    fn relay_admin_internal_maps_to_error_not_client_fault() {
        let mapped = map_relay_admin_error(super::super::relay_admin::RelayAdminError::Internal(
            "internal error checking restriction state: pool timed out".to_string(),
        ));
        assert!(matches!(
            mapped,
            IngestError::Ban {
                refusal: BanRefusal::Unavailable,
                ..
            }
        ));
        match mapped.into_legacy() {
            IngestError::Internal(msg) => {
                assert!(
                    msg.starts_with("error: "),
                    "internal failures need the `error:` NIP-01 prefix, got {msg:?}"
                );
            }
            other => {
                panic!("restriction DB failure must map to Internal (HTTP 500), got {other:?}")
            }
        }
    }

    /// An active community passes the durable write fence untouched.
    #[test]
    fn serving_fence_active_community_admits_write() {
        assert!(map_serving_fence_state(Ok(true)).is_ok());
    }

    /// A fenced/tombstoned/archived community is an authorization decision:
    /// `restricted:` and (via `bridge.rs`) HTTP 400 — with the exact wire text
    /// the ephemeral WS path uses, so clients see one refusal vocabulary.
    #[test]
    fn serving_fence_inactive_community_maps_to_restricted() {
        match map_serving_fence_state(Ok(false)) {
            Err(IngestError::Rejected(msg)) => {
                assert_eq!(msg, "restricted: community writes are fenced");
            }
            other => panic!("fenced community must map to Rejected, got {other:?}"),
        }
    }

    /// A fence-lookup outage is a server fault and must fail closed as
    /// `error:`/500 — a Postgres blip can neither admit a write past the
    /// fence nor be reported to an innocent client as a bad request.
    #[test]
    fn serving_fence_lookup_outage_fails_closed_as_internal() {
        let outage = buzz_db::DbError::from(sqlx::Error::PoolTimedOut);
        match map_serving_fence_state(Err(outage)) {
            Err(IngestError::Internal(msg)) => {
                assert!(
                    msg.starts_with("error: "),
                    "fence outages need the `error:` NIP-01 prefix, got {msg:?}"
                );
            }
            other => panic!("fence lookup failure must map to Internal, got {other:?}"),
        }
    }

    /// Production-path regression: the exact predicate `ingest_event_inner`
    /// consults must admit writes while a community is active and refuse them
    /// once the community deletion lifecycle fences it.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn ingest_write_fence_follows_community_deletion_lifecycle() {
        use buzz_db::deletion::{
            FrozenInventory, KeyStreamDigest, PrefixManifest, StorageManifest,
            DEFAULT_LEASE_DURATION,
        };

        let url = std::env::var("BUZZ_TEST_DATABASE_URL")
            .or_else(|_| std::env::var("DATABASE_URL"))
            .unwrap_or_else(|_| "postgres://buzz:buzz_dev@localhost:5432/buzz".to_string()); // sadscan:disable np.postgres.1
        let pool = sqlx::PgPool::connect(&url).await.expect("connect test DB");
        let db = buzz_db::Db::from_pool(pool);
        if std::env::var("BUZZ_TEST_SCHEMA_MODE").as_deref() != Ok("desired") {
            db.migrate().await.expect("migrate test DB");
        }
        let store = buzz_deletion::store(&db);

        let host = format!("lane3-fence-{}.example", Uuid::new_v4().simple());
        let community = db
            .ensure_configured_community(buzz_db::Scope::Fleet, &host)
            .await
            .expect("community")
            .id;

        assert!(
            map_serving_fence_state(store.is_serving_active(community).await).is_ok(),
            "active community must admit persistent ingest"
        );

        let submitted = store
            .submit(
                Some(&host),
                "test-operator",
                Some("lane3 ingest fence regression"),
                None,
            )
            .await
            .expect("submit");
        let inventory = FrozenInventory {
            schema: store
                .inventory_schema(community)
                .await
                .expect("schema inventory"),
            storage: StorageManifest {
                version: 4,
                prefixes: buzz_media::tenant_prefixes(*community.as_uuid())
                    .into_iter()
                    .map(|prefix| PrefixManifest {
                        prefix,
                        object_count: 0,
                        total_bytes: 0,
                        keys_digest: KeyStreamDigest::new().finish().0,
                    })
                    .collect(),
            },
        };
        let request = store
            .freeze_inventory(submitted.id, &inventory)
            .await
            .expect("freeze inventory");
        store
            .approve(request.id, "approver", None)
            .await
            .expect("approve");
        let claim = store
            .claim_specific(request.id, "executor", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim")
            .expect("won claim");
        store.begin_quiescing(&claim.lease).await.expect("quiesce");
        store.fence(&claim.lease).await.expect("fence");

        match map_serving_fence_state(store.is_serving_active(community).await) {
            Err(IngestError::Rejected(msg)) => {
                assert_eq!(msg, "restricted: community writes are fenced");
            }
            other => panic!("fenced community must refuse persistent ingest, got {other:?}"),
        }
    }

    #[derive(Debug, Default)]
    struct VecTracer {
        steps: Mutex<Vec<TraceStep>>,
    }

    impl Tracer for VecTracer {
        fn record(&self, step: TraceStep) {
            self.steps.lock().expect("trace lock").push(step);
        }
    }

    #[test]
    fn feedback_success_action_satisfies_ingest_emit_guard() {
        let community = buzz_core::CommunityId::from_uuid(Uuid::new_v4());
        let tenant = TenantContext::resolved(community, "feedback.test");
        let keys = nostr::Keys::generate();
        let event = EventBuilder::new(
            Kind::Custom(KIND_PRODUCT_FEEDBACK as u16),
            "Useful feedback",
        )
        .sign_with_keys(&keys)
        .expect("sign feedback");
        let auth = IngestAuth::Http {
            pubkey: keys.public_key(),
            scopes: vec![Scope::MessagesWrite],
            auth_method: HttpAuthMethod::Nip98,
            issuer: None,
        };
        let tracer = Arc::new(VecTracer::default());
        let abstract_state = state_for_request(&tenant, auth.pubkey());

        {
            let (guard, counting) = EmitGuard::arm(
                tracer.clone(),
                abstract_state.clone(),
                "ingest_event_exited_without_trace",
            );
            emit_product_feedback_success(&counting, &tenant, &event, &auth);
            drop(guard);
        }

        let steps = tracer.steps.lock().expect("trace lock");
        assert_eq!(steps.len(), 1);
        assert!(matches!(
            steps[0].action,
            TraceAction::WriteInsertGlobal { .. }
        ));
    }

    #[test]
    fn nip_ia_requests_are_global_only() {
        // NIP-IA requests drive relay-global archive state; a stray `h` tag
        // must not channel-scope them, or the global audit trail breaks.
        for kind in [KIND_IA_ARCHIVE_REQUEST, KIND_IA_UNARCHIVE_REQUEST] {
            assert!(is_global_only_kind(kind), "kind {kind} must be global-only");
            assert!(
                !requires_h_channel_scope(kind),
                "kind {kind} must not require an h tag"
            );
        }
    }

    #[test]
    fn channel_scoped_content_kinds_require_h_tags() {
        for kind in [
            KIND_STREAM_MESSAGE,
            KIND_STREAM_MESSAGE_DIFF,
            KIND_CANVAS,
            KIND_FORUM_POST,
            KIND_FORUM_VOTE,
            KIND_FORUM_COMMENT,
        ] {
            assert!(
                requires_h_channel_scope(kind),
                "kind {kind} should require h"
            );
        }
    }

    #[test]
    fn nip29_admin_kinds_require_h_tags() {
        for kind in [
            KIND_NIP29_PUT_USER,
            KIND_NIP29_REMOVE_USER,
            KIND_NIP29_EDIT_METADATA,
            KIND_NIP29_DELETE_EVENT,
            KIND_NIP29_DELETE_GROUP,
            KIND_NIP29_LEAVE_REQUEST,
        ] {
            assert!(
                requires_h_channel_scope(kind),
                "kind {kind} should require h"
            );
        }
    }

    #[test]
    fn create_group_does_not_require_h_tag() {
        // kind:9007 names its new channel in h, but the create path checks that
        // itself (it refuses a create without one), not requires_h_channel_scope
        assert!(!requires_h_channel_scope(KIND_NIP29_CREATE_GROUP));
    }

    #[test]
    fn join_request_does_not_require_h_tag_via_requires_h() {
        // kind:9021 uses h-tag for channel reference but doesn't go through
        // requires_h_channel_scope — it's handled separately in the pipeline
        // because it needs special "open-only" validation
        assert!(!requires_h_channel_scope(KIND_NIP29_JOIN_REQUEST));
    }

    #[test]
    fn reactions_do_not_require_h_tag() {
        assert!(!requires_h_channel_scope(KIND_REACTION));
    }

    #[test]
    fn long_form_is_in_scope_allowlist() {
        let dummy = make_dummy_event();
        assert!(
            required_scope_for_kind(KIND_LONG_FORM, &dummy).is_ok(),
            "KIND_LONG_FORM (30023) should be accepted"
        );
    }

    #[test]
    fn long_form_requires_messages_write_scope() {
        let dummy = make_dummy_event();
        assert_eq!(
            required_scope_for_kind(KIND_LONG_FORM, &dummy).unwrap(),
            Scope::MessagesWrite,
        );
    }

    #[test]
    fn long_form_does_not_require_h_tag() {
        // kind:30023 is global (author-owned, not channel-scoped)
        assert!(!requires_h_channel_scope(KIND_LONG_FORM));
    }

    #[test]
    fn long_form_is_global_only() {
        // kind:30023 is always global — ingest nulls channel_id even if an h-tag is present
        assert!(is_global_only_kind(KIND_LONG_FORM));
    }

    #[test]
    fn user_status_requires_users_write_scope() {
        let dummy = make_dummy_event();
        assert_eq!(
            required_scope_for_kind(KIND_USER_STATUS, &dummy).unwrap(),
            Scope::UsersWrite,
        );
    }

    #[test]
    fn user_status_is_global_only() {
        assert!(is_global_only_kind(KIND_USER_STATUS));
    }

    #[test]
    fn user_status_does_not_require_h_tag() {
        assert!(!requires_h_channel_scope(KIND_USER_STATUS));
    }

    #[test]
    fn private_sidecars_and_moderation_commands_require_messages_write_scope() {
        let dummy = make_dummy_event();
        for kind in [
            KIND_REPORT,
            KIND_PRODUCT_FEEDBACK,
            KIND_MODERATION_BAN,
            KIND_MODERATION_UNBAN,
            KIND_MODERATION_TIMEOUT,
            KIND_MODERATION_UNTIMEOUT,
            KIND_MODERATION_RESOLVE_REPORT,
        ] {
            assert_eq!(
                required_scope_for_kind(kind, &dummy).unwrap(),
                Scope::MessagesWrite,
                "kind {kind} should require MessagesWrite scope"
            );
        }
    }

    #[test]
    fn moderation_commands_are_global_only() {
        for kind in [
            KIND_MODERATION_BAN,
            KIND_MODERATION_UNBAN,
            KIND_MODERATION_TIMEOUT,
            KIND_MODERATION_UNTIMEOUT,
            KIND_MODERATION_RESOLVE_REPORT,
        ] {
            assert!(is_global_only_kind(kind), "kind {kind} must be global-only");
            assert!(
                !requires_h_channel_scope(kind),
                "kind {kind} must not require an h tag"
            );
        }
    }

    #[test]
    fn moderation_command_rejection_from_ingest_preserves_prefix() {
        let rejection = "restricted: moderator access required".to_string();
        let map_rejection = IngestError::Rejected;
        let result: Result<(), String> = Err(rejection.clone());

        match result.map_err(map_rejection).unwrap_err() {
            IngestError::Rejected(message) => assert_eq!(message, rejection),
            _ => panic!("expected rejected ingest error"),
        }
    }

    #[test]
    fn push_infrastructure_failures_are_internal_not_protocol_invalid() {
        match map_push_accept_error(crate::handlers::push_lease::AcceptError::Internal(
            "gateway unavailable".to_string(),
        )) {
            IngestError::Internal(message) => {
                assert_eq!(message, "gateway unavailable");
                assert!(!message.starts_with("invalid:"));
            }
            _ => panic!("infrastructure failure became a protocol rejection"),
        }
        match map_push_accept_error(crate::handlers::push_lease::AcceptError::Validation(
            "unknown executor key".to_string(),
        )) {
            IngestError::Rejected(message) => {
                assert_eq!(message, "invalid: unknown executor key")
            }
            _ => panic!("validation failure did not become a protocol rejection"),
        }
    }

    #[test]
    fn global_only_and_channel_scoped_are_disjoint() {
        // A kind cannot be both global-only and channel-scoped
        for kind in 0..=65535u32 {
            assert!(
                !(is_global_only_kind(kind) && requires_h_channel_scope(kind)),
                "kind {kind} is both global-only and channel-scoped"
            );
        }
    }

    #[test]
    fn private_managed_agent_kind_is_owner_scoped_global_user_data() {
        let event = make_dummy_event();
        assert_eq!(
            required_scope_for_kind(KIND_PRIVATE_MANAGED_AGENT, &event),
            Ok(Scope::UsersWrite)
        );
        assert!(is_global_only_kind(KIND_PRIVATE_MANAGED_AGENT));
        assert!(!requires_h_channel_scope(KIND_PRIVATE_MANAGED_AGENT));
    }

    #[test]
    fn every_admitted_kind_is_registered_and_classified_for_deletion() {
        use buzz_db::user_deletion::event_kinds;
        let dummy = make_dummy_event();
        let admitted =
            |kind: i32| required_scope_for_kind(u32::try_from(kind).unwrap(), &dummy).is_ok();
        for kind in 0..=u32::from(u16::MAX) {
            if required_scope_for_kind(kind, &dummy).is_ok() {
                assert!(
                    buzz_core::kind::ALL_KINDS.contains(&kind),
                    "admitted kind {kind} is missing from buzz_core::kind::ALL_KINDS"
                );
            }
        }
        // User deletion's classification must match what users can actually publish.
        for &kind in event_kinds::NOT_DELETED
            .iter()
            .chain(event_kinds::STORED_ELSEWHERE)
        {
            assert!(
                admitted(kind),
                "kind {kind} is listed as user-published but is rejected"
            );
        }
        for &kind in event_kinds::MANAGEMENT_ONLY {
            assert!(
                !admitted(kind),
                "management command {kind} must not be publishable through ingest"
            );
        }
        for &kind in event_kinds::RELAY_SIGNED {
            assert!(
                !admitted(kind),
                "kind {kind} is listed as relay-signed but users can publish it"
            );
        }
    }

    #[test]
    fn ephemeral_kinds_not_in_scope_allowlist() {
        assert!(required_scope_for_kind(KIND_PRESENCE_UPDATE, &make_dummy_event()).is_err());
    }

    #[test]
    fn per_kind_scope_allowlist_covers_all_migrated_kinds() {
        let dummy = make_dummy_event();
        let migrated = [
            KIND_PROFILE,
            KIND_DELETION,
            KIND_REACTION,
            KIND_REPORT,
            KIND_PRODUCT_FEEDBACK,
            KIND_MODERATION_BAN,
            KIND_MODERATION_UNBAN,
            KIND_MODERATION_TIMEOUT,
            KIND_MODERATION_UNTIMEOUT,
            KIND_MODERATION_RESOLVE_REPORT,
            KIND_STREAM_MESSAGE,
            KIND_NIP29_PUT_USER,
            KIND_NIP29_REMOVE_USER,
            KIND_NIP29_EDIT_METADATA,
            KIND_NIP29_DELETE_EVENT,
            KIND_NIP29_CREATE_GROUP,
            KIND_NIP29_DELETE_GROUP,
            KIND_NIP29_JOIN_REQUEST,
            KIND_NIP29_LEAVE_REQUEST,
            KIND_STREAM_MESSAGE_EDIT,
            KIND_STREAM_MESSAGE_DIFF,
            KIND_CANVAS,
            KIND_FORUM_POST,
            KIND_FORUM_VOTE,
            KIND_FORUM_COMMENT,
            KIND_LONG_FORM,
            KIND_USER_STATUS,
            // NIP-51 lists + sets, NIP-65 relay list
            KIND_MUTE_LIST,
            KIND_PIN_LIST,
            KIND_NIP65_RELAY_LIST_METADATA,
            KIND_BOOKMARK_LIST,
            KIND_FOLLOW_SET,
            KIND_BOOKMARK_SET,
            KIND_EMOJI_SET,
            KIND_EMOJI_LIST,
            KIND_EMOJI_ENTRY,
            KIND_AGENT_ENGRAM,
            KIND_AGENT_PROFILE,
            KIND_PERSONA,
            KIND_TEAM,
            KIND_MANAGED_AGENT,
            KIND_AGENT_TURN_METRIC,
        ];
        for kind in migrated {
            assert!(
                required_scope_for_kind(kind, &dummy).is_ok(),
                "kind {kind} should be in the allowlist"
            );
        }
    }

    #[test]
    fn nip51_and_nip65_lists_require_users_write() {
        let dummy = make_dummy_event();
        for kind in [
            KIND_MUTE_LIST,
            KIND_PIN_LIST,
            KIND_NIP65_RELAY_LIST_METADATA,
            KIND_BOOKMARK_LIST,
            KIND_FOLLOW_SET,
            KIND_BOOKMARK_SET,
        ] {
            assert_eq!(
                required_scope_for_kind(kind, &dummy).ok(),
                Some(Scope::UsersWrite),
                "kind {kind} should require UsersWrite scope"
            );
        }
    }

    #[test]
    fn agent_turn_metric_is_global_only_and_in_scope_allowlist() {
        let dummy = make_dummy_event();
        assert!(
            is_global_only_kind(KIND_AGENT_TURN_METRIC),
            "kind:44200 must be global-only (no h tag)"
        );
        assert!(
            !requires_h_channel_scope(KIND_AGENT_TURN_METRIC),
            "kind:44200 must not require an h-tag"
        );
        assert_eq!(
            required_scope_for_kind(KIND_AGENT_TURN_METRIC, &dummy).unwrap(),
            Scope::MessagesWrite,
            "kind:44200 requires MessagesWrite scope"
        );
    }

    #[test]
    fn nip51_and_nip65_lists_are_global_only() {
        for kind in [
            KIND_MUTE_LIST,
            KIND_PIN_LIST,
            KIND_NIP65_RELAY_LIST_METADATA,
            KIND_BOOKMARK_LIST,
            KIND_FOLLOW_SET,
            KIND_BOOKMARK_SET,
        ] {
            assert!(
                is_global_only_kind(kind),
                "kind {kind} should be global-only (never channel-scoped)"
            );
            assert!(
                !requires_h_channel_scope(kind),
                "kind {kind} must not require an h-tag channel scope"
            );
        }
    }

    #[test]
    fn persona_is_in_scope_allowlist() {
        let dummy = make_dummy_event();
        assert_eq!(
            required_scope_for_kind(KIND_PERSONA, &dummy).unwrap(),
            Scope::UsersWrite,
        );
    }

    #[test]
    fn persona_is_global_only() {
        assert!(is_global_only_kind(KIND_PERSONA));
        assert!(!requires_h_channel_scope(KIND_PERSONA));
    }

    #[test]
    fn team_and_managed_agent_are_in_scope_allowlist() {
        let dummy = make_dummy_event();
        for kind in [KIND_TEAM, KIND_MANAGED_AGENT] {
            assert_eq!(
                required_scope_for_kind(kind, &dummy).unwrap(),
                Scope::UsersWrite,
                "kind {kind} should require UsersWrite scope"
            );
        }
    }

    #[test]
    fn team_and_managed_agent_are_global_only() {
        for kind in [KIND_TEAM, KIND_MANAGED_AGENT] {
            assert!(
                is_global_only_kind(kind),
                "kind {kind} should be global-only (never channel-scoped)"
            );
            assert!(
                !requires_h_channel_scope(kind),
                "kind {kind} must not require an h-tag channel scope"
            );
        }
    }

    #[test]
    fn unknown_kind_rejected() {
        let dummy = make_dummy_event();
        assert!(required_scope_for_kind(99999, &dummy).is_err());
    }

    #[test]
    fn gift_wrap_is_in_scope_allowlist() {
        // KIND_GIFT_WRAP is still in the per-kind scope allowlist.
        // The HTTP block is transport-level (is_http gate), not scope-level.
        let dummy = make_dummy_event();
        assert!(
            required_scope_for_kind(KIND_GIFT_WRAP, &dummy).is_ok(),
            "KIND_GIFT_WRAP should be in the scope allowlist"
        );
    }

    #[test]
    fn accounting_uses_authenticated_principal_pubkey() {
        let principal = nostr::Keys::generate();
        let envelope_signer = nostr::Keys::generate();
        let auth = IngestAuth::Nip42 {
            pubkey: principal.public_key(),
            scopes: vec![],
            channel_ids: None,
            conn_id: Uuid::new_v4(),
            issuer: None,
        };

        assert_ne!(principal.public_key(), envelope_signer.public_key());
        assert_eq!(
            auth.principal_pubkey_bytes(),
            principal.public_key().to_bytes().to_vec()
        );
    }

    #[test]
    fn ingest_auth_is_http_returns_true_for_http_variant() {
        use crate::handlers::ingest::{HttpAuthMethod, IngestAuth};
        let keys = nostr::Keys::generate();
        let http_auth = IngestAuth::Http {
            pubkey: keys.public_key(),
            scopes: vec![],
            auth_method: HttpAuthMethod::Nip98,
            issuer: None,
        };
        assert!(
            http_auth.is_http(),
            "Http variant should return true for is_http()"
        );
    }

    #[test]
    fn ingest_auth_is_http_returns_false_for_nip42_variant() {
        use crate::handlers::ingest::IngestAuth;
        let keys = nostr::Keys::generate();
        let ws_auth = IngestAuth::Nip42 {
            pubkey: keys.public_key(),
            scopes: vec![],
            channel_ids: None,
            conn_id: uuid::Uuid::new_v4(),
            issuer: None,
        };
        assert!(
            !ws_auth.is_http(),
            "Nip42 variant should return false for is_http()"
        );
    }

    #[test]
    fn presence_update_not_in_scope_allowlist() {
        // KIND_PRESENCE_UPDATE is ephemeral — not in the allowlist regardless of transport.
        let dummy = make_dummy_event();
        assert!(
            required_scope_for_kind(KIND_PRESENCE_UPDATE, &dummy).is_err(),
            "KIND_PRESENCE_UPDATE should not be in the scope allowlist"
        );
    }

    #[test]
    fn diff_validation_rejects_missing_repo() {
        let event = make_event_with_tags(
            KIND_STREAM_MESSAGE_DIFF,
            "diff content",
            &[&["commit", "abc1234"]],
        );
        assert!(validate_diff_event(&event).is_err());
    }

    #[test]
    fn diff_validation_rejects_missing_commit() {
        let event = make_event_with_tags(
            KIND_STREAM_MESSAGE_DIFF,
            "diff content",
            &[&["repo", "https://github.com/example/repo"]],
        );
        assert!(validate_diff_event(&event).is_err());
    }

    #[test]
    fn diff_validation_accepts_valid() {
        let event = make_event_with_tags(
            KIND_STREAM_MESSAGE_DIFF,
            "diff content",
            &[
                &["repo", "https://github.com/example/repo"],
                &["commit", "abc1234"],
            ],
        );
        assert!(validate_diff_event(&event).is_ok());
    }

    #[test]
    fn diff_validation_rejects_oversized_content() {
        let big = "x".repeat(61_441);
        let event = make_event_with_tags(
            KIND_STREAM_MESSAGE_DIFF,
            &big,
            &[
                &["repo", "https://github.com/example/repo"],
                &["commit", "abc1234"],
            ],
        );
        assert!(validate_diff_event(&event).is_err());
    }

    #[test]
    fn link_preview_suppression_accepts_blanket_marker() {
        let event = make_event_with_tags(
            KIND_STREAM_MESSAGE,
            "https://example.com",
            &[&["link-preview", "none"]],
        );

        assert!(validate_link_preview_tags(&event, "https://media.example.com").is_ok());
    }

    #[test]
    fn link_preview_suppression_rejects_duplicate_marker() {
        let event = make_event_with_tags(
            KIND_STREAM_MESSAGE,
            "https://example.com",
            &[&["link-preview", "none"], &["link-preview", "none"]],
        );

        assert_eq!(
            validate_link_preview_tags(&event, "https://media.example.com"),
            Err("link-preview suppression cannot include snapshots".into())
        );
    }

    #[test]
    fn link_preview_suppression_rejects_mixed_snapshot_tags_in_either_order() {
        let snapshot = [
            "link-preview",
            "snapshot",
            "1",
            "https://example.com",
            "Example",
            "Example",
            "Description",
            "",
            "",
            "",
            "",
        ];
        for tags in [
            vec![&["link-preview", "none"][..], &snapshot[..]],
            vec![&snapshot[..], &["link-preview", "none"][..]],
        ] {
            let event = make_event_with_tags(KIND_STREAM_MESSAGE, "https://example.com", &tags);
            assert!(validate_link_preview_tags(&event, "https://media.example.com").is_err());
        }
    }

    fn make_link_preview_event(title: &str, site: &str, description: &str) -> Event {
        make_event_with_tags(
            KIND_STREAM_MESSAGE,
            "https://example.com",
            &[&[
                "link-preview",
                "snapshot",
                "1",
                "https://example.com",
                title,
                site,
                description,
                "",
                "",
                "",
                "",
            ]],
        )
    }

    #[test]
    fn link_preview_snapshot_accepts_description_newlines() {
        let event = make_link_preview_event(
            "Example title",
            "Example site",
            "First paragraph\n\nSecond paragraph",
        );

        assert!(validate_link_preview_tags(&event, "https://media.example.com").is_ok());
    }

    #[test]
    fn link_preview_snapshot_rejects_title_and_site_newlines() {
        for (title, site) in [
            ("Example\ntitle", "Example site"),
            ("Example title", "Example\nsite"),
        ] {
            let event = make_link_preview_event(title, site, "Description");
            assert!(validate_link_preview_tags(&event, "https://media.example.com").is_err());
        }
    }

    #[test]
    fn link_preview_snapshot_rejects_non_newline_controls_in_all_text_fields() {
        for (title, site, description) in [
            ("Example\ttitle", "Example site", "Description"),
            ("Example title", "Example\rsite", "Description"),
            ("Example title", "Example site", "Unsafe\tdescription"),
        ] {
            let event = make_link_preview_event(title, site, description);
            assert!(validate_link_preview_tags(&event, "https://media.example.com").is_err());
        }
    }

    fn make_dummy_event() -> Event {
        let keys = nostr::Keys::generate();
        nostr::EventBuilder::new(nostr::Kind::Custom(9), "")
            .tags([])
            .sign_with_keys(&keys)
            .unwrap()
    }

    fn make_event_with_tags(kind: u32, content: &str, tags: &[&[&str]]) -> Event {
        let keys = nostr::Keys::generate();
        let nostr_tags: Vec<nostr::Tag> = tags
            .iter()
            .map(|t| nostr::Tag::parse(t.iter().copied()).unwrap())
            .collect();
        nostr::EventBuilder::new(nostr::Kind::Custom(kind as u16), content)
            .tags(nostr_tags)
            .sign_with_keys(&keys)
            .unwrap()
    }

    #[test]
    fn count_e_tags_includes_malformed() {
        // A deletion event with one valid e-tag and one malformed e-tag
        // should count as 2 e-tags (and be rejected by the "exactly 1" check).
        let event = make_event_with_tags(
            5, // kind:5 deletion
            "",
            &[&["e", "a".repeat(64).as_str()], &["e", "not-valid-hex"]],
        );
        assert_eq!(count_e_tags(&event), 2);
    }

    #[test]
    fn count_e_tags_single_valid() {
        let event = make_event_with_tags(5, "", &[&["e", "a".repeat(64).as_str()]]);
        assert_eq!(count_e_tags(&event), 1);
    }

    #[test]
    fn edit_admission_requires_exactly_one_valid_target() {
        let target = "ab".repeat(32);
        let other = "cd".repeat(32);
        let short = "a".repeat(63);
        let long = "a".repeat(65);
        let non_hex = "g".repeat(64);
        let cases: &[&[&[&str]]] = &[
            &[],
            &[&["h", "channel"]],
            &[&["e"]],
            &[&["e", ""]],
            &[&["e", &short]],
            &[&["e", &long]],
            &[&["e", &non_hex]],
            &[&["e", &target], &["e", &other]],
            &[&["e", &target], &["e", &target]],
            &[&["e", "invalid"], &["e", &target]],
            &[&["e", &target], &["e", "invalid"]],
        ];
        for tags in cases {
            let event = make_event_with_tags(KIND_STREAM_MESSAGE_EDIT, "edit", tags);
            assert_eq!(
                single_edit_target(&event),
                Err(EDIT_TARGET_DENIED.into()),
                "{tags:?}"
            );
        }
        for value in [&target, &target.to_ascii_uppercase()] {
            let event = make_event_with_tags(
                KIND_STREAM_MESSAGE_EDIT,
                "edit",
                &[&["h", "channel"], &["e", value, "", "reply"]],
            );
            assert_eq!(single_edit_target(&event), Ok(vec![0xab; 32]));
        }
    }

    fn make_engram(tags: &[&[&str]], content: &str) -> Event {
        make_event_with_tags(KIND_AGENT_ENGRAM, content, tags)
    }

    /// Minimal syntactically-plausible NIP-44 v2 payload (99 zero-filled bytes
    /// with the 0x02 version prefix). Real ciphertexts are larger and have real
    /// MACs; the relay only checks shape, not authenticity.
    fn fake_nip44_v2() -> String {
        // base64(b"\x02" + b"\x00" * 98) — 132 chars, decoded length 99,
        // first byte 0x02.
        let mut s = String::from("Ag");
        s.push_str(&"A".repeat(130));
        s
    }

    #[test]
    fn engram_envelope_accepts_canonical() {
        let d = "a".repeat(64);
        let p = "b".repeat(64);
        let ev = make_engram(&[&["d", &d], &["p", &p]], &fake_nip44_v2());
        assert!(validate_engram_envelope(&ev).is_ok());
    }

    #[test]
    fn engram_envelope_rejects_missing_p() {
        let d = "a".repeat(64);
        let ev = make_engram(&[&["d", &d]], &fake_nip44_v2());
        let err = validate_engram_envelope(&ev).unwrap_err();
        assert!(err.contains("`p` tag"), "got: {err}");
    }

    #[test]
    fn engram_envelope_rejects_duplicate_p() {
        let d = "a".repeat(64);
        let p = "b".repeat(64);
        let ev = make_engram(&[&["d", &d], &["p", &p], &["p", &p]], &fake_nip44_v2());
        let err = validate_engram_envelope(&ev).unwrap_err();
        assert!(err.contains("`p` tag"), "got: {err}");
    }

    #[test]
    fn engram_envelope_rejects_short_d() {
        let p = "b".repeat(64);
        let ev = make_engram(&[&["d", "abcd"], &["p", &p]], &fake_nip44_v2());
        let err = validate_engram_envelope(&ev).unwrap_err();
        assert!(err.contains("`d` tag"), "got: {err}");
    }

    #[test]
    fn engram_envelope_rejects_uppercase_d() {
        let p = "b".repeat(64);
        // 64 chars but uppercase — spec mandates lowercase hex.
        let d = "A".repeat(64);
        let ev = make_engram(&[&["d", &d], &["p", &p]], &fake_nip44_v2());
        let err = validate_engram_envelope(&ev).unwrap_err();
        assert!(err.contains("`d` tag"), "got: {err}");
    }

    /// Regression: uppercase `p` tag must be rejected at ingest. Readers query
    /// `#p` lowercase; an uppercase-tagged event that wins NIP-33 replacement
    /// becomes invisible to readers, silently bricking the slug.
    #[test]
    fn engram_envelope_rejects_uppercase_p() {
        let d = "a".repeat(64);
        let p = "B".repeat(64);
        let ev = make_engram(&[&["d", &d], &["p", &p]], &fake_nip44_v2());
        let err = validate_engram_envelope(&ev).unwrap_err();
        assert!(err.contains("`p` tag"), "got: {err}");
    }

    #[test]
    fn engram_envelope_rejects_short_p() {
        let d = "a".repeat(64);
        let ev = make_engram(&[&["d", &d], &["p", "abcd"]], &fake_nip44_v2());
        let err = validate_engram_envelope(&ev).unwrap_err();
        assert!(err.contains("`p` tag"), "got: {err}");
    }

    #[test]
    fn engram_envelope_rejects_empty_content() {
        let d = "a".repeat(64);
        let p = "b".repeat(64);
        let ev = make_engram(&[&["d", &d], &["p", &p]], "");
        let err = validate_engram_envelope(&ev).unwrap_err();
        assert!(err.contains("content"), "got: {err}");
    }

    /// Regression: non-base64 content must be rejected. Otherwise a signed
    /// event with `content="x"` wins NIP-33 replacement against a valid head,
    /// and the new head is then skipped by `validate_and_decrypt` — making the
    /// slug appear absent to readers.
    #[test]
    fn engram_envelope_rejects_non_base64_content() {
        let d = "a".repeat(64);
        let p = "b".repeat(64);
        let ev = make_engram(&[&["d", &d], &["p", &p]], "x");
        let err = validate_engram_envelope(&ev).unwrap_err();
        assert!(
            err.contains("base64") || err.contains("too short"),
            "got: {err}"
        );
    }

    #[test]
    fn engram_envelope_rejects_wrong_nip44_version() {
        // 99 bytes of valid base64 alphabet, but first byte decodes to 0x00,
        // not the NIP-44 v2 prefix 0x02. Length OK (132 chars / 99 decoded).
        let d = "a".repeat(64);
        let p = "b".repeat(64);
        let bad = "A".repeat(132);
        let ev = make_engram(&[&["d", &d], &["p", &p]], &bad);
        let err = validate_engram_envelope(&ev).unwrap_err();
        assert!(
            err.contains("NIP-44 v2") || err.contains("0x02"),
            "got: {err}"
        );
    }

    #[test]
    fn engram_envelope_rejects_short_content() {
        // Base64 of "Ag==" decodes to 1 byte — version prefix correct but
        // way under the 99-byte floor.
        let d = "a".repeat(64);
        let p = "b".repeat(64);
        let ev = make_engram(&[&["d", &d], &["p", &p]], "Ag==");
        let err = validate_engram_envelope(&ev).unwrap_err();
        assert!(err.contains("too short"), "got: {err}");
    }

    #[test]
    fn engram_envelope_rejects_bad_base64_alphabet() {
        let d = "a".repeat(64);
        let p = "b".repeat(64);
        // Contains '!' which is not in the standard base64 alphabet. Length is
        // a multiple of 4 to defeat the length check.
        let bad = format!("Ag!!{}", "A".repeat(128));
        let ev = make_engram(&[&["d", &d], &["p", &p]], &bad);
        let err = validate_engram_envelope(&ev).unwrap_err();
        assert!(err.contains("base64"), "got: {err}");
    }

    #[test]
    fn not_before_accepts_zero() {
        assert_eq!(validate_not_before("0"), Ok(0));
    }

    #[test]
    fn not_before_accepts_typical_timestamp() {
        assert_eq!(validate_not_before("1717000000"), Ok(1_717_000_000));
    }

    #[test]
    fn not_before_accepts_max_safe_integer() {
        assert_eq!(
            validate_not_before("9007199254740991"),
            Ok(9_007_199_254_740_991)
        );
    }

    #[test]
    fn not_before_rejects_above_max_safe_integer() {
        assert_eq!(
            validate_not_before("9007199254740992"),
            Err("malformed not_before")
        );
    }

    #[test]
    fn not_before_rejects_leading_zero() {
        assert_eq!(validate_not_before("007"), Err("malformed not_before"));
    }

    #[test]
    fn not_before_rejects_empty() {
        assert_eq!(validate_not_before(""), Err("malformed not_before"));
    }

    #[test]
    fn not_before_rejects_non_digits() {
        // Sign, whitespace, decimal point, and non-decimal forms are all
        // rejected — only ASCII decimal digits are valid.
        for value in ["-1", "+1", " 1", "1 ", "1.0", "1e3", "0x10", "abc"] {
            assert_eq!(
                validate_not_before(value),
                Err("malformed not_before"),
                "value {value:?} should be malformed"
            );
        }
    }

    #[test]
    fn not_before_rejects_u64_overflow() {
        // Exceeds u64::MAX — `from_str` errors rather than wrapping, so the
        // value is malformed (not a lossy round-trip).
        assert_eq!(
            validate_not_before("99999999999999999999999999"),
            Err("malformed not_before")
        );
    }

    fn make_reminder(tags: &[&[&str]]) -> Event {
        make_event_with_tags(KIND_EVENT_REMINDER, "ciphertext", tags)
    }

    #[test]
    fn reminder_accepts_single_valid_not_before() {
        let ev = make_reminder(&[&["d", "abc"], &["not_before", "1717000000"]]);
        assert!(
            validate_event_reminder(&ev, crate::process_env::max_not_before_delta(None)).is_ok()
        );
    }

    #[test]
    fn reminder_accepts_expiration_after_not_before() {
        let ev = make_reminder(&[
            &["d", "abc"],
            &["not_before", "1717000000"],
            &["expiration", "1717000001"],
        ]);
        assert!(
            validate_event_reminder(&ev, crate::process_env::max_not_before_delta(None)).is_ok()
        );
    }

    #[test]
    fn reminder_accepts_missing_not_before() {
        // Terminal states (done/cancelled) and bookmarks omit not_before
        let ev = make_reminder(&[&["d", "abc"]]);
        assert!(
            validate_event_reminder(&ev, crate::process_env::max_not_before_delta(None)).is_ok()
        );
    }

    #[test]
    fn reminder_rejects_not_before_too_far_in_future() {
        // `not_before` beyond the max horizon (default 1 year) is rejected.
        let far_future = (chrono::Utc::now().timestamp() as u64) + 63_072_000; // ~2 years
        let ev = make_reminder(&[&["d", "abc"], &["not_before", &far_future.to_string()]]);
        assert_eq!(
            validate_event_reminder(&ev, crate::process_env::max_not_before_delta(None)),
            Err("not_before too far in future")
        );
    }

    #[test]
    fn reminder_rejects_duplicate_not_before() {
        let ev = make_reminder(&[
            &["d", "abc"],
            &["not_before", "1717000000"],
            &["not_before", "1717000005"],
        ]);
        assert_eq!(
            validate_event_reminder(&ev, crate::process_env::max_not_before_delta(None)),
            Err("malformed not_before")
        );
    }

    #[test]
    fn reminder_rejects_malformed_not_before() {
        let ev = make_reminder(&[&["d", "abc"], &["not_before", "007"]]);
        assert_eq!(
            validate_event_reminder(&ev, crate::process_env::max_not_before_delta(None)),
            Err("malformed not_before")
        );
    }

    #[test]
    fn reminder_rejects_expiration_equal_to_not_before() {
        let ev = make_reminder(&[
            &["d", "abc"],
            &["not_before", "1717000000"],
            &["expiration", "1717000000"],
        ]);
        assert_eq!(
            validate_event_reminder(&ev, crate::process_env::max_not_before_delta(None)),
            Err("expiration before not_before")
        );
    }

    #[test]
    fn reminder_rejects_expiration_before_not_before() {
        let ev = make_reminder(&[
            &["d", "abc"],
            &["not_before", "1717000000"],
            &["expiration", "1716000000"],
        ]);
        assert_eq!(
            validate_event_reminder(&ev, crate::process_env::max_not_before_delta(None)),
            Err("expiration before not_before")
        );
    }

    #[test]
    fn reminder_ignores_malformed_expiration() {
        // A malformed `expiration` is NIP-40's concern, not this validator's:
        // the ordering check runs only when `expiration` parses, so a valid
        // `not_before` with an unparseable expiration is accepted here.
        let ev = make_reminder(&[
            &["d", "abc"],
            &["not_before", "1717000000"],
            &["expiration", "notanumber"],
        ]);
        assert!(
            validate_event_reminder(&ev, crate::process_env::max_not_before_delta(None)).is_ok()
        );
    }

    #[test]
    fn event_reminder_is_global_only_and_param_replaceable() {
        assert!(is_global_only_kind(KIND_EVENT_REMINDER));
        assert!(!requires_h_channel_scope(KIND_EVENT_REMINDER));
        assert!(is_parameterized_replaceable(KIND_EVENT_REMINDER));
    }

    #[test]
    fn reminder_accepts_expiration_without_not_before() {
        // A terminal/bookmark with expiration but no not_before is valid —
        // no ordering check applies when not_before is absent.
        let ev = make_reminder(&[&["d", "abc"], &["expiration", "1777542730"]]);
        assert!(
            validate_event_reminder(&ev, crate::process_env::max_not_before_delta(None)).is_ok()
        );
    }

    #[test]
    fn reminder_rejects_missing_d_tag() {
        let ev = make_event_with_tags(
            KIND_EVENT_REMINDER,
            "ciphertext",
            &[&["not_before", "1717000000"]],
        );
        assert_eq!(
            validate_event_reminder(&ev, crate::process_env::max_not_before_delta(None)),
            Err("missing d tag")
        );
    }

    #[test]
    fn reminder_rejects_empty_d_tag() {
        let ev = make_event_with_tags(
            KIND_EVENT_REMINDER,
            "ciphertext",
            &[&["d", ""], &["not_before", "1717000000"]],
        );
        assert_eq!(
            validate_event_reminder(&ev, crate::process_env::max_not_before_delta(None)),
            Err("empty d tag")
        );
    }

    #[test]
    fn reminder_rejects_duplicate_d_tag() {
        let ev = make_event_with_tags(
            KIND_EVENT_REMINDER,
            "ciphertext",
            &[&["d", "abc"], &["d", "def"], &["not_before", "1717000000"]],
        );
        assert_eq!(
            validate_event_reminder(&ev, crate::process_env::max_not_before_delta(None)),
            Err("duplicate d tag")
        );
    }

    fn make_persona(tags: &[&[&str]]) -> Event {
        make_event_with_tags(
            KIND_PERSONA,
            r#"{"display_name":"x","system_prompt":"y"}"#,
            tags,
        )
    }

    #[test]
    fn persona_envelope_accepts_valid_slug() {
        let ev = make_persona(&[&["d", "my-persona-1"]]);
        assert!(validate_persona_envelope(&ev).is_ok());
    }

    #[test]
    fn persona_envelope_accepts_promptless_content() {
        // Unified agent model: system_prompt is optional — a definition can be
        // pure configuration. The relay validates only the envelope, so a
        // prompt-less body must ingest identically to a full one.
        let ev = make_event_with_tags(
            KIND_PERSONA,
            r#"{"display_name":"config-only"}"#,
            &[&["d", "config-only"]],
        );
        assert!(validate_persona_envelope(&ev).is_ok());
    }

    #[test]
    fn persona_envelope_accepts_behavioral_fields() {
        // Unknown legacy fields in persona content remain relay-opaque;
        // unknown-field tolerance is the contract.
        let ev = make_event_with_tags(
            KIND_PERSONA,
            r#"{"display_name":"x","respond_to":"owner-only","respond_to_allowlist":[],"mcp_toolsets":"default","parallelism":2}"#,
            &[&["d", "behavioral"]],
        );
        assert!(validate_persona_envelope(&ev).is_ok());
    }

    #[test]
    fn persona_envelope_accepts_single_char() {
        let ev = make_persona(&[&["d", "a"]]);
        assert!(validate_persona_envelope(&ev).is_ok());
    }

    #[test]
    fn persona_envelope_accepts_max_length() {
        let slug = "a".repeat(64);
        let ev = make_persona(&[&["d", &slug]]);
        assert!(validate_persona_envelope(&ev).is_ok());
    }

    #[test]
    fn persona_envelope_rejects_missing_d_tag() {
        let ev = make_persona(&[]);
        let err = validate_persona_envelope(&ev).unwrap_err();
        assert!(err.contains("`d` tag"), "got: {err}");
    }

    #[test]
    fn persona_envelope_rejects_empty_d_tag() {
        let ev = make_persona(&[&["d", ""]]);
        let err = validate_persona_envelope(&ev).unwrap_err();
        assert!(err.contains("must not be empty"), "got: {err}");
    }

    #[test]
    fn persona_envelope_rejects_duplicate_d_tags() {
        let ev = make_persona(&[&["d", "slug-a"], &["d", "slug-b"]]);
        let err = validate_persona_envelope(&ev).unwrap_err();
        assert!(err.contains("`d` tag"), "got: {err}");
    }

    #[test]
    fn persona_envelope_rejects_valueless_d_tag() {
        // A lone ["d"] carries no value; it must fail as a missing value, not
        // be skipped as though the event had no `d` tag at all.
        let ev = make_persona(&[&["d"]]);
        let err = validate_persona_envelope(&ev).unwrap_err();
        assert!(err.contains("must not be empty"), "got: {err}");
    }

    #[test]
    fn persona_envelope_rejects_valueless_plus_valued_d_tags() {
        // Counting only tags with a value would see one `d` here and accept the
        // event, breaking the exactly-one rule.
        let ev = make_persona(&[&["d"], &["d", "slug-a"]]);
        let err = validate_persona_envelope(&ev).unwrap_err();
        assert!(err.contains("exactly one `d` tag"), "got: {err}");
    }

    #[test]
    fn persona_envelope_rejects_too_long() {
        let slug = "a".repeat(65);
        let ev = make_persona(&[&["d", &slug]]);
        let err = validate_persona_envelope(&ev).unwrap_err();
        assert!(err.contains("too long"), "got: {err}");
    }

    #[test]
    fn persona_envelope_rejects_uppercase() {
        let ev = make_persona(&[&["d", "My-Persona"]]);
        let err = validate_persona_envelope(&ev).unwrap_err();
        assert!(err.contains("`d` tag"), "got: {err}");
    }

    #[test]
    fn persona_envelope_rejects_leading_underscore() {
        let ev = make_persona(&[&["d", "_invalid"]]);
        let err = validate_persona_envelope(&ev).unwrap_err();
        assert!(err.contains("start with"), "got: {err}");
    }

    #[test]
    fn persona_envelope_rejects_leading_hyphen() {
        let ev = make_persona(&[&["d", "-invalid"]]);
        let err = validate_persona_envelope(&ev).unwrap_err();
        assert!(err.contains("start with"), "got: {err}");
    }

    #[test]
    fn persona_envelope_rejects_spaces() {
        let ev = make_persona(&[&["d", "has space"]]);
        let err = validate_persona_envelope(&ev).unwrap_err();
        assert!(err.contains("`d` tag"), "got: {err}");
    }

    #[test]
    fn persona_envelope_rejects_dots() {
        let ev = make_persona(&[&["d", "has.dot"]]);
        let err = validate_persona_envelope(&ev).unwrap_err();
        assert!(err.contains("`d` tag"), "got: {err}");
    }

    // ─── persona shared-tag envelope tests ───────────────────────────────────

    #[test]
    fn persona_envelope_accepts_shared_true() {
        // A persona event with exactly one ["shared","true"] tag must be accepted.
        let ev = make_persona(&[&["d", "my-persona"], &["shared", "true"]]);
        assert!(validate_persona_envelope(&ev).is_ok());
    }

    #[test]
    fn persona_envelope_accepts_no_shared_tag() {
        // The shared tag is optional; omitting it is the author-only default.
        let ev = make_persona(&[&["d", "my-persona"]]);
        assert!(validate_persona_envelope(&ev).is_ok());
    }

    #[test]
    fn persona_envelope_rejects_shared_false() {
        let ev = make_persona(&[&["d", "my-persona"], &["shared", "false"]]);
        let err = validate_persona_envelope(&ev).unwrap_err();
        assert!(
            err.contains("\"true\""),
            "expected 'true' in error, got: {err}"
        );
    }

    #[test]
    fn persona_envelope_rejects_shared_wrong_value() {
        let ev = make_persona(&[&["d", "my-persona"], &["shared", "yes"]]);
        let err = validate_persona_envelope(&ev).unwrap_err();
        assert!(
            err.contains("\"true\""),
            "expected 'true' in error, got: {err}"
        );
    }

    #[test]
    fn persona_envelope_rejects_shared_missing_value() {
        // A "shared" tag with no value argument must be rejected.
        let ev = make_event_with_tags(
            KIND_PERSONA,
            r#"{"display_name":"x"}"#,
            &[&["d", "slug"], &["shared"]],
        );
        let err = validate_persona_envelope(&ev).unwrap_err();
        assert!(
            err.contains("\"true\""),
            "expected 'true' in error, got: {err}"
        );
    }

    #[test]
    fn persona_envelope_rejects_duplicate_shared_tags() {
        // More than one shared tag, even if both are "true", must be rejected.
        let ev = make_persona(&[
            &["d", "my-persona"],
            &["shared", "true"],
            &["shared", "true"],
        ]);
        let err = validate_persona_envelope(&ev).unwrap_err();
        assert!(
            err.contains("at most one"),
            "expected 'at most one' in error, got: {err}"
        );
    }

    #[test]
    fn persona_envelope_rejects_shared_three_elements() {
        // ["shared","true","extra"] must be rejected — only exactly two elements
        // are valid so the SQL containment check tags @> '[["shared","true"]]'
        // cannot match a three-element stored tag.
        let ev = make_event_with_tags(
            KIND_PERSONA,
            r#"{"display_name":"x"}"#,
            &[&["d", "slug"], &["shared", "true", "extra"]],
        );
        let err = validate_persona_envelope(&ev).unwrap_err();
        assert!(
            err.contains("[\"shared\",\"true\"]"),
            "expected exact-shape error, got: {err}"
        );
    }

    // ─── team-catalog (30178) envelope tests ─────────────────────────────────

    fn make_team_catalog(tags: &[&[&str]]) -> Event {
        make_event_with_tags(
            KIND_TEAM_CATALOG,
            r#"{"v":1,"name":"Team","members":[]}"#,
            tags,
        )
    }

    #[test]
    fn team_catalog_envelope_accepts_uuid_d_tag() {
        let ev = make_team_catalog(&[&["d", "0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0"]]);
        assert!(validate_team_catalog_envelope(&ev).is_ok());
    }

    #[test]
    fn team_catalog_envelope_accepts_builtin_colon_d_tag() {
        // Built-in team ids carry a colon (`builtin-team:welcome`), which the
        // persona slug grammar forbids. The catalog `d` tag must accept them so
        // a built-in team can be shared under its real local id.
        let ev = make_team_catalog(&[&["d", "builtin-team:welcome"]]);
        assert!(validate_team_catalog_envelope(&ev).is_ok());
    }

    #[test]
    fn team_catalog_envelope_accepts_shared_true() {
        let ev = make_team_catalog(&[&["d", "team-1"], &["shared", "true"]]);
        assert!(validate_team_catalog_envelope(&ev).is_ok());
    }

    #[test]
    fn team_catalog_envelope_rejects_missing_d_tag() {
        let ev = make_team_catalog(&[]);
        let err = validate_team_catalog_envelope(&ev).unwrap_err();
        assert!(err.contains("exactly one `d` tag"), "got: {err}");
    }

    #[test]
    fn team_catalog_envelope_rejects_empty_d_tag() {
        // An empty d-tag collapses every team into the (pubkey, 30178, "") slot.
        let ev = make_team_catalog(&[&["d", ""]]);
        let err = validate_team_catalog_envelope(&ev).unwrap_err();
        assert!(err.contains("must not be empty"), "got: {err}");
    }

    #[test]
    fn team_catalog_envelope_rejects_duplicate_d_tags() {
        let ev = make_team_catalog(&[&["d", "team-1"], &["d", "team-2"]]);
        let err = validate_team_catalog_envelope(&ev).unwrap_err();
        assert!(err.contains("exactly one `d` tag"), "got: {err}");
    }

    #[test]
    fn team_catalog_envelope_rejects_valueless_d_tag() {
        // A lone ["d"] carries no value; it must fail as a missing value, not
        // be skipped as though the event had no `d` tag at all.
        let ev = make_team_catalog(&[&["d"]]);
        let err = validate_team_catalog_envelope(&ev).unwrap_err();
        assert!(err.contains("must not be empty"), "got: {err}");
    }

    #[test]
    fn team_catalog_envelope_rejects_valueless_plus_valued_d_tags() {
        // Counting only tags with a value would see one `d` here and accept the
        // event. A NIP-33 consumer that reads ["d"] as an empty-valued first
        // `d` tag would then address this event at "" where we address it at
        // "team-1".
        let ev = make_team_catalog(&[&["d"], &["d", "team-1"]]);
        let err = validate_team_catalog_envelope(&ev).unwrap_err();
        assert!(err.contains("exactly one `d` tag"), "got: {err}");
    }

    #[test]
    fn team_catalog_envelope_bounds_d_tag_by_chars_not_bytes() {
        // 64 multi-byte characters is 192 bytes; the documented bound is
        // characters, so this must be accepted.
        let d = "é".repeat(64);
        assert!(d.len() > 64, "fixture must exceed the bound in bytes");
        let ev = make_team_catalog(&[&["d", &d]]);
        assert!(validate_team_catalog_envelope(&ev).is_ok());
    }

    #[test]
    fn team_catalog_envelope_rejects_too_long_d_tag() {
        let d = "a".repeat(65);
        let ev = make_team_catalog(&[&["d", &d]]);
        let err = validate_team_catalog_envelope(&ev).unwrap_err();
        assert!(err.contains("too long"), "got: {err}");
    }

    #[test]
    fn team_catalog_envelope_accepts_max_length_d_tag() {
        let d = "a".repeat(64);
        let ev = make_team_catalog(&[&["d", &d]]);
        assert!(validate_team_catalog_envelope(&ev).is_ok());
    }

    #[test]
    fn team_catalog_envelope_rejects_whitespace_d_tag() {
        // A newline in the d-tag would break the NIP-33 coordinate and any
        // line-oriented log consumer.
        let ev = make_team_catalog(&[&["d", "team\n1"]]);
        let err = validate_team_catalog_envelope(&ev).unwrap_err();
        assert!(err.contains("control characters"), "got: {err}");
    }

    #[test]
    fn team_catalog_envelope_rejects_shared_false() {
        let ev = make_team_catalog(&[&["d", "team-1"], &["shared", "false"]]);
        let err = validate_team_catalog_envelope(&ev).unwrap_err();
        assert!(err.contains("\"true\""), "got: {err}");
    }

    #[test]
    fn team_catalog_envelope_rejects_shared_three_elements() {
        // Same exact-shape rule as personas: a three-element tag would match the
        // SQL containment clause `tags @> '[["shared","true"]]'` as a superset.
        let ev = make_team_catalog(&[&["d", "team-1"], &["shared", "true", "extra"]]);
        let err = validate_team_catalog_envelope(&ev).unwrap_err();
        assert!(err.contains("[\"shared\",\"true\"]"), "got: {err}");
    }

    #[test]
    fn team_catalog_envelope_rejects_duplicate_shared_tags() {
        let ev = make_team_catalog(&[&["d", "team-1"], &["shared", "true"], &["shared", "true"]]);
        let err = validate_team_catalog_envelope(&ev).unwrap_err();
        assert!(err.contains("at most one"), "got: {err}");
    }

    #[test]
    fn team_catalog_is_in_scope_allowlist() {
        let dummy = make_dummy_event();
        assert_eq!(
            required_scope_for_kind(KIND_TEAM_CATALOG, &dummy).unwrap(),
            Scope::UsersWrite,
        );
    }

    #[test]
    fn team_catalog_is_global_only() {
        assert!(is_global_only_kind(KIND_TEAM_CATALOG));
        assert!(!requires_h_channel_scope(KIND_TEAM_CATALOG));
    }

    // ─── project (NIP-MP kind:30621) envelope tests ──────────────────────────

    const OWNER_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const OWNER_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn make_project(tags: &[&[&str]]) -> Event {
        make_event_with_tags(KIND_PROJECT, "", tags)
    }

    fn member_coord(owner: &str, repo_d: &str) -> String {
        format!("30617:{owner}:{repo_d}")
    }

    #[test]
    fn project_envelope_accepts_minimal() {
        let ev = make_project(&[&["d", "platform"]]);
        assert!(validate_project_envelope(&ev).is_ok());
    }

    #[test]
    fn project_envelope_accepts_full_cross_owner_membership() {
        // The motivating case: one project spanning two owners' repositories.
        let a = member_coord(OWNER_A, "buzz");
        let b = member_coord(OWNER_B, "buzz-infra");
        let ev = make_project(&[
            &["d", "platform"],
            &["name", "Platform"],
            &["description", "Relay, desktop, and mobile."],
            &["a", &a],
            &["a", &b],
            &["buzz-channel", "3580ca9b-47b4-4af9-b22a-1068778f26c6"],
            &["buzz-visibility", "listed"],
        ]);
        assert!(validate_project_envelope(&ev).is_ok());
    }

    #[test]
    fn project_envelope_accepts_zero_members() {
        // Legal at the protocol layer: the natural state after removing a final
        // member. The create UI requires >= 1; the relay must not.
        let ev = make_project(&[&["d", "empty"], &["name", "Empty"]]);
        assert!(validate_project_envelope(&ev).is_ok());
    }

    #[test]
    fn project_envelope_accepts_same_repo_d_under_two_owners() {
        // The NIP-34 fork case. Identity is the whole coordinate, so these are
        // two distinct members, not a duplicate.
        let a = member_coord(OWNER_A, "buzz");
        let b = member_coord(OWNER_B, "buzz");
        let ev = make_project(&[&["d", "forks"], &["a", &a], &["a", &b]]);
        assert!(validate_project_envelope(&ev).is_ok());
    }

    #[test]
    fn project_envelope_accepts_member_repo_d_containing_colon() {
        // Coordinates split on the first two colons only, matching NIP-09
        // deletion parsing, so a colon-bearing repository `d` stays addressable.
        let coord = member_coord(OWNER_A, "group:repo");
        let ev = make_project(&[&["d", "external"], &["a", &coord]]);
        assert!(validate_project_envelope(&ev).is_ok());
    }

    #[test]
    fn project_envelope_accepts_member_cap_boundary() {
        let coords: Vec<String> = (0..PROJECT_MEMBER_CAP)
            .map(|i| member_coord(OWNER_A, &format!("repo-{i}")))
            .collect();
        let mut tags: Vec<Vec<&str>> = vec![vec!["d", "wide"]];
        tags.extend(coords.iter().map(|c| vec!["a", c.as_str()]));
        let tag_refs: Vec<&[&str]> = tags.iter().map(|t| t.as_slice()).collect();
        let ev = make_project(&tag_refs);
        assert!(
            validate_project_envelope(&ev).is_ok(),
            "exactly {PROJECT_MEMBER_CAP} members must be accepted"
        );
    }

    #[test]
    fn project_envelope_ignores_unknown_tags() {
        // Forward compatibility: a newer writer's extra metadata must not
        // invalidate the event for this relay.
        let ev = make_project(&[&["d", "platform"], &["future-field", "whatever"]]);
        assert!(validate_project_envelope(&ev).is_ok());
    }

    #[test]
    fn project_envelope_rejects_missing_d_tag() {
        let ev = make_project(&[&["name", "No Identity"]]);
        let err = validate_project_envelope(&ev).unwrap_err();
        assert!(
            err.to_string().contains("exactly one `d` tag"),
            "got: {err}"
        );
    }

    #[test]
    fn project_envelope_rejects_multiple_d_tags() {
        let ev = make_project(&[&["d", "one"], &["d", "two"]]);
        let err = validate_project_envelope(&ev).unwrap_err();
        assert!(
            err.to_string().contains("exactly one `d` tag"),
            "got: {err}"
        );
    }

    #[test]
    fn project_envelope_rejects_empty_d_tag() {
        // An empty `d` collapses every such project into the (pubkey, 30621, "")
        // slot, where unrelated projects silently overwrite each other.
        let ev = make_project(&[&["d", ""]]);
        let err = validate_project_envelope(&ev).unwrap_err();
        assert!(err.to_string().contains("must not be empty"), "got: {err}");
    }

    #[test]
    fn project_envelope_rejects_valueless_d_tag() {
        // `["d"]` with no value is treated as empty, not as absent.
        let ev = make_project(&[&["d"]]);
        let err = validate_project_envelope(&ev).unwrap_err();
        assert!(err.to_string().contains("must not be empty"), "got: {err}");
    }

    #[test]
    fn project_envelope_rejects_duplicate_member_coordinate() {
        let coord = member_coord(OWNER_A, "buzz");
        let ev = make_project(&[&["d", "platform"], &["a", &coord], &["a", &coord]]);
        let err = validate_project_envelope(&ev).unwrap_err();
        assert!(
            err.to_string().contains("duplicate member coordinate"),
            "got: {err}"
        );
    }

    #[test]
    fn project_envelope_rejects_member_cap_exceeded() {
        let coords: Vec<String> = (0..=PROJECT_MEMBER_CAP)
            .map(|i| member_coord(OWNER_A, &format!("repo-{i}")))
            .collect();
        let mut tags: Vec<Vec<&str>> = vec![vec!["d", "wide"]];
        tags.extend(coords.iter().map(|c| vec!["a", c.as_str()]));
        let tag_refs: Vec<&[&str]> = tags.iter().map(|t| t.as_slice()).collect();
        let ev = make_project(&tag_refs);
        let err = validate_project_envelope(&ev).unwrap_err();
        assert!(err.to_string().contains("at most 64 member"), "got: {err}");
    }

    #[test]
    fn project_envelope_rejects_duplicate_heavy_list_on_cap_not_duplicate() {
        // The cap counts raw `a` tags, so a duplicate-heavy list is refused on
        // count — parse volume is never bounded only by the frame limit.
        let coord = member_coord(OWNER_A, "buzz");
        let mut tags: Vec<Vec<&str>> = vec![vec!["d", "wide"]];
        for _ in 0..=PROJECT_MEMBER_CAP {
            tags.push(vec!["a", coord.as_str()]);
        }
        let tag_refs: Vec<&[&str]> = tags.iter().map(|t| t.as_slice()).collect();
        let ev = make_project(&tag_refs);
        let err = validate_project_envelope(&ev).unwrap_err();
        assert!(
            err.to_string().contains("at most 64 member"),
            "cap must be evaluated before the duplicate set is built, got: {err}"
        );
    }

    #[test]
    fn project_envelope_rejects_member_wrong_kind_prefix() {
        // kind:30618 is repository *state*; a project groups announcements.
        let coord = format!("30618:{OWNER_A}:buzz");
        let ev = make_project(&[&["d", "platform"], &["a", &coord]]);
        let err = validate_project_envelope(&ev).unwrap_err();
        assert!(
            err.to_string().contains("member `a` tag must be"),
            "got: {err}"
        );
    }

    #[test]
    fn project_envelope_rejects_member_owner_not_hex() {
        let coord = member_coord(&"z".repeat(64), "buzz");
        let ev = make_project(&[&["d", "platform"], &["a", &coord]]);
        let err = validate_project_envelope(&ev).unwrap_err();
        assert!(
            err.to_string().contains("member `a` tag must be"),
            "got: {err}"
        );
    }

    #[test]
    fn project_envelope_rejects_member_owner_uppercase_hex() {
        // `#a` filter matching is byte-exact: an uppercase-owner head would be
        // invisible to the lowercase-coordinate queries every reader issues.
        let coord = member_coord(&"A".repeat(64), "buzz");
        let ev = make_project(&[&["d", "platform"], &["a", &coord]]);
        let err = validate_project_envelope(&ev).unwrap_err();
        assert!(
            err.to_string().contains("member `a` tag must be"),
            "got: {err}"
        );
    }

    #[test]
    fn project_envelope_rejects_member_owner_wrong_length() {
        let coord = member_coord(&"a".repeat(63), "buzz");
        let ev = make_project(&[&["d", "platform"], &["a", &coord]]);
        let err = validate_project_envelope(&ev).unwrap_err();
        assert!(
            err.to_string().contains("member `a` tag must be"),
            "got: {err}"
        );
    }

    #[test]
    fn project_envelope_rejects_member_empty_repo_d() {
        let coord = member_coord(OWNER_A, "");
        let ev = make_project(&[&["d", "platform"], &["a", &coord]]);
        let err = validate_project_envelope(&ev).unwrap_err();
        assert!(
            err.to_string().contains("member `a` tag must be"),
            "got: {err}"
        );
    }

    #[test]
    fn project_envelope_rejects_member_missing_segment() {
        let coord = format!("30617:{OWNER_A}");
        let ev = make_project(&[&["d", "platform"], &["a", &coord]]);
        let err = validate_project_envelope(&ev).unwrap_err();
        assert!(
            err.to_string().contains("member `a` tag must be"),
            "got: {err}"
        );
    }

    #[test]
    fn project_envelope_rejects_valueless_member_tag() {
        // A one-element `a` tag names no coordinate — caught by the arity check
        // (rule 4) before the coordinate parse (rule 5) even runs.
        let ev = make_project(&[&["d", "platform"], &["a"]]);
        let err = validate_project_envelope(&ev).unwrap_err();
        assert!(
            err.to_string().contains("exactly 2 or 3 elements"),
            "got: {err}"
        );
    }

    #[test]
    fn project_envelope_rejects_duplicate_metadata_tags() {
        // Every singleton metadata tag is bounded: a duplicate would make the
        // effective value reader-dependent.
        for tag_name in PROJECT_SINGLETON_METADATA_TAGS {
            let ev = make_project(&[&["d", "platform"], &[tag_name, "x"], &[tag_name, "y"]]);
            let err = validate_project_envelope(&ev).unwrap_err();
            assert!(
                err.to_string()
                    .contains(&format!("at most one `{tag_name}` tag")),
                "duplicate `{tag_name}` must be rejected, got: {err}"
            );
        }
    }

    #[test]
    fn project_envelope_rejects_name_too_long() {
        let name = "x".repeat(PROJECT_NAME_MAX_LEN + 1);
        let ev = make_project(&[&["d", "platform"], &["name", &name]]);
        let err = validate_project_envelope(&ev).unwrap_err();
        assert!(
            err.to_string().contains("`name` tag too long"),
            "got: {err}"
        );
    }

    #[test]
    fn project_envelope_accepts_name_at_max_length() {
        let name = "x".repeat(PROJECT_NAME_MAX_LEN);
        let ev = make_project(&[&["d", "platform"], &["name", &name]]);
        assert!(validate_project_envelope(&ev).is_ok());
    }

    #[test]
    fn project_envelope_rejects_description_too_long() {
        let description = "x".repeat(PROJECT_DESCRIPTION_MAX_LEN + 1);
        let ev = make_project(&[&["d", "platform"], &["description", &description]]);
        let err = validate_project_envelope(&ev).unwrap_err();
        assert!(
            err.to_string().contains("`description` tag too long"),
            "got: {err}"
        );
    }

    #[test]
    fn project_envelope_accepts_description_at_max_length() {
        let description = "x".repeat(PROJECT_DESCRIPTION_MAX_LEN);
        let ev = make_project(&[&["d", "platform"], &["description", &description]]);
        assert!(validate_project_envelope(&ev).is_ok());
    }

    /// Membership is an assertion, not a permission grant: the relay must accept
    /// a project naming a repository the signer does not own. Cross-owner
    /// grouping is the entire point of the kind, and it is safe precisely because
    /// membership confers nothing.
    #[test]
    fn project_envelope_accepts_member_owned_by_another_pubkey() {
        let stranger = member_coord(OWNER_B, "not-mine");
        let ev = make_project(&[&["d", "collection"], &["a", &stranger]]);
        assert!(validate_project_envelope(&ev).is_ok());
    }

    #[test]
    fn project_is_in_scope_allowlist() {
        let dummy = make_dummy_event();
        assert_eq!(
            required_scope_for_kind(KIND_PROJECT, &dummy).unwrap(),
            Scope::ReposWrite,
            "a project is repository metadata — same scope as announcing a repo"
        );
    }

    #[test]
    fn project_is_global_only() {
        // `buzz-channel` is a metadata reference, not a routing directive.
        assert!(is_global_only_kind(KIND_PROJECT));
        assert!(!requires_h_channel_scope(KIND_PROJECT));
    }

    #[test]
    fn project_is_parameterized_replaceable() {
        // Owner-only editing comes free from NIP-33 addressing: replacement is
        // keyed by (pubkey, kind, d), so one signer can never overwrite another's
        // project. No relay-side permission check exists or is needed.
        assert!(is_parameterized_replaceable(KIND_PROJECT));
    }

    /// Drive every case in the shared NIP-MP fixture file against
    /// `validate_project_envelope`. All 11 accept cases must pass; all 20
    /// reject cases must return an error whose rule is in the case's allowed
    /// `reject_rules` set — an implementation cannot pass by rejecting for an
    /// unrelated reason. This is the machine-readable oracle the spec promises.
    #[test]
    fn project_envelope_validates_all_shared_fixtures() {
        #[derive(serde::Deserialize)]
        struct FixtureFile {
            cases: Vec<Case>,
        }
        #[derive(serde::Deserialize)]
        struct Case {
            name: String,
            expect: String,
            #[serde(default)]
            reject_rules: Vec<String>,
            template: Template,
        }
        #[derive(serde::Deserialize)]
        struct Template {
            content: String,
            tags: Vec<Vec<String>>,
        }

        let raw = include_str!("../../../../docs/nips/NIP-MP.fixtures.json");
        let file: FixtureFile = serde_json::from_str(raw).expect("fixture file must parse");

        for case in &file.cases {
            let tag_strs: Vec<Vec<&str>> = case
                .template
                .tags
                .iter()
                .map(|t| t.iter().map(|s| s.as_str()).collect())
                .collect();
            let tag_refs: Vec<&[&str]> = tag_strs.iter().map(|t| t.as_slice()).collect();
            let ev = make_event_with_tags(KIND_PROJECT, &case.template.content, &tag_refs);
            let result = validate_project_envelope(&ev);
            match case.expect.as_str() {
                "accept" => assert!(
                    result.is_ok(),
                    "fixture {:?} expected accept, got err: {:?}",
                    case.name,
                    result.unwrap_err()
                ),
                "reject" => {
                    let rejection = match result {
                        Err(r) => r,
                        Ok(()) => {
                            panic!("fixture {:?} expected reject, but was accepted", case.name)
                        }
                    };
                    assert!(
                        case.reject_rules.iter().any(|r| r == rejection.rule),
                        "fixture {:?} fired rule {:?}, which is not in allowed set {:?}",
                        case.name,
                        rejection.rule,
                        case.reject_rules,
                    );
                }
                other => panic!(
                    "unknown expect value {:?} in fixture {:?}",
                    other, case.name
                ),
            }
        }
    }

    // ─── agent_turn_metric envelope tests ────────────────────────────────────

    /// Build an event for kind:44200 with the given tags and content.
    /// The signing key IS the agent key, so `event.pubkey` matches the agent.
    fn make_agent_turn_metric(
        agent_keys: &nostr::Keys,
        tags: &[&[&str]],
        content: &str,
    ) -> nostr::Event {
        let nostr_tags: Vec<nostr::Tag> = tags
            .iter()
            .map(|t| nostr::Tag::parse(t.iter().copied()).unwrap())
            .collect();
        nostr::EventBuilder::new(
            nostr::Kind::Custom(buzz_core::kind::KIND_AGENT_TURN_METRIC as u16),
            content,
        )
        .tags(nostr_tags)
        .sign_with_keys(agent_keys)
        .unwrap()
    }

    #[test]
    fn agent_turn_metric_envelope_accepts_canonical() {
        let agent = nostr::Keys::generate();
        let owner_hex = "b".repeat(64);
        let agent_hex = agent.public_key().to_hex();
        let ev = make_agent_turn_metric(
            &agent,
            &[&["p", &owner_hex], &["agent", &agent_hex]],
            &fake_nip44_v2(),
        );
        assert!(validate_agent_turn_metric_envelope(&ev).is_ok());
    }

    #[test]
    fn agent_turn_metric_envelope_rejects_h_tag() {
        let agent = nostr::Keys::generate();
        let owner_hex = "b".repeat(64);
        let agent_hex = agent.public_key().to_hex();
        let ev = make_agent_turn_metric(
            &agent,
            &[
                &["p", &owner_hex],
                &["agent", &agent_hex],
                &["h", "some-channel-uuid"],
            ],
            &fake_nip44_v2(),
        );
        let err = validate_agent_turn_metric_envelope(&ev).unwrap_err();
        assert!(err.contains("`h` tag"), "got: {err}");
    }

    #[test]
    fn agent_turn_metric_envelope_rejects_missing_p() {
        let agent = nostr::Keys::generate();
        let agent_hex = agent.public_key().to_hex();
        let ev = make_agent_turn_metric(&agent, &[&["agent", &agent_hex]], &fake_nip44_v2());
        let err = validate_agent_turn_metric_envelope(&ev).unwrap_err();
        assert!(err.contains("`p` tag"), "got: {err}");
    }

    #[test]
    fn agent_turn_metric_envelope_rejects_missing_agent() {
        let agent = nostr::Keys::generate();
        let owner_hex = "b".repeat(64);
        let ev = make_agent_turn_metric(&agent, &[&["p", &owner_hex]], &fake_nip44_v2());
        let err = validate_agent_turn_metric_envelope(&ev).unwrap_err();
        assert!(err.contains("`agent` tag"), "got: {err}");
    }

    #[test]
    fn agent_turn_metric_envelope_rejects_agent_mismatch() {
        let agent = nostr::Keys::generate();
        let owner_hex = "b".repeat(64);
        let wrong_agent_hex = "c".repeat(64); // not event.pubkey
        let ev = make_agent_turn_metric(
            &agent,
            &[&["p", &owner_hex], &["agent", &wrong_agent_hex]],
            &fake_nip44_v2(),
        );
        let err = validate_agent_turn_metric_envelope(&ev).unwrap_err();
        assert!(err.contains("equal event pubkey"), "got: {err}");
    }

    #[test]
    fn agent_turn_metric_envelope_rejects_bad_content() {
        let agent = nostr::Keys::generate();
        let owner_hex = "b".repeat(64);
        let agent_hex = agent.public_key().to_hex();
        let ev = make_agent_turn_metric(
            &agent,
            &[&["p", &owner_hex], &["agent", &agent_hex]],
            "not-a-ciphertext",
        );
        let err = validate_agent_turn_metric_envelope(&ev).unwrap_err();
        // error comes from validate_engram_nip44_content with label replaced
        assert!(err.contains("agent-turn-metric"), "got: {err}");
    }

    /// The HTTP bridge's `submit_event` 400 arm and the WS `EVENT` handler's
    /// reject path must land on the same counter, distinguished only by the
    /// `transport` label — this is what lets a dashboard tell "server got
    /// hammered with bad HTTP requests" apart from "a WS client is
    /// misbehaving" without losing the combined total.
    #[test]
    fn reject_with_transport_labels_http_and_ws_as_separate_series() {
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();

        metrics::with_local_recorder(&recorder, || {
            reject_with_transport("http", "invalid");
            reject_with_transport("ws", "invalid");
            reject_with_transport("http", "invalid");
        });

        let counts: std::collections::HashMap<(String, String), u64> = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(key, ..)| key.key().name() == "buzz_events_rejected_total")
            .map(|(key, _, _, value)| {
                let metrics_util::debugging::DebugValue::Counter(n) = value else {
                    panic!("buzz_events_rejected_total must be a counter");
                };
                let labels: Vec<_> = key.key().labels().collect();
                let transport = labels
                    .iter()
                    .find(|l| l.key() == "transport")
                    .map(|l| l.value().to_owned())
                    .unwrap_or_default();
                let reason = labels
                    .iter()
                    .find(|l| l.key() == "reason")
                    .map(|l| l.value().to_owned())
                    .unwrap_or_default();
                ((transport, reason), n)
            })
            .collect();

        assert_eq!(
            counts.get(&("http".to_owned(), "invalid".to_owned())),
            Some(&2)
        );
        assert_eq!(
            counts.get(&("ws".to_owned(), "invalid".to_owned())),
            Some(&1)
        );
    }

    /// Boundary regression for the canvas-specific ingest future-timestamp guard.
    /// `validate_canvas_future_timestamp` is the pure seam; mutation: changing
    /// `CANVAS_MAX_INGEST_FUTURE_SECS` to 900 or removing the guard makes the
    /// "at ceiling + 1" case pass when it must not.
    ///
    /// Fixed-literal contract (pinned so constant mutations go red): the relay
    /// canvas bound IS 300 s; now+300 accepted, now+301 rejected. The relay
    /// general bound is 900 s (a separate guard); the client ceiling is 60 s
    /// (CANVAS_MAX_FUTURE_SKEW_SECS in buzz-sdk). Mutating the 300 s constant
    /// back to 900 makes the numeric assertions below fail.
    #[test]
    fn canvas_ingest_future_timestamp_boundary() {
        let now = 1_700_000_000i64;

        // Exactly at the ceiling: accepted.
        assert!(
            validate_canvas_future_timestamp(now + CANVAS_MAX_INGEST_FUTURE_SECS, now).is_ok(),
            "canvas event at now+300 is within the relay canvas future bound"
        );

        // One second past the ceiling: rejected.
        assert!(
            validate_canvas_future_timestamp(now + CANVAS_MAX_INGEST_FUTURE_SECS + 1, now).is_err(),
            "canvas event at now+301 exceeds the relay canvas future bound and must be rejected"
        );

        // Past the general ±900 s window: also rejected (guard fires first).
        assert!(
            validate_canvas_future_timestamp(now + 901, now).is_err(),
            "canvas event at now+901 exceeds both the canvas bound and the general drift window"
        );

        // In the past: accepted (canvas guard is future-only; general past check is separate).
        assert!(
            validate_canvas_future_timestamp(now - 1, now).is_ok(),
            "canvas event in the past is not affected by the future-timestamp guard"
        );

        // Fixed-literal contract: relay canvas bound IS 300 s, NOT 900 s.
        // Mutating CANVAS_MAX_INGEST_FUTURE_SECS back to 900 makes these fail.
        assert!(
            validate_canvas_future_timestamp(now + 300, now).is_ok(),
            "now+300: accepted at the 300 s relay canvas ceiling"
        );
        assert!(
            validate_canvas_future_timestamp(now + 301, now).is_err(),
            "now+301: rejected one second past the 300 s relay canvas ceiling"
        );
        // The old 900 s value must be rejected by this guard.
        assert!(
            validate_canvas_future_timestamp(now + 900, now).is_err(),
            "now+900 must be rejected by the 300 s relay canvas ceiling"
        );
    }

    /// Standalone numeric contract for the relay-side canvas ingest guard.
    ///
    /// No constants used — if CANVAS_MAX_INGEST_FUTURE_SECS changes, this test
    /// catches it regardless of whether constant-based assertions remain
    /// self-consistent. The relay canvas ceiling IS 300 s: now+300 is the last
    /// accepted timestamp; now+301 is the first rejected timestamp.
    #[test]
    fn canvas_ingest_numeric_contract() {
        let now = 1_700_000_000i64;
        // These assertions use only fixed numeric literals; they cannot be
        // self-referential regardless of what CANVAS_MAX_INGEST_FUTURE_SECS holds.
        assert!(
            validate_canvas_future_timestamp(now + 300, now).is_ok(),
            "now+300 must be accepted: relay canvas ceiling is 300 s",
        );
        assert!(
            validate_canvas_future_timestamp(now + 301, now).is_err(),
            "now+301 must be rejected: one second past the 300 s relay canvas ceiling",
        );
        // Old 900 s value must also be rejected (prevents silent reversion to
        // the general drift bound).
        assert!(
            validate_canvas_future_timestamp(now + 900, now).is_err(),
            "now+900 must be rejected: the general 900 s bound does not apply to canvas events",
        );
    }

    /// Ingest-path wiring regression: the kind-40100 canvas future-timestamp
    /// guard in `ingest_event_inner` must be exercised through the real ingest
    /// path, not only the pure `validate_canvas_future_timestamp` helper.
    ///
    /// A signed kind-40100 event with `created_at = relay_now + 600` is
    /// submitted through `ingest_event_inner`. The offset is chosen to be
    /// well inside the guard's rejection zone (300 s ceiling) so that
    /// scheduler latency between test setup and production's `Utc::now()`
    /// re-sample cannot shrink the apparent offset to within 300 s and
    /// accidentally let the event through. Exact 300/301 boundary coverage
    /// lives in `canvas_ingest_numeric_contract` and
    /// `canvas_ingest_future_timestamp_boundary`, which exercise the pure
    /// `validate_canvas_future_timestamp` helper with fixed arguments.
    ///
    /// Mutation oracle: deleting the `if kind_u32 == KIND_CANVAS { … }` call
    /// site in `ingest_event_inner` changes the rejection reason to the h-tag
    /// check ("channel-scoped events must include an h tag"), causing this
    /// assertion to fail.
    ///
    /// Infrastructure: a real Postgres is required to pass the community
    /// deletion-fence check that precedes the canvas guard. Redis is not
    /// needed — the canvas guard fires before any Redis-backed path.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn canvas_ingest_guard_wired_through_ingest_event_inner() {
        use buzz_auth::Nip98ReplayGuard;
        use nostr::{Keys, Kind, Timestamp};

        const FAKE_REDIS_URL: &str = "redis://127.0.0.1:1"; // no Redis needed for this path

        // ── Postgres connection ──────────────────────────────────────────────
        let db_url = std::env::var("BUZZ_TEST_DATABASE_URL")
            .or_else(|_| std::env::var("DATABASE_URL"))
            .unwrap_or_else(|_| "postgres://buzz:buzz_dev@localhost:5432/buzz".to_string()); // sadscan:disable np.postgres.1
        let pool = sqlx::PgPool::connect(&db_url).await.expect(
            "connect test Postgres — start local Postgres before running ignored ingest tests",
        );
        let db = buzz_db::Db::from_pool(pool.clone());
        // Do not call db.migrate() here: CI migrates the schema before running
        // integration tests; calling migrate() locally risks version conflicts
        // if the DB was provisioned via a different path.

        // ── AppState ─────────────────────────────────────────────────────────
        // Redis is lazy and never actually contacted on this rejection path.
        let redis_pool =
            buzz_pubsub::redis_connection(FAKE_REDIS_URL).expect("lazy redis connection");
        let pubsub = Arc::new(
            buzz_pubsub::PubSubManager::new(FAKE_REDIS_URL, redis_pool.clone())
                .await
                .expect("pubsub manager"),
        );
        let mut config = crate::config::Config::for_test();
        config.database_url = db_url.clone();
        config.redis_url = FAKE_REDIS_URL.to_string();
        config.require_relay_membership = false;

        let audit = buzz_audit::AuditService::new(buzz_db::AuditLog::from_pool(pool.clone()));
        let auth_svc = buzz_auth::AuthService::new();
        let search = buzz_search::SearchService::new(buzz_db::SearchStore::from_pool(pool.clone()));
        let workflow_engine = Arc::new(buzz_workflow::WorkflowEngine::new(
            db.clone(),
            buzz_workflow::WorkflowConfig::default(),
        ));
        let media_storage = buzz_media::MediaStorage::new(&config.media).expect("media storage");

        let (mut state, _audit_shutdown) = crate::state::AppState::new(
            config,
            db.clone(),
            redis_pool,
            audit,
            pubsub,
            auth_svc,
            search,
            workflow_engine,
            Keys::generate(),
            media_storage,
        );

        // Replace the NIP-98 replay guard so no live Redis is required.
        struct AlwaysFreshReplayGuard;
        impl Nip98ReplayGuard for AlwaysFreshReplayGuard {
            fn try_mark_in_scope<'a>(
                &'a self,
                _scope: &'a str,
                _event_id: &'a nostr::EventId,
                _ttl_secs: u64,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<Output = Result<bool, buzz_auth::AuthError>>
                        + Send
                        + 'a,
                >,
            > {
                Box::pin(async { Ok(true) })
            }
        }
        state.nip98_replay = Arc::new(AlwaysFreshReplayGuard);
        let state = Arc::new(state);

        // ── Provision a fresh community so the deletion fence allows writes ──
        let host = format!("canvas-ts-guard-{}.test", Uuid::new_v4().simple());
        let community = db
            .ensure_configured_community(buzz_db::Scope::Fleet, &host)
            .await
            .expect("ensure community")
            .id;
        let tenant = TenantContext::resolved(community, &host);

        // ── Build a kind-40100 event 600 seconds in the future ───────────────
        // +600 is well inside the guard's rejection zone (>300 s), so scheduler
        // latency between this Utc::now() call and production's independent
        // Utc::now() re-sample inside ingest_event_inner cannot close the gap
        // to within 300 s. Exact 300/301 boundary assertions live in the pure
        // `validate_canvas_future_timestamp` tests which have no clock race.
        let keys = Keys::generate();
        let relay_now = chrono::Utc::now().timestamp() as u64;
        let event = nostr::EventBuilder::new(Kind::Custom(KIND_CANVAS as u16), "")
            .custom_created_at(Timestamp::from(relay_now + 600))
            .sign_with_keys(&keys)
            .expect("sign canvas event");

        let auth = IngestAuth::Http {
            pubkey: keys.public_key(),
            scopes: vec![Scope::ChannelsWrite],
            auth_method: HttpAuthMethod::Nip98,
            issuer: None,
        };
        let tracer: Arc<dyn buzz_conformance::Tracer> = Arc::new(VecTracer::default());

        // ── Submit through the real ingest path ───────────────────────────────
        let result = ingest_event_inner(&state, &tracer, &tenant, event, auth).await;

        // The canvas-specific guard must fire before the h-tag check.
        // created_at = relay_now + 600 is 300 s above the canvas ceiling, so
        // even under heavy load the guard fires and rejects with this message.
        //
        // Mutation oracle: delete `if kind_u32 == KIND_CANVAS { … }` in
        // ingest_event_inner → no canvas guard fires → the event reaches the
        // h-tag check → Rejected("invalid: channel-scoped events must include
        // an h tag") → assert! below fails.
        let err = match result {
            Ok(_) => panic!(
                "kind-40100 event at now+600 must be rejected, but ingest_event_inner returned Ok"
            ),
            Err(e) => e,
        };
        assert!(
            matches!(&err, IngestError::Rejected(msg) if msg.contains("canvas event timestamp too far in the future")),
            "rejection must be the canvas guard, not the h-tag check; \
             deleting the guard call site changes this error to the h-tag rejection. \
             Got: {err:?}",
        );
    }

    // ── parse_canvas_expected_revision unit tests ─────────────────────────
    //
    // These cover every branch in the parser without requiring Postgres or
    // Redis.  A helper builds a signed kind-40100 event from a tag-list so the
    // tests only state the tags they care about.

    /// Build a signed kind-40100 event carrying the given tags.  The event is
    /// fully signed so the nostr library populates `tags` correctly; content
    /// and timestamp are irrelevant for the parser.
    fn canvas_event_with_tags(tags: impl IntoIterator<Item = nostr::Tag>) -> nostr::Event {
        use nostr::{EventBuilder, Keys, Kind};
        EventBuilder::new(Kind::Custom(KIND_CANVAS as u16), "")
            .tags(tags)
            .sign_with_keys(&Keys::generate())
            .expect("sign canvas event for parser test")
    }

    /// No `expected-revision` tag → `Ok(None)` (backward-compatible unconditional
    /// append; mutation: adding a spurious tag-match makes the call return
    /// `Some`, changing the Ok(None) assertion to fail).
    #[test]
    fn parse_canvas_revision_absent_returns_none() {
        let event = canvas_event_with_tags([nostr::Tag::parse(["h", "chan-uuid"]).unwrap()]);
        let result = parse_canvas_expected_revision(&event);
        assert_eq!(result.unwrap(), None);
    }

    /// `expected-revision = "none"` → `Ok(Some(NoHead))` (first-create
    /// precondition; mutation: changing `"none"` check to `"NONE"` makes the
    /// parser fall through to the hex decoder and return `Rejected`).
    #[test]
    fn parse_canvas_revision_none_literal_yields_no_head() {
        let event =
            canvas_event_with_tags([nostr::Tag::parse(["expected-revision", "none"]).unwrap()]);
        assert_eq!(
            parse_canvas_expected_revision(&event).unwrap(),
            Some(CanvasRevisionSpec::NoHead),
        );
    }

    /// A well-formed 64-hex event ID → `Ok(Some(Head(bytes)))` where the
    /// bytes equal the decoded hex (mutation: changing `bytes.len() == 32`
    /// to `!= 32` makes this return `Rejected`).
    #[test]
    fn parse_canvas_revision_valid_hex_yields_head() {
        let hex_id = "a".repeat(64);
        let event =
            canvas_event_with_tags([nostr::Tag::parse(["expected-revision", &hex_id]).unwrap()]);
        let spec = parse_canvas_expected_revision(&event)
            .expect("valid hex must parse")
            .expect("must be Some");
        assert_eq!(spec, CanvasRevisionSpec::Head(vec![0xaa; 32]));
    }

    /// Two `expected-revision` tags → `Rejected("invalid: duplicate …")`.
    /// Mutation: removing the `tags.next().is_some()` guard makes this return
    /// `Ok(Some(…))` instead.
    #[test]
    fn parse_canvas_revision_duplicate_tag_rejects() {
        let hex_id = "b".repeat(64);
        let event = canvas_event_with_tags([
            nostr::Tag::parse(["expected-revision", &hex_id]).unwrap(),
            nostr::Tag::parse(["expected-revision", &hex_id]).unwrap(),
        ]);
        assert!(
            matches!(
                parse_canvas_expected_revision(&event),
                Err(IngestError::Rejected(msg)) if msg.contains("duplicate expected-revision tag")
            ),
            "duplicate tags must be rejected",
        );
    }

    /// A one-element `["expected-revision"]` tag (no value) → `Rejected`.
    /// Mutation: changing `tag.len() != 2` to `< 2` also catches zero-element
    /// forms but not three-element; this case specifically exercises the
    /// `len == 1` branch.
    #[test]
    fn parse_canvas_revision_missing_value_rejects() {
        // nostr::Tag::parse requires ≥1 element; build a tag with only the key.
        let event = canvas_event_with_tags([nostr::Tag::parse(["expected-revision"]).unwrap()]);
        assert!(
            matches!(
                parse_canvas_expected_revision(&event),
                Err(IngestError::Rejected(msg)) if msg.contains("expected-revision tag must have exactly one value")
            ),
            "tag with no value must be rejected",
        );
    }

    /// A three-element `["expected-revision", value, extra]` tag → `Rejected`.
    /// Mutation: changing `tag.len() != 2` to `tag.len() < 2` lets three-element
    /// tags through; this test catches that.
    #[test]
    fn parse_canvas_revision_extra_value_rejects() {
        let hex_id = "c".repeat(64);
        let event =
            canvas_event_with_tags([
                nostr::Tag::parse(["expected-revision", &hex_id, "extra"]).unwrap()
            ]);
        assert!(
            matches!(
                parse_canvas_expected_revision(&event),
                Err(IngestError::Rejected(msg)) if msg.contains("expected-revision tag must have exactly one value")
            ),
            "tag with extra value must be rejected",
        );
    }

    /// A 62-character hex string (too short — not a 32-byte id) → `Rejected`.
    /// Mutation: removing the `bytes.len() == 32` length check makes this return
    /// `Ok(Some(Head(…)))` with 31 bytes instead of rejecting.
    #[test]
    fn parse_canvas_revision_too_short_hex_rejects() {
        let short_hex = "d".repeat(62);
        let event =
            canvas_event_with_tags([nostr::Tag::parse(["expected-revision", &short_hex]).unwrap()]);
        assert!(
            matches!(
                parse_canvas_expected_revision(&event),
                Err(IngestError::Rejected(msg)) if msg.contains("bad expected canvas revision")
            ),
            "too-short hex must be rejected",
        );
    }

    /// A non-hex value → `Rejected("invalid: bad expected canvas revision")`.
    /// Mutation: removing `hex::decode(value).ok()` makes this panic instead.
    #[test]
    fn parse_canvas_revision_non_hex_rejects() {
        let not_hex = "g".repeat(64); // 'g' is not a valid hex digit
        let event =
            canvas_event_with_tags([nostr::Tag::parse(["expected-revision", &not_hex]).unwrap()]);
        assert!(
            matches!(
                parse_canvas_expected_revision(&event),
                Err(IngestError::Rejected(msg)) if msg.contains("bad expected canvas revision")
            ),
            "non-hex value must be rejected",
        );
    }

    // ── CAS ingest-path wiring test ───────────────────────────────────────
    //
    // Proves that the `expected-revision` parser → dispatch → DB transaction
    // round-trip is wired end-to-end through `ingest_event_inner`. Deletng or
    // bypassing the CAS dispatch block (the `} else if let Some(spec) =
    // canvas_revision_spec.as_ref() {` branch) must turn this test red.
    //
    // Mutation oracle for the dispatch:
    //   - Removing the `canvas_revision_spec` branch makes tagged writes fall
    //     through to the generic append; the stale-head step no longer returns
    //     a conflict: rejection, causing the assert! below to fail.
    //   - Replacing `insert_canvas_head_checked` with `insert_event_with_thread_metadata`
    //     has the same effect — no conflict is surfaced.
    //
    // Requires Postgres (and does NOT need Redis — the fake replay guard fires
    // before any Redis-backed path, and the CAS path never touches Redis).

    /// Build the minimal AppState for an ingest-path CAS test.
    ///
    /// Replaces the NIP-98 replay guard with an always-fresh stub so that no
    /// live Redis is needed. The returned `AppState` is ready for
    /// `ingest_event_inner` calls.
    async fn build_canvas_ingest_state(
        db_url: &str,
        pool: &sqlx::PgPool,
    ) -> Arc<crate::state::AppState> {
        use buzz_auth::Nip98ReplayGuard;
        use nostr::Keys;

        const FAKE_REDIS_URL: &str = "redis://127.0.0.1:1"; // never contacted
        let db = buzz_db::Db::from_pool(pool.clone());
        let redis_pool =
            buzz_pubsub::redis_connection(FAKE_REDIS_URL).expect("lazy redis connection");
        let pubsub = Arc::new(
            buzz_pubsub::PubSubManager::new(FAKE_REDIS_URL, redis_pool.clone())
                .await
                .expect("pubsub manager"),
        );
        let mut config = crate::config::Config::for_test();
        config.database_url = db_url.to_owned();
        config.redis_url = FAKE_REDIS_URL.to_string();
        config.require_relay_membership = false;

        let audit = buzz_audit::AuditService::new(buzz_db::AuditLog::from_pool(pool.clone()));
        let auth_svc = buzz_auth::AuthService::new();
        let search = buzz_search::SearchService::new(buzz_db::SearchStore::from_pool(pool.clone()));
        let workflow_engine = Arc::new(buzz_workflow::WorkflowEngine::new(
            db.clone(),
            buzz_workflow::WorkflowConfig::default(),
        ));
        let media_storage = buzz_media::MediaStorage::new(&config.media).expect("media storage");

        let (mut state, _audit_shutdown) = crate::state::AppState::new(
            config,
            db.clone(),
            redis_pool,
            audit,
            pubsub,
            auth_svc,
            search,
            workflow_engine,
            Keys::generate(),
            media_storage,
        );

        struct AlwaysFresh;
        impl Nip98ReplayGuard for AlwaysFresh {
            fn try_mark_in_scope<'a>(
                &'a self,
                _scope: &'a str,
                _event_id: &'a nostr::EventId,
                _ttl_secs: u64,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<Output = Result<bool, buzz_auth::AuthError>>
                        + Send
                        + 'a,
                >,
            > {
                Box::pin(async { Ok(true) })
            }
        }
        state.nip98_replay = Arc::new(AlwaysFresh);
        Arc::new(state)
    }

    async fn role_sql(admin: &sqlx::PgPool, q: String) -> Result<(), sqlx::Error> {
        sqlx::query(sqlx::AssertSqlSafe(q))
            .execute(admin)
            .await
            .map(|_| ())
    }

    async fn create_role(admin: &sqlx::PgPool, role: &str) -> Result<(), sqlx::Error> {
        role_sql(admin, format!("CREATE ROLE {role} NOLOGIN")).await
    }

    async fn drop_role(admin: &sqlx::PgPool, role: &str) -> Result<(), sqlx::Error> {
        role_sql(admin, format!("DROP OWNED BY {role}")).await?;
        role_sql(admin, format!("DROP ROLE {role}")).await
    }

    /// A pool whose connections run as `role`, which can do everything ingest
    /// needs except `SELECT` on `channels`.
    async fn channel_blind_pool(
        admin: &sqlx::PgPool,
        db_url: &str,
        role: &str,
    ) -> Result<sqlx::PgPool, sqlx::Error> {
        for q in [
            format!("GRANT USAGE ON SCHEMA public TO {role}"),
            format!(
                "GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO {role}"
            ),
            format!("GRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA public TO {role}"),
            format!("REVOKE SELECT ON channels FROM {role}"),
            format!("GRANT {role} TO CURRENT_USER"),
        ] {
            role_sql(admin, q).await?;
        }
        let set_role = format!("SET ROLE {role}");
        sqlx::postgres::PgPoolOptions::new()
            .after_connect(move |conn, _| {
                let set_role = set_role.clone();
                Box::pin(async move {
                    sqlx::query(sqlx::AssertSqlSafe(set_role))
                        .execute(conn)
                        .await
                        .map(|_| ())
                })
            })
            .connect(db_url)
            .await
    }

    /// Main ingest wiring for the archive gate: when only the channel lookup
    /// fails, a kind-9 post by a (cached) member of an archived channel is
    /// denied and not stored. The control run, with a working lookup, is denied
    /// for the archive reason, proving the post reaches that gate.
    ///
    /// The lookup failure comes from a least-privilege role that can do
    /// everything ingest needs except `SELECT` on `channels`.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn cluster_global_ingest_denies_post_when_channel_lookup_fails() {
        use buzz_db::channel::{ChannelType, ChannelVisibility};
        use nostr::{Keys, Tag};

        let db_url = std::env::var("BUZZ_TEST_DATABASE_URL")
            .or_else(|_| std::env::var("DATABASE_URL"))
            .unwrap_or_else(|_| "postgres://buzz:buzz_dev@localhost:5432/buzz".to_string()); // sadscan:disable np.postgres.1
        let admin = sqlx::PgPool::connect(&db_url)
            .await
            .expect("connect test Postgres");

        let role = format!("archive_probe_{}", Uuid::new_v4().simple());
        create_role(&admin, &role)
            .await
            .expect("create restricted role");

        // Everything between creating and dropping the server-wide role is
        // fallible, so a setup failure still reaches the cleanup below.
        let outcome = async {
            let restricted = channel_blind_pool(&admin, &db_url, &role).await?;
            let healthy = build_canvas_ingest_state(&db_url, &admin).await;
            let failing = build_canvas_ingest_state(&db_url, &restricted).await;

            let host = format!("archive-lookup-{}.test", Uuid::new_v4().simple());
            let community = healthy
                .db
                .ensure_configured_community(buzz_db::Scope::Fleet, &host)
                .await
                .map_err(|e| sqlx::Error::Protocol(e.to_string()))?
                .id;
            let tenant = TenantContext::resolved(community, &host);
            let author = Keys::generate();
            let channel_id = Uuid::new_v4();
            healthy
                .db
                .create_channel_with_id(
                    buzz_db::Scope::Channel(community, channel_id),
                    &format!("archive-lookup-{}", channel_id.simple()),
                    ChannelType::Stream,
                    ChannelVisibility::Open,
                    None,
                    author.public_key().to_bytes().as_slice(),
                    None,
                )
                .await
                .map_err(|e| sqlx::Error::Protocol(e.to_string()))?;
            healthy
                .db
                .archive_channel(buzz_db::Scope::Channel(community, channel_id))
                .await
                .map_err(|e| sqlx::Error::Protocol(e.to_string()))?;

            let tracer: Arc<dyn buzz_conformance::Tracer> = Arc::new(VecTracer::default());
            let post = |content: &str| {
                EventBuilder::new(Kind::Custom(9), content)
                    .tags([Tag::parse(["h", &channel_id.to_string()]).unwrap()])
                    .sign_with_keys(&author)
                    .expect("sign post")
            };
            let auth = || IngestAuth::Http {
                pubkey: author.public_key(),
                scopes: vec![Scope::MessagesWrite],
                auth_method: HttpAuthMethod::Nip98,
                issuer: None,
            };
            let member_key = (
                community,
                channel_id,
                author.public_key().to_bytes().to_vec(),
            );

            // Control: a working lookup reaches the archive gate.
            healthy
                .membership_cache
                .seed_member(member_key.clone(), true);
            let control =
                ingest_event_inner(&healthy, &tracer, &tenant, post("control"), auth()).await;

            // Only the channel lookup fails: the post must be denied and not stored.
            failing.membership_cache.seed_member(member_key, true);
            let event = post("lookup fails");
            let event_id = event.id.to_bytes().to_vec();
            let denied = ingest_event_inner(&failing, &tracer, &tenant, event, auth()).await;
            let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM events WHERE id = $1")
                .bind(&event_id)
                .fetch_one(&admin)
                .await?;
            restricted.close().await;
            Ok::<_, sqlx::Error>((control, denied, stored))
        }
        .await;

        drop_role(&admin, &role)
            .await
            .expect("drop restricted role");

        let (control, denied, stored) = outcome.expect("test setup");
        match control {
            Err(IngestError::Rejected(reason)) => {
                assert_eq!(reason, "invalid: channel is archived")
            }
            Err(other) => panic!("control must be denied as archived, got {other:?}"),
            Ok(_) => panic!("control must be denied as archived, got accepted"),
        }
        match denied {
            Err(IngestError::Internal(reason)) => assert!(
                reason.starts_with("error: database error") && reason.contains("channels"),
                "{reason}"
            ),
            Err(other) => panic!("a failed channel lookup must deny the post, got {other:?}"),
            Ok(_) => panic!("a failed channel lookup must deny the post, got accepted"),
        }
        assert_eq!(stored, 0, "denied post must not be stored");
    }

    /// An artifact move whose source-channel lookup fails is an internal
    /// error, not a client rejection carrying the database error text.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn cluster_global_artifact_move_source_lookup_failure_is_internal() {
        use buzz_db::channel::{ChannelType, ChannelVisibility};
        use nostr::{Keys, Tag};

        let db_url = std::env::var("BUZZ_TEST_DATABASE_URL")
            .or_else(|_| std::env::var("DATABASE_URL"))
            .unwrap_or_else(|_| "postgres://buzz:buzz_dev@localhost:5432/buzz".to_string()); // sadscan:disable np.postgres.1
        let admin = sqlx::PgPool::connect(&db_url)
            .await
            .expect("connect test Postgres");
        let role = format!("archive_probe_{}", Uuid::new_v4().simple());
        create_role(&admin, &role)
            .await
            .expect("create restricted role");

        let outcome = async {
            let restricted = channel_blind_pool(&admin, &db_url, &role).await?;
            let healthy = build_canvas_ingest_state(&db_url, &admin).await;
            let failing = build_canvas_ingest_state(&db_url, &restricted).await;
            let db_err = |e: buzz_db::DbError| sqlx::Error::Protocol(e.to_string());

            let host = format!("artifact-move-{}.test", Uuid::new_v4().simple());
            let community = healthy
                .db
                .ensure_configured_community(buzz_db::Scope::Fleet, &host)
                .await
                .map_err(db_err)?
                .id;
            let tenant = TenantContext::resolved(community, &host);
            let author = Keys::generate();
            let [source, target] = [Uuid::new_v4(), Uuid::new_v4()];
            for channel in [source, target] {
                healthy
                    .db
                    .create_channel_with_id(
                        buzz_db::Scope::Channel(community, channel),
                        &format!("artifact-move-{}", channel.simple()),
                        ChannelType::Stream,
                        ChannelVisibility::Open,
                        None,
                        author.public_key().to_bytes().as_slice(),
                        None,
                    )
                    .await
                    .map_err(db_err)?;
            }

            let artifact = Uuid::new_v4().to_string();
            let revision = |home: Uuid, op: &str, prev: Option<String>| {
                let mut tags = vec![
                    vec!["ar".to_string(), "1".into()],
                    vec!["d".into(), artifact.clone()],
                    vec!["h".into(), home.to_string()],
                    vec!["type".into(), "buzz.task".into()],
                    vec!["op".into(), op.into()],
                    vec!["title".into(), "Task".into()],
                ];
                tags.extend(prev.map(|p| vec!["prev".into(), p]));
                EventBuilder::new(Kind::Custom(45010), "")
                    .tags(tags.into_iter().map(|t| Tag::parse(t).unwrap()))
                    .sign_with_keys(&author)
                    .expect("sign revision")
            };
            let create = revision(source, "create", None);
            let env = buzz_core::artifact::validate(&create).expect("valid create");
            healthy
                .db
                .accept_artifact(
                    buzz_db::Scope::Channel(community, env.home),
                    &create,
                    &env,
                    None,
                    &healthy.relay_keypair,
                )
                .await
                .map_err(db_err)?;

            let auth = IngestAuth::Http {
                pubkey: author.public_key(),
                scopes: vec![Scope::MessagesWrite],
                auth_method: HttpAuthMethod::Nip98,
                issuer: None,
            };
            failing.membership_cache.seed_member(
                (community, source, author.public_key().to_bytes().to_vec()),
                true,
            );
            let moved = revision(target, "move", Some(create.id.to_hex()));
            let result = super::super::artifact::accept(&failing, &tenant, &moved, &auth).await;
            restricted.close().await;
            Ok::<_, sqlx::Error>(result)
        }
        .await;

        drop_role(&admin, &role)
            .await
            .expect("drop restricted role");
        match outcome.expect("test setup") {
            Err(IngestError::Internal(reason)) => {
                assert!(reason.starts_with("error: database error"), "{reason}")
            }
            Err(other) => panic!("a failed source lookup must be internal, got {other:?}"),
            Ok(_) => panic!("a failed source lookup must deny the move, got accepted"),
        }
    }

    /// End-to-end CAS dispatch wiring: a tagged write inserts, a stale same-head
    /// competitor returns the exact conflict: rejection, the loser is absent from
    /// the DB, and an untagged write still appends unconditionally.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn canvas_cas_dispatch_wired_through_ingest_event_inner() {
        use buzz_db::channel::{ChannelType, ChannelVisibility};
        use nostr::{Keys, Kind, Tag, Timestamp};

        let db_url = std::env::var("BUZZ_TEST_DATABASE_URL")
            .or_else(|_| std::env::var("DATABASE_URL"))
            .unwrap_or_else(|_| "postgres://buzz:buzz_dev@localhost:5432/buzz".to_string()); // sadscan:disable np.postgres.1
        let pool = sqlx::PgPool::connect(&db_url).await.expect(
            "connect test Postgres — start local Postgres before running ignored ingest tests",
        );
        let state = build_canvas_ingest_state(&db_url, &pool).await;

        // Provision a fresh community + channel so each test run is isolated.
        let host = format!("canvas-cas-wiring-{}.test", Uuid::new_v4().simple());
        let community = state
            .db
            .ensure_configured_community(buzz_db::Scope::Fleet, &host)
            .await
            .expect("ensure community")
            .id;
        let tenant = TenantContext::resolved(community, &host);

        let channel_id = Uuid::new_v4();
        let creator_keys = Keys::generate();
        state
            .db
            .create_channel_with_id(
                buzz_db::Scope::Channel(community, channel_id),
                &format!("canvas-cas-wiring-{}", channel_id.simple()),
                ChannelType::Stream,
                ChannelVisibility::Open,
                None,
                creator_keys.public_key().to_bytes().as_slice(),
                None,
            )
            .await
            .expect("create test channel");

        let now = chrono::Utc::now().timestamp() as u64;
        let channel_uuid_str = channel_id.to_string();
        let tracer: Arc<dyn buzz_conformance::Tracer> = Arc::new(VecTracer::default());

        let make_auth = |keys: &Keys| IngestAuth::Http {
            pubkey: keys.public_key(),
            scopes: vec![Scope::ChannelsWrite],
            auth_method: HttpAuthMethod::Nip98,
            issuer: None,
        };

        // ── Step 1: first write with expected-revision=none → Inserted ────────
        let author = Keys::generate();
        let first = nostr::EventBuilder::new(Kind::Custom(KIND_CANVAS as u16), "# v1")
            .custom_created_at(Timestamp::from(now))
            .tags([
                Tag::parse(["h", &channel_uuid_str]).unwrap(),
                Tag::parse(["expected-revision", "none"]).unwrap(),
            ])
            .sign_with_keys(&author)
            .expect("sign first canvas");
        let first_id_hex = first.id.to_hex();

        ingest_event_inner(&state, &tracer, &tenant, first, make_auth(&author))
            .await
            .expect("first canvas write must succeed");

        // ── Step 2: advance with expected-revision=<first id> → Inserted ──────
        let second = nostr::EventBuilder::new(Kind::Custom(KIND_CANVAS as u16), "# v2")
            .custom_created_at(Timestamp::from(now + 1))
            .tags([
                Tag::parse(["h", &channel_uuid_str]).unwrap(),
                Tag::parse(["expected-revision", &first_id_hex]).unwrap(),
            ])
            .sign_with_keys(&author)
            .expect("sign second canvas");

        ingest_event_inner(&state, &tracer, &tenant, second, make_auth(&author))
            .await
            .expect("second canvas write must succeed");

        // ── Step 3: stale competitor — same first-id precondition → conflict ──
        // The head is now the second event, so expected-revision=<first_id> is stale.
        // Mutation oracle: deleting the `canvas_revision_spec` dispatch block makes
        // this return Ok instead of the conflict: rejection below.
        let stale = nostr::EventBuilder::new(Kind::Custom(KIND_CANVAS as u16), "# stale")
            .custom_created_at(Timestamp::from(now + 2))
            .tags([
                Tag::parse(["h", &channel_uuid_str]).unwrap(),
                Tag::parse(["expected-revision", &first_id_hex]).unwrap(),
            ])
            .sign_with_keys(&author)
            .expect("sign stale canvas");
        let stale_id_bytes = stale.id.as_bytes().to_vec();

        let err =
            match ingest_event_inner(&state, &tracer, &tenant, stale, make_auth(&author)).await {
                Ok(_) => panic!("stale precondition must be rejected, but ingest returned Ok"),
                Err(e) => e,
            };
        assert!(
            matches!(&err, IngestError::CanvasConflict(msg) if msg.starts_with("conflict:")),
            "stale write must return a canvas conflict: rejection; got {:?}",
            err,
        );

        // The losing write must not be persisted.
        let persisted: i64 =
            sqlx::query_scalar("SELECT count(*) FROM events WHERE community_id = $1 AND id = $2")
                .bind(community.as_uuid())
                .bind(stale_id_bytes.as_slice())
                .fetch_one(&pool)
                .await
                .expect("count stale canvas row");
        assert_eq!(persisted, 0, "losing CAS write must not be stored");

        // ── Step 4: untagged write still appends unconditionally ──────────────
        // No expected-revision tag → the event is routed through the generic
        // append path, NOT through insert_canvas_head_checked. It must succeed
        // regardless of the current head state.
        let untagged =
            nostr::EventBuilder::new(Kind::Custom(KIND_CANVAS as u16), "# unconditional")
                .custom_created_at(Timestamp::from(now + 3))
                .tags([Tag::parse(["h", &channel_uuid_str]).unwrap()])
                .sign_with_keys(&author)
                .expect("sign untagged canvas");

        ingest_event_inner(&state, &tracer, &tenant, untagged, make_auth(&author))
            .await
            .expect("untagged canvas write must append unconditionally");
    }

    /// A channel-scoped token gets the same kind 5 rejection for a target it
    /// has no authority over whether that target is missing, soft-deleted
    /// (no live channel), or live in a channel outside the token's scope.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn scoped_token_deletion_rejection_does_not_reveal_target() {
        use buzz_db::channel::{ChannelType, ChannelVisibility};
        use nostr::{Keys, Kind, Tag};

        let db_url = std::env::var("BUZZ_TEST_DATABASE_URL")
            .or_else(|_| std::env::var("DATABASE_URL"))
            .unwrap_or_else(|_| "postgres://buzz:buzz_dev@localhost:5432/buzz".to_string()); // sadscan:disable np.postgres.1
        let pool = sqlx::PgPool::connect(&db_url)
            .await
            .expect("connect test Postgres");
        let state = build_canvas_ingest_state(&db_url, &pool).await;
        let host = format!("scoped-deletion-{}.test", Uuid::new_v4().simple());
        let community = state
            .db
            .ensure_configured_community(buzz_db::Scope::Fleet, &host)
            .await
            .expect("ensure community")
            .id;
        let tenant = TenantContext::resolved(community, &host);
        let tracer: Arc<dyn buzz_conformance::Tracer> = Arc::new(VecTracer::default());

        let author = Keys::generate();
        let sender = Keys::generate();
        let mut channels = Vec::new();
        for creator in [&author, &sender] {
            let channel_id = Uuid::new_v4();
            state
                .db
                .create_channel_with_id(
                    buzz_db::Scope::Channel(community, channel_id),
                    &format!("scoped-deletion-{}", channel_id.simple()),
                    ChannelType::Stream,
                    ChannelVisibility::Open,
                    None,
                    creator.public_key().to_bytes().as_slice(),
                    None,
                )
                .await
                .expect("create test channel");
            channels.push(channel_id);
        }
        let author_auth = || IngestAuth::Http {
            pubkey: author.public_key(),
            scopes: vec![Scope::MessagesWrite],
            auth_method: HttpAuthMethod::Nip98,
            issuer: None,
        };
        let publish = |kind: u16, tags: Vec<Tag>, keys: &Keys| {
            nostr::EventBuilder::new(Kind::Custom(kind), Uuid::new_v4().to_string())
                .tags(tags)
                .sign_with_keys(keys)
                .expect("sign")
        };
        let h = Tag::parse(["h", &channels[0].to_string()]).unwrap();
        let live = publish(9, vec![h.clone()], &author);
        let deleted = publish(9, vec![h.clone()], &author);
        let global = publish(1, vec![], &author);
        let in_scope = publish(9, vec![h], &author);
        for event in [
            live.clone(),
            deleted.clone(),
            global.clone(),
            in_scope.clone(),
        ] {
            ingest_event_inner(&state, &tracer, &tenant, event, author_auth())
                .await
                .expect("store message");
        }
        let delete = |target: &str, keys: &Keys| {
            publish(
                KIND_DELETION as u16,
                vec![Tag::parse(["e", target]).unwrap()],
                keys,
            )
        };
        ingest_event_inner(
            &state,
            &tracer,
            &tenant,
            delete(&deleted.id.to_hex(), &author),
            author_auth(),
        )
        .await
        .expect("soft-delete message");

        let scoped_auth = |keys: &Keys, channel: Uuid| IngestAuth::Nip42 {
            pubkey: keys.public_key(),
            scopes: vec![Scope::MessagesWrite],
            channel_ids: Some(vec![channel]),
            conn_id: Uuid::new_v4(),
            issuer: None,
        };
        // Neither a non-owner nor the author holding a token scoped to the
        // sender's channel may delete; both get the missing-target rejection.
        for keys in [&sender, &author] {
            for target in [
                "a".repeat(64),
                live.id.to_hex(),
                deleted.id.to_hex(),
                global.id.to_hex(),
            ] {
                let auth = scoped_auth(keys, channels[1]);
                match ingest_event_inner(&state, &tracer, &tenant, delete(&target, keys), auth)
                    .await
                {
                    Err(IngestError::Rejected(msg)) => assert_eq!(
                        msg, "invalid: deletion target not found or not deletable by you",
                        "target {target}"
                    ),
                    Err(other) => panic!("target {target}: {other:?}"),
                    Ok(_) => panic!("target {target}: deletion accepted"),
                }
            }
        }
        // Kind 9005 from the author's out-of-scope token, naming the channel
        // the token covers, cannot reveal where the target lives either.
        let redact = |target: &str| {
            publish(
                KIND_NIP29_DELETE_EVENT as u16,
                vec![
                    Tag::parse(["e", target]).unwrap(),
                    Tag::parse(["h", &channels[1].to_string()]).unwrap(),
                ],
                &author,
            )
        };
        for target in ["a".repeat(64), live.id.to_hex(), global.id.to_hex()] {
            match ingest_event_inner(
                &state,
                &tracer,
                &tenant,
                redact(&target),
                scoped_auth(&author, channels[1]),
            )
            .await
            {
                Err(IngestError::Rejected(msg)) => assert_eq!(
                    msg, "invalid: deletion target not found or not deletable by you",
                    "9005 target {target}"
                ),
                Err(other) => panic!("9005 target {target}: {other:?}"),
                Ok(_) => panic!("9005 target {target}: deletion accepted"),
            }
        }
        // A token scoped to the target's channel still deletes.
        ingest_event_inner(
            &state,
            &tracer,
            &tenant,
            delete(&in_scope.id.to_hex(), &author),
            scoped_auth(&author, channels[0]),
        )
        .await
        .expect("in-scope token deletes the author's message");
        // Re-deleting a soft-deleted message stores the deletion in its channel.
        let redeletion = delete(&deleted.id.to_hex(), &author);
        ingest_event_inner(&state, &tracer, &tenant, redeletion.clone(), author_auth())
            .await
            .expect("author re-deletes a soft-deleted message");
        let stored = state
            .db
            .get_event_by_id(
                buzz_db::Scope::Community(community),
                redeletion.id.as_bytes(),
            )
            .await
            .expect("read re-deletion")
            .expect("re-deletion stored");
        assert_eq!(stored.channel_id, Some(channels[0]));
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn subject_cannot_delete_relay_verified_profile() {
        use buzz_core::kind::KIND_VERIFIED_PROFILE;
        use buzz_db::verified_profiles::ProfileAdmission;
        use nostr::Tag;
        let f = ScopedTargetFixture::new("verified-profile-deletion").await;
        let subject = f.author.public_key().to_hex();
        let now = Utc::now();
        let profile = f
            .state
            .db
            .publish_verified_profile(
                buzz_db::Scope::Home(f.tenant.community()),
                ProfileAdmission {
                    community: f.tenant.community(),
                    issuer: "https://issuer.test",
                    pubkey: &subject,
                    issued_at: now,
                    admitted_at: now,
                    display_name: "Alice",
                    username: "alice",
                    full_name: Some("Alice Example"),
                    label: "Example",
                    refresh_seconds: 3600,
                    membership_required: false,
                },
                &f.state.relay_keypair,
            )
            .await
            .unwrap()
            .expect("publish relay-owned profile");
        let auth = || IngestAuth::Http {
            pubkey: f.author.public_key(),
            scopes: vec![Scope::MessagesWrite],
            auth_method: HttpAuthMethod::Nip98,
            issuer: None,
        };
        let deletion = |tag: Tag| {
            EventBuilder::new(Kind::Custom(KIND_DELETION as u16), "")
                .tags([tag])
                .sign_with_keys(&f.author)
                .unwrap()
        };
        let coordinate = |author: String| {
            Tag::parse([
                "a".to_owned(),
                format!("{KIND_VERIFIED_PROFILE}:{author}:{subject}"),
            ])
            .unwrap()
        };
        for tag in [
            Tag::parse(["e", &profile.id.to_hex()]).unwrap(),
            coordinate(profile.pubkey.to_hex()),
            // Even a subject-authored coordinate cannot request deletion of this kind.
            coordinate(subject.clone()),
        ] {
            let event = deletion(tag);
            let id = event.id;
            let result = f.submit(event, auth()).await;
            assert!(
                matches!(&result, Err(IngestError::Rejected(message))
                    if message == "invalid: deletion target not found or not deletable by you"),
                "profile deletion must be denied, got {:?}",
                result.err()
            );
            assert!(f
                .state
                .db
                .get_event_by_id(
                    buzz_db::Scope::Community(f.tenant.community()),
                    id.as_bytes()
                )
                .await
                .unwrap()
                .is_none());
            let stored = f
                .state
                .db
                .get_event_by_id(
                    buzz_db::Scope::Community(f.tenant.community()),
                    profile.id.as_bytes(),
                )
                .await
                .unwrap()
                .expect("profile remains readable");
            assert_eq!(stored.event, profile);
        }

        f.submit(
            deletion(Tag::parse(["e", &f.global.id.to_hex()]).unwrap()),
            auth(),
        )
        .await
        .expect("ordinary author-owned note remains deletable");
        assert!(f
            .state
            .db
            .get_event_by_id(
                buzz_db::Scope::Community(f.tenant.community()),
                f.global.id.as_bytes()
            )
            .await
            .unwrap()
            .is_none());
    }

    /// A community with `author`'s live message in an open channel, an
    /// author global note, and a second open channel for out-of-scope tokens.
    struct ScopedTargetFixture {
        state: Arc<crate::state::AppState>,
        tenant: TenantContext,
        tracer: Arc<dyn buzz_conformance::Tracer>,
        trace: Arc<VecTracer>,
        author: nostr::Keys,
        sender: nostr::Keys,
        target_channel: Uuid,
        other_channel: Uuid,
        live: Event,
        global: Event,
    }

    impl ScopedTargetFixture {
        async fn new(label: &str) -> Self {
            use buzz_db::channel::{ChannelType, ChannelVisibility};
            let state = ingest_state().await;
            let host = format!("{label}-{}.test", Uuid::new_v4().simple());
            let community = state
                .db
                .ensure_configured_community(buzz_db::Scope::Fleet, &host)
                .await
                .expect("ensure community")
                .id;
            let tenant = TenantContext::resolved(community, &host);
            let trace = Arc::new(VecTracer::default());
            let tracer: Arc<dyn buzz_conformance::Tracer> = trace.clone();
            let (author, sender) = (nostr::Keys::generate(), nostr::Keys::generate());
            let mut channels = Vec::new();
            for creator in [&author, &sender] {
                let channel_id = Uuid::new_v4();
                state
                    .db
                    .create_channel_with_id(
                        buzz_db::Scope::Channel(community, channel_id),
                        &format!("{label}-{}", channel_id.simple()),
                        ChannelType::Stream,
                        ChannelVisibility::Open,
                        None,
                        creator.public_key().to_bytes().as_slice(),
                        None,
                    )
                    .await
                    .expect("create test channel");
                channels.push(channel_id);
            }
            let publish = |kind: u16, tags: Vec<nostr::Tag>| {
                EventBuilder::new(Kind::Custom(kind), Uuid::new_v4().to_string())
                    .tags(tags)
                    .sign_with_keys(&author)
                    .expect("sign")
            };
            let live = publish(
                9,
                vec![nostr::Tag::parse(["h", &channels[0].to_string()]).unwrap()],
            );
            let global = publish(1, vec![]);
            for event in [live.clone(), global.clone()] {
                let auth = IngestAuth::Http {
                    pubkey: author.public_key(),
                    scopes: vec![Scope::MessagesWrite],
                    auth_method: HttpAuthMethod::Nip98,
                    issuer: None,
                };
                ingest_event_inner(&state, &tracer, &tenant, event, auth)
                    .await
                    .expect("store target");
            }
            Self {
                state,
                tenant,
                tracer,
                trace,
                author,
                sender,
                target_channel: channels[0],
                other_channel: channels[1],
                live,
                global,
            }
        }

        fn scoped(&self, channel: Uuid) -> IngestAuth {
            IngestAuth::Nip42 {
                pubkey: self.sender.public_key(),
                scopes: vec![Scope::MessagesWrite],
                channel_ids: Some(vec![channel]),
                conn_id: Uuid::new_v4(),
                issuer: None,
            }
        }

        fn sign(&self, kind: u16, tags: Vec<Vec<String>>) -> Event {
            EventBuilder::new(Kind::Custom(kind), "+")
                .tags(tags.into_iter().map(|t| nostr::Tag::parse(t).unwrap()))
                .sign_with_keys(&self.sender)
                .expect("sign")
        }

        async fn submit(
            &self,
            event: Event,
            auth: IngestAuth,
        ) -> Result<IngestResult, IngestError> {
            ingest_event_inner(&self.state, &self.tracer, &self.tenant, event, auth).await
        }
    }

    /// A report sent with a token scoped to another channel answers exactly
    /// like a report on a missing event.
    /// Mutation: drop the `token_channels` check in `reporter_can_read` → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn scoped_token_report_does_not_reveal_target() {
        let f = ScopedTargetFixture::new("scoped-report").await;
        let author = f.author.public_key().to_hex();
        let report = |target: String| {
            f.sign(
                KIND_REPORT as u16,
                vec![
                    vec!["e".into(), target, "spam".into()],
                    vec!["p".into(), author.clone()],
                ],
            )
        };
        for target in ["a".repeat(64), f.live.id.to_hex()] {
            match f
                .submit(report(target.clone()), f.scoped(f.other_channel))
                .await
            {
                Err(IngestError::Rejected(msg)) => {
                    assert_eq!(msg, "invalid: report target event not found", "{target}")
                }
                Err(other) => panic!("target {target}: {other:?}"),
                Ok(_) => panic!("target {target}: accepted"),
            }
        }
        f.submit(report(f.live.id.to_hex()), f.scoped(f.target_channel))
            .await
            .expect("in-scope token reports the message");
    }

    /// A reaction sent with a token scoped to another channel, to a channel
    /// message or to a global note, answers exactly like one to a missing event.
    /// Mutation: drop the `(Some(reason), Some(_))` arm, or map the token
    /// check to its own error → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn scoped_token_reaction_does_not_reveal_target() {
        let f = ScopedTargetFixture::new("scoped-reaction").await;
        let react = |target: String| f.sign(KIND_REACTION as u16, vec![vec!["e".into(), target]]);
        for target in ["a".repeat(64), f.live.id.to_hex(), f.global.id.to_hex()] {
            match f
                .submit(react(target.clone()), f.scoped(f.other_channel))
                .await
            {
                Err(IngestError::Rejected(msg)) => assert_eq!(
                    msg,
                    format!("invalid: {REACTION_TARGET_NOT_FOUND}"),
                    "{target}"
                ),
                Err(other) => panic!("target {target}: {other:?}"),
                Ok(_) => panic!("target {target}: accepted"),
            }
        }
        f.submit(react(f.live.id.to_hex()), f.scoped(f.target_channel))
            .await
            .expect("in-scope token reacts to the message");
    }

    /// A reaction, or a deletion of one, is stored in its target's channel. An
    /// `h` tag naming only another channel is refused like a missing target,
    /// and nothing is stored: such an event would never be delivered, yet it
    /// would use a slot under the channel's history LIMIT. No `h` tag, or the
    /// target's own among them, is accepted, and so is any `h` on a reaction
    /// to a global event. A sender's guess still passes the membership gate
    /// before the refusal, so its cost does not show whether it was right.
    /// Mutations: drop the `h` check → RED; move it before the membership
    /// gate → RED (no AuthCheck for the guess).
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn reaction_and_deletion_h_must_name_the_target_channel() {
        let f = ScopedTargetFixture::new("stray-h").await;
        // The author is a member of the target's channel, so only the h check
        // can refuse its events. Each reaction has its own emoji: a repeated
        // one is a duplicate the relay accepts without storing.
        let send = |keys: &nostr::Keys, kind: u32, content: &str, target_id: &str, h: &[&Uuid]| {
            let mut tags = vec![nostr::Tag::parse(["e", target_id]).unwrap()];
            tags.extend(
                h.iter()
                    .map(|h| nostr::Tag::parse(["h", &h.to_string()]).unwrap()),
            );
            let event = EventBuilder::new(Kind::Custom(kind as u16), content)
                .tags(tags)
                .sign_with_keys(keys)
                .expect("sign");
            let auth = IngestAuth::Nip42 {
                pubkey: keys.public_key(),
                scopes: vec![Scope::MessagesWrite],
                channel_ids: None,
                conn_id: Uuid::new_v4(),
                issuer: None,
            };
            (event.id.to_hex(), f.submit(event, auth))
        };
        let refused = |result: Result<IngestResult, IngestError>, expected: &str| match result {
            Err(IngestError::Rejected(msg)) => assert_eq!(msg, format!("invalid: {expected}")),
            Err(other) => panic!("expected refusal, got {other:?}"),
            Ok(result) => panic!("expected refusal, accepted: {}", result.message),
        };
        async fn stored(f: &ScopedTargetFixture, id: String) -> bool {
            f.state
                .db
                .get_event_by_id_including_deleted_for_event_write(
                    buzz_db::Scope::Community(f.tenant.community()),
                    &hex::decode(id).expect("hex id"),
                )
                .await
                .expect("read event")
                .is_some()
        }
        let (target, other) = (&f.target_channel, &f.other_channel);
        let (live, global) = (f.live.id.to_hex(), f.global.id.to_hex());
        let a = &f.author;

        let (id, result) = send(a, KIND_REACTION, "+", &live, &[other]);
        refused(result.await, REACTION_TARGET_NOT_FOUND);
        assert!(!stored(&f, id).await, "a refused reaction is not stored");
        let (plain, result) = send(a, KIND_REACTION, "+", &live, &[]);
        result.await.expect("a reaction with no h is accepted");
        let (reaction, result) = send(a, KIND_REACTION, "-", &live, &[other, target]);
        result
            .await
            .expect("a reaction with the target's channel among its h tags is accepted");
        send(a, KIND_REACTION, "+", &global, &[other])
            .1
            .await
            .expect("a reaction to a global event keeps any h");

        let (id, result) = send(a, KIND_DELETION, "", &reaction, &[other]);
        refused(
            result.await,
            crate::handlers::side_effects::DELETION_TARGET_DENIED,
        );
        assert!(!stored(&f, id).await, "a refused deletion is not stored");
        send(a, KIND_DELETION, "", &reaction, &[target])
            .1
            .await
            .expect("a deletion whose h names the target's channel is accepted");
        send(a, KIND_DELETION, "", &plain, &[])
            .1
            .await
            .expect("a deletion with no h is accepted");

        // The sender is not a member of the target's channel. Its guess at the
        // wrong channel must still reach the membership gate.
        f.trace.steps.lock().expect("trace lock").clear();
        refused(
            send(&f.sender, KIND_REACTION, "+", &live, &[other]).1.await,
            REACTION_TARGET_NOT_FOUND,
        );
        assert!(
            f.trace
                .steps
                .lock()
                .expect("trace lock")
                .iter()
                .any(|step| matches!(step.action, TraceAction::AuthCheck { .. })),
            "a wrong h must not be refused before the membership gate"
        );

        // In a private channel the sender cannot read, a right guess and a
        // wrong guess both end at the same membership denial.
        let private = Uuid::new_v4();
        f.state
            .db
            .create_channel_with_id(
                buzz_db::Scope::Channel(f.tenant.community(), private),
                &format!("stray-h-private-{}", private.simple()),
                buzz_db::channel::ChannelType::Stream,
                buzz_db::channel::ChannelVisibility::Private,
                None,
                a.public_key().to_bytes().as_slice(),
                None,
            )
            .await
            .expect("create private channel");
        // The direct insert bypasses the membership cache, which still holds
        // the author's snapshot from before this channel existed.
        f.state.invalidate_membership_local(
            f.tenant.community(),
            private,
            &a.public_key().to_bytes(),
        );
        let hidden = EventBuilder::new(Kind::Custom(9), "hidden")
            .tags([nostr::Tag::parse(["h", &private.to_string()]).unwrap()])
            .sign_with_keys(a)
            .expect("sign");
        let auth = IngestAuth::Http {
            pubkey: a.public_key(),
            scopes: vec![Scope::MessagesWrite],
            auth_method: HttpAuthMethod::Nip98,
            issuer: None,
        };
        ingest_event_inner(&f.state, &f.tracer, &f.tenant, hidden.clone(), auth)
            .await
            .expect("store private target");
        let hidden = hidden.id.to_hex();
        for guess in [&private, other] {
            f.trace.steps.lock().expect("trace lock").clear();
            refused(
                send(&f.sender, KIND_REACTION, "+", &hidden, &[guess])
                    .1
                    .await,
                REACTION_TARGET_NOT_FOUND,
            );
            assert!(
                f.trace
                    .steps
                    .lock()
                    .expect("trace lock")
                    .iter()
                    .any(|step| matches!(
                        step.action,
                        TraceAction::AuthCheck {
                            verdict: Verdict::Deny,
                            ..
                        }
                    )),
                "a guess at a private channel must end at the membership denial"
            );
        }
    }

    // ── Owner-aware ban/timeout coverage ─────────────────────────────────────

    /// Fresh community plus an agent owned by `owner` (users.agent_owner_pubkey).
    async fn owned_agent_fixture(
        state: &crate::state::AppState,
        label: &str,
    ) -> (TenantContext, nostr::Keys, nostr::Keys) {
        let host = format!("{label}-{}.test", Uuid::new_v4().simple());
        let community = state
            .db
            .ensure_configured_community(buzz_db::Scope::Fleet, &host)
            .await
            .expect("ensure community")
            .id;
        let (owner, agent) = (nostr::Keys::generate(), nostr::Keys::generate());
        for keys in [&owner, &agent] {
            state
                .db
                .ensure_user(
                    buzz_db::Scope::Home(community),
                    keys.public_key().as_bytes(),
                )
                .await
                .expect("ensure user");
        }
        assert!(state
            .db
            .set_agent_owner(
                buzz_db::Scope::Home(community),
                agent.public_key().as_bytes(),
                owner.public_key().as_bytes(),
            )
            .await
            .expect("set agent owner"));
        (TenantContext::resolved(community, &host), owner, agent)
    }

    async fn ingest_state() -> Arc<crate::state::AppState> {
        let db_url = crate::test_support::database_url();
        let pool = sqlx::PgPool::connect(&db_url)
            .await
            .expect("connect test Postgres");
        build_canvas_ingest_state(&db_url, &pool).await
    }

    /// An owner's timeout reaches its agent, and it is enforced before command
    /// routing: a DM open (a command kind) is refused, while a report and the
    /// restriction-lifting commands stay admitted.
    /// Mutations: gate after command routing, or no owner fold → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn owner_timeout_blocks_agent_dm_open_but_admits_report_and_lift() {
        let state = ingest_state().await;
        let (tenant, owner, agent) = owned_agent_fixture(&state, "owner-timeout").await;
        state
            .db
            .timeout_community_member(
                buzz_db::Scope::Home(tenant.community()),
                owner.public_key().as_bytes(),
                owner.public_key().as_bytes(),
                Utc::now() + chrono::Duration::hours(1),
                None,
            )
            .await
            .expect("timeout owner");

        let dm_open = EventBuilder::new(Kind::Custom(buzz_core::kind::KIND_DM_OPEN as u16), "")
            .tags([nostr::Tag::public_key(owner.public_key())])
            .sign_with_keys(&agent)
            .expect("sign dm open");
        let auth = IngestAuth::Http {
            pubkey: agent.public_key(),
            scopes: vec![Scope::MessagesWrite],
            auth_method: HttpAuthMethod::Nip98,
            issuer: None,
        };
        match ingest_event(&state, &tenant, dm_open, auth).await {
            Err(IngestError::AuthFailed(msg)) => assert!(
                msg.starts_with("restricted: you are timed out until "),
                "got {msg:?}"
            ),
            Err(other) => panic!("timed-out owner's agent must not open a DM, got {other:?}"),
            Ok(_) => panic!("timed-out owner's agent must not open a DM, but it was accepted"),
        }

        for kind in [
            KIND_REPORT,
            buzz_core::kind::KIND_MODERATION_UNBAN,
            buzz_core::kind::KIND_MODERATION_UNTIMEOUT,
        ] {
            enforce_write_restriction(&state, &tenant, kind, &agent.public_key())
                .await
                .unwrap_or_else(|e| panic!("kind {kind} must stay open under timeout: {e:?}"));
        }
        assert!(
            enforce_write_restriction(&state, &tenant, KIND_REACTION, &agent.public_key())
                .await
                .is_err(),
            "ordinary writes stay blocked for the timed-out owner's agent"
        );
    }

    /// A ban exempts nothing — not even a report — and an owner's ban reaches
    /// its agent until the owner is unbanned.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn owner_ban_blocks_every_agent_write_until_unban() {
        let state = ingest_state().await;
        let (tenant, owner, agent) = owned_agent_fixture(&state, "owner-ban").await;
        let owner_bytes = owner.public_key().to_bytes();
        state
            .db
            .ban_community_member(
                buzz_db::Scope::Home(tenant.community()),
                &owner_bytes,
                &owner_bytes,
                None,
                None,
            )
            .await
            .expect("ban owner");

        match enforce_write_restriction(&state, &tenant, KIND_REPORT, &agent.public_key()).await {
            Err(
                err @ IngestError::Ban {
                    refusal: BanRefusal::Banned(crate::handlers::auth::BanSource::Owner),
                    ..
                },
            ) => match err.into_legacy() {
                IngestError::AuthFailed(msg) => {
                    assert_eq!(msg, "blocked: you are banned from this community")
                }
                other => panic!("owner ban must keep its legacy AuthFailed, got {other:?}"),
            },
            other => panic!("banned owner's agent must not report, got {other:?}"),
        }

        state
            .db
            .unban_community_member(
                buzz_db::Scope::Home(tenant.community()),
                &owner_bytes,
                &owner_bytes,
            )
            .await
            .expect("unban owner");
        // As the unban command does: drops the community's rows, the
        // agent's (which carries the owner's ban) included.
        state.invalidate_restrictions_local(tenant.community());
        enforce_write_restriction(&state, &tenant, KIND_REACTION, &agent.public_key())
            .await
            .expect("unbanning the owner restores the agent");
    }

    /// HTTP routes that call `enforce_relay_membership` refuse a banned member
    /// with 403 `blocked:` even on an open relay, and admit once unbanned.
    /// Mutation: drop the ban step from `enforce_relay_membership` → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn relay_membership_step_refuses_banned_member_on_http() {
        let state = ingest_state().await;
        let (tenant, owner, agent) = owned_agent_fixture(&state, "http-ban").await;
        let owner_bytes = owner.public_key().to_bytes();
        state
            .db
            .ban_community_member(
                buzz_db::Scope::Home(tenant.community()),
                &owner_bytes,
                &owner_bytes,
                None,
                None,
            )
            .await
            .expect("ban owner");

        for keys in [&owner, &agent] {
            let crate::api::relay_members::MembershipRefusal::Api(reason, (status, body)) =
                crate::api::relay_members::enforce_relay_membership(
                    &state,
                    &tenant,
                    keys.public_key().as_bytes(),
                    None,
                    None,
                    None,
                )
                .await
                .expect_err("banned principal (or its agent) must be refused")
            else {
                panic!("without a token the relay's own refusal is returned");
            };
            assert_eq!(reason, crate::access::AuthReason::Banned);
            assert_eq!(status, axum::http::StatusCode::FORBIDDEN);
            assert_eq!(
                body.0["error"],
                "blocked: you are banned from this community"
            );
        }

        state
            .db
            .unban_community_member(
                buzz_db::Scope::Home(tenant.community()),
                &owner_bytes,
                &owner_bytes,
            )
            .await
            .expect("unban owner");
        // As the unban command does on its own pod.
        state.invalidate_restrictions_local(tenant.community());
        crate::api::relay_members::enforce_relay_membership(
            &state,
            &tenant,
            owner.public_key().as_bytes(),
            None,
            None,
            None,
        )
        .await
        .expect("unbanned member is admitted");
    }

    /// A closed-relay copy of the ingest state.
    fn closed_relay(state: &Arc<crate::state::AppState>) -> Arc<crate::state::AppState> {
        let mut state = (**state).clone();
        let mut config = (*state.config).clone();
        config.require_relay_membership = true;
        state.config = Arc::new(config);
        Arc::new(state)
    }

    /// A community with a member owner and an agent key with no stored owner.
    async fn token_owner_fixture(
        state: &crate::state::AppState,
        label: &str,
    ) -> (TenantContext, nostr::Keys, nostr::Keys) {
        let host = format!("{label}-{}.test", Uuid::new_v4().simple());
        let community = state
            .db
            .ensure_configured_community(buzz_db::Scope::Fleet, &host)
            .await
            .expect("ensure community")
            .id;
        let (owner, agent) = (nostr::Keys::generate(), nostr::Keys::generate());
        state
            .db
            .add_relay_member(
                buzz_db::Scope::Home(community),
                &owner.public_key().to_hex(),
                "member",
                None,
                &nostr::Keys::generate(),
            )
            .await
            .map(|write| write.outcome)
            .expect("add owner");
        (TenantContext::resolved(community, &host), owner, agent)
    }

    async fn http_membership(
        state: &crate::state::AppState,
        tenant: &TenantContext,
        agent: &nostr::Keys,
        token_owner: Option<nostr::PublicKey>,
    ) -> Result<Option<nostr::PublicKey>, (axum::http::StatusCode, String)> {
        crate::api::relay_members::enforce_relay_membership(
            state,
            tenant,
            agent.public_key().as_bytes(),
            None,
            None,
            token_owner.map(|key| crate::nip_fi_http::TokenOwner { key, grant: None }),
        )
        .await
        .map_err(|refusal| {
            let status = refusal.status();
            let body = match refusal {
                crate::api::relay_members::MembershipRefusal::Api(_, (_, body)) => {
                    body.0["error"].as_str().unwrap_or("").to_owned()
                }
                crate::api::relay_members::MembershipRefusal::NipFi(_, class) => {
                    class.http_body().to_owned()
                }
            };
            (status, body)
        })
    }

    /// A non-member agent is admitted on HTTP through its NIP-FI token owner's
    /// membership, with no NIP-OA, and its stored owner is recorded. Removing
    /// the owner from the community refuses it.
    /// Mutation: drop the token-owner arm of `check_membership` → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn token_owner_membership_admits_non_member_agent_on_http() {
        let state = closed_relay(&ingest_state().await);
        let (tenant, owner, agent) = token_owner_fixture(&state, "token-owner").await;
        assert_eq!(
            http_membership(&state, &tenant, &agent, None).await,
            Err((
                axum::http::StatusCode::FORBIDDEN,
                "relay_membership_required".to_owned()
            ))
        );
        assert_eq!(
            http_membership(&state, &tenant, &agent, Some(owner.public_key())).await,
            Ok(Some(owner.public_key()))
        );
        assert!(state
            .db
            .is_agent_owner(
                buzz_db::Scope::Home(tenant.community()),
                agent.public_key().as_bytes(),
                owner.public_key().as_bytes()
            )
            .await
            .expect("read stored owner"));

        state
            .db
            .remove_relay_member(
                buzz_db::Scope::Home(tenant.community()),
                &owner.public_key().to_hex(),
                &nostr::Keys::generate(),
            )
            .await
            .map(|write| write.outcome)
            .expect("remove owner");
        assert_eq!(
            http_membership(&state, &tenant, &agent, Some(owner.public_key())).await,
            Err((
                axum::http::StatusCode::FORBIDDEN,
                "authorization denied\n".to_owned()
            ))
        );
    }

    /// Recording an agent's owner drops the agent's cached restriction row.
    /// HTTP admission caches the agent's row before it links the token
    /// owner, and only checks bans, so the owner's timeout must still reach
    /// the agent's first write.
    /// Mutation: drop `invalidate_restrictions` from
    /// `disconnect_unowned_agent_clusterwide` → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn owner_link_drops_the_agents_cached_restriction_row() {
        let state = ingest_state().await;
        let (tenant, owner, agent) = token_owner_fixture(&state, "owner-link-timeout").await;
        state
            .db
            .timeout_community_member(
                buzz_db::Scope::Home(tenant.community()),
                owner.public_key().as_bytes(),
                owner.public_key().as_bytes(),
                Utc::now() + chrono::Duration::hours(1),
                None,
            )
            .await
            .expect("timeout owner");

        http_membership(&state, &tenant, &agent, Some(owner.public_key()))
            .await
            .expect("a timeout does not refuse HTTP admission");
        match enforce_write_restriction(&state, &tenant, KIND_REACTION, &agent.public_key()).await {
            Err(IngestError::AuthFailed(msg)) => assert!(
                msg.starts_with("restricted: you are timed out until "),
                "got {msg:?}"
            ),
            other => panic!("a timed-out owner's newly linked agent must not write: {other:?}"),
        }
    }

    /// The token owner's ban reaches an agent that is itself a member, on a
    /// closed and an open relay, with no stored owner link.
    /// Mutation: ignore `token_owner` in `community_ban_outcome` → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn token_owner_ban_refuses_direct_member_agent_on_http() {
        let open = ingest_state().await;
        for state in [closed_relay(&open), open] {
            let (tenant, owner, agent) = token_owner_fixture(&state, "token-owner-ban").await;
            state
                .db
                .add_relay_member(
                    buzz_db::Scope::Home(tenant.community()),
                    &agent.public_key().to_hex(),
                    "member",
                    None,
                    &nostr::Keys::generate(),
                )
                .await
                .map(|write| write.outcome)
                .expect("add agent");
            let owner_bytes = owner.public_key().to_bytes();
            state
                .db
                .ban_community_member(
                    buzz_db::Scope::Home(tenant.community()),
                    &owner_bytes,
                    &owner_bytes,
                    None,
                    None,
                )
                .await
                .expect("ban owner");

            assert_eq!(
                http_membership(&state, &tenant, &agent, None).await,
                Ok(None),
                "control: without the token owner the agent is admitted"
            );
            assert_eq!(
                http_membership(&state, &tenant, &agent, Some(owner.public_key())).await,
                Err((
                    axum::http::StatusCode::FORBIDDEN,
                    "authorization denied\n".to_owned()
                ))
            );
        }
    }

    /// A token owner other than the agent's stored owner is refused on HTTP.
    /// Mutation: treat `OwnerLink::Conflict` as linked → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn token_owner_other_than_stored_owner_is_refused_on_http() {
        let state = closed_relay(&ingest_state().await);
        let (tenant, owner, agent) = token_owner_fixture(&state, "token-owner-conflict").await;
        let prior = nostr::Keys::generate();
        for keys in [&agent, &prior] {
            state
                .db
                .ensure_user(
                    buzz_db::Scope::Home(tenant.community()),
                    keys.public_key().as_bytes(),
                )
                .await
                .expect("ensure user");
        }
        assert!(state
            .db
            .set_agent_owner(
                buzz_db::Scope::Home(tenant.community()),
                agent.public_key().as_bytes(),
                prior.public_key().as_bytes(),
            )
            .await
            .expect("seed prior owner"));

        assert_eq!(
            http_membership(&state, &tenant, &agent, Some(owner.public_key())).await,
            Err((
                axum::http::StatusCode::FORBIDDEN,
                "authorization denied\n".to_owned()
            ))
        );
    }

    /// Revoking a member's live access also closes their agents' sockets, and
    /// no one else's.
    /// Mutation: disconnect only the target pubkey → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn revoke_live_access_closes_owned_agent_sockets() {
        use crate::state::CommunityConnectionControl;
        use tokio_util::sync::CancellationToken;

        let state = ingest_state().await;
        let (tenant, owner, agent) = owned_agent_fixture(&state, "revoke").await;
        let bystander = nostr::Keys::generate();
        let bound = |keys: &nostr::Keys| {
            let control = CommunityConnectionControl::new(CancellationToken::new());
            control.bind_pubkey(keys.public_key().to_bytes());
            let guard = state.community_connections.register(
                Uuid::new_v4(),
                tenant.community(),
                control.clone(),
            );
            (control, guard)
        };
        let (owner_socket, _g1) = bound(&owner);
        let (agent_socket, _g2) = bound(&agent);
        let (bystander_socket, _g3) = bound(&bystander);

        state
            .revoke_live_access(
                &tenant,
                owner.public_key().as_bytes(),
                "test-event",
                "blocked: you are banned from this community",
            )
            .await
            .expect("revoke");

        assert!(owner_socket.cancellation_token().is_cancelled());
        assert!(agent_socket.cancellation_token().is_cancelled());
        assert!(!bystander_socket.cancellation_token().is_cancelled());
    }

    /// Revoking an owner closes the sockets of agents admitted under that
    /// owner even when the owned-agent lookup fails: each socket recorded its
    /// owner at admission, so the disconnect needs no database read. A
    /// bystander's socket stays open. This proves the pod-local match; the
    /// same command reaches other pods over the conn-control channel.
    /// Mutation: match only the principal in the disconnect → the agent's
    /// sockets stay open → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn owner_revoke_closes_recorded_agent_sockets_without_a_lookup() {
        use crate::state::CommunityConnectionControl;
        use sqlx::postgres::PgConnectOptions;
        use tokio_util::sync::CancellationToken;

        // A supported ban writer commits before the users table is taken away:
        // only the subsequent owned-agent lookup fails.
        let db_url = crate::test_support::database_url();
        let admin = sqlx::PgPool::connect(&db_url)
            .await
            .expect("connect test Postgres");
        let schema = format!("revoke_owner_{}", Uuid::new_v4().simple());
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "CREATE SCHEMA {schema}; \
             CREATE TABLE {schema}.users (LIKE public.users INCLUDING ALL); \
             CREATE TABLE {schema}.relay_invites (LIKE public.relay_invites INCLUDING ALL); \
             CREATE TABLE {schema}.community_bans (LIKE public.community_bans INCLUDING ALL); \
             CREATE TABLE {schema}.communities (LIKE public.communities INCLUDING ALL); \
             CREATE TABLE {schema}.scheduled_sends (LIKE public.scheduled_sends INCLUDING ALL);"
        )))
        .execute(&admin)
        .await
        .expect("create schema");
        let options = db_url
            .parse::<PgConnectOptions>()
            .expect("database url")
            .options([("search_path", schema.as_str())]);
        let pool = sqlx::PgPool::connect_with(options)
            .await
            .expect("schema pool");
        let state = build_canvas_ingest_state(&db_url, &pool).await;
        let community = buzz_core::tenant::CommunityId::from_uuid(Uuid::new_v4());
        let tenant = TenantContext::resolved(community, "revoke-owner.test".to_string());
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO {schema}.communities (id, host) VALUES ($1, 'revoke-owner.test')"
        )))
        .bind(community.as_uuid())
        .execute(&admin)
        .await
        .expect("seed admitted community");
        let (owner, agent, bystander) = (
            nostr::Keys::generate(),
            nostr::Keys::generate(),
            nostr::Keys::generate(),
        );
        let bound = |keys: &nostr::Keys, owner: Option<&nostr::Keys>| {
            let control = CommunityConnectionControl::new(CancellationToken::new());
            control.bind_pubkey(keys.public_key().to_bytes());
            if let Some(owner) = owner {
                control.bind_owner(owner.public_key().to_bytes());
            }
            let guard =
                state
                    .community_connections
                    .register(Uuid::new_v4(), community, control.clone());
            (control, guard)
        };
        let (owner_socket, _g1) = bound(&owner, None);
        let (agent_audio, _g2) = bound(&agent, Some(&owner));
        let (bystander_socket, _g3) = bound(&bystander, None);
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let (ctrl, _ctrl_rx) = tokio::sync::mpsc::channel(4);
        let (terminal, _terminal_rx) = tokio::sync::mpsc::channel(1);
        let agent_root = CancellationToken::new();
        let agent_root_id = Uuid::new_v4();
        state.conn_manager.register(
            agent_root_id,
            tx,
            ctrl,
            terminal,
            None,
            agent_root.clone(),
            community,
            std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0)),
            std::sync::Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            3,
            crate::state::CommunityConnectionControl::new(agent_root.clone()),
        );
        state
            .conn_manager
            .set_authenticated_pubkey(agent_root_id, agent.public_key().to_bytes().to_vec());
        state
            .conn_manager
            .set_admitted_owner(agent_root_id, owner.public_key().to_bytes());

        state
            .db
            .ban_community_member(
                buzz_db::Scope::Home(community),
                owner.public_key().as_bytes(),
                bystander.public_key().as_bytes(),
                None,
                None,
            )
            .await
            .expect("ban commits");
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP TABLE {schema}.users")))
            .execute(&admin)
            .await
            .expect("break only the post-commit owner lookup");
        let revoked = state
            .revoke_live_access(
                &tenant,
                owner.public_key().as_bytes(),
                "test-event",
                "blocked: you are banned from this community",
            )
            .await;
        assert!(
            revoked.is_err(),
            "the failed agent lookup is still reported"
        );
        assert!(owner_socket.cancellation_token().is_cancelled());
        assert!(
            agent_audio.cancellation_token().is_cancelled(),
            "the agent's audio socket closes by its recorded owner"
        );
        assert!(
            agent_root.is_cancelled(),
            "the agent's root socket closes by its recorded owner"
        );
        assert!(!bystander_socket.cancellation_token().is_cancelled());
        let _ = sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&admin)
            .await;
    }
}
