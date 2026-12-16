//! Shared application state — Arc-wrapped, shared across all connections.

use buzz_db::Scope;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::Instant;

use axum::body::Bytes;
use axum::extract::ws::{Message as WsMessage, Utf8Bytes as WsUtf8Bytes};
use dashmap::DashMap;
use futures_util::future::{join_all, BoxFuture};
use futures_util::stream::{self, StreamExt};
use tokio::sync::{mpsc, watch, Semaphore};
use tokio::task::JoinHandle;
use tokio::time::Instant as TokioInstant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use buzz_audit::AuditService;
use buzz_auth::{AuthService, CommandReplayGuard, Nip98ReplayGuard};
use buzz_core::tenant::TenantContext;
use buzz_core::CommunityId;
use buzz_db::Db;
use buzz_media::MediaStorage;
use buzz_pubsub::cache_invalidation::CacheInvalidation;
use buzz_pubsub::conn_control::{ConnControl, ScopedConnControl};
use buzz_pubsub::rate_limiter::RedisRateLimiter;
use buzz_pubsub::{PubSubManager, RedisNip98ReplayGuard};
use buzz_search::SearchService;
use buzz_workflow::WorkflowEngine;
use chrono::{DateTime, Utc};

use crate::audio::AudioRoomManager;
use crate::config::Config;
use crate::connection::{ConnectionSubscriptions, RestartClose};
use crate::nip_fi_core::NipFiSession;
use crate::subscription::SubscriptionRegistry;

pub(crate) type ScopedPubkeyKey = (CommunityId, [u8; 32]);

/// Why a community-bound socket is being asked to stop.
///
/// Ordinary lifecycle exits keep using cancellation alone and therefore retain
/// the existing bare-close behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommunityDisconnectReason {
    CommunityArchived,
    CommunityDeleted,
    AuthPolicyUpgraded,
    /// NIP-FI: the connection's proven pubkey was added to the deny set.
    AuthorizationDenied,
    /// The authenticated pubkey lost access to the community (e.g. a ban).
    AccessRevoked,
    /// Root-socket ban or roster removal. Its `OK false` frame carries the
    /// reason, so the close stays bare.
    Removed,
    /// The relay could not re-establish the socket's access decision.
    AuthorizationUnavailable,
}

impl CommunityDisconnectReason {
    /// The access log `close_reason` of a connection this reason closed.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::CommunityArchived => "community_archived",
            Self::CommunityDeleted => "community_deleted",
            Self::AuthPolicyUpgraded => "auth_policy_upgraded",
            Self::AuthorizationDenied => "authorization_denied",
            Self::AuthorizationUnavailable => "authorization_unavailable",
            Self::AccessRevoked => "access_revoked",
            Self::Removed => "removed",
        }
    }

    pub(crate) fn close_message(self) -> WsMessage {
        match self {
            Self::CommunityArchived => WsMessage::Close(Some(axum::extract::ws::CloseFrame {
                code: axum::extract::ws::close_code::POLICY,
                reason: WsUtf8Bytes::from_static("community archived"),
            })),
            Self::CommunityDeleted => WsMessage::Close(Some(axum::extract::ws::CloseFrame {
                code: axum::extract::ws::close_code::POLICY,
                reason: WsUtf8Bytes::from_static("community deleted"),
            })),
            Self::AuthPolicyUpgraded => WsMessage::Close(Some(axum::extract::ws::CloseFrame {
                code: axum::extract::ws::close_code::POLICY,
                reason: WsUtf8Bytes::from_static("community authentication upgraded"),
            })),
            Self::AuthorizationDenied => WsMessage::Close(Some(axum::extract::ws::CloseFrame {
                code: axum::extract::ws::close_code::POLICY,
                reason: WsUtf8Bytes::from_static("authorization denied"),
            })),
            Self::AuthorizationUnavailable => {
                WsMessage::Close(Some(axum::extract::ws::CloseFrame {
                    code: axum::extract::ws::close_code::POLICY,
                    reason: WsUtf8Bytes::from_static("authorization unavailable"),
                }))
            }
            Self::AccessRevoked => WsMessage::Close(Some(axum::extract::ws::CloseFrame {
                code: axum::extract::ws::close_code::POLICY,
                reason: WsUtf8Bytes::from_static("access revoked"),
            })),
            Self::Removed => WsMessage::Close(None),
        }
    }
}

/// Maximum time between authoritative rechecks for live member authorization.
pub const LIVE_AUTHORIZATION_REVALIDATION_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(5);
/// A short database outage may preserve the most recent decision for this long.
pub(crate) const LIVE_AUTHORIZATION_DB_FAILURE_GRACE: std::time::Duration =
    std::time::Duration::from_secs(5);
/// Spread outage-driven closes across scans without extending the 30s budget.
const LIVE_AUTHORIZATION_OUTAGE_JITTER: std::time::Duration = std::time::Duration::from_secs(9);
/// A live session must not keep a stale authorization decision beyond this budget.
pub(crate) const LIVE_AUTHORIZATION_MAX_STALENESS: std::time::Duration =
    std::time::Duration::from_secs(30);
const LIVE_AUTHORIZATION_BATCH_SIZE: usize = 500;
const LIVE_AUTHORIZATION_QUERY_CONCURRENCY: usize = 4;
const LIVE_AUTHORIZATION_QUERY_TIMEOUT: std::time::Duration =
    buzz_db::LIVE_AUTHORIZATION_QUERY_TIMEOUT;
const LIVE_AUTHORIZATION_SCAN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
// Conservative schedule: allow grace and jitter plus a full current/next scan, the
// cadence, and one query deadline. Keep the documented session budget above it.
const LIVE_AUTHORIZATION_WORST_CASE_STALENESS_SECS: u64 = LIVE_AUTHORIZATION_DB_FAILURE_GRACE
    .as_secs()
    + LIVE_AUTHORIZATION_OUTAGE_JITTER.as_secs()
    + LIVE_AUTHORIZATION_REVALIDATION_INTERVAL.as_secs()
    + 2 * LIVE_AUTHORIZATION_SCAN_TIMEOUT.as_secs()
    + LIVE_AUTHORIZATION_QUERY_TIMEOUT.as_secs();
const _: () = assert!(
    LIVE_AUTHORIZATION_WORST_CASE_STALENESS_SECS <= LIVE_AUTHORIZATION_MAX_STALENESS.as_secs()
);
fn live_authorization_failure_grace(connection_id: Uuid) -> std::time::Duration {
    // Connection IDs are server-generated random UUIDs. A stable offset means
    // repeated failures cannot move a session's cutoff or add timers per socket.
    let offset_ms = (connection_id.as_u128() % LIVE_AUTHORIZATION_OUTAGE_JITTER.as_millis()) as u64;
    LIVE_AUTHORIZATION_DB_FAILURE_GRACE + std::time::Duration::from_millis(offset_ms)
}

#[derive(Clone)]
struct LiveAuthorizationRecord {
    pubkey: [u8; 32],
    owner_pubkey: Option<[u8; 32]>,
    owner_was_relay_member_at_admission: bool,
    membership_via_owner: bool,
    membership_via_token_owner: bool,
    route: crate::nip_fi_session::NipFiWsRoute,
    last_checked_at: TokioInstant,
}

/// NIP-42-proven key and the NIP-FI session a socket was admitted under.
#[derive(Clone)]
struct ProvenIdentity {
    pubkey: Vec<u8>,
    nip_fi: Option<NipFiSession>,
}

/// Per-socket lifecycle controls shared by the registry and the writer.
#[derive(Clone)]
pub(crate) struct CommunityConnectionControl {
    cancel: CancellationToken,
    reason_tx: watch::Sender<Option<CommunityDisconnectReason>>,
    /// NIP-42-proven pubkey plus the NIP-FI session it was admitted
    /// under; matched by the registry's `disconnect_nip_fi` scan.  [FI-TRACE-DENY-SET]
    proven_identity: Arc<std::sync::RwLock<Option<ProvenIdentity>>>,
    /// Serializes NIP-FI denial writers across reason-win + terminal enqueue,
    /// and holds the audio terminal-frame sender (root connections leave it `None`).
    terminal_frame_tx: Arc<std::sync::Mutex<Option<mpsc::Sender<WsMessage>>>>,
    /// Pubkey proven by this socket's auth, set once auth succeeds. Sockets
    /// whose pubkey is tracked by [`ConnectionManager`] leave it unset.
    pubkey: Arc<std::sync::OnceLock<[u8; 32]>>,
    /// Owner of an admitted agent; revoking the owner closes this socket.
    owner: Arc<std::sync::OnceLock<[u8; 32]>>,
    /// Owner proven by this session's own NIP-OA `auth` tag, never a stored
    /// link or a NIP-FI token owner; members-only retention reads only this.
    nip_oa_owner: Arc<std::sync::OnceLock<[u8; 32]>>,
    /// Authoritative policy facts for durable per-member revalidation.
    live_authorization: Arc<std::sync::Mutex<Option<LiveAuthorizationRecord>>>,
    /// Shadow-mode observation of this socket; no enforce path reads it.
    nip_fi_shadow: Arc<std::sync::OnceLock<Arc<crate::nip_fi_shadow_session::ShadowSession>>>,
    /// A shadow upgrade would-deny's line, owned by the connection task.
    nip_fi_line: Arc<std::sync::OnceLock<std::sync::Weak<crate::nip_fi_shadow::PendingLine>>>,
    /// An enforced NIP-FI session's labels for its expiry record.
    nip_fi_enforce: Arc<std::sync::OnceLock<crate::nip_fi_shadow::EnforceSession>>,
    /// The upgrade request's configured client-IP header value.
    client_ip: Option<std::net::IpAddr>,
}

impl CommunityConnectionControl {
    fn with_nip_fi<T>(&self, visit: impl FnOnce(&NipFiSession, &[u8]) -> T) -> Option<T> {
        let identity = self.proven_identity.read().ok()?;
        let id = identity.as_ref()?;
        Some(visit(id.nip_fi.as_ref()?, &id.pubkey))
    }

    pub(crate) fn new(cancel: CancellationToken) -> Self {
        let (reason_tx, _reason_rx) = watch::channel(None);
        Self {
            cancel,
            reason_tx,
            proven_identity: Arc::new(std::sync::RwLock::new(None)),
            terminal_frame_tx: Arc::new(std::sync::Mutex::new(None)),
            pubkey: Arc::default(),
            owner: Arc::default(),
            nip_oa_owner: Arc::default(),
            live_authorization: Arc::default(),
            nip_fi_shadow: Arc::default(),
            nip_fi_line: Arc::default(),
            nip_fi_enforce: Arc::default(),
            client_ip: None,
        }
    }

    /// This socket, upgraded by a request whose configured header gave `client_ip`.
    pub(crate) fn with_client_ip(self, client_ip: Option<std::net::IpAddr>) -> Self {
        Self { client_ip, ..self }
    }

    pub(crate) fn client_ip(&self) -> Option<std::net::IpAddr> {
        self.client_ip
    }

    /// Carries the socket's shadow session to its AUTH handler, fenced by
    /// the socket's cancellation so it records nothing once cancelled.
    pub(crate) fn attach_nip_fi_shadow(
        &self,
        session: Option<Arc<crate::nip_fi_shadow_session::ShadowSession>>,
    ) {
        if let Some(session) = session {
            session.fence(self.cancel.clone());
            let _ = self.nip_fi_shadow.set(session);
        }
    }

    /// Attaches the socket's enforced NIP-FI lifecycle.
    pub(crate) fn attach_nip_fi_enforce(&self, session: crate::nip_fi_shadow::EnforceSession) {
        let _ = self.nip_fi_enforce.set(session);
    }

    /// The socket's enforced NIP-FI lifecycle, if it was upgraded under one.
    pub(crate) fn nip_fi_enforce(&self) -> Option<&crate::nip_fi_shadow::EnforceSession> {
        self.nip_fi_enforce.get()
    }

    /// Records a NIP-FI refusal of the pending enforced session.
    pub(crate) fn deny_nip_fi_enforce(&self, deny: crate::nip_fi_shadow::WouldDeny) {
        if let Some(session) = self.nip_fi_enforce() {
            session.deny(deny);
        }
    }

    /// Lets the socket's AUTH write its shadow upgrade would-deny line, which
    /// the connection task owns.
    pub(crate) fn attach_nip_fi_line(&self, line: Option<&Arc<crate::nip_fi_shadow::PendingLine>>) {
        if let Some(line) = line {
            let _ = self.nip_fi_line.set(Arc::downgrade(line));
        }
    }

    /// Writes the socket's shadow upgrade would-deny line, if any, for
    /// `pubkey`, which a NIP-42 AUTH just verified.
    pub(crate) fn prove_nip_fi_line(&self, pubkey: nostr::PublicKey) {
        if let Some(line) = self.nip_fi_line.get().and_then(std::sync::Weak::upgrade) {
            line.prove(pubkey);
        }
    }

    /// Writes the socket's still-unproven shadow upgrade would-deny line as
    /// `absent`; called as the socket's read loop ends, before cleanup.
    pub(crate) fn finish_nip_fi_line(&self) {
        if let Some(line) = self.nip_fi_line.get().and_then(std::sync::Weak::upgrade) {
            line.finish();
        }
    }

    pub(crate) fn nip_fi_shadow(
        &self,
    ) -> Option<&Arc<crate::nip_fi_shadow_session::ShadowSession>> {
        self.nip_fi_shadow.get()
    }

    /// Records the authenticated pubkey so pubkey-scoped disconnects reach this socket.
    pub(crate) fn bind_pubkey(&self, pubkey: [u8; 32]) {
        let _ = self.pubkey.set(pubkey);
    }

    /// Records the admitted agent's owner so revoking the owner reaches this
    /// socket without a database lookup.
    pub(crate) fn bind_owner(&self, owner: [u8; 32]) {
        let _ = self.owner.set(owner);
    }

    /// Record the owner this session proved with a NIP-OA `auth` tag. Bound
    /// before the pubkey, so a scan that sees the pubkey sees this too.
    pub(crate) fn bind_nip_oa_owner(&self, owner: [u8; 32]) {
        let _ = self.nip_oa_owner.set(owner);
    }

    /// Mark the socket admitted after its final authoritative policy check.
    #[allow(clippy::too_many_arguments)] // Captures the distinct admission policy facts.
    pub(crate) fn mark_live_authorized(
        &self,
        pubkey: [u8; 32],
        owner_pubkey: Option<[u8; 32]>,
        owner_was_relay_member_at_admission: bool,
        membership_via_owner: bool,
        membership_via_token_owner: bool,
        route: crate::nip_fi_session::NipFiWsRoute,
        checked_at: TokioInstant,
    ) {
        let mut slot = self
            .live_authorization
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = Some(LiveAuthorizationRecord {
            pubkey,
            owner_pubkey,
            owner_was_relay_member_at_admission,
            membership_via_owner,
            membership_via_token_owner,
            route,
            last_checked_at: checked_at,
        });
    }

    fn live_authorization(&self) -> Option<LiveAuthorizationRecord> {
        self.live_authorization
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn record_live_authorization_check(&self, checked_at: TokioInstant) {
        if self.cancel.is_cancelled() {
            return;
        }
        let mut slot = self
            .live_authorization
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(record) = slot.as_mut() {
            record.last_checked_at = checked_at;
        }
    }

    fn matches_revocation(&self, pubkey: &[u8], unowned_only: bool) -> bool {
        let principal = self.pubkey.get().map(|k| &k[..]) == Some(pubkey);
        match self.owner.get() {
            Some(_) if unowned_only => false,
            Some(owner) => principal || owner[..] == *pubkey,
            None => principal,
        }
    }

    pub(crate) fn cancellation_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    pub(crate) fn disconnect_reason(&self) -> watch::Receiver<Option<CommunityDisconnectReason>> {
        self.reason_tx.subscribe()
    }

    /// Records the NIP-42-proven pubkey and admitting NIP-FI session for this
    /// connection so the registry can close it via `disconnect_nip_fi`.
    pub(crate) fn set_proven_identity(&self, pubkey: Vec<u8>, nip_fi: Option<NipFiSession>) {
        if let Ok(mut slot) = self.proven_identity.write() {
            *slot = Some(ProvenIdentity { pubkey, nip_fi });
        }
    }

    /// The live grant for a virtual audio session, including its role.
    pub(crate) fn virtual_grant(&self) -> Option<crate::nip_fi_virtual_trust::Grant> {
        let identity = self.proven_identity.read().ok()?;
        let identity = identity.as_ref()?;
        crate::nip_fi_virtual_trust::Grant::from_session(
            identity.nip_fi.as_ref()?,
            &identity.pubkey,
        )
    }

    /// Registers the audio terminal-frame sender so `disconnect_nip_fi` can
    /// enqueue the denial payload before cancelling.
    ///
    /// Called by `handle_active_audio_connection` immediately after the terminal
    /// channel is created (before any `check_cancel!` or `send_loop`).  The
    /// sender is optional — root relay connections leave this unset and rely on
    /// the separate `ctrl_tx` path in `ConnectionManager::disconnect_nip_fi`.
    pub(crate) fn set_terminal_frame_sender(&self, tx: mpsc::Sender<WsMessage>) {
        let mut slot = self
            .terminal_frame_tx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = Some(tx);
    }

    /// First-writer-wins `authorization_denied` transition shared by every
    /// NIP-FI denial writer: under the transition lock, publishes
    /// `AuthorizationDenied` only if no reason is set yet or the slot holds the
    /// weak `Removed` claim (which sent no denial of its own), and only the
    /// winner enqueues `route`'s denial frame — on `frame_tx`, else on the
    /// sender registered by `set_terminal_frame_sender`. Every writer therefore
    /// yields the same single frame plus the reason's 1008 close. Does not
    /// cancel. [FI-TRACE-DENIAL-ORACLE]
    /// `enforce` is the NIP-FI end this transition records on the socket's
    /// enforce session, only when it is the socket's winning terminal: a
    /// close another reason or a cancellation already chose records nothing.
    fn publish_authorization_denied(
        &self,
        route: crate::nip_fi_session::NipFiWsRoute,
        frame_tx: Option<&mpsc::Sender<WsMessage>>,
        enforce: fn(&crate::nip_fi_shadow::EnforceSession),
    ) {
        self.publish_nip_fi_denial(
            route,
            buzz_auth::DenialClass::AuthorizationDenied,
            frame_tx,
            enforce,
        );
    }

    fn publish_nip_fi_denial(
        &self,
        route: crate::nip_fi_session::NipFiWsRoute,
        class: buzz_auth::DenialClass,
        frame_tx: Option<&mpsc::Sender<WsMessage>>,
        enforce: fn(&crate::nip_fi_shadow::EnforceSession),
    ) {
        let slot = self
            .terminal_frame_tx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let reason = if class == buzz_auth::DenialClass::AuthorizationUnavailable {
            CommunityDisconnectReason::AuthorizationUnavailable
        } else {
            CommunityDisconnectReason::AuthorizationDenied
        };
        let won = self.reason_tx.send_if_modified(|current| match current {
            None => {
                *current = Some(reason);
                true
            }
            Some(CommunityDisconnectReason::Removed)
                if class == buzz_auth::DenialClass::AuthorizationDenied =>
            {
                *current = Some(reason);
                true
            }
            Some(_) => false,
        });
        if !won {
            return;
        }
        if !self.cancel.is_cancelled() {
            if let Some(session) = self.nip_fi_enforce() {
                enforce(session);
            }
        }
        if let Some(tx) = frame_tx.or(slot.as_ref()) {
            let _ = tx.try_send(crate::nip_fi_session::denial_frame(route, class));
        }
    }

    /// `authorization_denied` decided on the socket itself (key mismatch,
    /// deny-set hit, ban/allowlist/membership refusal, lease expiry): the
    /// shared first-writer-wins transition on `frame_tx`.  Does not cancel;
    /// the caller cancels after this returns.  [FI-TRACE-DENY-SET]
    pub(crate) fn deny_authorization(
        &self,
        frame_tx: &mpsc::Sender<WsMessage>,
        route: crate::nip_fi_session::NipFiWsRoute,
    ) {
        self.publish_authorization_denied(route, Some(frame_tx), |_| {});
    }

    /// The lease deadline's denial: [`Self::deny_authorization`], recording
    /// the enforce session's deadline when it is the winning terminal.
    pub(crate) fn expire_authorization(
        &self,
        frame_tx: &mpsc::Sender<WsMessage>,
        route: crate::nip_fi_session::NipFiWsRoute,
    ) {
        self.publish_authorization_denied(
            route,
            Some(frame_tx),
            crate::nip_fi_shadow::EnforceSession::expire,
        );
    }

    /// Denial transition for `ConnectionManager::disconnect_nip_fi`: the shared
    /// transition on the root connection's `terminal_ctrl_tx` (drained first
    /// by `send_loop` on cancel), then cancels.
    pub(crate) fn manager_disconnect_nip_fi(&self, frame_tx: &mpsc::Sender<WsMessage>) {
        self.manager_disconnect_nip_fi_with_class(
            frame_tx,
            buzz_auth::DenialClass::AuthorizationDenied,
            crate::nip_fi_shadow::EnforceSession::revoke,
        );
    }

    fn manager_disconnect_nip_fi_with_class(
        &self,
        frame_tx: &mpsc::Sender<WsMessage>,
        class: buzz_auth::DenialClass,
        enforce: fn(&crate::nip_fi_shadow::EnforceSession),
    ) {
        self.publish_nip_fi_denial(
            crate::nip_fi_session::NipFiWsRoute::Root,
            class,
            Some(frame_tx),
            enforce,
        );
        self.cancel.cancel();
    }

    /// Audio-route denial transition, used by the registry scan and the audio
    /// handler's own denials: the shared transition on the sender registered
    /// by `set_terminal_frame_sender`, then cancels.
    pub(crate) fn disconnect_nip_fi(&self) {
        self.publish_authorization_denied(
            crate::nip_fi_session::NipFiWsRoute::Audio,
            None,
            crate::nip_fi_shadow::EnforceSession::revoke,
        );
        self.cancel.cancel();
    }

    /// Whether no disconnect has chosen this socket's terminal response yet.
    /// Read under the slot's lock, so it orders against every reason writer:
    /// a login that sees the slot empty commits before any of them.
    pub(crate) fn is_open(&self) -> bool {
        let mut open = false;
        self.reason_tx.send_if_modified(|current| {
            open = current.is_none();
            false
        });
        open
    }

    /// Claims the slot for a ban or removal unless a reason is already set.
    /// The claim is weak: a later NIP-FI denial still takes the slot.
    fn claim_removed(&self) {
        self.reason_tx.send_if_modified(|current| {
            current.is_none() && {
                *current = Some(CommunityDisconnectReason::Removed);
                true
            }
        });
    }

    fn disconnect_community(&self, reason: CommunityDisconnectReason) {
        self.reason_tx.send_replace(Some(reason));
        self.cancel.cancel();
    }

    /// Revoked community access. A NIP-FI socket takes the shared
    /// `authorization_denied` transition, so its client sees the same denial
    /// as any other NIP-FI refusal; an Off-mode socket closes `AccessRevoked`.
    /// Neither overwrites a terminal response already chosen.
    fn disconnect_live_authorization(
        &self,
        route: crate::nip_fi_session::NipFiWsRoute,
        class: buzz_auth::DenialClass,
    ) {
        let nip_fi = self
            .proven_identity
            .read()
            .is_ok_and(|id| id.as_ref().is_some_and(|id| id.nip_fi.is_some()));
        if nip_fi {
            self.publish_nip_fi_denial(route, class, None, |_| {});
        } else {
            let reason = if class == buzz_auth::DenialClass::AuthorizationUnavailable {
                CommunityDisconnectReason::AuthorizationUnavailable
            } else {
                CommunityDisconnectReason::AccessRevoked
            };
            self.reason_tx.send_if_modified(|current| {
                current.is_none() && {
                    *current = Some(reason);
                    true
                }
            });
        }
        self.cancel.cancel();
    }

    fn revoke_access(&self) {
        self.disconnect_live_authorization(
            crate::nip_fi_session::NipFiWsRoute::Audio,
            buzz_auth::DenialClass::AuthorizationDenied,
        );
    }
}

/// Leaves headroom under the process-wide drain deadline for a stalled writer.
const RESTART_CLOSE_ACK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
type SlidingWindowCounter = (u32, Instant);
type ScopedRateLimiter = DashMap<ScopedPubkeyKey, SlidingWindowCounter>;

/// Per-connection entry in the connection manager.
struct ConnEntry {
    tx: mpsc::Sender<WsMessage>,
    /// Control-frame sender, drained ahead of data and before cancel wins in
    /// the send loop. Used to deliver a ban-disconnect frame that must reach
    /// the client before the socket is closed (see [`ConnectionManager::disconnect_pubkey`]).
    ctrl_tx: mpsc::Sender<WsMessage>,
    /// Dedicated one-slot sender for the terminal NIP-FI denial frame, drained
    /// first by `send_loop` on cancel.
    terminal_ctrl_tx: mpsc::Sender<WsMessage>,
    restart_tx: Option<mpsc::Sender<RestartClose>>,
    cancel: CancellationToken,
    /// Community resolved from the connection host at handshake. This is the
    /// receiver-side tenant label fan-out must compare against the event label.
    community_id: CommunityId,
    /// Shared with `ConnectionState` — both direct sends and fan-out
    /// broadcasts track the same consecutive-full counter.
    backpressure_count: Arc<AtomicU8>,
    subscriptions: ConnectionSubscriptions,
    authenticated_pubkey: Arc<std::sync::RwLock<Option<Vec<u8>>>>,
    /// Restriction of the credential that admitted this connection's subscriptions.
    subscription_channel_scope: std::sync::RwLock<Option<Vec<Uuid>>>,
    /// NIP-FI session (issuer and agent owner) the connection was admitted
    /// under.  Written while holding the `authenticated_pubkey` write lock and
    /// read under its read lock, so `disconnect_nip_fi` never sees the pubkey
    /// without its session.
    nip_fi: std::sync::RwLock<Option<NipFiSession>>,
    /// Owner of an admitted agent; revoking the owner closes this socket.
    admitted_owner: std::sync::OnceLock<[u8; 32]>,
    /// Set once AUTH succeeds. The pubkey is bound earlier so revocation can
    /// find a socket mid-admission; online counts and presence read this.
    admitted: AtomicBool,
    grace_limit: u8,
    /// Lifecycle control used by `disconnect_nip_fi` for the denial transition.
    community_control: CommunityConnectionControl,
}

/// Community-scoped lifecycle registry shared by every long-lived socket type.
///
/// A handler registers before durable active-state revalidation. Archival after
/// registration cancels the token; archival before registration is observed by
/// the revalidation. The returned guard removes the entry on every exit path.
pub struct CommunityConnectionRegistry {
    connections: Arc<DashMap<Uuid, (CommunityId, CommunityConnectionControl)>>,
}

impl Default for CommunityConnectionRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl CommunityConnectionRegistry {
    /// Creates an empty lifecycle registry.
    pub fn new() -> Self {
        Self {
            connections: Arc::new(DashMap::new()),
        }
    }

    /// Registers one socket and returns a guard that deregisters it on drop.
    pub(crate) fn register(
        &self,
        connection_id: Uuid,
        community_id: CommunityId,
        control: CommunityConnectionControl,
    ) -> CommunityConnectionGuard {
        self.connections
            .insert(connection_id, (community_id, control));
        CommunityConnectionGuard {
            connection_id,
            connections: Arc::clone(&self.connections),
        }
    }

    /// Disconnects every socket type currently bound to an archived community.
    pub fn disconnect_archived_community(&self, community_id: CommunityId) -> usize {
        self.disconnect_community(community_id, CommunityDisconnectReason::CommunityArchived)
    }

    /// Disconnects every socket type currently bound to a permanently deleted community.
    pub fn disconnect_deleted_community(&self, community_id: CommunityId) -> usize {
        self.disconnect_community(community_id, CommunityDisconnectReason::CommunityDeleted)
    }

    fn disconnect_community(
        &self,
        community_id: CommunityId,
        reason: CommunityDisconnectReason,
    ) -> usize {
        let mut closed = 0;
        for entry in self.connections.iter() {
            if entry.value().0 == community_id {
                entry.value().1.disconnect_community(reason);
                closed += 1;
            }
        }
        closed
    }

    /// Enforced FI admission is attached before registration. Later NIP-42 AUTH
    /// cannot turn a legacy or observed-shadow socket into an FI admission.
    fn disconnect_auth_policy(&self, community_id: CommunityId) -> usize {
        let mut closed = 0;
        for entry in self.connections.iter() {
            let (community, control) = entry.value();
            if *community == community_id
                && control.nip_fi_enforce().is_none()
                && !control.cancel.is_cancelled()
            {
                control.disconnect_community(CommunityDisconnectReason::AuthPolicyUpgraded);
                closed += 1;
            }
        }
        closed
    }

    /// Disconnects every registered socket admitted under NIP-FI `issuer` whose
    /// proven pubkey matches `pubkey`, across all communities.  A same-key
    /// socket admitted under a different issuer (or with no assertion) is not
    /// matched: this issuer's deny entry cannot block it.  [FI-TRACE-DENY-SET]
    ///
    /// Called by the admin disconnect route (`api/nip_fi.rs`) and the cross-pod
    /// apply closure (`apply_nip_fi_disconnect`), each alongside
    /// `ConnectionManager::disconnect_nip_fi` for Nostr relay connections.
    /// A match fires `AuthorizationDenied`, which the send loop turns into a 1008
    /// close frame before the socket shuts down.  Sockets not yet registered with
    /// a proven identity are not matched; admission registers the identity first
    /// and then runs the deny-set check, so such a socket is rejected there.
    ///
    /// Returns the number of connections closed.
    pub fn disconnect_nip_fi(
        &self,
        issuer: &str,
        pubkey: &[u8],
        scope: buzz_auth::DenyScope,
    ) -> usize {
        self.disconnect_nip_fi_where(|session, proven| {
            session.matches(issuer, proven, pubkey, scope)
        })
    }

    /// Visit proven sessions synchronously, releasing registry guards before I/O.
    pub(crate) fn visit_nip_fi_sessions(&self, mut visit: impl FnMut(&NipFiSession, &[u8])) {
        for entry in self.connections.iter() {
            let _ = entry.value().1.with_nip_fi(&mut visit);
        }
    }

    /// The `disconnect_nip_fi` scan for any predicate over a socket's NIP-FI
    /// session and proven key; the same denial transition closes each match.
    pub(crate) fn disconnect_nip_fi_where(
        &self,
        matches: impl Fn(&NipFiSession, &[u8]) -> bool,
    ) -> usize {
        let mut closed = 0;
        for entry in self.connections.iter() {
            if entry.value().1.with_nip_fi(&matches).unwrap_or(false) {
                let control = &entry.value().1;
                control.disconnect_nip_fi();
                closed += 1;
            }
        }
        closed
    }

    /// Disconnects every socket in `community` bound to `pubkey` or admitted
    /// as an agent `pubkey` owns, attributing the close to revoked access.
    /// With `unowned_only`, closes only `pubkey`'s sockets admitted without an
    /// owner. Fenced to `community` like [`ConnectionManager::disconnect_pubkey`].
    pub fn disconnect_pubkey(
        &self,
        community_id: CommunityId,
        pubkey: &[u8],
        unowned_only: bool,
    ) -> usize {
        let mut closed = 0;
        for entry in self.connections.iter() {
            let (community, control) = entry.value();
            if *community == community_id && control.matches_revocation(pubkey, unowned_only) {
                control.revoke_access();
                closed += 1;
            }
        }
        closed
    }

    /// Authenticated principals of this registry's sockets in `community`,
    /// each with its NIP-OA tag-proven owner and token owner. Root sockets
    /// leave these unset.
    fn live_principals(&self, community_id: CommunityId) -> Vec<LivePrincipal> {
        self.connections
            .iter()
            .filter(|entry| entry.value().0 == community_id)
            .filter_map(|entry| {
                let control = &entry.value().1;
                let pubkey = control.pubkey.get()?;
                let token_owner = control
                    .proven_identity
                    .read()
                    .ok()
                    .and_then(|identity| identity.as_ref()?.nip_fi.as_ref()?.owner());
                Some(LivePrincipal {
                    id: *entry.key(),
                    pubkey: pubkey.to_vec(),
                    nip_oa_owner: control.nip_oa_owner.get().copied(),
                    token_owner,
                })
            })
            .collect()
    }

    /// Revokes the access of each listed socket still registered.
    fn revoke_connections(&self, ids: &[Uuid]) -> usize {
        ids.iter()
            .filter_map(|id| self.connections.get(id))
            .map(|entry| entry.value().1.revoke_access())
            .count()
    }

    /// Returns the distinct communities with live sockets on this pod.
    pub fn bound_communities(&self) -> HashSet<CommunityId> {
        self.connections
            .iter()
            .map(|entry| entry.value().0)
            .collect()
    }

    fn live_authorization_sessions(&self) -> Vec<LiveAuthorizationSession> {
        self.connections
            .iter()
            .filter_map(|entry| {
                let (community_id, control) = entry.value();
                if control.cancel.is_cancelled() {
                    return None;
                }
                let record = control.live_authorization()?;
                Some(LiveAuthorizationSession {
                    connection_id: *entry.key(),
                    community_id: *community_id,
                    route: record.route,
                    pubkey: record.pubkey,
                    owner_pubkey: record.owner_pubkey,
                    owner_was_relay_member_at_admission: record.owner_was_relay_member_at_admission,
                    membership_via_owner: record.membership_via_owner,
                    membership_via_token_owner: record.membership_via_token_owner,
                    last_checked_at: record.last_checked_at,
                })
            })
            .collect()
    }

    fn record_live_authorization_check(
        &self,
        community_id: CommunityId,
        connection_id: Uuid,
        checked_at: TokioInstant,
    ) {
        if let Some(entry) = self.connections.get(&connection_id) {
            let (registered_community, control) = entry.value();
            if *registered_community == community_id {
                control.record_live_authorization_check(checked_at);
            }
        }
    }

    fn disconnect_live_authorization(
        &self,
        community_id: CommunityId,
        connection_id: Uuid,
        class: buzz_auth::DenialClass,
    ) -> bool {
        let Some(entry) = self.connections.get(&connection_id) else {
            return false;
        };
        let (registered_community, control) = entry.value();
        if *registered_community != community_id || control.cancel.is_cancelled() {
            return false;
        }
        let Some(record) = control.live_authorization() else {
            return false;
        };
        if record.route != crate::nip_fi_session::NipFiWsRoute::Audio {
            return false;
        }
        control.disconnect_live_authorization(record.route, class);
        true
    }
}

/// Removes a socket lifecycle registration on every handler exit path.
pub struct CommunityConnectionGuard {
    connection_id: Uuid,
    connections: Arc<DashMap<Uuid, (CommunityId, CommunityConnectionControl)>>,
}

impl Drop for CommunityConnectionGuard {
    fn drop(&mut self) {
        self.connections.remove(&self.connection_id);
    }
}

/// Message reported when the one-time Redis bootstrap gate rejects startup.
///
/// Bounded and stable so operators and the boot regression test can match on
/// it without parsing the underlying driver error.
pub const REDIS_BOOTSTRAP_FAILURE: &str = "Redis command path unavailable at startup";

/// Budget for the one-time bootstrap PING. A refused port answers immediately;
/// this only bounds a blackholed address, where hanging forever would be worse
/// than exiting.
const REDIS_BOOTSTRAP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Keep the Redis driver's per-command timeout outside the relay-owned startup
/// budget so [`REDIS_BOOTSTRAP_TIMEOUT`] remains the one authoritative bound.
const REDIS_BOOTSTRAP_DRIVER_TIMEOUT: std::time::Duration =
    REDIS_BOOTSTRAP_TIMEOUT.saturating_mul(2);

/// Proves once, during startup, that the Redis command path this pod will serve
/// from can actually be reached.
///
/// The shared command connection dials lazily and `PubSubManager::new` only
/// allocates channels, so without this nothing in boot ever opened a command
/// connection: a relay came up against a dead Redis, bound its health
/// listener, and — since readiness reports local lifecycle only — advertised
/// ready forever. Binding that listener is a one-way latch, so the check has to
/// happen before it, and it is deliberately a *startup* gate: once serving, a
/// Redis blip is a dependency failure and must never change readiness.
///
/// The PING runs on a one-shot connection to the same URL so its longer driver
/// timeouts never apply to serving traffic; the outer timeout bounds connect,
/// handshake, and PING together.
pub async fn verify_redis_command_path(redis_url: &str) -> anyhow::Result<()> {
    let ping = async {
        #[expect(
            clippy::disallowed_methods,
            reason = "one-shot startup PING with its own driver timeouts, kept off the serving connection"
        )]
        let client = redis::Client::open(redis_url)
            .map_err(|error| anyhow::anyhow!("{REDIS_BOOTSTRAP_FAILURE}: {error}"))?;
        let config = redis::AsyncConnectionConfig::new()
            .set_connection_timeout(Some(REDIS_BOOTSTRAP_DRIVER_TIMEOUT))
            .set_response_timeout(Some(REDIS_BOOTSTRAP_DRIVER_TIMEOUT));
        let mut connection = client
            .get_multiplexed_async_connection_with_config(&config)
            .await
            .map_err(|error| anyhow::anyhow!("{REDIS_BOOTSTRAP_FAILURE}: {error}"))?;
        redis::cmd("PING")
            .query_async::<String>(&mut connection)
            .await
            .map_err(|error| anyhow::anyhow!("{REDIS_BOOTSTRAP_FAILURE}: {error}"))
    };

    match tokio::time::timeout(REDIS_BOOTSTRAP_TIMEOUT, ping).await {
        Err(_) => Err(anyhow::anyhow!(
            "{REDIS_BOOTSTRAP_FAILURE}: no response within {REDIS_BOOTSTRAP_TIMEOUT:?}"
        )),
        Ok(result) => result.map(|_| ()),
    }
}

/// Bounded outcome of the durable community-active check run when a socket is
/// admitted.
///
/// `outcome` is the only dimension. Community, tenant, connection, and error
/// text are request-controlled and deliberately absent from the label set.
#[derive(Debug, Clone, Copy)]
enum AdmissionOutcome {
    Active,
    Inactive,
    CheckError,
}

impl AdmissionOutcome {
    fn label(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Inactive => "inactive",
            Self::CheckError => "check_error",
        }
    }
}

/// The [`Scope::User`] for a pubkey held as bytes.
///
/// Checks only that `pubkey` is 32 bytes and copies them unchanged, so the
/// cache and database keys stay the same. It does not check that the bytes
/// are a valid x-only key; authentication checks signatures before a caller
/// gets here. Other lengths fail with `InvalidData`.
pub(crate) fn user_scope(community: CommunityId, pubkey: &[u8]) -> Result<Scope, buzz_db::DbError> {
    nostr::PublicKey::from_slice(pubkey)
        .map(|pubkey| Scope::User(community, pubkey))
        .map_err(|_| buzz_db::DbError::InvalidData("pubkey is not a valid key".into()))
}

fn record_admission_check(outcome: AdmissionOutcome) {
    metrics::counter!(
        "buzz_community_admission_checks_total",
        "outcome" => outcome.label(),
    )
    .increment(1);
}

/// Registers a socket, durably revalidates its community, then runs it.
///
/// The ordering is the archival admission invariant: archive-before-query is
/// observed by the query, while archive-after-registration sees the token.
///
/// Admission is fail-closed: only an affirmative `Ok(true)` may serve. Both
/// `Ok(false)` and a lookup `Err` cancel, because neither proves this tenant is
/// currently admitted, and `docs/multi-tenant-relay.md` I5
/// (`Inv_AdmissionFence`) grants capability only to an actor *currently*
/// admitted to that community. The two are still told apart in telemetry
/// (`buzz_community_admission_checks_total{outcome}`) so an operator can
/// separate archival from database pressure.
///
/// # Cancellation safety
///
/// `check_active()` is awaited inside a `select!` against the registration's
/// cancellation token. If the token fires while the DB check is in flight
/// (e.g., a stalled DB holds an expired socket open), the check is abandoned,
/// `on_not_run()` is called for terminal-frame drain (if any), and the socket
/// is dropped without ever invoking `run`. This ensures a community deletion
/// or NIP-FI expiry that fires during bootstrap terminates the socket promptly
/// rather than waiting for a stalled DB. [Fix 3 / Carl 3 / F3]
pub(crate) async fn run_registered_community_connection<
    Check,
    CheckFuture,
    Run,
    RunFuture,
    OnNotRun,
    OnNotRunFuture,
>(
    registry: &CommunityConnectionRegistry,
    connection_id: Uuid,
    community_id: CommunityId,
    control: CommunityConnectionControl,
    check_active: Check,
    run: Run,
    on_not_run: OnNotRun,
) where
    Check: FnOnce() -> CheckFuture,
    CheckFuture: Future<Output = Result<bool, buzz_db::DbError>>,
    Run: FnOnce(CommunityConnectionControl) -> RunFuture,
    RunFuture: Future<Output = ()>,
    OnNotRun: FnOnce() -> OnNotRunFuture,
    OnNotRunFuture: Future<Output = ()>,
{
    #[cfg(test)]
    crate::nip_fi_test_hooks::before_community_registration(community_id).await;
    let cancel = control.cancel.clone();
    let _guard = registry.register(connection_id, community_id, control.clone());

    // Race the DB check against the cancellation token so a stalled DB cannot
    // hold an already-expired or already-deleted socket alive indefinitely.
    // Cancellation winning is not an admission outcome, so it records no
    // `buzz_community_admission_checks_total` sample.
    let check_result = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            // Cancellation won — do NOT invoke run; drain terminal frames and
            // close the socket via the caller-supplied on_not_run path so a
            // queued NIP-FI denial is delivered even when bootstrap stalls.
            on_not_run().await;
            return;
        }
        result = check_active() => result,
    };

    match check_result {
        Ok(true) => record_admission_check(AdmissionOutcome::Active),
        Ok(false) => {
            record_admission_check(AdmissionOutcome::Inactive);
            cancel.cancel();
            on_not_run().await;
            return;
        }
        Err(error) => {
            // A lookup failure is not an answer, so it cannot authorize one.
            // Admitting here would begin serving AUTH and REQ for a tenant
            // whose lifecycle is unknown, and the adjacent host-binding seam
            // already refuses on exactly this evidence (see
            // `router::nip11_or_ws_handler`). The client sees an ordinary dial
            // failure and retries.
            record_admission_check(AdmissionOutcome::CheckError);
            tracing::warn!(
                %community_id,
                %error,
                "community active check failed; refusing the socket"
            );
            cancel.cancel();
            on_not_run().await;
            return;
        }
    }
    if cancel.is_cancelled() {
        on_not_run().await;
        return;
    }
    run(control).await;
    cancel.cancel();
}

async fn revalidate_registered_communities<Revalidate, RevalidateFuture>(
    registry: &CommunityConnectionRegistry,
    mut revalidate: Revalidate,
) -> (usize, Vec<(CommunityId, buzz_db::DbError)>)
where
    Revalidate: FnMut(CommunityId) -> RevalidateFuture,
    RevalidateFuture: Future<Output = Result<usize, buzz_db::DbError>>,
{
    let communities = registry.bound_communities();
    let mut closed = 0;
    let mut failures = Vec::new();
    for community_id in communities {
        match revalidate(community_id).await {
            Ok(disconnected) => closed += disconnected,
            Err(error) => failures.push((community_id, error)),
        }
    }
    (closed, failures)
}

/// A live socket's authenticated principal, the owner its own NIP-OA tag
/// proved, and the owner its NIP-FI token asserted, if any.
struct LivePrincipal {
    id: Uuid,
    pubkey: Vec<u8>,
    nip_oa_owner: Option<[u8; 32]>,
    token_owner: Option<[u8; 32]>,
}

/// A serialized fan-out frame as a WebSocket text message.
fn fan_out_text(msg: &Arc<Bytes>) -> WsMessage {
    let text = WsUtf8Bytes::try_from(Bytes::clone(msg.as_ref()))
        .expect("relay fan-out frames are serialized UTF-8 JSON");
    WsMessage::Text(text)
}

type LiveAuthorizationBatchLookup = Arc<
    dyn Fn(
            Vec<buzz_db::LiveAuthorizationTarget>,
        ) -> BoxFuture<'static, buzz_db::Result<Vec<buzz_db::LiveAuthorizationState>>>
        + Send
        + Sync,
>;

#[derive(Debug, Clone, Copy)]
enum LiveAuthorizationFailure {
    Database,
    QueryTimeout,
    IncompleteResult,
    ScanTimeout,
}

impl LiveAuthorizationFailure {
    const fn label(self) -> &'static str {
        match self {
            Self::Database => "database_error",
            Self::QueryTimeout => "query_timeout",
            Self::IncompleteResult => "incomplete_result",
            Self::ScanTimeout => "scan_timeout",
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct LiveAuthorizationRevalidationReport {
    checked_targets: usize,
    failed_targets: usize,
    closed_sessions: usize,
    closed_for_db_failure: usize,
    scan_timed_out: bool,
}

async fn revalidate_live_authorization_sessions(
    registry: &CommunityConnectionRegistry,
    conn_manager: &ConnectionManager,
    require_relay_membership: bool,
    allow_nip_oa_auth: bool,
    cancel: &CancellationToken,
    lookup: LiveAuthorizationBatchLookup,
) -> LiveAuthorizationRevalidationReport {
    let started_at = TokioInstant::now();
    let scan_deadline = started_at + LIVE_AUTHORIZATION_SCAN_TIMEOUT;
    let sessions = registry.live_authorization_sessions();
    metrics::gauge!("buzz_live_authorization_sessions").set(sessions.len() as f64);
    if sessions.is_empty() {
        return LiveAuthorizationRevalidationReport::default();
    }

    let mut sessions_by_target: HashMap<_, Vec<_>> = HashMap::new();
    for session in sessions {
        sessions_by_target
            .entry(buzz_db::LiveAuthorizationTarget {
                community_id: session.community_id,
                pubkey: session.pubkey,
                session_owner_pubkey: session.owner_pubkey,
            })
            .or_default()
            .push(session);
    }
    let mut targets = sessions_by_target.keys().copied().collect::<Vec<_>>();
    targets.sort_by_key(|target| {
        // A stale session that was omitted by a deadline keeps its previous
        // successful check time. Use the oldest socket for each target so a
        // newer sibling cannot keep that authorization behind the same tail.
        // Identity fields make equal-age targets deterministic.
        let oldest_check = sessions_by_target
            .get(target)
            .and_then(|sessions| sessions.iter().map(|session| session.last_checked_at).min())
            .unwrap_or(started_at);
        (
            oldest_check,
            target.community_id,
            target.pubkey,
            target.session_owner_pubkey,
        )
    });
    let batches = targets
        .chunks(LIVE_AUTHORIZATION_BATCH_SIZE)
        .map(|batch| batch.to_vec())
        .collect::<Vec<_>>();

    let mut outcomes = HashMap::with_capacity(targets.len());
    let mut checked_at_by_target = HashMap::with_capacity(targets.len());
    let batch_queries = stream::iter(batches.into_iter().map(|batch| {
        let lookup = Arc::clone(&lookup);
        async move {
            let checked_at = TokioInstant::now();
            let query = lookup(batch.clone());
            let result = tokio::time::timeout(LIVE_AUTHORIZATION_QUERY_TIMEOUT, query).await;
            (batch, checked_at, result)
        }
    }))
    .buffer_unordered(LIVE_AUTHORIZATION_QUERY_CONCURRENCY);
    tokio::pin!(batch_queries);

    let scan_result = tokio::select! {
        biased;
        _ = cancel.cancelled() => return LiveAuthorizationRevalidationReport::default(),
        result = tokio::time::timeout_at(scan_deadline, async {
            while let Some((batch, checked_at, result)) = batch_queries.next().await {
                for target in &batch {
                    checked_at_by_target.insert(*target, checked_at);
                }
                match result {
                    Err(_) => {
                        metrics::counter!(
                            "buzz_live_authorization_batches_total",
                            "outcome" => "query_timeout",
                        )
                        .increment(1);
                        tracing::warn!(
                            batch_size = batch.len(),
                            query_timeout_ms = LIVE_AUTHORIZATION_QUERY_TIMEOUT.as_millis() as u64,
                            "live authorization revalidation database lookup timed out"
                        );
                        for target in batch {
                            outcomes.insert(target, Err(LiveAuthorizationFailure::QueryTimeout));
                        }
                    }
                    Ok(Err(error)) => {
                        let class = error.authorization_failure_class();
                        metrics::counter!(
                            "buzz_live_authorization_batches_total",
                            "outcome" => class,
                        )
                        .increment(1);
                        tracing::warn!(
                            batch_size = batch.len(),
                            error_class = class,
                            "live authorization revalidation database lookup failed"
                        );
                        for target in batch {
                            outcomes.insert(target, Err(LiveAuthorizationFailure::Database));
                        }
                    }
                    Ok(Ok(rows)) => {
                        let requested = batch.iter().copied().collect::<HashSet<_>>();
                        let mut states = HashMap::with_capacity(rows.len());
                        let mut malformed = false;
                        for row in rows {
                            let target = buzz_db::LiveAuthorizationTarget {
                                community_id: row.community_id,
                                pubkey: row.pubkey,
                                session_owner_pubkey: row.session_owner_pubkey,
                            };
                            if !requested.contains(&target)
                                || states.insert(target, row).is_some()
                            {
                                malformed = true;
                                break;
                            }
                        }
                        let complete = !malformed && states.len() == requested.len();
                        for target in batch {
                            let outcome = if complete {
                                states
                                    .remove(&target)
                                    .map(Ok)
                                    .unwrap_or(Err(LiveAuthorizationFailure::IncompleteResult))
                            } else {
                                Err(LiveAuthorizationFailure::IncompleteResult)
                            };
                            outcomes.insert(target, outcome);
                        }
                        if !complete {
                            metrics::counter!(
                                "buzz_live_authorization_batches_total",
                                "outcome" => "incomplete_result",
                            )
                            .increment(1);
                            tracing::error!(
                                batch_size = requested.len(),
                                "live authorization revalidation returned an incomplete or invalid batch"
                            );
                        }
                    }
                }
            }
        }) => result,
    };

    let mut report = LiveAuthorizationRevalidationReport {
        scan_timed_out: scan_result.is_err(),
        ..LiveAuthorizationRevalidationReport::default()
    };
    if report.scan_timed_out {
        metrics::counter!(
            "buzz_live_authorization_batches_total",
            "outcome" => "scan_timeout",
        )
        .increment(1);
        tracing::warn!(
            target_count = targets.len(),
            scan_budget_ms = LIVE_AUTHORIZATION_SCAN_TIMEOUT.as_millis() as u64,
            "live authorization revalidation exceeded its scan budget"
        );
    }
    for target in targets {
        let Some(sessions) = sessions_by_target.get(&target) else {
            continue;
        };
        match outcomes
            .remove(&target)
            .unwrap_or(Err(LiveAuthorizationFailure::ScanTimeout))
        {
            Ok(access) => {
                report.checked_targets += 1;
                let checked_at = checked_at_by_target
                    .get(&target)
                    .copied()
                    .unwrap_or(started_at);
                let mut target_revoked = false;
                for session in sessions {
                    if live_authorization_allowed(
                        session,
                        &access,
                        require_relay_membership,
                        allow_nip_oa_auth,
                    ) {
                        registry.record_live_authorization_check(
                            session.community_id,
                            session.connection_id,
                            checked_at,
                        );
                    } else {
                        let closed = disconnect_live_authorization_session(
                            registry,
                            conn_manager,
                            session,
                            buzz_auth::DenialClass::AuthorizationDenied,
                        );
                        report.closed_sessions += usize::from(closed);
                        target_revoked |= closed;
                    }
                }
                metrics::counter!(
                    "buzz_live_authorization_targets_total",
                    "outcome" => if target_revoked { "revoked" } else { "allowed" },
                )
                .increment(1);
            }
            Err(failure) => {
                report.failed_targets += 1;
                metrics::counter!(
                    "buzz_live_authorization_targets_total",
                    "outcome" => failure.label(),
                )
                .increment(1);
                let now = TokioInstant::now();
                for session in sessions {
                    if now.saturating_duration_since(session.last_checked_at)
                        < live_authorization_failure_grace(session.connection_id)
                    {
                        continue;
                    }
                    let closed = disconnect_live_authorization_session(
                        registry,
                        conn_manager,
                        session,
                        buzz_auth::DenialClass::AuthorizationUnavailable,
                    );
                    report.closed_sessions += usize::from(closed);
                    report.closed_for_db_failure += usize::from(closed);
                }
            }
        }
    }
    metrics::histogram!("buzz_live_authorization_scan_duration_seconds")
        .record(started_at.elapsed().as_secs_f64());
    if report.closed_for_db_failure > 0 {
        metrics::counter!("buzz_live_authorization_fail_closed_sessions_total")
            .increment(report.closed_for_db_failure as u64);
    }
    report
}

fn live_authorization_allowed(
    session: &LiveAuthorizationSession,
    access: &buzz_db::LiveAuthorizationState,
    require_relay_membership: bool,
    allow_nip_oa_auth: bool,
) -> bool {
    // A direct member stays authorized through its own membership. The
    // captured owner's prior membership is only a revocation signal for a
    // later roster removal, never a source of membership for the principal.
    // The first stored owner link also invalidates sockets admitted before
    // that link existed, matching materialize_nip_oa_owner's immediate
    // ownerless-session disconnect when a pod misses its fan-out.
    if session.community_id != access.community_id
        || session.pubkey != access.pubkey
        || session.owner_pubkey != access.session_owner_pubkey
        || (session.owner_pubkey.is_none() && access.agent_owner_pubkey.is_some())
        || (session.membership_via_owner && session.owner_pubkey != access.agent_owner_pubkey)
        || access.banned
        || (session.owner_was_relay_member_at_admission && !access.session_owner_is_relay_member)
    {
        return false;
    }
    if !(require_relay_membership || access.require_relay_membership) || access.relay_member {
        return true;
    }
    session.membership_via_owner
        && (session.membership_via_token_owner || allow_nip_oa_auth)
        && session.owner_pubkey.is_some()
        && access.owner_is_relay_member
}

fn disconnect_live_authorization_session(
    registry: &CommunityConnectionRegistry,
    conn_manager: &ConnectionManager,
    session: &LiveAuthorizationSession,
    class: buzz_auth::DenialClass,
) -> bool {
    match session.route {
        crate::nip_fi_session::NipFiWsRoute::Root => conn_manager.disconnect_live_authorization(
            session.community_id,
            session.connection_id,
            class,
        ),
        crate::nip_fi_session::NipFiWsRoute::Audio => registry.disconnect_live_authorization(
            session.community_id,
            session.connection_id,
            class,
        ),
    }
}

/// Tracks active Nostr WebSocket connections and provides message routing by connection ID.
pub struct ConnectionManager {
    connections: DashMap<Uuid, ConnEntry>,
    /// Admitted connections per (community, authenticated pubkey), so a
    /// disconnect can ask whether the key is still online without scanning
    /// every connection. Kept in step with each entry's `admitted` flag and
    /// `authenticated_pubkey`, which change only under that pubkey's write
    /// lock; a key is removed when its count reaches zero.
    admitted_by_pubkey: DashMap<(CommunityId, Vec<u8>), usize>,
    /// Sticky drain flag set by [`Self::drain_all`]. Registrations that land
    /// after the drain snapshot self-signal, so no upgrade-vs-shutdown
    /// interleaving can produce a connection that misses the restart close.
    draining: AtomicBool,
}

impl ConnEntry {
    fn with_nip_fi<T>(&self, visit: impl FnOnce(&NipFiSession, &[u8]) -> T) -> Option<T> {
        let stored = self.authenticated_pubkey.read().ok()?;
        let proven = stored.as_deref()?;
        let session = self.nip_fi.read().ok()?;
        Some(visit(session.as_ref()?, proven))
    }
}

impl ConnectionManager {
    /// Creates a new, empty connection manager.
    pub fn new() -> Self {
        Self {
            connections: DashMap::new(),
            admitted_by_pubkey: DashMap::new(),
            draining: AtomicBool::new(false),
        }
    }

    /// Registers a connection with its outbound sender, cancellation token,
    /// server-resolved community, shared backpressure counter, mutable
    /// subscription map, and grace limit.
    // Each argument is a distinct per-connection attribute stored verbatim in
    // `ConnEntry`; a params struct would only relocate the same fields.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn register(
        &self,
        conn_id: Uuid,
        tx: mpsc::Sender<WsMessage>,
        ctrl_tx: mpsc::Sender<WsMessage>,
        terminal_ctrl_tx: mpsc::Sender<WsMessage>,
        restart_tx: Option<mpsc::Sender<RestartClose>>,
        cancel: CancellationToken,
        community_id: CommunityId,
        backpressure_count: Arc<AtomicU8>,
        subscriptions: ConnectionSubscriptions,
        grace_limit: u8,
        community_control: CommunityConnectionControl,
    ) {
        let drain_ctrl_tx = ctrl_tx.clone();
        let drain_cancel = cancel.clone();
        self.connections.insert(
            conn_id,
            ConnEntry {
                tx,
                ctrl_tx,
                terminal_ctrl_tx,
                restart_tx,
                cancel,
                community_id,
                backpressure_count,
                subscriptions,
                authenticated_pubkey: Arc::new(std::sync::RwLock::new(None)),
                subscription_channel_scope: std::sync::RwLock::new(None),
                nip_fi: std::sync::RwLock::new(None),
                admitted_owner: std::sync::OnceLock::new(),
                admitted: AtomicBool::new(false),
                grace_limit,
                community_control,
            },
        );
        // Insert-then-check pairs with drain_all's store-then-iterate: either
        // the drain iteration sees this entry, or this check sees the flag.
        // A registration that raced past the snapshot self-signals here, so
        // no connection can outlive graceful shutdown unclosed. A client that
        // arrives mid-shutdown should be closed at once, so the self-signal
        // always uses the immediate control-frame + cancel path regardless of
        // whether jittered drain is enabled — jitter smears the sockets that
        // were already established, not late arrivals.
        if self.draining.load(Ordering::SeqCst) {
            let _ = drain_ctrl_tx.try_send(Self::restart_close_frame());
            drain_cancel.cancel();
        }
    }

    /// Removes a connection from the registry.
    pub fn deregister(&self, conn_id: Uuid) {
        if let Some((_, entry)) = self.connections.remove(&conn_id) {
            let pubkey = entry
                .authenticated_pubkey
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if entry.admitted.load(Ordering::Acquire) {
                self.unindex_admitted(entry.community_id, pubkey.as_deref());
            }
        }
    }

    fn index_admitted(&self, community_id: CommunityId, pubkey: Option<&[u8]>) {
        if let Some(pubkey) = pubkey {
            *self
                .admitted_by_pubkey
                .entry((community_id, pubkey.to_vec()))
                .or_insert(0) += 1;
        }
    }

    fn unindex_admitted(&self, community_id: CommunityId, pubkey: Option<&[u8]>) {
        if let Some(pubkey) = pubkey {
            self.admitted_by_pubkey
                .remove_if_mut(&(community_id, pubkey.to_vec()), |_, count| {
                    *count = count.saturating_sub(1);
                    *count == 0
                });
        }
    }

    /// Record the authenticated pubkey for a connection after NIP-42 succeeds.
    pub fn set_authenticated_pubkey(&self, conn_id: Uuid, pubkey_bytes: Vec<u8>) {
        self.set_authenticated_identity(conn_id, pubkey_bytes, None);
    }

    /// Record the authenticated pubkey and the NIP-FI session it was admitted
    /// under as one unit: the session is written while the pubkey write lock
    /// is held, so a concurrent `disconnect_nip_fi` scan that sees the pubkey
    /// also sees its issuer and owner.  [FI-TRACE-DENY-SET]
    pub(crate) fn set_authenticated_identity(
        &self,
        conn_id: Uuid,
        pubkey_bytes: Vec<u8>,
        nip_fi: Option<NipFiSession>,
    ) {
        if let Some(entry) = self.connections.get(&conn_id) {
            if let Ok(mut slot) = entry.authenticated_pubkey.write() {
                if let Ok(mut session_slot) = entry.nip_fi.write() {
                    *session_slot = nip_fi;
                }
                if entry.admitted.load(Ordering::Acquire) {
                    self.unindex_admitted(entry.community_id, slot.as_deref());
                    self.index_admitted(entry.community_id, Some(&pubkey_bytes));
                }
                *slot = Some(pubkey_bytes);
            }
        }
    }

    /// Record the owner of an agent admitted on `conn_id`, so revoking the
    /// owner closes the socket without a database lookup.
    pub fn set_admitted_owner(&self, conn_id: Uuid, owner: [u8; 32]) {
        if let Some(entry) = self.connections.get(&conn_id) {
            let _ = entry.admitted_owner.set(owner);
        }
    }

    /// Whether `conn_id` is an agent's socket (it was admitted with an owner);
    /// `None` until AUTH has succeeded.
    pub(crate) fn admitted_agent(&self, conn_id: Uuid) -> Option<bool> {
        let entry = self.connections.get(&conn_id)?;
        entry
            .admitted
            .load(Ordering::Acquire)
            .then(|| entry.admitted_owner.get().is_some())
    }

    /// The live grant and handshake community for a virtual root session.
    pub(crate) fn virtual_grant(
        &self,
        conn_id: Uuid,
    ) -> Option<(CommunityId, crate::nip_fi_virtual_trust::Grant)> {
        let entry = self.connections.get(&conn_id)?;
        let proven = entry.authenticated_pubkey.read().ok()?;
        let session = entry.nip_fi.read().ok()?;
        let grant = crate::nip_fi_virtual_trust::Grant::from_session(
            session.as_ref()?,
            proven.as_deref()?,
        )?;
        Some((entry.community_id, grant))
    }

    /// Mark `conn_id` admitted, once AUTH has succeeded.
    pub fn mark_admitted(&self, conn_id: Uuid) {
        if let Some(entry) = self.connections.get(&conn_id) {
            let pubkey = entry
                .authenticated_pubkey
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !entry.admitted.swap(true, Ordering::AcqRel) {
                self.index_admitted(entry.community_id, pubkey.as_deref());
            }
        }
    }

    /// Whether `pubkey_bytes` has an admitted connection in one community on
    /// this pod. Sockets still mid-admission do not count.
    pub fn has_admitted_connection(&self, community_id: CommunityId, pubkey_bytes: &[u8]) -> bool {
        self.admitted_by_pubkey
            .contains_key(&(community_id, pubkey_bytes.to_vec()))
    }

    /// Return live connection IDs authenticated as `pubkey_bytes` in one community.
    ///
    /// The same Nostr key may be connected to multiple communities at once.
    /// Callers use this for tenant-visible cleanup such as presence clearing and
    /// subscription eviction, so a connection in B must not keep A's derived
    /// state alive.
    pub fn connection_ids_for_pubkey_in_community(
        &self,
        community_id: CommunityId,
        pubkey_bytes: &[u8],
    ) -> Vec<Uuid> {
        self.connections
            .iter()
            .filter_map(|entry| {
                let matches = entry.community_id == community_id
                    && entry
                        .authenticated_pubkey
                        .read()
                        .ok()
                        .and_then(|value| {
                            value
                                .as_ref()
                                .map(|stored| stored.as_slice() == pubkey_bytes)
                        })
                        .unwrap_or(false);
                matches.then_some(*entry.key())
            })
            .collect()
    }

    /// Return the authenticated pubkey recorded for a connection, if any.
    pub fn pubkey_for_conn(&self, conn_id: Uuid) -> Option<Vec<u8>> {
        self.connections
            .get(&conn_id)
            .and_then(|entry| entry.authenticated_pubkey.read().ok()?.clone())
    }

    pub(crate) fn set_subscription_channel_scope(&self, id: Uuid, channels: Option<Vec<Uuid>>) {
        if let Some(entry) = self.connections.get(&id) {
            *entry
                .subscription_channel_scope
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = channels;
        }
    }

    pub(crate) fn git_subscription_reader(
        &self,
        id: Uuid,
    ) -> Option<buzz_db::git_visibility::Recipient> {
        let entry = self.connections.get(&id)?;
        let key = entry.authenticated_pubkey.read().ok()?;
        let key = key.as_deref()?.try_into().ok()?;
        let scope = entry.subscription_channel_scope.read().ok()?.clone();
        Some(buzz_db::git_visibility::Recipient {
            id,
            pubkey: key,
            channel_ids: scope,
        })
    }

    /// Cancel a single connection by ID. A no-op if the connection is not
    /// registered (already deregistered or never known).
    pub(crate) fn cancel_conn(&self, conn_id: Uuid) {
        if let Some(entry) = self.connections.get(&conn_id) {
            entry.cancel.cancel();
        }
    }

    /// The outbound data sender and cancellation token of a live connection,
    /// for a frame that must wait for room off the fan-out path.
    pub(crate) fn data_sender(
        &self,
        conn_id: Uuid,
    ) -> Option<(mpsc::Sender<WsMessage>, CancellationToken)> {
        self.connections
            .get(&conn_id)
            .map(|entry| (entry.tx.clone(), entry.cancel.clone()))
    }

    /// Authenticated principals of root sockets in `community`, each with its
    /// NIP-OA tag-proven owner and token owner. Unauthenticated sockets are
    /// skipped.
    fn live_principals(&self, community: CommunityId) -> Vec<LivePrincipal> {
        self.connections
            .iter()
            .filter(|entry| entry.community_id == community)
            .filter_map(|entry| {
                let pubkey = entry.authenticated_pubkey.read().ok()?.clone()?;
                let token_owner = entry
                    .nip_fi
                    .read()
                    .ok()
                    .and_then(|session| session.as_ref()?.owner());
                Some(LivePrincipal {
                    id: *entry.key(),
                    pubkey,
                    nip_oa_owner: entry.community_control.nip_oa_owner.get().copied(),
                    token_owner,
                })
            })
            .collect()
    }

    /// Closes each listed connection still registered, sending `reason` in a
    /// final `OK false` frame first, as [`Self::disconnect_pubkey`] does.
    fn close_connections(&self, ids: &[Uuid], event_id: &str, reason: &str) -> usize {
        let frame = crate::protocol::RelayMessage::ok(event_id, false, reason);
        ids.iter()
            .filter_map(|id| self.connections.get(id))
            .map(|entry| {
                let _ = entry
                    .ctrl_tx
                    .try_send(WsMessage::Text(frame.clone().into()));
                entry.community_control.claim_removed();
                entry.cancel.cancel();
            })
            .count()
    }

    /// Disconnect every live connection authenticated as `pubkey`, or
    /// admitted as an agent `pubkey` owns, **in `community`**, delivering a
    /// final `OK false` frame carrying `reason` before closing.
    ///
    /// Used for live ban enforcement (COMMUNITY_MODERATION_PLAN.md §0 decision
    /// 4): a ban must take effect immediately on existing sessions, not just at
    /// the next auth. The frame is sent on the control channel, which the send
    /// loop drains ahead of both queued data and the biased cancel branch, so
    /// the client learns *why* it was dropped. `event_id` labels the `OK` (the
    /// ban has no triggering client event, so a synthetic all-zero id is used).
    ///
    /// The `community` filter is the tenant fence: one pod holds sockets for
    /// many communities, and the same pubkey may be live in several. A ban in
    /// community A must close only A's sockets, never a session the member holds
    /// in community B ("authority stays inside the tenant fence").
    ///
    /// With `unowned_only`, closes only `pubkey`'s sockets admitted without an
    /// owner (see [`AppState::disconnect_unowned_agent_clusterwide`]).
    ///
    /// Returns the number of connections closed. This is the pod-local half of
    /// live enforcement; cross-pod fan-out publishes the same intent over Redis.
    pub fn disconnect_pubkey(
        &self,
        community: CommunityId,
        pubkey: &[u8],
        event_id: &str,
        reason: &str,
        unowned_only: bool,
    ) -> usize {
        let frame = crate::protocol::RelayMessage::ok(event_id, false, reason);
        let mut closed = 0usize;
        for entry in self.connections.iter() {
            let principal = entry
                .authenticated_pubkey
                .read()
                .is_ok_and(|key| key.as_deref() == Some(pubkey));
            let matches = match entry.admitted_owner.get() {
                Some(_) if unowned_only => false,
                Some(owner) => principal || owner[..] == *pubkey,
                None => principal,
            };
            if entry.community_id != community || !matches {
                continue;
            }
            // Best-effort delivery: a full control buffer still gets the
            // close via cancel below, just without the reason frame.
            let _ = entry
                .ctrl_tx
                .try_send(WsMessage::Text(frame.clone().into()));
            // Claimed before cancel so a login committing concurrently either
            // finds the slot taken or wins and is then closed by this cancel.
            entry.community_control.claim_removed();
            entry.cancel.cancel();
            closed += 1;
        }
        closed
    }

    fn disconnect_live_authorization(
        &self,
        community: CommunityId,
        conn_id: Uuid,
        class: buzz_auth::DenialClass,
    ) -> bool {
        let Some(entry) = self.connections.get(&conn_id) else {
            return false;
        };
        if entry.community_id != community || entry.cancel.is_cancelled() {
            return false;
        }

        let nip_fi = entry.nip_fi.read().is_ok_and(|issuer| issuer.is_some());
        if nip_fi {
            entry
                .community_control
                .manager_disconnect_nip_fi_with_class(&entry.terminal_ctrl_tx, class, |_| {});
        } else {
            entry
                .community_control
                .disconnect_live_authorization(crate::nip_fi_session::NipFiWsRoute::Root, class);
        }
        true
    }

    /// Close all live connections admitted under NIP-FI `issuer` whose proven
    /// pubkey or recorded agent owner equals `pubkey`, **across all
    /// communities**.
    ///
    /// Used by the NIP-FI admin disconnect API: the deny entry is keyed by
    /// `(issuer, pubkey)` and spans every community this relay serves under
    /// that issuer, so the scan is issuer-scoped but not community-fenced.  A
    /// same-key connection admitted under a different issuer (or with no
    /// assertion) is never matched.  [FI-TRACE-DENY-SET]
    ///
    /// Enqueues the `authorization_denied` NOTICE on the dedicated
    /// `terminal_ctrl_tx` channel before cancelling; the send loop drains that
    /// channel first on cancel, so the denial is delivered even when the
    /// ordinary control buffer is full.
    ///
    /// Returns the number of connections closed.
    pub fn disconnect_nip_fi(
        &self,
        issuer: &str,
        pubkey: &[u8],
        scope: buzz_auth::DenyScope,
    ) -> usize {
        self.disconnect_nip_fi_where(|session, proven| {
            session.matches(issuer, proven, pubkey, scope)
        })
    }

    /// Visit proven sessions synchronously, releasing registry guards before I/O.
    pub(crate) fn visit_nip_fi_sessions(&self, mut visit: impl FnMut(&NipFiSession, &[u8])) {
        for entry in self.connections.iter() {
            let _ = entry.with_nip_fi(&mut visit);
        }
    }

    /// Disconnects a single connection `conn_id` through the NIP-FI denial
    /// transition (enqueuing the denial NOTICE and Policy close, then
    /// cancelling the socket).
    pub(crate) fn disconnect_nip_fi_conn(&self, conn_id: Uuid) -> bool {
        let Some(entry) = self.connections.get(&conn_id) else {
            return false;
        };
        entry
            .community_control
            .manager_disconnect_nip_fi(&entry.terminal_ctrl_tx);
        true
    }

    /// The `disconnect_nip_fi` scan for any predicate over a connection's
    /// NIP-FI session and proven key; the same denial transition closes each
    /// match.
    pub(crate) fn disconnect_nip_fi_where(
        &self,
        matches: impl Fn(&NipFiSession, &[u8]) -> bool,
    ) -> usize {
        let mut closed = 0usize;
        for entry in self.connections.iter() {
            if entry.with_nip_fi(&matches).unwrap_or(false) {
                // Winner-only enqueue on the terminal channel, then cancel.
                entry
                    .community_control
                    .manager_disconnect_nip_fi(&entry.terminal_ctrl_tx);
                closed += 1;
            }
        }
        closed
    }

    /// Closes every live connection with a `1012 Service Restart` close frame.
    ///
    /// This is the original, all-at-once drain, retained as the default path
    /// (`BUZZ_DRAIN_JITTER_MS` unset or `0`). It is synchronous and returns as
    /// soon as every close is queued and every connection cancelled, so the
    /// caller's hard-drain timeout backstops delivery unchanged.
    ///
    /// Called when graceful shutdown starts draining. Without this, upgraded
    /// WebSocket connections outlive the axum listener drain: clients ride the
    /// dying pod until the forced exit and then learn about the restart from a
    /// TCP reset (or, on an abrupt kill, from up to 60s of stall-watchdog
    /// silence). The explicit close frame tells them to reconnect immediately
    /// — and that the disconnect is a restart, not a policy action.
    ///
    /// Uses the "queue frame on ctrl, then cancel" idiom (see
    /// [`ConnectionManager::disconnect_pubkey`]): the send loop drains queued
    /// control frames — including this close — before its cancel branch closes
    /// the socket. Best-effort: a full control buffer still gets the close via
    /// cancel, just without the restart code.
    ///
    /// Returns the number of connections signalled.
    pub fn drain_all(&self) -> usize {
        // Store-then-iterate pairs with register's insert-then-check: a
        // registration that misses this iteration observes the flag and
        // self-signals instead. The flag is sticky — drain is one-way.
        self.draining.store(true, Ordering::SeqCst);
        let frame = Self::restart_close_frame();
        let mut closed = 0usize;
        for entry in self.connections.iter() {
            let _ = entry.ctrl_tx.try_send(frame.clone());
            entry.cancel.cancel();
            closed += 1;
        }
        closed
    }

    /// Closes every live connection with a `1012 Service Restart` frame,
    /// spreading closes across `[1, jitter_ms]`.
    ///
    /// This is the jittered drain, used only when `BUZZ_DRAIN_JITTER_MS > 0`.
    /// It is kept deliberately separate from [`Self::drain_all`] so that the
    /// default (jitter-off) shutdown path is byte-for-byte the previously
    /// shipped behavior; the new close-acknowledgement machinery only runs when
    /// jitter is explicitly enabled. Once the jittered path is proven in
    /// production for all cases, the two can be unified and the old one dropped.
    ///
    /// A pod under a rolling deploy can hold thousands of WebSocket sessions.
    /// Closing them simultaneously ([`Self::drain_all`]) makes every client
    /// reconnect at the same moment — a thundering herd that drives the DB
    /// pool-timeout bursts observed on each roll. Delaying each connection's
    /// close by an independent uniform random offset in `[1, jitter_ms]`
    /// smears the reconnects across the window while keeping the well-attributed
    /// 1012 close.
    ///
    /// Each delayed close is delivered over the connection's dedicated
    /// [`RestartClose`] channel: the writer flushes the 1012 frame and
    /// acknowledges the flush, so drain waits for confirmed delivery (up to
    /// [`RESTART_CLOSE_ACK_TIMEOUT`]) rather than assuming it. If the channel is
    /// full/closed or the ack times out, drain falls back to cancellation.
    ///
    /// The sticky drain flag is set before the first await, preserving
    /// [`Self::drain_all`]'s shutdown-boundary race guarantee: a registration
    /// that lands after the snapshot self-signals immediately (no jitter — a
    /// client arriving mid-shutdown should be closed at once). The returned
    /// future owns every delayed close, so the caller must await it before the
    /// relay runtime is allowed to stop.
    ///
    /// Returns the number of connections signalled.
    pub async fn drain_all_jittered(&self, jitter_ms: u64) -> usize {
        // Store-then-snapshot pairs with register's insert-then-check: either
        // the snapshot captures a registration, or it observes the sticky flag
        // and self-signals immediately.
        self.draining.store(true, Ordering::SeqCst);
        let jitter_ms = jitter_ms.max(1);
        let pending: Vec<_> = self
            .connections
            .iter()
            .map(|entry| {
                let ctrl_tx = entry.ctrl_tx.clone();
                let restart_tx = entry.restart_tx.clone();
                let cancel = entry.cancel.clone();
                let delay_ms = 1 + rand::random::<u64>() % jitter_ms;
                async move {
                    tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                    let Some(restart_tx) = restart_tx else {
                        // Unit-only registrations do not own a writer task.
                        let _ = ctrl_tx.try_send(Self::restart_close_frame());
                        cancel.cancel();
                        return;
                    };
                    let (flushed_tx, flushed_rx) = tokio::sync::oneshot::channel();
                    if restart_tx
                        .try_send(RestartClose {
                            flushed: flushed_tx,
                        })
                        .is_err()
                    {
                        cancel.cancel();
                        return;
                    }
                    let flushed = tokio::time::timeout(RESTART_CLOSE_ACK_TIMEOUT, flushed_rx).await;
                    if !matches!(flushed, Ok(Ok(true))) {
                        cancel.cancel();
                    }
                }
            })
            .collect();
        let count = pending.len();
        join_all(pending).await;
        count
    }

    /// The WS close frame announcing a graceful restart: 1012 Service Restart.
    fn restart_close_frame() -> WsMessage {
        WsMessage::Close(Some(axum::extract::ws::CloseFrame {
            code: axum::extract::ws::close_code::RESTART,
            reason: axum::extract::ws::Utf8Bytes::from_static("relay restarting"),
        }))
    }

    /// Return the server-resolved community that the connection's host bound to.
    pub fn community_for_conn(&self, conn_id: Uuid) -> Option<CommunityId> {
        self.connections
            .get(&conn_id)
            .map(|entry| entry.community_id)
    }

    /// Return the subscription map for a connection, if it is still live.
    pub fn subscriptions_for(&self, conn_id: Uuid) -> Option<ConnectionSubscriptions> {
        self.connections
            .get(&conn_id)
            .map(|entry| Arc::clone(&entry.subscriptions))
    }

    /// Snapshot the number of live WebSocket connections per community.
    ///
    /// Returns a map from community UUID to connection count. Used by the
    /// usage poller; snapshotting avoids per-community gauge drift from
    /// mismatched inc/dec across async boundaries.
    pub fn per_community_ws_connections(&self) -> HashMap<CommunityId, u64> {
        let mut counts: HashMap<CommunityId, u64> = HashMap::new();
        for entry in self.connections.iter() {
            *counts.entry(entry.community_id).or_default() += 1;
        }
        counts
    }

    /// Snapshot the number of distinct authenticated pubkeys online per community.
    ///
    /// A pubkey connected to multiple pods will be counted once per pod — the
    /// dashboard sums across pods, so per-pod partial counts are correct.
    /// A pubkey connected twice on the same pod is counted once (distinct set).
    pub fn per_community_users_online(&self) -> HashMap<CommunityId, u64> {
        // community_id → set of pubkey bytes
        let mut seen: HashMap<CommunityId, HashSet<Vec<u8>>> = HashMap::new();
        for entry in self.connections.iter() {
            if !entry.admitted.load(Ordering::Acquire) {
                continue;
            }
            if let Ok(lock) = entry.authenticated_pubkey.read() {
                if let Some(pk) = lock.as_ref() {
                    seen.entry(entry.community_id)
                        .or_default()
                        .insert(pk.clone());
                }
            }
        }
        seen.into_iter()
            .map(|(cid, set)| (cid, set.len() as u64))
            .collect()
    }

    /// Return the authenticated pubkey for a connection, if any.
    pub fn pubkey_for(&self, conn_id: Uuid) -> Option<Vec<u8>> {
        self.connections
            .get(&conn_id)
            .and_then(|entry| entry.authenticated_pubkey.read().ok()?.clone())
    }

    /// Sends a text message to the given connection.
    ///
    /// Returns `false` if the connection is gone or the buffer is full.
    /// On sustained backpressure (>grace_limit consecutive full buffers),
    /// cancels the connection. Transient stalls get a warning only.
    pub fn send_to(&self, conn_id: Uuid, msg: String) -> bool {
        self.try_send_ws_message(conn_id, WsMessage::Text(msg.into()))
    }

    /// Sends an already-serialized UTF-8 text payload to the given connection.
    ///
    /// The shared `Bytes` payload is cloned into the outbound WS message without
    /// copying the frame body. Callers must only pass valid UTF-8 bytes.
    pub fn send_to_text_bytes(&self, conn_id: Uuid, msg: Arc<Bytes>) -> bool {
        self.try_send_ws_message(conn_id, fan_out_text(&msg))
    }

    /// [`Self::send_to_text_bytes`] for a frame whose loss is handled by its
    /// own subscription close rather than the connection's slow-client grace:
    /// a full buffer neither counts toward nor trips the grace limit.
    pub fn try_send_text_bytes_outside_grace(
        &self,
        conn_id: Uuid,
        msg: Arc<Bytes>,
    ) -> crate::subscription::FrameSend {
        use crate::subscription::FrameSend;
        let Some(entry) = self.connections.get(&conn_id) else {
            return FrameSend::Closed;
        };
        match entry.tx.try_send(fan_out_text(&msg)) {
            Ok(()) => {
                entry.backpressure_count.store(0, Ordering::Relaxed);
                FrameSend::Queued
            }
            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => FrameSend::Full,
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => FrameSend::Closed,
        }
    }

    fn try_send_ws_message(&self, conn_id: Uuid, msg: WsMessage) -> bool {
        if let Some(entry) = self.connections.get(&conn_id) {
            let conn = entry.value();
            match conn.tx.try_send(msg) {
                Ok(_) => {
                    conn.backpressure_count.store(0, Ordering::Relaxed);
                    true
                }
                Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                    let count = conn.backpressure_count.fetch_add(1, Ordering::Relaxed) + 1;
                    if count >= conn.grace_limit {
                        tracing::warn!(conn_id = %conn_id, count, "fan-out: sustained backpressure — cancelling slow client");
                        metrics::counter!("buzz_ws_backpressure_disconnects_total").increment(1);
                        conn.cancel.cancel();
                    } else {
                        tracing::warn!(conn_id = %conn_id, count, grace = conn.grace_limit, "fan-out: send buffer full — grace {count}/{}", conn.grace_limit);
                    }
                    false
                }
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                    tracing::debug!(conn_id = %conn_id, "fan-out: send channel closed");
                    false
                }
            }
        } else {
            false
        }
    }
}

impl Default for ConnectionManager {
    fn default() -> Self {
        Self::new()
    }
}

/// How long a pod uses a community's cached open set after the database read
/// that produced it began (its connection checkout, see [`buzz_db::ReadAt`]).
/// Cross-pod invalidation is best-effort, so this bounds how long a channel
/// that left the open set elsewhere stays granted here.
pub const OPEN_CHANNELS_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(1);

/// How long a pod uses a reader's cached member channels after the database
/// read that produced them began (its connection checkout). Every membership
/// write drops the reader's entry on every pod, so this bounds only a pod
/// that misses that best-effort notification.
pub const MEMBER_CHANNELS_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(10);

/// How long a pod serves a cached ban/timeout row after the database read
/// that produced it began, at its connection checkout (see
/// [`AppState::restriction_cache`]). Every restriction write drops the
/// community's entries on every pod ([`AppState::invalidate_restrictions`]),
/// so this bounds only a pod that misses that best-effort notification.
pub const RESTRICTION_CACHE_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(10);

/// How long a pod serves a cached host → community mapping after the
/// database read that produced it began, at its connection checkout (see
/// [`AppState::tenant_host_cache`]).
pub const TENANT_HOST_CACHE_MAX_AGE: std::time::Duration =
    buzz_db::community_auth::POLICY_LEASE_MAX_AGE;

/// How long a cache miss waits for a shared read's statement, beyond the
/// writer pool's acquire timeout that its holder may spend waiting for a
/// connection (see [`crate::shared_reads::SharedReads::new`]). A holder still
/// waiting for a connection either gets one or times out within the acquire
/// timeout, so only a statement that runs longer than this makes waiters
/// give up and read on their own.
pub const SHARED_READ_STATEMENT_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

/// A community's listed open channels and when the read that listed them
/// checked out its connection.
#[derive(Debug)]
pub struct OpenChannels {
    /// The community's listed open channel IDs of legacy types.
    pub ids: Vec<Uuid>,
    /// The community's listed open channels of other types, with their type.
    pub named_only: Vec<(Uuid, String)>,
    /// When the database read that listed them checked out its connection.
    pub read_at: Instant,
}

/// A reader's member channels and when the read that listed them checked out
/// its connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberChannels {
    /// The channels, split into legacy and named-only types.
    pub set: Arc<buzz_db::channel_members::ChannelSet>,
    /// When the database read that listed them checked out its connection.
    pub read_at: Instant,
}

/// A reader's channel access from the two access caches. See
/// [`AppState::get_channel_access_cached`].
#[derive(Debug, Clone, Default)]
pub struct ChannelAccess {
    /// The implicit channel set, as from
    /// [`AppState::get_accessible_channel_ids_cached`].
    pub implicit: Vec<Uuid>,
    member: Arc<buzz_db::channel_members::ChannelSet>,
    open: Option<Arc<OpenChannels>>,
    /// Whether this request read the member half itself, after it arrived,
    /// rather than taking a cached entry.
    member_read: bool,
}

impl ChannelAccess {
    /// The reader's channels of non-legacy types that it is a member of or
    /// that are open and listed, with their type. A channel in both halves
    /// appears twice. This is the part of
    /// [`buzz_db::channel_members::get_readable_named_only_channels`] that
    /// does not depend on which channels a request names, so a request that
    /// names only these needs no other access read.
    pub fn named_only(&self) -> impl Iterator<Item = &(Uuid, String)> + '_ {
        self.member
            .named_only
            .iter()
            .chain(self.open.iter().flat_map(|open| open.named_only.iter()))
    }
}

/// Minimum spacing between live thread-summary emits for one thread root on
/// one relay pod. See [`AppState::thread_summary_refresh`].
pub const THREAD_SUMMARY_REFRESH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// Upper bound on one live thread-summary refresh (DB read, Redis publish,
/// local fan-out). A hung refresh is abandoned so its root keeps emitting.
pub const THREAD_SUMMARY_REFRESH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Shared application state, cloned cheaply via inner `Arc` fields.
#[derive(Clone)]
pub struct AppState {
    /// Relay configuration.
    pub config: Arc<Config>,
    /// Database connection pool.
    pub db: Db,
    /// Redis pool for readiness health checks.
    pub redis_pool: buzz_pubsub::RedisConnection,
    /// Audit event service, absent when audit logging is disabled.
    pub audit: Option<Arc<AuditService>>,
    /// Pub/sub manager for broadcasting events to subscribers.
    pub pubsub: Arc<PubSubManager>,
    /// Authentication service.
    pub auth: Arc<AuthService>,
    /// Full-text search service.
    pub search: Arc<SearchService>,
    /// Bridge searches in flight per user (see `api::bridge::search_slots`).
    pub(crate) search_slots: Arc<crate::api::bridge::search_slots::SearchSlots>,
    /// Registry of active client subscriptions.
    pub sub_registry: Arc<SubscriptionRegistry>,
    /// Live NIP-AR syncs this node serves.
    pub artifact_syncs: Arc<crate::handlers::artifact_sync::ArtifactSyncs>,
    /// Registry of active WebSocket connections.
    pub conn_manager: Arc<ConnectionManager>,
    /// Lifecycle cancellation for every long-lived socket, including huddle audio.
    pub community_connections: Arc<CommunityConnectionRegistry>,
    /// Stops periodic community and live-authorization revalidation at shutdown.
    pub community_revalidator_cancel: CancellationToken,
    /// Cancels push claims and in-flight delivery on process shutdown.
    pub push_cancel: CancellationToken,
    /// Cancels the NIP-SL scheduled-send release leader on graceful shutdown so
    /// in-flight releases finish `commit() + deliver()` and the session lock is
    /// released immediately instead of being held through drain.
    pub scheduled_release_cancel: CancellationToken,
    /// In-process wake signal for the scheduled-send release leader on this pod.
    pub scheduled_release_wake: Arc<tokio::sync::Notify>,
    /// Per-process monotonic-to-Postgres `clock_timestamp()` calibration anchor
    /// refreshed every 60 s when NIP-FI deferred actions are enabled, freezing
    /// session admission times at WS upgrade / HTTP admission with <= 70 ms
    /// constant early bias instead of growing with session age.
    storage_clock_anchor:
        Arc<std::sync::RwLock<Option<buzz_db::scheduled_send::StorageClockAnchor>>>,
    /// Test/telemetry counter for archive disconnect publication attempts.
    pub community_disconnect_publish_attempts: Arc<AtomicU64>,
    /// Semaphore limiting total concurrent connections.
    pub conn_semaphore: Arc<Semaphore>,
    /// Semaphore limiting concurrent message handler tasks.
    pub handler_semaphore: Arc<Semaphore>,
    /// Cap on NIP-42 AUTH frames past signature verification and into their
    /// database checks at once. Unbounded until an operator sets a limit
    /// through the `buzz.relay.concurrency.auth` flag (see
    /// [`crate::concurrency_limits`]).
    pub auth_gate: buzz_db::ConcurrencyGate,
    /// Semaphore limiting concurrent git subprocess operations across
    /// the whole relay. Bounds resource use; **not** writer
    /// serialization — that's the CAS at the manifest pointer (spec
    /// §Push step 7, `Inv_NoFork`).
    pub git_semaphore: Arc<Semaphore>,
    /// Semaphore limiting concurrent media upload parsing/transcoding work.
    pub media_upload_semaphore: Arc<Semaphore>,

    /// Workflow engine for background processing.
    pub workflow_engine: Arc<WorkflowEngine>,
    /// Relay signing keypair — used to sign system messages (kind 40099).
    pub relay_keypair: nostr::Keys,
    /// Process-local generation advertised for non-mesh huddle liveness.
    ///
    /// A fresh value on every relay start lets desktop clients retire persisted
    /// admissions when an in-memory audio room is recreated at the same roster
    /// revision after a restart. Mesh rooms use their Redis-fenced generation.
    pub huddle_liveness_generation: Uuid,

    /// Recently-published event IDs for local-echo deduplication, keyed by
    /// `(community_id, event_id)`. Events fanned out in-process are added here;
    /// the Redis subscriber consumer skips them to avoid double delivery.
    ///
    /// The community is part of the key because the same Nostr event id can
    /// legitimately exist in two communities (channel-less events, and
    /// same-channel-UUID/same-`h` events across tenants). Keying on the bare id
    /// would let a local publish in community A suppress delivery of a distinct
    /// event with the same id arriving via Redis for community B — a
    /// cross-community non-interference violation. Entries expire after 60
    /// seconds via moka's TTL eviction — bounded regardless of subscriber health.
    pub local_event_ids: Arc<moka::sync::Cache<(CommunityId, [u8; 32]), ()>>,
    /// The echo record for the addressed topics, kept apart from
    /// [`Self::local_event_ids`]: one event is published to its channel's
    /// topic and to an addressed topic, and each of the two echoes must be
    /// suppressed on its own. A shared record would let the first echo consume
    /// the mark and hand the second to local subscribers again.
    pub(crate) local_addressed_event_ids: Arc<moka::sync::Cache<(CommunityId, [u8; 32]), ()>>,
    /// All active memberships per community and user, shared by channel checks.
    pub(crate) membership_cache: Arc<crate::membership_cache::MembershipCache>,
    /// Member channels cache: (community_id, pubkey_bytes) → the channels the
    /// pubkey is an active member of. Invalidated on membership changes and
    /// community-wide channel changes, and used only for
    /// [`MEMBER_CHANNELS_MAX_AGE`] after its read's connection checkout.
    pub member_channels_cache: Arc<moka::sync::Cache<(CommunityId, Vec<u8>), MemberChannels>>,
    /// Keeps a [`Self::member_channels_cache`] read that straddles an
    /// invalidation of its key from being cached.
    member_channels_loads: Arc<crate::load_fence::LoadFence<(CommunityId, Vec<u8>)>>,
    /// Listed open channel IDs per community, the half of every reader's
    /// accessible set that does not depend on the reader. Invalidated with
    /// the community's accessible channels, and used only for
    /// [`OPEN_CHANNELS_MAX_AGE`] after its read's connection checkout.
    pub open_channels_cache: Arc<moka::sync::Cache<CommunityId, Arc<OpenChannels>>>,
    /// Keeps an [`Self::open_channels_cache`] read that straddles an
    /// invalidation of its community from being cached.
    open_channels_loads: Arc<crate::load_fence::LoadFence<CommunityId>>,
    /// Lets concurrent misses on [`Self::open_channels_cache`] share one read.
    pub(crate) open_channels_reads: Arc<crate::shared_reads::SharedReads<CommunityId>>,
    /// Per-community channel visibility string, used to gate the private-channel fan-out
    /// access check so open channels stay zero-cost. Invalidated on a flip.
    pub channel_visibility_cache: Arc<moka::sync::Cache<(CommunityId, Uuid), String>>,

    /// Bounded channel for audit logging, absent when audit logging is disabled.
    pub audit_tx: Option<mpsc::Sender<buzz_audit::NewAuditEntry>>,
    /// Media storage client (S3/MinIO).
    pub media_storage: Arc<MediaStorage>,
    /// Cached worker snapshot and storage metric emission bookkeeping. See
    /// `storage_sweep` module docs; shared with the usage-metrics tick via
    /// `Arc` the same way other cross-tick poller state lives on `AppState`.
    pub storage_sweep: Arc<tokio::sync::Mutex<crate::storage_sweep::StorageSweepState>>,
    /// Git object-store backend (content-addressed packs/manifests plus
    /// CAS-guarded manifest pointer). This is the durable git source of truth;
    /// see `api::git::store` and `docs/git-on-object-storage.md`.
    pub git_store: crate::api::git::store::GitStore,
    /// Process-local, byte-bounded cache of immutable Git pack/index pairs.
    /// Object storage remains authoritative; this only avoids repeated reads
    /// and index generation for content-addressed packs.
    pub git_pack_cache: Arc<crate::api::git::pack_cache::GitPackCache>,
    /// Audio relay room manager — tracks active huddle audio rooms.
    pub audio_rooms: Arc<AudioRoomManager>,
    /// Set to `true` on SIGTERM — readiness probe returns 503.
    pub shutting_down: Arc<AtomicBool>,
    /// `true` while a required automatic backfill is incomplete — readiness
    /// probe returns 503. Set before the health listener binds and cleared
    /// once by [`crate::backfill::Backfills`]; never set in manual mode.
    pub backfills_incomplete: Arc<AtomicBool>,
    /// This build's backfill definitions, shared by the worker and the
    /// operator API. Set by `main.rs` before the state is shared; empty
    /// otherwise.
    pub backfills: Arc<crate::backfill::Catalog>,
    /// Cached shared-dependency evaluation behind the diagnostic `/_status`
    /// endpoint, owned by [`crate::readiness::run_dependency_sampler`]. Never
    /// consulted by a Kubernetes probe, and never evaluated by a request.
    pub(crate) dependency_diagnostics: Arc<crate::readiness::DependencyDiagnostics>,
    /// Stops only the periodic dependency sampler during graceful shutdown.
    pub dependency_sampler_cancel: CancellationToken,
    /// Stops only the completion-epoch publisher during graceful shutdown.
    pub dependency_completion_publisher_cancel: CancellationToken,
    /// Last completed read-only partition audit, for diagnostics only, never probes.
    pub partition_audit: Arc<std::sync::RwLock<Option<buzz_db::partition::PartitionAudit>>>,
    /// Process start time — used by `/_status` endpoint.
    pub started_at: Instant,
    /// Shared, community-scoped NIP-98 replay prevention.
    ///
    /// Correctness boundary for stateless workers: every pod must consult the
    /// same Redis `SET NX EX` seen-set, keyed by resolved community. Do not
    /// replace this with process-local caching; replay freshness must survive
    /// cross-pod routing.
    pub nip98_replay: Arc<dyn Nip98ReplayGuard>,
    /// Shared HTTP client for relay-proxied GIF provider requests. Reusing the
    /// connection pool avoids a fresh TLS handshake for every search/share.
    pub gif_http_client: reqwest::Client,
    /// Shared Redis-backed admission limits for ordinary HTTP and WebSocket work.
    pub admission_rate_limiter: Arc<RedisRateLimiter>,

    /// Per-agent sliding-window rate limiter for observer frames (kind 24200).
    /// Key: (community_id, agent pubkey bytes). Value: (count, window_start).
    /// 100 events/sec per agent — prevents relay/DB pressure from bursty telemetry.
    pub observer_rate_limiter: Arc<ScopedRateLimiter>,
    /// Per-uploader sliding-window rate limiter for media upload starts.
    /// Key: (community_id, uploader pubkey bytes). Value: (count, window_start).
    pub media_upload_rate_limiter: Arc<ScopedRateLimiter>,
    /// Background shadow media-read evaluations this relay runs at once.
    /// A read that finds none free skips its evaluation (`reason="skipped"`).
    pub media_shadow_permits: Arc<tokio::sync::Semaphore>,
    /// Per-claimer fixed-window rate limiter for invite claim attempts
    /// (`POST /api/invites/claim`). Entries expire after the claim window and
    /// the cache has a hard capacity because pre-membership callers can cheaply
    /// generate fresh Nostr keys.
    pub invite_claim_rate_limiter:
        Arc<moka::sync::Cache<ScopedPubkeyKey, Arc<std::sync::atomic::AtomicU32>>>,
    /// Current in-flight media uploads per (community, uploader pubkey).
    pub media_uploads_in_flight: Arc<DashMap<ScopedPubkeyKey, u32>>,
    /// Per-(community, thread root) coalescing for live `kind:39005` thread
    /// summaries, so a busy thread recomputes its summary at most once per
    /// [`THREAD_SUMMARY_REFRESH_INTERVAL`] instead of once per reply.
    pub thread_summary_refresh:
        Arc<crate::handlers::coalesced_refresh::CoalescedRefresh<(CommunityId, Vec<u8>)>>,
    /// Cache for observer agent-owner authorization (kind 24200).
    /// Key: (community_id, agent_pubkey_bytes, owner_pubkey_bytes). Value: is_owner.
    /// `agent_owner_pubkey` is immutable inside one community, so a long TTL
    /// (5 min) is safe once the community label is part of the key.
    /// Prevents repeated DB lookups from bursty observer traffic, and lets
    /// `materialize_nip_oa_owner` skip its writes for a known mapping. Sized
    /// for every concurrently active agent so per-request HTTP agents hit.
    #[allow(clippy::type_complexity)]
    pub observer_owner_cache: Arc<moka::sync::Cache<(CommunityId, Vec<u8>, Vec<u8>), bool>>,
    /// Cache for the `author_type` metric label on the ingest path.
    /// Key: (community_id, author pubkey bytes). Value: is_agent
    /// (`users.agent_owner_pubkey IS NOT NULL`). The mapping is
    /// first-write-wins and set during auth before an agent's first event,
    /// so a short TTL only bounds staleness for the rare backfill race.
    pub author_type_cache: Arc<moka::sync::Cache<(CommunityId, Vec<u8>), bool>>,
    /// Community lifecycle answers for socket admission and the ephemeral
    /// write fence, served for
    /// [`crate::community_active::COMMUNITY_ACTIVE_MAX_AGE`] after their read's
    /// connection checkout. Persistent ingest keeps its uncached read as its
    /// durable write fence, and lifecycle revalidation reads fresh.
    pub(crate) community_active: Arc<crate::community_active::CommunityActiveCache>,
    /// Cache of the raw ban/timeout row, not the verdict, so a timeout still
    /// lifts the moment `muted_until` passes. (`banned` is computed at read
    /// time, so an expiring ban can outlive its expiry by up to
    /// [`RESTRICTION_CACHE_MAX_AGE`].) Key: (community, pubkey bytes). An entry
    /// is served only for [`RESTRICTION_CACHE_MAX_AGE`] after its read's
    /// connection checkout. Every restriction writer calls
    /// [`Self::invalidate_restrictions`], which drops the community's entries
    /// on every pod and fences reads in flight, so a cached reader sees the
    /// change at once unless its pod misses the notification; the max age
    /// bounds that.
    /// Socket admission and moderation-command actors read fresh: a grant that
    /// outlives the bound must not rest on a cached verdict.
    pub(crate) restriction_cache: Arc<
        crate::fenced_cache::FencedCache<
            (CommunityId, Vec<u8>),
            buzz_db::moderation::RestrictionState,
        >,
    >,
    /// Normalized request host → community, from the row-zero host binding
    /// ([`crate::tenant::bind_community`]). Only mapped hosts are cached, and
    /// an entry is served only for [`TENANT_HOST_CACHE_MAX_AGE`] after its
    /// read's connection checkout: a host remapped, archived or deleted
    /// elsewhere resolves to its old community for at most that long.
    pub tenant_host_cache: Arc<crate::host_cache::HostCache>,
    /// Lets concurrent misses on [`Self::tenant_host_cache`] share one read.
    pub(crate) tenant_host_reads: Arc<crate::shared_reads::SharedReads<String>>,
    /// Lets concurrent host-policy fills share one read. Kept apart from
    /// [`Self::tenant_host_reads`]: a routing read holds that gate while it
    /// waits on the serving pool, and a policy fill must not wait behind it.
    pub(crate) policy_host_reads: Arc<crate::shared_reads::SharedReads<String>>,
    /// Lets concurrent identical author lookups on the bridge `/query` path
    /// share one read (see [`crate::shared_lookups`]).
    pub(crate) shared_lookups: Arc<crate::shared_lookups::SharedLookups>,

    /// Runtime conformance tracer. Production binds [`crate::conformance::NoopTracer`]
    /// (zero cost). Conformance tests bind [`crate::conformance::JsonlTracer`] to
    /// record traces for replay against `docs/spec/MultiTenantRelay.tla`.
    /// See `crates/buzz-conformance/` and `crate::conformance` for the
    /// schema, emitter helpers, and the independent checker.
    pub tracer: Arc<dyn buzz_conformance::Tracer>,
    /// The Git land's conformance trace (`buzz_conformance::git_land`).
    pub land_tracer: Arc<dyn buzz_conformance::git_land::LandTracer>,
    /// The NIP-FI allowlist conformance trace (`buzz_conformance::nip_fi`).
    pub fi_tracer: Arc<dyn buzz_conformance::nip_fi::FiTracer>,

    /// Inter-relay mesh handle, set once by `main.rs` after `mesh_boot` (never
    /// a constructor parameter, so `AppState::new` call sites are untouched).
    /// `None`/unset ⇒ mesh-off / single-instance: consumers must behave
    /// byte-identically to a relay without the mesh. Access via
    /// [`AppState::mesh`].
    pub mesh: Arc<std::sync::OnceLock<crate::mesh_boot::MeshHandle>>,

    /// NIP-FI federated-identity assertion verifier, shared across all HTTP
    /// ingress and WebSocket upgrade checks.
    ///
    /// `None` when FI evaluation is disabled, including database-sourced Off
    /// deployments. When present, the verifier
    /// is the single offline authority for assertion validation on every
    /// protected HTTP surface and WebSocket upgrade. The backing `ProductionJwksSource` is also
    /// shared and performs bounded periodic JWKS refresh internally.
    ///
    /// The field uses `dyn VerifyAssertion` (type erasure) so that
    /// integration tests can inject a `StaticIssuerKeySource`-backed verifier
    /// without requiring a live JWKS fetch.  Production code always stores a
    /// `FederatedAssertionVerifier<Arc<ProductionJwksSource>>` here; the type
    /// erased form costs one vtable dispatch per request, which is negligible
    /// relative to the JWT crypto.
    pub nip_fi_verifier: Option<Arc<dyn buzz_auth::VerifyAssertion>>,

    /// Primary-database policy lookup; tests can substitute the same source seam.
    pub(crate) nip_fi_policy: Arc<dyn crate::nip_fi_policy::PolicySource>,

    /// The shared JWKS source backing `nip_fi_verifier`, exposed so `main.rs`
    /// can warm it at startup and drive the background refresh loop.
    /// `None` iff `nip_fi_verifier` is `None`.
    pub nip_fi_jwks_source: Option<Arc<buzz_auth::ProductionJwksSource>>,

    // ── NIP-FI command API (S4) ────────────────────────────────────────────
    /// Shared in-memory deny set for NIP-FI.  Absent when mode is `Off`.
    ///
    /// Written by the admin disconnect endpoint; read at WS admission (S4 item
    /// 4) and HTTP admission (`nip_fi_http`): one `Arc`, never a second map.
    pub nip_fi_deny_map: Option<Arc<buzz_auth::NipFiDenyMap>>,

    /// The database community resolver (`BUZZ_NIP_FI_COMMUNITY_SOURCE=database`),
    /// installed by `main.rs`; `None` resolves from `config.nip_fi.communities`.
    pub nip_fi_resolver: Option<Arc<crate::nip_fi_resolver::DatabaseResolver>>,

    /// Command JWT verifier for the NIP-FI admin disconnect endpoint.
    ///
    /// `None` when mode is `Off` (no command API is reachable).  When
    /// `Some`, the verifier owns a reference to `nip_fi_deny_map` so the
    /// atomic jti-reservation + deny-entry insertion happens inside `verify()`.
    pub nip_fi_command_verifier:
        Option<Arc<buzz_auth::CommandVerifier<Arc<buzz_auth::ProductionJwksSource>>>>,
    /// Shared NIP-FI command `(mode, iss, jti)` replay claim and durable deny
    /// store backed by PostgreSQL (`nip_fi_command_replays` and
    /// `nip_fi_disconnects`); callers fail closed on error.
    pub nip_fi_command_replay: Arc<dyn CommandReplayGuard>,
    /// Detached cross-pod NIP-FI disconnect publishes.  Spawning through it
    /// lets tests wait for every publish to finish; nothing waits on it in
    /// production.
    pub nip_fi_publish_tasks: tokio_util::task::TaskTracker,
    /// Detached read-state signal sends (`api::buzz_v1::signal`). Spawning
    /// through it lets tests wait for every send to finish and then count
    /// what arrived; nothing waits on it in production.
    pub read_state_signal_tasks: tokio_util::task::TaskTracker,
    /// Shadow-mode sessions a shadow disconnect records a would-close for.
    pub(crate) nip_fi_shadow_sessions: Arc<crate::nip_fi_shadow_session::ShadowSessions>,
    pub(crate) nip_fi_candidate_lookups: Arc<crate::nip_fi_core::CandidateLookups>,
    /// Shared across all tenants and ingress adapters. Candidate lookups
    /// must leave writer capacity for authenticated traffic.
    pub(crate) nip_fi_candidate_reads: Arc<tokio::sync::Semaphore>,
    /// Zero-TTL per-community batcher coalescing concurrent live virtual-grant
    /// checks across audio frames and participants into one fresh DB query.
    pub(crate) nip_fi_virtual_grant_batcher: Arc<crate::nip_fi_virtual_trust::VirtualGrantBatcher>,
    /// Wakes the virtual trust poller for a prompt rescan after a missed
    /// revocation notification (subscription reconnect or broadcast lag).
    pub(crate) nip_fi_virtual_rescan: Arc<tokio::sync::Notify>,

    /// The process feature flags. Declared defaults until `main.rs` installs
    /// the provider chosen at startup.
    pub feature_flags: Arc<crate::settings::provider::FeatureFlags>,
}

impl AppState {
    /// Whether local FI admission dependencies can serve a stored requirement.
    /// This is not fleet activation or registry-baseline verification.
    pub fn nip_fi_required_admission_ready(&self) -> bool {
        crate::nip_fi_policy::required_dependencies_ready(self)
    }

    /// The NIP-FI community source admission resolves against: the JWT
    /// source, with the virtual-only fallback.
    pub(crate) fn nip_fi_communities(&self) -> crate::nip_fi_core::Communities<'_> {
        crate::nip_fi_core::Communities::Relay(self)
    }

    /// The JWT community source alone.
    pub(crate) fn nip_fi_jwt_communities(&self) -> crate::nip_fi_core::Communities<'_> {
        use crate::nip_fi_config::CommunitySource;
        use crate::nip_fi_core::Communities;
        if self.config.nip_fi.is_virtual_only() || self.config.nip_fi.mode.is_off() {
            // Off also deliberately skips the database resolver, even with
            // issuers configured. Explicit virtual evidence still resolves.
            // Empty static map: every JWT lookup is a confirmed unmapped miss
            // (never grants JWT access, never masquerades as a resolver outage).
            return Communities::Env(&self.config.nip_fi.communities);
        }
        match (self.config.nip_fi.source, &self.nip_fi_resolver) {
            (CommunitySource::Env, _) => Communities::Env(&self.config.nip_fi.communities),
            (CommunitySource::Database, Some(resolver)) => Communities::Database(resolver),
            (CommunitySource::Database, None) => Communities::Unavailable,
        }
    }

    /// Constructs `AppState` from its component services.
    ///
    /// Returns `(state, audit_shutdown)`. The caller should call
    /// `audit_shutdown.drain().await` during graceful shutdown so queued
    /// audit entries are flushed before the process exits.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: Config,
        db: Db,
        redis_pool: buzz_pubsub::RedisConnection,
        audit: impl Into<Option<AuditService>>,
        pubsub: Arc<PubSubManager>,
        auth: AuthService,
        search: SearchService,
        workflow_engine: Arc<WorkflowEngine>,
        relay_keypair: nostr::Keys,
        media_storage: MediaStorage,
    ) -> (Self, AuditShutdownHandle) {
        let nip_fi_policy = Arc::new(db.clone());
        let max_connections = config.max_connections;
        let max_concurrent_handlers = config.max_concurrent_handlers;
        let search_arc = Arc::new(search);

        let audit_arc = audit.into().map(Arc::new);
        let (audit_tx, mut audit_rx) = mpsc::channel::<buzz_audit::NewAuditEntry>(1000);
        let audit_for_worker = audit_arc.clone();
        let audit_cancel = CancellationToken::new();
        let audit_cancel_worker = audit_cancel.clone();
        let audit_worker_handle = tokio::spawn(async move {
            let Some(audit_for_worker) = audit_for_worker else {
                audit_cancel_worker.cancelled().await;
                return;
            };
            // Normal operation: process entries as they arrive.
            loop {
                tokio::select! {
                    entry = audit_rx.recv() => {
                        match entry {
                            Some(entry) => log_audit_entry(&audit_for_worker, entry).await,
                            None => break, // channel closed
                        }
                    }
                    _ = audit_cancel_worker.cancelled() => {
                        // Close the receiver: rejects future sends and lets us
                        // drain everything already buffered without a race.
                        audit_rx.close();
                        break;
                    }
                }
            }
            // Drain: recv() returns buffered entries, then None once empty.
            let mut drained = 0u32;
            while let Some(entry) = audit_rx.recv().await {
                log_audit_entry(&audit_for_worker, entry).await;
                drained += 1;
            }
            if drained > 0 {
                tracing::info!(drained, "audit worker flushed remaining entries");
            }
            tracing::warn!("audit log worker exited (expected on shutdown)");
        });

        let git_max_concurrent_ops = config.git_max_concurrent_ops;
        let media_max_concurrent_uploads = config.media_max_concurrent_uploads;
        let git_store = crate::api::git::store::GitStore::new(
            &config.media.s3_endpoint,
            &config.media.s3_access_key,
            &config.media.s3_secret_key,
            &config.media.s3_bucket,
            &config.media.s3_region,
            config.media.s3_addressing_style,
        )
        .expect("media storage was already constructed with this S3 config");
        let git_pack_cache = Arc::new(
            crate::api::git::pack_cache::GitPackCache::new(
                &config.git_pack_cache_path,
                config.git_pack_cache_max_bytes,
                config.git_pack_cache_max_concurrent_populations,
            )
            .expect("git pack cache path must be available"),
        );
        let nip98_replay: Arc<dyn Nip98ReplayGuard> =
            Arc::new(RedisNip98ReplayGuard::new(redis_pool.clone()));
        let nip_fi_command_replay = crate::api::nip_fi::command_replay_guard(
            db.clone(),
            config.nip_fi.mode,
            config.nip_fi.max_connection_lifetime_secs,
            config.nip_fi.max_retained_disconnect_records_per_issuer,
        );
        let gif_http_client = crate::api::gifs::build_gif_http_client();
        let admission_rate_limiter = Arc::new(RedisRateLimiter::new(redis_pool.clone()));
        let audit_enabled = audit_arc.is_some();
        // Build NIP-FI components before moving config into the state Arc.
        let (nip_fi_verifier, nip_fi_jwks_source) = build_nip_fi_components(&config);
        // At most a quarter of the writer pool for pre-admission lookups,
        // with one slot even on a single-connection development relay.
        let candidate_slots = (db.pool_stats().max / 4).max(1) as usize;
        let shared_read_wait = db.acquire_timeout() + SHARED_READ_STATEMENT_WAIT;
        let state = Self {
            config: Arc::new(config),
            db,
            redis_pool,
            audit: audit_arc,
            pubsub,
            auth: Arc::new(auth),
            search: search_arc,
            search_slots: Arc::default(),
            sub_registry: Arc::new(SubscriptionRegistry::new()),
            artifact_syncs: Arc::default(),
            conn_manager: Arc::new(ConnectionManager::new()),
            community_connections: Arc::new(CommunityConnectionRegistry::new()),
            community_revalidator_cancel: CancellationToken::new(),
            push_cancel: CancellationToken::new(),
            scheduled_release_cancel: CancellationToken::new(),
            scheduled_release_wake: Arc::new(tokio::sync::Notify::new()),
            storage_clock_anchor: Arc::new(std::sync::RwLock::new(None)),
            community_disconnect_publish_attempts: Arc::new(AtomicU64::new(0)),
            conn_semaphore: Arc::new(Semaphore::new(max_connections)),
            handler_semaphore: Arc::new(Semaphore::new(max_concurrent_handlers)),
            auth_gate: buzz_db::ConcurrencyGate::unbounded(),
            git_semaphore: Arc::new(Semaphore::new(git_max_concurrent_ops)),
            media_upload_semaphore: Arc::new(Semaphore::new(media_max_concurrent_uploads)),
            workflow_engine,
            relay_keypair,
            huddle_liveness_generation: Uuid::new_v4(),

            local_event_ids: Arc::new(
                moka::sync::Cache::builder()
                    .max_capacity(10_000)
                    .time_to_live(std::time::Duration::from_secs(60))
                    .build(),
            ),
            local_addressed_event_ids: Arc::new(
                moka::sync::Cache::builder()
                    .max_capacity(10_000)
                    .time_to_live(std::time::Duration::from_secs(60))
                    .build(),
            ),
            membership_cache: Arc::new(crate::membership_cache::MembershipCache::new(
                shared_read_wait,
            )),
            // Readers use an entry only for `MEMBER_CHANNELS_MAX_AGE`; the
            // TTL, which starts later, at insert, just reclaims memory.
            member_channels_cache: Arc::new(
                moka::sync::Cache::builder()
                    .max_capacity(10_000)
                    .time_to_live(MEMBER_CHANNELS_MAX_AGE)
                    .support_invalidation_closures()
                    .build(),
            ),
            member_channels_loads: Arc::new(crate::load_fence::LoadFence::new(10_000)),
            // Readers use an entry only for `OPEN_CHANNELS_MAX_AGE`; the TTL
            // just reclaims memory and keeps expired entries around long
            // enough to count their misses as `expired` rather than `absent`.
            open_channels_cache: Arc::new(
                moka::sync::Cache::builder()
                    .max_capacity(10_000)
                    .time_to_live(std::time::Duration::from_secs(10))
                    .build(),
            ),
            open_channels_loads: Arc::new(crate::load_fence::LoadFence::new(10_000)),
            open_channels_reads: Arc::new(crate::shared_reads::SharedReads::new(
                10_000,
                shared_read_wait,
            )),
            channel_visibility_cache: Arc::new(
                moka::sync::Cache::builder()
                    .max_capacity(10_000)
                    .time_to_live(std::time::Duration::from_secs(10))
                    .support_invalidation_closures()
                    .build(),
            ),
            audit_tx: audit_enabled.then_some(audit_tx),
            media_storage: Arc::new(media_storage),
            storage_sweep: Arc::new(tokio::sync::Mutex::new(
                crate::storage_sweep::StorageSweepState::default(),
            )),
            git_store,
            git_pack_cache,
            audio_rooms: Arc::new(AudioRoomManager::new()),
            shutting_down: Arc::new(AtomicBool::new(false)),
            backfills_incomplete: Arc::new(AtomicBool::new(false)),
            backfills: Arc::new(crate::backfill::Catalog::empty()),
            dependency_diagnostics: Arc::new(crate::readiness::DependencyDiagnostics::default()),
            dependency_sampler_cancel: CancellationToken::new(),
            dependency_completion_publisher_cancel: CancellationToken::new(),
            partition_audit: Arc::new(std::sync::RwLock::new(None)),
            started_at: Instant::now(),
            nip98_replay,
            gif_http_client,
            admission_rate_limiter,
            observer_rate_limiter: Arc::new(DashMap::new()),
            media_upload_rate_limiter: Arc::new(DashMap::new()),
            media_shadow_permits: Arc::new(tokio::sync::Semaphore::new(
                crate::api::media_access::SHADOW_EVALUATIONS,
            )),
            invite_claim_rate_limiter: Arc::new(
                moka::sync::Cache::builder()
                    .max_capacity(crate::api::invites::CLAIM_RATE_CACHE_CAPACITY)
                    .time_to_live(crate::api::invites::CLAIM_RATE_WINDOW)
                    .build(),
            ),
            media_uploads_in_flight: Arc::new(DashMap::new()),
            thread_summary_refresh: Arc::new(
                crate::handlers::coalesced_refresh::CoalescedRefresh::new(
                    THREAD_SUMMARY_REFRESH_INTERVAL,
                    THREAD_SUMMARY_REFRESH_TIMEOUT,
                ),
            ),
            observer_owner_cache: Arc::new(
                moka::sync::Cache::builder()
                    .max_capacity(100_000)
                    .time_to_live(std::time::Duration::from_secs(300))
                    .build(),
            ),
            author_type_cache: Arc::new(
                moka::sync::Cache::builder()
                    .max_capacity(10_000)
                    .time_to_live(std::time::Duration::from_secs(300))
                    .build(),
            ),
            community_active: Arc::new(crate::community_active::new_cache(shared_read_wait)),
            restriction_cache: Arc::new(crate::fenced_cache::FencedCache::new(
                100_000,
                RESTRICTION_CACHE_MAX_AGE,
                shared_read_wait,
                (
                    "buzz_restriction_cache_hits_total",
                    "buzz_restriction_cache_misses_total",
                ),
            )),
            tenant_host_cache: Arc::new(crate::host_cache::HostCache::new()),
            tenant_host_reads: Arc::new(crate::shared_reads::SharedReads::new(
                10_000,
                shared_read_wait,
            )),
            policy_host_reads: Arc::new(crate::shared_reads::SharedReads::new(
                10_000,
                shared_read_wait,
            )),
            shared_lookups: Arc::new(crate::shared_lookups::SharedLookups::new(shared_read_wait)),
            // Default to NoopTracer: production builds pay zero cost.
            // Conformance tests overwrite this with a JsonlTracer after
            // construction (see test helpers in
            // `crates/buzz-test-client` once those land).
            tracer: Arc::new(crate::conformance::NoopTracer),
            land_tracer: Arc::new(buzz_conformance::git_land::NoopLandTracer),
            fi_tracer: Arc::new(buzz_conformance::nip_fi::NoopFiTracer),
            mesh: Arc::new(std::sync::OnceLock::new()),
            nip_fi_verifier,
            nip_fi_policy,
            nip_fi_jwks_source,
            // NIP-FI deny map and command verifier are initialized lazily by
            // `build_nip_fi_command_components` in `api::nip_fi`, called from
            // `main.rs` after startup validation.  `None` is safe before that
            // call: the endpoint returns 503 when the verifier is absent.
            nip_fi_deny_map: None,
            nip_fi_resolver: None,
            nip_fi_command_verifier: None,
            nip_fi_command_replay,
            nip_fi_publish_tasks: tokio_util::task::TaskTracker::new(),
            read_state_signal_tasks: tokio_util::task::TaskTracker::new(),
            nip_fi_shadow_sessions: Arc::default(),
            nip_fi_candidate_lookups: Arc::new(crate::nip_fi_core::CandidateLookups::new(
                shared_read_wait,
            )),
            nip_fi_candidate_reads: Arc::new(tokio::sync::Semaphore::new(candidate_slots)),
            nip_fi_virtual_grant_batcher: Arc::default(),
            nip_fi_virtual_rescan: Arc::default(),
            feature_flags: Arc::new(crate::settings::provider::FeatureFlags::from_evaluator(
                "static",
                Arc::new(crate::settings::flags::StaticEvaluator),
            )),
        };
        (
            state,
            AuditShutdownHandle {
                cancel: audit_cancel,
                handle: audit_worker_handle,
            },
        )
    }

    /// Withdraws this pod from routing. The lifecycle flag is authoritative for
    /// `/_readiness`; the private probe publishes its sampled observation to
    /// the readiness gauge on its next request.
    pub fn begin_shutdown(&self) {
        self.shutting_down.store(true, Ordering::Release);
        self.push_cancel.cancel();
        self.scheduled_release_cancel.cancel();
        self.db.cancel_push_enqueue();
    }

    #[cfg(test)]
    pub(crate) fn set_dependency_evaluator(
        &mut self,
        evaluator: Arc<dyn crate::readiness::DependencyEvaluator>,
    ) {
        self.dependency_diagnostics = Arc::new(
            crate::readiness::DependencyDiagnostics::with_evaluator(evaluator),
        );
    }

    /// Inter-relay mesh handle. `None` ⇒ mesh-off / single-instance: callers
    /// must no-op to today's behavior. Set once by `main.rs` after boot.
    pub fn mesh(&self) -> Option<&crate::mesh_boot::MeshHandle> {
        self.mesh.get()
    }

    /// Publish a completed partition audit for cached diagnostics.
    pub fn record_partition_audit(&self, audit: buzz_db::partition::PartitionAudit) {
        match self.partition_audit.write() {
            Ok(mut cached) => *cached = Some(audit),
            Err(poisoned) => *poisoned.into_inner() = Some(audit),
        }
    }

    /// Snapshot the last completed audit without accessing the database.
    ///
    /// Periodic refresh failures retain the last-known-good audit by design.
    /// Alert on the age of
    /// `buzz_partition_audit_last_success_timestamp_seconds`, which failed
    /// audits keep exported, and on audit runs stopping. See
    /// `docs/partition-catalog-monitoring.md`.
    pub fn partition_audit_snapshot(&self) -> Option<buzz_db::partition::PartitionAudit> {
        let cached = match self.partition_audit.read() {
            Ok(cached) => cached,
            Err(poisoned) => poisoned.into_inner(),
        };
        cached.clone()
    }

    /// Record an event ID as locally-published for dedup, scoped to the
    /// community it was fanned out in. Called before Redis publish so the
    /// multi-node consumer can skip the echo for *this* community only — a
    /// same-id event in another community is a distinct delivery and must not
    /// be suppressed.
    pub fn mark_local_event(&self, community: CommunityId, event_id: &nostr::EventId) {
        self.local_event_ids
            .insert((community, event_id.to_bytes()), ());
    }

    /// [`Self::mark_local_event`] for the addressed-topic copy of an event.
    pub(crate) fn mark_local_addressed_event(
        &self,
        community: CommunityId,
        event_id: &nostr::EventId,
    ) {
        self.local_addressed_event_ids
            .insert((community, event_id.to_bytes()), ());
    }

    /// Check the user's complete active-membership snapshot, cached for at
    /// most 10 seconds from its query's connection checkout. Concurrent
    /// channel checks share a bounded load; oversized users and timed-out waiters
    /// use authoritative point checks. Discovery visibility is irrelevant.
    pub async fn is_member_cached(
        &self,
        community_id: CommunityId,
        channel_id: Uuid,
        pubkey: &[u8],
    ) -> Result<bool, buzz_db::DbError> {
        let user = user_scope(community_id, pubkey)?;
        self.membership_cache
            .contains(
                (community_id, pubkey.to_vec()),
                channel_id,
                async {
                    // Database futures are large in debug builds. Allocate
                    // only on a miss, without inflating every caller's stack.
                    Box::pin(self.db.get_active_membership_ids_read_at(
                        user,
                        (crate::membership_cache::MAX_MEMBERSHIPS + 1) as u32,
                    ))
                    .await
                },
                async {
                    // Keep the fallback query out of every caller's future
                    // layout, and allocate it only when a point check is needed.
                    Box::pin(
                        self.db
                            .is_member(Scope::Channel(community_id, channel_id), pubkey),
                    )
                    .await
                },
            )
            .await
    }

    /// Which of `pubkeys` are active members of the channel, through the
    /// membership cache: one bulk read for the users it lacks, instead of one
    /// read each. For a fan-out's recipients.
    pub(crate) async fn members_cached(
        &self,
        community_id: CommunityId,
        channel_id: Uuid,
        pubkeys: impl IntoIterator<Item = Vec<u8>>,
    ) -> crate::membership_cache::Members {
        self.membership_cache
            .members(
                community_id,
                channel_id,
                pubkeys,
                |pubkeys| async move {
                    Box::pin(self.db.get_active_membership_ids_bulk_read_at(
                        Scope::Community(community_id),
                        &pubkeys,
                        (crate::membership_cache::MAX_MEMBERSHIPS + 1) as u32,
                    ))
                    .await
                },
                |pubkeys| async move {
                    let pairs = Box::pin(self.db.membership_pairs(
                        Scope::Channels(community_id, [channel_id].to_vec()),
                        &pubkeys,
                    ))
                    .await?;
                    Ok(pairs.into_iter().map(|(_, pubkey)| pubkey).collect())
                },
            )
            .await
    }

    /// `is_community_active` served from [`Self::community_active`], for
    /// socket admission and the ephemeral write fence. Errors are not cached.
    pub async fn is_community_active_cached(
        &self,
        community_id: CommunityId,
    ) -> Result<bool, buzz_db::DbError> {
        self.community_active
            .get(community_id, || {
                self.db
                    .is_community_active_read_at(Scope::Home(community_id))
            })
            .await
    }

    /// `moderation_restriction_state` served from [`Self::restriction_cache`]
    /// for [`RESTRICTION_CACHE_MAX_AGE`] after the read that produced it
    /// checked out its connection. For per-request gates (HTTP requests,
    /// publishes, ephemeral pulses) whose grant ends with the request. Errors
    /// are not cached; concurrent misses for one pubkey share a read.
    pub async fn restriction_state_cached(
        &self,
        community_id: CommunityId,
        pubkey: &[u8],
    ) -> Result<buzz_db::moderation::RestrictionState, buzz_db::DbError> {
        self.restriction_cache
            .get((community_id, pubkey.to_vec()), || {
                self.db
                    .moderation_restriction_state_read_at(Scope::Home(community_id), pubkey)
            })
            .await
    }

    /// Drop the community's cached restriction rows on this pod and, best
    /// effort, on every other pod. Call after every ban, unban, timeout or
    /// untimeout write commits, and after an agent's owner is recorded.
    ///
    /// The drop is community-wide because an agent's row also carries its
    /// owner's restriction, and the cache does not know which agents a
    /// target owns. Restriction writes are rare next to the reads this cache
    /// absorbs, so the refill is cheap.
    pub fn invalidate_restrictions(&self, tenant: &TenantContext) {
        self.invalidate_restrictions_local(tenant.community());
        self.spawn_cache_invalidation(tenant, CacheInvalidation::Restrictions);
    }

    /// Local-only restriction drop. See [`Self::invalidate_membership_local`].
    /// Fences every read in flight, so none refills a pre-write row.
    pub(crate) fn invalidate_restrictions_local(&self, community_id: CommunityId) {
        self.restriction_cache
            .invalidate_if(move |(entry_community, _)| *entry_community == community_id);
    }

    /// Invalidate caches after a membership change (add/remove member).
    ///
    /// Drops the local moka entries AND fire-and-forget publishes the same drop
    /// to every other pod over Redis (see [`apply_cache_invalidation`]). The
    /// publish is spawned, not awaited: the local drop is already done, and a
    /// dropped publish is backstopped by the REQ denial-path DB confirmation.
    pub fn invalidate_membership(&self, tenant: &TenantContext, channel_id: Uuid, pubkey: &[u8]) {
        self.invalidate_membership_local(tenant.community(), channel_id, pubkey);
        self.spawn_cache_invalidation(
            tenant,
            CacheInvalidation::Membership {
                channel_id,
                pubkey: pubkey.to_vec(),
            },
        );
    }

    /// Local-only membership drop. The cross-pod consumer calls this directly so
    /// applying a received drop never re-publishes it.
    pub(crate) fn invalidate_membership_local(
        &self,
        community_id: CommunityId,
        _channel_id: Uuid,
        pubkey: &[u8],
    ) {
        self.membership_cache.invalidate(community_id, pubkey);
        let key = (community_id, pubkey.to_vec());
        self.member_channels_loads
            .invalidate(&key, || self.member_channels_cache.invalidate(&key));
    }

    /// Invalidate all users' accessible-channels cache (e.g. new open channel created).
    pub fn invalidate_all_accessible_channels(&self, tenant: &TenantContext) {
        self.invalidate_all_accessible_channels_local(tenant.community());
        self.spawn_cache_invalidation(tenant, CacheInvalidation::AccessibleAll);
    }

    /// Local-only accessible-channels drop. See [`invalidate_membership_local`].
    pub(crate) fn invalidate_all_accessible_channels_local(&self, community_id: CommunityId) {
        self.open_channels_loads.invalidate(&community_id, || {
            self.open_channels_cache.invalidate(&community_id);
        });
        self.member_channels_loads.invalidate_matching(
            move |(entry_community, _)| *entry_community == community_id,
            || {
                let entries = self.member_channels_cache.invalidate_entries_if(
                    move |(entry_community, _), _| *entry_community == community_id,
                );
                if let Err(error) = entries {
                    // AppState enables invalidation closures at construction
                    // time. If that invariant ever regresses, prefer
                    // over-invalidating to serving stale access state.
                    tracing::error!(
                        ?error,
                        "community-scoped accessible-channel invalidation unavailable; falling back to full invalidation"
                    );
                    self.member_channels_cache.invalidate_all();
                }
            },
        );
    }

    /// Invalidate the cached visibility for a single channel (e.g. after a flip).
    pub fn invalidate_channel_visibility(&self, tenant: &TenantContext, channel_id: Uuid) {
        self.invalidate_channel_visibility_local(tenant.community(), channel_id);
        self.spawn_cache_invalidation(tenant, CacheInvalidation::Visibility { channel_id });
    }

    /// Local-only visibility drop. See [`invalidate_membership_local`].
    pub(crate) fn invalidate_channel_visibility_local(
        &self,
        community_id: CommunityId,
        channel_id: Uuid,
    ) {
        self.channel_visibility_cache
            .invalidate(&(community_id, channel_id));
    }

    /// Invalidate all caches after a channel is deleted.
    ///
    /// Channel deletion is a rare admin operation, but it is still tenant-local:
    /// a deletion in A must not flush B's cache entries. Predicate invalidation
    /// keeps the safety property that stale `is_member=true` entries for the
    /// deleted channel are removed without turning the cache drop into a
    /// cross-community signal.
    pub fn invalidate_channel_deleted(&self, tenant: &TenantContext) {
        self.invalidate_channel_deleted_local(tenant.community());
        self.spawn_cache_invalidation(tenant, CacheInvalidation::ChannelDeleted);
    }

    /// Local-only channel-deleted drop. See [`invalidate_membership_local`].
    pub(crate) fn invalidate_channel_deleted_local(&self, community_id: CommunityId) {
        self.membership_cache.invalidate_community(community_id);
        self.invalidate_all_accessible_channels_local(community_id);
        if let Err(error) = self
            .channel_visibility_cache
            .invalidate_entries_if(move |(entry_community, _), _| *entry_community == community_id)
        {
            tracing::error!(
                ?error,
                "community-scoped visibility invalidation unavailable; falling back to full invalidation"
            );
            self.channel_visibility_cache.invalidate_all();
        }
    }

    /// Fire-and-forget publish of a cache-key drop to all other pods. Failures
    /// are logged and swallowed — the REQ denial-path DB confirmation is the
    /// backstop, so a missed publish degrades to a <=10s TTL wait, never a leak.
    fn spawn_cache_invalidation(&self, tenant: &TenantContext, invalidation: CacheInvalidation) {
        let pubsub = Arc::clone(&self.pubsub);
        let tenant = tenant.clone();
        tokio::spawn(async move {
            if let Err(e) = pubsub
                .publish_cache_invalidation(&tenant, &invalidation)
                .await
            {
                tracing::warn!("Failed to publish cache invalidation {invalidation:?}: {e}");
            }
        });
    }

    /// Apply a cache-key drop received from another pod. Calls the local-only
    /// drop variants so a received drop is never re-published (no fan-out loop).
    pub fn apply_cache_invalidation(
        &self,
        community_id: CommunityId,
        invalidation: CacheInvalidation,
    ) {
        match invalidation {
            CacheInvalidation::CommunityHost { host } => {
                self.tenant_host_cache.invalidate(&host);
                self.community_active.invalidate(&community_id);
            }
            CacheInvalidation::Membership { channel_id, pubkey } => {
                self.invalidate_membership_local(community_id, channel_id, &pubkey);
            }
            CacheInvalidation::AccessibleAll => {
                self.invalidate_all_accessible_channels_local(community_id);
            }
            CacheInvalidation::Visibility { channel_id } => {
                self.invalidate_channel_visibility_local(community_id, channel_id);
            }
            CacheInvalidation::ChannelDeleted => {
                self.invalidate_channel_deleted_local(community_id);
            }
            CacheInvalidation::Restrictions => {
                self.invalidate_restrictions_local(community_id);
            }
        }
    }

    /// Drop the host's policy/routing snapshot locally and best-effort on peers.
    /// Lease expiry, not notification delivery, protects acceptance consistency.
    pub fn invalidate_community_host(&self, tenant: &TenantContext) {
        self.tenant_host_cache.invalidate(tenant.host());
        self.community_active.invalidate(&tenant.community());
        self.spawn_cache_invalidation(
            tenant,
            CacheInvalidation::CommunityHost {
                host: tenant.host().to_owned(),
            },
        );
    }

    /// Close everything `pubkey` has open in `community` on this pod: root
    /// sockets (with a final `OK false` carrying `reason`) and audio sockets.
    ///
    /// With `unowned_only`, only `pubkey`'s sockets admitted without an owner.
    ///
    /// The pod-local half of [`Self::disconnect_pubkey_clusterwide`], and what
    /// the conn-control subscriber runs for a remote pod's publish.
    pub fn disconnect_pubkey_local(
        &self,
        community: CommunityId,
        pubkey: &[u8],
        event_id: &str,
        reason: &str,
        unowned_only: bool,
    ) -> usize {
        self.conn_manager
            .disconnect_pubkey(community, pubkey, event_id, reason, unowned_only)
            + self
                .community_connections
                .disconnect_pubkey(community, pubkey, unowned_only)
    }

    /// Close every live session of `pubkey` and of the agents it owns, on
    /// every pod. Ban, report-action ban, and roster removal (admin or
    /// self-leave) all end access this way, because an agent's access is
    /// derived from its owner's.
    ///
    /// One clusterwide disconnect closes every socket whose principal or
    /// admission-recorded owner is `pubkey`, with no database read. The
    /// `users.agent_owner_pubkey` sweep then covers an agent socket admitted
    /// before its owner link existed (linked later, e.g. by an HTTP NIP-OA
    /// request). If that lookup fails, the error is returned; every socket
    /// with a recorded owner is already closed. Returns the number of sockets
    /// closed on this pod.
    pub async fn revoke_live_access(
        &self,
        tenant: &TenantContext,
        pubkey: &[u8],
        event_id: &str,
        reason: &str,
    ) -> Result<usize, String> {
        let closed = self.disconnect_pubkey_clusterwide(tenant, pubkey, event_id, reason);
        match self
            .disconnect_owned_agents(tenant, pubkey, event_id, reason)
            .await
        {
            Ok(agents_closed) => Ok(closed + agents_closed),
            Err(e) => {
                tracing::error!("owned-agent lookup failed during live revoke: {e}");
                Err(format!("owned-agent lookup failed: {e}"))
            }
        }
    }

    /// [`Self::revoke_live_access`] that awaits each cross-pod publish, for a
    /// caller that must report whether every pod was told. A failed publish or
    /// agent lookup does not stop the rest: every local socket still closes,
    /// and the first error is returned so the caller can retry.
    pub async fn revoke_live_access_awaited(
        &self,
        tenant: &TenantContext,
        pubkey: &[u8],
        event_id: &str,
        reason: &str,
    ) -> Result<(), String> {
        let mut first_err = self
            .disconnect_pubkey_clusterwide_awaited(tenant, pubkey, event_id, reason)
            .await
            .err();
        match self
            .db
            .list_agents_for_owner(Scope::Home(tenant.community()), pubkey)
            .await
        {
            Ok(agents) => {
                for agent in &agents {
                    if let Err(e) = self
                        .disconnect_pubkey_clusterwide_awaited(tenant, agent, event_id, reason)
                        .await
                    {
                        first_err.get_or_insert(e);
                    }
                }
            }
            Err(e) => {
                first_err.get_or_insert(format!("owned-agent lookup failed: {e}"));
            }
        }
        first_err.map_or(Ok(()), Err)
    }

    async fn disconnect_pubkey_clusterwide_awaited(
        &self,
        tenant: &TenantContext,
        pubkey: &[u8],
        event_id: &str,
        reason: &str,
    ) -> Result<(), String> {
        self.disconnect_pubkey_local(tenant.community(), pubkey, event_id, reason, false);
        let command = ConnControl::DisconnectPubkey {
            pubkey: pubkey.to_vec(),
            event_id: event_id.to_string(),
            reason: reason.to_string(),
            unowned_only: false,
        };
        self.pubsub
            .publish_conn_control(tenant, &command)
            .await
            .map(|_| ())
            .map_err(|e| format!("conn-control publish failed: {e}"))
    }

    async fn disconnect_owned_agents(
        &self,
        tenant: &TenantContext,
        owner: &[u8],
        event_id: &str,
        reason: &str,
    ) -> Result<usize, String> {
        let agents = self
            .db
            .list_agents_for_owner(Scope::Home(tenant.community()), owner)
            .await
            .map_err(|e| e.to_string())?;
        Ok(agents
            .iter()
            .map(|agent| self.disconnect_pubkey_clusterwide(tenant, agent, event_id, reason))
            .sum())
    }

    /// Enforce a live ban cluster-wide: close this pod's sockets for `pubkey`
    /// now (fenced to `tenant`'s community) and fan the same disconnect out to
    /// every other pod over the conn-control Redis channel.
    ///
    /// This is the per-pubkey primitive under [`Self::revoke_live_access`],
    /// which ban and roster removal call (decision 4: "a ban takes effect
    /// immediately, everywhere, including live sessions").
    /// Callers must not invoke the pod-local [`Self::disconnect_pubkey_local`]
    /// directly — doing so closes sockets only on the pod that processed the
    /// ban and silently drops the cluster-wide half. Pairing both halves here
    /// makes that mistake unrepresentable.
    ///
    /// Returns the number of sockets closed on *this* pod only — remote pods
    /// close asynchronously and do not report back, so callers must not treat
    /// the count as cluster-wide truth. The cross-pod publish is fire-and-forget
    /// (mirrors [`Self::spawn_cache_invalidation`]): the DB ban row is the
    /// durable backstop, so a dropped publish still refuses the banned member's
    /// next auth and next write.
    pub fn disconnect_pubkey_clusterwide(
        &self,
        tenant: &TenantContext,
        pubkey: &[u8],
        event_id: &str,
        reason: &str,
    ) -> usize {
        self.disconnect_clusterwide(tenant, pubkey, event_id, reason, false)
    }

    /// Close, on every pod, the sockets `agent` holds in `tenant`'s community
    /// that were admitted with no recorded owner. Called once an agent's owner
    /// is first recorded: those sockets reconnect with the owner attached, so
    /// revoking the owner reaches them with no database read. Sockets that
    /// already carry the owner, including one being admitted with it, stay up.
    ///
    /// The agent's cached restriction row predates the link and lacks the
    /// owner's restriction, so the community's rows are dropped too (see
    /// [`Self::invalidate_restrictions`]).
    pub fn disconnect_unowned_agent_clusterwide(
        &self,
        tenant: &TenantContext,
        agent: &[u8],
    ) -> usize {
        self.invalidate_restrictions(tenant);
        self.disconnect_clusterwide(
            tenant,
            agent,
            &"0".repeat(64),
            "auth-required: agent owner recorded; reconnect",
            true,
        )
    }

    fn disconnect_clusterwide(
        &self,
        tenant: &TenantContext,
        pubkey: &[u8],
        event_id: &str,
        reason: &str,
        unowned_only: bool,
    ) -> usize {
        let closed = self.disconnect_pubkey_local(
            tenant.community(),
            pubkey,
            event_id,
            reason,
            unowned_only,
        );

        // The banning pod re-receives its own publish through the subscriber and
        // no-ops (its local sockets are already closed above) — intentional; do
        // not add origin-suppression, it buys nothing.
        let pubsub = Arc::clone(&self.pubsub);
        let tenant = tenant.clone();
        let command = ConnControl::DisconnectPubkey {
            pubkey: pubkey.to_vec(),
            event_id: event_id.to_string(),
            reason: reason.to_string(),
            unowned_only,
        };
        // This pre-existing ban path may remain fire-and-forget because the
        // durable ban row rejects the member again at auth. Community archival
        // is different: its API awaits publication and live sockets also have a
        // periodic durable-state revalidation backstop below.
        tokio::spawn(async move {
            if let Err(e) = pubsub.publish_conn_control(&tenant, &command).await {
                tracing::warn!("Failed to publish conn-control disconnect: {e}");
            }
        });

        closed
    }

    /// Disconnect a community locally and publish the command to every relay pod.
    ///
    /// Publication is awaited so the archive API can distinguish durable state
    /// from propagation completion and offer a retryable response on failure.
    pub async fn disconnect_community_clusterwide(
        &self,
        tenant: &TenantContext,
        archived_at: DateTime<Utc>,
    ) -> anyhow::Result<usize> {
        let closed = self
            .db
            .with_community_archive_fence(Scope::Home(tenant.community()), archived_at, || {
                self.community_connections
                    .disconnect_archived_community(tenant.community())
            })
            .await?
            .unwrap_or(0);
        self.community_disconnect_publish_attempts
            .fetch_add(1, Ordering::Relaxed);
        self.pubsub
            .publish_conn_control(
                tenant,
                &ConnControl::DisconnectCommunity {
                    archived_at: Some(archived_at),
                },
            )
            .await?;
        Ok(closed)
    }

    /// Sample Postgres `clock_timestamp()` and update this process's
    /// monotonic-to-storage clock calibration anchor. Best-effort: failures
    /// leave any existing anchor intact and admission falls back to
    /// in-transaction monotonic back-projection once an anchor expires.
    ///
    /// Measures round-trip time (`mono_after - mono_before`) and skips
    /// replacing a still-fresh anchor when a slow sample (> 50 ms RTT) would
    /// needlessly widen the early bias.
    pub async fn refresh_storage_clock_anchor(&self) {
        const MAX_CALIBRATION_RTT: std::time::Duration = std::time::Duration::from_millis(50);
        let mono_before = std::time::Instant::now();
        match self.db.storage_clock_now().await {
            Ok(storage_time) => {
                let mono_after = std::time::Instant::now();
                let rtt = mono_after.saturating_duration_since(mono_before);
                let mut guard = self
                    .storage_clock_anchor
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                let current_is_fresh = guard.is_some_and(|existing| {
                    mono_after.saturating_duration_since(existing.mono_after)
                        < buzz_db::scheduled_send::STORAGE_CLOCK_ANCHOR_MAX_AGE / 2
                });
                if rtt > MAX_CALIBRATION_RTT && current_is_fresh {
                    tracing::debug!(
                        rtt_ms = rtt.as_millis(),
                        "skipping slow NIP-FI storage clock calibration sample while anchor is fresh"
                    );
                    return;
                }
                *guard = Some(buzz_db::scheduled_send::StorageClockAnchor {
                    storage_time,
                    mono_after,
                });
            }
            Err(e) => {
                tracing::warn!("NIP-FI storage clock calibration failed: {e}");
            }
        }
    }

    /// Project a local monotonic admission instant onto Postgres's storage
    /// clock using this process's calibrated anchor, if fresh (`<= 120 s`).
    /// Never touches the database (~20 ns RwLock read).
    pub fn project_storage_admission_time(
        &self,
        admitted_at_mono: std::time::Instant,
    ) -> Option<(i64, i32)> {
        let anchor = *self
            .storage_clock_anchor
            .read()
            .unwrap_or_else(|e| e.into_inner());
        anchor.and_then(|a| a.project_admission_time(admitted_at_mono))
    }

    /// Wake the scheduled-send release leader on this pod immediately (no-op if
    /// another pod holds leadership; that leader picks up work on its 5 s poll).
    pub fn notify_scheduled_send_wake(&self) {
        self.scheduled_release_wake.notify_one();
    }

    /// Consumes cross-pod connection-control commands until the broadcast closes.
    ///
    /// Pubkey disconnects are in-memory and run inline. Community disconnects
    /// wait on a writer connection and the community row lock, so each runs in
    /// its own task and a ban disconnect never queues behind one. Every
    /// community disconnect is fenced against the row, so their relative order
    /// does not matter.
    pub async fn run_conn_control_consumer(
        self: Arc<Self>,
        mut rx: tokio::sync::broadcast::Receiver<ScopedConnControl>,
    ) {
        loop {
            match rx.recv().await {
                Ok(scoped) => match scoped.command {
                    ConnControl::DisconnectCommunity { archived_at } => {
                        let state = Arc::clone(&self);
                        let community_id = scoped.community_id;
                        tokio::spawn(async move {
                            match state
                                .apply_community_disconnect(community_id, archived_at)
                                .await
                            {
                                Ok(Some(_)) => {}
                                Ok(None) => tracing::info!(
                                    community = %community_id,
                                    ?archived_at,
                                    "ignored community disconnect for a community that is active or re-archived"
                                ),
                                Err(error) => tracing::warn!(
                                    community = %community_id,
                                    ?archived_at,
                                    %error,
                                    "could not verify archive disconnect; retaining sockets until lifecycle revalidation"
                                ),
                            }
                        });
                    }
                    ConnControl::DisconnectPubkey {
                        pubkey,
                        event_id,
                        reason,
                        unowned_only,
                    } => {
                        self.disconnect_pubkey_local(
                            scoped.community_id,
                            &pubkey,
                            &event_id,
                            &reason,
                            unowned_only,
                        );
                    }
                },
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    metrics::counter!("buzz_conn_control_lag_total").increment(n);
                    tracing::warn!("Connection-control consumer lagged by {n} messages");
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    tracing::error!("Connection-control broadcast channel closed");
                    break;
                }
            }
        }
    }

    /// Applies a cross-pod `DisconnectCommunity` command to local sockets.
    ///
    /// Both forms act only under the community row lock, so neither can close
    /// a community that an unarchive has already restored:
    /// - `Some(archived_at)` closes only while that exact archive transition is
    ///   still current.
    /// - `None` (community deletion, or archive published by a relay that
    ///   predates the transition timestamp) closes only while the row is
    ///   inactive, with the close reason taken from the row itself.
    ///
    /// The two forms fail in opposite directions when the fence cannot be
    /// evaluated. `Some` is only ever a reversible archive, so it retains the
    /// sockets for lifecycle revalidation and returns the error. `None` may be
    /// a permanent deletion, so it fails closed with `community deleted`.
    ///
    /// Returns `None` when the fence found nothing to close.
    pub async fn apply_community_disconnect(
        &self,
        community_id: CommunityId,
        archived_at: Option<DateTime<Utc>>,
    ) -> Result<Option<usize>, buzz_db::DbError> {
        self.tenant_host_cache.invalidate_community(community_id);
        // Before the sweep, so a socket registered after it reads afresh.
        self.community_active.invalidate(&community_id);
        match archived_at {
            Some(archived_at) => {
                self.db
                    .with_community_archive_fence(Scope::Home(community_id), archived_at, || {
                        self.community_connections
                            .disconnect_archived_community(community_id)
                    })
                    .await
            }
            None => match self.disconnect_if_inactive(community_id).await {
                Ok(disconnected) => Ok(disconnected),
                Err(error) => {
                    tracing::warn!(
                        community = %community_id,
                        %error,
                        "could not verify bare community disconnect; failing closed as a deletion"
                    );
                    Ok(Some(
                        self.community_connections
                            .disconnect_deleted_community(community_id),
                    ))
                }
            },
        }
    }

    async fn disconnect_if_inactive(
        &self,
        community_id: CommunityId,
    ) -> Result<Option<usize>, buzz_db::DbError> {
        self.db
            .with_inactive_community_fence(Scope::Home(community_id), |archived_at| {
                if archived_at.is_some() {
                    self.community_connections
                        .disconnect_archived_community(community_id)
                } else {
                    self.community_connections
                        .disconnect_deleted_community(community_id)
                }
            })
            .await
    }

    /// Revalidate lifecycle, effective FI policy and members-only admission
    /// for every locally bound community.
    ///
    /// Reads the writer by immutable ID, independent of host-cache/pubsub delivery.
    /// Failed reads retain sockets until a later sweep; late registrations are
    /// included next time. This closes sockets, not already-running work.
    pub async fn revalidate_live_communities(&self) -> usize {
        let (closed, failures) = revalidate_registered_communities(
            &self.community_connections,
            |community_id| async move {
                let policy = match tokio::time::timeout(
                    crate::nip_fi_policy::POLICY_READ_BUDGET,
                    self.db.community_auth_policy(Scope::Home(community_id)),
                )
                .await
                {
                    Ok(Ok(policy)) => policy,
                    Ok(Err(error)) => {
                        if self.config.nip_fi.mode.evaluates() {
                            metrics::counter!(
                                "buzz_community_auth_policy_checks_total",
                                "outcome" => "error",
                            ).increment(1);
                        }
                        return Err(error);
                    }
                    Err(_) => {
                        if self.config.nip_fi.mode.evaluates() {
                            metrics::counter!(
                                "buzz_community_auth_policy_checks_total",
                                "outcome" => "timeout",
                            ).increment(1);
                        }
                        tracing::warn!(%community_id, "community policy read timed out; retaining sockets until next tick");
                        return Ok(0);
                    }
                };
                if let Some(policy) = policy {
                    let mut closed = 0;
                    if self.config.nip_fi.mode.evaluates() {
                        let required = self
                            .config
                            .nip_fi
                            .effective_mode(policy.community_id, policy.requires_nip_fi)
                            .enforces();
                        let outcome = if required { "required" } else { "optional" };
                        metrics::counter!("buzz_community_auth_policy_checks_total", "outcome" => outcome).increment(1);
                        if required {
                            closed = self.community_connections.disconnect_auth_policy(community_id);
                        }
                        // Counts cancellation requests, not transport retirement or fleet completion.
                        metrics::counter!("buzz_community_auth_policy_disconnects_total").increment(closed as u64);
                    }
                    if policy.members_only(self.config.require_relay_membership) {
                        // Bounded like the policy read, so one slow roster
                        // read cannot stall the sequential sweep.
                        match tokio::time::timeout(
                            crate::nip_fi_policy::POLICY_READ_BUDGET,
                            self.disconnect_non_members(community_id),
                        )
                        .await
                        {
                            Ok(dropped) => closed += dropped?,
                            Err(_) => tracing::warn!(%community_id, "members-only roster read timed out; retaining sockets until next tick"),
                        }
                    }
                    return Ok(closed);
                }
                if self.config.nip_fi.mode.evaluates() {
                    metrics::counter!("buzz_community_auth_policy_checks_total", "outcome" => "inactive").increment(1);
                }
                // Recheck inactive rows under the existing archive/deletion fence.
                self.disconnect_if_inactive(community_id)
                    .await
                    .map(|disconnected| disconnected.unwrap_or(0))
            },
        )
        .await;
        for (community_id, error) in failures {
            tracing::warn!(%community_id, %error, "community lifecycle or auth policy revalidation failed; retaining its sockets until next tick");
        }
        closed
    }

    /// Close this pod's sockets in a members-only community whose principal
    /// is not on the roster and was not admitted through an owner who is.
    /// One roster read covers every live principal.
    pub(crate) async fn disconnect_non_members(
        &self,
        community_id: CommunityId,
    ) -> Result<usize, buzz_db::DbError> {
        let sockets = self.conn_manager.live_principals(community_id);
        let audio = self.community_connections.live_principals(community_id);
        if sockets.is_empty() && audio.is_empty() {
            return Ok(0);
        }
        let mut keys: Vec<String> = sockets
            .iter()
            .chain(&audio)
            .flat_map(|live| {
                std::iter::once(hex::encode(&live.pubkey))
                    .chain(live.nip_oa_owner.map(hex::encode))
                    .chain(live.token_owner.map(hex::encode))
            })
            .collect();
        keys.sort_unstable();
        keys.dedup();
        let members = self
            .db
            .relay_members_among_writer(buzz_db::Scope::Home(community_id), &keys)
            .await?;
        let is_member = |key: &[u8]| members.contains(&hex::encode(key));
        // Each socket keeps access only as a fresh AUTH would grant it
        // (`check_membership`): as a member, through its NIP-FI token's
        // owner, or, with NIP-OA auth on, through the owner its tag proved.
        let allow_nip_oa = self.config.allow_nip_oa_auth;
        let denied = |live: &Vec<LivePrincipal>| -> Vec<Uuid> {
            live.iter()
                .filter(|live| {
                    let via_owner = match live.token_owner {
                        Some(token_owner) => is_member(&token_owner),
                        None => {
                            allow_nip_oa && live.nip_oa_owner.is_some_and(|owner| is_member(&owner))
                        }
                    };
                    !is_member(&live.pubkey) && !via_owner
                })
                .map(|live| live.id)
                .collect()
        };
        // No client event triggered this close; label the `OK` like a ban.
        let event_id = "0".repeat(64);
        Ok(self.conn_manager.close_connections(
            &denied(&sockets),
            &event_id,
            "restricted: not a member of this community",
        ) + self
            .community_connections
            .revoke_connections(&denied(&audio)))
    }

    /// Revalidate every authenticated root and audio socket against current
    /// community membership, agent ownership, and ban state.
    ///
    /// The loop bounds a scan to four concurrent writer queries, 500
    /// authorization targets per query, and five seconds total. It fails closed
    /// when an authoritative answer remains unavailable for ten seconds.
    pub async fn revalidate_live_authorizations(&self) -> usize {
        let db = self.db.clone();
        let lookup: LiveAuthorizationBatchLookup = Arc::new(move |targets| {
            let db = db.clone();
            Box::pin(async move { db.live_authorization_state_batch(&targets).await })
        });
        let report = revalidate_live_authorization_sessions(
            &self.community_connections,
            &self.conn_manager,
            self.config.require_relay_membership,
            self.config.allow_nip_oa_auth,
            &self.community_revalidator_cancel,
            lookup,
        )
        .await;
        if report.closed_sessions > 0 {
            tracing::info!(
                closed = report.closed_sessions,
                checked_targets = report.checked_targets,
                failed_targets = report.failed_targets,
                "closed live sessions whose current authorization could not be retained"
            );
        }
        report.closed_sessions
    }

    /// Get accessible channel IDs with a 10-second cache. Falls back to DB on miss.
    ///
    /// The open half is shared by every reader in the community and its
    /// cross-pod invalidation is best-effort, so a cached set is served only
    /// for [`OPEN_CHANNELS_MAX_AGE`] after its read's connection checkout: a
    /// channel that left the open set on another pod is granted from the
    /// cache for at most that long. A caller whose own read straddles a
    /// revocation gets what that read saw, as with any uncached read.
    pub async fn get_accessible_channel_ids_cached(
        &self,
        community_id: CommunityId,
        pubkey: &[u8],
    ) -> Result<Vec<Uuid>, buzz_db::DbError> {
        Ok(self
            .get_channel_access_cached(community_id, pubkey)
            .await?
            .implicit)
    }

    /// [`Self::get_accessible_channel_ids_cached`] as `implicit`, plus the
    /// reader's named-only channels from the same two cached reads (see
    /// [`ChannelAccess::named_only`]).
    pub async fn get_channel_access_cached(
        &self,
        community_id: CommunityId,
        pubkey: &[u8],
    ) -> Result<ChannelAccess, buzz_db::DbError> {
        let user = user_scope(community_id, pubkey)?;
        let (member, member_read) = self
            .member_channels(
                (community_id, pubkey.to_vec()),
                self.db.get_member_channels_read_at(user),
            )
            .await?;
        let open = self
            .open_channels(
                community_id,
                self.db
                    .get_listed_open_channels_read_at(Scope::Home(community_id)),
            )
            .await?;
        let mut implicit = member.implicit.clone();
        buzz_db::channel_members::merge_channel_ids(&mut implicit, &open.ids);
        Ok(ChannelAccess {
            implicit,
            member,
            open: Some(open),
            member_read,
        })
    }

    /// Whether `channel_id` is in the reader's implicit channel set: what
    /// `get_channel_access_cached(..).implicit.contains(&channel_id)` answers,
    /// from the same two cached halves but without building the set. The
    /// member half is checked first, and the listed-open half is read only for
    /// a channel it does not hold. A fan-out gate asks this once per reader per
    /// event, so it must not clone and merge every channel the reader has.
    pub async fn can_read_channel_cached(
        &self,
        community_id: CommunityId,
        pubkey: &[u8],
        channel_id: Uuid,
    ) -> Result<bool, buzz_db::DbError> {
        let user = user_scope(community_id, pubkey)?;
        let (member, _) = self
            .member_channels(
                (community_id, pubkey.to_vec()),
                self.db.get_member_channels_read_at(user),
            )
            .await?;
        if member.implicit.contains(&channel_id) {
            return Ok(true);
        }
        let open = self
            .open_channels(
                community_id,
                self.db
                    .get_listed_open_channels_read_at(Scope::Home(community_id)),
            )
            .await?;
        Ok(open.ids.contains(&channel_id))
    }

    /// Re-reads `access`'s member half from the database, skipping the cached
    /// entry, and rebuilds its implicit set. The open half is kept. A member
    /// half this request already read itself (a cache miss) is kept as is.
    ///
    /// For a request that must see the reader's own just-accepted membership
    /// write (a strong read), such as a system channel it just created. Its
    /// own writes are member rows, so a fresh member half finds them even on a
    /// pod that has not yet received the write's invalidation. The read is
    /// the reader's own: it never waits on another request's read, which may
    /// have begun before the write. It also drops a membership this pod still
    /// caches after a removal elsewhere.
    pub async fn refresh_member_channels(
        &self,
        community_id: CommunityId,
        pubkey: &[u8],
        access: &mut ChannelAccess,
    ) -> Result<(), buzz_db::DbError> {
        if access.member_read {
            return Ok(());
        }
        let user = user_scope(community_id, pubkey)?;
        self.refresh_member_channels_from(
            (community_id, pubkey.to_vec()),
            self.db.get_member_channels_read_at(user),
            access,
        )
        .await
    }

    /// [`Self::refresh_member_channels`] with the member half from `read`.
    async fn refresh_member_channels_from(
        &self,
        key: (CommunityId, Vec<u8>),
        read: impl std::future::Future<
            Output = Result<
                buzz_db::ReadAt<buzz_db::channel_members::ChannelSet>,
                buzz_db::DbError,
            >,
        >,
        access: &mut ChannelAccess,
    ) -> Result<(), buzz_db::DbError> {
        access.member = self.read_member_channels(key, read).await?;
        access.member_read = true;
        access.implicit = access.member.implicit.clone();
        if let Some(open) = &access.open {
            buzz_db::channel_members::merge_channel_ids(&mut access.implicit, &open.ids);
        }
        Ok(())
    }

    /// The member half for `key` from [`Self::member_channels_cache`] while it
    /// is younger than [`MEMBER_CHANNELS_MAX_AGE`], else from `read`, and
    /// whether it came from `read`.
    ///
    /// A read answers its own request, but is cached only if no invalidation
    /// for its key ran while it read. Otherwise a read that saw a membership
    /// just before its removal would grant it to later requests for the
    /// entry's whole life.
    async fn member_channels(
        &self,
        key: (CommunityId, Vec<u8>),
        read: impl std::future::Future<
            Output = Result<
                buzz_db::ReadAt<buzz_db::channel_members::ChannelSet>,
                buzz_db::DbError,
            >,
        >,
    ) -> Result<(Arc<buzz_db::channel_members::ChannelSet>, bool), buzz_db::DbError> {
        if let Some(cached) = self
            .member_channels_cache
            .get(&key)
            .filter(|member| member.read_at.elapsed() < MEMBER_CHANNELS_MAX_AGE)
        {
            metrics::counter!("buzz_accessible_channels_cache_hits_total").increment(1);
            return Ok((cached.set, false));
        }
        metrics::counter!("buzz_accessible_channels_cache_misses_total").increment(1);
        Ok((self.read_member_channels(key, read).await?, true))
    }

    /// [`Self::member_channels`] without whether it read.
    #[cfg(test)]
    async fn member_channels_set(
        &self,
        key: (CommunityId, Vec<u8>),
        read: impl std::future::Future<
            Output = Result<
                buzz_db::ReadAt<buzz_db::channel_members::ChannelSet>,
                buzz_db::DbError,
            >,
        >,
    ) -> Result<Arc<buzz_db::channel_members::ChannelSet>, buzz_db::DbError> {
        Ok(self.member_channels(key, read).await?.0)
    }

    /// Reads the member half for `key` and caches it if no invalidation for
    /// `key` ran while it read (see [`Self::member_channels`]).
    async fn read_member_channels(
        &self,
        key: (CommunityId, Vec<u8>),
        read: impl std::future::Future<
            Output = Result<
                buzz_db::ReadAt<buzz_db::channel_members::ChannelSet>,
                buzz_db::DbError,
            >,
        >,
    ) -> Result<Arc<buzz_db::channel_members::ChannelSet>, buzz_db::DbError> {
        let load = self.member_channels_loads.begin(&key);
        let read = read.await?;
        let member = MemberChannels {
            set: Arc::new(read.value),
            read_at: read.read_at,
        };
        let set = member.set.clone();
        self.member_channels_loads.publish(&key, load, || {
            self.member_channels_cache.insert(key.clone(), member);
        });
        Ok(set)
    }

    /// The community's open set from [`Self::open_channels_cache`] while it
    /// is younger than [`OPEN_CHANNELS_MAX_AGE`], else from a fresh read.
    ///
    /// Concurrent misses share one read: the first takes the community's
    /// gate in [`Self::open_channels_reads`] and reads; the rest wait for it
    /// to finish and use its set. A waiter whose leader failed or was
    /// cancelled reads on its own rather than queueing behind another leader.
    /// A waiter also stops waiting once the leader has had the writer pool's
    /// acquire timeout plus [`SHARED_READ_STATEMENT_WAIT`], and reads on its
    /// own, so a leader whose read hangs stalls its waiters at most that long.
    ///
    /// As with [`Self::member_channels`], a read answers its own request but
    /// is cached only if no invalidation for its community ran while it read.
    async fn open_channels(
        &self,
        community_id: CommunityId,
        read: impl std::future::Future<
            Output = Result<
                buzz_db::ReadAt<buzz_db::channel_members::ChannelSet>,
                buzz_db::DbError,
            >,
        >,
    ) -> Result<Arc<OpenChannels>, buzz_db::DbError> {
        let fresh = || {
            self.open_channels_cache
                .get(&community_id)
                .filter(|open| open.read_at.elapsed() < OPEN_CHANNELS_MAX_AGE)
        };
        if let Some(open) = fresh() {
            metrics::counter!("buzz_open_channels_cache_hits_total").increment(1);
            return Ok(open);
        }
        let _turn = self.open_channels_reads.turn(community_id).await;
        if let Some(open) = fresh() {
            metrics::counter!("buzz_open_channels_cache_hits_total").increment(1);
            return Ok(open);
        }
        let reason = if self.open_channels_cache.contains_key(&community_id) {
            "expired"
        } else {
            "absent"
        };
        metrics::counter!("buzz_open_channels_cache_misses_total", "reason" => reason).increment(1);
        let load = self.open_channels_loads.begin(&community_id);
        let read = read.await?;
        let open = Arc::new(OpenChannels {
            ids: read.value.implicit,
            named_only: read.value.named_only,
            read_at: read.read_at,
        });
        self.open_channels_loads.publish(&community_id, load, || {
            self.open_channels_cache.insert(community_id, open.clone());
        });
        Ok(open)
    }

    /// Seeds a fresh restriction-cache entry for `key` without touching the
    /// database.
    #[cfg(test)]
    pub(crate) fn seed_restriction(
        &self,
        key: (CommunityId, Vec<u8>),
        state: buzz_db::moderation::RestrictionState,
    ) {
        self.restriction_cache.seed(key, state);
    }

    /// Seeds a fresh member-channels entry for `key` without touching the
    /// database.
    #[cfg(test)]
    pub(crate) fn seed_member_channels(
        &self,
        key: (CommunityId, Vec<u8>),
        set: buzz_db::channel_members::ChannelSet,
    ) {
        self.member_channels_cache.insert(
            key,
            MemberChannels {
                set: Arc::new(set),
                read_at: Instant::now(),
            },
        );
    }

    /// Seeds both accessible-channel caches so `pubkey` reads exactly
    /// `channels`, with no open channels, without touching the database.
    #[cfg(test)]
    pub(crate) fn seed_accessible_channels(
        &self,
        community_id: CommunityId,
        pubkey: Vec<u8>,
        channels: Vec<Uuid>,
    ) {
        self.seed_member_channels(
            (community_id, pubkey),
            buzz_db::channel_members::ChannelSet {
                implicit: channels,
                named_only: Vec::new(),
            },
        );
        self.open_channels_cache.insert(
            community_id,
            Arc::new(OpenChannels {
                ids: Vec::new(),
                named_only: Vec::new(),
                read_at: Instant::now(),
            }),
        );
    }

    /// Channel visibility string. Caches only `private` (10s); never caches a
    /// non-private value.
    ///
    /// The fan-out access gate fails open on a non-private result, so a stale
    /// cached `open` on another node would mask the filter for the whole TTL
    /// after an open->private flip (no cross-node cache invalidation). Caching
    /// only `private` keeps the cache fail-safe: the worst stale entry is an
    /// over-restrictive `private` (drops non-members on a now-open channel for
    /// <=10s), never a leak.
    ///
    /// `prefetched` lets a caller that already holds the channel row for this
    /// request (ingest's once-per-request fetch, E1 §4.8) reuse it instead of
    /// re-SELECTing. The gate is unchanged: a cached `private` still wins over
    /// the prefetched row (the cache is fail-safe by design), and a `private`
    /// read from the row still populates the cache. With `Some(row)` this
    /// method performs no DB I/O and cannot error.
    pub async fn channel_visibility_cached(
        &self,
        community_id: CommunityId,
        channel_id: Uuid,
        prefetched: Option<&buzz_db::channel::ChannelRecord>,
    ) -> Result<String, buzz_db::DbError> {
        if let Some(cached) = self
            .channel_visibility_cache
            .get(&(community_id, channel_id))
        {
            return Ok(cached);
        }
        let visibility = match prefetched {
            Some(row) => row.visibility.clone(),
            None => {
                self.db
                    .get_channel(Scope::Channel(community_id, channel_id))
                    .await?
                    .visibility
            }
        };
        if visibility == "private" {
            self.channel_visibility_cache
                .insert((community_id, channel_id), visibility.clone());
        }
        Ok(visibility)
    }
}

/// A channel-visibility read resolved at ingest and threaded through to
/// fan-out within the same request (E1 phase-2, §4.8 phase-2 addendum).
///
/// The community and channel ids the visibility was resolved under travel
/// with the value so it can never be consulted for a different channel or
/// community's fan-out (channel UUIDs collide across communities —
/// `Inv_LabelPropagation`). Consumers must treat a missing/mismatched bundle
/// as "no threaded visibility" and fall back to a fresh fail-closed lookup —
/// never as "assume open".
#[derive(Debug, Clone)]
pub struct ThreadedChannelVisibility {
    /// Community the visibility was resolved under (server-resolved tenant).
    pub community_id: CommunityId,
    /// Channel the visibility was resolved for.
    pub channel_id: Uuid,
    /// The visibility string read at ingest (`"open"` / `"private"` / ...).
    pub visibility: String,
}

/// Handle for graceful audit worker shutdown.
///
/// Signals the worker to stop accepting new entries, drain its buffer,
/// and exit. Independent of `Arc<AppState>` lifetime — works even when
/// background tasks (reaper, pubsub, health) still hold state clones.
pub struct AuditShutdownHandle {
    cancel: CancellationToken,
    handle: JoinHandle<()>,
}

impl AuditShutdownHandle {
    /// Signal the audit worker to drain and wait up to `timeout` for it to finish.
    pub async fn drain(self, timeout: std::time::Duration) {
        self.cancel.cancel();
        match tokio::time::timeout(timeout, self.handle).await {
            Ok(Ok(())) => tracing::info!("Audit worker drained cleanly"),
            Ok(Err(e)) => tracing::error!("Audit worker panicked: {e}"),
            Err(_) => tracing::error!(
                ?timeout,
                "Audit worker did not drain in time — exiting anyway"
            ),
        }
    }
}

/// Construct the NIP-FI assertion verifier + JWKS source from `config.nip_fi`.
///
/// Only evaluating modes construct these components. Off and repair mode
/// need no verifier or outbound JWKS traffic. The JWKS source is shared via `Arc`.
/// The source starts empty; HTTP admission returns `authorization_unavailable`
/// (503) until the startup warm in `main.rs` succeeds. [FI-TRACE-DEPENDENCY-FAIL-CLOSED]
type NipFiComponents = (
    Option<Arc<dyn buzz_auth::VerifyAssertion>>,
    Option<Arc<buzz_auth::ProductionJwksSource>>,
);

fn build_nip_fi_components(config: &crate::config::Config) -> NipFiComponents {
    use buzz_auth::{FederatedAssertionVerifier, HttpJwksFetcher, ProductionJwksSource};

    if !config.nip_fi.mode.evaluates() || config.nip_fi.is_virtual_only() {
        // Off: no enforcement. DenyProtected: verifier never consulted (always 503).
        // Virtual-only: explicit BUZZ_NIP_FI_ISSUERS=[]; no external JWT issuers or JWKS.
        return (None, None);
    }

    let source =
        match ProductionJwksSource::new(config.nip_fi.jwks_configs.clone(), HttpJwksFetcher::new())
        {
            Some(s) => Arc::new(s),
            None => {
                tracing::error!(
                    "nip-fi: ProductionJwksSource construction returned None despite \
                     passing startup validation — HTTP enforcement unavailable"
                );
                return (None, None);
            }
        };

    let verifier: Arc<dyn buzz_auth::VerifyAssertion> = Arc::new(FederatedAssertionVerifier::new(
        config.nip_fi.registry.clone(),
        Arc::clone(&source),
    ));

    (Some(verifier), Some(source))
}

/// Log a single audit entry with metrics. Extracted so the normal loop
/// and the post-cancel drain share the same logic.
async fn log_audit_entry(audit: &buzz_audit::AuditService, entry: buzz_audit::NewAuditEntry) {
    let t = std::time::Instant::now();
    let mut retry_delay_ms = 50u64;
    let mut retries = 0u64;
    loop {
        match audit.log(entry.clone()).await {
            Ok(_) => {
                metrics::histogram!("buzz_audit_log_seconds").record(t.elapsed().as_secs_f64());
                return;
            }
            Err(error) if is_retryable_append_failure(&error) => {
                retries += 1;
                metrics::counter!("buzz_audit_log_lock_retries_total").increment(1);
                tracing::warn!(
                    retries,
                    retry_delay_ms,
                    "Audit append timed out; preserving entry for retry: {error}"
                );
                tokio::time::sleep(std::time::Duration::from_millis(retry_delay_ms)).await;
                retry_delay_ms = (retry_delay_ms * 2).min(1_000);
            }
            Err(error) => {
                metrics::counter!("buzz_audit_log_errors_total").increment(1);
                tracing::error!("Audit log failed: {error}");
                return;
            }
        }
    }
}

/// Whether an audit append was rolled back by a timeout: `lock_timeout`
/// (`55P03`) while waiting on the audit-chain lock or the community admission
/// lock taken before it, or `statement_timeout` (`57014`) on any statement of
/// the append transaction — a lock wait when the lock timeout is disabled or
/// longer than the writer cap, or a slow head read or insert. The whole
/// append is one transaction, so either code means nothing was written; the
/// entry is kept and retried. `buzz_audit_log_lock_retries_total` keeps its
/// name for dashboard continuity and counts both codes.
/// Admission refusal (`AccessDenied`) is terminal: a quiescing or fenced
/// community refuses for good.
fn is_retryable_append_failure(error: &buzz_audit::AuditError) -> bool {
    match error {
        buzz_audit::AuditError::Database(e) | buzz_audit::AuditError::Admission(e) => {
            e.is_lock_timeout() || e.is_statement_cancelled()
        }
        _ => false,
    }
}

impl std::fmt::Debug for AppState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppState")
            .field("relay_url", &self.config.relay_url)
            .field("max_connections", &self.config.max_connections)
            .finish()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::connection::{AuthState, ConnectionState};
    use std::collections::HashMap;
    use tokio::sync::Mutex;

    /// The cache key conversion keeps all 32 bytes and checks only length.
    #[test]
    fn user_scope_keeps_the_pubkey_bytes_and_rejects_other_lengths() {
        let community = CommunityId::from_uuid(uuid::Uuid::new_v4());
        let keys = nostr::Keys::generate();
        let bytes = keys.public_key().to_bytes();
        match user_scope(community, &bytes).expect("32 bytes") {
            Scope::User(got_community, pubkey) => {
                assert_eq!(got_community, community);
                assert_eq!(pubkey.to_bytes(), bytes);
            }
            other => panic!("expected a user scope, got {other:?}"),
        }

        for len in [0, 31, 33] {
            let err = user_scope(community, &[1u8; 33][..len]).expect_err("wrong length");
            assert!(matches!(err, buzz_db::DbError::InvalidData(_)), "{err:?}");
        }
    }

    #[test]
    fn fi_components_exist_only_in_evaluating_modes_with_external_issuers() {
        let mut config = crate::config::Config::for_test();
        config.nip_fi.source = crate::nip_fi_config::CommunitySource::Database;
        for mode in [buzz_auth::NipFiMode::Shadow, buzz_auth::NipFiMode::Enforce] {
            config.nip_fi.mode = mode;
            let (verifier, jwks) = build_nip_fi_components(&config);
            assert!(
                verifier.is_none() && jwks.is_none(),
                "virtual-only {mode:?}"
            );
        }
        config.nip_fi.jwks_configs = vec![buzz_auth::IssuerJwksConfig {
            issuer: "https://issuer.example".to_owned(),
            contract: buzz_auth::JwksSourceContract::new(
                "https://issuer.example/.well-known/jwks.json".to_owned(),
                300,
                3600,
            )
            .expect("valid test contract"),
        }];
        let keys = &config.nip_fi.jwks_configs[0];
        config.nip_fi.registry.insert(
            buzz_auth::IssuerPolicy::new(
                keys.issuer.clone(),
                vec!["https://community.example".to_owned()],
                buzz_auth::TokenClass::DedicatedNipFi,
                buzz_auth::FreshnessClass::OfflineJwt,
                vec![jsonwebtoken::Algorithm::ES256],
                30,
                3600,
                None,
                keys.contract.clone(),
            )
            .expect("valid external issuer"),
        );
        for source in [
            crate::nip_fi_config::CommunitySource::Env,
            crate::nip_fi_config::CommunitySource::Database,
        ] {
            config.nip_fi.source = source;
            for mode in [
                buzz_auth::NipFiMode::Off,
                buzz_auth::NipFiMode::Shadow,
                buzz_auth::NipFiMode::Enforce,
                buzz_auth::NipFiMode::DenyProtected,
            ] {
                config.nip_fi.mode = mode;
                let (verifier, jwks) = build_nip_fi_components(&config);
                assert_eq!(verifier.is_some(), mode.evaluates(), "{source:?} {mode:?}");
                assert_eq!(jwks.is_some(), mode.evaluates(), "{source:?} {mode:?}");
            }
        }
    }

    /// Helper: create a ConnectionManager with one registered connection.
    /// Returns (manager, conn_id, receiver, ctrl_receiver, cancel,
    /// shared_backpressure_count).
    fn setup_conn(
        buffer_size: usize,
    ) -> (
        ConnectionManager,
        Uuid,
        mpsc::Receiver<WsMessage>,
        mpsc::Receiver<WsMessage>,
        CancellationToken,
        Arc<AtomicU8>,
    ) {
        let mgr = ConnectionManager::new();
        let conn_id = Uuid::new_v4();
        let (tx, rx) = mpsc::channel(buffer_size);
        let (ctrl_tx, ctrl_rx) = mpsc::channel(buffer_size);
        let cancel = CancellationToken::new();
        let bp = Arc::new(AtomicU8::new(0));
        mgr.register(
            conn_id,
            tx,
            ctrl_tx,
            tokio::sync::mpsc::channel(1).0,
            None,
            cancel.clone(),
            buzz_core::tenant::CommunityId::from_uuid(Uuid::nil()),
            Arc::clone(&bp),
            Arc::new(Mutex::new(HashMap::new())),
            3,
            crate::state::CommunityConnectionControl::new(cancel.clone()),
        );
        (mgr, conn_id, rx, ctrl_rx, cancel, bp)
    }

    // ── NIP-FI S4 disconnect/deny witnesses ──
    #[test]
    fn conn_manager_disconnect_nip_fi_ignores_unproven_connection() {
        let mgr = ConnectionManager::new();
        let conn_id = Uuid::new_v4();
        let pubkey = vec![0xabu8; 32];

        let (tx, _rx) = mpsc::channel(8);
        let (ctrl_tx, _ctrl_rx) = mpsc::channel(8);
        let cancel = CancellationToken::new();
        let control = CommunityConnectionControl::new(cancel.clone());
        let reason_rx = control.disconnect_reason();

        mgr.register(
            conn_id,
            tx,
            ctrl_tx,
            mpsc::channel(1).0,
            None,
            cancel.clone(),
            buzz_core::tenant::CommunityId::from_uuid(Uuid::nil()),
            Arc::new(AtomicU8::new(0)),
            Arc::new(Mutex::new(HashMap::new())),
            3,
            control,
        );
        // No set_authenticated_pubkey — simulates pre-NIP-42 state.

        let closed = mgr.disconnect_nip_fi("test-issuer", &pubkey, buzz_auth::DenyScope::WholeKey);

        assert_eq!(closed, 0, "unproven connection must not be closed");
        assert!(!cancel.is_cancelled(), "unproven connection must stay live");
        assert_eq!(
            *reason_rx.borrow(),
            None,
            "reason must remain None for untouched connection",
        );
    }

    // ── Issuer scope: a deny entry keyed (A, K) closes only sessions admitted
    // under A.  A same-key session admitted under B (or with no assertion) is
    // untouched — no cancel, no frame.  [FI-TRACE-DENY-SET]
    #[test]
    fn conn_manager_disconnect_nip_fi_is_issuer_scoped() {
        let mgr = ConnectionManager::new();
        let key = vec![0xabu8; 32];
        let register = |issuer: Option<&str>| {
            let conn_id = Uuid::new_v4();
            let (tx, _rx) = mpsc::channel(8);
            let (ctrl_tx, _ctrl_rx) = mpsc::channel(8);
            let (terminal_ctrl_tx, terminal_ctrl_rx) = mpsc::channel(1);
            let cancel = CancellationToken::new();
            mgr.register(
                conn_id,
                tx,
                ctrl_tx,
                terminal_ctrl_tx,
                None,
                cancel.clone(),
                buzz_core::tenant::CommunityId::from_uuid(Uuid::nil()),
                Arc::new(AtomicU8::new(0)),
                Arc::new(Mutex::new(HashMap::new())),
                3,
                CommunityConnectionControl::new(cancel.clone()),
            );
            mgr.set_authenticated_identity(
                conn_id,
                key.clone(),
                issuer.map(|issuer| NipFiSession::new(issuer, None)),
            );
            (cancel, terminal_ctrl_rx)
        };
        let (cancel_a, mut frames_a) = register(Some("https://issuer-a.example"));
        let (cancel_b, mut frames_b) = register(Some("https://issuer-b.example"));
        let (cancel_none, mut frames_none) = register(None);

        assert_eq!(
            mgr.disconnect_nip_fi(
                "https://issuer-a.example",
                &key,
                buzz_auth::DenyScope::WholeKey
            ),
            1
        );

        assert!(cancel_a.is_cancelled(), "A session must be closed");
        assert!(
            frames_a.try_recv().is_ok(),
            "A session must receive the denial frame"
        );
        assert!(!cancel_b.is_cancelled(), "B session must survive an A deny");
        assert!(
            frames_b.try_recv().is_err(),
            "B session must not get a frame"
        );
        assert!(
            !cancel_none.is_cancelled(),
            "no-assertion session must survive"
        );
        assert!(
            frames_none.try_recv().is_err(),
            "no-assertion session must not get a frame"
        );
    }

    // ── F10: ConnectionManager::disconnect_nip_fi sets AuthorizationDenied ────
    //
    // When the deny-API closes an active root-WS connection via
    // `disconnect_nip_fi`, the `nip_fi_reason_tx` inside `CommunityConnectionControl`
    // must be set to `AuthorizationDenied` before the cancellation fires.
    // The send loop reads this reason via `disconnect_reason.borrow()` and
    // emits a 1008 POLICY close frame instead of a bare Close(None).
    // [FI-TRACE-CLOSE-CODE]
    #[test]
    fn conn_manager_disconnect_nip_fi_sets_authorization_denied_reason() {
        let mgr = ConnectionManager::new();
        let conn_id = Uuid::new_v4();
        let pubkey = vec![0xabu8; 32];

        let (tx, _rx) = mpsc::channel(8);
        let (ctrl_tx, _ctrl_rx) = mpsc::channel(8);
        let (terminal_ctrl_tx, mut terminal_ctrl_rx) = mpsc::channel(1);
        let cancel = CancellationToken::new();
        let control = CommunityConnectionControl::new(cancel.clone());
        let reason_rx = control.disconnect_reason();

        mgr.register(
            conn_id,
            tx,
            ctrl_tx,
            terminal_ctrl_tx,
            None,
            cancel.clone(),
            buzz_core::tenant::CommunityId::from_uuid(Uuid::nil()),
            Arc::new(AtomicU8::new(0)),
            Arc::new(Mutex::new(HashMap::new())),
            3,
            control,
        );
        mgr.set_authenticated_identity(
            conn_id,
            pubkey.clone(),
            Some(NipFiSession::new("test-issuer", None)),
        );

        let closed = mgr.disconnect_nip_fi("test-issuer", &pubkey, buzz_auth::DenyScope::WholeKey);

        assert_eq!(closed, 1, "one matching connection must be closed");
        assert!(cancel.is_cancelled(), "connection token must be cancelled");
        assert_eq!(
            *reason_rx.borrow(),
            Some(CommunityDisconnectReason::AuthorizationDenied),
            "reason must be AuthorizationDenied so the send loop emits 1008 POLICY",
        );
        // Winner-only enqueue: the denial frame is enqueued on terminal_ctrl_tx.
        let frame = terminal_ctrl_rx
            .try_recv()
            .expect("denial frame must be enqueued");
        let WsMessage::Text(text) = frame else {
            panic!("expected Text frame, got {:?}", frame);
        };
        assert!(
            text.contains("authorization denied"),
            "denial frame must contain 'authorization denied'; got: {text}"
        );
    }

    /// Live policy failures close root sockets without attributing them to
    /// the NIP-FI deny set, just as the audio registry does.
    #[test]
    fn live_revalidation_does_not_record_deny_set_revocation() {
        for class in [
            buzz_auth::DenialClass::AuthorizationDenied,
            buzz_auth::DenialClass::AuthorizationUnavailable,
        ] {
            let (records, lines, _, ()) =
                crate::nip_fi_shadow::tests::enforce_observed(async {}, |()| async move {
                    let manager = ConnectionManager::new();
                    let community = buzz_core::CommunityId::from_uuid(Uuid::new_v4());
                    let conn_id = Uuid::new_v4();
                    let key = nostr::Keys::generate().public_key();
                    let (tx, _rx) = mpsc::channel(8);
                    let (ctrl_tx, _ctrl_rx) = mpsc::channel(8);
                    let (terminal_tx, mut terminal_rx) = mpsc::channel(1);
                    let cancel = CancellationToken::new();
                    let control = CommunityConnectionControl::new(cancel.clone());
                    let reason = control.disconnect_reason();
                    control.attach_nip_fi_enforce(crate::nip_fi_shadow::EnforceSession::new(
                        "ws",
                        crate::nip_fi_shadow::BOUND.into(),
                        Some(key),
                    ));
                    control.nip_fi_enforce().expect("attached").admit(key);
                    manager.register(
                        conn_id,
                        tx,
                        ctrl_tx,
                        terminal_tx,
                        None,
                        cancel.clone(),
                        community,
                        Arc::new(AtomicU8::new(0)),
                        Arc::new(Mutex::new(HashMap::new())),
                        3,
                        control,
                    );
                    manager.set_authenticated_identity(
                        conn_id,
                        key.to_bytes().to_vec(),
                        Some(NipFiSession::new("test-issuer", None)),
                    );
                    assert!(manager.disconnect_live_authorization(community, conn_id, class));
                    assert!(cancel.is_cancelled());
                    assert_eq!(
                        *reason.borrow(),
                        Some(
                            if class == buzz_auth::DenialClass::AuthorizationUnavailable {
                                CommunityDisconnectReason::AuthorizationUnavailable
                            } else {
                                CommunityDisconnectReason::AuthorizationDenied
                            }
                        ),
                    );
                    assert!(terminal_rx.try_recv().is_ok(), "terminal denial frame");
                });
            assert_eq!(records.iter().filter(|r| *r == "ws admit/admit").count(), 1);
            assert!(
                records
                    .iter()
                    .all(|r| !r.contains("end/") && !r.contains("deny/")),
                "{class:?} must not be attributed to the deny set: {lines:?}"
            );
        }
    }

    #[test]
    fn nip_fi_disconnect_audio_is_issuer_scoped() {
        let registry = CommunityConnectionRegistry::new();
        let community = CommunityId::from_uuid(Uuid::from_u128(0xce));
        let key = vec![0x42u8; 32];
        let register = |issuer: Option<&str>| {
            let cancel = CancellationToken::new();
            let (terminal_tx, terminal_rx) = mpsc::channel::<WsMessage>(1);
            let control = CommunityConnectionControl::new(cancel.clone());
            control.set_proven_identity(
                key.clone(),
                issuer.map(|issuer| NipFiSession::new(issuer, None)),
            );
            control.set_terminal_frame_sender(terminal_tx);
            let guard = registry.register(Uuid::new_v4(), community, control);
            (cancel, terminal_rx, guard)
        };
        let (cancel_a, mut frames_a, _ga) = register(Some("https://issuer-a.example"));
        let (cancel_b, mut frames_b, _gb) = register(Some("https://issuer-b.example"));
        let (cancel_none, mut frames_none, _gn) = register(None);

        assert_eq!(
            registry.disconnect_nip_fi(
                "https://issuer-a.example",
                &key,
                buzz_auth::DenyScope::WholeKey
            ),
            1
        );

        assert!(cancel_a.is_cancelled(), "A audio session must be closed");
        assert!(
            frames_a.try_recv().is_ok(),
            "A audio session must receive the denial frame"
        );
        assert!(
            !cancel_b.is_cancelled(),
            "B audio session must survive an A deny"
        );
        assert!(
            frames_b.try_recv().is_err(),
            "B audio session must not get a frame"
        );
        assert!(
            !cancel_none.is_cancelled(),
            "no-assertion audio session must survive"
        );
        assert!(
            frames_none.try_recv().is_err(),
            "no-assertion audio session must not get a frame"
        );
    }

    #[test]
    fn nip_fi_disconnect_closes_proven_audio_socket_and_sends_policy_close_reason() {
        let registry = CommunityConnectionRegistry::new();
        let community = CommunityId::from_uuid(Uuid::from_u128(0xca));
        let target_pubkey = vec![0x42u8; 32];

        let cancel = CancellationToken::new();
        let control = CommunityConnectionControl::new(cancel.clone());
        let reason_rx = control.disconnect_reason();
        control.set_proven_identity(
            target_pubkey.clone(),
            Some(NipFiSession::new("test-issuer", None)),
        );
        let _guard = registry.register(Uuid::new_v4(), community, control);

        assert_eq!(
            registry.disconnect_nip_fi(
                "test-issuer",
                &target_pubkey,
                buzz_auth::DenyScope::WholeKey
            ),
            1
        );
        assert!(cancel.is_cancelled(), "audio socket must be cancelled");
        assert_eq!(
            *reason_rx.borrow(),
            Some(CommunityDisconnectReason::AuthorizationDenied),
            "close reason must be AuthorizationDenied so send_loop sends 1008"
        );
    }

    /// A disconnect of an owner reaches its agents' sockets on both the root
    /// manager and the audio registry, and leaves the owner's other issuer and
    /// ownerless sockets of the same key alone.
    #[test]
    fn nip_fi_owner_disconnect_closes_owned_agent_sockets_on_root_and_audio() {
        let (agent, owner) = (vec![0x51u8; 32], [0x52u8; 32]);
        let community = CommunityId::from_uuid(Uuid::from_u128(0xcb));
        let owned = Some(NipFiSession::new("test-issuer", Some(owner)));

        let mgr = ConnectionManager::new();
        let root_conn = |session: Option<NipFiSession>| {
            let conn_id = Uuid::new_v4();
            let cancel = CancellationToken::new();
            mgr.register(
                conn_id,
                mpsc::channel(8).0,
                mpsc::channel(8).0,
                mpsc::channel(1).0,
                None,
                cancel.clone(),
                community,
                Arc::new(AtomicU8::new(0)),
                Arc::new(Mutex::new(HashMap::new())),
                3,
                CommunityConnectionControl::new(cancel.clone()),
            );
            mgr.set_authenticated_identity(conn_id, agent.clone(), session);
            cancel
        };
        let root_owned = root_conn(owned.clone());
        let root_other_issuer = root_conn(Some(NipFiSession::new("other-issuer", Some(owner))));
        let root_ownerless = root_conn(Some(NipFiSession::new("test-issuer", None)));

        let registry = CommunityConnectionRegistry::new();
        let audio_cancel = CancellationToken::new();
        let audio = CommunityConnectionControl::new(audio_cancel.clone());
        audio.set_proven_identity(agent.clone(), owned);
        let _guard = registry.register(Uuid::new_v4(), community, audio);

        assert_eq!(
            mgr.disconnect_nip_fi("test-issuer", &owner, buzz_auth::DenyScope::WholeKey),
            1
        );
        assert_eq!(
            registry.disconnect_nip_fi("test-issuer", &owner, buzz_auth::DenyScope::WholeKey),
            1
        );
        assert!(root_owned.is_cancelled() && audio_cancel.is_cancelled());
        assert!(!root_other_issuer.is_cancelled());
        assert!(!root_ownerless.is_cancelled());
    }

    #[test]
    fn nip_fi_disconnect_closes_target_audio_only_and_preserves_collocated_peer() {
        // Two audio sockets in the same community: only the target's is closed.
        let registry = CommunityConnectionRegistry::new();
        let community = CommunityId::from_uuid(Uuid::from_u128(0xcd));
        let target_pubkey = vec![0x42u8; 32];
        let peer_pubkey = vec![0x55u8; 32];

        let target_cancel = CancellationToken::new();
        let target_control = CommunityConnectionControl::new(target_cancel.clone());
        target_control.set_proven_identity(
            target_pubkey.clone(),
            Some(NipFiSession::new("test-issuer", None)),
        );
        let _target_guard = registry.register(Uuid::new_v4(), community, target_control);

        let peer_cancel = CancellationToken::new();
        let peer_control = CommunityConnectionControl::new(peer_cancel.clone());
        peer_control.set_proven_identity(peer_pubkey, Some(NipFiSession::new("test-issuer", None)));
        let _peer_guard = registry.register(Uuid::new_v4(), community, peer_control);

        assert_eq!(
            registry.disconnect_nip_fi(
                "test-issuer",
                &target_pubkey,
                buzz_auth::DenyScope::WholeKey
            ),
            1
        );
        assert!(
            target_cancel.is_cancelled(),
            "target audio socket must be cancelled"
        );
        assert!(
            !peer_cancel.is_cancelled(),
            "collocated peer must remain connected"
        );
    }

    #[test]
    fn nip_fi_disconnect_does_not_close_different_pubkey_audio_socket() {
        // A socket whose proven pubkey is different from the target must not
        // be closed — the scan must be key-exact.
        let registry = CommunityConnectionRegistry::new();
        let community = CommunityId::from_uuid(Uuid::from_u128(0xcc));
        let target_pubkey = vec![0x42u8; 32];
        let other_pubkey = vec![0x99u8; 32];

        let cancel = CancellationToken::new();
        let control = CommunityConnectionControl::new(cancel.clone());
        control.set_proven_identity(other_pubkey, Some(NipFiSession::new("test-issuer", None)));
        let _guard = registry.register(Uuid::new_v4(), community, control);

        assert_eq!(
            registry.disconnect_nip_fi(
                "test-issuer",
                &target_pubkey,
                buzz_auth::DenyScope::WholeKey
            ),
            0
        );
        assert!(
            !cancel.is_cancelled(),
            "different-key socket must not be touched"
        );
    }

    #[test]
    fn nip_fi_disconnect_does_not_close_unproven_audio_socket() {
        // A socket that registered but has not yet completed NIP-42 auth (no
        // proven pubkey) must not be touched by a targeted disconnect.
        let registry = CommunityConnectionRegistry::new();
        let community = CommunityId::from_uuid(Uuid::from_u128(0xcb));
        let target_pubkey = vec![0x42u8; 32];

        let cancel = CancellationToken::new();
        let control = CommunityConnectionControl::new(cancel.clone());
        // Intentionally skip set_proven_pubkey — simulates pre-auth state.
        let _guard = registry.register(Uuid::new_v4(), community, control);

        assert_eq!(
            registry.disconnect_nip_fi(
                "test-issuer",
                &target_pubkey,
                buzz_auth::DenyScope::WholeKey
            ),
            0
        );
        assert!(
            !cancel.is_cancelled(),
            "pre-auth socket must not be touched"
        );
    }

    #[test]
    fn community_disconnect_then_nip_fi_keeps_community_deleted_reason() {
        // A community close fires first, AuthorizationDenied arrives second.
        // The slot must retain the community reason, archived or deleted.
        for reason in [
            CommunityDisconnectReason::CommunityDeleted,
            CommunityDisconnectReason::CommunityArchived,
        ] {
            let cancel = CancellationToken::new();
            let control = CommunityConnectionControl::new(cancel.clone());
            let reason_rx = control.disconnect_reason();

            // First writer: the community reason (via disconnect_community).
            control.disconnect_community(reason);
            // Second writer: AuthorizationDenied — must be ignored (via disconnect_nip_fi).
            control.disconnect_nip_fi();

            assert_eq!(
                *reason_rx.borrow(),
                Some(reason),
                "{reason:?} (first writer) must not be clobbered by AuthorizationDenied"
            );
        }
    }

    /// An enforced socket's NIP-FI end is recorded only by the terminal
    /// transition that wins: a revocation (either registry's scan) or the
    /// deadline after a community close or a cancellation records nothing,
    /// while one that wins records its end once, even when a community close
    /// follows. Mutation: dropping the cancellation guard in
    /// `publish_authorization_denied` records an end for `Cancel`.
    #[test]
    fn enforce_end_is_recorded_only_by_the_winning_terminal() {
        #[derive(Clone, Copy, Debug)]
        enum First {
            Community,
            Cancel,
            NipFi,
        }
        for nip_fi in ["root_scan", "audio_scan", "deadline"] {
            let end = if nip_fi == "deadline" {
                "ws end/expired"
            } else {
                "ws end/revoked"
            };
            for (first, expected) in [
                (First::Community, &[][..]),
                (First::Cancel, &[][..]),
                (First::NipFi, &[end][..]),
            ] {
                let (records, lines, _, ()) =
                    crate::nip_fi_shadow::tests::enforce_observed(async {}, |()| async move {
                        let (terminal_tx, _terminal_rx) = tokio::sync::mpsc::channel(1);
                        let cancel = CancellationToken::new();
                        let control = CommunityConnectionControl::new(cancel.clone());
                        control.set_terminal_frame_sender(terminal_tx.clone());
                        let key = nostr::Keys::generate().public_key();
                        control.attach_nip_fi_enforce(crate::nip_fi_shadow::EnforceSession::new(
                            "ws",
                            crate::nip_fi_shadow::BOUND.into(),
                            Some(key),
                        ));
                        control.nip_fi_enforce().expect("attached").admit(key);
                        let fi = || match nip_fi {
                            "root_scan" => control.manager_disconnect_nip_fi(&terminal_tx),
                            "audio_scan" => control.disconnect_nip_fi(),
                            _ => control.expire_authorization(
                                &terminal_tx,
                                crate::nip_fi_session::NipFiWsRoute::Root,
                            ),
                        };
                        match first {
                            First::Community => {
                                control.disconnect_community(
                                    CommunityDisconnectReason::CommunityArchived,
                                );
                                fi();
                            }
                            First::Cancel => {
                                cancel.cancel();
                                fi();
                            }
                            First::NipFi => {
                                fi();
                                control.disconnect_community(
                                    CommunityDisconnectReason::CommunityDeleted,
                                );
                            }
                        }
                    });
                let admitted = records.iter().filter(|r| *r == "ws admit/admit").count();
                assert_eq!(admitted, 1, "{nip_fi} {first:?}");
                let ends: Vec<_> = records.iter().filter(|r| r.contains("end/")).collect();
                assert_eq!(ends, expected, "{nip_fi} {first:?}: {lines:?}");
            }
        }
    }

    #[test]
    fn disconnect_community_wins_reason_losing_nip_fi_does_not_enqueue_frame() {
        // disconnect_community fires first → wins reason → no payload (community
        // closes are intentionally payload-less).
        // disconnect_nip_fi fires second → loses reason → must NOT enqueue a denial
        // frame against the community close.
        for reason in [
            CommunityDisconnectReason::CommunityDeleted,
            CommunityDisconnectReason::CommunityArchived,
        ] {
            let (terminal_tx, mut terminal_rx) = tokio::sync::mpsc::channel(1);

            let cancel = CancellationToken::new();
            let control = CommunityConnectionControl::new(cancel.clone());
            control.set_terminal_frame_sender(terminal_tx);

            // First writer: disconnect_community.
            control.disconnect_community(reason);
            // Second writer: disconnect_nip_fi — loses reason slot.
            control.disconnect_nip_fi();

            assert_eq!(
                *control.disconnect_reason().borrow(),
                Some(reason),
                "{reason:?} must be retained when community wins reason"
            );

            // No frame queued — losing deny must not send an authorization_denied
            // payload against a community close.
            assert!(
                terminal_rx.try_recv().is_err(),
                "losing disconnect_nip_fi must not enqueue a denial frame against {reason:?}"
            );
        }
    }

    #[test]
    fn manager_disconnect_sets_reason_enqueues_frame_then_cancels() {
        // manager_disconnect_nip_fi on a fresh control sets AuthorizationDenied,
        // enqueues the Root denial frame, and cancels the token.
        let (terminal_tx, mut terminal_rx) = tokio::sync::mpsc::channel(1);
        let cancel = CancellationToken::new();
        let control = CommunityConnectionControl::new(cancel.clone());

        control.manager_disconnect_nip_fi(&terminal_tx);
        assert_eq!(
            *control.disconnect_reason().borrow(),
            Some(CommunityDisconnectReason::AuthorizationDenied),
            "manager_disconnect_nip_fi must set AuthorizationDenied"
        );
        let frame = terminal_rx
            .try_recv()
            .expect("manager_disconnect_nip_fi must enqueue a denial frame when it wins");
        let expected = crate::nip_fi_session::denial_frame(
            crate::nip_fi_session::NipFiWsRoute::Root,
            buzz_auth::DenialClass::AuthorizationDenied,
        );
        assert_eq!(
            frame, expected,
            "enqueued frame must be the Root denial frame"
        );
        assert!(
            cancel.is_cancelled(),
            "manager_disconnect_nip_fi must cancel the token"
        );
    }

    /// A relay state whose Redis is deliberately unreachable, so admission
    /// checks resolve to `AdmissionError::Unavailable` without any live
    /// infrastructure. Shared with `crate::rejection`'s tests.
    pub(crate) async fn test_state() -> Arc<AppState> {
        // Fix 5: use Config::for_test() which holds NIP_FI_ENV_LOCK internally. [FI-TRACE-ENV-RACE]
        let mut config = crate::config::Config::for_test();
        config.require_relay_membership = false;
        config.redis_url = "redis://127.0.0.1:1".to_string();
        let pool = sqlx::PgPool::connect_lazy(&config.database_url).expect("lazy pg pool");
        let mut state = (*build_test_state(config, pool).await).clone();
        state.nip_fi_policy = Arc::new(crate::nip_fi_policy::OptionalPolicy);
        Arc::new(state)
    }

    /// The same test state with an unreachable database target. This lets
    /// handler tests deterministically exercise fail-closed database seams
    /// without depending on whether a developer has the normal test database
    /// running. Its pool waits only 100 ms for a connection, so closed-port
    /// targets fail fast; a real database can miss that budget, so tests that
    /// need one use [`test_state_with_database_url_and_pool_options`].
    pub(crate) async fn test_state_with_unreachable_database_url(
        database_url: &str,
    ) -> Arc<AppState> {
        let mut state = (*test_state_with_database_url_and_pool_options(
            database_url,
            sqlx::postgres::PgPoolOptions::new()
                .acquire_timeout(std::time::Duration::from_millis(100)),
        )
        .await)
            .clone();
        state.nip_fi_policy = Arc::new(crate::nip_fi_policy::OptionalPolicy);
        Arc::new(state)
    }

    /// Test state whose config and writer pool both target `database_url`,
    /// with the caller's pool options.
    pub(crate) async fn test_state_with_database_url_and_pool_options(
        database_url: &str,
        options: sqlx::postgres::PgPoolOptions,
    ) -> Arc<AppState> {
        // Fix 5: use Config::for_test() which holds NIP_FI_ENV_LOCK internally. [FI-TRACE-ENV-RACE]
        let mut config = crate::config::Config::for_test();
        config.require_relay_membership = false;
        config.redis_url = "redis://127.0.0.1:1".to_string();
        config.database_url = database_url.to_owned();
        config.read_database_url = None;
        let pool = options
            .connect_lazy(&config.database_url)
            .expect("lazy pg pool");
        build_test_state(config, pool).await
    }

    /// Build test state around a caller-owned writer pool. Production-path
    /// lifecycle tests use this to hold the sole connection as a deterministic
    /// barrier while AUTH waits in the real database acquisition path.
    pub(crate) async fn test_state_with_database_pool(pool: sqlx::PgPool) -> Arc<AppState> {
        // Fix 5: use Config::for_test() which holds NIP_FI_ENV_LOCK internally. [FI-TRACE-ENV-RACE]
        let mut config = crate::config::Config::for_test();
        config.require_relay_membership = false;
        config.redis_url = "redis://127.0.0.1:1".to_string();
        config.read_database_url = None;
        build_test_state(config, pool).await
    }

    pub(crate) async fn build_test_state(
        config: crate::config::Config,
        pool: sqlx::PgPool,
    ) -> Arc<AppState> {
        let db = buzz_db::Db::from_pool(pool.clone());
        let redis_pool = buzz_pubsub::redis_connection(&config.redis_url).expect("redis pool");
        let pubsub = Arc::new(
            buzz_pubsub::PubSubManager::new(&config.redis_url, redis_pool.clone())
                .await
                .expect("pubsub manager"),
        );
        let audit = buzz_audit::AuditService::new(buzz_db::AuditLog::from_pool(pool.clone()));
        let auth = buzz_auth::AuthService::new();
        let search = buzz_search::SearchService::new(buzz_db::SearchStore::from_pool(pool.clone()));
        let workflow_engine = Arc::new(buzz_workflow::WorkflowEngine::new(
            db.clone(),
            buzz_workflow::WorkflowConfig::default(),
        ));
        let media_storage = buzz_media::MediaStorage::new(&config.media).expect("media storage");
        let (state, _audit_shutdown) = AppState::new(
            config,
            db,
            redis_pool,
            audit,
            pubsub,
            auth,
            search,
            workflow_engine,
            nostr::Keys::generate(),
            media_storage,
        );
        Arc::new(state)
    }

    /// The lock an audit-retry test holds while the worker times out on it.
    #[derive(Clone, Copy)]
    enum HeldAuditLock {
        /// The per-community audit-chain lock (`buzz_audit:<community>`).
        AuditChain,
        /// The community deletion lock, held EXCLUSIVE as `begin_quiescing`,
        /// `fence` and `abort` do; audit admission takes it SHARED first.
        CommunityDeletion,
    }

    /// Which timeout cancels the audit append while it waits on the lock.
    #[derive(Clone, Copy)]
    enum AuditWaitTimeout {
        /// `lock_timeout` (55P03).
        Lock,
        /// `statement_timeout` with `lock_timeout` disabled (57014), as under
        /// `BUZZ_DB_LOCK_TIMEOUT_MS=0` with the writer statement cap.
        Statement,
    }

    async fn audit_worker_retries_lock_timeout_until_original_entry_is_appended_once() {
        assert_audit_worker_retries_lock_timeout(HeldAuditLock::AuditChain, AuditWaitTimeout::Lock)
            .await;
    }

    async fn audit_worker_retries_admission_lock_timeout_until_original_entry_is_appended_once() {
        assert_audit_worker_retries_lock_timeout(
            HeldAuditLock::CommunityDeletion,
            AuditWaitTimeout::Lock,
        )
        .await;
    }

    async fn audit_worker_retries_statement_timeout_until_original_entry_is_appended_once() {
        assert_audit_worker_retries_lock_timeout(
            HeldAuditLock::AuditChain,
            AuditWaitTimeout::Statement,
        )
        .await;
    }

    async fn assert_audit_worker_retries_lock_timeout(
        held: HeldAuditLock,
        timeout: AuditWaitTimeout,
    ) {
        let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
        let observer = sqlx::PgPool::connect(&database_url)
            .await
            .expect("connect observer pool");
        let application_name = format!("audit-retry-test-{}", Uuid::new_v4());
        let hook_application_name = application_name.clone();
        let audit_pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .after_connect(move |conn, _meta| {
                let application_name = hook_application_name.clone();
                Box::pin(async move {
                    let (lock_timeout, statement_timeout) = match timeout {
                        AuditWaitTimeout::Lock => ("100", "0"),
                        AuditWaitTimeout::Statement => ("0", "100"),
                    };
                    sqlx::query(
                        "SELECT set_config('application_name', $1, false), \
                                set_config('lock_timeout', $2, false), \
                                set_config('statement_timeout', $3, false)",
                    )
                    .bind(application_name)
                    .bind(lock_timeout)
                    .bind(statement_timeout)
                    .execute(&mut *conn)
                    .await?;
                    Ok(())
                })
            })
            .connect(&database_url)
            .await
            .expect("connect audit pool");

        let community_id = Uuid::new_v4();
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(community_id)
            .bind(format!("audit-retry-{community_id}.example"))
            .execute(&observer)
            .await
            .expect("insert test community");
        let object_id = format!("audit-retry-object-{}", Uuid::new_v4());
        let entry = buzz_audit::NewAuditEntry {
            community_id: CommunityId::from_uuid(community_id),
            action: buzz_audit::AuditAction::EventCreated,
            actor_pubkey: Some(vec![0xab; 32]),
            object_id: Some(object_id.clone()),
            detail: serde_json::json!({"test": "lock-timeout-retry"}),
        };

        // Mirrors buzz_db::audit_log::AUDIT_LOCK_NAMESPACE.
        let lock_key = format!("buzz_audit:{community_id}");
        let mut holder = observer.acquire().await.expect("acquire lock holder");
        match held {
            HeldAuditLock::AuditChain => {
                sqlx::query("SELECT pg_advisory_lock(hashtextextended($1, 0))")
                    .bind(&lock_key)
                    .execute(&mut *holder)
                    .await
            }
            HeldAuditLock::CommunityDeletion => {
                sqlx::query("SELECT pg_advisory_lock(hashtextextended($1, 0))")
                    .bind(buzz_db::deletion::community_deletion_lock_key(
                        buzz_core::CommunityId::from_uuid(community_id),
                    ))
                    .execute(&mut *holder)
                    .await
            }
        }
        .expect("hold lock");

        let audit = Arc::new(AuditService::new(buzz_db::AuditLog::from_pool(audit_pool)));
        let worker = tokio::spawn({
            let audit = Arc::clone(&audit);
            async move { log_audit_entry(&audit, entry).await }
        });

        // Observe one timed-out advisory-lock attempt and then a second wait.
        // Releasing during the first wait would not prove that the worker
        // preserved and retried the original queue entry.
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            let mut saw_first_wait = false;
            let mut saw_retry_gap = false;
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS (\
                         SELECT 1 FROM pg_stat_activity \
                         WHERE application_name = $1 \
                           AND query LIKE 'SELECT pg_advisory_xact_lock%' \
                           AND wait_event = 'advisory'\
                     )",
                )
                .bind(&application_name)
                .fetch_one(&observer)
                .await
                .expect("inspect audit lock waiter");
                if waiting {
                    if saw_retry_gap {
                        break;
                    }
                    saw_first_wait = true;
                } else if saw_first_wait {
                    saw_retry_gap = true;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("audit worker never retried after lock_timeout");

        match held {
            HeldAuditLock::AuditChain => {
                sqlx::query("SELECT pg_advisory_unlock(hashtextextended($1, 0))")
                    .bind(&lock_key)
                    .execute(&mut *holder)
                    .await
            }
            HeldAuditLock::CommunityDeletion => {
                sqlx::query("SELECT pg_advisory_unlock(hashtextextended($1, 0))")
                    .bind(buzz_db::deletion::community_deletion_lock_key(
                        buzz_core::CommunityId::from_uuid(community_id),
                    ))
                    .execute(&mut *holder)
                    .await
            }
        }
        .expect("release lock");
        tokio::time::timeout(std::time::Duration::from_secs(3), worker)
            .await
            .expect("audit worker did not finish after lock release")
            .expect("audit worker task panicked");

        let rows: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_log WHERE community_id = $1 AND object_id = $2",
        )
        .bind(community_id)
        .bind(&object_id)
        .fetch_one(&observer)
        .await
        .expect("count retried audit rows");
        assert_eq!(rows, 1, "the preserved entry must be appended exactly once");

        sqlx::query("DELETE FROM audit_log WHERE community_id = $1 AND object_id = $2")
            .bind(community_id)
            .bind(&object_id)
            .execute(&observer)
            .await
            .expect("remove test audit row");
        sqlx::query("DELETE FROM communities WHERE id = $1")
            .bind(community_id)
            .execute(&observer)
            .await
            .expect("remove test community");
    }

    mod postgres_tests {
        use super::*;
        use buzz_core::channel::{ChannelType, ChannelVisibility};

        /// Starts `misses` concurrent runs of `read` while the pool's only
        /// connection is held for `wait`, checks that every one is still
        /// waiting, then releases the connection.
        async fn behind_held_connection<T, F>(
            pool: &sqlx::PgPool,
            wait: std::time::Duration,
            misses: usize,
            read: impl Fn() -> F,
        ) -> Vec<T>
        where
            T: Send + 'static,
            F: std::future::Future<Output = T> + Send + 'static,
        {
            let held = pool.acquire().await.unwrap();
            let reads = (0..misses)
                .map(|_| tokio::spawn(read()))
                .collect::<Vec<_>>();
            tokio::time::sleep(wait).await;
            assert!(
                reads.iter().all(|read| !read.is_finished()),
                "every miss waits for the connection"
            );
            drop(held);
            let mut results = Vec::with_capacity(misses);
            for read in reads {
                results.push(read.await.expect("join"));
            }
            results
        }

        /// The sum of every counter named `name` in `snapshotter`.
        fn counted(snapshotter: &metrics_util::debugging::Snapshotter, name: &str) -> u64 {
            snapshotter
                .snapshot()
                .into_vec()
                .into_iter()
                .filter(|(key, ..)| key.key().name() == name)
                .map(|(.., value)| match value {
                    metrics_util::debugging::DebugValue::Counter(n) => n,
                    _ => 0,
                })
                .sum()
        }

        /// Concurrent misses on each cache that bounds staleness from its
        /// read, queued behind a held pool connection for longer than the
        /// cache's max age, share one read, and its entry still lands fresh:
        /// waiters wait out the leader's pool wait, and the entry is stamped
        /// at connection checkout, not when the miss began.
        /// Mutations: stamp any of the four entries before the pool wait,
        /// or let waiters give up after the cache's max age → RED.
        #[tokio::test(flavor = "current_thread")]
        #[ignore = "requires Postgres"]
        async fn cache_misses_behind_a_held_pool_share_one_fresh_read() {
            use crate::tenant::HostResolver as _;

            let recorder = metrics_util::debugging::DebuggingRecorder::new();
            let snapshotter = recorder.snapshotter();
            let _recorder = metrics::set_default_local_recorder(&recorder);
            let pool = sqlx::postgres::PgPoolOptions::new()
                .max_connections(1)
                .acquire_timeout(std::time::Duration::from_secs(30))
                .connect(&crate::test_support::database_url())
                .await
                .unwrap();
            let state = test_state_with_database_pool(pool.clone()).await;
            let host = format!("pool-wait-{}.local", Uuid::new_v4());
            let community = state
                .db
                .ensure_configured_community(Scope::Fleet, &host)
                .await
                .unwrap()
                .id;
            let pubkey = vec![6u8; 32];
            // Longer than every 1 s cache's max age, so an entry stamped
            // before its pool wait would expire on insert. The restriction
            // cache shares `FencedCache` with the community-active cache, so
            // that cache's arm below covers its stamping too.
            let wait = TENANT_HOST_CACHE_MAX_AGE
                .max(OPEN_CHANNELS_MAX_AGE)
                .max(crate::community_active::COMMUNITY_ACTIVE_MAX_AGE)
                .max(SHARED_READ_STATEMENT_WAIT)
                + std::time::Duration::from_millis(500);
            let misses = 8;

            behind_held_connection(&pool, wait, misses, || {
                let (reader, key) = (Arc::clone(&state), pubkey.clone());
                async move { reader.restriction_state_cached(community, &key).await }
            })
            .await
            .into_iter()
            .for_each(|read| {
                read.expect("restriction read");
            });
            assert_eq!(
                counted(&snapshotter, "buzz_restriction_cache_misses_total"),
                1
            );
            let (_, read_at) = state
                .restriction_cache
                .entry(&(community, pubkey))
                .expect("restriction entry");
            assert!(read_at.elapsed() < RESTRICTION_CACHE_MAX_AGE);

            let mapped = behind_held_connection(&pool, wait, misses, || {
                let (reader, key) = (Arc::clone(&state), host.clone());
                async move { reader.resolve_host(&key).await }
            })
            .await;
            assert!(mapped
                .into_iter()
                .all(|mapped| mapped.expect("host read") == Some(community)));
            assert_eq!(
                counted(&snapshotter, "buzz_tenant_host_cache_misses_total"),
                1
            );
            let (_, read_at) = state.tenant_host_cache.get(&host).expect("host entry");
            assert!(read_at.elapsed() < TENANT_HOST_CACHE_MAX_AGE);

            behind_held_connection(&pool, wait, misses, || {
                let reader = Arc::clone(&state);
                async move {
                    reader
                        .open_channels(
                            community,
                            reader
                                .db
                                .get_listed_open_channels_read_at(Scope::Home(community)),
                        )
                        .await
                }
            })
            .await
            .into_iter()
            .for_each(|read| {
                read.expect("open-set read");
            });
            assert_eq!(
                counted(&snapshotter, "buzz_open_channels_cache_misses_total"),
                1
            );
            let open = state
                .open_channels_cache
                .get(&community)
                .expect("open-set entry");
            assert!(open.read_at.elapsed() < OPEN_CHANNELS_MAX_AGE);

            let active = behind_held_connection(&pool, wait, misses, || {
                let reader = Arc::clone(&state);
                async move { reader.is_community_active_cached(community).await }
            })
            .await;
            assert!(active
                .into_iter()
                .all(|active| active.expect("community active read")));
            assert_eq!(
                counted(&snapshotter, "buzz_community_active_cache_misses_total"),
                1
            );
            let (_, read_at) = state
                .community_active
                .entry(&community)
                .expect("community active entry");
            assert!(read_at.elapsed() < crate::community_active::COMMUNITY_ACTIVE_MAX_AGE);
        }

        /// A cached "active" never outlives an archive: an archive this pod
        /// applies refuses the next check at once, and one it never hears
        /// about refuses it once the entry is past its max age.
        /// Mutations: drop the invalidation from `apply_community_disconnect`
        /// (the first refusal admits), or serve entries past
        /// `COMMUNITY_ACTIVE_MAX_AGE` (the second admits) → RED.
        #[tokio::test]
        #[ignore = "requires Postgres"]
        async fn archived_community_is_refused_after_invalidation_or_max_age() {
            let state = test_state().await;
            let archive = |community: CommunityId| {
                let pool = state.db.pool().clone();
                async move {
                    sqlx::query_scalar::<_, DateTime<Utc>>(
                        "UPDATE communities SET archived_at = now() WHERE id = $1 RETURNING archived_at",
                    )
                    .bind(community.as_uuid())
                    .fetch_one(&pool)
                    .await
                    .expect("archive")
                }
            };
            let community = |label: &str| {
                let db = state.db.clone();
                let host = format!("{label}-{}.local", Uuid::new_v4());
                async move {
                    db.ensure_configured_community(Scope::Fleet, &host)
                        .await
                        .unwrap()
                        .id
                }
            };

            let applied = community("archive-applied").await;
            assert!(state.is_community_active_cached(applied).await.unwrap());
            let archived_at = archive(applied).await;
            assert!(
                state.is_community_active_cached(applied).await.unwrap(),
                "within its max age the cached answer stands"
            );
            state
                .apply_community_disconnect(applied, Some(archived_at))
                .await
                .expect("disconnect");
            assert!(
                !state.is_community_active_cached(applied).await.unwrap(),
                "an applied archive must refuse the next socket"
            );

            let missed = community("archive-missed").await;
            assert!(state.is_community_active_cached(missed).await.unwrap());
            archive(missed).await;
            tokio::time::sleep(crate::community_active::COMMUNITY_ACTIVE_MAX_AGE).await;
            assert!(
                !state.is_community_active_cached(missed).await.unwrap(),
                "an unheard archive must refuse once the entry expires"
            );
        }

        /// Open-set reads park on a lock on `channels`, where the test counts
        /// them; waiters are counted as they arrive by the clones of the
        /// community's gate they hold. A leader's eight waiters share its
        /// set. When the leader is cancelled, its orphans each pass the gate
        /// and read, none holding it across its own read. When the leader's
        /// read hangs, its waiters stop waiting after the pool's acquire
        /// timeout plus [`SHARED_READ_STATEMENT_WAIT`] and each read on their
        /// own.
        /// Mutations: drop the waiter path (distinct sets in the first
        /// phase), hold the gate across a waiter's own read (the gate never
        /// frees in the second), or wait on the gate with no limit (the third
        /// never gets past one read) → RED.
        #[tokio::test]
        #[ignore = "requires Postgres"]
        async fn open_set_misses_share_one_read_and_orphans_read_concurrently() {
            let database_url = crate::test_support::database_url();
            let state = test_state_with_database_url_and_pool_options(
                &database_url,
                // Bounds how long the hung leader's waiters wait for it.
                sqlx::postgres::PgPoolOptions::new()
                    .max_connections(16)
                    .acquire_timeout(std::time::Duration::from_secs(1)),
            )
            .await;
            let admin = sqlx::PgPool::connect(&database_url).await.unwrap();
            let community = state
                .db
                .ensure_configured_community(
                    Scope::Fleet,
                    &format!("open-set-sf-{}.local", Uuid::new_v4()),
                )
                .await
                .unwrap()
                .id;
            let parked = || async {
                sqlx::query_scalar::<_, i64>(
                    "SELECT count(*) FROM pg_stat_activity \
                     WHERE datname = current_database() AND wait_event_type = 'Lock' \
                     AND query LIKE '%FROM channels%'",
                )
                .fetch_one(&admin)
                .await
                .unwrap()
            };
            // Polls `ready` for up to a generous watchdog; timing is not
            // part of what the test checks.
            async fn eventually(what: &str, mut ready: impl AsyncFnMut() -> bool) {
                let start = Instant::now();
                while start.elapsed() < std::time::Duration::from_secs(10) {
                    if ready().await {
                        return;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                panic!("timed out waiting for {what}");
            }
            let parks = |want: i64| {
                eventually("parked open-set reads", async move || {
                    parked().await >= want
                })
            };
            let misses = |n: usize| {
                (0..n)
                    .map(|_| {
                        let state = Arc::clone(&state);
                        tokio::spawn(async move {
                            state
                                .open_channels(
                                    community,
                                    state
                                        .db
                                        .get_listed_open_channels_read_at(Scope::Home(community)),
                                )
                                .await
                        })
                    })
                    .collect::<Vec<_>>()
            };
            let lock = || async {
                let mut locker = admin.begin().await.unwrap();
                sqlx::query("LOCK TABLE channels IN ACCESS EXCLUSIVE MODE")
                    .execute(&mut *locker)
                    .await
                    .unwrap();
                locker
            };

            // Starts a leader whose read parks on `locker`, then eight
            // misses that have reached its gate.
            let cohort = || async {
                let locker = lock().await;
                let leader = misses(1).remove(0);
                parks(1).await;
                let gate = state
                    .open_channels_reads
                    .gate(&community)
                    .expect("the leader's gate");
                let base = Arc::strong_count(&gate);
                let waiters = misses(8);
                eventually("eight waiters at the gate", async || {
                    Arc::strong_count(&gate) >= base + 8
                })
                .await;
                (locker, leader, gate, waiters)
            };

            let (locker, leader, _gate, waiters) = cohort().await;
            assert_eq!(parked().await, 1, "waiters share the leader's read");
            locker.commit().await.unwrap();
            let mut sets = vec![leader.await.expect("join").expect("open set")];
            for waiter in waiters {
                sets.push(waiter.await.expect("join").expect("open set"));
            }
            assert!(
                sets.iter().all(|set| Arc::ptr_eq(set, &sets[0])),
                "every miss gets the one read's set"
            );

            state.open_channels_cache.invalidate(&community);
            let (locker, leader, gate, orphans) = cohort().await;
            leader.abort();
            // Each orphan passes the gate and reads while the lock still holds
            // every read, so none may keep the gate across its own read.
            eventually("the gate to free", async || gate.try_lock().is_ok()).await;
            // The cancelled leader's backend stays parked, plus one per orphan.
            parks(9).await;
            locker.commit().await.unwrap();
            for orphan in orphans {
                orphan
                    .await
                    .expect("join")
                    .expect("an orphan reads on its own");
            }

            state.open_channels_cache.invalidate(&community);
            let (locker, hung, _gate, waiters) = cohort().await;
            // The leader's read never returns while the lock is held; each
            // waiter gives up on it and its own read parks too.
            parks(9).await;
            assert!(!hung.is_finished(), "the leader's read is still in flight");
            locker.commit().await.unwrap();
            hung.await.expect("join").expect("the leader reads");
            for waiter in waiters {
                waiter
                    .await
                    .expect("join")
                    .expect("a waiter reads on its own");
            }
        }

        /// Cross-pod invalidation is best-effort. With it withheld, a pod may
        /// grant a channel that left the open set on another pod only until
        /// its cached open set is [`OPEN_CHANNELS_MAX_AGE`] old; after that,
        /// neither a new reader nor one whose member half is cached gets it.
        #[tokio::test]
        #[ignore = "requires Postgres"]
        async fn a_lost_open_set_invalidation_grants_a_revoked_channel_only_until_max_age() {
            let database_url = crate::test_support::database_url();
            let writer_pod = test_state_with_database_url_and_pool_options(
                &database_url,
                sqlx::postgres::PgPoolOptions::new(),
            )
            .await;
            let reader_pod = test_state_with_database_url_and_pool_options(
                &database_url,
                sqlx::postgres::PgPoolOptions::new(),
            )
            .await;
            let pool = sqlx::PgPool::connect(&database_url).await.unwrap();
            let community = writer_pod
                .db
                .ensure_configured_community(
                    Scope::Fleet,
                    &format!("open-set-{}.local", Uuid::new_v4()),
                )
                .await
                .unwrap()
                .id;
            let owner = nostr::Keys::generate().public_key().to_bytes();
            let reader = || nostr::Keys::generate().public_key().to_bytes().to_vec();
            let grants = |pubkey: Vec<u8>, channel: Uuid| {
                let reader_pod = &reader_pod;
                async move {
                    reader_pod
                        .get_accessible_channel_ids_cached(community, &pubkey)
                        .await
                        .unwrap()
                        .contains(&channel)
                }
            };

            for revoke in [
                "UPDATE channels SET visibility = 'private' WHERE id = $1",
                "UPDATE channels SET deleted_at = now() WHERE id = $1",
                "UPDATE channels SET unlisted = true WHERE id = $1",
            ] {
                let channel = Uuid::new_v4();
                writer_pod
                    .db
                    .create_channel_with_id(
                        Scope::Channel(community, channel),
                        &format!("open-set-{channel}"),
                        ChannelType::Stream,
                        ChannelVisibility::Open,
                        None,
                        &owner,
                        None,
                    )
                    .await
                    .unwrap();
                reader_pod.invalidate_all_accessible_channels_local(community);
                let early = reader();
                assert!(
                    grants(early.clone(), channel).await,
                    "control: the open channel is readable"
                );

                sqlx::query(revoke)
                    .bind(channel)
                    .execute(&pool)
                    .await
                    .unwrap();
                // Only the writer pod drops its caches; the reader pod never
                // hears of it.
                writer_pod.invalidate_all_accessible_channels_local(community);
                let stale = reader_pod.open_channels_cache.get(&community).unwrap();
                let restamp = |read_at: Instant| {
                    reader_pod.open_channels_cache.insert(
                        community,
                        Arc::new(OpenChannels {
                            ids: stale.ids.clone(),
                            named_only: stale.named_only.clone(),
                            read_at,
                        }),
                    );
                };
                // A cached reader and a fresh stamp keep the control off the
                // database and the clock, however slowly the steps above ran.
                let control = reader();
                reader_pod.seed_member_channels((community, control.clone()), Default::default());
                restamp(Instant::now());
                assert!(
                    grants(control, channel).await,
                    "control: within the max age the reader pod still uses its old open set"
                );

                restamp(Instant::now() - OPEN_CHANNELS_MAX_AGE);
                assert!(
                    !grants(reader(), channel).await,
                    "{revoke}: a new reader was granted a revoked channel past the max age"
                );
                assert!(
                    !grants(early.clone(), channel).await,
                    "{revoke}: a cached reader was granted a revoked channel past the max age"
                );
            }
        }

        #[tokio::test]
        #[ignore = "requires Postgres"]
        async fn audit_worker_retries_lock_timeout_until_original_entry_is_appended_once() {
            super::audit_worker_retries_lock_timeout_until_original_entry_is_appended_once().await;
        }

        #[tokio::test]
        #[ignore = "requires Postgres"]
        async fn audit_worker_retries_admission_lock_timeout_until_original_entry_is_appended_once()
        {
            super::audit_worker_retries_admission_lock_timeout_until_original_entry_is_appended_once()
                .await;
        }

        #[tokio::test]
        #[ignore = "requires Postgres"]
        async fn audit_worker_retries_statement_timeout_until_original_entry_is_appended_once() {
            super::audit_worker_retries_statement_timeout_until_original_entry_is_appended_once()
                .await;
        }
    }

    #[test]
    fn send_to_resets_grace_counter_on_success() {
        let (mgr, id, _rx, _ctrl_rx, _cancel, bp) = setup_conn(16);
        // Simulate prior backpressure.
        bp.store(2, Ordering::Relaxed);
        assert!(mgr.send_to(id, "hello".into()));
        assert_eq!(
            bp.load(Ordering::Relaxed),
            0,
            "successful send should reset counter"
        );
    }

    #[test]
    fn send_to_increments_grace_counter_on_full() {
        // Buffer size 1 — fill it, then the next send is Full.
        let (mgr, id, _rx, _ctrl_rx, cancel, bp) = setup_conn(1);
        assert!(mgr.send_to(id, "fill".into()));
        // Buffer is now full.
        assert!(!mgr.send_to(id, "overflow-1".into()));
        assert_eq!(bp.load(Ordering::Relaxed), 1, "first overflow → count=1");
        assert!(
            !cancel.is_cancelled(),
            "should not cancel on first overflow"
        );

        assert!(!mgr.send_to(id, "overflow-2".into()));
        assert_eq!(bp.load(Ordering::Relaxed), 2);
        assert!(
            !cancel.is_cancelled(),
            "should not cancel on second overflow"
        );
    }

    #[test]
    fn send_to_cancels_after_grace_limit() {
        let (mgr, id, _rx, _ctrl_rx, cancel, _bp) = setup_conn(1);
        assert!(mgr.send_to(id, "fill".into()));
        // Exhaust grace: 3 consecutive Full events (matches grace_limit=3 from setup_conn).
        for _ in 0..3u8 {
            mgr.send_to(id, "overflow".into());
        }
        assert!(
            cancel.is_cancelled(),
            "should cancel after grace_limit overflows"
        );
    }

    #[test]
    fn shared_counter_between_direct_and_fanout() {
        // Verify that ConnectionState::send() and ConnectionManager::send_to()
        // share the same backpressure counter via Arc<AtomicU8>.
        let conn_id = Uuid::new_v4();
        let (tx, _rx) = mpsc::channel(1);
        let (ctrl_tx, _ctrl_rx) = mpsc::channel(8);
        let (terminal_ctrl_tx, _terminal_ctrl_rx) = mpsc::channel(1);
        let cancel = CancellationToken::new();
        let bp = Arc::new(AtomicU8::new(0));

        let conn = ConnectionState {
            refusal_budget: Default::default(),
            conn_id,
            tenant: buzz_core::tenant::TenantContext::resolved(
                buzz_core::tenant::CommunityId::from_uuid(Uuid::nil()),
                "test.local".to_string(),
            ),
            remote_addr: "127.0.0.1:1234".parse().unwrap(),
            auth_state: std::sync::Mutex::new(AuthState::Failed),
            subscriptions: Arc::new(Mutex::new(HashMap::new())),
            send_tx: tx.clone(),
            ctrl_tx,
            terminal_ctrl_tx,
            cancel: cancel.clone(),
            backpressure_count: Arc::clone(&bp),
            grace_limit: 3,
            nip_fi_assertion: None,
            session_deadline: None,
            nip_fi_gate: crate::nip_fi_gate::SessionAdmissionGate::off_mode(cancel.clone()),
            community_control: crate::state::CommunityConnectionControl::new(cancel.clone()),
        };

        let mgr = ConnectionManager::new();
        mgr.register(
            conn_id,
            tx,
            conn.ctrl_tx.clone(),
            tokio::sync::mpsc::channel(1).0,
            None,
            cancel.clone(),
            buzz_core::tenant::CommunityId::from_uuid(Uuid::nil()),
            Arc::clone(&bp),
            Arc::clone(&conn.subscriptions),
            3,
            crate::state::CommunityConnectionControl::new(cancel.clone()),
        );

        // Fill the buffer via direct send.
        assert!(conn.send("fill".into()));
        // Overflow via fan-out.
        assert!(!mgr.send_to(conn_id, "overflow-fanout".into()));
        assert_eq!(
            bp.load(Ordering::Relaxed),
            1,
            "fan-out overflow increments shared counter"
        );
        // Overflow via direct send.
        assert!(!conn.send("overflow-direct".into()));
        assert_eq!(
            bp.load(Ordering::Relaxed),
            2,
            "direct overflow increments same counter"
        );
        // One more fan-out overflow → should cancel (3 consecutive).
        mgr.send_to(conn_id, "overflow-final".into());
        assert!(
            cancel.is_cancelled(),
            "shared counter reached limit via mixed path"
        );
    }

    #[tokio::test]
    async fn tracks_connections_by_authenticated_pubkey_within_community() {
        let mgr = ConnectionManager::new();
        let community_a = buzz_core::tenant::CommunityId::from_uuid(Uuid::from_u128(0xAAAA));
        let community_b = buzz_core::tenant::CommunityId::from_uuid(Uuid::from_u128(0xBBBB));
        let conn_a = Uuid::new_v4();
        let conn_b = Uuid::new_v4();
        let (tx_a, _rx_a) = mpsc::channel(1);
        let (ctrl_tx_a, _ctrl_rx_a) = mpsc::channel(1);
        let (tx_b, _rx_b) = mpsc::channel(1);
        let (ctrl_tx_b, _ctrl_rx_b) = mpsc::channel(1);
        mgr.register(
            conn_a,
            tx_a,
            ctrl_tx_a,
            tokio::sync::mpsc::channel(1).0,
            None,
            CancellationToken::new(),
            community_a,
            Arc::new(AtomicU8::new(0)),
            Arc::new(Mutex::new(HashMap::new())),
            3,
            crate::state::CommunityConnectionControl::new(
                tokio_util::sync::CancellationToken::new(),
            ),
        );
        mgr.register(
            conn_b,
            tx_b,
            ctrl_tx_b,
            tokio::sync::mpsc::channel(1).0,
            None,
            CancellationToken::new(),
            community_b,
            Arc::new(AtomicU8::new(0)),
            Arc::new(Mutex::new(HashMap::new())),
            3,
            crate::state::CommunityConnectionControl::new(
                tokio_util::sync::CancellationToken::new(),
            ),
        );

        let pubkey = vec![7u8; 32];
        mgr.set_authenticated_pubkey(conn_a, pubkey.clone());
        mgr.set_authenticated_pubkey(conn_b, pubkey.clone());

        assert_eq!(
            mgr.connection_ids_for_pubkey_in_community(community_a, &pubkey),
            vec![conn_a]
        );
        assert_eq!(
            mgr.connection_ids_for_pubkey_in_community(community_b, &pubkey),
            vec![conn_b]
        );
        assert!(mgr.subscriptions_for(conn_a).is_some());
        assert!(mgr.subscriptions_for(conn_b).is_some());
    }

    #[tokio::test]
    async fn pubkey_for_conn_returns_authenticated_pubkey() {
        let mgr = ConnectionManager::new();
        let conn_id = Uuid::new_v4();
        let (tx, _rx) = mpsc::channel(1);
        let (ctrl_tx, _ctrl_rx) = mpsc::channel(1);
        let cancel = CancellationToken::new();
        let bp = Arc::new(AtomicU8::new(0));
        let subscriptions = Arc::new(Mutex::new(HashMap::new()));
        mgr.register(
            conn_id,
            tx,
            ctrl_tx,
            tokio::sync::mpsc::channel(1).0,
            None,
            cancel.clone(),
            buzz_core::tenant::CommunityId::from_uuid(Uuid::nil()),
            bp,
            subscriptions,
            3,
            crate::state::CommunityConnectionControl::new(cancel),
        );

        assert_eq!(mgr.pubkey_for_conn(conn_id), None);
        let pubkey = vec![9u8; 32];
        mgr.set_authenticated_pubkey(conn_id, pubkey.clone());
        assert_eq!(mgr.pubkey_for_conn(conn_id), Some(pubkey));
        assert_eq!(mgr.pubkey_for_conn(Uuid::new_v4()), None);
    }

    #[tokio::test]
    async fn accessible_channel_invalidation_is_scoped_to_community() {
        let state = test_state().await;
        let community_a = CommunityId::from_uuid(Uuid::from_u128(0xAAAA));
        let community_b = CommunityId::from_uuid(Uuid::from_u128(0xBBBB));
        let pubkey = vec![7u8; 32];
        let channels_a = vec![Uuid::from_u128(1)];
        let channels_b = vec![Uuid::from_u128(2)];

        state.seed_accessible_channels(community_a, pubkey.clone(), channels_a);
        state.seed_accessible_channels(community_b, pubkey.clone(), channels_b.clone());

        state.invalidate_all_accessible_channels_local(community_a);

        assert_eq!(
            state
                .member_channels_cache
                .get(&(community_a, pubkey.clone())),
            None
        );
        assert!(state.open_channels_cache.get(&community_a).is_none());
        assert_eq!(
            state
                .member_channels_cache
                .get(&(community_b, pubkey.clone()))
                .map(|member| member.set.implicit.clone()),
            Some(channels_b),
            "A's cache drop must not evict B's accessible-channel entry"
        );
        assert!(state.open_channels_cache.get(&community_b).is_some());
    }

    /// A read result whose connection was checked out now.
    fn read_now<T>(value: T) -> buzz_db::ReadAt<T> {
        buzz_db::ReadAt {
            value,
            read_at: Instant::now(),
        }
    }

    /// Yields until a refill of `key` is in flight in `fence`.
    async fn until_loading<K>(fence: &crate::load_fence::LoadFence<K>, key: &K)
    where
        K: std::hash::Hash + Eq + Clone + Send + Sync + 'static,
    {
        for _ in 0..1_000 {
            if fence.is_loading(key) {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("the refill never started");
    }

    mod member_channel_invalidation_tests;

    /// A lookup reports whether it read the member half itself: a miss reads,
    /// a fresh hit does not. A strong read relies on this to skip a second
    /// member read on a cold cache.
    /// Mutation: report a miss as a hit in `member_channels` → RED.
    #[tokio::test]
    async fn a_member_lookup_reports_whether_it_read() {
        use buzz_db::channel_members::ChannelSet;
        let state = test_state().await;
        let key = (
            CommunityId::from_uuid(Uuid::from_u128(0xAAAD)),
            vec![8u8; 32],
        );
        let (_, read) = state
            .member_channels(key.clone(), async { Ok(read_now(ChannelSet::default())) })
            .await
            .expect("read");
        assert!(read, "a miss reads");
        let (_, read) = state
            .member_channels(key, async { panic!("a fresh hit must not read") })
            .await
            .expect("hit");
        assert!(!read, "a hit does not read");
    }

    /// A strong read's member refresh skips a member half its request already
    /// read, and otherwise reads. The database is unreachable, so a read
    /// fails.
    /// Mutation: drop the `member_read` check in `refresh_member_channels` →
    /// RED.
    #[tokio::test]
    async fn a_member_refresh_skips_a_half_its_request_read() {
        let state =
            test_state_with_unreachable_database_url("postgres://buzz@127.0.0.1:1/buzz").await;
        let community = CommunityId::from_uuid(Uuid::from_u128(0xAAAE));
        let pubkey = nostr::Keys::generate().public_key().to_bytes().to_vec();
        let mut read_here = ChannelAccess {
            member_read: true,
            ..Default::default()
        };
        state
            .refresh_member_channels(community, &pubkey, &mut read_here)
            .await
            .expect("a member half this request read is kept");
        let mut cached = ChannelAccess::default();
        assert!(
            state
                .refresh_member_channels(community, &pubkey, &mut cached)
                .await
                .is_err(),
            "a cached member half is read again"
        );
    }

    /// A strong read's member refresh that straddles a membership
    /// invalidation answers its own request but is not cached, and it marks
    /// the half as read by this request.
    /// Mutation: publish without the fence in `read_member_channels`, or
    /// insert into the cache directly in `refresh_member_channels_from` → RED.
    #[tokio::test]
    async fn a_member_refresh_that_straddles_an_invalidation_is_not_cached() {
        use buzz_db::channel_members::ChannelSet;
        let state = test_state().await;
        let community = CommunityId::from_uuid(Uuid::from_u128(0xAAAF));
        let pubkey = vec![9u8; 32];
        let key = (community, pubkey.clone());
        let stale = ChannelSet {
            implicit: Vec::new(),
            named_only: vec![(Uuid::from_u128(2), "system".to_owned())],
        };
        let (release, held) = tokio::sync::oneshot::channel::<()>();
        let refresh = {
            let state = state.clone();
            let key = key.clone();
            let stale = stale.clone();
            tokio::spawn(async move {
                let mut access = ChannelAccess::default();
                state
                    .refresh_member_channels_from(
                        key,
                        async move {
                            held.await.ok();
                            Ok(read_now(stale))
                        },
                        &mut access,
                    )
                    .await
                    .map(|()| access)
            })
        };
        until_loading(&state.member_channels_loads, &key).await;
        state.invalidate_membership_local(community, Uuid::from_u128(2), &pubkey);
        release.send(()).expect("the refresh is waiting");
        let access = refresh.await.expect("join").expect("read");
        assert_eq!(*access.member, stale, "the refresh answers its request");
        assert!(access.member_read);
        assert!(
            state.member_channels_cache.get(&key).is_none(),
            "a refresh that straddles an invalidation is not cached"
        );
    }

    /// Overlapping member reads for one key share a load token, so the first
    /// to finish is cached even while a later miss is still reading. Main
    /// cached every completed read; a newer miss must not stop an older one
    /// from warming the cache under a slow writer.
    /// Mutation: give each refill its own token in `LoadFence::begin` → RED.
    #[tokio::test]
    async fn overlapping_member_reads_cache_the_first_to_finish() {
        use buzz_db::channel_members::ChannelSet;
        let state = test_state().await;
        let key = (
            CommunityId::from_uuid(Uuid::from_u128(0xAAAC)),
            vec![7u8; 32],
        );
        let first = ChannelSet {
            implicit: Vec::new(),
            named_only: vec![(Uuid::from_u128(1), "system".to_owned())],
        };
        let (release_a, held_a) = tokio::sync::oneshot::channel::<()>();
        let a = {
            let state = state.clone();
            let key = key.clone();
            let first = first.clone();
            tokio::spawn(async move {
                state
                    .member_channels_set(key, async move {
                        held_a.await.ok();
                        Ok(read_now(first))
                    })
                    .await
            })
        };
        until_loading(&state.member_channels_loads, &key).await;
        let (started_b, b_started) = tokio::sync::oneshot::channel::<()>();
        let b = {
            let state = state.clone();
            let key = key.clone();
            tokio::spawn(async move {
                state
                    .member_channels_set(key, async move {
                        started_b.send(()).ok();
                        std::future::pending::<()>().await;
                        Ok(read_now(ChannelSet::default()))
                    })
                    .await
            })
        };
        b_started.await.expect("B is reading");
        release_a.send(()).expect("A is waiting");
        let answered = a.await.expect("join").expect("read");
        assert_eq!(*answered, first, "A answers its request");
        assert_eq!(
            state
                .member_channels_cache
                .get(&key)
                .map(|member| (*member.set).clone()),
            Some(first.clone()),
            "the first overlapping read to finish is cached"
        );
        b.abort();
        let served = state
            .member_channels_set(key.clone(), async { Ok(read_now(ChannelSet::default())) })
            .await
            .expect("read");
        assert_eq!(*served, first, "the next lookup is a hit on A's set");
    }

    /// A member snapshot is dated from its read's connection checkout, not
    /// from its insert: one already [`MEMBER_CHANNELS_MAX_AGE`] old when it
    /// is published is not served to the next lookup, so a slow read cannot
    /// stretch a missed peer invalidation past that bound.
    /// Mutation: drop the `read_at` age check on hits → RED.
    #[tokio::test]
    async fn a_member_snapshot_ages_from_its_read_not_its_insert() {
        use buzz_db::channel_members::ChannelSet;
        let state = test_state().await;
        let key = (
            CommunityId::from_uuid(Uuid::from_u128(0xAAAB)),
            vec![7u8; 32],
        );
        let old = ChannelSet {
            implicit: vec![Uuid::from_u128(1)],
            named_only: Vec::new(),
        };
        let aged = buzz_db::ReadAt {
            value: old.clone(),
            read_at: Instant::now()
                .checked_sub(MEMBER_CHANNELS_MAX_AGE)
                .expect("the monotonic clock is older than the max age"),
        };
        state
            .member_channels_set(key.clone(), async { Ok(aged) })
            .await
            .expect("read");
        let next = state
            .member_channels_set(key.clone(), async { Ok(read_now(ChannelSet::default())) })
            .await
            .expect("read");
        assert_eq!(
            *next,
            ChannelSet::default(),
            "a snapshot past its age at publication is read again"
        );
        let again = state
            .member_channels_set(key, async { Ok(read_now(old)) })
            .await
            .expect("read");
        assert_eq!(
            *again,
            ChannelSet::default(),
            "control: a fresh snapshot is served from the cache"
        );
    }

    /// An open-set read that straddles its community's invalidation (an
    /// open channel made private on this pod) answers its own request but
    /// is not cached, so the next request reads again instead of using the
    /// old snapshot. A read with no invalidation is cached.
    /// Mutation: publish the open set without checking its load token, or
    /// drop the token invalidation → RED.
    #[tokio::test]
    async fn an_open_read_that_straddles_an_invalidation_is_not_cached() {
        use buzz_db::channel_members::ChannelSet;
        let state = test_state().await;
        let community = CommunityId::from_uuid(Uuid::from_u128(0xBBBB));
        let revoked = Uuid::from_u128(1);
        let stale = ChannelSet {
            implicit: vec![revoked],
            named_only: vec![(Uuid::from_u128(2), "system".to_owned())],
        };
        let (release, held) = tokio::sync::oneshot::channel::<()>();
        let task = {
            let state = state.clone();
            tokio::spawn(async move {
                state
                    .open_channels(community, async move {
                        held.await.ok();
                        Ok(read_now(stale))
                    })
                    .await
            })
        };
        until_loading(&state.open_channels_loads, &community).await;
        state.invalidate_all_accessible_channels_local(community);
        release.send(()).expect("read is waiting");
        let answered = task.await.expect("join").expect("read");
        assert_eq!(answered.ids, [revoked], "the read answers its request");

        let next = state
            .open_channels(community, async { Ok(read_now(ChannelSet::default())) })
            .await
            .expect("read");
        assert!(
            next.ids.is_empty() && next.named_only.is_empty(),
            "a later request reads again instead of using the straddling snapshot"
        );
        let again = state
            .open_channels(community, async {
                Ok(read_now(ChannelSet {
                    implicit: vec![revoked],
                    named_only: Vec::new(),
                }))
            })
            .await
            .expect("read");
        assert!(
            Arc::ptr_eq(&again, &next),
            "control: a read with no invalidation is cached"
        );
    }

    #[tokio::test]
    async fn accessible_channels_join_member_and_open_halves() {
        let state = test_state().await;
        let community = CommunityId::from_uuid(Uuid::from_u128(0xAAAA));
        let [member, both, open] = [1, 2, 3].map(Uuid::from_u128);
        let reader = vec![7u8; 32];
        state.seed_accessible_channels(community, reader.clone(), vec![member, both]);
        state.open_channels_cache.insert(
            community,
            Arc::new(OpenChannels {
                ids: vec![both, open],
                named_only: Vec::new(),
                read_at: Instant::now(),
            }),
        );

        let ids = state
            .get_accessible_channel_ids_cached(community, &reader)
            .await
            .expect("both halves are cached");
        assert_eq!(ids, vec![member, both, open]);

        // Another reader shares the community's open half.
        let other = vec![8u8; 32];
        state.seed_member_channels((community, other.clone()), Default::default());
        let ids = state
            .get_accessible_channel_ids_cached(community, &other)
            .await
            .expect("both halves are cached");
        assert_eq!(ids, vec![both, open]);
    }

    /// The fan-out gate's membership question answers exactly what the merged
    /// implicit set would, from the two cached halves, and reads the open half
    /// only for a channel the member half lacks. The database is unreachable,
    /// so a read of an absent half fails.
    /// Mutation: build `implicit` from both halves again (or read the open
    /// half first) → RED on the member-only case.
    #[tokio::test]
    async fn can_read_channel_cached_checks_the_halves_without_merging() {
        let state =
            test_state_with_unreachable_database_url("postgres://buzz@127.0.0.1:1/buzz").await;
        let community = CommunityId::from_uuid(Uuid::from_u128(0xAAAA));
        let [member, open, neither] = [1, 2, 3].map(Uuid::from_u128);
        let reader = vec![7u8; 32];

        // Member half only: a member channel is readable without the open half.
        state.seed_member_channels(
            (community, reader.clone()),
            buzz_db::channel_members::ChannelSet {
                implicit: vec![member],
                named_only: Vec::new(),
            },
        );
        assert!(state
            .can_read_channel_cached(community, &reader, member)
            .await
            .expect("the member half answers"),);
        // A channel the member half lacks needs the open half, which is absent
        // and cannot be read: the question fails rather than answering false.
        assert!(
            state
                .can_read_channel_cached(community, &reader, open)
                .await
                .is_err(),
            "an unreadable open half is an error, not a denial"
        );

        // Both halves cached: the union, nothing else.
        state.open_channels_cache.insert(
            community,
            Arc::new(OpenChannels {
                ids: vec![open],
                named_only: vec![(neither, "system".to_string())],
                read_at: Instant::now(),
            }),
        );
        for (channel, expected) in [(member, true), (open, true), (neither, false)] {
            let direct = state
                .can_read_channel_cached(community, &reader, channel)
                .await
                .expect("both halves are cached");
            let merged = state
                .get_channel_access_cached(community, &reader)
                .await
                .expect("both halves are cached")
                .implicit
                .contains(&channel);
            assert_eq!(direct, expected, "{channel}");
            assert_eq!(direct, merged, "same answer as the merged set: {channel}");
        }
    }

    /// Misses that arrive while a read of the community's open set is in
    /// flight wait for it and share its set. The database is unreachable, so
    /// any read of a waiter's own fails. (The leaderless case is
    /// `open_set_misses_share_one_read_and_orphans_read_concurrently`.)
    /// Mutation: drop the waiter path → RED.
    #[tokio::test]
    async fn concurrent_open_channel_misses_share_the_in_flight_read() {
        let state =
            test_state_with_unreachable_database_url("postgres://buzz@127.0.0.1:1/buzz").await;
        let community = CommunityId::from_uuid(Uuid::from_u128(0xAAAA));
        let open = Uuid::from_u128(9);
        let waiters = |state: &Arc<AppState>| {
            (0..8)
                .map(|_| {
                    let state = Arc::clone(state);
                    tokio::spawn(async move {
                        state
                            .open_channels(
                                community,
                                state
                                    .db
                                    .get_listed_open_channels_read_at(Scope::Home(community)),
                            )
                            .await
                    })
                })
                .collect::<Vec<_>>()
        };

        let leader = state
            .open_channels_reads
            .turn(community)
            .await
            .expect("no read in flight");
        let shared = waiters(&state);
        tokio::task::yield_now().await;
        state.open_channels_cache.insert(
            community,
            Arc::new(OpenChannels {
                ids: vec![open],
                named_only: Vec::new(),
                read_at: Instant::now(),
            }),
        );
        drop(leader);
        for waiter in shared {
            let set = waiter.await.expect("join").expect("the leader's set");
            assert_eq!(set.ids, vec![open]);
        }
    }

    /// Restriction and tenant-host misses that arrive while a read of the
    /// same key is in flight wait for it and use its entry. The database is
    /// unreachable, so any read of a waiter's own fails.
    /// Mutation: drop either waiter path → RED.
    #[tokio::test]
    async fn concurrent_restriction_and_host_misses_share_the_in_flight_read() {
        use crate::tenant::HostResolver as _;

        let state =
            test_state_with_unreachable_database_url("postgres://buzz@127.0.0.1:1/buzz").await;
        let community = CommunityId::from_uuid(Uuid::from_u128(0xAAAA));
        let pubkey = vec![5u8; 32];
        let host = "shared-read.local".to_owned();
        let muted = buzz_db::moderation::RestrictionState {
            banned: false,
            own_banned: false,
            muted_until: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
        };
        // On this current-thread runtime a waiter's first poll runs without
        // interruption from its count to its first await, the wait on the
        // leader's gate. Once all have counted, all are waiting at the gate,
        // so none can take the initial cache-hit path when the cache is
        // filled. (The gate's `Arc` count is no proof: the cache may hold a
        // transient clone of its own.)
        async fn enrolled(started: &std::sync::atomic::AtomicUsize, waiters: usize) {
            let start = Instant::now();
            while started.load(std::sync::atomic::Ordering::SeqCst) < waiters {
                // A watchdog only; timing is not part of what is checked.
                assert!(
                    start.elapsed() < std::time::Duration::from_secs(10),
                    "waiters did not reach the gate"
                );
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        }
        fn spawn_waiters<T: Send + 'static, F>(
            started: &Arc<std::sync::atomic::AtomicUsize>,
            read: impl Fn() -> F,
        ) -> Vec<tokio::task::JoinHandle<T>>
        where
            F: std::future::Future<Output = T> + Send + 'static,
        {
            (0..8)
                .map(|_| {
                    let (started, read) = (Arc::clone(started), read());
                    tokio::spawn(async move {
                        started.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        read.await
                    })
                })
                .collect()
        }

        let leader = state
            .restriction_cache
            .reads()
            .turn((community, pubkey.clone()))
            .await
            .expect("no read in flight");
        let started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let waiters = spawn_waiters(&started, || {
            let (state, pubkey) = (Arc::clone(&state), pubkey.clone());
            async move { state.restriction_state_cached(community, &pubkey).await }
        });
        enrolled(&started, waiters.len()).await;
        state.seed_restriction((community, pubkey.clone()), muted.clone());
        drop(leader);
        for waiter in waiters {
            let read = waiter.await.expect("join").expect("the leader's row");
            assert_eq!(read, muted);
        }

        let leader = state
            .tenant_host_reads
            .turn(host.clone())
            .await
            .expect("no read in flight");
        let started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let waiters = spawn_waiters(&started, || {
            let (state, host) = (Arc::clone(&state), host.clone());
            async move { state.resolve_host(&host).await }
        });
        enrolled(&started, waiters.len()).await;
        state
            .tenant_host_cache
            .insert(host.clone(), (community, Instant::now()));
        drop(leader);
        for waiter in waiters {
            let read = waiter.await.expect("join").expect("the leader's mapping");
            assert_eq!(read, Some(community));
        }
    }

    #[tokio::test]
    async fn channel_deleted_invalidation_is_scoped_to_community() {
        let state = test_state().await;
        let community_a = CommunityId::from_uuid(Uuid::from_u128(0xAAAA));
        let community_b = CommunityId::from_uuid(Uuid::from_u128(0xBBBB));
        let channel_id = Uuid::from_u128(1);
        let pubkey = vec![7u8; 32];

        for community in [community_a, community_b] {
            state
                .membership_cache
                .seed_member((community, channel_id, pubkey.clone()), true);
            state.seed_accessible_channels(community, pubkey.clone(), vec![channel_id]);
            state
                .channel_visibility_cache
                .insert((community, channel_id), "private".to_string());
        }

        state.invalidate_channel_deleted_local(community_a);

        assert_eq!(
            state
                .membership_cache
                .cached_member(&(community_a, channel_id, pubkey.clone())),
            None
        );
        assert_eq!(
            state
                .member_channels_cache
                .get(&(community_a, pubkey.clone())),
            None
        );
        assert!(state.open_channels_cache.get(&community_a).is_none());
        assert_eq!(
            state
                .channel_visibility_cache
                .get(&(community_a, channel_id)),
            None
        );
        assert_eq!(
            state
                .membership_cache
                .cached_member(&(community_b, channel_id, pubkey.clone())),
            Some(true)
        );
        assert_eq!(
            state
                .member_channels_cache
                .get(&(community_b, pubkey.clone()))
                .map(|member| member.set.implicit.clone()),
            Some(vec![channel_id])
        );
        assert!(state.open_channels_cache.get(&community_b).is_some());
        assert_eq!(
            state
                .channel_visibility_cache
                .get(&(community_b, channel_id)),
            Some("private".to_string()),
            "A's channel deletion must not evict B's cache entries"
        );
    }

    #[test]
    fn pubkey_disconnect_reaches_only_that_bound_pubkey_in_that_community() {
        let registry = CommunityConnectionRegistry::new();
        let community_a = CommunityId::from_uuid(Uuid::from_u128(0xa));
        let community_b = CommunityId::from_uuid(Uuid::from_u128(0xb));
        let (target, other) = ([1u8; 32], [2u8; 32]);
        let bound = |community, pubkey: Option<[u8; 32]>| {
            let control = CommunityConnectionControl::new(CancellationToken::new());
            if let Some(pubkey) = pubkey {
                control.bind_pubkey(pubkey);
            }
            let guard = registry.register(Uuid::new_v4(), community, control.clone());
            (control, guard)
        };
        let (hit, _g1) = bound(community_a, Some(target));
        let (other_pubkey, _g2) = bound(community_a, Some(other));
        let (other_community, _g3) = bound(community_b, Some(target));
        let (unbound, _g4) = bound(community_a, None);

        assert_eq!(registry.disconnect_pubkey(community_a, &target, false), 1);
        assert!(hit.cancellation_token().is_cancelled());
        assert_eq!(
            *hit.disconnect_reason().borrow(),
            Some(CommunityDisconnectReason::AccessRevoked)
        );
        for untouched in [other_pubkey, other_community, unbound] {
            assert!(!untouched.cancellation_token().is_cancelled());
        }
    }

    #[test]
    fn community_lifecycle_disconnect_covers_socket_types_and_preserves_tenant_fence() {
        let registry = CommunityConnectionRegistry::new();
        let community_a = CommunityId::from_uuid(Uuid::from_u128(0xa));
        let community_b = CommunityId::from_uuid(Uuid::from_u128(0xb));
        let ordinary_a = CancellationToken::new();
        let audio_a = CancellationToken::new();
        let ordinary_b = CancellationToken::new();
        let ordinary_a_control = CommunityConnectionControl::new(ordinary_a.clone());
        let audio_a_control = CommunityConnectionControl::new(audio_a.clone());
        let ordinary_b_control = CommunityConnectionControl::new(ordinary_b.clone());
        let ordinary_a_reason = ordinary_a_control.disconnect_reason();
        let audio_a_reason = audio_a_control.disconnect_reason();
        let ordinary_b_reason = ordinary_b_control.disconnect_reason();
        let _ordinary_a_guard = registry.register(Uuid::new_v4(), community_a, ordinary_a_control);
        let _audio_a_guard = registry.register(Uuid::new_v4(), community_a, audio_a_control);
        let _ordinary_b_guard = registry.register(Uuid::new_v4(), community_b, ordinary_b_control);

        assert_eq!(registry.disconnect_archived_community(community_a), 2);
        assert!(ordinary_a.is_cancelled());
        assert!(audio_a.is_cancelled());
        assert!(!ordinary_b.is_cancelled());
        assert_eq!(
            *ordinary_a_reason.borrow(),
            Some(CommunityDisconnectReason::CommunityArchived)
        );
        assert_eq!(
            *audio_a_reason.borrow(),
            Some(CommunityDisconnectReason::CommunityArchived)
        );
        assert_eq!(*ordinary_b_reason.borrow(), None);
    }

    #[tokio::test]
    async fn register_then_revalidate_closes_both_archive_race_orderings() {
        let registry = CommunityConnectionRegistry::new();
        let community = CommunityId::from_uuid(Uuid::from_u128(0xa));

        // Archive wins before durable revalidation: the check observes inactive
        // and the socket body never starts.
        let cancel_before = CancellationToken::new();
        let started_before = Arc::new(AtomicBool::new(false));
        let started_before_run = Arc::clone(&started_before);
        run_registered_community_connection(
            &registry,
            Uuid::new_v4(),
            community,
            CommunityConnectionControl::new(cancel_before.clone()),
            || async { Ok(false) },
            move |_| async move { started_before_run.store(true, Ordering::SeqCst) },
            || async {},
        )
        .await;
        assert!(cancel_before.is_cancelled());
        assert!(!started_before.load(Ordering::SeqCst));

        // Archive wins after registration but while revalidation is paused: its
        // sweep sees the token, and even an active query result cannot start the
        // socket body afterward.
        let cancel_during = CancellationToken::new();
        let registered = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(tokio::sync::Notify::new());
        let registered_check = Arc::clone(&registered);
        let resume_check = Arc::clone(&resume);
        let started_during = Arc::new(AtomicBool::new(false));
        let started_during_run = Arc::clone(&started_during);
        let future = run_registered_community_connection(
            &registry,
            Uuid::new_v4(),
            community,
            CommunityConnectionControl::new(cancel_during.clone()),
            move || async move {
                registered_check.notify_one();
                resume_check.notified().await;
                Ok(true)
            },
            move |_| async move { started_during_run.store(true, Ordering::SeqCst) },
            || async {},
        );
        tokio::pin!(future);
        tokio::select! {
            _ = registered.notified() => {}
            _ = &mut future => panic!("revalidation should be paused"),
        }
        assert_eq!(registry.disconnect_archived_community(community), 1);
        resume.notify_one();
        future.await;
        assert!(cancel_during.is_cancelled());
        assert!(!started_during.load(Ordering::SeqCst));
    }

    /// Fix 3 / Carl 3 / F3: when the cancellation token fires while
    /// `check_active` is in-flight (stalled DB scenario), the socket body must
    /// NOT start even if `check_active` would have returned `Ok(true)`.
    ///
    /// Mutation oracle: remove the `biased; _ = cancel.cancelled() =>` arm from
    /// the `select!` in `run_registered_community_connection` — the test still
    /// passes (the post-check `cancel.is_cancelled()` guard catches it).
    /// Replace the `select!` with the original `check_active().await` — the test
    /// PANICS: the check waits for resume, cancel fires during the wait, but
    /// without the select! the function only checks cancel _after_ the check
    /// returns, so the run closure _would_ still execute if cancel fired at
    /// exactly the wrong moment.
    ///
    /// Actually, to demonstrate the invariant uniquely, we need to show that
    /// cancellation-during-check terminates the connection without waiting for
    /// `check_active` to return. This test proves socket termination is prompt
    /// (the `run_registered_community_connection` future resolves before the
    /// check_active future is released) when cancel fires mid-check.
    #[tokio::test]
    async fn f3_cancellation_during_check_terminates_socket_without_waiting_for_check() {
        let registry = CommunityConnectionRegistry::new();
        let community = CommunityId::from_uuid(Uuid::from_u128(0xf3));

        let cancel = CancellationToken::new();
        let started = Arc::new(AtomicBool::new(false));
        let started_run = Arc::clone(&started);

        // The check blocks forever — simulates a stalled DB.
        let release_check = Arc::new(tokio::sync::Notify::new());
        let release_check_clone = Arc::clone(&release_check);
        let check_reached = Arc::new(tokio::sync::Notify::new());
        let check_reached_clone = Arc::clone(&check_reached);

        let cancel_for_task = cancel.clone();
        let future = run_registered_community_connection(
            &registry,
            Uuid::new_v4(),
            community,
            CommunityConnectionControl::new(cancel.clone()),
            move || async move {
                check_reached_clone.notify_one();
                // Block until released — simulates stalled DB.
                release_check_clone.notified().await;
                Ok(true) // Would admit the socket if the select! weren't there.
            },
            move |_| async move { started_run.store(true, Ordering::SeqCst) },
            || async {},
        );

        tokio::pin!(future);

        // Wait for the check to start, then cancel the token.
        tokio::select! {
            _ = check_reached.notified() => {}
            _ = &mut future => panic!("future must not complete before check starts"),
        }

        // Fire cancellation while check_active is blocked.
        cancel_for_task.cancel();

        // The future must resolve promptly — it must NOT wait for release_check.
        tokio::time::timeout(std::time::Duration::from_secs(1), &mut future)
            .await
            .expect("F3: run_registered_community_connection must resolve promptly on cancel, not wait for stalled check_active");

        // The socket body must never have started.
        assert!(
            !started.load(Ordering::SeqCst),
            "F3: socket body must not start when cancellation fires during check_active"
        );
        assert!(
            cancel.is_cancelled(),
            "F3: cancel token must be cancelled after bootstrap cancellation"
        );

        // Release the stalled check (cleanup) — the future is already done.
        release_check.notify_one();

        // Mutation oracle: comment out the `biased; _ = cancel.cancelled() =>` arm
        // from the select! in run_registered_community_connection. The timeout above
        // would expire (the function waits for the stalled check to return).
    }

    /// Reads one `buzz_community_admission_checks_total` series by exact label set.
    fn admission_counter(
        snapshot: &[(
            metrics_util::CompositeKey,
            Option<metrics::Unit>,
            Option<metrics::SharedString>,
            metrics_util::debugging::DebugValue,
        )],
        outcome: &str,
    ) -> Option<u64> {
        snapshot.iter().find_map(|(key, _, _, value)| {
            let labels = key
                .key()
                .labels()
                .map(|label| (label.key(), label.value()))
                .collect::<Vec<_>>();
            if key.key().name() != "buzz_community_admission_checks_total"
                || labels != [("outcome", outcome)]
            {
                return None;
            }
            match value {
                metrics_util::debugging::DebugValue::Counter(count) => Some(*count),
                _ => panic!("community admission checks must be a counter"),
            }
        })
    }

    /// Each deny arm (`Ok(false)`, `Err`) runs `on_not_run` exactly once, so
    /// a queued NIP-FI denial is drained; `Ok(true)` never runs it.
    ///
    /// Mutation oracle: delete `on_not_run().await` from either deny arm →
    /// that arm's count is 0 → RED.
    #[tokio::test]
    async fn on_not_run_runs_once_on_each_deny_arm_and_never_on_admit() {
        use std::sync::atomic::AtomicUsize;
        async fn not_run_count(check: Result<bool, buzz_db::DbError>) -> usize {
            let count = Arc::new(AtomicUsize::new(0));
            let counter = Arc::clone(&count);
            run_registered_community_connection(
                &CommunityConnectionRegistry::new(),
                Uuid::new_v4(),
                CommunityId::from_uuid(Uuid::from_u128(0xb)),
                CommunityConnectionControl::new(CancellationToken::new()),
                || async { check },
                |_| async {},
                move || async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                },
            )
            .await;
            count.load(Ordering::SeqCst)
        }
        assert_eq!(not_run_count(Ok(false)).await, 1, "inactive arm");
        assert_eq!(
            not_run_count(Err(buzz_db::DbError::from(sqlx::Error::PoolTimedOut))).await,
            1,
            "check-error arm"
        );
        assert_eq!(not_run_count(Ok(true)).await, 0, "admitted socket");
    }

    /// Admission is fail-closed on both non-affirmative outcomes. A confirmed
    /// `Ok(false)` and a lookup `Err` are different diagnoses — the counter
    /// keeps them apart — but neither is proof of current admission, and
    /// `docs/multi-tenant-relay.md` I5 (`Inv_AdmissionFence`) grants read or
    /// membership capability only to an actor *currently* admitted to that
    /// community. Serving AUTH/REQ on an unproven tenant lifecycle is the
    /// failure this guards.
    #[test]
    fn neither_a_confirmed_inactive_community_nor_a_failed_lookup_admits_the_socket() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current-thread runtime");
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();

        let (inactive_cancel, inactive_started, error_cancel, error_started, active_started) =
            metrics::with_local_recorder(&recorder, || {
                runtime.block_on(async {
                    let registry = CommunityConnectionRegistry::new();
                    let community = CommunityId::from_uuid(Uuid::from_u128(0xa));

                    let inactive_cancel = CancellationToken::new();
                    let inactive_started = Arc::new(AtomicBool::new(false));
                    let started = Arc::clone(&inactive_started);
                    run_registered_community_connection(
                        &registry,
                        Uuid::new_v4(),
                        community,
                        CommunityConnectionControl::new(inactive_cancel.clone()),
                        || async { Ok(false) },
                        move |_| async move { started.store(true, Ordering::SeqCst) },
                        || async {},
                    )
                    .await;

                    let error_cancel = CancellationToken::new();
                    let error_started = Arc::new(AtomicBool::new(false));
                    let started = Arc::clone(&error_started);
                    run_registered_community_connection(
                        &registry,
                        Uuid::new_v4(),
                        community,
                        CommunityConnectionControl::new(error_cancel.clone()),
                        || async { Err(buzz_db::DbError::from(sqlx::Error::PoolTimedOut)) },
                        move |_| async move { started.store(true, Ordering::SeqCst) },
                        || async {},
                    )
                    .await;

                    let active_started = Arc::new(AtomicBool::new(false));
                    let started = Arc::clone(&active_started);
                    run_registered_community_connection(
                        &registry,
                        Uuid::new_v4(),
                        community,
                        CommunityConnectionControl::new(CancellationToken::new()),
                        || async { Ok(true) },
                        move |_| async move { started.store(true, Ordering::SeqCst) },
                        || async {},
                    )
                    .await;

                    (
                        inactive_cancel,
                        inactive_started,
                        error_cancel,
                        error_started,
                        active_started,
                    )
                })
            });

        assert!(
            inactive_cancel.is_cancelled(),
            "a confirmed-inactive community must still cancel its socket"
        );
        assert!(
            !inactive_started.load(Ordering::SeqCst),
            "a confirmed-inactive community must never start the socket body"
        );
        assert!(
            error_cancel.is_cancelled(),
            "a failed active check must cancel its socket, not admit it"
        );
        assert!(
            !error_started.load(Ordering::SeqCst),
            "a failed active check must never start serving AUTH/REQ on an unproven tenant"
        );
        assert!(active_started.load(Ordering::SeqCst));

        let snapshot = snapshotter.snapshot().into_vec();
        assert_eq!(admission_counter(&snapshot, "inactive"), Some(1));
        assert_eq!(admission_counter(&snapshot, "check_error"), Some(1));
        assert_eq!(admission_counter(&snapshot, "active"), Some(1));

        let label_sets = snapshot
            .iter()
            .filter(|(key, _, _, _)| key.key().name() == "buzz_community_admission_checks_total")
            .map(|(key, _, _, _)| {
                key.key()
                    .labels()
                    .map(|label| label.key().to_owned())
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        assert_eq!(label_sets.len(), 3, "outcome is the only dimension");
        assert!(
            label_sets.iter().all(|labels| labels == &["outcome"]),
            "admission telemetry must never carry community, tenant, or error labels: {label_sets:?}"
        );
    }

    #[tokio::test]
    async fn revalidation_continues_after_one_community_lookup_failure() {
        let registry = CommunityConnectionRegistry::new();
        let archived_a = CommunityId::from_uuid(Uuid::from_u128(0xa));
        let failed = CommunityId::from_uuid(Uuid::from_u128(0xb));
        let archived_c = CommunityId::from_uuid(Uuid::from_u128(0xc));
        let cancel_a = CancellationToken::new();
        let cancel_failed = CancellationToken::new();
        let cancel_c = CancellationToken::new();
        let _guard_a = registry.register(
            Uuid::new_v4(),
            archived_a,
            CommunityConnectionControl::new(cancel_a.clone()),
        );
        let _guard_failed = registry.register(
            Uuid::new_v4(),
            failed,
            CommunityConnectionControl::new(cancel_failed.clone()),
        );
        let _guard_c = registry.register(
            Uuid::new_v4(),
            archived_c,
            CommunityConnectionControl::new(cancel_c.clone()),
        );

        let registry_for_revalidation = &registry;
        let (closed, failures) = revalidate_registered_communities(&registry, |community| {
            let registry = registry_for_revalidation;
            async move {
                if community == failed {
                    Err(buzz_db::DbError::InvalidData(
                        "injected lookup failure".into(),
                    ))
                } else {
                    Ok(registry.disconnect_archived_community(community))
                }
            }
        })
        .await;

        assert_eq!(closed, 2);
        assert!(cancel_a.is_cancelled());
        assert!(!cancel_failed.is_cancelled());
        assert!(cancel_c.is_cancelled());
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].0, failed);
        assert_eq!(
            registry.bound_communities(),
            HashSet::from([archived_a, failed, archived_c])
        );
    }

    #[tokio::test]
    async fn periodic_revalidation_disconnects_inside_the_fenced_callback() {
        let registry = CommunityConnectionRegistry::new();
        let community = CommunityId::from_uuid(Uuid::from_u128(0xa));
        let cancel = CancellationToken::new();
        let _guard = registry.register(
            Uuid::new_v4(),
            community,
            CommunityConnectionControl::new(cancel.clone()),
        );
        let entered = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(tokio::sync::Notify::new());

        let future = revalidate_registered_communities(&registry, |community_id| {
            let entered = Arc::clone(&entered);
            let resume = Arc::clone(&resume);
            let registry = &registry;
            async move {
                entered.notify_one();
                resume.notified().await;
                Ok(registry.disconnect_archived_community(community_id))
            }
        });
        tokio::pin!(future);
        tokio::select! {
            _ = entered.notified() => {}
            _ = &mut future => panic!("revalidation should be paused inside the fence"),
        }
        assert!(
            !cancel.is_cancelled(),
            "the helper must not disconnect outside the fenced callback"
        );

        resume.notify_one();
        let (closed, failures) = future.await;
        assert_eq!(closed, 1);
        assert!(failures.is_empty());
        assert!(cancel.is_cancelled());
    }

    /// A bare `DisconnectCommunity` may be a permanent deletion, so when the
    /// lifecycle fence cannot be evaluated it must fail closed as deletion did
    /// before the fence existed. The timestamped form is only ever a reversible
    /// archive, so it retains sockets for lifecycle revalidation instead.
    #[tokio::test]
    async fn bare_community_disconnect_fails_closed_when_the_fence_is_unavailable() {
        let state = test_state_with_unreachable_database_url(
            "postgres://unused:unused@127.0.0.1:1/unused", // sadscan:disable np.postgres.1
        )
        .await;
        let community = CommunityId::from_uuid(Uuid::new_v4());
        let cancel = CancellationToken::new();
        let control = CommunityConnectionControl::new(cancel.clone());
        let reason = control.disconnect_reason();
        let _guard = state
            .community_connections
            .register(Uuid::new_v4(), community, control);

        state
            .apply_community_disconnect(community, Some(Utc::now()))
            .await
            .expect_err("an unreachable fence must surface for the archive form");
        assert!(
            !cancel.is_cancelled(),
            "a timestamped archive disconnect must retain sockets when its fence fails"
        );
        assert_eq!(*reason.borrow(), None);

        assert_eq!(
            state
                .apply_community_disconnect(community, None)
                .await
                .expect("a bare disconnect fails closed instead of erroring"),
            Some(1)
        );
        assert!(
            cancel.is_cancelled(),
            "a bare disconnect must close sockets when its fence fails"
        );
        assert_eq!(
            *reason.borrow(),
            Some(CommunityDisconnectReason::CommunityDeleted)
        );
    }

    #[test]
    fn community_lifecycle_guard_deregisters_on_early_return() {
        let registry = CommunityConnectionRegistry::new();
        let community = CommunityId::from_uuid(Uuid::from_u128(0xa));
        let cancel = CancellationToken::new();
        let guard = registry.register(
            Uuid::new_v4(),
            community,
            CommunityConnectionControl::new(cancel.clone()),
        );
        assert_eq!(registry.bound_communities(), HashSet::from([community]));

        drop(guard);

        assert!(registry.bound_communities().is_empty());
        assert_eq!(registry.disconnect_archived_community(community), 0);
        assert!(!cancel.is_cancelled());
    }

    /// Registers a root socket in `community` bound to `pubkey`, as AUTH does
    /// before its final checks.
    fn bound_conn(mgr: &ConnectionManager, community: CommunityId, pubkey: &[u8]) -> Uuid {
        let conn_id = Uuid::new_v4();
        let (tx, _rx) = mpsc::channel(8);
        let (ctrl_tx, _ctrl_rx) = mpsc::channel(8);
        let (terminal_tx, _terminal_rx) = mpsc::channel(1);
        let cancel = CancellationToken::new();
        mgr.register(
            conn_id,
            tx,
            ctrl_tx,
            terminal_tx,
            None,
            cancel.clone(),
            community,
            Arc::new(AtomicU8::new(0)),
            Arc::new(Mutex::new(HashMap::new())),
            3,
            CommunityConnectionControl::new(cancel),
        );
        mgr.set_authenticated_pubkey(conn_id, pubkey.to_vec());
        conn_id
    }

    #[tokio::test]
    async fn users_online_skips_sockets_still_mid_admission() {
        let mgr = ConnectionManager::new();
        let community = CommunityId::from_uuid(Uuid::from_u128(0xc));
        let admitted = bound_conn(&mgr, community, &[1u8; 32]);
        mgr.mark_admitted(admitted);
        let _pending = bound_conn(&mgr, community, &[2u8; 32]);

        assert_eq!(
            mgr.per_community_users_online().get(&community),
            Some(&1),
            "only the admitted socket is online"
        );
    }

    #[tokio::test]
    async fn presence_clears_when_only_a_pending_sibling_remains() {
        let mgr = ConnectionManager::new();
        let community = CommunityId::from_uuid(Uuid::from_u128(0xd));
        let pubkey = [3u8; 32];
        let admitted = bound_conn(&mgr, community, &pubkey);
        mgr.mark_admitted(admitted);
        let _pending = bound_conn(&mgr, community, &pubkey);
        assert!(mgr.has_admitted_connection(community, &pubkey));

        mgr.deregister(admitted);

        assert!(
            !mgr.has_admitted_connection(community, &pubkey),
            "a pending sibling does not keep presence"
        );
    }

    /// A restriction drop, local or received from another pod, drops every
    /// cached row in its community, so the pod's next HTTP request or write
    /// rereads the restriction, including an agent whose owner changed.
    /// Rows in other communities stay.
    /// Mutation: drop the `Restrictions` arm from `apply_cache_invalidation`,
    /// or scope the drop to nothing → RED.
    #[tokio::test]
    async fn restriction_invalidation_drops_the_community_rows() {
        let state =
            test_state_with_unreachable_database_url("postgres://buzz@127.0.0.1:1/buzz").await;
        let (community, elsewhere) = (
            CommunityId::from_uuid(Uuid::from_u128(0xb1)),
            CommunityId::from_uuid(Uuid::from_u128(0xb2)),
        );
        let (owner, agent) = (vec![1u8; 32], vec![2u8; 32]);
        let tenant = TenantContext::resolved(community, "restrictions.example");
        let seed = || {
            for key in [
                (community, owner.clone()),
                (community, agent.clone()),
                (elsewhere, owner.clone()),
            ] {
                state.seed_restriction(key, buzz_db::moderation::RestrictionState::default());
            }
        };
        let cached = |key| state.restriction_cache.entry(&key).is_some();

        for invalidate in [
            &(|| state.invalidate_restrictions(&tenant)) as &dyn Fn(),
            &|| state.apply_cache_invalidation(community, CacheInvalidation::Restrictions),
        ] {
            seed();
            invalidate();
            assert!(
                !cached((community, owner.clone())),
                "the target's row is dropped"
            );
            assert!(
                !cached((community, agent.clone())),
                "an owned agent's row is dropped with it"
            );
            assert!(
                cached((elsewhere, owner.clone())),
                "another community's row stays"
            );
        }
    }

    /// `has_admitted_connection` follows every path that changes an admitted
    /// socket's key: admission, a second admitted socket, re-authentication
    /// to another key, and deregistration, per community.
    /// Mutation: skip any one index update → RED.
    #[tokio::test]
    async fn admitted_index_follows_every_key_change() {
        let mgr = ConnectionManager::new();
        let community = CommunityId::from_uuid(Uuid::from_u128(0xe));
        let other_community = CommunityId::from_uuid(Uuid::from_u128(0xf));
        let (first_key, second_key) = ([4u8; 32], [5u8; 32]);

        let first = bound_conn(&mgr, community, &first_key);
        assert!(!mgr.has_admitted_connection(community, &first_key));
        mgr.mark_admitted(first);
        mgr.mark_admitted(first);
        let second = bound_conn(&mgr, community, &first_key);
        mgr.mark_admitted(second);
        let elsewhere = bound_conn(&mgr, other_community, &first_key);
        mgr.mark_admitted(elsewhere);

        mgr.deregister(first);
        assert!(
            mgr.has_admitted_connection(community, &first_key),
            "a second admitted socket keeps the key online"
        );

        mgr.set_authenticated_pubkey(second, second_key.to_vec());
        assert!(!mgr.has_admitted_connection(community, &first_key));
        assert!(mgr.has_admitted_connection(community, &second_key));
        assert!(mgr.has_admitted_connection(other_community, &first_key));

        mgr.deregister(second);
        mgr.deregister(second);
        mgr.deregister(elsewhere);
        assert!(!mgr.has_admitted_connection(community, &second_key));
        assert!(!mgr.has_admitted_connection(other_community, &first_key));
        assert!(
            mgr.admitted_by_pubkey.is_empty(),
            "drained keys are removed"
        );
    }

    #[tokio::test]
    async fn disconnect_pubkey_closes_matching_conns_with_reason() {
        let (mgr, id, _rx, mut ctrl_rx, cancel, _bp) = setup_conn(8);
        let pubkey = vec![3u8; 32];
        mgr.set_authenticated_pubkey(id, pubkey.clone());

        // setup_conn registers the connection under the nil community.
        let community = buzz_core::tenant::CommunityId::from_uuid(Uuid::nil());
        let closed = mgr.disconnect_pubkey(
            community,
            &pubkey,
            "0".repeat(64).as_str(),
            "blocked: banned",
            false,
        );

        assert_eq!(closed, 1, "the one matching connection is closed");
        assert!(
            cancel.is_cancelled(),
            "connection is cancelled (socket close)"
        );
        // The reason frame is queued on the control channel ahead of the close.
        let frame = ctrl_rx.try_recv().expect("reason frame delivered");
        match frame {
            WsMessage::Text(t) => {
                assert!(t.as_str().contains("blocked: banned"), "carries the reason");
                assert!(t.as_str().contains("false"), "is an OK false frame");
            }
            other => panic!("expected text frame, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn disconnect_pubkey_ignores_non_matching_conns() {
        let (mgr, id, _rx, _ctrl_rx, cancel, _bp) = setup_conn(8);
        mgr.set_authenticated_pubkey(id, vec![1u8; 32]);

        let community = buzz_core::tenant::CommunityId::from_uuid(Uuid::nil());
        let closed = mgr.disconnect_pubkey(
            community,
            &[2u8; 32],
            "0".repeat(64).as_str(),
            "blocked: banned",
            false,
        );

        assert_eq!(closed, 0, "no connection matches a different pubkey");
        assert!(!cancel.is_cancelled(), "unrelated connection stays live");
    }

    #[tokio::test]
    async fn disconnect_pubkey_is_fenced_to_the_banning_community() {
        // Same pubkey, two live sockets in two different communities on one pod.
        // A ban in community A must close only A's socket, never B's — the
        // tenant fence on live-disconnect fan-out (B1).
        let mgr = ConnectionManager::new();
        let pubkey = vec![7u8; 32];

        let community_a = buzz_core::tenant::CommunityId::from_uuid(Uuid::from_u128(0xa));
        let community_b = buzz_core::tenant::CommunityId::from_uuid(Uuid::from_u128(0xb));

        let register = |community| {
            let conn_id = Uuid::new_v4();
            let (tx, _rx) = mpsc::channel(8);
            let (ctrl_tx, _ctrl_rx) = mpsc::channel(8);
            let cancel = CancellationToken::new();
            mgr.register(
                conn_id,
                tx,
                ctrl_tx,
                tokio::sync::mpsc::channel(1).0,
                None,
                cancel.clone(),
                community,
                Arc::new(AtomicU8::new(0)),
                Arc::new(Mutex::new(HashMap::new())),
                3,
                crate::state::CommunityConnectionControl::new(cancel.clone()),
            );
            mgr.set_authenticated_pubkey(conn_id, pubkey.clone());
            cancel
        };

        let cancel_a = register(community_a);
        let cancel_b = register(community_b);

        let closed = mgr.disconnect_pubkey(
            community_a,
            &pubkey,
            "0".repeat(64).as_str(),
            "blocked: banned",
            false,
        );

        assert_eq!(closed, 1, "only the community-A socket is closed");
        assert!(cancel_a.is_cancelled(), "community-A session is closed");
        assert!(
            !cancel_b.is_cancelled(),
            "community-B session stays live — ban does not cross the tenant fence"
        );
    }

    #[tokio::test]
    async fn drain_all_jittered_waits_for_writer_acknowledgement_without_cancelling() {
        let mgr = Arc::new(ConnectionManager::new());
        let conn_id = Uuid::new_v4();
        let (tx, _rx) = mpsc::channel(8);
        let (ctrl_tx, _ctrl_rx) = mpsc::channel(8);
        let (restart_tx, mut restart_rx) = mpsc::channel(1);
        let cancel = CancellationToken::new();
        mgr.register(
            conn_id,
            tx,
            ctrl_tx,
            tokio::sync::mpsc::channel(1).0,
            Some(restart_tx),
            cancel.clone(),
            buzz_core::tenant::CommunityId::from_uuid(Uuid::nil()),
            Arc::new(AtomicU8::new(0)),
            Arc::new(Mutex::new(HashMap::new())),
            3,
            crate::state::CommunityConnectionControl::new(cancel.clone()),
        );

        let drain_mgr = Arc::clone(&mgr);
        let drain = tokio::spawn(async move { drain_mgr.drain_all_jittered(1).await });
        let restart = restart_rx.recv().await.expect("restart command delivered");
        assert!(!drain.is_finished(), "drain waits for the writer flush");
        restart.flushed.send(true).expect("acknowledge flush");

        assert_eq!(drain.await.expect("drain task"), 1);
        assert!(
            !cancel.is_cancelled(),
            "successful flush does not use cancellation fallback"
        );
    }

    #[tokio::test]
    async fn drain_all_jittered_cancels_when_restart_channel_is_full_or_closed() {
        for keep_receiver in [true, false] {
            let mgr = ConnectionManager::new();
            let conn_id = Uuid::new_v4();
            let (tx, _rx) = mpsc::channel(8);
            let (ctrl_tx, _ctrl_rx) = mpsc::channel(8);
            let (restart_tx, restart_rx) = mpsc::channel(1);
            let (pending_tx, _pending_rx) = tokio::sync::oneshot::channel();
            if keep_receiver {
                restart_tx
                    .try_send(RestartClose {
                        flushed: pending_tx,
                    })
                    .expect("fill restart channel");
            } else {
                drop(restart_rx);
            }
            let cancel = CancellationToken::new();
            mgr.register(
                conn_id,
                tx,
                ctrl_tx,
                tokio::sync::mpsc::channel(1).0,
                Some(restart_tx),
                cancel.clone(),
                buzz_core::tenant::CommunityId::from_uuid(Uuid::nil()),
                Arc::new(AtomicU8::new(0)),
                Arc::new(Mutex::new(HashMap::new())),
                3,
                crate::state::CommunityConnectionControl::new(cancel.clone()),
            );

            assert_eq!(mgr.drain_all_jittered(1).await, 1);
            assert!(
                cancel.is_cancelled(),
                "unavailable writer cancels as fallback"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn drain_all_jittered_cancels_when_flush_ack_times_out() {
        // A writer that accepts the restart command but never acknowledges the
        // flush (e.g. wedged mid-send) must not stall the drain: after
        // RESTART_CLOSE_ACK_TIMEOUT the connection falls back to cancellation.
        let mgr = Arc::new(ConnectionManager::new());
        let conn_id = Uuid::new_v4();
        let (tx, _rx) = mpsc::channel(8);
        let (ctrl_tx, _ctrl_rx) = mpsc::channel(8);
        let (restart_tx, mut restart_rx) = mpsc::channel(1);
        let cancel = CancellationToken::new();
        mgr.register(
            conn_id,
            tx,
            ctrl_tx,
            tokio::sync::mpsc::channel(1).0,
            Some(restart_tx),
            cancel.clone(),
            buzz_core::tenant::CommunityId::from_uuid(Uuid::nil()),
            Arc::new(AtomicU8::new(0)),
            Arc::new(Mutex::new(HashMap::new())),
            3,
            crate::state::CommunityConnectionControl::new(cancel.clone()),
        );

        let drain_mgr = Arc::clone(&mgr);
        let drain = tokio::spawn(async move { drain_mgr.drain_all_jittered(1).await });
        // Take the restart command but hold the ack sender forever.
        let restart = restart_rx.recv().await.expect("restart command delivered");
        assert!(!drain.is_finished(), "drain waits on the ack timeout");
        // Advance past the 5s ack timeout under paused time.
        tokio::time::sleep(RESTART_CLOSE_ACK_TIMEOUT + std::time::Duration::from_millis(1)).await;

        assert_eq!(drain.await.expect("drain task"), 1);
        assert!(
            cancel.is_cancelled(),
            "an un-acknowledged flush falls back to cancellation"
        );
        drop(restart);
    }

    #[tokio::test]
    async fn drain_all_sends_restart_close_and_cancels_every_conn() {
        // Graceful shutdown must tell every live client to reconnect — across
        // all communities — with a 1012 restart close frame queued ahead of
        // the cancel-driven socket close.
        let mgr = ConnectionManager::new();

        let register = |community| {
            let conn_id = Uuid::new_v4();
            let (tx, _rx) = mpsc::channel(8);
            let (ctrl_tx, ctrl_rx) = mpsc::channel(8);
            let cancel = CancellationToken::new();
            mgr.register(
                conn_id,
                tx,
                ctrl_tx,
                tokio::sync::mpsc::channel(1).0,
                None,
                cancel.clone(),
                community,
                Arc::new(AtomicU8::new(0)),
                Arc::new(Mutex::new(HashMap::new())),
                3,
                crate::state::CommunityConnectionControl::new(cancel.clone()),
            );
            (ctrl_rx, cancel)
        };

        let (mut ctrl_a, cancel_a) = register(buzz_core::tenant::CommunityId::from_uuid(
            Uuid::from_u128(0xa),
        ));
        let (mut ctrl_b, cancel_b) = register(buzz_core::tenant::CommunityId::from_uuid(
            Uuid::from_u128(0xb),
        ));

        let closed = mgr.drain_all();

        assert_eq!(closed, 2, "every connection is signalled, no tenant fence");
        assert!(cancel_a.is_cancelled(), "community-A session is cancelled");
        assert!(cancel_b.is_cancelled(), "community-B session is cancelled");

        for ctrl_rx in [&mut ctrl_a, &mut ctrl_b] {
            let frame = ctrl_rx.try_recv().expect("close frame delivered");
            match frame {
                WsMessage::Close(Some(close)) => {
                    assert_eq!(
                        close.code,
                        axum::extract::ws::close_code::RESTART,
                        "close code is 1012 Service Restart"
                    );
                    assert_eq!(close.reason.as_str(), "relay restarting");
                }
                other => panic!("expected a restart close frame, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn drain_all_full_control_buffer_still_cancels() {
        // Best-effort delivery: a wedged control channel must not block the
        // drain — the cancel still closes the socket, just without the frame.
        let mgr = ConnectionManager::new();
        let conn_id = Uuid::new_v4();
        let (tx, _rx) = mpsc::channel(8);
        let (ctrl_tx, mut ctrl_rx) = mpsc::channel(1);
        let cancel = CancellationToken::new();
        mgr.register(
            conn_id,
            tx,
            ctrl_tx.clone(),
            tokio::sync::mpsc::channel(1).0,
            None,
            cancel.clone(),
            buzz_core::tenant::CommunityId::from_uuid(Uuid::nil()),
            Arc::new(AtomicU8::new(0)),
            Arc::new(Mutex::new(HashMap::new())),
            3,
            crate::state::CommunityConnectionControl::new(cancel.clone()),
        );
        // Wedge the 1-slot control channel.
        ctrl_tx
            .try_send(WsMessage::Text("wedge".into()))
            .expect("fill control channel");

        let closed = mgr.drain_all();

        assert_eq!(closed, 1);
        assert!(
            cancel.is_cancelled(),
            "cancel fires even when the close frame cannot be queued"
        );
        // Only the wedge frame is present — the close was dropped, not queued.
        assert!(matches!(
            ctrl_rx.try_recv().expect("wedge frame"),
            WsMessage::Text(_)
        ));
        assert!(ctrl_rx.try_recv().is_err(), "no second frame queued");
    }

    #[tokio::test]
    async fn register_after_drain_self_signals_restart_close_and_cancel() {
        // The shutdown-boundary race: an upgrade accepted before SIGTERM can
        // finish its async admission check and register AFTER drain_all's
        // one-shot snapshot. The sticky drain flag makes that interleaving
        // deterministic — register itself queues the 1012 and cancels, so no
        // late registration can ride out graceful shutdown unclosed.
        let mgr = ConnectionManager::new();

        // Drain with zero connections — sets the sticky flag.
        assert_eq!(mgr.drain_all(), 0);

        // Late registration lands after the snapshot.
        let conn_id = Uuid::new_v4();
        let (tx, _rx) = mpsc::channel(8);
        let (ctrl_tx, mut ctrl_rx) = mpsc::channel(8);
        let cancel = CancellationToken::new();
        mgr.register(
            conn_id,
            tx,
            ctrl_tx,
            tokio::sync::mpsc::channel(1).0,
            None,
            cancel.clone(),
            buzz_core::tenant::CommunityId::from_uuid(Uuid::nil()),
            Arc::new(AtomicU8::new(0)),
            Arc::new(Mutex::new(HashMap::new())),
            3,
            crate::state::CommunityConnectionControl::new(cancel.clone()),
        );

        assert!(
            cancel.is_cancelled(),
            "late registration is cancelled by the sticky drain flag"
        );
        match ctrl_rx.try_recv().expect("close frame delivered") {
            WsMessage::Close(Some(close)) => {
                assert_eq!(
                    close.code,
                    axum::extract::ws::close_code::RESTART,
                    "late registration still gets the 1012 restart close"
                );
                assert_eq!(close.reason.as_str(), "relay restarting");
            }
            other => panic!("expected a restart close frame, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn drain_all_is_immediate() {
        // The default (jitter-off) drain queues the frame and cancels
        // synchronously — the frame is present the moment drain_all() returns.
        let mgr = Arc::new(ConnectionManager::new());
        let conn_id = Uuid::new_v4();
        let (tx, _rx) = mpsc::channel(8);
        let (ctrl_tx, mut ctrl_rx) = mpsc::channel(8);
        let cancel = CancellationToken::new();
        mgr.register(
            conn_id,
            tx,
            ctrl_tx,
            tokio::sync::mpsc::channel(1).0,
            None,
            cancel.clone(),
            buzz_core::tenant::CommunityId::from_uuid(Uuid::nil()),
            Arc::new(AtomicU8::new(0)),
            Arc::new(Mutex::new(HashMap::new())),
            3,
            crate::state::CommunityConnectionControl::new(cancel.clone()),
        );

        let closed = mgr.drain_all();

        assert_eq!(closed, 1);
        assert!(cancel.is_cancelled(), "default drain cancels synchronously");
        assert!(
            matches!(
                ctrl_rx
                    .try_recv()
                    .expect("close frame delivered synchronously"),
                WsMessage::Close(Some(_))
            ),
            "the restart close is queued before drain_all() returns"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn drain_all_jittered_defers_close_until_within_jitter_window() {
        // With jitter, the close is deferred within the owned drain future.
        // The sticky drain flag is still set immediately, so a late
        // registration self-signals with no delay.
        let mgr = Arc::new(ConnectionManager::new());
        let conn_id = Uuid::new_v4();
        let (tx, _rx) = mpsc::channel(8);
        let (ctrl_tx, mut ctrl_rx) = mpsc::channel(8);
        let cancel = CancellationToken::new();
        mgr.register(
            conn_id,
            tx,
            ctrl_tx,
            tokio::sync::mpsc::channel(1).0,
            None,
            cancel.clone(),
            buzz_core::tenant::CommunityId::from_uuid(Uuid::nil()),
            Arc::new(AtomicU8::new(0)),
            Arc::new(Mutex::new(HashMap::new())),
            3,
            crate::state::CommunityConnectionControl::new(cancel.clone()),
        );

        let jitter_ms = 20_000u64;
        // Poll the owned drain through its first await. Dropping this future
        // would drop the timers too; the shutdown path must retain and await it.
        let drain = mgr.drain_all_jittered(jitter_ms);
        tokio::pin!(drain);
        assert!(
            futures_util::poll!(&mut drain).is_pending(),
            "jittered drain remains pending while its timers are owned"
        );

        // Not closed yet — the delayed drain is parked on its timer.
        assert!(
            !cancel.is_cancelled(),
            "jittered close is deferred, not synchronous"
        );
        assert!(
            ctrl_rx.try_recv().is_err(),
            "no close frame queued before the delay elapses"
        );

        // A registration racing past the snapshot still self-signals at once,
        // regardless of jitter — clients arriving mid-shutdown are closed now.
        let late_id = Uuid::new_v4();
        let (late_tx, _late_rx) = mpsc::channel(8);
        let (late_ctrl_tx, mut late_ctrl_rx) = mpsc::channel(8);
        let late_cancel = CancellationToken::new();
        mgr.register(
            late_id,
            late_tx,
            late_ctrl_tx,
            tokio::sync::mpsc::channel(1).0,
            None,
            late_cancel.clone(),
            buzz_core::tenant::CommunityId::from_uuid(Uuid::nil()),
            Arc::new(AtomicU8::new(0)),
            Arc::new(Mutex::new(HashMap::new())),
            3,
            crate::state::CommunityConnectionControl::new(late_cancel.clone()),
        );
        assert!(
            late_cancel.is_cancelled(),
            "late registration self-signals immediately, unaffected by jitter"
        );
        assert!(
            matches!(
                late_ctrl_rx.try_recv().expect("late close frame"),
                WsMessage::Close(Some(_))
            ),
            "late registration gets the restart close with no delay"
        );

        // Advance past the whole jitter window; awaiting the owned drain must
        // complete only after the deferred close has fired.
        tokio::time::advance(std::time::Duration::from_millis(jitter_ms + 1)).await;
        assert_eq!(drain.await, 1, "one captured connection drained");

        assert!(
            cancel.is_cancelled(),
            "the jittered connection is closed within the jitter window"
        );
        match ctrl_rx.try_recv().expect("deferred close frame delivered") {
            WsMessage::Close(Some(close)) => {
                assert_eq!(
                    close.code,
                    axum::extract::ws::close_code::RESTART,
                    "jittered close is still 1012 Service Restart"
                );
                assert_eq!(close.reason.as_str(), "relay restarting");
            }
            other => panic!("expected a restart close frame, got {other:?}"),
        }
    }
}

#[cfg(test)]
mod live_authorization_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::{Barrier, Mutex};

    const TEST_ISSUER: &str = "https://issuer.example";

    struct LiveConnectionFixture {
        control: CommunityConnectionControl,
        cancel: CancellationToken,
        terminal_rx: mpsc::Receiver<WsMessage>,
        reason_rx: watch::Receiver<Option<CommunityDisconnectReason>>,
        _guard: CommunityConnectionGuard,
    }

    fn community(value: u128) -> CommunityId {
        CommunityId::from_uuid(Uuid::from_u128(value))
    }

    fn access_state(
        target: buzz_db::LiveAuthorizationTarget,
        owner: Option<[u8; 32]>,
        relay_member: bool,
        owner_is_relay_member: bool,
        banned: bool,
    ) -> buzz_db::LiveAuthorizationState {
        buzz_db::LiveAuthorizationState {
            community_id: target.community_id,
            pubkey: target.pubkey,
            session_owner_pubkey: target.session_owner_pubkey,
            session_owner_is_relay_member: target.session_owner_pubkey == owner
                && owner_is_relay_member,
            agent_owner_pubkey: owner,
            require_relay_membership: false,
            relay_member,
            owner_is_relay_member,
            banned,
        }
    }

    #[allow(clippy::too_many_arguments)] // Mirrors the distinct socket admission facts.
    fn register_live_connection(
        registry: &CommunityConnectionRegistry,
        conn_manager: &ConnectionManager,
        community_id: CommunityId,
        pubkey: [u8; 32],
        owner_pubkey: Option<[u8; 32]>,
        membership_via_owner: bool,
        route: crate::nip_fi_session::NipFiWsRoute,
        nip_fi: bool,
    ) -> LiveConnectionFixture {
        register_live_connection_with_owner_membership(
            registry,
            conn_manager,
            community_id,
            pubkey,
            owner_pubkey,
            membership_via_owner,
            membership_via_owner,
            route,
            nip_fi,
        )
    }

    #[allow(clippy::too_many_arguments)] // Mirrors the distinct socket admission facts.
    fn register_live_connection_with_owner_membership(
        registry: &CommunityConnectionRegistry,
        conn_manager: &ConnectionManager,
        community_id: CommunityId,
        pubkey: [u8; 32],
        owner_pubkey: Option<[u8; 32]>,
        owner_was_relay_member_at_admission: bool,
        membership_via_owner: bool,
        route: crate::nip_fi_session::NipFiWsRoute,
        nip_fi: bool,
    ) -> LiveConnectionFixture {
        let connection_id = Uuid::new_v4();
        let cancel = CancellationToken::new();
        let control = CommunityConnectionControl::new(cancel.clone());
        control.bind_pubkey(pubkey);
        if let Some(owner) = owner_pubkey {
            control.bind_owner(owner);
        }
        let reason_rx = control.disconnect_reason();
        let (terminal_tx, terminal_rx) = mpsc::channel(1);
        let (ctrl_tx, _ctrl_rx) = mpsc::channel(8);

        if route == crate::nip_fi_session::NipFiWsRoute::Audio {
            control.set_proven_identity(
                pubkey.to_vec(),
                nip_fi.then(|| NipFiSession::new(TEST_ISSUER, owner_pubkey)),
            );
            control.set_terminal_frame_sender(terminal_tx.clone());
        }
        control.mark_live_authorized(
            pubkey,
            owner_pubkey,
            owner_was_relay_member_at_admission,
            membership_via_owner,
            nip_fi && membership_via_owner,
            route,
            TokioInstant::now(),
        );
        let guard = registry.register(connection_id, community_id, control.clone());

        if route == crate::nip_fi_session::NipFiWsRoute::Root {
            let (tx, _rx) = mpsc::channel(8);
            conn_manager.register(
                connection_id,
                tx,
                ctrl_tx,
                terminal_tx,
                None,
                cancel.clone(),
                community_id,
                Arc::new(AtomicU8::new(0)),
                Arc::new(Mutex::new(HashMap::new())),
                3,
                control.clone(),
            );
            conn_manager.set_authenticated_identity(
                connection_id,
                pubkey.to_vec(),
                nip_fi.then(|| NipFiSession::new(TEST_ISSUER, owner_pubkey)),
            );
            if let Some(owner) = owner_pubkey {
                conn_manager.set_admitted_owner(connection_id, owner);
            }
            conn_manager.mark_admitted(connection_id);
        } else {
            drop(ctrl_tx);
        }

        LiveConnectionFixture {
            control,
            cancel,
            terminal_rx,
            reason_rx,
            _guard: guard,
        }
    }

    fn register_audio_authorization_session_at(
        registry: &CommunityConnectionRegistry,
        community_id: CommunityId,
        connection_id: Uuid,
        pubkey: [u8; 32],
        checked_at: TokioInstant,
    ) -> (CommunityConnectionGuard, CancellationToken) {
        let cancel = CancellationToken::new();
        let control = CommunityConnectionControl::new(cancel.clone());
        control.mark_live_authorized(
            pubkey,
            None,
            false,
            false,
            false,
            crate::nip_fi_session::NipFiWsRoute::Audio,
            checked_at,
        );
        let guard = registry.register(connection_id, community_id, control);
        (guard, cancel)
    }

    fn database_failure_lookup() -> LiveAuthorizationBatchLookup {
        Arc::new(|_| Box::pin(async { Err(buzz_db::DbError::from(sqlx::Error::PoolClosed)) }))
    }

    #[test]
    fn poisoned_authorization_record_remains_visible_to_the_revalidator() {
        let registry = CommunityConnectionRegistry::new();
        let tenant = community(0x270f);
        let control = CommunityConnectionControl::new(CancellationToken::new());
        let poison = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _slot = control.live_authorization.lock().expect("initial lock");
            panic!("simulate a panic while the authorization record is locked");
        }));
        assert!(poison.is_err());

        control.mark_live_authorized(
            [0x10; 32],
            None,
            false,
            false,
            false,
            crate::nip_fi_session::NipFiWsRoute::Root,
            TokioInstant::now(),
        );
        let _guard = registry.register(Uuid::new_v4(), tenant, control);
        assert_eq!(registry.live_authorization_sessions().len(), 1);
    }

    #[test]
    fn policy_preserves_direct_access_and_fences_delegation_or_stale_owner_links() {
        let tenant = community(0x2710);
        let principal = [0x11; 32];
        let old_owner = [0x22; 32];
        let new_owner = [0x33; 32];
        let target = buzz_db::LiveAuthorizationTarget {
            community_id: tenant,
            pubkey: principal,
            session_owner_pubkey: Some(old_owner),
        };
        let direct = LiveAuthorizationSession {
            connection_id: Uuid::new_v4(),
            community_id: tenant,
            route: crate::nip_fi_session::NipFiWsRoute::Root,
            pubkey: principal,
            owner_pubkey: Some(old_owner),
            owner_was_relay_member_at_admission: false,
            membership_via_owner: false,
            membership_via_token_owner: false,
            last_checked_at: TokioInstant::now(),
        };
        let owner_derived = LiveAuthorizationSession {
            membership_via_owner: true,
            ..direct.clone()
        };

        let mut nonmember = access_state(target, Some(old_owner), false, false, false);
        assert!(live_authorization_allowed(&direct, &nonmember, false, true));
        nonmember.require_relay_membership = true;
        assert!(!live_authorization_allowed(
            &direct, &nonmember, false, true
        ));

        let direct_member = access_state(target, Some(old_owner), true, false, false);
        assert!(live_authorization_allowed(
            &direct,
            &direct_member,
            true,
            true,
        ));
        assert!(!live_authorization_allowed(
            &owner_derived,
            &access_state(target, Some(new_owner), true, false, false),
            true,
            true,
        ));

        let ownerless_at_admission = LiveAuthorizationSession {
            owner_pubkey: None,
            owner_was_relay_member_at_admission: false,
            membership_via_owner: false,
            ..direct.clone()
        };
        assert!(!live_authorization_allowed(
            &ownerless_at_admission,
            &access_state(
                buzz_db::LiveAuthorizationTarget {
                    session_owner_pubkey: None,
                    ..target
                },
                Some(new_owner),
                true,
                false,
                false,
            ),
            true,
            true,
        ));

        let open_nonmember = access_state(
            buzz_db::LiveAuthorizationTarget {
                session_owner_pubkey: None,
                ..target
            },
            None,
            false,
            false,
            false,
        );
        assert!(live_authorization_allowed(
            &ownerless_at_admission,
            &open_nonmember,
            false,
            false,
        ));
        assert!(!live_authorization_allowed(
            &owner_derived,
            &access_state(target, Some(old_owner), false, true, true),
            true,
            true,
        ));
    }

    #[tokio::test]
    async fn owner_derived_sessions_revalidate_owner_membership_and_identity() {
        let registry = CommunityConnectionRegistry::new();
        let manager = ConnectionManager::new();
        let tenant = community(0x2717);
        let old_owner = [0x81; 32];
        let new_owner = [0x82; 32];
        let lost_owner_member = [0x71; 32];
        let changed_owner = [0x72; 32];
        let direct_member = [0x73; 32];
        let owner_root = register_live_connection(
            &registry,
            &manager,
            tenant,
            lost_owner_member,
            Some(old_owner),
            true,
            crate::nip_fi_session::NipFiWsRoute::Root,
            false,
        );
        let owner_audio = register_live_connection(
            &registry,
            &manager,
            tenant,
            lost_owner_member,
            Some(old_owner),
            true,
            crate::nip_fi_session::NipFiWsRoute::Audio,
            false,
        );
        let changed_owner_audio = register_live_connection(
            &registry,
            &manager,
            tenant,
            changed_owner,
            Some(old_owner),
            true,
            crate::nip_fi_session::NipFiWsRoute::Audio,
            false,
        );
        let _direct_member = register_live_connection(
            &registry,
            &manager,
            tenant,
            direct_member,
            Some(old_owner),
            false,
            crate::nip_fi_session::NipFiWsRoute::Root,
            false,
        );

        let lookup: LiveAuthorizationBatchLookup = Arc::new(move |targets| {
            Box::pin(async move {
                Ok(targets
                    .into_iter()
                    .map(|target| match target.pubkey {
                        key if key == lost_owner_member => {
                            access_state(target, Some(old_owner), false, false, false)
                        }
                        key if key == changed_owner => {
                            access_state(target, Some(new_owner), false, false, false)
                        }
                        _ => access_state(target, Some(new_owner), true, false, false),
                    })
                    .collect())
            })
        });
        let report = revalidate_live_authorization_sessions(
            &registry,
            &manager,
            true,
            true,
            &CancellationToken::new(),
            lookup,
        )
        .await;

        assert_eq!(report.checked_targets, 3);
        assert_eq!(report.closed_sessions, 3);
        assert!(owner_root.cancel.is_cancelled());
        assert!(owner_audio.cancel.is_cancelled());
        assert!(changed_owner_audio.cancel.is_cancelled());
        assert!(!_direct_member.cancel.is_cancelled());
    }

    #[tokio::test]
    async fn captured_owner_removal_and_ban_revoke_only_the_owned_sessions() {
        let registry = CommunityConnectionRegistry::new();
        let manager = ConnectionManager::new();
        let tenant = community(0x2719);
        let old_owner = [0x91; 32];
        let new_owner = [0x92; 32];
        let removed_agent = [0x93; 32];
        let banned_agent = [0x94; 32];

        let removed_session = register_live_connection_with_owner_membership(
            &registry,
            &manager,
            tenant,
            removed_agent,
            Some(old_owner),
            true,
            false,
            crate::nip_fi_session::NipFiWsRoute::Root,
            false,
        );
        let removed_agent_direct = register_live_connection(
            &registry,
            &manager,
            tenant,
            removed_agent,
            Some(new_owner),
            false,
            crate::nip_fi_session::NipFiWsRoute::Audio,
            false,
        );
        let banned_session = register_live_connection_with_owner_membership(
            &registry,
            &manager,
            tenant,
            banned_agent,
            Some(old_owner),
            true,
            false,
            crate::nip_fi_session::NipFiWsRoute::Audio,
            false,
        );
        let banned_agent_direct = register_live_connection(
            &registry,
            &manager,
            tenant,
            banned_agent,
            Some(new_owner),
            false,
            crate::nip_fi_session::NipFiWsRoute::Root,
            false,
        );

        let lookup: LiveAuthorizationBatchLookup = Arc::new(move |targets| {
            Box::pin(async move {
                Ok(targets
                    .into_iter()
                    .map(|target| {
                        access_state(
                            target,
                            Some(new_owner),
                            true,
                            false,
                            target.pubkey == banned_agent
                                && target.session_owner_pubkey == Some(old_owner),
                        )
                    })
                    .collect())
            })
        });
        let report = revalidate_live_authorization_sessions(
            &registry,
            &manager,
            true,
            true,
            &CancellationToken::new(),
            lookup,
        )
        .await;

        assert_eq!(report.closed_sessions, 2);
        assert!(removed_session.cancel.is_cancelled());
        assert!(banned_session.cancel.is_cancelled());
        assert!(
            !removed_agent_direct.cancel.is_cancelled(),
            "the directly admitted principal remains a member after owner removal"
        );
        assert!(
            !banned_agent_direct.cancel.is_cancelled(),
            "an owner ban does not ban the direct principal"
        );
    }

    #[tokio::test]
    async fn revalidation_is_tenant_scoped_for_root_and_audio_sessions() {
        let registry = CommunityConnectionRegistry::new();
        let manager = ConnectionManager::new();
        let community_a = community(0x2711);
        let community_b = community(0x2712);
        let pubkey = [0x44; 32];
        let removed_root = register_live_connection(
            &registry,
            &manager,
            community_a,
            pubkey,
            None,
            false,
            crate::nip_fi_session::NipFiWsRoute::Root,
            false,
        );
        let _member_audio = register_live_connection(
            &registry,
            &manager,
            community_b,
            pubkey,
            None,
            false,
            crate::nip_fi_session::NipFiWsRoute::Audio,
            false,
        );

        let lookup: LiveAuthorizationBatchLookup = Arc::new(move |targets| {
            Box::pin(async move {
                Ok(targets
                    .into_iter()
                    .map(|target| {
                        access_state(
                            target,
                            None,
                            target.community_id == community_b,
                            false,
                            false,
                        )
                    })
                    .collect())
            })
        });
        let report = revalidate_live_authorization_sessions(
            &registry,
            &manager,
            true,
            true,
            &CancellationToken::new(),
            lookup,
        )
        .await;

        assert_eq!(report.checked_targets, 2);
        assert_eq!(report.closed_sessions, 1);
        assert!(removed_root.cancel.is_cancelled());
        assert_eq!(
            *removed_root.reason_rx.borrow(),
            Some(CommunityDisconnectReason::AccessRevoked)
        );
        assert_eq!(
            *_member_audio.reason_rx.borrow(),
            None,
            "same key remains authorized in its own community"
        );

        let ban_lookup: LiveAuthorizationBatchLookup = Arc::new(move |targets| {
            Box::pin(async move {
                Ok(targets
                    .into_iter()
                    .map(|target| {
                        access_state(
                            target,
                            None,
                            true,
                            false,
                            target.community_id == community_b,
                        )
                    })
                    .collect())
            })
        });
        let report = revalidate_live_authorization_sessions(
            &registry,
            &manager,
            true,
            true,
            &CancellationToken::new(),
            ban_lookup,
        )
        .await;
        assert_eq!(report.closed_sessions, 1);
        assert!(
            _member_audio.cancel.is_cancelled(),
            "a community ban applies only in community B"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn outage_closes_are_spread_across_scans_within_revocation_budget() {
        let registry = CommunityConnectionRegistry::new();
        let manager = ConnectionManager::new();
        let tenant = community(0x2722);
        let checked_at = TokioInstant::now();
        // Same target and successful snapshot, but three different socket cutoffs.
        let sessions = [0, 5000, 8999].map(|offset| {
            register_audio_authorization_session_at(
                &registry,
                tenant,
                Uuid::from_u128(9000 + offset),
                [0x49; 32],
                checked_at,
            )
        });
        let mut closes = Vec::new();
        for _ in 0..3 {
            tokio::time::advance(LIVE_AUTHORIZATION_REVALIDATION_INTERVAL).await;
            let report = revalidate_live_authorization_sessions(
                &registry,
                &manager,
                true,
                true,
                &CancellationToken::new(),
                database_failure_lookup(),
            )
            .await;
            closes.push(report.closed_for_db_failure);
        }
        assert_eq!(
            closes,
            [1, 1, 1],
            "outage does not close all sibling sockets in one sweep"
        );
        assert!(sessions.iter().all(|(_, cancel)| cancel.is_cancelled()));
        assert!(checked_at.elapsed() <= LIVE_AUTHORIZATION_MAX_STALENESS);
        assert!(
            LIVE_AUTHORIZATION_WORST_CASE_STALENESS_SECS
                <= LIVE_AUTHORIZATION_MAX_STALENESS.as_secs()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn incomplete_batch_does_not_refresh_any_target_authorization() {
        let registry = CommunityConnectionRegistry::new();
        let manager = ConnectionManager::new();
        let tenant = community(0x2720);
        let first = register_live_connection(
            &registry,
            &manager,
            tenant,
            [0x45; 32],
            None,
            false,
            crate::nip_fi_session::NipFiWsRoute::Root,
            false,
        );
        let second = register_live_connection(
            &registry,
            &manager,
            tenant,
            [0x46; 32],
            None,
            false,
            crate::nip_fi_session::NipFiWsRoute::Audio,
            false,
        );
        let partial_lookup: LiveAuthorizationBatchLookup = Arc::new(|mut targets| {
            Box::pin(async move {
                Ok(targets
                    .drain(..1)
                    .map(|target| access_state(target, None, true, false, false))
                    .collect())
            })
        });

        let grace = revalidate_live_authorization_sessions(
            &registry,
            &manager,
            true,
            true,
            &CancellationToken::new(),
            Arc::clone(&partial_lookup),
        )
        .await;
        assert_eq!(grace.checked_targets, 0);
        assert_eq!(grace.failed_targets, 2);
        assert_eq!(grace.closed_sessions, 0);
        assert!(!first.cancel.is_cancelled());
        assert!(!second.cancel.is_cancelled());

        tokio::time::advance(
            LIVE_AUTHORIZATION_DB_FAILURE_GRACE + LIVE_AUTHORIZATION_OUTAGE_JITTER,
        )
        .await;
        let expired = revalidate_live_authorization_sessions(
            &registry,
            &manager,
            true,
            true,
            &CancellationToken::new(),
            partial_lookup,
        )
        .await;
        assert_eq!(expired.closed_for_db_failure, 2);
        assert!(first.cancel.is_cancelled());
        assert!(second.cancel.is_cancelled());
    }

    #[tokio::test(start_paused = true)]
    async fn scan_timeout_keeps_stale_sessions_oldest_for_the_next_bounded_scan() {
        const PEERS: usize =
            LIVE_AUTHORIZATION_BATCH_SIZE * LIVE_AUTHORIZATION_QUERY_CONCURRENCY * 5;
        const TARGETS: usize = PEERS + 1;

        let registry = CommunityConnectionRegistry::new();
        let manager = ConnectionManager::new();
        let tenant = community(0x2721);
        let peers_checked_at = TokioInstant::now();
        let mut guards = Vec::with_capacity(TARGETS + 1);
        for index in 0..PEERS {
            let mut pubkey = [0; 32];
            pubkey[..8].copy_from_slice(&(index as u64).to_be_bytes());
            let (guard, _) = register_audio_authorization_session_at(
                &registry,
                tenant,
                Uuid::from_u128(index as u128 + 1),
                pubkey,
                peers_checked_at,
            );
            guards.push(guard);
        }

        tokio::time::advance(std::time::Duration::from_millis(500)).await;
        let tail_pubkey = [0xff; 32];
        let tail_checked_at = TokioInstant::now();
        let tail_target = buzz_db::LiveAuthorizationTarget {
            community_id: tenant,
            pubkey: tail_pubkey,
            session_owner_pubkey: None,
        };
        let (tail_old_guard, tail_old_cancel) = register_audio_authorization_session_at(
            &registry,
            tenant,
            Uuid::from_u128(PEERS as u128 + 1),
            tail_pubkey,
            tail_checked_at,
        );
        guards.push(tail_old_guard);

        tokio::time::advance(std::time::Duration::from_millis(500)).await;
        let tail_new_checked_at = TokioInstant::now();
        let (tail_new_guard, tail_new_cancel) = register_audio_authorization_session_at(
            &registry,
            tenant,
            Uuid::from_u128(PEERS as u128 + 2),
            tail_pubkey,
            tail_new_checked_at,
        );
        guards.push(tail_new_guard);

        let first_batch = Arc::new(std::sync::Mutex::new(None));
        let delayed_success: LiveAuthorizationBatchLookup = Arc::new({
            let first_batch = Arc::clone(&first_batch);
            move |targets| {
                let mut recorded = first_batch.lock().expect("first scan batch lock");
                if recorded.is_none() {
                    *recorded = Some(targets.clone());
                }
                drop(recorded);
                Box::pin(async move {
                    // Five waves finish just under the shared deadline; the
                    // final tail batch is still running when ScanTimeout fires.
                    tokio::time::sleep(std::time::Duration::from_millis(990)).await;
                    Ok(targets
                        .into_iter()
                        .map(|target| access_state(target, None, false, false, false))
                        .collect())
                })
            }
        });

        let first_report = revalidate_live_authorization_sessions(
            &registry,
            &manager,
            false,
            false,
            &CancellationToken::new(),
            delayed_success,
        )
        .await;

        assert!(first_report.scan_timed_out);
        assert_eq!(first_report.checked_targets, PEERS);
        assert_eq!(first_report.failed_targets, 1);
        assert_eq!(first_report.closed_sessions, 0);
        assert!(!tail_old_cancel.is_cancelled());
        assert!(!tail_new_cancel.is_cancelled());
        let first_batch = first_batch
            .lock()
            .expect("first scan batch lock")
            .clone()
            .expect("scan should start at least one batch");
        assert_eq!(first_batch.len(), LIVE_AUTHORIZATION_BATCH_SIZE);
        assert_eq!(first_batch[0].pubkey, [0; 32]);
        assert_eq!(first_batch[1].pubkey[..8], 1_u64.to_be_bytes());
        let unrefreshed = registry
            .live_authorization_sessions()
            .into_iter()
            .filter(|session| session.pubkey == tail_pubkey)
            .collect::<Vec<_>>();
        assert_eq!(unrefreshed.len(), 2);
        let unrefreshed_checks = unrefreshed
            .iter()
            .map(|session| session.last_checked_at)
            .collect::<Vec<_>>();
        assert!(unrefreshed_checks.contains(&tail_checked_at));
        assert!(unrefreshed_checks.contains(&tail_new_checked_at));

        let first_retry_batch = Arc::new(std::sync::Mutex::new(None));
        let retry_failure: LiveAuthorizationBatchLookup = Arc::new({
            let first_retry_batch = Arc::clone(&first_retry_batch);
            move |targets| {
                let mut recorded = first_retry_batch.lock().expect("retry scan batch lock");
                if recorded.is_none() {
                    *recorded = Some(targets.clone());
                }
                drop(recorded);
                Box::pin(async move {
                    std::future::pending::<buzz_db::Result<Vec<buzz_db::LiveAuthorizationState>>>()
                        .await
                })
            }
        });
        let retry_report = revalidate_live_authorization_sessions(
            &registry,
            &manager,
            false,
            false,
            &CancellationToken::new(),
            retry_failure,
        )
        .await;

        assert!(retry_report.scan_timed_out);
        assert_eq!(retry_report.failed_targets, TARGETS);
        let first_retry_batch = first_retry_batch
            .lock()
            .expect("retry scan batch lock")
            .clone()
            .expect("retry scan should start at least one batch");
        assert_eq!(first_retry_batch[0], tail_target);
        assert!(tail_old_cancel.is_cancelled());
        assert!(tail_new_cancel.is_cancelled());
        drop(guards);
    }

    #[tokio::test]
    async fn revalidation_preserves_denial_semantics_for_root_audio_and_nip_fi() {
        let registry = CommunityConnectionRegistry::new();
        let manager = ConnectionManager::new();
        let tenant = community(0x2713);
        let cases = [
            (crate::nip_fi_session::NipFiWsRoute::Root, false),
            (crate::nip_fi_session::NipFiWsRoute::Root, true),
            (crate::nip_fi_session::NipFiWsRoute::Audio, false),
            (crate::nip_fi_session::NipFiWsRoute::Audio, true),
        ];
        let mut sessions = cases
            .iter()
            .enumerate()
            .map(|(index, (route, nip_fi))| {
                register_live_connection(
                    &registry,
                    &manager,
                    tenant,
                    [index as u8 + 1; 32],
                    None,
                    false,
                    *route,
                    *nip_fi,
                )
            })
            .collect::<Vec<_>>();

        let lookup: LiveAuthorizationBatchLookup = Arc::new(|targets| {
            Box::pin(async move {
                Ok(targets
                    .into_iter()
                    .map(|target| access_state(target, None, false, false, false))
                    .collect())
            })
        });
        let report = revalidate_live_authorization_sessions(
            &registry,
            &manager,
            true,
            false,
            &CancellationToken::new(),
            lookup,
        )
        .await;

        assert_eq!(report.closed_sessions, 4);
        for session in &sessions {
            assert!(session.cancel.is_cancelled());
        }
        assert_eq!(
            *sessions[0].reason_rx.borrow(),
            Some(CommunityDisconnectReason::AccessRevoked)
        );
        let root_fi = sessions[1]
            .terminal_rx
            .try_recv()
            .expect("NIP-FI root terminal denial");
        let WsMessage::Text(root_fi) = root_fi else {
            panic!("expected NIP-FI root denial frame");
        };
        assert!(root_fi.contains("authorization denied"));
        assert_eq!(
            *sessions[2].reason_rx.borrow(),
            Some(CommunityDisconnectReason::AccessRevoked)
        );
        let audio_fi = sessions[3]
            .terminal_rx
            .try_recv()
            .expect("NIP-FI audio terminal denial");
        let WsMessage::Text(audio_fi) = audio_fi else {
            panic!("expected NIP-FI audio denial frame");
        };
        assert!(audio_fi.contains("authorization denied"));
    }

    #[tokio::test(start_paused = true)]
    async fn database_failure_grace_is_bounded_and_success_resets_it() {
        let registry = CommunityConnectionRegistry::new();
        let manager = ConnectionManager::new();
        let tenant = community(0x2714);
        let pubkey = [0x55; 32];
        let mut sessions = [
            register_live_connection(
                &registry,
                &manager,
                tenant,
                pubkey,
                None,
                false,
                crate::nip_fi_session::NipFiWsRoute::Root,
                false,
            ),
            register_live_connection(
                &registry,
                &manager,
                tenant,
                pubkey,
                None,
                false,
                crate::nip_fi_session::NipFiWsRoute::Root,
                true,
            ),
            register_live_connection(
                &registry,
                &manager,
                tenant,
                pubkey,
                None,
                false,
                crate::nip_fi_session::NipFiWsRoute::Audio,
                false,
            ),
            register_live_connection(
                &registry,
                &manager,
                tenant,
                pubkey,
                None,
                false,
                crate::nip_fi_session::NipFiWsRoute::Audio,
                true,
            ),
        ];
        let failure = database_failure_lookup();
        let first = revalidate_live_authorization_sessions(
            &registry,
            &manager,
            true,
            true,
            &CancellationToken::new(),
            Arc::clone(&failure),
        )
        .await;
        assert_eq!(first.closed_sessions, 0);
        assert_eq!(first.failed_targets, 1);

        tokio::time::advance(
            LIVE_AUTHORIZATION_DB_FAILURE_GRACE - std::time::Duration::from_secs(1),
        )
        .await;
        let recovered: LiveAuthorizationBatchLookup = Arc::new(|targets| {
            Box::pin(async move {
                Ok(targets
                    .into_iter()
                    .map(|target| access_state(target, None, true, false, false))
                    .collect())
            })
        });
        let success = revalidate_live_authorization_sessions(
            &registry,
            &manager,
            true,
            true,
            &CancellationToken::new(),
            recovered,
        )
        .await;
        assert_eq!(success.checked_targets, 1);
        assert!(sessions
            .iter()
            .all(|session| !session.cancel.is_cancelled()));

        tokio::time::advance(
            LIVE_AUTHORIZATION_DB_FAILURE_GRACE - std::time::Duration::from_secs(1),
        )
        .await;
        let repeated_failure = revalidate_live_authorization_sessions(
            &registry,
            &manager,
            true,
            true,
            &CancellationToken::new(),
            Arc::clone(&failure),
        )
        .await;
        assert_eq!(repeated_failure.closed_sessions, 0);
        tokio::time::advance(LIVE_AUTHORIZATION_OUTAGE_JITTER + std::time::Duration::from_secs(1))
            .await;
        let expired_grace = revalidate_live_authorization_sessions(
            &registry,
            &manager,
            true,
            true,
            &CancellationToken::new(),
            failure,
        )
        .await;
        assert_eq!(expired_grace.closed_for_db_failure, 4);
        assert!(sessions.iter().all(|session| session.cancel.is_cancelled()));

        // The same terminal chosen by revalidation must reach access logging,
        // rather than falling back to the generic cancellation reason.
        let state = crate::state::tests::test_state().await;
        let (mut conn, _rx) = crate::connection::tests::test_conn_with_auth(
            crate::connection::tests::authenticated_state(),
        );
        Arc::get_mut(&mut conn)
            .expect("sole fixture owner")
            .community_control = sessions[0].control.clone();
        assert_eq!(
            crate::connection::server_close_reason(&state, &conn),
            Some("authorization_unavailable")
        );

        assert_eq!(
            *sessions[0].reason_rx.borrow(),
            Some(CommunityDisconnectReason::AuthorizationUnavailable)
        );
        for index in [1, 3] {
            let frame = sessions[index]
                .terminal_rx
                .try_recv()
                .expect("NIP-FI unavailable terminal frame");
            let WsMessage::Text(frame) = frame else {
                panic!("expected NIP-FI unavailable frame");
            };
            assert!(frame.contains("authorization unavailable"));
        }
        assert_eq!(
            *sessions[2].reason_rx.borrow(),
            Some(CommunityDisconnectReason::AuthorizationUnavailable)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn query_timeout_does_not_extend_the_authorization_grace() {
        let registry = CommunityConnectionRegistry::new();
        let manager = ConnectionManager::new();
        let session = register_live_connection(
            &registry,
            &manager,
            community(0x2718),
            [0x56; 32],
            None,
            false,
            crate::nip_fi_session::NipFiWsRoute::Audio,
            false,
        );
        let timeout_lookup: LiveAuthorizationBatchLookup = Arc::new(|_| {
            Box::pin(async {
                std::future::pending::<buzz_db::Result<Vec<buzz_db::LiveAuthorizationState>>>()
                    .await
            })
        });

        let first = revalidate_live_authorization_sessions(
            &registry,
            &manager,
            true,
            true,
            &CancellationToken::new(),
            Arc::clone(&timeout_lookup),
        )
        .await;
        assert_eq!(first.failed_targets, 1);
        assert_eq!(first.closed_sessions, 0);
        tokio::time::advance(
            LIVE_AUTHORIZATION_DB_FAILURE_GRACE + LIVE_AUTHORIZATION_OUTAGE_JITTER
                - LIVE_AUTHORIZATION_QUERY_TIMEOUT.saturating_mul(2),
        )
        .await;
        let expired = revalidate_live_authorization_sessions(
            &registry,
            &manager,
            true,
            true,
            &CancellationToken::new(),
            timeout_lookup,
        )
        .await;

        assert_eq!(expired.closed_for_db_failure, 1);
        assert_eq!(
            *session.reason_rx.borrow(),
            Some(CommunityDisconnectReason::AuthorizationUnavailable)
        );
        assert!(session.cancel.is_cancelled());
    }

    #[tokio::test]
    async fn admission_added_during_a_scan_is_checked_on_the_next_scan() {
        let registry = Arc::new(CommunityConnectionRegistry::new());
        let manager = Arc::new(ConnectionManager::new());
        let tenant = community(0x2715);
        let _first = register_live_connection(
            &registry,
            &manager,
            tenant,
            [0x61; 32],
            None,
            false,
            crate::nip_fi_session::NipFiWsRoute::Audio,
            false,
        );
        let started = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let lookup: LiveAuthorizationBatchLookup = Arc::new({
            let started = Arc::clone(&started);
            let release = Arc::clone(&release);
            move |targets| {
                let started = Arc::clone(&started);
                let release = Arc::clone(&release);
                Box::pin(async move {
                    started.wait().await;
                    release.wait().await;
                    Ok(targets
                        .into_iter()
                        .map(|target| access_state(target, None, true, false, false))
                        .collect())
                })
            }
        });
        let scan_registry = Arc::clone(&registry);
        let scan_manager = Arc::clone(&manager);
        let scan = tokio::spawn(async move {
            revalidate_live_authorization_sessions(
                &scan_registry,
                &scan_manager,
                true,
                true,
                &CancellationToken::new(),
                lookup,
            )
            .await
        });

        started.wait().await;
        let admitted_during_scan = register_live_connection(
            &registry,
            &manager,
            tenant,
            [0x62; 32],
            None,
            false,
            crate::nip_fi_session::NipFiWsRoute::Audio,
            false,
        );
        release.wait().await;
        let first_report = scan.await.expect("first revalidation task");
        assert_eq!(first_report.checked_targets, 1);
        assert!(!admitted_during_scan.cancel.is_cancelled());

        let next_lookup: LiveAuthorizationBatchLookup = Arc::new(|targets| {
            Box::pin(async move {
                Ok(targets
                    .into_iter()
                    .map(|target| {
                        access_state(target, None, target.pubkey == [0x61; 32], false, false)
                    })
                    .collect())
            })
        });
        let next_report = revalidate_live_authorization_sessions(
            &registry,
            &manager,
            true,
            true,
            &CancellationToken::new(),
            next_lookup,
        )
        .await;
        assert_eq!(next_report.closed_sessions, 1);
        assert!(admitted_during_scan.cancel.is_cancelled());
    }

    struct InFlightQuery(Arc<AtomicUsize>);

    impl Drop for InFlightQuery {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn ten_thousand_sessions_use_bounded_batches_and_query_concurrency() {
        const PRINCIPALS: usize = 10_000;
        let registry = CommunityConnectionRegistry::new();
        let manager = ConnectionManager::new();
        let tenant = community(0x2716);
        let mut guards = Vec::with_capacity(PRINCIPALS);
        for index in 0..PRINCIPALS {
            let mut pubkey = [0; 32];
            pubkey[..8].copy_from_slice(&(index as u64).to_be_bytes());
            let cancel = CancellationToken::new();
            let control = CommunityConnectionControl::new(cancel.clone());
            control.mark_live_authorized(
                pubkey,
                None,
                false,
                false,
                false,
                crate::nip_fi_session::NipFiWsRoute::Audio,
                TokioInstant::now(),
            );
            guards.push(registry.register(Uuid::new_v4(), tenant, control));
        }

        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));
        let max_batch = Arc::new(AtomicUsize::new(0));
        let total_targets = Arc::new(AtomicUsize::new(0));
        let lookup: LiveAuthorizationBatchLookup = Arc::new({
            let in_flight = Arc::clone(&in_flight);
            let max_in_flight = Arc::clone(&max_in_flight);
            let max_batch = Arc::clone(&max_batch);
            let total_targets = Arc::clone(&total_targets);
            move |targets| {
                let in_flight = Arc::clone(&in_flight);
                let max_in_flight = Arc::clone(&max_in_flight);
                let max_batch = Arc::clone(&max_batch);
                let total_targets = Arc::clone(&total_targets);
                Box::pin(async move {
                    let active = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    max_in_flight.fetch_max(active, Ordering::SeqCst);
                    max_batch.fetch_max(targets.len(), Ordering::SeqCst);
                    total_targets.fetch_add(targets.len(), Ordering::SeqCst);
                    let _in_flight = InFlightQuery(in_flight);
                    tokio::task::yield_now().await;
                    Ok(targets
                        .into_iter()
                        .map(|target| access_state(target, None, false, false, false))
                        .collect())
                })
            }
        });

        let started_at = std::time::Instant::now();
        let report = revalidate_live_authorization_sessions(
            &registry,
            &manager,
            false,
            false,
            &CancellationToken::new(),
            lookup,
        )
        .await;
        let elapsed = started_at.elapsed();

        assert_eq!(report.checked_targets, PRINCIPALS);
        assert_eq!(report.closed_sessions, 0);
        assert_eq!(
            max_batch.load(Ordering::SeqCst),
            LIVE_AUTHORIZATION_BATCH_SIZE
        );
        assert_eq!(total_targets.load(Ordering::SeqCst), PRINCIPALS);
        assert!(max_in_flight.load(Ordering::SeqCst) <= LIVE_AUTHORIZATION_QUERY_CONCURRENCY);
        assert!(max_in_flight.load(Ordering::SeqCst) > 1);
        eprintln!(
            "10k-session scan: {PRINCIPALS} targets, batch {}, max {} concurrent lookups, {} ms",
            max_batch.load(Ordering::SeqCst),
            max_in_flight.load(Ordering::SeqCst),
            elapsed.as_millis(),
        );
        drop(guards);
    }

    #[cfg(test)]
    mod postgres_tests {
        use super::*;

        /// A token owner's membership is independent of the NIP-OA feature flag.
        /// Drive the production final admission check and scan with the same facts.
        #[tokio::test]
        #[ignore = "requires Postgres"]
        async fn token_owner_admission_survives_scan_with_nip_oa_disabled_until_owner_removal() {
            let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
                .await
                .expect("connect to isolated database");
            let mut state =
                (*crate::state::tests::test_state_with_database_pool(pool).await).clone();
            let mut config = (*state.config).clone();
            config.require_relay_membership = true;
            config.allow_nip_oa_auth = false;
            state.config = Arc::new(config);
            let tenant = state
                .db
                .ensure_configured_community(
                    buzz_db::Scope::Fleet,
                    &format!("token-owner-revalidation-{}.example", Uuid::new_v4()),
                )
                .await
                .expect("create community")
                .id;
            let owner = nostr::Keys::generate();
            let agent = nostr::Keys::generate();
            let owner_bytes = owner.public_key().to_bytes();
            let agent_bytes = agent.public_key().to_bytes();
            for key in [owner_bytes, agent_bytes] {
                state
                    .db
                    .ensure_user_for_authorization(buzz_db::Scope::Home(tenant), &key)
                    .await
                    .expect("create user");
            }
            state
                .db
                .set_agent_owner_for_authorization(
                    buzz_db::Scope::Home(tenant),
                    &agent_bytes,
                    &owner_bytes,
                )
                .await
                .expect("record verified owner");
            let write = state
                .db
                .add_relay_member(
                    buzz_db::Scope::Home(tenant),
                    &owner.public_key().to_hex(),
                    "member",
                    None,
                    &state.relay_keypair,
                )
                .await
                .expect("add owner");
            assert!(write.outcome);

            let admitted = crate::handlers::auth::final_admission_check(
                &state,
                tenant,
                agent.public_key(),
                None,
                None,
                Some(owner.public_key()),
                Some(owner_bytes),
            )
            .await;
            assert!(admitted.denial.is_none());
            assert!(admitted.membership_via_owner);
            let without_token = crate::handlers::auth::final_admission_check(
                &state,
                tenant,
                agent.public_key(),
                None,
                None,
                None,
                Some(owner_bytes),
            )
            .await;
            assert!(without_token.denial.is_some(), "NIP-OA remains disabled");
            let sessions = [
                crate::nip_fi_session::NipFiWsRoute::Root,
                crate::nip_fi_session::NipFiWsRoute::Audio,
            ]
            .map(|route| {
                register_live_connection_with_owner_membership(
                    &state.community_connections,
                    &state.conn_manager,
                    tenant,
                    agent_bytes,
                    Some(owner_bytes),
                    admitted.owner_was_relay_member_at_admission,
                    admitted.membership_via_owner,
                    route,
                    true,
                )
            });
            assert_eq!(state.revalidate_live_authorizations().await, 0);
            assert!(sessions
                .iter()
                .all(|session| !session.cancel.is_cancelled()));

            let removed = state
                .db
                .remove_relay_member(
                    buzz_db::Scope::Home(tenant),
                    &owner.public_key().to_hex(),
                    &state.relay_keypair,
                )
                .await
                .expect("remove owner without Redis delivery");
            assert_eq!(
                removed.outcome,
                buzz_db::relay_members::RemoveResult::Removed
            );
            assert_eq!(state.revalidate_live_authorizations().await, 2);
            assert!(sessions.iter().all(|session| session.cancel.is_cancelled()));
        }

        #[tokio::test]
        #[ignore = "requires Postgres"]
        async fn missed_member_owner_ban_and_first_owner_link_revoke_root_audio_sessions() {
            let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
                .await
                .expect("connect to disposable PostgreSQL test database");
            let db = Db::from_pool(pool);
            let relay_keypair = nostr::Keys::generate();
            let host = format!("live-authorization-{}.example", Uuid::new_v4().simple());
            let tenant = db
                .ensure_configured_community(buzz_db::Scope::Fleet, &host)
                .await
                .expect("create test community")
                .id;
            let direct_member = nostr::Keys::generate().public_key().to_bytes();
            let removed_agent = nostr::Keys::generate().public_key().to_bytes();
            let banned_agent = nostr::Keys::generate().public_key().to_bytes();
            let removed_owner = nostr::Keys::generate().public_key().to_bytes();
            let banned_owner = nostr::Keys::generate().public_key().to_bytes();
            let current_owner = nostr::Keys::generate().public_key().to_bytes();
            let late_link_agent = nostr::Keys::generate().public_key().to_bytes();
            let stable_agent = nostr::Keys::generate().public_key().to_bytes();
            let actor = nostr::Keys::generate().public_key().to_bytes();
            for key in [
                direct_member,
                removed_agent,
                banned_agent,
                removed_owner,
                banned_owner,
                current_owner,
                late_link_agent,
                stable_agent,
                actor,
            ] {
                db.ensure_user_for_authorization(buzz_db::Scope::Home(tenant), &key)
                    .await
                    .expect("create disposable authorization user");
            }
            for key in [
                direct_member,
                removed_agent,
                banned_agent,
                removed_owner,
                banned_owner,
                current_owner,
                late_link_agent,
                stable_agent,
            ] {
                assert!(
                    db.add_relay_member(
                        buzz_db::Scope::Home(tenant),
                        &hex::encode(key),
                        "member",
                        None,
                        &relay_keypair
                    )
                    .await
                    .expect("add disposable roster member")
                    .outcome
                );
            }
            db.set_agent_owner_for_authorization(
                buzz_db::Scope::Home(tenant),
                &removed_agent,
                &removed_owner,
            )
            .await
            .expect("record removed agent owner before admission");
            db.set_agent_owner_for_authorization(
                buzz_db::Scope::Home(tenant),
                &banned_agent,
                &banned_owner,
            )
            .await
            .expect("record banned agent owner before admission");

            let registry = CommunityConnectionRegistry::new();
            let manager = ConnectionManager::new();
            let root = register_live_connection(
                &registry,
                &manager,
                tenant,
                direct_member,
                None,
                false,
                crate::nip_fi_session::NipFiWsRoute::Root,
                false,
            );
            let audio = register_live_connection(
                &registry,
                &manager,
                tenant,
                direct_member,
                None,
                false,
                crate::nip_fi_session::NipFiWsRoute::Audio,
                false,
            );
            let removed_owner_root = register_live_connection_with_owner_membership(
                &registry,
                &manager,
                tenant,
                removed_agent,
                Some(removed_owner),
                true,
                false,
                crate::nip_fi_session::NipFiWsRoute::Root,
                false,
            );
            let removed_owner_audio = register_live_connection_with_owner_membership(
                &registry,
                &manager,
                tenant,
                removed_agent,
                Some(removed_owner),
                true,
                false,
                crate::nip_fi_session::NipFiWsRoute::Audio,
                false,
            );
            let banned_owner_root = register_live_connection_with_owner_membership(
                &registry,
                &manager,
                tenant,
                banned_agent,
                Some(banned_owner),
                true,
                false,
                crate::nip_fi_session::NipFiWsRoute::Root,
                false,
            );
            let banned_owner_audio = register_live_connection_with_owner_membership(
                &registry,
                &manager,
                tenant,
                banned_agent,
                Some(banned_owner),
                true,
                false,
                crate::nip_fi_session::NipFiWsRoute::Audio,
                false,
            );
            let late_link_root = register_live_connection(
                &registry,
                &manager,
                tenant,
                late_link_agent,
                None,
                false,
                crate::nip_fi_session::NipFiWsRoute::Root,
                false,
            );
            let late_link_audio = register_live_connection(
                &registry,
                &manager,
                tenant,
                late_link_agent,
                None,
                false,
                crate::nip_fi_session::NipFiWsRoute::Audio,
                false,
            );
            let stable_member_root = register_live_connection(
                &registry,
                &manager,
                tenant,
                stable_agent,
                None,
                false,
                crate::nip_fi_session::NipFiWsRoute::Root,
                false,
            );
            let stable_member_audio = register_live_connection(
                &registry,
                &manager,
                tenant,
                stable_agent,
                None,
                false,
                crate::nip_fi_session::NipFiWsRoute::Audio,
                false,
            );

            db.set_agent_owner_for_authorization(
                buzz_db::Scope::Home(tenant),
                &late_link_agent,
                &current_owner,
            )
            .await
            .expect("commit first stored owner link after admission");
            assert_eq!(
                db.remove_relay_member(
                    buzz_db::Scope::Home(tenant),
                    &hex::encode(direct_member),
                    &relay_keypair
                )
                .await
                .expect("commit direct member removal")
                .outcome,
                buzz_db::relay_members::RemoveResult::Removed
            );
            assert_eq!(
                db.remove_relay_member(
                    buzz_db::Scope::Home(tenant),
                    &hex::encode(removed_owner),
                    &relay_keypair
                )
                .await
                .expect("commit captured owner removal")
                .outcome,
                buzz_db::relay_members::RemoveResult::Removed
            );
            db.ban_community_member(
                buzz_db::Scope::Home(tenant),
                &banned_owner,
                &actor,
                None,
                None,
            )
            .await
            .expect("commit captured owner ban");
            // Deliberately send no registry disconnect or Redis command. The
            // sockets remain live until the production scan reads the writer.
            assert!(!root.cancel.is_cancelled());
            assert!(!audio.cancel.is_cancelled());
            assert!(!removed_owner_root.cancel.is_cancelled());
            assert!(!removed_owner_audio.cancel.is_cancelled());
            assert!(!banned_owner_root.cancel.is_cancelled());
            assert!(!banned_owner_audio.cancel.is_cancelled());
            assert!(!late_link_root.cancel.is_cancelled());
            assert!(!late_link_audio.cancel.is_cancelled());
            let committed_at = std::time::Instant::now();

            let lookup: LiveAuthorizationBatchLookup = Arc::new({
                let db = db.clone();
                move |targets| {
                    let db = db.clone();
                    Box::pin(async move { db.live_authorization_state_batch(&targets).await })
                }
            });
            let report = revalidate_live_authorization_sessions(
                &registry,
                &manager,
                true,
                true,
                &CancellationToken::new(),
                lookup,
            )
            .await;
            let elapsed = committed_at.elapsed();

            assert_eq!(report.checked_targets, 5);
            assert_eq!(report.closed_sessions, 8);
            assert!(root.cancel.is_cancelled());
            assert!(audio.cancel.is_cancelled());
            assert!(removed_owner_root.cancel.is_cancelled());
            assert!(removed_owner_audio.cancel.is_cancelled());
            assert!(banned_owner_root.cancel.is_cancelled());
            assert!(banned_owner_audio.cancel.is_cancelled());
            assert!(
                late_link_root.cancel.is_cancelled() && late_link_audio.cancel.is_cancelled(),
                "sessions admitted ownerless are revoked when a stored owner link is later added"
            );
            assert!(
                !stable_member_root.cancel.is_cancelled()
                    && !stable_member_audio.cancel.is_cancelled(),
                "a stable direct member with no owner link remains authorized"
            );
            assert!(elapsed < LIVE_AUTHORIZATION_MAX_STALENESS);
            eprintln!(
                "observed committed-removal, ban, or owner-link change to root/audio-revocation latency: {} ms",
                elapsed.as_millis(),
            );
        }
    }
}

/// One admitted socket and the policy facts captured when it was authorized.
#[derive(Debug, Clone)]
pub(crate) struct LiveAuthorizationSession {
    /// Connection identifier used to close only this socket.
    pub connection_id: Uuid,
    /// Host-resolved tenant for the socket.
    pub community_id: CommunityId,
    /// Route-specific terminal behavior.
    pub route: crate::nip_fi_session::NipFiWsRoute,
    /// NIP-42-authenticated principal.
    pub pubkey: [u8; 32],
    /// Owner recorded when the session was admitted.
    pub owner_pubkey: Option<[u8; 32]>,
    /// Whether the captured owner was a relay member when this socket was admitted.
    pub owner_was_relay_member_at_admission: bool,
    /// Whether closed-relay membership was granted through owner delegation.
    pub membership_via_owner: bool,
    /// Whether delegation came from a verified NIP-FI token rather than NIP-OA.
    pub membership_via_token_owner: bool,
    /// Most recent successful authoritative access check.
    pub last_checked_at: TokioInstant,
}
