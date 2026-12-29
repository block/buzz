//! Cross-pod huddle join coordination over the mesh `HuddleControl` profile.
//!
//! This is the control plane that decides, at join time, *which pod owns a
//! huddle* and wires a client into that owner's room — the counterpart to the
//! media datagram fan-out in [`super::mesh`]. It is the join path
//! [`super::handler`] calls once a client has authed and passed membership.
//!
//! ## Ownership decision (Redis is the arbiter, mesh is only a hint)
//!
//! A huddle's `session_id` is its `channel_id`. Exactly one pod owns it: the
//! holder of the Redis fenced CAS lease. On join we resolve ownership through
//! the [`HuddleDirectory`]:
//!
//! - **No live lease** → this pod acquires it and becomes owner
//!   ([`JoinOutcome::LocalOwner`]). The client admits to a local [`Room`] as in
//!   a single-pod huddle.
//! - **Lease held by us** → [`JoinOutcome::LocalOwner`] at the live generation.
//! - **Lease held by another pod** → [`JoinOutcome::RemoteOwner`]. The client
//!   admits to a *local* room too, but the pod also opens a `HuddleControl`
//!   stream to the owner and registers the client as a remote peer there so the
//!   owner fans media back (see [`super::mesh`]).
//!
//! Membership never grants ownership: it may say "route to that pod," never
//! "take over." The owner side re-validates every registration's fence against
//! Redis on receipt — fencing at every hop, not just at the origin — so a lease
//! that changes between our lookup and the owner's receipt is caught there.
//!
//! ## `HuddleControl` payload schema (owned here)
//!
//! The mesh wire layer carries huddle-control bytes opaquely in
//! [`MeshStreamFrame::Data`](buzz_relay_mesh::MeshStreamFrame). Their layout is
//! [`HuddleControlMsg`], postcard-encoded. Non-owner → owner:
//! [`HuddleControlMsg::RegisterPeer`] / [`HuddleControlMsg::UnregisterPeer`].
//! Owner → non-owner: [`HuddleControlMsg::PeerRegistered`] (assigned index) or
//! [`HuddleControlMsg::RegisterRejected`] (fence/admission failure surfaced to
//! the client as a join error, never a silent media drop).

use std::sync::Arc;
use std::time::Duration;

use buzz_core::CommunityId;
use buzz_relay_mesh::{
    FencedHeader, GoodbyeReason, MeshError, MeshStream, MeshStreamFrame, Profile,
    RelayPeerTransport, RuntimeId, StreamHello, StreamRole,
};
use dashmap::{mapref::entry::Entry, DashMap};
use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use uuid::Uuid;

use super::mesh::{spawn_remote_peer_sink, HuddleMediaSender};
use super::room::{
    AdmissionError, AudioRoomManager, Room, RosterDelta as RoomRosterDelta, RosterPeer,
};
use crate::tunnel::directory::{ReleaseResult, RenewResult, SessionDirectory, SessionLease};

/// The slice of the Redis fenced session directory the huddle join path needs.
///
/// Implemented by the session-directory lane's `SessionDirectory` over the
/// Redis CAS lease (see [`crate::tunnel::directory`]). Kept as a trait so the
/// coordinator is unit-testable without Redis, and so the handler depends on a
/// capability rather than a concrete type. Every method is a fenced,
/// linearizable Redis operation — the arbiter of ownership.
#[async_trait::async_trait]
pub trait HuddleDirectory: Send + Sync {
    /// Look up the live owner + generation for a huddle, or `None` if no lease
    /// exists yet.
    async fn owner_of(
        &self,
        community_id: CommunityId,
        session_id: Uuid,
    ) -> Result<Option<Ownership>, MeshError>;

    /// Acquire ownership of a huddle if it is currently unowned. `owner` is the
    /// runtime that would own the lease (this pod's mesh identity). Returns the
    /// resulting ownership either way: `Acquired` when this pod took the lease
    /// (carrying the full [`HuddleLease`] material so the owner side can renew /
    /// release it), `Held` when another pod won the race (CAS lost) — a routing
    /// hint only, so it carries the lighter [`Ownership`] snapshot.
    async fn acquire(
        &self,
        community_id: CommunityId,
        session_id: Uuid,
        owner: RuntimeId,
    ) -> Result<AcquireOutcome, MeshError>;

    /// Renew an owned huddle lease. The renewer calls this on an interval to
    /// hold the fenced lease; a [`HuddleRenewOutcome::Lost`] or an error is
    /// owner-loss (Redis, the arbiter, no longer names this pod at this
    /// generation). Mesh membership never enters here.
    async fn renew(&self, lease: &HuddleLease) -> Result<HuddleRenewOutcome, MeshError>;

    /// Release an owned huddle lease on clean teardown. A
    /// [`HuddleReleaseOutcome::NotOwner`] means the lease already moved — the
    /// caller lost ownership before it could release, which is owner-loss.
    async fn release(&self, lease: &HuddleLease) -> Result<HuddleReleaseOutcome, MeshError>;

    /// Validate a fenced header against the live lease. Returns a typed
    /// [`MeshError`] fence rejection when the frame is stale / unowned /
    /// owner-mismatched — the caller surfaces this to the client as a join
    /// rejection, never a media drop.
    async fn validate(
        &self,
        community_id: CommunityId,
        fenced: &FencedHeader,
    ) -> Result<(), MeshError>;
}

/// Bridges the concrete Redis-backed [`SessionDirectory`] to the huddle join
/// path's capability trait. Huddle sessions always use the
/// [`Profile::HuddleControl`] profile when acquiring a lease, so the profile is
/// fixed here rather than threaded through the join API.
#[async_trait::async_trait]
impl HuddleDirectory for crate::tunnel::directory::SessionDirectory {
    async fn owner_of(
        &self,
        community_id: CommunityId,
        session_id: Uuid,
    ) -> Result<Option<Ownership>, MeshError> {
        let lease = self
            .lookup(community_id, session_id)
            .await
            .map_err(|e| MeshError::Transport(e.to_string()))?;
        Ok(lease.map(|l| Ownership {
            owner_runtime_id: l.owner_runtime_id,
            generation: l.generation,
        }))
    }

    async fn acquire(
        &self,
        community_id: CommunityId,
        session_id: Uuid,
        owner: RuntimeId,
    ) -> Result<AcquireOutcome, MeshError> {
        use crate::tunnel::directory::AcquireResult;
        let result = self
            .acquire(community_id, session_id, owner, HUDDLE_CONTROL_PROFILE)
            .await
            .map_err(|e| MeshError::Transport(e.to_string()))?;
        Ok(match result {
            // Acquired: keep the full lease so the owner side can renew/release
            // it. Redis is the arbiter — we retain its material, never rebuild
            // authority from `{owner, generation}`.
            AcquireResult::Acquired(l) => AcquireOutcome::Acquired(HuddleLease(l)),
            AcquireResult::Exists(l) => AcquireOutcome::Held(Ownership {
                owner_runtime_id: l.owner_runtime_id,
                generation: l.generation,
            }),
        })
    }

    async fn renew(&self, lease: &HuddleLease) -> Result<HuddleRenewOutcome, MeshError> {
        let result = SessionDirectory::renew(self, &lease.0)
            .await
            .map_err(|e| MeshError::Transport(e.to_string()))?;
        Ok(match result {
            RenewResult::Renewed(l) => HuddleRenewOutcome::Renewed(HuddleLease(l)),
            RenewResult::Lost { .. } => HuddleRenewOutcome::Lost,
        })
    }

    async fn release(&self, lease: &HuddleLease) -> Result<HuddleReleaseOutcome, MeshError> {
        let result = SessionDirectory::release(self, &lease.0)
            .await
            .map_err(|e| MeshError::Transport(e.to_string()))?;
        Ok(match result {
            ReleaseResult::Released(_) => HuddleReleaseOutcome::Released,
            ReleaseResult::NotOwner { .. } => HuddleReleaseOutcome::NotOwner,
        })
    }

    async fn validate(
        &self,
        community_id: CommunityId,
        fenced: &FencedHeader,
    ) -> Result<(), MeshError> {
        self.validate_fenced_header(community_id, fenced).await
    }
}

/// A resolved ownership snapshot: which pod owns a huddle, at what generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ownership {
    /// Runtime holding the Redis lease for this huddle.
    pub owner_runtime_id: RuntimeId,
    /// Fenced generation of this ownership epoch; monotonic per session.
    pub generation: u64,
}

/// Real, fenced lease material for a huddle this pod owns.
///
/// Retained from [`HuddleDirectory::acquire`] so the owner side can renew and
/// release the exact `(owner_runtime_id, generation)` epoch Redis granted —
/// authority is never reconstructed from an `Ownership` snapshot or a mesh
/// membership hint. The inner [`SessionLease`] is the session-directory lane's
/// Redis-arbitrated lease; huddle code treats it as an opaque handle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HuddleLease(pub(crate) SessionLease);

impl HuddleLease {
    /// The fenced generation this lease owns.
    pub fn generation(&self) -> u64 {
        self.0.generation
    }

    /// The runtime that owns this lease (this pod).
    pub fn owner_runtime_id(&self) -> RuntimeId {
        self.0.owner_runtime_id
    }

    fn huddle_key(&self) -> HuddleKey {
        (self.0.community_id, self.0.session_id)
    }
}

/// Result of a huddle-lease renewal. Loss is owner-loss: Redis no longer names
/// this pod at this generation, so the owner must tear down and let clients
/// rejoin against the new owner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HuddleRenewOutcome {
    /// Lease TTL extended; this pod still owns the generation (carries the
    /// refreshed lease).
    Renewed(HuddleLease),
    /// Lease absent or moved to a different owner/generation — owner-loss.
    Lost,
}

/// Result of releasing a huddle lease on teardown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HuddleReleaseOutcome {
    /// Lease deleted; clean release by the owner.
    Released,
    /// Lease absent or already moved — the owner lost it before releasing.
    NotOwner,
}

/// Result of an ownership acquire attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AcquireOutcome {
    /// This pod created the lease and owns the returned generation. Carries the
    /// full [`HuddleLease`] so the owner side can renew/release it.
    Acquired(HuddleLease),
    /// Another pod already holds the lease (CAS lost); route to it instead.
    Held(Ownership),
}

/// What the handler should do with a join, decided by ownership.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JoinOutcome {
    /// This pod owns the huddle: admit the client to a local room directly, as
    /// in a single-pod huddle. Cross-pod peers (if any) reach us over the mesh.
    LocalOwner {
        /// Fenced generation this pod owns — stamped on media it fans out.
        generation: u64,
    },
    /// Another pod owns the huddle: admit the client locally *and* register it
    /// with the owner over `HuddleControl` so the owner fans media back. The
    /// fenced header is pre-validated against the live lease; the owner
    /// re-validates on receipt.
    RemoteOwner {
        /// Owner to open the `HuddleControl` stream to.
        owner_runtime_id: RuntimeId,
        /// Fenced generation of the owner's epoch.
        generation: u64,
    },
}

impl JoinOutcome {
    /// Fenced generation carried by both local- and remote-owner outcomes.
    #[must_use]
    pub const fn generation(&self) -> u64 {
        match *self {
            JoinOutcome::LocalOwner { generation }
            | JoinOutcome::RemoteOwner { generation, .. } => generation,
        }
    }

    /// The fenced header for frames this join produces, given the huddle's
    /// session id (its channel id) and resolved owner. For a local-owner join
    /// the owner is this pod (`local_runtime_id`); for a remote-owner join it
    /// is the resolved owner.
    pub fn fenced_header(&self, session_id: Uuid, local_runtime_id: RuntimeId) -> FencedHeader {
        match *self {
            JoinOutcome::LocalOwner { generation } => FencedHeader {
                session_id,
                generation,
                owner_runtime_id: local_runtime_id,
            },
            JoinOutcome::RemoteOwner {
                owner_runtime_id,
                generation,
            } => FencedHeader {
                session_id,
                generation,
                owner_runtime_id,
            },
        }
    }
}

/// Outcome of [`resolve_join`]: the routing verdict plus, on the arm that
/// freshly acquired the lease, the real [`HuddleLease`] to install in the
/// [`HuddleOwnerRegistry`].
///
/// `acquired` is `Some` **only** when this call won the Redis CAS and minted a
/// new lease (`JoinOutcome::LocalOwner` via acquire). The steady-state owner
/// arm and every remote-owner arm carry `None`: a steady-state owner reuses the
/// registry's existing renewer rather than rebuilding authority from the
/// generation snapshot, honoring the authority-not-snapshot rule.
#[derive(Debug)]
pub struct ResolvedJoin {
    /// What the handler should do with the join.
    pub outcome: JoinOutcome,
    /// The freshly-acquired owner lease, present only on the acquire arm.
    pub acquired: Option<HuddleLease>,
}

/// Resolve who owns a huddle and how this pod should join it.
///
/// The ownership plane is Redis-arbitrated: we look up the live lease and, only
/// if the huddle is unowned, attempt to acquire it (losing the CAS gracefully
/// hands us a `RemoteOwner` outcome pointing at the winner). A remote-owner
/// outcome is fence-validated against the live lease before we route to it, so
/// a caller never opens a control stream on a header Redis would reject.
///
/// On the arm that freshly acquires the lease, the real [`HuddleLease`] is
/// returned in [`ResolvedJoin::acquired`] so the caller installs one per-room
/// renewer in the [`HuddleOwnerRegistry`] — the authority is the lease Redis
/// minted, never rebuilt from the generation snapshot.
///
/// `local_runtime_id` is this pod's mesh identity, used to tell "I own it" from
/// "someone else owns it."
pub async fn resolve_join<D: HuddleDirectory + ?Sized>(
    directory: &D,
    community_id: CommunityId,
    session_id: Uuid,
    local_runtime_id: RuntimeId,
) -> Result<ResolvedJoin, MeshError> {
    // Look up the live lease first: the common steady-state case is an already
    // owned huddle, and we avoid an acquire attempt (and its generation INCR
    // race window) when a live owner already exists.
    let ownership = match directory.owner_of(community_id, session_id).await? {
        Some(o) => o,
        None => {
            // Unowned: try to take it. A lost CAS means a peer beat us to it
            // between our lookup and acquire — treat the winner as the owner.
            match directory
                .acquire(community_id, session_id, local_runtime_id)
                .await?
            {
                AcquireOutcome::Acquired(o) => {
                    let generation = o.generation();
                    return Ok(ResolvedJoin {
                        outcome: JoinOutcome::LocalOwner { generation },
                        acquired: Some(o),
                    });
                }
                AcquireOutcome::Held(o) => o,
            }
        }
    };

    if ownership.owner_runtime_id == local_runtime_id {
        return Ok(ResolvedJoin {
            outcome: JoinOutcome::LocalOwner {
                generation: ownership.generation,
            },
            acquired: None,
        });
    }

    // Remote owner: validate the fence against the live lease before we commit
    // to routing there. This is the origin-side hop of the fencing law; the
    // owner re-validates on receipt.
    let fenced = FencedHeader {
        session_id,
        generation: ownership.generation,
        owner_runtime_id: ownership.owner_runtime_id,
    };
    directory.validate(community_id, &fenced).await?;

    Ok(ResolvedJoin {
        outcome: JoinOutcome::RemoteOwner {
            owner_runtime_id: ownership.owner_runtime_id,
            generation: ownership.generation,
        },
        acquired: None,
    })
}

/// How long to wait between re-resolves while a `LocalOwner` snapshot has no
/// live registry entry yet, and how many times to try before failing closed.
/// The CAS winner installs its registry entry immediately after the (fast,
/// local) `add_peer`, so the ambiguous window is tiny; ~500 ms of bounded
/// polling covers it with wide margin without ever proceeding ownerless.
const OWNER_READY_RETRY_INTERVAL: Duration = Duration::from_millis(20);
const OWNER_READY_MAX_ATTEMPTS: u32 = 25;

/// Elapsed-time budget for the retry loop, checked only between attempts so an
/// in-flight attempt (and any lease CAS inside it) is never cut off.
const OWNER_READY_BUDGET: Duration = Duration::from_secs(2);

/// Per-await bounds of the production [`SessionDirectory`] call chain.
///
/// Each constant mirrors the awaits of one directory method, in order, and
/// each await's own bound: the shared Redis connection's connect timeout (a
/// command issued while it is down waits for one attempt), its response
/// timeout for one command (every script is a single `EVAL`), and the
/// serving-write lease SQL bound.
#[cfg(test)]
pub(crate) mod worst_case {
    use std::time::Duration;

    const CHECKOUT: Duration = buzz_pubsub::REDIS_CONNECT_TIMEOUT;
    const REDIS_COMMAND: Duration = buzz_pubsub::REDIS_RESPONSE_TIMEOUT;
    const LEASE_SQL: Duration = buzz_db::deletion::SERVING_WRITE_LEASE_SQL_TIMEOUT;

    const fn max(a: Duration, b: Duration) -> Duration {
        if a.as_nanos() > b.as_nanos() {
            a
        } else {
            b
        }
    }

    /// `lookup` / `validate_fenced_header`: checkout, one command.
    pub(crate) const REDIS_READ: Duration = CHECKOUT.saturating_add(REDIS_COMMAND);

    /// `acquire` / `release`: begin serving-write lease, checkout, verify,
    /// `EVAL`, verify, then either `finish` or (acquire, verification failed)
    /// the exact-generation discard on the same connection.
    pub(crate) const FENCED_MUTATION: Duration = LEASE_SQL
        .saturating_add(CHECKOUT)
        .saturating_add(LEASE_SQL)
        .saturating_add(REDIS_COMMAND)
        .saturating_add(LEASE_SQL)
        .saturating_add(max(LEASE_SQL, REDIS_COMMAND));

    /// One [`super::resolve_join`]: `owner_of`, `acquire` returning `Held`,
    /// then `validate` of the remote owner.
    pub(crate) const RESOLVE_ATTEMPT: Duration = REDIS_READ
        .saturating_add(FENCED_MUTATION)
        .saturating_add(REDIS_READ);

    /// Permit hold: [`super::resolve_join_owner_ready`]'s retry budget plus one
    /// attempt that started just before it ran out. This bounds how long the
    /// audio lease permit can delay NIP-FI expiry quiescence.
    pub(crate) const PERMIT_HOLD: Duration =
        super::OWNER_READY_BUDGET.saturating_add(RESOLVE_ATTEMPT);

    /// Expiry to socket close: the permit hold, then the cancel exit's
    /// `release` of the won lease, then the bounded terminal flush.
    pub(crate) const EXIT: Duration = PERMIT_HOLD
        .saturating_add(FENCED_MUTATION)
        .saturating_add(crate::connection::WS_TERMINAL_FLUSH_TIMEOUT);
}

/// Resolve a join and, on the steady-state `LocalOwner` reuse arm, ensure a
/// live owner renewer actually exists before the caller admits a local owner
/// peer.
///
/// [`resolve_join`] returns `LocalOwner { generation }` with `acquired = None`
/// whenever Redis names this pod the owner but this call did not mint the lease
/// — the steady-state reuse arm. Reuse is only correct when a live entry exists
/// in the [`HuddleOwnerRegistry`]: that entry carries the `lost` signal the
/// admitted peer's owner-loss watcher selects on. If the CAS winner has
/// resolved but not yet installed its entry (the window between its
/// `resolve_join` and its post-`add_peer` `attach`), a naive reuse would admit
/// a local owner peer with **no** loss watcher — it would fan media at a
/// generation it cannot observe losing, the exact consumer-#2 split-brain the
/// fence exists to prevent.
///
/// So the registry lookup — never the `resolve_join` snapshot — gates reuse:
/// when the snapshot says `LocalOwner`/`acquired = None` but no live entry
/// exists, re-resolve in a bounded loop. Each retry lands on one of:
/// - the winner installed in the meantime → live entry → **reuse**;
/// - the room emptied and released underneath us → `owner_of` is now unowned →
///   our re-acquire wins CAS → `acquired = Some` → **fresh lease**;
/// - still the ambiguous window → sleep and retry.
///
/// If the loop exhausts we fail the join closed (a transient contention error,
/// surfaced to the client exactly like a lost CAS) rather than ever admit an
/// ownerless owner peer. The CAS-winning and remote-owner arms return
/// immediately — only the reuse arm can loop.
pub async fn resolve_join_owner_ready<D: HuddleDirectory + ?Sized>(
    directory: &D,
    community_id: CommunityId,
    session_id: Uuid,
    local_runtime_id: RuntimeId,
    owners: &HuddleOwnerRegistry,
) -> Result<ResolvedJoin, MeshError> {
    let budget_end = tokio::time::Instant::now() + OWNER_READY_BUDGET;
    for _ in 0..OWNER_READY_MAX_ATTEMPTS {
        let resolved = resolve_join(directory, community_id, session_id, local_runtime_id).await?;

        // Only the steady-state reuse arm (LocalOwner minted by another
        // connection) can be ambiguous. The CAS winner (acquired = Some) and
        // every remote-owner arm are authoritative — return them as-is.
        match (&resolved.outcome, &resolved.acquired) {
            (JoinOutcome::LocalOwner { .. }, None) => {
                if owners.signals_for(community_id, session_id).is_some() {
                    return Ok(resolved); // live entry → reuse is safe
                }
                // Ambiguous window: winner not yet attached (or room released
                // underneath us). Wait and re-resolve — the retry either finds
                // the installed entry or wins a fresh CAS.
                if tokio::time::Instant::now() + OWNER_READY_RETRY_INTERVAL >= budget_end {
                    break;
                }
                tokio::time::sleep(OWNER_READY_RETRY_INTERVAL).await;
            }
            _ => return Ok(resolved),
        }
    }

    // Exhausted: fail closed. Never admit a local owner peer with no live
    // renewer — that is the ownerless split-brain this loop exists to prevent.
    Err(MeshError::Transport(format!(
        "huddle owner not ready for session {session_id} after {OWNER_READY_MAX_ATTEMPTS} attempts"
    )))
}

/// Renewal cadence for an owned huddle lease. Mirrors the reliable lane
/// (`crate::tunnel::reliable::DEFAULT_RENEW_INTERVAL`): renew every 10s against
/// the directory's 30s TTL, giving three renew attempts per lease lifetime.
const DEFAULT_HUDDLE_RENEW_INTERVAL: Duration = Duration::from_secs(10);

/// Background huddle-lease renewer plus an observable ownership-loss signal.
///
/// The owner-side analog of the reliable lane's
/// `crate::tunnel::reliable::ReliableLeaseRenewer`, with the identical
/// contract: `lost` is cancelled **only** on fenced owner-loss —
/// [`HuddleRenewOutcome::Lost`], a renew error, a release
/// [`HuddleReleaseOutcome::NotOwner`], or a release error on a non-caller-loss
/// exit. Caller-initiated `cancel` (client drain, clean leave, shutdown) is
/// normal teardown and stays silent.
pub struct HuddleLeaseRenewer {
    /// Worker task. Await during teardown if the caller needs release
    /// completion.
    pub task: JoinHandle<()>,
    /// Cancelled when renewal observes loss / `NotOwner` or a renewal error.
    /// Owner-side `serve_control_loop`s select on this to emit a proactive
    /// `Goodbye(StaleGeneration)` so non-owner pods rejoin against the new
    /// owner.
    pub lost: CancellationToken,
}

/// Start background renewal for an owner-held huddle lease and return a loss
/// signal consumers can observe.
///
/// A mirror of `crate::tunnel::reliable::spawn_observable_renewer`: renew the
/// fenced lease on an interval; on owner-loss trip `lost` and stop; on
/// caller-`cancel` release cleanly and stay silent. `directory` is the fenced
/// arbiter — the sole authority for whether this pod still owns the generation.
pub fn spawn_observable_huddle_renewer<D: HuddleDirectory + ?Sized + 'static>(
    directory: Arc<D>,
    lease: HuddleLease,
    cancel: CancellationToken,
) -> HuddleLeaseRenewer {
    spawn_huddle_renewer_with_interval(directory, lease, cancel, DEFAULT_HUDDLE_RENEW_INTERVAL)
}

fn spawn_huddle_renewer_with_interval<D: HuddleDirectory + ?Sized + 'static>(
    directory: Arc<D>,
    lease: HuddleLease,
    cancel: CancellationToken,
    renew_interval: Duration,
) -> HuddleLeaseRenewer {
    let lost = CancellationToken::new();
    let lost_for_task = lost.clone();
    let task = tokio::spawn(async move {
        let owner_runtime_id = lease.owner_runtime_id();
        let generation = lease.generation();
        let mut interval = tokio::time::interval(renew_interval);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let caller_cancelled = loop {
            tokio::select! {
                _ = cancel.cancelled() => break true,
                _ = interval.tick() => {
                    match directory.renew(&lease).await {
                        Ok(HuddleRenewOutcome::Renewed(_)) => {}
                        Ok(HuddleRenewOutcome::Lost) => {
                            tracing::warn!(
                                %owner_runtime_id,
                                generation,
                                "huddle lease renewal lost"
                            );
                            lost_for_task.cancel();
                            break false;
                        }
                        Err(err) => {
                            tracing::warn!(
                                %owner_runtime_id,
                                generation,
                                error = %err,
                                "huddle lease renewal failed"
                            );
                            lost_for_task.cancel();
                            break false;
                        }
                    }
                }
            }
        };

        match directory.release(&lease).await {
            Ok(HuddleReleaseOutcome::Released) => {}
            Ok(HuddleReleaseOutcome::NotOwner) => {
                tracing::warn!(
                    %owner_runtime_id,
                    generation,
                    "huddle lease release found non-owner"
                );
                lost_for_task.cancel();
            }
            Err(err) => {
                tracing::warn!(
                    %owner_runtime_id,
                    generation,
                    error = %err,
                    "huddle lease release failed"
                );
                // A release error after a clean caller cancel is logged but not
                // owner-loss: we are shutting down anyway. On any other exit
                // (already lost) the signal has already tripped; trip it here
                // too so a loss that only surfaces at release is never silent.
                if !caller_cancelled {
                    lost_for_task.cancel();
                }
            }
        }
    });

    HuddleLeaseRenewer { task, lost }
}

/// Per-room owner-lease coordination shared by the WS-join owner path and the
/// [`HuddleControlAcceptor`].
///
/// The huddle-lease renewer is a per-*room* resource, not per-connection: the
/// pod that wins the Redis CAS holds one lease for the room, and N local owner
/// joiners must not each spawn a renewer racing to renew/release it. This
/// registry holds that single owner state, keyed by community and `session_id`
/// (a channel UUID repeats across communities), so:
/// - the acquiring WS connection installs one renewer ([`Self::attach`]);
/// - later owner joiners and the inbound control acceptor read its signals
///   ([`Self::signals_for`]) instead of rebuilding authority from a
///   generation snapshot;
/// - when the room empties the owner connection releases the lease
///   ([`Self::release`]), cancelling the renewer.
///
/// **The registry, not the `resolve_join` snapshot, gates reuse.** A late
/// joiner whose ownership lookup says "owned by us" but finds no live entry
/// (the room emptied and released underneath it) must re-acquire rather than
/// adopt a torn-down lease — `signals_for` returning `None` is that signal.
#[derive(Default)]
pub struct HuddleOwnerRegistry {
    entries: DashMap<HuddleKey, HuddleOwnerEntry>,
    draining: std::sync::atomic::AtomicBool,
}

/// A huddle's identity on one pod: its community and its channel UUID.
type HuddleKey = (CommunityId, Uuid);

struct HuddleOwnerEntry {
    /// Owner-loss signal fanned into every control loop and owner WS peer for
    /// the room. Cancelled by the renewer on fenced loss.
    lost: CancellationToken,
    /// Owner-drain signal fanned into every control loop and owner WS peer for
    /// the room. Cancelled by [`Self::drain`] so peers close with
    /// `Goodbye(Draining)` rather than the fenced-loss `StaleGeneration` path.
    draining: CancellationToken,
    /// Caller-cancel handed to the renewer; cancelled by [`Self::release`] on
    /// room-empty so the lease is released cleanly (silent, not owner-loss), and
    /// by [`Self::drain`] after the drain signal so Redis releases the fenced
    /// lease promptly.
    cancel: CancellationToken,
    /// Generation this entry's lease owns. `release`/`drain` are fenced on it so
    /// a stale room-empty/drain cannot tear down a newer epoch a re-acquire
    /// installed.
    generation: u64,
}

impl HuddleOwnerEntry {
    fn is_live(&self) -> bool {
        !self.lost.is_cancelled() && !self.draining.is_cancelled()
    }

    fn signals(&self) -> HuddleOwnerSignals {
        HuddleOwnerSignals {
            lost: self.lost.clone(),
            draining: self.draining.clone(),
        }
    }
}

/// Owner-side signals for one huddle epoch. Returned atomically from attach so
/// the CAS winner cannot miss a concurrent drain between installing the owner
/// entry and looking the drain token back up.
pub struct HuddleOwnerSignals {
    /// Fenced-loss signal.
    pub lost: CancellationToken,
    /// Intentional-drain signal.
    pub draining: CancellationToken,
}

impl HuddleOwnerSignals {
    /// Wait until this pod stops owning the huddle, and say why. Drain wins when
    /// both signals have fired.
    pub(crate) async fn closing(&self) -> GoodbyeReason {
        tokio::select! {
            biased;
            _ = self.draining.cancelled() => GoodbyeReason::Draining,
            _ = self.lost.cancelled() => GoodbyeReason::StaleGeneration,
        }
    }
}

impl HuddleOwnerRegistry {
    /// Empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether this runtime has begun shutdown drain. Once true, new huddle
    /// owner admissions fail closed even if they raced an earlier Redis lookup.
    pub fn is_draining(&self) -> bool {
        self.draining.load(std::sync::atomic::Ordering::Acquire)
    }

    pub(crate) fn owns_generation(
        &self,
        community_id: CommunityId,
        session_id: Uuid,
        generation: u64,
    ) -> bool {
        self.live_signals(community_id, session_id, generation)
            .is_some()
    }

    /// The signals of exactly `generation`, or `None` when this pod no longer
    /// owns the huddle under it.
    pub(crate) fn live_signals(
        &self,
        community_id: CommunityId,
        session_id: Uuid,
        generation: u64,
    ) -> Option<HuddleOwnerSignals> {
        let entry = self.entries.get(&(community_id, session_id))?;
        (entry.generation == generation && entry.is_live() && !self.is_draining())
            .then(|| entry.signals())
    }

    /// What to tell another pod when this one no longer owns its generation.
    fn gone_reason(&self) -> GoodbyeReason {
        if self.is_draining() {
            GoodbyeReason::Draining
        } else {
            GoodbyeReason::StaleGeneration
        }
    }

    /// The room's owner-loss and owner-drain signals, or `None` when this pod
    /// holds no live owner lease for the session. A steady-state owner joiner
    /// uses them to reuse the existing renewer instead of acquiring again.
    pub fn signals_for(
        &self,
        community_id: CommunityId,
        session_id: Uuid,
    ) -> Option<HuddleOwnerSignals> {
        self.entries
            .get(&(community_id, session_id))
            .map(|entry| entry.signals())
    }

    /// Wait for the owner entry of exactly `generation` and return its signals.
    ///
    /// The lease is live in Redis from the CAS until the winner's join commits
    /// and attaches, so a passing fence does not prove that this pod can see the
    /// lease end. `None` means this pod is draining, that generation has already
    /// ended (its signals fired, or a newer one is installed), or no such entry
    /// landed in the owner-ready budget because the winner's join failed.
    async fn wait_for_generation(
        &self,
        community_id: CommunityId,
        session_id: Uuid,
        generation: u64,
    ) -> Option<HuddleOwnerSignals> {
        let budget_end = tokio::time::Instant::now() + OWNER_READY_BUDGET;
        loop {
            if let Some(entry) = self.entries.get(&(community_id, session_id)) {
                if entry.generation == generation {
                    return entry.is_live().then(|| entry.signals());
                }
                if entry.generation > generation {
                    return None;
                }
            }
            if self.is_draining()
                || tokio::time::Instant::now() + OWNER_READY_RETRY_INTERVAL >= budget_end
            {
                return None;
            }
            tokio::time::sleep(OWNER_READY_RETRY_INTERVAL).await;
        }
    }

    /// Install the single per-room renewer for a freshly-acquired lease and
    /// return its `lost` signal.
    ///
    /// Called only on the acquire path — Redis CAS admits exactly one
    /// `Acquired` per generation, so at most one caller installs. If a live
    /// entry already exists (a re-acquire racing a not-yet-released prior
    /// epoch) the existing renewer wins and the just-acquired lease is released
    /// by cancelling a throwaway renewer, so no lease leaks.
    pub fn attach<D: HuddleDirectory + ?Sized + 'static>(
        &self,
        directory: Arc<D>,
        lease: HuddleLease,
    ) -> CancellationToken {
        self.attach_signals(directory, lease).lost
    }

    /// Install the single per-room renewer and return both owner-side signals.
    /// The lease names the huddle, so an entry can never sit under another one.
    /// The returned pair is captured from the entry while it is live, so the CAS
    /// winner cannot miss a concurrent drain between attach and a separate
    /// `signals_for` lookup.
    pub fn attach_signals<D: HuddleDirectory + ?Sized + 'static>(
        &self,
        directory: Arc<D>,
        lease: HuddleLease,
    ) -> HuddleOwnerSignals {
        if self.is_draining() {
            let cancel = CancellationToken::new();
            cancel.cancel();
            spawn_observable_huddle_renewer(directory, lease, cancel);
            let draining = CancellationToken::new();
            draining.cancel();
            return HuddleOwnerSignals {
                lost: CancellationToken::new(),
                draining,
            };
        }
        let generation = lease.generation();
        let key = lease.huddle_key();
        let cancel = CancellationToken::new();
        let draining = CancellationToken::new();
        let slot = match self.entries.entry(key) {
            Entry::Occupied(existing) if existing.get().generation >= generation => {
                // A live entry already owns this room; release our extra lease
                // cleanly rather than leaving two renewers on one session.
                cancel.cancel();
                spawn_observable_huddle_renewer(directory, lease, cancel);
                return existing.get().signals();
            }
            slot => slot,
        };
        let lost = spawn_observable_huddle_renewer(directory, lease, cancel.clone()).lost;
        let entry = HuddleOwnerEntry {
            lost: lost.clone(),
            draining: draining.clone(),
            cancel: cancel.clone(),
            generation,
        };
        match slot {
            // This pod lost the older lease, or it could not have acquired a
            // newer one. The older renewer may not have noticed yet, so close
            // the connections of that generation here.
            Entry::Occupied(mut slot) => {
                let older = slot.insert(entry);
                older.lost.cancel();
                older.cancel.cancel();
            }
            Entry::Vacant(slot) => {
                slot.insert(entry);
            }
        }
        // Close the check→insert race with drain_all(): if shutdown began after
        // the first check but before publication, retract this exact epoch and
        // release its lease. A newer epoch, if any, is generation-fenced.
        if self.is_draining() {
            self.drain(key.0, key.1, generation);
            draining.cancel();
            cancel.cancel();
        }
        HuddleOwnerSignals { lost, draining }
    }

    /// Release the room's owner lease on room-empty: cancel the renewer's
    /// caller-token so it releases cleanly (silent) and drop the entry.
    ///
    /// Fenced on `generation`: a stale caller cannot tear down a newer epoch a
    /// re-acquire installed between this caller's room-empty and its release. An
    /// older entry has lost its lease, so it goes with the room too.
    pub fn release(&self, community_id: CommunityId, session_id: Uuid, generation: u64) {
        self.entries
            .remove_if(&(community_id, session_id), |_, entry| {
                let released = entry.generation <= generation;
                if released {
                    entry.cancel.cancel();
                }
                released
            });
    }

    /// Drain a room this pod owns: first fan out an explicit draining signal to
    /// local owner WS peers and remote control streams, then cancel the renewer
    /// so it CAS-releases the fenced lease. Fenced on generation exactly like
    /// [`Self::release`]; drain never transfers ownership, it only clears this
    /// pod's lease so rejoiners acquire through Redis.
    pub fn drain(&self, community_id: CommunityId, session_id: Uuid, generation: u64) -> bool {
        let mut drained = false;
        self.entries
            .remove_if(&(community_id, session_id), |_, entry| {
                if entry.generation == generation {
                    entry.draining.cancel();
                    entry.cancel.cancel();
                    drained = true;
                    true
                } else {
                    false
                }
            });
        drained
    }

    /// Drain every room currently owned by this runtime. Used by SIGTERM
    /// choreography after readiness has flipped and mesh membership is marked
    /// draining. Each individual room remains generation-fenced by [`Self::drain`].
    pub fn drain_all(&self) -> usize {
        self.draining
            .store(true, std::sync::atomic::Ordering::Release);
        let rooms: Vec<(HuddleKey, u64)> = self
            .entries
            .iter()
            .map(|entry| (*entry.key(), entry.generation))
            .collect();
        rooms
            .into_iter()
            .filter(|((community_id, session_id), generation)| {
                self.drain(*community_id, *session_id, *generation)
            })
            .count()
    }

    /// Install an entry with a caller-supplied `lost` token and no renewer, for
    /// tests that exercise the fan-out to the control loop / WS peers in
    /// isolation from the (separately tested) renewer timing.
    #[cfg(test)]
    pub(crate) fn install_for_test(
        &self,
        community_id: CommunityId,
        session_id: Uuid,
        generation: u64,
    ) -> CancellationToken {
        let lost = CancellationToken::new();
        self.entries.insert(
            (community_id, session_id),
            HuddleOwnerEntry {
                lost: lost.clone(),
                draining: CancellationToken::new(),
                cancel: CancellationToken::new(),
                generation,
            },
        );
        lost
    }

    /// The token that a release of the entry cancels.
    #[cfg(test)]
    pub(crate) fn release_token_for_test(
        &self,
        community_id: CommunityId,
        session_id: Uuid,
    ) -> CancellationToken {
        let entry = self.entries.get(&(community_id, session_id));
        entry.expect("live entry").cancel.clone()
    }

    /// Return the generation stored for `session_id`, or `None` if absent.
    /// Used by caller-schedule tests to verify the entry's generation without
    /// accessing the private `entries` map directly.
    #[cfg(test)]
    pub(crate) fn generation_for(
        &self,
        community_id: CommunityId,
        session_id: Uuid,
    ) -> Option<u64> {
        self.entries
            .get(&(community_id, session_id))
            .map(|e| e.generation)
    }

    /// Return `true` if there is a live entry for `session_id`.
    #[cfg(test)]
    pub(crate) fn has_entry(&self, community_id: CommunityId, session_id: Uuid) -> bool {
        self.entries.contains_key(&(community_id, session_id))
    }
}

/// `HuddleControl` stream payload, carried in
/// [`MeshStreamFrame::Data`](buzz_relay_mesh::MeshStreamFrame)`.payload`,
/// postcard-encoded. This schema is owned by the huddle lane; the mesh wire
/// layer treats it as opaque bytes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HuddleControlMsg {
    /// Non-owner → owner: register a local client as a remote peer in the
    /// owner's room. The owner allocates the `peer_index`.
    RegisterPeer {
        /// The community the huddle belongs to, as its raw UUID. Rides the
        /// control frame because the mesh dispatch layer is community-agnostic —
        /// `Hello` and the fenced header carry no community — yet the owner's
        /// Redis fence key is `(community_id, session_id)`. Carried as a `Uuid`,
        /// not a [`CommunityId`], on purpose: `CommunityId` is deliberately
        /// non-deserializable so it can never be minted from client input. This
        /// mesh frame is server-to-server, and the owner reconstitutes the
        /// `CommunityId` explicitly via `from_uuid` before fencing. The
        /// assertion is self-verifying, not trusted: `validate` looks up the key
        /// the owner's own `acquire` created, so a wrong community finds no lease
        /// and is rejected (`no_active_lease`) *before* any room mutation. The
        /// owner latches the community from the first frame and rejects any
        /// later frame on the same stream that names a different one.
        community_id: Uuid,
        /// Nostr pubkey hex of the joining client.
        pubkey: String,
        /// Huddle audio protocol version the client negotiated; the owner's
        /// room is pinned to one version and rejects mismatches.
        protocol_version: u8,
    },
    /// Owner → non-owner: the client is registered; here is its assigned index.
    PeerRegistered {
        /// Pubkey the registration was for (echoed for correlation).
        pubkey: String,
        /// Owner-allocated 0..=254 index; the sole allocator is the owner, so
        /// indices never collide across pods.
        peer_index: u8,
        /// Owner-assigned occupancy epoch for `peer_index`. The non-owner pod
        /// stamps this on protocol v3 media datagrams so the frame carries the
        /// same `[peer_index][epoch]` identity a same-pod speaker's frame would
        /// (see [`RosterEntry::epoch`]).
        epoch: u8,
        /// Complete authoritative roster after this admission. This is in the
        /// registration reply so no media/client identity can precede it.
        roster: RosterSnapshot,
    },
    /// Owner → non-owner: complete authoritative state at `revision`.
    RosterSnapshot {
        /// Owner-monotonic roster revision.
        revision: u64,
        /// Complete authoritative participants.
        peers: Vec<RosterEntry>,
    },
    /// Owner → non-owner: one ordered roster mutation. A revision gap is
    /// recovered by `RosterResync`, never applied speculatively.
    RosterDelta {
        /// Owner-monotonic roster revision.
        revision: u64,
        /// Newly admitted peer, when this is a join.
        joined: Option<RosterEntry>,
        /// Removed peer, when this is a leave.
        left: Option<RosterEntry>,
    },
    /// Non-owner → owner: request a complete snapshot after detecting a gap.
    RosterResync,
    /// Owner → non-owner: registration refused. Surfaced to the client as a
    /// join error (e.g. `room_full`, `upgrade_required`, or a fence rejection),
    /// never a silent media drop.
    RegisterRejected {
        /// Pubkey the registration was for (echoed for correlation).
        pubkey: String,
        /// Machine-readable reason, matching the single-pod WS error `code`s
        /// where applicable (`room_full`, `room_ended`, `upgrade_required`) or
        /// a fence reason (`stale_generation`, `no_active_lease`,
        /// `owner_mismatch`, `future_generation`).
        reason: RegisterRejection,
    },
    /// Non-owner → owner: the local client left; drop its remote peer.
    UnregisterPeer {
        /// Pubkey of the departing client.
        pubkey: String,
    },
    /// Non-owner → owner: the ingress DB transaction for `pubkey` committed
    /// successfully. The owner should now publish the peer's admission (mark
    /// committed, bump roster revision, fire the joined delta and broadcast).
    ///
    /// Sent by the ingress after a successful
    /// `commit_participant_join`, immediately after the DB commit. If this
    /// message is never received (stream close before confirm) the owner
    /// treats the pending slot as rolled back and removes it silently on
    /// stream teardown — the peer was never visible to anyone.
    /// [Fix B: FI-TRACE-COMMIT-BEFORE-PUBLISH]
    CommitConfirmed {
        /// Pubkey the confirmation is for.
        pubkey: String,
    },
    /// Non-owner → owner: like [`Self::RegisterPeer`], but announces that this
    /// ingress runs the commit phase and will send [`Self::CommitConfirmed`]
    /// after its DB commit. The owner holds publication back only for peers
    /// registered with this variant; a plain `RegisterPeer` (pre-commit-phase
    /// ingress) is published immediately, as before. Sent only to owners that
    /// advertise [`HUDDLE_COMMIT_PHASE_CAPABILITY`], so a decoder without this
    /// variant never receives it. Appended last: postcard indexes variants by
    /// position, and every earlier index must keep its pre-commit-phase layout.
    RegisterPeerCommitPhase {
        /// See [`Self::RegisterPeer`].
        community_id: Uuid,
        /// See [`Self::RegisterPeer`].
        pubkey: String,
        /// See [`Self::RegisterPeer`].
        protocol_version: u8,
    },
}

/// Mesh capability advertised by pods whose huddle owner understands
/// [`HuddleControlMsg::RegisterPeerCommitPhase`] and
/// [`HuddleControlMsg::CommitConfirmed`].
pub const HUDDLE_COMMIT_PHASE_CAPABILITY: &str = "huddle-commit-phase";

/// Whether a registration toward `owner` should run the commit phase. Only a
/// positive record for that exact runtime says yes; anything unknown falls back
/// to the pre-commit-phase `RegisterPeer`, which every owner can decode and
/// publishes at registration (never a hold-back with no confirm coming).
pub fn owner_supports_commit_phase(
    membership: &dyn buzz_relay_mesh::RelayMeshMembership,
    owner: RuntimeId,
) -> bool {
    membership.peer_has_capability(owner, HUDDLE_COMMIT_PHASE_CAPABILITY)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
/// One participant in the authoritative owner roster.
pub struct RosterEntry {
    /// Nostr pubkey hex.
    pub pubkey: String,
    /// Owner-assigned media routing index.
    pub peer_index: u8,
    /// Occupancy epoch for `peer_index`, bumped each time the index is reused
    /// by a new pubkey so stale in-flight media frames can be fenced.
    pub epoch: u8,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
/// Complete authoritative roster at one owner revision.
pub struct RosterSnapshot {
    /// Owner-monotonic roster revision.
    pub revision: u64,
    /// Complete participants at this revision.
    pub peers: Vec<RosterEntry>,
}

impl From<RosterPeer> for RosterEntry {
    fn from(peer: RosterPeer) -> Self {
        Self {
            pubkey: peer.pubkey,
            peer_index: peer.peer_index,
            epoch: peer.epoch,
        }
    }
}

/// Why an owner refused a remote-peer registration. Mirrors the single-pod
/// admission failures plus the fence-rejection taxonomy, so a cross-pod join
/// surfaces the same client-facing error a same-pod join would.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RegisterRejection {
    /// Owner's room hit the peer cap / exhausted the index space.
    RoomFull,
    /// Owner's room has ended (auto-ended or archived).
    RoomEnded,
    /// Owner's room is pinned to a different protocol version.
    VersionMismatch {
        /// Version the owner's room is pinned to.
        pinned: u8,
        /// Version the joining client requested.
        requested: u8,
    },
    /// The registration's fence was rejected by Redis on the owner. Carries the
    /// fence reason so `/_mesh` and the client see the same taxonomy the media
    /// path uses.
    Fenced(FenceRejection),
}

/// The Redis fence-rejection reasons, as a serializable enum for the
/// `HuddleControl` wire (the crate's [`MeshError`] fence variants are not
/// `Serialize`). Kept 1:1 with those variants so nothing is lost across the
/// wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FenceRejection {
    /// Frame generation is below the known floor.
    StaleGeneration,
    /// No live lease exists for the session.
    NoActiveLease,
    /// Frame owner does not match the live lease owner.
    OwnerMismatch,
    /// Frame generation does not match the live lease generation.
    FutureGeneration,
}

impl FenceRejection {
    /// Classify a [`MeshError`] fence variant. Returns `None` for non-fence
    /// errors (transport, encode/decode) — those are not registration
    /// rejections and are handled as stream failures by the caller.
    pub fn from_mesh_error(err: &MeshError) -> Option<Self> {
        match err {
            MeshError::StaleGeneration { .. } => Some(Self::StaleGeneration),
            MeshError::NoActiveLease { .. } => Some(Self::NoActiveLease),
            MeshError::OwnerMismatch { .. } => Some(Self::OwnerMismatch),
            MeshError::FutureGeneration { .. } => Some(Self::FutureGeneration),
            _ => None,
        }
    }

    /// Stable machine-readable code, matching the media path / `/_mesh`
    /// taxonomy (`stale_generation` | `no_active_lease` | `owner_mismatch` |
    /// `future_generation`).
    pub fn code(&self) -> &'static str {
        match self {
            Self::StaleGeneration => "stale_generation",
            Self::NoActiveLease => "no_active_lease",
            Self::OwnerMismatch => "owner_mismatch",
            Self::FutureGeneration => "future_generation",
        }
    }
}

/// Encode a [`HuddleControlMsg`] for a `MeshStreamFrame::Data` payload.
pub fn encode_control(msg: &HuddleControlMsg) -> Result<Vec<u8>, MeshError> {
    postcard::to_allocvec(msg).map_err(MeshError::Encode)
}

/// Decode a `HuddleControl` `Data` payload back into a [`HuddleControlMsg`].
pub fn decode_control(bytes: &[u8]) -> Result<HuddleControlMsg, MeshError> {
    postcard::from_bytes(bytes).map_err(MeshError::Decode)
}

/// The tunnel profile these control messages ride. `HuddleControl` is a
/// reliable stream — a dropped roster delta is an unrecoverable peer-index
/// desync, so it never rides datagrams.
pub const HUDDLE_CONTROL_PROFILE: Profile = Profile::HuddleControl;

// ── Owner-side HuddleControl accept path ─────────────────────────────────────
//
// The owner pod hosts the real [`Room`]. When a *non-owner* pod opens a
// `HuddleControl` stream and registers a client, the owner admits that client
// as an ordinary [`AudioPeer`] whose `audio_tx` is drained by
// [`super::mesh::spawn_remote_peer_sink`] back to the non-owner pod as
// datagrams. `Room` never learns about the mesh — a remote participant looks
// exactly like a local one to fan-out.

/// Owner-side handler for inbound `HuddleControl` streams.
///
/// One instance per relay; the boot-seam dispatcher routes every
/// `Profile::HuddleControl` session stream to [`Self::accept_inbound`]. It is
/// the counterpart to Perci's reliable-stream acceptor — same
/// `accept_inbound(from, hello, stream)` shape, different profile and body.
/// The community is not a handshake parameter: it rides the first stateful
/// frame and is self-verified by the fence (see [`Self::serve_control_loop`]).
pub struct HuddleControlAcceptor<D: HuddleDirectory + ?Sized> {
    rooms: Arc<AudioRoomManager>,
    transport: Arc<dyn RelayPeerTransport>,
    directory: Arc<D>,
    local_runtime_id: RuntimeId,
    /// Per-room owner state. The acceptor reads the room's owner-loss signal
    /// from here so every inbound control loop for a room this pod owns fans
    /// the *same* renewer's `lost` — the loss surfaces as a proactive
    /// `Goodbye(StaleGeneration)` to each non-owner pod.
    owners: Arc<HuddleOwnerRegistry>,
}

impl<D: HuddleDirectory + ?Sized> HuddleControlAcceptor<D> {
    /// Build the acceptor. `directory` is the fenced arbiter (re-validated on
    /// every registration); `transport` is used to open the media datagram
    /// sink back to each registering pod; `owners` supplies each room's
    /// owner-loss signal for the control-loop fan-out.
    pub fn new(
        rooms: Arc<AudioRoomManager>,
        transport: Arc<dyn RelayPeerTransport>,
        directory: Arc<D>,
        local_runtime_id: RuntimeId,
        owners: Arc<HuddleOwnerRegistry>,
    ) -> Self {
        Self {
            rooms,
            transport,
            directory,
            local_runtime_id,
            owners,
        }
    }

    /// Accept and validate an inbound `HuddleControl` stream, then serve its
    /// register/unregister control loop until the stream closes.
    ///
    /// The `Hello` is validated **structurally only** — it admits no peer and
    /// touches no room, so it is deliberately not Redis-fenced: the fence key is
    /// `(community_id, session_id)` and the community is not known until the
    /// first `RegisterPeer` frame carries it. Structural checks are: the claimed
    /// sender is the authenticated peer, the role is a `HuddleControl` session,
    /// and this pod is the header's named owner. The first *stateful* operation
    /// (`RegisterPeer`) is where the Redis fence runs, before `room.add_peer` —
    /// see [`Self::serve_control_loop`]. Matches the dispatcher callback shape
    /// `(from, hello, stream)`; no `community_id` param — community rides the
    /// wire and is self-verified by the fence.
    ///
    /// The owner-loss and drain fan-out is read from the [`HuddleOwnerRegistry`]
    /// once the community is known: see [`Self::serve_control_loop`].
    pub async fn accept_inbound(
        &self,
        from: RuntimeId,
        hello: StreamHello,
        stream: MeshStream,
    ) -> Result<(), MeshError> {
        if hello.sender != from {
            return Err(MeshError::Transport(format!(
                "huddle-control hello.sender {} != authenticated peer {from}",
                hello.sender
            )));
        }
        let StreamRole::Session { fenced, profile } = hello.role else {
            return Err(MeshError::Transport(
                "huddle-control stream Hello was not a session role".into(),
            ));
        };
        if profile != Profile::HuddleControl {
            return Err(MeshError::Transport(format!(
                "huddle-control acceptor got profile {profile:?}"
            )));
        }
        // Structural owner check: reject an obviously-misrouted stream cheaply,
        // before serving any frame. This is not the fence — the authoritative
        // Redis re-validation happens per control frame in the loop, keyed by
        // the community the frame carries.
        if fenced.owner_runtime_id != self.local_runtime_id {
            return Err(MeshError::OwnerMismatch {
                session_id: fenced.session_id,
                generation: fenced.generation,
                frame_owner_runtime_id: fenced.owner_runtime_id,
                current_owner_runtime_id: self.local_runtime_id,
            });
        }

        self.serve_control_loop(from, fenced, stream).await
    }

    /// Remove one peer admitted by a remote control stream and perform the
    /// same authoritative room-empty teardown as the local owner WebSocket
    /// path. The room's owner entry goes with it, and that release is
    /// generation-fenced, so it cannot cancel a newly acquired lease epoch.
    ///
    /// `explicit` is true only for an `UnregisterPeer` frame, the ingress's
    /// clean-leave signal. Only an explicit last departure ends the Huddle
    /// (archive plus 48103). A stream that ends with peers still registered
    /// means the ingress relay or the mesh link went away while its clients
    /// may rejoin, so the room and lease are released without ending.
    ///
    /// **Only call for committed peers.** For pending (uncommitted) slots use
    /// [`Self::remove_remote_peer_pending`].
    async fn remove_remote_peer(
        &self,
        community: CommunityId,
        session_id: Uuid,
        peer_id: Uuid,
        explicit: bool,
    ) {
        let Some(room) = self.rooms.get(community, session_id) else {
            return;
        };
        let Some((delta, should_end)) = room.remove_peer_and_check_ended(peer_id) else {
            return;
        };
        let participant = delta.left.as_ref().map(|peer| peer.pubkey.clone());
        broadcast_peer_left(&room, delta, session_id);
        let finalized = match (should_end, explicit, room.end_handler.get()) {
            (false, _, _) => false,
            (true, true, Some(handler)) => handler.finish(&room, participant.as_deref()).await,
            (true, _, _) => true,
        };
        if finalized {
            self.rooms.cleanup_ended_room(&room);
        }
    }

    /// Like [`Self::remove_remote_peer`] but for pending (uncommitted) slots.
    /// No delta is broadcast; no revision bump. The room-empty / lease-release
    /// logic still runs so an empty room whose only peer was pending does not
    /// linger.
    /// [Fix B: FI-TRACE-COMMIT-BEFORE-PUBLISH]
    async fn remove_remote_peer_pending(
        &self,
        community: CommunityId,
        session_id: Uuid,
        peer_id: Uuid,
        explicit: bool,
    ) {
        let Some(room) = self.rooms.get(community, session_id) else {
            return;
        };
        let (_, should_end) = room.remove_peer_silent_and_check_ended(peer_id);
        let finalized = match (should_end, explicit, room.end_handler.get()) {
            (false, _, _) => false,
            (true, true, Some(handler)) => handler.finish(&room, None).await,
            (true, _, _) => true,
        };
        if finalized {
            self.rooms.cleanup_ended_room(&room);
        }
    }

    /// Serve register/unregister frames for one non-owner pod's stream.
    ///
    /// The community is learned from the first `RegisterPeer` frame and latched
    /// for the life of the stream — a stream is one non-owner pod's view of one
    /// huddle, so exactly one community applies. Later frames naming a different
    /// community are rejected. The Redis fence runs on `RegisterPeer` *before*
    /// `room.add_peer` (validate-before-admit): a frame asserting the wrong
    /// community keys a lease that does not exist and is rejected before any
    /// state mutation. `UnregisterPeer` only removes entries from this stream's
    /// own `registered` map, so it needs no fence — it cannot mutate another
    /// community's room.
    ///
    /// Peers this stream registers are tracked so a stream close (the non-owner
    /// pod went away) tears them all down — no leaked remote peers holding
    /// index slots in the owner's room.
    ///
    /// No peer is admitted until this pod holds the owner signals for the fenced
    /// generation ([`HuddleOwnerRegistry::wait_for_generation`]). If one fires,
    /// the loop stops and sends the matching proactive Goodbye before teardown,
    /// so the non-owner pod rejoins against the new owner instead of waiting for
    /// the stream to fault. If they never appear, the loop closes with a Goodbye
    /// instead of admitting a peer that could not be told about owner loss.
    async fn serve_control_loop(
        &self,
        from: RuntimeId,
        fenced: FencedHeader,
        mut stream: MeshStream,
    ) -> Result<(), MeshError> {
        let session_id = fenced.session_id;
        // pubkey -> peer_id, for UnregisterPeer and teardown on stream close.
        let mut registered: std::collections::HashMap<String, Uuid> =
            std::collections::HashMap::new();
        // pubkey -> peer_id for peers admitted but not yet commit-confirmed.
        // On CommitConfirmed: move to `registered` + commit_peer + broadcast.
        // On stream close without confirm: remove_remote_peer silently.
        // [Fix B: FI-TRACE-COMMIT-BEFORE-PUBLISH]
        let mut pending_registered: std::collections::HashMap<String, Uuid> =
            std::collections::HashMap::new();
        // Community (raw UUID) latched from the first RegisterPeer; every later
        // frame must agree. `None` until the first register arrives.
        let mut stream_community: Option<Uuid> = None;
        // This pod's owner signals for the fenced generation. `None` until the
        // first registration that passes the fence.
        let mut owner_signals: Option<HuddleOwnerSignals> = None;
        // Commit-phase mode latched from the first registration variant.
        let mut stream_commit_phase: Option<bool> = None;
        let mut roster_rx: Option<tokio::sync::broadcast::Receiver<RoomRosterDelta>> = None;

        // Owner teardown latch: set when an owner signal fires so teardown
        // sends the matching proactive Goodbye. A stream faulting on its own
        // leaves this empty and the close stays silent, as before.
        let mut teardown_reason: Option<GoodbyeReason> = None;

        // Leave this loop only with `break`: a `return` or `?` skips the teardown
        // below, and the peers of this stream would keep the room and its lease.
        let result = loop {
            // Never resolves before the first admission: there is no peer to
            // tell yet.
            let owner_closing = async {
                match &owner_signals {
                    Some(signals) => signals.closing().await,
                    None => std::future::pending().await,
                }
            };
            let roster_event = async {
                match &mut roster_rx {
                    Some(rx) => Some(rx.recv().await),
                    None => std::future::pending().await,
                }
            };
            let frame = tokio::select! {
                reason = owner_closing => {
                    teardown_reason = Some(reason);
                    break Ok(());
                }
                event = roster_event => {
                    let Some(event) = event else {
                        continue;
                    };
                    let msg = match event {
                        Ok(delta) => roster_delta_msg(delta),
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            let Some(community_id) = stream_community else {
                                break Ok(());
                            };
                            let Some(room) = self.rooms.get(
                                CommunityId::from_uuid(community_id),
                                session_id,
                            ) else {
                                break Ok(());
                            };
                            roster_snapshot_msg(&room)
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break Ok(()),
                    };
                    if let Err(e) = send_roster(&mut stream, fenced, &msg).await {
                        break Err(e);
                    }
                    continue;
                }
                frame = stream.recv_frame() => frame,
            };
            let msg = match frame {
                Ok(Some(MeshStreamFrame::Data { fenced: f, payload })) => {
                    // Every control frame must carry the same fenced header the
                    // Hello did: a lease that moves mid-stream (owner or
                    // generation change) rejects subsequent frames.
                    if f != fenced {
                        break Err(MeshError::OwnerMismatch {
                            session_id,
                            generation: f.generation,
                            frame_owner_runtime_id: f.owner_runtime_id,
                            current_owner_runtime_id: self.local_runtime_id,
                        });
                    }
                    match decode_control(&payload) {
                        Ok(m) => m,
                        Err(e) => break Err(e),
                    }
                }
                Ok(Some(MeshStreamFrame::Goodbye { .. })) | Ok(None) => break Ok(()),
                Ok(Some(other)) => {
                    break Err(MeshError::Transport(format!(
                        "huddle-control stream got unexpected frame {other:?}"
                    )));
                }
                Err(e) => break Err(e),
            };

            // The registration variant is the stream's commit-phase fact:
            // normalize it to `RegisterPeer` plus the flag.
            let (msg, commit_phase) = match msg {
                HuddleControlMsg::RegisterPeerCommitPhase {
                    community_id,
                    pubkey,
                    protocol_version,
                } => (
                    HuddleControlMsg::RegisterPeer {
                        community_id,
                        pubkey,
                        protocol_version,
                    },
                    true,
                ),
                other => (other, false),
            };

            match msg {
                HuddleControlMsg::RegisterPeer {
                    community_id,
                    pubkey,
                    protocol_version,
                } => {
                    // Latch the commit-phase mode with the community: one
                    // ingress runs one mode per stream, so the owner's hold-back
                    // decision always matches whether a confirm will be sent.
                    match stream_commit_phase {
                        None => stream_commit_phase = Some(commit_phase),
                        Some(latched) if latched != commit_phase => {
                            break Err(MeshError::Transport(
                                "huddle-control stream changed commit-phase mode".into(),
                            ));
                        }
                        Some(_) => {}
                    }
                    // Latch the community on first receipt; reject any later
                    // frame that names a different one (tenant-boundary guard).
                    match stream_community {
                        None => stream_community = Some(community_id),
                        Some(latched) if latched != community_id => {
                            break Err(MeshError::Transport(format!(
                                "huddle-control stream community changed {latched} -> {community_id}"
                            )));
                        }
                        Some(_) => {}
                    }
                    // Reconstitute the server-trusted `CommunityId` from the wire
                    // UUID — explicit and localized, honoring `CommunityId`'s
                    // no-client-input invariant — then fence.
                    let community = CommunityId::from_uuid(community_id);
                    // Validate-before-admit: the Redis fence keyed by the
                    // asserted community must pass before any room mutation. A
                    // wrong community keys a lease the owner never wrote → a
                    // typed fence rejection, so no peer is admitted and the
                    // client sees the same taxonomy a same-pod join would. A
                    // *non-fence* validate error (Redis unreachable, decode) is
                    // not a clean rejection — it tears the stream down.
                    if self.owners.is_draining() {
                        teardown_reason = Some(GoodbyeReason::Draining);
                        break Ok(());
                    }
                    let reply = match self.directory.validate(community, &fenced).await {
                        Ok(()) => {
                            if owner_signals.is_none() {
                                owner_signals = self
                                    .owners
                                    .wait_for_generation(community, session_id, fenced.generation)
                                    .await;
                            }
                            if owner_signals.is_none() {
                                teardown_reason = Some(self.owners.gone_reason());
                                break Ok(());
                            }
                            // The join that installed the entry also made the
                            // room, so never make one here: if the last peer has
                            // left since the wait or the fence, nobody would own
                            // the new room.
                            if let Some(room) = self.rooms.get(community, session_id) {
                                // Subscribe before admission; PeerRegistered carries
                                // a snapshot after admission, and queued deltas at or
                                // below that revision are ignored by the receiver.
                                let new_roster_rx = room.subscribe_roster();
                                let Some(reply) = self
                                    .register_remote_peer(
                                        room,
                                        fenced,
                                        from,
                                        &pubkey,
                                        protocol_version,
                                        if commit_phase {
                                            &mut pending_registered
                                        } else {
                                            &mut registered
                                        },
                                        commit_phase,
                                    )
                                    .await
                                else {
                                    teardown_reason = Some(self.owners.gone_reason());
                                    break Ok(());
                                };
                                if matches!(reply, HuddleControlMsg::PeerRegistered { .. }) {
                                    roster_rx = Some(new_roster_rx);
                                }
                                reply
                            } else {
                                HuddleControlMsg::RegisterRejected {
                                    pubkey,
                                    reason: RegisterRejection::RoomEnded,
                                }
                            }
                        }
                        Err(e) => match FenceRejection::from_mesh_error(&e) {
                            Some(reason) => HuddleControlMsg::RegisterRejected {
                                pubkey: pubkey.clone(),
                                reason: RegisterRejection::Fenced(reason),
                            },
                            None => break Err(e),
                        },
                    };
                    if let Err(e) = send_control(&mut stream, fenced, &reply).await {
                        break Err(e);
                    }
                }
                HuddleControlMsg::UnregisterPeer { pubkey } => {
                    // Peer may be pending (commit not yet received) or
                    // committed. Remove from whichever map holds it, using
                    // the correct removal path to preserve the invariant:
                    // committed → emits left delta; pending → silent removal.
                    if let Some(peer_id) = registered.remove(&pubkey) {
                        if let Some(community_id) = stream_community {
                            self.remove_remote_peer(
                                CommunityId::from_uuid(community_id),
                                session_id,
                                peer_id,
                                true,
                            )
                            .await;
                        }
                    } else if let Some(peer_id) = pending_registered.remove(&pubkey) {
                        if let Some(community_id) = stream_community {
                            self.remove_remote_peer_pending(
                                CommunityId::from_uuid(community_id),
                                session_id,
                                peer_id,
                                true,
                            )
                            .await;
                        }
                    }
                }
                HuddleControlMsg::CommitConfirmed { pubkey } => {
                    // The ingress DB transaction for `pubkey` committed. Move
                    // the slot from `pending_registered` to `registered`, then
                    // call `commit_peer` to publish the admission (mark
                    // committed, bump revision, fire the joined delta and
                    // broadcast `joined` to all local peers).
                    // [Fix B: FI-TRACE-COMMIT-BEFORE-PUBLISH]
                    if let Some(peer_id) = pending_registered.remove(&pubkey) {
                        registered.insert(pubkey.clone(), peer_id);
                        if let Some(community_id) = stream_community {
                            let community = CommunityId::from_uuid(community_id);
                            if let Some(room) = self.rooms.get(community, session_id) {
                                // commit_peer atomically marks committed, bumps
                                // the revision, and fires the roster_tx delta.
                                publish_committed_join(&room, peer_id, &pubkey);
                            }
                        }
                    }
                    // If peer_id not found: already removed (rollback arrived
                    // before confirm, or never admitted) — no-op.
                }
                HuddleControlMsg::RosterResync => {
                    let Some(room) = stream_community.and_then(|community_id| {
                        self.rooms
                            .get(CommunityId::from_uuid(community_id), session_id)
                    }) else {
                        break Ok(());
                    };
                    let msg = roster_snapshot_msg(&room);
                    if let Err(e) = send_roster(&mut stream, fenced, &msg).await {
                        break Err(e);
                    }
                }
                // Owner→non-owner replies never arrive on the owner's accept
                // side; a peer sending one is a protocol violation.
                HuddleControlMsg::PeerRegistered { .. }
                | HuddleControlMsg::RosterSnapshot { .. }
                | HuddleControlMsg::RosterDelta { .. }
                | HuddleControlMsg::RegisterRejected { .. } => {
                    break Err(MeshError::Transport(
                        "huddle-control owner received an owner→non-owner reply".into(),
                    ));
                }
                HuddleControlMsg::RegisterPeerCommitPhase { .. } => {
                    unreachable!("normalized to RegisterPeer above")
                }
            }
        };

        // Owner-initiated teardown: tell the non-owner pod why this owner is
        // closing so it can rejoin against Redis. Best-effort — teardown
        // proceeds even if the stream is already gone. Normal stream/client
        // closes stay silent.
        if let Some(reason) = teardown_reason {
            let _ = stream
                .send_frame(MeshStreamFrame::Goodbye { fenced, reason })
                .await;
        }

        // Teardown: drop every peer this stream registered, regardless of how
        // the loop ended. Dropping the peer drops its `audio_tx`, which ends the
        // matching `spawn_remote_peer_sink` task. These peers never sent
        // `UnregisterPeer`, so their departure is not explicit: the room and
        // lease are released, but the Huddle is not ended and they can rejoin.
        if let Some(community_id) = stream_community {
            let community = CommunityId::from_uuid(community_id);
            for (_pubkey, peer_id) in registered {
                self.remove_remote_peer(community, session_id, peer_id, false)
                    .await;
            }
            // Pending peers (commit never arrived): remove silently.
            // They were never visible — no `joined` was published.
            // Using remove_remote_peer_pending so no delta/revision bump fires.
            // [Fix B: FI-TRACE-COMMIT-BEFORE-PUBLISH]
            for (_pubkey, peer_id) in pending_registered {
                self.remove_remote_peer_pending(community, session_id, peer_id, false)
                    .await;
            }
        }
        result
    }

    /// Admit one remote client into the owner's room, and wire its media
    /// fan-out back to the registering pod as datagrams. Returns the reply to
    /// send; `tracked` receives the slot (`pending_registered` in commit-phase
    /// mode, `registered` otherwise).
    ///
    /// The peer is always admitted with `committed = false`.
    /// - `commit_phase`: the joined delta and `broadcast_control` are deferred
    ///   until `CommitConfirmed` arrives from the ingress (after its DB
    ///   transaction commits). If the stream closes before confirmation, the
    ///   pending slot is removed silently on teardown.
    ///   [Fix B: FI-TRACE-COMMIT-BEFORE-PUBLISH]
    /// - legacy (a pre-commit-phase ingress, which never confirms): published
    ///   once, immediately — the pre-commit-phase early-publication behavior —
    ///   so the reply snapshot already includes the peer.
    ///
    /// `None` means this pod no longer owns the fenced generation: no slot is
    /// kept and nothing was published.
    #[allow(clippy::too_many_arguments)]
    async fn register_remote_peer(
        &self,
        room: Arc<Room>,
        fenced: FencedHeader,
        from: RuntimeId,
        pubkey: &str,
        protocol_version: u8,
        tracked: &mut std::collections::HashMap<String, Uuid>,
        commit_phase: bool,
    ) -> Option<HuddleControlMsg> {
        let (community, session_id) = (room.community_id, fenced.session_id);
        let owns_generation = || {
            self.owners
                .owns_generation(community, session_id, fenced.generation)
        };
        // A room is removed together with its owner entry, so without the entry
        // this may be the room that replaced the fenced one. Do not reserve in
        // it: giving up the only slot of an empty room would end it.
        if !owns_generation() {
            return None;
        }
        #[cfg(test)]
        crate::nip_fi_test_hooks::before_remote_reservation(community).await;
        let reply = match room.add_peer_pending(pubkey.to_string(), protocol_version) {
            Ok((peer_id, peer_index, epoch, audio_rx, _peer_ctrl_rx, _snapshot_revision)) => {
                // Check again: from here the slot keeps the room from emptying, so
                // the entry can no longer be released between the check and the use.
                if !owns_generation() {
                    self.remove_remote_peer_pending(community, session_id, peer_id, false)
                        .await;
                    return None;
                }
                room.admit_fence(fenced);
                tracked.insert(pubkey.to_string(), peer_id);
                if !commit_phase {
                    publish_committed_join(&room, peer_id, pubkey);
                }
                // Wire the owner's Room fan-out back to the registering pod.
                // The sink drains `audio_rx` and ships each frame as a datagram.
                let sender = HuddleMediaSender::new(
                    Arc::clone(&self.transport),
                    from,
                    room.community_id,
                    fenced,
                );
                spawn_remote_peer_sink(sender, audio_rx);
                // Return PeerRegistered carrying the allocated index and the
                // current committed roster (excludes a commit-phase peer until
                // its CommitConfirmed; includes a legacy peer, already
                // published above). The ingress uses the index for media.
                HuddleControlMsg::PeerRegistered {
                    pubkey: pubkey.to_string(),
                    peer_index,
                    epoch,
                    roster: roster_snapshot(&room),
                }
            }
            Err(reason) => HuddleControlMsg::RegisterRejected {
                pubkey: pubkey.to_string(),
                reason: admission_to_rejection(reason),
            },
        };
        Some(reply)
    }
}

/// Send one control message to the pod at the other end of `stream`.
async fn send_control(
    stream: &mut MeshStream,
    fenced: FencedHeader,
    msg: &HuddleControlMsg,
) -> Result<(), MeshError> {
    let payload = encode_control(msg)?;
    stream
        .send_frame(MeshStreamFrame::Data { fenced, payload })
        .await
}

/// Send a roster message to a registering pod. A pod whose client has left stops
/// reading at once, while the client's `UnregisterPeer` may still wait here. So
/// a failed write is not an error: the next read finds that leave, or fails too.
async fn send_roster(
    stream: &mut MeshStream,
    fenced: FencedHeader,
    msg: &HuddleControlMsg,
) -> Result<(), MeshError> {
    match send_control(stream, fenced, msg).await {
        Err(MeshError::Transport(reason)) => {
            debug!(session_id = %fenced.session_id, reason, "huddle roster message not sent");
            Ok(())
        }
        sent => sent,
    }
}

/// Commit a pending remote peer and announce it once: `commit_peer` bumps the
/// revision and fires the roster delta, then the owner's local clients get the
/// `joined` control. Callers invoke this once per slot: at registration
/// (legacy) or when the slot leaves `pending_registered` (commit-phase), so a
/// duplicate `CommitConfirmed` finds no pending slot and publishes nothing.
fn publish_committed_join(room: &Room, peer_id: Uuid, pubkey: &str) {
    let Some(roster_revision) = room.commit_peer(peer_id) else {
        return;
    };
    // Read peer fields after commit_peer — the peer is now committed so
    // `peers.get` will not race with `roster_snapshot` producing an empty view.
    let Some(peer_entry) = room.peers.get(&peer_id) else {
        return;
    };
    let peer_index = peer_entry.peer_index;
    let epoch = peer_entry.epoch;
    drop(peer_entry);
    let joined = serde_json::json!({
        "type": "joined",
        "revision": roster_revision,
        "pubkey": pubkey,
        "peer_index": peer_index,
        "epoch": epoch,
        "peers": room.roster_snapshot().peers.iter().map(|p| {
            serde_json::json!({"pubkey": p.pubkey, "peer_index": p.peer_index, "epoch": p.epoch})
        }).collect::<Vec<_>>(),
    })
    .to_string();
    room.broadcast_control(joined);
}

fn broadcast_peer_left(room: &Room, delta: RoomRosterDelta, session_id: Uuid) {
    let Some(left) = peer_left_control(delta, session_id) else {
        return;
    };
    room.broadcast_control(left);
}

fn peer_left_control(delta: RoomRosterDelta, session_id: Uuid) -> Option<String> {
    let Some(left) = delta.left else {
        warn!(
            %session_id,
            revision = delta.revision,
            "mesh audio peer removal delta did not include the removed peer"
        );
        return None;
    };
    Some(
        serde_json::json!({
            "type": "left",
            "revision": delta.revision,
            "pubkey": left.pubkey,
            "peer_index": left.peer_index,
            "epoch": left.epoch,
        })
        .to_string(),
    )
}

fn roster_snapshot(room: &Room) -> RosterSnapshot {
    let snapshot = room.roster_snapshot();
    RosterSnapshot {
        revision: snapshot.revision,
        peers: snapshot.peers.into_iter().map(Into::into).collect(),
    }
}

fn roster_snapshot_msg(room: &Room) -> HuddleControlMsg {
    let snapshot = roster_snapshot(room);
    HuddleControlMsg::RosterSnapshot {
        revision: snapshot.revision,
        peers: snapshot.peers,
    }
}

fn roster_delta_msg(delta: RoomRosterDelta) -> HuddleControlMsg {
    HuddleControlMsg::RosterDelta {
        revision: delta.revision,
        joined: delta.joined.map(Into::into),
        left: delta.left.map(Into::into),
    }
}

/// Map a room admission failure to the wire rejection taxonomy. Kept 1:1 with
/// the single-pod WS error codes so a cross-pod join surfaces the same
/// client-facing error a same-pod join would.
fn admission_to_rejection(err: AdmissionError) -> RegisterRejection {
    match err {
        AdmissionError::Full => RegisterRejection::RoomFull,
        AdmissionError::Ended => RegisterRejection::RoomEnded,
        AdmissionError::VersionMismatch { pinned, requested } => {
            RegisterRejection::VersionMismatch { pinned, requested }
        }
    }
}

/// The `Goodbye` reason a non-owner sends when its client leaves the huddle
/// cleanly. Re-exported so the handler's dial path uses one spelling.
pub const HUDDLE_SESSION_ENDED: GoodbyeReason = GoodbyeReason::SessionEnded;

// ── Non-owner-side HuddleControl dial path ───────────────────────────────────
//
// A client connected here whose huddle is owned by another pod. We keep the
// client as an ordinary local WS peer (heartbeats, `joined`/`left`, delivery of
// the owner's fan-out) but there is NO local fan-out: the owner is the sole
// fan-out authority. Each client Opus frame is shipped to the owner as a
// datagram tagged with the OWNER-assigned peer index; the owner fans out to
// everyone (including this pod's co-located clients, which hear each other via
// the owner round-trip — `deliver_prefixed` skips a client's own index so it
// never hears itself).

/// A registered cross-pod huddle session on the non-owner side.
///
/// Holds everything needed to forward the local client's media to the owner and
/// to unregister cleanly on disconnect. Media delivery *back* to the client goes
/// through the ordinary local room via `MeshAudioRouter::on_media_datagram`, so
/// this handle owns only the outbound (client→owner) half plus teardown.
pub struct RemoteHuddleSession {
    /// The owner-allocated peer index this client occupies in the owner's room.
    /// Stamped on every media datagram so the owner attributes frames correctly.
    peer_index: u8,
    /// The owner-assigned occupancy epoch for `peer_index`. Stamped alongside
    /// `peer_index` on protocol v3 media datagrams so owner-side fan-out
    /// produces the same `[peer_index][epoch]` prefix as a same-pod speaker.
    epoch: u8,
    /// The protocol version negotiated for this client. Cross-pod framing must
    /// preserve the released v1/v2 one-byte prefix and add `epoch` only for v3.
    protocol_version: u8,
    /// Latest complete authoritative owner roster.
    roster: RosterSnapshot,
    /// Sends the client's frames to the pod that owns the huddle.
    media: HuddleMediaSender,
    /// Pubkey of the local client, for the closing `UnregisterPeer`.
    pubkey: String,
    /// Whether this session registered with `RegisterPeerCommitPhase` and so
    /// owes the owner a `CommitConfirmed`. The owner holds publication back
    /// exactly for such registrations, so this is the one fact both sides act on.
    commit_phase: bool,
}

/// Why a non-owner pod is tearing down a client's cross-pod huddle session.
///
/// Read off the owner's `HuddleControl` stream: the owner speaks its intent as
/// a [`MeshStreamFrame::Goodbye`] reason, or the stream simply ends. The
/// non-owner maps that cause to a client-facing outcome — every cause tears the
/// local client down and closes its WS so it can rejoin (against a fresh owner
/// or a fresh generation); the distinction is observability, not divergent
/// behaviour. There is no `Lost` wire variant: owner loss surfaces as
/// [`GoodbyeReason::StaleGeneration`] (the owner fenced itself out) or, if it
/// died mid-flight, as a bare stream close.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HuddleTeardownCause {
    /// Owner sent `Goodbye(StaleGeneration)` — it observed a newer generation
    /// and fenced itself out. From the client's view: the owner was lost; a
    /// rejoin will resolve the new owner via Redis.
    OwnerLost,
    /// Owner sent `Goodbye(Draining)` — it is shutting down (SIGTERM). A rejoin
    /// re-establishes against whichever pod takes the lease next.
    OwnerDraining,
    /// Owner sent `Goodbye(SessionEnded)` — the session ended normally
    /// (e.g. the room emptied on the owner). An ordinary disconnect.
    SessionEnded,
    /// The stream closed or reset with no `Goodbye` — the owner pod died or the
    /// link broke mid-flight. Treated like owner loss: rejoin to recover.
    StreamClosed,
}

impl HuddleTeardownCause {
    fn from_goodbye(reason: GoodbyeReason) -> Self {
        match reason {
            GoodbyeReason::StaleGeneration => Self::OwnerLost,
            GoodbyeReason::Draining => Self::OwnerDraining,
            GoodbyeReason::SessionEnded => Self::SessionEnded,
        }
    }
}

/// Forward authoritative roster control to one ingress client until teardown.
/// Revision gaps trigger a snapshot resync request before any newer delta is applied.
pub(crate) async fn read_owner_control(
    stream: &mut MeshStream,
    fenced: FencedHeader,
    mut revision: u64,
    ctrl_tx: &tokio::sync::mpsc::Sender<axum::extract::ws::Message>,
    live_grant: Option<&crate::nip_fi_virtual_trust::AudioLiveGrant>,
) -> HuddleTeardownCause {
    loop {
        match stream.recv_frame().await {
            Ok(Some(MeshStreamFrame::Goodbye { reason, .. })) => {
                return HuddleTeardownCause::from_goodbye(reason);
            }
            Ok(Some(MeshStreamFrame::Data { payload, .. })) => match decode_control(&payload) {
                Ok(HuddleControlMsg::RosterSnapshot {
                    revision: next,
                    peers,
                }) => {
                    match crate::nip_fi_virtual_trust::audio_frame_admitted(live_grant).await {
                        crate::nip_fi_virtual_trust::AudioFrameVerdict::Admitted => {}
                        crate::nip_fi_virtual_trust::AudioFrameVerdict::Revoked => {
                            return HuddleTeardownCause::SessionEnded;
                        }
                        crate::nip_fi_virtual_trust::AudioFrameVerdict::Unavailable => {
                            return HuddleTeardownCause::StreamClosed;
                        }
                    }
                    revision = next;
                    let json = serde_json::json!({
                        "type": "roster", "revision": revision,
                        "peers": peers.into_iter().map(|p| serde_json::json!({
                            "pubkey": p.pubkey, "peer_index": p.peer_index, "epoch": p.epoch,
                        })).collect::<Vec<_>>()
                    })
                    .to_string();
                    if ctrl_tx
                        .send(axum::extract::ws::Message::Text(json.into()))
                        .await
                        .is_err()
                    {
                        return HuddleTeardownCause::SessionEnded;
                    }
                }
                Ok(HuddleControlMsg::RosterDelta {
                    revision: next,
                    joined,
                    left,
                }) if next == revision.wrapping_add(1) => {
                    match crate::nip_fi_virtual_trust::audio_frame_admitted(live_grant).await {
                        crate::nip_fi_virtual_trust::AudioFrameVerdict::Admitted => {}
                        crate::nip_fi_virtual_trust::AudioFrameVerdict::Revoked => {
                            return HuddleTeardownCause::SessionEnded;
                        }
                        crate::nip_fi_virtual_trust::AudioFrameVerdict::Unavailable => {
                            return HuddleTeardownCause::StreamClosed;
                        }
                    }
                    revision = next;
                    let json = if let Some(peer) = joined {
                        serde_json::json!({
                            "type": "joined", "revision": revision,
                            "pubkey": peer.pubkey, "peer_index": peer.peer_index, "epoch": peer.epoch,
                            "peers": [{"pubkey": peer.pubkey, "peer_index": peer.peer_index, "epoch": peer.epoch}],
                        })
                    } else if let Some(peer) = left {
                        serde_json::json!({
                            "type": "left", "revision": revision,
                            "pubkey": peer.pubkey, "peer_index": peer.peer_index, "epoch": peer.epoch,
                        })
                    } else {
                        continue;
                    };
                    if ctrl_tx
                        .send(axum::extract::ws::Message::Text(json.to_string().into()))
                        .await
                        .is_err()
                    {
                        return HuddleTeardownCause::SessionEnded;
                    }
                }
                Ok(HuddleControlMsg::RosterDelta { revision: next, .. }) if next <= revision => {}
                Ok(HuddleControlMsg::RosterDelta { .. }) => {
                    let payload = match encode_control(&HuddleControlMsg::RosterResync) {
                        Ok(payload) => payload,
                        Err(_) => return HuddleTeardownCause::StreamClosed,
                    };
                    if stream
                        .send_frame(MeshStreamFrame::Data { fenced, payload })
                        .await
                        .is_err()
                    {
                        return HuddleTeardownCause::StreamClosed;
                    }
                }
                Ok(_) => {}
                Err(e) => debug!(owner_stream_error = %e, "invalid huddle owner control"),
            },
            Ok(Some(_)) => continue,
            Ok(None) => return HuddleTeardownCause::StreamClosed,
            Err(e) => {
                debug!(owner_stream_error = %e, "huddle owner stream ended abnormally");
                return HuddleTeardownCause::StreamClosed;
            }
        }
    }
}

/// Read the owner's `HuddleControl` stream until it signals teardown.
///
/// The non-owner side's stream carries only owner→client control today
/// (`PeerRegistered`/`RegisterRejected` are consumed during the dial). Any
/// further `Data`/`Gossip` frame is non-terminal and skipped — this is the
/// forward-compatible seam for owner→client roster deltas, which must not be
/// mistaken for teardown. The loop returns exactly once, on the first terminal
/// signal: a [`MeshStreamFrame::Goodbye`], or a clean close / transport error
/// (both [`HuddleTeardownCause::StreamClosed`]).
pub async fn read_teardown_cause(stream: &mut MeshStream) -> HuddleTeardownCause {
    loop {
        match stream.recv_frame().await {
            Ok(Some(MeshStreamFrame::Goodbye { reason, .. })) => {
                return HuddleTeardownCause::from_goodbye(reason);
            }
            // Non-terminal owner→client traffic (future roster deltas): ignore
            // and keep reading. A stray Hello here would be a protocol error,
            // but the transport already validated the opening Hello, so treat
            // any non-Goodbye frame as non-terminal rather than tearing down.
            Ok(Some(_)) => continue,
            // Clean close (None) or transport error: the owner is gone.
            Ok(None) => return HuddleTeardownCause::StreamClosed,
            Err(e) => {
                debug!(owner_stream_error = %e, "huddle owner stream ended abnormally");
                return HuddleTeardownCause::StreamClosed;
            }
        }
    }
}

/// Why a cross-pod join could not complete on the non-owner side.
#[derive(Debug)]
pub enum DialError {
    /// The owner refused the registration; surfaced to the client as the same
    /// WS error a same-pod join would produce, never a silent media drop.
    Rejected(RegisterRejection),
    /// Transport / protocol failure opening or serving the control stream.
    Mesh(MeshError),
}

impl From<MeshError> for DialError {
    fn from(e: MeshError) -> Self {
        DialError::Mesh(e)
    }
}

/// Open a `HuddleControl` stream to the owner and register the local client.
///
/// On success the owner has admitted the client as a remote peer and returned
/// its owner-assigned index; the returned [`RemoteHuddleSession`] forwards media
/// and unregisters on drop. On [`DialError::Rejected`] the caller surfaces the
/// owner's admission failure to the client unchanged.
#[allow(clippy::too_many_arguments)]
pub async fn dial_remote_owner(
    transport: Arc<dyn RelayPeerTransport>,
    local_runtime_id: RuntimeId,
    owner: RuntimeId,
    fenced: FencedHeader,
    community_id: CommunityId,
    pubkey: String,
    protocol_version: u8,
    membership: &dyn buzz_relay_mesh::RelayMeshMembership,
) -> Result<(RemoteHuddleSession, MeshStream), DialError> {
    let hello = StreamHello {
        sender: local_runtime_id,
        role: StreamRole::Session {
            fenced,
            profile: Profile::HuddleControl,
        },
    };
    // `open_session_stream` sends the Hello before returning.
    let mut stream = transport.open_session_stream(owner, hello).await?;

    // Decide the mode only now: a transport peer entry is always preceded by
    // its membership record, so a successful open implies the owner's record
    // is present. Checked before the open, a record installed during
    // acquisition would be missed and a capable owner would publish early.
    // One read, latched for both the registration variant and the session.
    // Owners without `HUDDLE_COMMIT_PHASE_CAPABILITY` get the pre-commit-phase
    // `RegisterPeer` they can decode, and publish early as before.
    let commit_phase = owner_supports_commit_phase(membership, owner);
    let register = if commit_phase {
        HuddleControlMsg::RegisterPeerCommitPhase {
            community_id: *community_id.as_uuid(),
            pubkey: pubkey.clone(),
            protocol_version,
        }
    } else {
        HuddleControlMsg::RegisterPeer {
            community_id: *community_id.as_uuid(),
            pubkey: pubkey.clone(),
            protocol_version,
        }
    };
    stream
        .send_frame(MeshStreamFrame::Data {
            fenced,
            payload: encode_control(&register)?,
        })
        .await?;

    match stream.recv_frame().await? {
        Some(MeshStreamFrame::Data { payload, .. }) => match decode_control(&payload)? {
            HuddleControlMsg::PeerRegistered {
                peer_index,
                epoch,
                roster,
                ..
            } => Ok((
                RemoteHuddleSession {
                    peer_index,
                    epoch,
                    protocol_version,
                    roster,
                    media: HuddleMediaSender::new(transport, owner, community_id, fenced),
                    pubkey,
                    commit_phase,
                },
                stream,
            )),
            HuddleControlMsg::RegisterRejected { reason, .. } => Err(DialError::Rejected(reason)),
            other => Err(DialError::Mesh(MeshError::Transport(format!(
                "expected PeerRegistered/RegisterRejected, got {other:?}"
            )))),
        },
        Some(MeshStreamFrame::Goodbye { .. }) | None => Err(DialError::Mesh(MeshError::Transport(
            "owner closed HuddleControl stream before replying".into(),
        ))),
        Some(other) => Err(DialError::Mesh(MeshError::Transport(format!(
            "unexpected HuddleControl frame from owner: {other:?}"
        )))),
    }
}

/// The `StreamHello.sender` for a dialed session: the fenced header carries the
/// owner's identity, but the *sender* is this pod. The owner validates
/// `hello.sender == authenticated peer`, so it must be our own runtime id — the
/// handler threads `local_runtime_id` in explicitly.
impl RemoteHuddleSession {
    /// Whether the owner expects a `CommitConfirmed` for this registration.
    pub fn commit_phase(&self) -> bool {
        self.commit_phase
    }

    /// The owner-assigned index this client occupies in the owner's room.
    pub fn peer_index(&self) -> u8 {
        self.peer_index
    }

    /// The owner-assigned occupancy epoch for this client's index. Reported to
    /// the client alongside `peer_index` so its self-entry matches the owner's
    /// authoritative roster (the local ingress mirror's own epoch is inert —
    /// the mirror never fans out via `broadcast_frame`).
    pub fn epoch(&self) -> u8 {
        self.epoch
    }

    /// Complete authoritative roster returned atomically with registration.
    pub fn roster(&self) -> &RosterSnapshot {
        &self.roster
    }

    /// The session fence — used by the reader task to author the closing
    /// `UnregisterPeer` / `Goodbye` on the owner's control stream.
    pub fn fenced(&self) -> FencedHeader {
        self.media.fenced()
    }

    /// The local client's pubkey — used by the reader task's `UnregisterPeer`.
    pub fn pubkey(&self) -> &str {
        &self.pubkey
    }

    /// Forward one client Opus frame to the owner as a media datagram, tagged
    /// with the owner-assigned index. Drop-on-error: realtime audio never blocks
    /// on a slow or gone link (the same discipline as local fan-out).
    pub fn forward_media(&mut self, client_frame: &[u8]) {
        self.media.send(media_payload(
            self.peer_index,
            self.epoch,
            self.protocol_version,
            client_frame,
        ));
    }

    /// Construct a minimal `RemoteHuddleSession` for handler-level tests.
    /// Fields not relevant to the test path (transport, seq, protocol_version)
    /// are zeroed. Only `fenced` and `pubkey` are used by `send_clean_close`,
    /// which is the only method CW7 exercises on this type.
    #[cfg(test)]
    pub fn for_test(fenced: FencedHeader, pubkey: String) -> Self {
        use std::sync::Arc;
        struct NullTransport;
        impl buzz_relay_mesh::RelayPeerTransport for NullTransport {
            fn send_datagram(
                &self,
                _to: buzz_relay_mesh::RuntimeId,
                _dgram: buzz_relay_mesh::MeshDatagram,
            ) -> Result<(), buzz_relay_mesh::MeshError> {
                Ok(())
            }
            fn open_session_stream(
                &self,
                _to: buzz_relay_mesh::RuntimeId,
                _hello: buzz_relay_mesh::wire::StreamHello,
            ) -> buzz_relay_mesh::BoxFuture<
                '_,
                Result<buzz_relay_mesh::MeshStream, buzz_relay_mesh::MeshError>,
            > {
                Box::pin(async {
                    Err(buzz_relay_mesh::MeshError::PeerNotConnected(
                        buzz_relay_mesh::RuntimeId([0u8; 32]),
                    ))
                })
            }
            fn set_inbound(&self, _handler: Box<dyn buzz_relay_mesh::InboundHandler>) {}
        }
        Self {
            peer_index: 0,
            epoch: 0,
            protocol_version: 1,
            roster: RosterSnapshot {
                peers: vec![],
                revision: 0,
            },
            media: HuddleMediaSender::new(
                Arc::new(NullTransport),
                fenced.owner_runtime_id,
                CommunityId::from_uuid(Uuid::nil()),
                fenced,
            ),
            pubkey,
            commit_phase: true,
        }
    }
}

/// Unregister the client from the owner and close the control stream cleanly.
///
/// Called on a *local-client-initiated* disconnect (the reader task's cancel
/// branch), so the owner drops the remote peer and stops fanning media back.
/// Best-effort: teardown never blocks connection cleanup, and a `Goodbye`
/// already received from the owner makes this a no-op the owner ignores.
pub async fn send_clean_close(stream: &mut MeshStream, fenced: FencedHeader, pubkey: &str) {
    if let Ok(payload) = encode_control(&HuddleControlMsg::UnregisterPeer {
        pubkey: pubkey.to_string(),
    }) {
        let _ = stream
            .send_frame(MeshStreamFrame::Data { fenced, payload })
            .await;
    }
    let _ = stream
        .send_frame(MeshStreamFrame::Goodbye {
            fenced,
            reason: HUDDLE_SESSION_ENDED,
        })
        .await;
    let _ = stream.finish();
}

/// Build the media payload a non-owner ships to the owner for one client
/// frame. Protocol v1/v2 retain their released `[owner_peer_index][client
/// frame]` framing; v3 adds the owner-assigned epoch:
/// `[owner_peer_index][epoch][client frame]`. Both are byte-identical to
/// [`super::room::Room::broadcast_frame`]. The owner-side
/// [`super::mesh::MeshAudioRouter::on_media_datagram`] splits off `peer_index`
/// and re-prefixes the opaque remainder. Pure so framing is unit-testable
/// without a live transport or stream.
fn media_payload(peer_index: u8, epoch: u8, protocol_version: u8, client_frame: &[u8]) -> Vec<u8> {
    let prefix_len = if protocol_version >= 3 { 2 } else { 1 };
    let mut payload = Vec::with_capacity(prefix_len + client_frame.len());
    payload.push(peer_index);
    if protocol_version >= 3 {
        payload.push(epoch);
    }
    payload.extend_from_slice(client_frame);
    payload
}

/// Verbatim copy of the pre-commit-phase (`3b2e50b15`) huddle-control wire
/// types, frozen so compatibility tests can play an old pod against this build.
/// Never edit to match the live types: a diff between the two is the point.
#[cfg(test)]
pub(crate) mod base_wire {
    use serde::{Deserialize, Serialize};
    use uuid::Uuid;

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub enum HuddleControlMsg {
        RegisterPeer {
            community_id: Uuid,
            pubkey: String,
            protocol_version: u8,
        },
        PeerRegistered {
            pubkey: String,
            peer_index: u8,
            epoch: u8,
            roster: RosterSnapshot,
        },
        RosterSnapshot {
            revision: u64,
            peers: Vec<RosterEntry>,
        },
        RosterDelta {
            revision: u64,
            joined: Option<RosterEntry>,
            left: Option<RosterEntry>,
        },
        RosterResync,
        RegisterRejected {
            pubkey: String,
            reason: RegisterRejection,
        },
        UnregisterPeer {
            pubkey: String,
        },
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub struct RosterEntry {
        pub pubkey: String,
        pub peer_index: u8,
        pub epoch: u8,
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub struct RosterSnapshot {
        pub revision: u64,
        pub peers: Vec<RosterEntry>,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub enum RegisterRejection {
        RoomFull,
        RoomEnded,
        VersionMismatch { pinned: u8, requested: u8 },
        Fenced(FenceRejection),
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub enum FenceRejection {
        StaleGeneration,
        NoActiveLease,
        OwnerMismatch,
        FutureGeneration,
    }

    pub fn encode(msg: &HuddleControlMsg) -> Vec<u8> {
        postcard::to_allocvec(msg).expect("base_wire encode")
    }

    pub fn decode(bytes: &[u8]) -> Result<HuddleControlMsg, postcard::Error> {
        postcard::from_bytes(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use buzz_relay_mesh::MeshDatagram;
    use std::sync::Mutex;

    fn rt(b: u8) -> RuntimeId {
        RuntimeId([b; 32])
    }

    fn community() -> CommunityId {
        CommunityId::from_uuid(Uuid::from_u128(0xC0FFEE))
    }

    /// Pins the expiry-to-quiescence bound the audio lease permit can impose:
    /// one attempt is 12.5 s (Redis 1.5 s ×3 + lease SQL 2 s ×4), plus the
    /// 2 s retry budget. Raising any per-await bound must revisit this number.
    #[test]
    fn owner_ready_worst_case_is_bounded() {
        assert_eq!(worst_case::FENCED_MUTATION, Duration::from_millis(9_500));
        assert_eq!(worst_case::RESOLVE_ATTEMPT, Duration::from_millis(12_500));
        assert_eq!(worst_case::PERMIT_HOLD, Duration::from_millis(14_500));
        assert_eq!(worst_case::EXIT, Duration::from_millis(25_000));
    }

    #[test]
    fn missing_peer_in_removal_delta_is_non_fatal() {
        assert_eq!(
            peer_left_control(
                RoomRosterDelta {
                    revision: 7,
                    joined: None,
                    left: None,
                },
                Uuid::from_u128(42),
            ),
            None,
        );
    }

    /// Scripted directory: `owner_of` returns a queued lookup, `acquire`
    /// returns a queued outcome, `validate` returns a queued result. Records
    /// call counts so ordering can be asserted.
    #[derive(Default)]
    struct FakeDir {
        owner: Mutex<Option<Ownership>>,
        acquire: Mutex<Option<AcquireOutcome>>,
        /// The only fence `validate` passes, with the community it belongs to.
        live_fence: Option<(CommunityId, FencedHeader)>,
        /// Runs once inside the next passing `validate`, after the lease read.
        after_validate: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        acquire_calls: Mutex<u32>,
        validate_calls: Mutex<u32>,
        // Renewer scripting: each `renew` pops the next outcome; an empty queue
        // yields `Renewed` (lease holds). `release` returns the scripted value.
        renew_outcomes: Mutex<std::collections::VecDeque<HuddleRenewOutcome>>,
        release_outcome: Mutex<Option<HuddleReleaseOutcome>>,
        renew_calls: Mutex<u32>,
        release_calls: Mutex<u32>,
    }

    impl FakeDir {
        fn owned_by(o: Ownership) -> Self {
            let d = Self::default();
            *d.owner.lock().unwrap() = Some(o);
            d
        }
        fn unowned_then_acquire(a: AcquireOutcome) -> Self {
            let d = Self::default();
            *d.acquire.lock().unwrap() = Some(a);
            d
        }
        /// Pass exactly this fence, and only for [`community`].
        fn with_live_fence(mut self, fenced: FencedHeader) -> Self {
            self.live_fence = Some((community(), fenced));
            self
        }
        /// Renewer-lane double: `renew` yields the scripted outcomes in order
        /// (then holds), `release` yields `release`.
        fn with_renew_script(
            renews: impl IntoIterator<Item = HuddleRenewOutcome>,
            release: HuddleReleaseOutcome,
        ) -> Self {
            let d = Self::default();
            *d.renew_outcomes.lock().unwrap() = renews.into_iter().collect();
            *d.release_outcome.lock().unwrap() = Some(release);
            d
        }
    }

    #[async_trait::async_trait]
    impl HuddleDirectory for FakeDir {
        async fn owner_of(
            &self,
            _c: CommunityId,
            _s: Uuid,
        ) -> Result<Option<Ownership>, MeshError> {
            Ok(*self.owner.lock().unwrap())
        }
        async fn acquire(
            &self,
            _c: CommunityId,
            _s: Uuid,
            _owner: RuntimeId,
        ) -> Result<AcquireOutcome, MeshError> {
            *self.acquire_calls.lock().unwrap() += 1;
            Ok(self
                .acquire
                .lock()
                .unwrap()
                .clone()
                .expect("acquire not scripted"))
        }
        async fn validate(&self, c: CommunityId, f: &FencedHeader) -> Result<(), MeshError> {
            *self.validate_calls.lock().unwrap() += 1;
            if self.live_fence == Some((c, *f)) {
                let after_validate = self.after_validate.lock().unwrap().take();
                if let Some(run) = after_validate {
                    run();
                }
                return Ok(());
            }
            Err(MeshError::NoActiveLease {
                session_id: f.session_id,
                frame_generation: f.generation,
                known_generation: 0,
                frame_owner_runtime_id: f.owner_runtime_id,
            })
        }
        async fn renew(&self, _lease: &HuddleLease) -> Result<HuddleRenewOutcome, MeshError> {
            *self.renew_calls.lock().unwrap() += 1;
            Ok(self
                .renew_outcomes
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(HuddleRenewOutcome::Renewed(test_lease())))
        }
        async fn release(&self, _lease: &HuddleLease) -> Result<HuddleReleaseOutcome, MeshError> {
            *self.release_calls.lock().unwrap() += 1;
            Ok(self
                .release_outcome
                .lock()
                .unwrap()
                .clone()
                .unwrap_or(HuddleReleaseOutcome::Released))
        }
    }

    /// A `HuddleLease` for renewer tests: the inner `SessionLease` is opaque to
    /// the huddle lane, so any well-formed fenced tuple works.
    fn test_lease() -> HuddleLease {
        lease_for(Uuid::from_u128(0xFEED), 7)
    }

    /// A `HuddleLease` for a specific session and generation — the registry
    /// tests key on `session_id` and fence `release` on `generation`, so they
    /// need to vary both.
    fn lease_for(session_id: Uuid, generation: u64) -> HuddleLease {
        HuddleLease(SessionLease {
            community_id: community(),
            session_id,
            owner_runtime_id: rt(1),
            generation,
            profile: HUDDLE_CONTROL_PROFILE,
        })
    }

    #[tokio::test]
    async fn unowned_huddle_is_acquired_as_local_owner() {
        let dir =
            FakeDir::unowned_then_acquire(AcquireOutcome::Acquired(HuddleLease(SessionLease {
                community_id: community(),
                session_id: Uuid::from_u128(0xFEED),
                owner_runtime_id: rt(1),
                generation: 7,
                profile: HUDDLE_CONTROL_PROFILE,
            })));
        let out = resolve_join(&dir, community(), Uuid::new_v4(), rt(1))
            .await
            .unwrap();
        assert_eq!(out.outcome, JoinOutcome::LocalOwner { generation: 7 });
        // Freshly acquired → the real lease is surfaced for the renewer.
        assert_eq!(out.acquired.as_ref().map(HuddleLease::generation), Some(7));
        assert_eq!(*dir.acquire_calls.lock().unwrap(), 1);
        // No fence validation on the local-owner path — we ARE the lease.
        assert_eq!(*dir.validate_calls.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn huddle_owned_by_us_is_local_owner_without_acquire() {
        let dir = FakeDir::owned_by(Ownership {
            owner_runtime_id: rt(1),
            generation: 3,
        });
        let out = resolve_join(&dir, community(), Uuid::new_v4(), rt(1))
            .await
            .unwrap();
        assert_eq!(out.outcome, JoinOutcome::LocalOwner { generation: 3 });
        // Steady-state owner reuses the registry renewer — no fresh lease.
        assert!(out.acquired.is_none());
        // Live lease found → no acquire attempt.
        assert_eq!(*dir.acquire_calls.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn huddle_owned_by_peer_is_remote_owner_and_fence_validated() {
        let session_id = Uuid::new_v4();
        let dir = FakeDir::owned_by(Ownership {
            owner_runtime_id: rt(2),
            generation: 9,
        })
        .with_live_fence(FencedHeader {
            generation: 9,
            ..fenced_owned_by(rt(2), session_id)
        });
        let out = resolve_join(&dir, community(), session_id, rt(1))
            .await
            .unwrap();
        assert_eq!(
            out.outcome,
            JoinOutcome::RemoteOwner {
                owner_runtime_id: rt(2),
                generation: 9,
            }
        );
        assert!(out.acquired.is_none());
        // The remote-owner path validates the fence before routing.
        assert_eq!(*dir.validate_calls.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn lost_acquire_race_routes_to_winner_as_remote_owner() {
        let session_id = Uuid::new_v4();
        let dir = FakeDir::unowned_then_acquire(AcquireOutcome::Held(Ownership {
            owner_runtime_id: rt(2),
            generation: 4,
        }))
        .with_live_fence(FencedHeader {
            generation: 4,
            ..fenced_owned_by(rt(2), session_id)
        });
        let out = resolve_join(&dir, community(), session_id, rt(1))
            .await
            .unwrap();
        assert_eq!(
            out.outcome,
            JoinOutcome::RemoteOwner {
                owner_runtime_id: rt(2),
                generation: 4,
            }
        );
        assert!(out.acquired.is_none());
        assert_eq!(*dir.acquire_calls.lock().unwrap(), 1);
        assert_eq!(*dir.validate_calls.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn remote_owner_fence_rejection_propagates() {
        let dir = FakeDir::owned_by(Ownership {
            owner_runtime_id: rt(2),
            generation: 9,
        });
        let err = resolve_join(&dir, community(), Uuid::new_v4(), rt(1))
            .await
            .unwrap_err();
        assert!(matches!(err, MeshError::NoActiveLease { .. }));
    }

    #[test]
    fn control_msg_roundtrips() {
        for msg in [
            HuddleControlMsg::RegisterPeer {
                community_id: *community().as_uuid(),
                pubkey: "abc123".into(),
                protocol_version: 2,
            },
            HuddleControlMsg::PeerRegistered {
                pubkey: "abc123".into(),
                peer_index: 42,
                epoch: 0,
                roster: RosterSnapshot {
                    revision: 1,
                    peers: vec![RosterEntry {
                        pubkey: "abc123".into(),
                        peer_index: 42,
                        epoch: 0,
                    }],
                },
            },
            HuddleControlMsg::RosterDelta {
                revision: 2,
                joined: None,
                left: Some(RosterEntry {
                    pubkey: "abc123".into(),
                    peer_index: 42,
                    epoch: 0,
                }),
            },
            HuddleControlMsg::RosterResync,
            HuddleControlMsg::RegisterRejected {
                pubkey: "abc123".into(),
                reason: RegisterRejection::VersionMismatch {
                    pinned: 2,
                    requested: 1,
                },
            },
            HuddleControlMsg::RegisterRejected {
                pubkey: "abc123".into(),
                reason: RegisterRejection::Fenced(FenceRejection::StaleGeneration),
            },
            HuddleControlMsg::UnregisterPeer {
                pubkey: "abc123".into(),
            },
            HuddleControlMsg::CommitConfirmed {
                pubkey: "abc123".into(),
            },
        ] {
            let bytes = encode_control(&msg).unwrap();
            assert_eq!(decode_control(&bytes).unwrap(), msg);
        }
    }

    // ── In-memory MeshStream pair for handshake round-trip tests ─────────────
    //
    // A channel-backed `StreamSendHalf`/`StreamRecvHalf` pair drives
    // `accept_inbound` end-to-end without iroh: what the owner side sends, the
    // client side receives, and vice versa. Uses only the public
    // `MeshStream::new` seam plus the public half traits.
    use buzz_relay_mesh::{BoxFuture, StreamRecvHalf, StreamSendHalf};
    use tokio::sync::mpsc as tmpsc;

    struct ChanSend(tmpsc::UnboundedSender<MeshStreamFrame>);
    struct ChanRecv(tmpsc::UnboundedReceiver<MeshStreamFrame>);

    impl StreamSendHalf for ChanSend {
        fn send_frame(&mut self, frame: MeshStreamFrame) -> BoxFuture<'_, Result<(), MeshError>> {
            let r = self
                .0
                .send(frame)
                .map_err(|_| MeshError::Transport("peer closed".into()));
            Box::pin(async move { r })
        }
        fn finish(&mut self) -> Result<(), MeshError> {
            Ok(())
        }
    }

    impl StreamRecvHalf for ChanRecv {
        fn recv_frame(&mut self) -> BoxFuture<'_, Result<Option<MeshStreamFrame>, MeshError>> {
            Box::pin(async move { Ok(self.0.recv().await) })
        }
    }

    /// A connected `(owner_side, client_side)` `MeshStream` pair.
    fn stream_pair() -> (MeshStream, MeshStream) {
        let (a_tx, a_rx) = tmpsc::unbounded_channel();
        let (b_tx, b_rx) = tmpsc::unbounded_channel();
        // owner sends on a_tx (client reads a_rx); client sends on b_tx (owner
        // reads b_rx).
        let owner = MeshStream::new(Box::new(ChanSend(a_tx)), Box::new(ChanRecv(b_rx)));
        let client = MeshStream::new(Box::new(ChanSend(b_tx)), Box::new(ChanRecv(a_rx)));
        (owner, client)
    }

    #[tokio::test]
    async fn roster_revision_gap_requests_resync_before_forwarding_new_state() {
        let session_id = Uuid::new_v4();
        let fenced = fenced_owned_by(rt(1), session_id);
        let (mut owner, mut client) = stream_pair();
        let (ctrl_tx, mut ctrl_rx) = tokio::sync::mpsc::channel(4);
        let reader = tokio::spawn(async move {
            read_owner_control(&mut client, fenced, 1, &ctrl_tx, None).await
        });

        owner
            .send_frame(MeshStreamFrame::Data {
                fenced,
                payload: encode_control(&HuddleControlMsg::RosterDelta {
                    revision: 3,
                    joined: Some(RosterEntry {
                        pubkey: "bob".into(),
                        peer_index: 7,
                        epoch: 0,
                    }),
                    left: None,
                })
                .unwrap(),
            })
            .await
            .unwrap();

        let request = owner.recv_frame().await.unwrap().unwrap();
        let MeshStreamFrame::Data { payload, .. } = request else {
            panic!("expected roster resync request");
        };
        assert_eq!(
            decode_control(&payload).unwrap(),
            HuddleControlMsg::RosterResync
        );
        assert!(
            ctrl_rx.try_recv().is_err(),
            "gapped delta was not forwarded"
        );

        owner
            .send_frame(MeshStreamFrame::Data {
                fenced,
                payload: encode_control(&HuddleControlMsg::RosterSnapshot {
                    revision: 3,
                    peers: vec![RosterEntry {
                        pubkey: "bob".into(),
                        peer_index: 7,
                        epoch: 0,
                    }],
                })
                .unwrap(),
            })
            .await
            .unwrap();
        let message = ctrl_rx.recv().await.expect("replacement roster forwarded");
        let axum::extract::ws::Message::Text(json) = message else {
            panic!("expected roster JSON");
        };
        let json: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(json["type"], "roster");
        assert_eq!(json["revision"], 3);

        drop(owner);
        assert_eq!(reader.await.unwrap(), HuddleTeardownCause::StreamClosed);
    }

    /// Transport whose only exercised method is a no-op `send_datagram` (the
    /// remote-peer sink fires into it). `open_session_stream`/`set_inbound` are
    /// not reached on the accept path.
    struct NullTransport;
    impl RelayPeerTransport for NullTransport {
        fn send_datagram(&self, _to: RuntimeId, _d: MeshDatagram) -> Result<(), MeshError> {
            Ok(())
        }
        fn open_session_stream(
            &self,
            _to: RuntimeId,
            _hello: StreamHello,
        ) -> BoxFuture<'_, Result<MeshStream, MeshError>> {
            Box::pin(async { Err(MeshError::Transport("unused".into())) })
        }
        fn set_inbound(&self, _handler: Box<dyn buzz_relay_mesh::InboundHandler>) {}
    }

    fn fenced_owned_by(owner: RuntimeId, session_id: Uuid) -> FencedHeader {
        FencedHeader {
            session_id,
            generation: 7,
            owner_runtime_id: owner,
        }
    }

    /// Put this pod in the state the winning local join leaves once it has
    /// committed: the room exists and its owner entry is live. Returns `lost`.
    fn install_owner(
        rooms: &AudioRoomManager,
        owners: &Arc<HuddleOwnerRegistry>,
        fenced: FencedHeader,
    ) -> CancellationToken {
        rooms
            .get_or_create(community(), fenced.session_id)
            .set_owner(owners, fenced.generation);
        owners.install_for_test(community(), fenced.session_id, fenced.generation)
    }

    fn owners_with_live_entry(
        rooms: &AudioRoomManager,
        fenced: FencedHeader,
    ) -> Arc<HuddleOwnerRegistry> {
        let owners = Arc::new(HuddleOwnerRegistry::new());
        install_owner(rooms, &owners, fenced);
        owners
    }

    fn huddle_hello(sender: RuntimeId, fenced: FencedHeader) -> StreamHello {
        StreamHello {
            sender,
            role: StreamRole::Session {
                fenced,
                profile: Profile::HuddleControl,
            },
        }
    }

    /// Full accept-side handshake: a structural `Hello`, then a
    /// community-bearing `RegisterPeer` whose fence passes, yields
    /// `PeerRegistered`. Exercises the public `MeshStream::new` seam and the
    /// validate-before-admit path end-to-end.
    #[tokio::test]
    async fn register_peer_handshake_admits_on_valid_fence() {
        let owner_rt = rt(1);
        let from = rt(2);
        let session_id = Uuid::new_v4();
        let fenced = fenced_owned_by(owner_rt, session_id);

        let rooms = Arc::new(AudioRoomManager::new());
        let acceptor = HuddleControlAcceptor::new(
            Arc::clone(&rooms),
            Arc::new(NullTransport) as Arc<dyn RelayPeerTransport>,
            Arc::new(FakeDir::default().with_live_fence(fenced)),
            owner_rt,
            owners_with_live_entry(&rooms, fenced),
        );

        let (owner_stream, mut client) = stream_pair();
        let hello = huddle_hello(from, fenced);
        let served =
            tokio::spawn(async move { acceptor.accept_inbound(from, hello, owner_stream).await });

        // Client registers, carrying its community as the wire UUID.
        client
            .send_frame(MeshStreamFrame::Data {
                fenced,
                payload: encode_control(&HuddleControlMsg::RegisterPeer {
                    community_id: *community().as_uuid(),
                    pubkey: "client-a".into(),
                    protocol_version: 2,
                })
                .unwrap(),
            })
            .await
            .unwrap();

        let reply = match client.recv_frame().await.unwrap().unwrap() {
            MeshStreamFrame::Data { payload, .. } => decode_control(&payload).unwrap(),
            other => panic!("expected Data reply, got {other:?}"),
        };
        assert!(
            matches!(reply, HuddleControlMsg::PeerRegistered { ref pubkey, .. } if pubkey == "client-a"),
            "expected PeerRegistered for client-a, got {reply:?}"
        );

        // Closing the client stream ends the serve loop cleanly.
        client.finish().unwrap();
        drop(client);
        served.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn abnormal_control_stream_close_fans_out_remote_leave() {
        let owner_rt = rt(1);
        let from = rt(2);
        let session_id = Uuid::new_v4();
        let fenced = fenced_owned_by(owner_rt, session_id);
        let rooms = Arc::new(AudioRoomManager::new());
        let room = rooms.get_or_create(community(), session_id);
        let (_local_id, _local_index, _epoch, _audio_rx, mut local_ctrl_rx, _revision) =
            room.add_peer("owner-local".into(), 2).unwrap();
        // Discard the local peer's own roster delta; this assertion targets the
        // websocket-compatible control fanout below.

        let acceptor = HuddleControlAcceptor::new(
            Arc::clone(&rooms),
            Arc::new(NullTransport) as Arc<dyn RelayPeerTransport>,
            Arc::new(FakeDir::default().with_live_fence(fenced)),
            owner_rt,
            owners_with_live_entry(&rooms, fenced),
        );
        let (owner_stream, mut client) = stream_pair();
        let hello = huddle_hello(from, fenced);
        let served =
            tokio::spawn(async move { acceptor.accept_inbound(from, hello, owner_stream).await });

        client
            .send_frame(MeshStreamFrame::Data {
                fenced,
                payload: encode_control(&HuddleControlMsg::RegisterPeerCommitPhase {
                    community_id: *community().as_uuid(),
                    pubkey: "remote".into(),
                    protocol_version: 2,
                })
                .unwrap(),
            })
            .await
            .unwrap();
        let _registered =
            tokio::time::timeout(std::time::Duration::from_secs(5), client.recv_frame())
                .await
                .expect("abnormal-close: PeerRegistered must arrive within 5 s")
                .unwrap()
                .unwrap();

        // Fix-B contract: RegisterPeer places the peer in pending_registered —
        // no `joined` is broadcast until CommitConfirmed arrives.
        assert!(
            local_ctrl_rx.try_recv().is_err(),
            "pending RegisterPeer must not fan out a joined message"
        );

        // CommitConfirmed: triggers commit_peer → broadcast_control(joined).
        client
            .send_frame(MeshStreamFrame::Data {
                fenced,
                payload: encode_control(&HuddleControlMsg::CommitConfirmed {
                    pubkey: "remote".into(),
                })
                .unwrap(),
            })
            .await
            .unwrap();

        let joined = tokio::time::timeout(std::time::Duration::from_secs(2), local_ctrl_rx.recv())
            .await
            .expect("joined fanout must arrive within 2s after CommitConfirmed")
            .expect("local ctrl channel must not close before joined");
        let super::super::room::PeerCtrl::Json(joined) = joined else {
            panic!("expected joined JSON");
        };
        let joined: serde_json::Value = serde_json::from_str(&joined).unwrap();
        assert_eq!(joined["type"], "joined");
        assert_eq!(joined["pubkey"], "remote");
        let remote_index = joined["peer_index"].as_u64().unwrap();

        drop(client);
        tokio::time::timeout(std::time::Duration::from_secs(5), served)
            .await
            .expect("abnormal-close: served task must complete within 5 s")
            .unwrap()
            .unwrap();
        let left = tokio::time::timeout(std::time::Duration::from_secs(5), local_ctrl_rx.recv())
            .await
            .expect("abnormal-close: leave fanout must arrive within 5 s")
            .expect("abnormal-close leave fanout");
        let super::super::room::PeerCtrl::Json(left) = left else {
            panic!("expected left JSON");
        };
        let left: serde_json::Value = serde_json::from_str(&left).unwrap();
        assert_eq!(left["type"], "left");
        assert_eq!(left["pubkey"], "remote");
        assert_eq!(left["peer_index"], remote_index);
        assert_eq!(room.peer_pubkeys(), vec![("owner-local".into(), 0)]);
    }

    /// Under Fix-B, a remote peer whose control stream closes before
    /// `CommitConfirmed` arrives is silently removed from `pending_registered`.
    /// The local owner-pod peer must see no `joined` and no `left` — the slot
    /// was never published.
    #[tokio::test]
    async fn pending_remote_stream_close_emits_no_joined_no_left() {
        let owner_rt = rt(1);
        let from = rt(2);
        let session_id = Uuid::new_v4();
        let fenced = fenced_owned_by(owner_rt, session_id);
        let rooms = Arc::new(AudioRoomManager::new());
        let room = rooms.get_or_create(community(), session_id);
        let (_local_id, _local_index, _epoch, _audio_rx, mut local_ctrl_rx, _revision) =
            room.add_peer("owner-local".into(), 2).unwrap();

        let acceptor = HuddleControlAcceptor::new(
            Arc::clone(&rooms),
            Arc::new(NullTransport) as Arc<dyn RelayPeerTransport>,
            Arc::new(FakeDir::default().with_live_fence(fenced)),
            owner_rt,
            owners_with_live_entry(&rooms, fenced),
        );
        let (owner_stream, mut client) = stream_pair();
        let hello = huddle_hello(from, fenced);
        let served =
            tokio::spawn(async move { acceptor.accept_inbound(from, hello, owner_stream).await });

        client
            .send_frame(MeshStreamFrame::Data {
                fenced,
                payload: encode_control(&HuddleControlMsg::RegisterPeerCommitPhase {
                    community_id: *community().as_uuid(),
                    pubkey: "remote-pending".into(),
                    protocol_version: 2,
                })
                .unwrap(),
            })
            .await
            .unwrap();
        let _registered =
            tokio::time::timeout(std::time::Duration::from_secs(5), client.recv_frame())
                .await
                .expect("pending-close: PeerRegistered must arrive within 5 s")
                .unwrap()
                .unwrap();

        // Close the stream without sending CommitConfirmed.
        drop(client);
        tokio::time::timeout(std::time::Duration::from_secs(5), served)
            .await
            .expect("pending-close: served task must complete within 5 s")
            .unwrap()
            .unwrap();

        // The pending slot must be silently removed: no joined, no left.
        assert!(
            local_ctrl_rx.try_recv().is_err(),
            "pending close before CommitConfirmed must not fan out joined or left"
        );
        // The peer slot must be fully cleaned up (not visible in the room).
        assert_eq!(room.peer_pubkeys(), vec![("owner-local".into(), 0)]);
    }

    struct RecordedRoomEnd(Arc<std::sync::Mutex<Vec<Option<String>>>>);

    #[async_trait::async_trait]
    impl super::super::room::RoomEndHandler for RecordedRoomEnd {
        async fn finish(&self, room: &Room, participant: Option<&str>) -> bool {
            assert!(room.is_empty());
            self.0.lock().unwrap().push(participant.map(str::to_owned));
            true
        }
    }

    /// A send half that reports every control message it could not send.
    struct ReportFailedSend {
        frames: tmpsc::UnboundedSender<MeshStreamFrame>,
        failed: tmpsc::UnboundedSender<HuddleControlMsg>,
    }

    impl StreamSendHalf for ReportFailedSend {
        fn send_frame(&mut self, frame: MeshStreamFrame) -> BoxFuture<'_, Result<(), MeshError>> {
            let sent = self.frames.send(frame).map_err(|unsent| {
                if let MeshStreamFrame::Data { payload, .. } = unsent.0 {
                    self.failed.send(decode_control(&payload).unwrap()).unwrap();
                }
                MeshError::Transport("peer closed".into())
            });
            Box::pin(async move { sent })
        }
        fn finish(&mut self) -> Result<(), MeshError> {
            Ok(())
        }
    }

    /// A pod whose client has left stops reading its stream. The owner then
    /// cannot send it roster messages, but must still read the leave that waits
    /// on the stream, or see the stream end. Otherwise the client stays in the
    /// room and keeps the lease.
    #[tokio::test]
    async fn failed_roster_message_does_not_hide_the_leave_behind_it() {
        for (resync, clean_leave) in [(false, true), (true, true), (false, false)] {
            let (owner_rt, from, session_id) = (rt(1), rt(2), Uuid::new_v4());
            let fenced = fenced_owned_by(owner_rt, session_id);
            let rooms = Arc::new(AudioRoomManager::new());
            let owners = owners_with_live_entry(&rooms, fenced);
            let room = rooms.get(community(), session_id).unwrap();
            let endings = Arc::new(std::sync::Mutex::new(Vec::new()));
            let end_handler = Arc::new(RecordedRoomEnd(Arc::clone(&endings)));
            assert!(room.end_handler.set(end_handler).is_ok());
            let acceptor = HuddleControlAcceptor::new(
                Arc::clone(&rooms),
                Arc::new(NullTransport) as Arc<dyn RelayPeerTransport>,
                Arc::new(FakeDir::default().with_live_fence(fenced)),
                owner_rt,
                Arc::clone(&owners),
            );
            let (frames, mut from_owner) = tmpsc::unbounded_channel();
            let (failed, mut unsent) = tmpsc::unbounded_channel();
            let (to_owner, from_client) = tmpsc::unbounded_channel();
            let owner_stream = MeshStream::new(
                Box::new(ReportFailedSend { frames, failed }),
                Box::new(ChanRecv(from_client)),
            );
            let (_, never) = tmpsc::unbounded_channel();
            let mut client =
                MeshStream::new(Box::new(ChanSend(to_owner)), Box::new(ChanRecv(never)));
            let hello = huddle_hello(from, fenced);
            let served =
                tokio::spawn(
                    async move { acceptor.accept_inbound(from, hello, owner_stream).await },
                );
            let register = HuddleControlMsg::RegisterPeer {
                community_id: *community().as_uuid(),
                pubkey: "remote".into(),
                protocol_version: 2,
            };
            send_control(&mut client, fenced, &register).await.unwrap();
            assert!(from_owner.recv().await.is_some(), "registered");

            drop(from_owner);
            if resync {
                let resync = HuddleControlMsg::RosterResync;
                send_control(&mut client, fenced, &resync).await.unwrap();
            } else {
                let (other, ..) = room.add_peer("other".into(), 2).unwrap();
                room.remove_peer(other).unwrap();
            }
            // The roster message must fail before the owner can see the leave.
            let wait = std::time::Duration::from_secs(5);
            let unsent = tokio::time::timeout(wait, unsent.recv()).await.unwrap();
            let is_snapshot = matches!(unsent, Some(HuddleControlMsg::RosterSnapshot { .. }));
            assert_eq!(is_snapshot, resync, "{unsent:?}");
            assert!(!served.is_finished(), "resync={resync}: it still reads");
            if clean_leave {
                send_clean_close(&mut client, fenced, "remote").await;
            }
            drop(client);
            served.await.unwrap().unwrap();

            assert!(rooms.get(community(), session_id).is_none());
            assert!(!owners.has_entry(community(), session_id));
            let expected = clean_leave.then(|| Some("remote".to_owned()));
            assert_eq!(
                *endings.lock().unwrap(),
                Vec::from_iter(expected),
                "resync={resync} clean_leave={clean_leave}"
            );
        }
    }

    /// The last remote peer leaving releases the owner's room and lease either
    /// way, but only a clean leave (`UnregisterPeer`) ends the Huddle. A bare
    /// stream close is transport loss: the ingress tells its clients to rejoin,
    /// so ending the Huddle there would refuse the rejoin.
    #[tokio::test]
    async fn remote_only_stream_close_releases_owner_room_and_lease() {
        for clean_leave in [false, true] {
            let owner_rt = rt(1);
            let from = rt(2);
            let session_id = Uuid::new_v4();
            let fenced = fenced_owned_by(owner_rt, session_id);
            let rooms = Arc::new(AudioRoomManager::new());
            let dir = Arc::new(FakeDir::default().with_live_fence(fenced));
            let owners = Arc::new(HuddleOwnerRegistry::new());
            rooms
                .get_or_create(community(), session_id)
                .set_owner(&owners, 7);
            owners.attach_signals(Arc::clone(&dir), lease_for(session_id, 7));

            let acceptor = HuddleControlAcceptor::new(
                Arc::clone(&rooms),
                Arc::new(NullTransport) as Arc<dyn RelayPeerTransport>,
                Arc::clone(&dir),
                owner_rt,
                Arc::clone(&owners),
            );
            let (owner_stream, mut client) = stream_pair();
            let hello = huddle_hello(from, fenced);
            let served =
                tokio::spawn(
                    async move { acceptor.accept_inbound(from, hello, owner_stream).await },
                );

            client
                .send_frame(MeshStreamFrame::Data {
                    fenced,
                    payload: encode_control(&HuddleControlMsg::RegisterPeer {
                        community_id: *community().as_uuid(),
                        pubkey: "remote-only".into(),
                        protocol_version: 2,
                    })
                    .unwrap(),
                })
                .await
                .unwrap();
            let registered = client.recv_frame().await.unwrap().unwrap();
            assert!(matches!(registered, MeshStreamFrame::Data { .. }));
            assert!(owners.signals_for(community(), session_id).is_some());

            let endings = Arc::new(std::sync::Mutex::new(Vec::new()));
            let room = rooms.get(community(), session_id).unwrap();
            assert!(room
                .end_handler
                .set(Arc::new(RecordedRoomEnd(Arc::clone(&endings))))
                .is_ok());

            if clean_leave {
                // Keep the ingress half open: the clean close's Goodbye ends
                // the owner loop.
                send_clean_close(&mut client, fenced, "remote-only").await;
                served.await.unwrap().unwrap();
                drop(client);
            } else {
                drop(client);
                served.await.unwrap().unwrap();
            }

            assert!(rooms.get(community(), session_id).is_none());
            assert!(owners.signals_for(community(), session_id).is_none());
            let expected = if clean_leave {
                vec![Some("remote-only".to_owned())]
            } else {
                Vec::new()
            };
            assert_eq!(
                *endings.lock().unwrap(),
                expected,
                "clean_leave={clean_leave}"
            );
            await_release_calls(&dir, 1).await;
        }
    }

    #[tokio::test]
    async fn pending_last_slot_finishes_committed_room_but_not_a_new_room() {
        for committed in [false, true] {
            let rooms = Arc::new(AudioRoomManager::new());
            let session = Uuid::new_v4();
            let room = rooms.get_or_create(community(), session);
            let endings = Arc::new(std::sync::Mutex::new(Vec::new()));
            if committed {
                assert!(room
                    .end_handler
                    .set(Arc::new(RecordedRoomEnd(Arc::clone(&endings))))
                    .is_ok());
            }
            let (peer, ..) = room.add_peer_pending("pending".into(), 2).unwrap();
            let acceptor = HuddleControlAcceptor::new(
                Arc::clone(&rooms),
                Arc::new(NullTransport),
                Arc::new(FakeDir::default()),
                rt(1),
                Arc::new(HuddleOwnerRegistry::new()),
            );
            acceptor
                .remove_remote_peer_pending(community(), session, peer, true)
                .await;
            assert_eq!(endings.lock().unwrap().len(), usize::from(committed));
            assert!(rooms.get(community(), session).is_none());
        }
    }

    /// A `RegisterPeer` that names the wrong community keys a lease Redis never
    /// wrote, though the same fence is live for [`community`]. It yields a
    /// `RegisterRejected(Fenced(..))` reply — no peer admitted — and the stream
    /// stays alive for the client to close.
    #[tokio::test]
    async fn register_peer_handshake_rejects_on_fence_failure() {
        let owner_rt = rt(1);
        let from = rt(2);
        let session_id = Uuid::new_v4();
        let fenced = fenced_owned_by(owner_rt, session_id);

        let other = CommunityId::from_uuid(Uuid::from_u128(0xBEEF));
        let rooms = Arc::new(AudioRoomManager::new());
        let acceptor = HuddleControlAcceptor::new(
            Arc::clone(&rooms),
            Arc::new(NullTransport) as Arc<dyn RelayPeerTransport>,
            Arc::new(FakeDir::default().with_live_fence(fenced)),
            owner_rt,
            Arc::new(HuddleOwnerRegistry::new()),
        );

        let (owner_stream, mut client) = stream_pair();
        let hello = huddle_hello(from, fenced);
        let served =
            tokio::spawn(async move { acceptor.accept_inbound(from, hello, owner_stream).await });

        client
            .send_frame(MeshStreamFrame::Data {
                fenced,
                payload: encode_control(&HuddleControlMsg::RegisterPeer {
                    community_id: *other.as_uuid(),
                    pubkey: "client-a".into(),
                    protocol_version: 2,
                })
                .unwrap(),
            })
            .await
            .unwrap();

        let reply = match client.recv_frame().await.unwrap().unwrap() {
            MeshStreamFrame::Data { payload, .. } => decode_control(&payload).unwrap(),
            other => panic!("expected Data reply, got {other:?}"),
        };
        assert!(
            matches!(
                reply,
                HuddleControlMsg::RegisterRejected {
                    reason: RegisterRejection::Fenced(_),
                    ..
                }
            ),
            "expected fence rejection, got {reply:?}"
        );
        assert!(
            rooms.get(other, session_id).is_none(),
            "a rejected registration must not create a room"
        );

        drop(client);
        served.await.unwrap().unwrap();
    }

    // --- Huddle-lease renewer: owner-loss observability ---------------------
    //
    // These mirror the reliable lane's renewer tests
    // (`crate::tunnel::reliable::observable_renewer_*`), driven off the
    // `HuddleDirectory` seam with a scripted `FakeDir` so no Redis is needed.

    #[tokio::test]
    async fn observable_renewer_signals_loss_when_lease_disappears() {
        // First renew observes the lease gone → owner-loss.
        let dir = Arc::new(FakeDir::with_renew_script(
            [HuddleRenewOutcome::Lost],
            HuddleReleaseOutcome::Released,
        ));
        let cancel = CancellationToken::new();
        let renewer = spawn_huddle_renewer_with_interval(
            Arc::clone(&dir) as Arc<dyn HuddleDirectory>,
            test_lease(),
            cancel,
            Duration::from_millis(5),
        );

        tokio::time::timeout(Duration::from_secs(2), renewer.lost.cancelled())
            .await
            .expect("lost token is cancelled after ownership loss");
        renewer.task.await.unwrap();
        assert_eq!(*dir.renew_calls.lock().unwrap(), 1);
        // Loss still runs the release attempt on the way out.
        assert_eq!(*dir.release_calls.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn observable_renewer_normal_cancel_does_not_signal_loss() {
        // Empty renew script → `Renewed` forever; caller cancels cleanly.
        let dir = Arc::new(FakeDir::with_renew_script(
            std::iter::empty(),
            HuddleReleaseOutcome::Released,
        ));
        let cancel = CancellationToken::new();
        let renewer = spawn_huddle_renewer_with_interval(
            Arc::clone(&dir) as Arc<dyn HuddleDirectory>,
            test_lease(),
            cancel.clone(),
            Duration::from_millis(5),
        );
        cancel.cancel();
        renewer.task.await.unwrap();
        assert!(
            !renewer.lost.is_cancelled(),
            "caller-initiated shutdown is not ownership loss"
        );
        // Clean release ran and did not trip the loss signal.
        assert_eq!(*dir.release_calls.lock().unwrap(), 1);
    }

    // --- Huddle owner registry: install / reuse / fenced release ------------

    /// Poll `dir.release_calls` until it reaches `want` or the deadline: the
    /// registry owns the renewer task (no JoinHandle exposed), so a released
    /// lease is observed through the directory double it releases against.
    async fn await_release_calls(dir: &FakeDir, want: u32) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while *dir.release_calls.lock().unwrap() < want {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "expected {want} release(s), saw {}",
                *dir.release_calls.lock().unwrap()
            )
        });
    }

    /// The pod lost its lease and got the huddle back before the old entry was
    /// gone. The new lease must not be thrown away with the old entry, and an
    /// older lease must not replace a newer entry.
    #[tokio::test]
    async fn registry_attach_replaces_an_older_generation_only() {
        let [older_dir, newer_dir, late_dir] =
            std::array::from_fn(|_| Arc::new(FakeDir::default()));
        let registry = HuddleOwnerRegistry::new();
        let session = Uuid::new_v4();
        let older = registry.attach_signals(Arc::clone(&older_dir), lease_for(session, 7));
        let newer = registry.attach_signals(Arc::clone(&newer_dir), lease_for(session, 8));

        assert!(older.lost.is_cancelled(), "its connections must rejoin");
        assert!(!newer.lost.is_cancelled());
        await_release_calls(&older_dir, 1).await;

        let late = registry.attach_signals(Arc::clone(&late_dir), lease_for(session, 7));
        await_release_calls(&late_dir, 1).await;
        assert!(!late.lost.is_cancelled(), "it gets the live signals");

        registry.release(community(), session, 7);
        assert!(registry.owns_generation(community(), session, 8));
        assert_eq!(*newer_dir.release_calls.lock().unwrap(), 0);
        registry.release(community(), session, 8);
        await_release_calls(&newer_dir, 1).await;
    }

    /// A second `attach` on a live room reuses the installed renewer and hands
    /// back its `lost` — and releases the extra lease so no second renewer
    /// leaks. The reused signal is the same token the first attach returned.
    #[tokio::test]
    async fn registry_double_attach_reuses_renewer_and_releases_extra_lease() {
        let dir = Arc::new(FakeDir::default()); // renew holds, release => Released
        let registry = HuddleOwnerRegistry::new();
        let session = Uuid::new_v4();

        let first = registry.attach(
            Arc::clone(&dir) as Arc<dyn HuddleDirectory>,
            lease_for(session, 7),
        );
        let second = registry.attach(
            Arc::clone(&dir) as Arc<dyn HuddleDirectory>,
            lease_for(session, 7),
        );

        // Same room → same loss signal; the second attach did not replace it.
        assert!(!first.is_cancelled());
        first.cancel();
        assert!(
            second.is_cancelled(),
            "reused entry shares the first renewer's lost token"
        );

        // Exactly one extra lease was released (the throwaway renewer); the
        // installed renewer is still live (only its caller-cancel releases it).
        await_release_calls(&dir, 1).await;
        assert!(
            registry.signals_for(community(), session).is_some(),
            "installed entry stays live"
        );
    }

    /// `release` fenced on generation: a stale room-empty (older generation
    /// than the live entry, e.g. a re-acquire landed in the gap) is a no-op —
    /// it neither drops the entry nor cancels the live renewer.
    #[tokio::test]
    async fn registry_release_is_generation_fenced() {
        let dir = Arc::new(FakeDir::default());
        let registry = HuddleOwnerRegistry::new();
        let session = Uuid::new_v4();

        // Live entry owns generation 9 (a re-acquire installed the new epoch).
        let lost = registry.attach(
            Arc::clone(&dir) as Arc<dyn HuddleDirectory>,
            lease_for(session, 9),
        );

        // A stale leaver releases generation 8 → no-op against the newer epoch.
        registry.release(community(), session, 8);
        assert!(
            registry.signals_for(community(), session).is_some(),
            "stale release must not drop a newer entry"
        );
        assert!(
            !lost.is_cancelled(),
            "stale release must not cancel the live renewer"
        );
        assert_eq!(
            *dir.release_calls.lock().unwrap(),
            0,
            "stale release runs no directory release"
        );

        // The matching generation releases cleanly: entry gone, renewer's
        // caller-cancel drives the directory release, and loss stays silent.
        registry.release(community(), session, 9);
        assert!(
            registry.signals_for(community(), session).is_none(),
            "matching release drops the entry"
        );
        await_release_calls(&dir, 1).await;
        assert!(!lost.is_cancelled(), "clean release is not owner-loss");
    }

    /// The room-empty release path: attach installs, `release` on the same
    /// generation drops the entry and releases the lease. Mirrors the
    /// `handler.rs` last-leaver teardown with a matching generation.
    #[tokio::test]
    async fn registry_room_empty_release_drops_entry_and_releases_lease() {
        let dir = Arc::new(FakeDir::default());
        let registry = HuddleOwnerRegistry::new();
        let session = Uuid::new_v4();

        let lost = registry.attach(
            Arc::clone(&dir) as Arc<dyn HuddleDirectory>,
            lease_for(session, 3),
        );
        assert!(registry.signals_for(community(), session).is_some());

        registry.release(community(), session, 3);
        assert!(
            registry.signals_for(community(), session).is_none(),
            "room-empty release clears the entry"
        );
        await_release_calls(&dir, 1).await;
        assert!(
            !lost.is_cancelled(),
            "room-empty is a clean release, not owner-loss"
        );
    }

    /// `drain` is generation-fenced like `release`, but unlike room-empty it
    /// also cancels the drain signal so local owner peers and remote control
    /// streams can rejoin with an explicit draining cause before the renewer
    /// releases the lease.
    #[tokio::test]
    async fn registry_drain_signals_rejoin_and_releases_lease() {
        let dir = Arc::new(FakeDir::default());
        let registry = HuddleOwnerRegistry::new();
        let session = Uuid::new_v4();

        let lost = registry.attach(
            Arc::clone(&dir) as Arc<dyn HuddleDirectory>,
            lease_for(session, 4),
        );
        let draining = registry
            .signals_for(community(), session)
            .expect("drain signal installed")
            .draining;

        assert!(
            registry.drain(community(), session, 4),
            "matching generation drains"
        );
        assert!(
            registry.signals_for(community(), session).is_none(),
            "drain drops the owner entry"
        );
        assert!(draining.is_cancelled(), "drain fans out to owners/streams");
        await_release_calls(&dir, 1).await;
        assert!(!lost.is_cancelled(), "drain is not fenced owner-loss");
    }

    #[test]
    fn drain_all_permanently_fences_new_owner_admission() {
        let registry = HuddleOwnerRegistry::new();
        assert!(!registry.is_draining());
        assert_eq!(registry.drain_all(), 0);
        assert!(registry.is_draining());
    }

    #[tokio::test]
    async fn attach_after_drain_releases_new_lease_and_returns_cancelled_signal() {
        let dir = Arc::new(FakeDir::default());
        let registry = HuddleOwnerRegistry::new();
        let session = Uuid::new_v4();
        registry.drain_all();

        let signals = registry.attach_signals(
            Arc::clone(&dir) as Arc<dyn HuddleDirectory>,
            lease_for(session, 11),
        );
        assert!(signals.draining.is_cancelled());
        assert!(registry.signals_for(community(), session).is_none());
        await_release_calls(&dir, 1).await;
    }

    /// A stale drain racing a fresh re-acquire must not cancel the new epoch's
    /// drain signal or release its renewer.
    #[tokio::test]
    async fn registry_drain_is_generation_fenced() {
        let dir = Arc::new(FakeDir::default());
        let registry = HuddleOwnerRegistry::new();
        let session = Uuid::new_v4();

        registry.attach(
            Arc::clone(&dir) as Arc<dyn HuddleDirectory>,
            lease_for(session, 9),
        );
        let draining = registry
            .signals_for(community(), session)
            .expect("drain signal installed")
            .draining;

        assert!(
            !registry.drain(community(), session, 8),
            "stale generation is no-op"
        );
        assert!(registry.signals_for(community(), session).is_some());
        assert!(!draining.is_cancelled());
        assert_eq!(*dir.release_calls.lock().unwrap(), 0);
    }

    // --- resolve_join_owner_ready: the LocalOwner reuse race gate ------------

    /// The exact interleaving the review flagged: the CAS winner has resolved
    /// (Redis names this pod owner) but has not yet installed its registry entry
    /// when a second joiner resolves `LocalOwner`. `resolve_join_owner_ready`
    /// must NOT return the bare snapshot — it re-resolves until the winner's
    /// entry appears, then returns reuse. Never admits an ownerless owner peer.
    #[tokio::test]
    async fn owner_ready_waits_for_winner_install_then_reuses() {
        // Redis says this pod (rt(1)) owns generation 5 — the steady-state
        // reuse arm (acquired = None), winner not yet attached.
        let dir = Arc::new(FakeDir::owned_by(Ownership {
            owner_runtime_id: rt(1),
            generation: 5,
        }));
        let registry = Arc::new(HuddleOwnerRegistry::new());
        let session = Uuid::new_v4();

        // The winner installs its entry after a couple of retry intervals.
        let installer = Arc::clone(&registry);
        let dir_for_install = Arc::clone(&dir);
        let install = tokio::spawn(async move {
            tokio::time::sleep(OWNER_READY_RETRY_INTERVAL * 3).await;
            installer.attach(
                dir_for_install as Arc<dyn HuddleDirectory>,
                lease_for(session, 5),
            );
        });

        let resolved = resolve_join_owner_ready(&*dir, community(), session, rt(1), &registry)
            .await
            .unwrap();

        install.await.unwrap();
        // Reuse: LocalOwner with no fresh lease (the winner holds it), and the
        // live entry now exists so the caller gets a real loss watcher.
        assert_eq!(resolved.outcome, JoinOutcome::LocalOwner { generation: 5 });
        assert!(resolved.acquired.is_none(), "reuse arm mints no new lease");
        assert!(
            registry.signals_for(community(), session).is_some(),
            "returned only once a live entry gated reuse"
        );
    }

    /// If the room emptied and released underneath the racing joiner, the
    /// re-resolve wins a fresh CAS instead of adopting the torn-down lease:
    /// `owner_of` now reports unowned, `acquire` grants a new generation, and
    /// the result carries the real lease (acquired = Some) for the caller to
    /// install.
    #[tokio::test]
    async fn owner_ready_reacquires_when_room_released_underneath() {
        // Starts LocalOwner/no-entry (the ambiguous window)...
        let dir = Arc::new(FakeDir::owned_by(Ownership {
            owner_runtime_id: rt(1),
            generation: 5,
        }));
        // ...then the room empties + releases: owner_of goes unowned and our
        // acquire wins a fresh generation.
        let dir_flip = Arc::clone(&dir);
        let flip = tokio::spawn(async move {
            tokio::time::sleep(OWNER_READY_RETRY_INTERVAL * 2).await;
            *dir_flip.owner.lock().unwrap() = None;
            *dir_flip.acquire.lock().unwrap() =
                Some(AcquireOutcome::Acquired(lease_for(Uuid::nil(), 6)));
        });
        let registry = HuddleOwnerRegistry::new(); // stays empty → forces retry

        let resolved =
            resolve_join_owner_ready(&*dir, community(), Uuid::new_v4(), rt(1), &registry)
                .await
                .unwrap();

        flip.await.unwrap();
        assert_eq!(resolved.outcome, JoinOutcome::LocalOwner { generation: 6 });
        assert_eq!(
            resolved.acquired.as_ref().map(HuddleLease::generation),
            Some(6),
            "re-acquire mints a fresh lease for the caller to install"
        );
    }

    /// The window never resolves (winner wedged, entry never installed, room
    /// never releases): the loop exhausts and fails closed rather than admit an
    /// ownerless owner. The handler surfaces this to the client exactly like a
    /// lost CAS.
    #[tokio::test]
    async fn owner_ready_fails_closed_when_window_never_resolves() {
        // Perpetual LocalOwner/no-entry: owner_of always names us, registry
        // stays empty, acquire is never scripted (and never reached). The
        // bounded loop (~500ms real time) must terminate and fail closed.
        let dir = FakeDir::owned_by(Ownership {
            owner_runtime_id: rt(1),
            generation: 5,
        });
        let registry = HuddleOwnerRegistry::new();

        let err = resolve_join_owner_ready(&dir, community(), Uuid::new_v4(), rt(1), &registry)
            .await
            .unwrap_err();
        assert!(
            matches!(err, MeshError::Transport(_)),
            "exhaustion fails closed with a transient error, not an ownerless success"
        );
    }

    /// The owner-side control loop, given the room's `lost` from the registry,
    /// emits a proactive `Goodbye(StaleGeneration)` to the non-owner pod when
    /// the lease is lost — the fan-out the live-attach seam drives. The
    /// acceptor reads `lost` from the shared registry keyed by `session_id`,
    /// not from a per-call argument.
    #[tokio::test]
    async fn serve_control_loop_emits_stale_generation_goodbye_on_loss() {
        let owner_rt = rt(1);
        let from = rt(2);
        let session_id = Uuid::new_v4();
        let fenced = fenced_owned_by(owner_rt, session_id);

        // This pod owns the room: install its owner entry so the acceptor's
        // `signals_for` lookup returns the room's loss signal.
        let owners = Arc::new(HuddleOwnerRegistry::new());
        let rooms = Arc::new(AudioRoomManager::new());
        let lost = install_owner(&rooms, &owners, fenced);

        let acceptor = HuddleControlAcceptor::new(
            Arc::clone(&rooms),
            Arc::new(NullTransport) as Arc<dyn RelayPeerTransport>,
            Arc::new(FakeDir::default().with_live_fence(fenced)),
            owner_rt,
            Arc::clone(&owners),
        );

        let (owner_stream, mut client) = stream_pair();
        let hello = huddle_hello(from, fenced);
        let served =
            tokio::spawn(async move { acceptor.accept_inbound(from, hello, owner_stream).await });

        register_remote(&mut client, fenced).await;

        // Owner observes lease loss → proactive Goodbye down the client stream.
        lost.cancel();

        assert_eq!(
            recv_goodbye(&mut client).await,
            GoodbyeReason::StaleGeneration
        );
        served.await.unwrap().unwrap();
    }

    /// Register one remote client and wait for the owner to admit it.
    async fn register_remote(client: &mut MeshStream, fenced: FencedHeader) {
        send_register(client, fenced).await;
        assert_admitted(client).await;
    }

    async fn assert_admitted(client: &mut MeshStream) {
        let Some(MeshStreamFrame::Data { payload, .. }) = client.recv_frame().await.unwrap() else {
            panic!("expected a registration reply");
        };
        assert!(matches!(
            decode_control(&payload).unwrap(),
            HuddleControlMsg::PeerRegistered { .. }
        ));
    }

    async fn send_register(client: &mut MeshStream, fenced: FencedHeader) {
        send_register_in(client, fenced, community()).await;
    }

    async fn send_register_in(client: &mut MeshStream, fenced: FencedHeader, c: CommunityId) {
        let payload = encode_control(&HuddleControlMsg::RegisterPeer {
            community_id: *c.as_uuid(),
            pubkey: "remote".into(),
            protocol_version: 2,
        })
        .unwrap();
        client
            .send_frame(MeshStreamFrame::Data { fenced, payload })
            .await
            .unwrap();
    }

    /// Serve one control stream from another pod over `rooms` and `owners`. The
    /// fence passes for [`community`] only.
    fn serve_remote(
        rooms: &Arc<AudioRoomManager>,
        owners: &Arc<HuddleOwnerRegistry>,
        fenced: FencedHeader,
    ) -> (MeshStream, JoinHandle<Result<(), MeshError>>) {
        let dir = Arc::new(FakeDir::default().with_live_fence(fenced));
        serve_remote_with(dir, rooms, owners, fenced)
    }

    fn serve_remote_with(
        dir: Arc<FakeDir>,
        rooms: &Arc<AudioRoomManager>,
        owners: &Arc<HuddleOwnerRegistry>,
        fenced: FencedHeader,
    ) -> (MeshStream, JoinHandle<Result<(), MeshError>>) {
        let acceptor = HuddleControlAcceptor::new(
            Arc::clone(rooms),
            Arc::new(NullTransport) as Arc<dyn RelayPeerTransport>,
            dir,
            fenced.owner_runtime_id,
            Arc::clone(owners),
        );
        let (owner_stream, client) = stream_pair();
        let from = rt(2);
        let hello = huddle_hello(from, fenced);
        let served =
            tokio::spawn(async move { acceptor.accept_inbound(from, hello, owner_stream).await });
        (client, served)
    }

    /// Read past roster updates to a rejection that says the room has ended.
    async fn assert_room_ended(client: &mut MeshStream) {
        loop {
            let Some(MeshStreamFrame::Data { payload, .. }) = client.recv_frame().await.unwrap()
            else {
                panic!("expected a registration reply");
            };
            match decode_control(&payload).unwrap() {
                HuddleControlMsg::RosterDelta { .. } => {}
                HuddleControlMsg::RegisterRejected {
                    reason: RegisterRejection::RoomEnded,
                    ..
                } => return,
                other => panic!("expected RoomEnded, got {other:?}"),
            }
        }
    }

    /// The last peer leaves after the owner entry is seen and before the remote
    /// peer is inserted. The remote client is told the room ended; it does not
    /// get a seat in a fresh room that no lease covers.
    #[tokio::test]
    async fn remote_join_is_rejected_when_the_room_ended_after_owner_ready() {
        let fenced = fenced_owned_by(rt(1), Uuid::new_v4());
        let rooms = Arc::new(AudioRoomManager::new());
        let owners = Arc::new(HuddleOwnerRegistry::new());
        // What the registration sees in that order: a live entry, then no room.
        owners.install_for_test(community(), fenced.session_id, fenced.generation);

        let (mut client, served) = serve_remote(&rooms, &owners, fenced);
        send_register(&mut client, fenced).await;
        assert_room_ended(&mut client).await;
        assert!(rooms.get(community(), fenced.session_id).is_none());
        drop(client);
        served.await.unwrap().unwrap();
    }

    /// What is under the room key once the last peer has left meanwhile.
    #[derive(Clone, Copy, Debug)]
    enum Replacement {
        None,
        /// The room's last peer has left, and its connection has yet to clean up.
        Empty,
        Occupied,
    }

    /// The last peer leaves between a registration's lease read and its
    /// admission, on a stream that already holds the owner signals. An ordinary
    /// ending fires neither signal, so the registration must not trust them: it
    /// gets no new room, and no seat in a room that a later join made. That room
    /// stays open for the join that made it.
    #[tokio::test]
    async fn remote_join_gets_no_ownerless_seat_when_the_last_peer_leaves_meanwhile() {
        for replacement in [Replacement::None, Replacement::Empty, Replacement::Occupied] {
            let fenced = fenced_owned_by(rt(1), Uuid::new_v4());
            let rooms = Arc::new(AudioRoomManager::new());
            let owners = Arc::new(HuddleOwnerRegistry::new());
            install_owner(&rooms, &owners, fenced);
            let room = rooms.get_or_create(community(), fenced.session_id);
            let (last, ..) = room.add_peer_pending("last".into(), 2).unwrap();
            let dir = Arc::new(FakeDir::default().with_live_fence(fenced));
            let (mut client, served) = serve_remote_with(Arc::clone(&dir), &rooms, &owners, fenced);
            register_remote(&mut client, fenced).await;

            let rooms_now = Arc::clone(&rooms);
            *dir.after_validate.lock().unwrap() = Some(Box::new(move || {
                assert_eq!(room.remove_peer_silent_and_check_ended(last), (true, true));
                assert!(rooms_now.cleanup_ended_room(&room));
                if !matches!(replacement, Replacement::None) {
                    let next = rooms_now.get_or_create(community(), fenced.session_id);
                    if matches!(replacement, Replacement::Occupied) {
                        next.add_peer_pending("next".into(), 2).unwrap();
                    }
                }
            }));
            let payload = encode_control(&HuddleControlMsg::UnregisterPeer {
                pubkey: "remote".into(),
            })
            .unwrap();
            client
                .send_frame(MeshStreamFrame::Data { fenced, payload })
                .await
                .unwrap();
            send_register(&mut client, fenced).await;

            let seats_before = match replacement {
                Replacement::None => {
                    assert_room_ended(&mut client).await;
                    assert!(rooms.get(community(), fenced.session_id).is_none());
                    continue;
                }
                Replacement::Empty => 0,
                Replacement::Occupied => 1,
            };
            let reason = recv_goodbye(&mut client).await;
            assert_eq!(reason, GoodbyeReason::StaleGeneration);
            drop(client);
            served.await.unwrap().unwrap();
            assert_untouched(&rooms, fenced, seats_before);
        }
    }

    /// The room has only the seats it had, unpublished and without the fence, and
    /// a local join can still take one.
    fn assert_untouched(rooms: &AudioRoomManager, fenced: FencedHeader, seats: usize) {
        let room = rooms
            .get(community(), fenced.session_id)
            .expect("the replacement room stays");
        let revision = room.roster_snapshot().revision;
        assert_eq!(
            (room.peers.len(), revision, room.is_admitted_fence(&fenced)),
            (seats, 0, false)
        );
        room.add_peer_pending("local".into(), 2)
            .expect("the replacement room is still open");
    }

    /// The lease is lost after the registration's first owner check and before
    /// its slot. The slot is given back and nothing is published for it.
    #[tokio::test]
    async fn remote_join_gives_its_slot_back_when_the_lease_is_lost_meanwhile() {
        // The hook is keyed by community, so this test has its own.
        let own = CommunityId::from_uuid(Uuid::new_v4());
        let fenced = fenced_owned_by(rt(1), Uuid::new_v4());
        let rooms = Arc::new(AudioRoomManager::new());
        let owners = Arc::new(HuddleOwnerRegistry::new());
        let room = rooms.get_or_create(own, fenced.session_id);
        room.add_peer_pending("local".into(), 2).unwrap();
        let lost = owners.install_for_test(own, fenced.session_id, fenced.generation);
        let dir = Arc::new(FakeDir {
            live_fence: Some((own, fenced)),
            ..FakeDir::default()
        });
        let (checked, reserve) = crate::nip_fi_test_hooks::audio_remote_reservation_hook::arm(own);
        let (mut client, served) = serve_remote_with(dir, &rooms, &owners, fenced);
        send_register_in(&mut client, fenced, own).await;
        tokio::time::timeout(Duration::from_secs(10), checked)
            .await
            .expect("the registration passes the fence")
            .unwrap();
        lost.cancel();
        reserve.notify_one();

        let first = client.recv_frame().await.unwrap();
        assert!(
            matches!(
                first,
                Some(MeshStreamFrame::Goodbye {
                    reason: GoodbyeReason::StaleGeneration,
                    ..
                })
            ),
            "expected a Goodbye and no reply, got {first:?}"
        );
        served.await.unwrap().unwrap();
        assert_eq!(room.peers.len(), 1);
        assert!(!room.is_admitted_fence(&fenced));
    }

    /// One stream serves one community. A later registration that names another
    /// one ends the stream before the fence or any room is consulted for it.
    #[tokio::test]
    async fn second_registration_for_another_community_ends_the_stream() {
        let fenced = fenced_owned_by(rt(1), Uuid::new_v4());
        let other = CommunityId::from_uuid(Uuid::from_u128(0xBEEF));
        let rooms = Arc::new(AudioRoomManager::new());
        let owners = Arc::new(HuddleOwnerRegistry::new());
        install_owner(&rooms, &owners, fenced);
        // The other community has a live huddle on the same channel UUID here.
        let other_room = rooms.get_or_create(other, fenced.session_id);
        owners.install_for_test(other, fenced.session_id, fenced.generation);
        let (mut client, served) = serve_remote(&rooms, &owners, fenced);
        register_remote(&mut client, fenced).await;

        send_register_in(&mut client, fenced, other).await;
        let ended = tokio::time::timeout(Duration::from_secs(10), served).await;
        let err = ended.expect("the stream ends").unwrap().unwrap_err();
        assert!(
            matches!(&err, MeshError::Transport(m) if m.contains("community changed")),
            "unexpected error: {err:?}"
        );
        assert!(other_room.is_empty());
        assert!(!other_room.is_admitted_fence(&fenced));
    }

    /// Start an acceptor over `rooms` and `owners`, send it one registration,
    /// and check that it neither replies nor admits the peer yet. The fence
    /// passes: Redis already names this pod, as it does while the winning local
    /// join is still committing.
    async fn register_before_owner_ready(
        rooms: &Arc<AudioRoomManager>,
        owners: &Arc<HuddleOwnerRegistry>,
        fenced: FencedHeader,
    ) -> (MeshStream, JoinHandle<Result<(), MeshError>>) {
        let (mut client, served) = serve_remote(rooms, owners, fenced);
        send_register(&mut client, fenced).await;
        assert!(
            tokio::time::timeout(OWNER_READY_RETRY_INTERVAL * 3, client.recv_frame())
                .await
                .is_err(),
            "no reply before the owner entry lands"
        );
        assert!(rooms
            .get(community(), fenced.session_id)
            .is_none_or(|room| room.peers.iter().all(|peer| peer.pubkey != "remote")));
        (client, served)
    }

    /// A remote client can register while the winning local join is still
    /// committing. It is admitted only once the owner entry exists, so a later
    /// drain or lease loss still reaches it.
    #[tokio::test(start_paused = true)]
    async fn remote_join_waits_for_owner_entry_then_hears_drain_and_loss() {
        for drain in [true, false] {
            let session_id = Uuid::new_v4();
            let fenced = fenced_owned_by(rt(1), session_id);
            let rooms = Arc::new(AudioRoomManager::new());
            let owners = Arc::new(HuddleOwnerRegistry::new());
            let (mut client, served) = register_before_owner_ready(&rooms, &owners, fenced).await;

            let lost = install_owner(&rooms, &owners, fenced);
            assert_admitted(&mut client).await;
            // The admitted stream is what lets the ingress pod's datagrams in
            // when that pod cannot name the community.
            let room = rooms.get(community(), session_id).expect("owner room");
            assert!(room.is_admitted_fence(&fenced));

            let expected = if drain {
                assert!(owners.drain(community(), session_id, fenced.generation));
                GoodbyeReason::Draining
            } else {
                lost.cancel();
                GoodbyeReason::StaleGeneration
            };
            assert_eq!(recv_goodbye(&mut client).await, expected);
            served.await.unwrap().unwrap();
        }
    }

    /// The winning local join fails before it commits, so its owner entry never
    /// lands. The waiting remote client gets a Goodbye instead of a seat, and it
    /// does not keep the failed winner's room alive. An entry for another
    /// generation does not count, and a drain ends the wait with its own reason.
    #[tokio::test(start_paused = true)]
    async fn remote_join_closes_when_owner_entry_never_lands() {
        for drain in [true, false] {
            let session_id = Uuid::new_v4();
            let fenced = fenced_owned_by(rt(1), session_id);
            let rooms = Arc::new(AudioRoomManager::new());
            let owners = Arc::new(HuddleOwnerRegistry::new());
            owners.install_for_test(community(), session_id, fenced.generation - 1);
            let room = rooms.get_or_create(community(), session_id);
            let (winner, ..) = room.add_peer_pending("winner".into(), 2).unwrap();
            let (mut client, served) = register_before_owner_ready(&rooms, &owners, fenced).await;

            let (_, ended) = room.remove_peer_silent_and_check_ended(winner);
            assert!(ended, "the waiting client must not hold the room open");
            assert!(rooms.cleanup_ended_room(&room));
            if drain {
                owners.drain_all();
            }

            let expected = if drain {
                GoodbyeReason::Draining
            } else {
                GoodbyeReason::StaleGeneration
            };
            let closed = client.recv_frame().await.unwrap();
            assert!(
                matches!(closed, Some(MeshStreamFrame::Goodbye { reason, .. }) if reason == expected),
                "expected Goodbye({expected:?}), got {closed:?}"
            );
            served.await.unwrap().unwrap();
            assert!(rooms.get(community(), session_id).is_none());
        }
    }

    /// An ended generation cannot come back, so the wait does not run out its
    /// budget: a newer owner entry, or a lease already lost, answers at once.
    #[tokio::test(start_paused = true)]
    async fn owner_wait_ends_early_for_an_ended_generation() {
        for superseded in [true, false] {
            let session_id = Uuid::new_v4();
            let owners = HuddleOwnerRegistry::new();
            let lost = owners.install_for_test(community(), session_id, 7 + u64::from(superseded));
            if !superseded {
                lost.cancel();
            }
            let started = tokio::time::Instant::now();
            let signals = owners.wait_for_generation(community(), session_id, 7).await;
            assert!(signals.is_none(), "superseded={superseded}");
            assert_eq!(started.elapsed(), Duration::ZERO, "superseded={superseded}");
        }
    }

    /// Read past roster updates to the owner's `Goodbye`.
    async fn recv_goodbye(client: &mut MeshStream) -> GoodbyeReason {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match client.recv_frame().await.unwrap() {
                    Some(MeshStreamFrame::Data { .. }) => {}
                    Some(MeshStreamFrame::Goodbye { reason, .. }) => return reason,
                    other => panic!("expected Goodbye, got {other:?}"),
                }
            }
        })
        .await
        .expect("goodbye arrives")
    }

    /// Owner drain is distinct from fenced loss: control streams emit
    /// `Goodbye(Draining)` so non-owner clients rejoin for rollout rather than
    /// recording a stale-generation loss.
    #[tokio::test]
    async fn serve_control_loop_emits_draining_goodbye_on_drain() {
        let owner_rt = rt(1);
        let from = rt(2);
        let session_id = Uuid::new_v4();
        let fenced = fenced_owned_by(owner_rt, session_id);

        // The same channel UUID is live in another community on this pod.
        let owners = Arc::new(HuddleOwnerRegistry::new());
        let other = CommunityId::from_uuid(Uuid::from_u128(0xBEEF));
        let rooms = Arc::new(AudioRoomManager::new());
        install_owner(&rooms, &owners, fenced);
        let other_lost = owners.install_for_test(other, session_id, fenced.generation);
        let acceptor = HuddleControlAcceptor::new(
            Arc::clone(&rooms),
            Arc::new(NullTransport) as Arc<dyn RelayPeerTransport>,
            Arc::new(FakeDir::default().with_live_fence(fenced)),
            owner_rt,
            Arc::clone(&owners),
        );

        let (owner_stream, mut client) = stream_pair();
        let hello = huddle_hello(from, fenced);
        let served =
            tokio::spawn(async move { acceptor.accept_inbound(from, hello, owner_stream).await });
        register_remote(&mut client, fenced).await;

        // The other community's loss must not close this stream; if it did, the
        // Goodbye below would say StaleGeneration.
        other_lost.cancel();
        tokio::task::yield_now().await;
        assert!(owners.drain(community(), session_id, fenced.generation));

        assert_eq!(recv_goodbye(&mut client).await, GoodbyeReason::Draining);
        served.await.unwrap().unwrap();
    }

    #[test]
    fn fence_rejection_classifies_only_fence_errors() {
        assert_eq!(
            FenceRejection::from_mesh_error(&MeshError::StaleGeneration {
                session_id: Uuid::nil(),
                frame_generation: 1,
                known_generation: 2,
            }),
            Some(FenceRejection::StaleGeneration)
        );
        assert_eq!(
            FenceRejection::from_mesh_error(&MeshError::Transport("x".into())),
            None
        );
    }

    #[test]
    fn fenced_header_uses_local_id_for_local_owner_and_owner_id_for_remote() {
        let s = Uuid::new_v4();
        let local = JoinOutcome::LocalOwner { generation: 5 };
        assert_eq!(
            local.fenced_header(s, rt(1)),
            FencedHeader {
                session_id: s,
                generation: 5,
                owner_runtime_id: rt(1),
            }
        );
        let remote = JoinOutcome::RemoteOwner {
            owner_runtime_id: rt(2),
            generation: 8,
        };
        assert_eq!(
            remote.fenced_header(s, rt(1)),
            FencedHeader {
                session_id: s,
                generation: 8,
                owner_runtime_id: rt(2),
            }
        );
    }

    #[test]
    fn admission_errors_map_to_wire_rejections() {
        assert_eq!(
            admission_to_rejection(AdmissionError::Full),
            RegisterRejection::RoomFull
        );
        assert_eq!(
            admission_to_rejection(AdmissionError::Ended),
            RegisterRejection::RoomEnded
        );
        assert_eq!(
            admission_to_rejection(AdmissionError::VersionMismatch {
                pinned: 2,
                requested: 1
            }),
            RegisterRejection::VersionMismatch {
                pinned: 2,
                requested: 1
            }
        );
    }

    #[test]
    fn media_payload_preserves_versioned_prefix() {
        let client_frame = [0xDE, 0xAD];
        for protocol_version in [1, 2] {
            assert_eq!(
                media_payload(42, 3, protocol_version, &client_frame),
                vec![42, 0xDE, 0xAD]
            );
        }
        assert_eq!(
            media_payload(42, 3, 3, &client_frame),
            vec![42, 3, 0xDE, 0xAD]
        );

        // Empty frames still carry exactly the negotiated prefix.
        assert_eq!(media_payload(7, 9, 2, &[]), vec![7]);
        assert_eq!(media_payload(7, 9, 3, &[]), vec![7, 9]);
    }

    /// Transport that keeps the datagrams it is asked to send, and answers a
    /// dial with one end of a stream pair.
    #[derive(Default)]
    struct RecordingTransport {
        sent: Mutex<Vec<(RuntimeId, MeshDatagram)>>,
        dialed: Mutex<Option<MeshStream>>,
    }

    impl RelayPeerTransport for RecordingTransport {
        fn send_datagram(&self, to: RuntimeId, dgram: MeshDatagram) -> Result<(), MeshError> {
            self.sent.lock().unwrap().push((to, dgram));
            Ok(())
        }
        fn open_session_stream(
            &self,
            _to: RuntimeId,
            _hello: StreamHello,
        ) -> buzz_relay_mesh::BoxFuture<'_, Result<MeshStream, MeshError>> {
            let stream = self.dialed.lock().unwrap().take();
            Box::pin(async move { stream.ok_or(MeshError::Transport("no stream".into())) })
        }
        fn set_inbound(&self, _handler: Box<dyn buzz_relay_mesh::InboundHandler>) {}
    }

    /// Membership with no peer records: no peer advertises any capability.
    struct NoCapabilities;

    impl buzz_relay_mesh::RelayMeshMembership for NoCapabilities {
        fn peers(&self) -> Vec<buzz_relay_mesh::PeerInfo> {
            Vec::new()
        }
        fn local_runtime_id(&self) -> RuntimeId {
            rt(2)
        }
        fn begin_drain(&self) {}
    }

    /// Media names its community in both directions: client → owner through the
    /// dialed session, and owner → client through the sink that registration
    /// installs.
    #[tokio::test]
    async fn cross_pod_media_names_its_community_both_ways() {
        let (owner_rt, ingress_rt) = (rt(1), rt(2));
        let session_id = Uuid::new_v4();
        let fenced = fenced_owned_by(owner_rt, session_id);
        let (owner_stream, client_stream) = stream_pair();

        let rooms = Arc::new(AudioRoomManager::new());
        let owner_transport = Arc::new(RecordingTransport::default());
        let acceptor = HuddleControlAcceptor::new(
            Arc::clone(&rooms),
            Arc::clone(&owner_transport) as Arc<dyn RelayPeerTransport>,
            Arc::new(FakeDir::default().with_live_fence(fenced)),
            owner_rt,
            owners_with_live_entry(&rooms, fenced),
        );
        let hello = huddle_hello(ingress_rt, fenced);
        tokio::spawn(async move {
            acceptor
                .accept_inbound(ingress_rt, hello, owner_stream)
                .await
        });

        let ingress_transport = Arc::new(RecordingTransport {
            dialed: Mutex::new(Some(client_stream)),
            ..Default::default()
        });
        let (mut session, _stream) = dial_remote_owner(
            Arc::clone(&ingress_transport) as Arc<dyn RelayPeerTransport>,
            ingress_rt,
            owner_rt,
            fenced,
            community(),
            "remote".into(),
            2,
            &NoCapabilities,
        )
        .await
        .expect("owner admits the client");

        session.forward_media(&[0xDE, 0xAD]);
        let expected = |payload| MeshDatagram {
            community_id: Some(*community().as_uuid()),
            fenced,
            seq: 0,
            payload,
        };
        assert_eq!(
            *ingress_transport.sent.lock().unwrap(),
            vec![(owner_rt, expected(vec![session.peer_index(), 0xDE, 0xAD]))]
        );

        rooms
            .get(community(), session_id)
            .expect("owner room")
            .deliver_prefixed(200, bytes::Bytes::from_static(&[200, 0xBE]));
        tokio::time::timeout(Duration::from_secs(2), async {
            while owner_transport.sent.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("sink forwards the frame");
        assert_eq!(
            *owner_transport.sent.lock().unwrap(),
            vec![(ingress_rt, expected(vec![200, 0xBE]))]
        );
    }

    /// Two communities own huddles on the same channel UUID on this pod. Each
    /// keeps its own lease, signals and release; neither attach adopts or
    /// releases the other's.
    #[tokio::test]
    async fn registry_keeps_same_channel_uuid_apart_across_communities() {
        let dir = Arc::new(FakeDir::default());
        let registry = HuddleOwnerRegistry::new();
        let session = Uuid::new_v4();
        let other = CommunityId::from_uuid(Uuid::from_u128(0xBEEF));
        let mut other_lease = lease_for(session, 7);
        other_lease.0.community_id = other;

        let ours = registry.attach(Arc::clone(&dir), lease_for(session, 7));
        let theirs = registry.attach(Arc::clone(&dir), other_lease);
        ours.cancel();
        assert!(!theirs.is_cancelled(), "loss must stay in its community");
        assert!(!registry.owns_generation(community(), session, 7));
        assert!(registry.owns_generation(other, session, 7));

        registry.release(community(), session, 7);
        assert!(!registry.has_entry(community(), session));
        assert!(registry.has_entry(other, session));
        // One release for the lease we let go. The other community's renewer
        // would add a second if it had been cancelled.
        await_release_calls(&dir, 1).await;
        assert!(registry.drain(other, session, 7));
        await_release_calls(&dir, 2).await;
    }

    // ── Non-owner teardown reader: wire signal → HuddleTeardownCause ──────────
    //
    // Drive `read_teardown_cause` over the in-memory stream pair: the "owner"
    // half writes a terminal signal, and the "client" half's reader must
    // classify it. Every arm of `GoodbyeReason` plus a bare stream close.

    /// Send a `Goodbye(reason)` from the owner half and assert the reader maps
    /// it to `expected`.
    async fn assert_goodbye_maps(reason: GoodbyeReason, expected: HuddleTeardownCause) {
        let fenced = fenced_owned_by(rt(2), Uuid::new_v4());
        let (mut owner, mut client) = stream_pair();
        owner
            .send_frame(MeshStreamFrame::Goodbye { fenced, reason })
            .await
            .unwrap();
        assert_eq!(read_teardown_cause(&mut client).await, expected);
    }

    #[tokio::test]
    async fn reader_maps_stale_generation_to_owner_lost() {
        assert_goodbye_maps(
            GoodbyeReason::StaleGeneration,
            HuddleTeardownCause::OwnerLost,
        )
        .await;
    }

    #[tokio::test]
    async fn reader_maps_draining_to_owner_draining() {
        assert_goodbye_maps(GoodbyeReason::Draining, HuddleTeardownCause::OwnerDraining).await;
    }

    #[tokio::test]
    async fn reader_maps_session_ended_to_ordinary_disconnect() {
        assert_goodbye_maps(
            GoodbyeReason::SessionEnded,
            HuddleTeardownCause::SessionEnded,
        )
        .await;
    }

    #[tokio::test]
    async fn reader_maps_bare_stream_close_to_stream_closed() {
        let (owner, mut client) = stream_pair();
        // Owner pod dies mid-flight: the send half drops with no Goodbye, so the
        // client's recv sees a clean close.
        drop(owner);
        assert_eq!(
            read_teardown_cause(&mut client).await,
            HuddleTeardownCause::StreamClosed
        );
    }

    #[tokio::test]
    async fn reader_skips_non_terminal_frames_then_tears_down() {
        // A future owner→client roster delta (a `Data` frame) must NOT be read
        // as teardown; the reader keeps going and returns on the later Goodbye.
        let fenced = fenced_owned_by(rt(2), Uuid::new_v4());
        let (mut owner, mut client) = stream_pair();
        owner
            .send_frame(MeshStreamFrame::Data {
                fenced,
                payload: vec![0xAB, 0xCD],
            })
            .await
            .unwrap();
        owner
            .send_frame(MeshStreamFrame::Goodbye {
                fenced,
                reason: GoodbyeReason::StaleGeneration,
            })
            .await
            .unwrap();
        assert_eq!(
            read_teardown_cause(&mut client).await,
            HuddleTeardownCause::OwnerLost
        );
    }

    /// The client-initiated clean close emits `UnregisterPeer` then
    /// `Goodbye(SessionEnded)` on the owner's control stream, in that order.
    #[tokio::test]
    async fn clean_close_sends_unregister_then_goodbye() {
        let fenced = fenced_owned_by(rt(2), Uuid::new_v4());
        let (mut owner, mut client) = stream_pair();
        send_clean_close(&mut client, fenced, "client-a").await;

        match owner.recv_frame().await.unwrap().unwrap() {
            MeshStreamFrame::Data { payload, .. } => assert_eq!(
                decode_control(&payload).unwrap(),
                HuddleControlMsg::UnregisterPeer {
                    pubkey: "client-a".into()
                }
            ),
            other => panic!("expected UnregisterPeer Data, got {other:?}"),
        }
        match owner.recv_frame().await.unwrap().unwrap() {
            MeshStreamFrame::Goodbye { reason, .. } => {
                assert_eq!(reason, GoodbyeReason::SessionEnded)
            }
            other => panic!("expected Goodbye(SessionEnded), got {other:?}"),
        }
    }

    /// Fix 7 / F7b: `HuddleOwnerRegistry::release` is generation-fenced.
    ///
    /// When a pending peer fails and the room becomes empty,
    /// `commit_participant_join`'s error paths call
    /// `mesh.owners.release(channel_id, generation)`.  A stale call with
    /// an older generation must NOT cancel the renewer, so a newer epoch that
    /// a re-acquire installed after room-empty is not torn down.  A call with
    /// the correct generation MUST cancel the renewer (releasing the lease
    /// cleanly) and remove the entry.
    ///
    /// ## Mutation oracle
    ///
    /// A) Remove the `entry.generation <= generation` guard from
    ///    `HuddleOwnerRegistry::release` → the stale-generation call cancels
    ///    the entry → `registry.entries.get(&(community(), session_id_1)).is_some()` panics
    ///    (entry removed by the wrong caller).
    ///
    /// B) Replace the `release` body with a no-op → the correct-generation
    ///    call has no effect → `registry.entries.get(&(community(), session_id_2)).is_none()`
    ///    panics (entry still present after correct release).
    #[tokio::test]
    async fn f7b_owner_registry_release_is_generation_fenced() {
        let registry = HuddleOwnerRegistry::new();

        let session_id_1 = Uuid::new_v4();
        let session_id_2 = Uuid::new_v4();

        // ── Install entry 1 (generation 10) ──────────────────────────────────
        let dir_1 = Arc::new(FakeDir::with_renew_script(
            [HuddleRenewOutcome::Renewed(lease_for(session_id_1, 10))],
            HuddleReleaseOutcome::Released,
        ));
        let lease_1 = lease_for(session_id_1, 10);
        let _signals_1 = registry.attach_signals(dir_1, lease_1);

        // ── Install entry 2 (generation 5) ───────────────────────────────────
        let dir_2 = Arc::new(FakeDir::with_renew_script(
            [HuddleRenewOutcome::Renewed(lease_for(session_id_2, 5))],
            HuddleReleaseOutcome::Released,
        ));
        let lease_2 = lease_for(session_id_2, 5);
        let _signals_2 = registry.attach_signals(dir_2, lease_2);

        assert_eq!(registry.entries.len(), 2, "both entries installed");

        // ── Stale release: wrong generation for session_1 ────────────────────
        registry.release(community(), session_id_1, 9); // older generation — must be a no-op
        assert!(
            registry.entries.get(&(community(), session_id_1)).is_some(),
            "F7b: release with wrong generation must NOT remove the entry; \
             stale teardown tore down a live epoch\n\
             Mutation oracle A: remove the generation guard from `release` → panics"
        );

        // ── Correct release: right generation for session_2 ──────────────────
        registry.release(community(), session_id_2, 5);
        tokio::task::yield_now().await; // let spawned renewer see cancellation
        assert!(
            registry.entries.get(&(community(), session_id_2)).is_none(),
            "F7b: release with correct generation must remove the entry\n\
             Mutation oracle B: no-op `release` body → entry stays → panics"
        );

        // ── session_1's entry must be unaffected ─────────────────────────────
        assert!(
            registry.entries.get(&(community(), session_id_1)).is_some(),
            "F7b: releasing session_2 must not affect session_1's entry"
        );

        // Cleanup
        registry.release(community(), session_id_1, 10);
    }

    // ── Fix-B witness: CommitConfirmed arm in serve_control_loop ─────────────
    //
    // RegisterPeer places the ingress peer in `pending_registered`. When the
    // ingress sends `CommitConfirmed`, `serve_control_loop` must:
    //   1. Call `room.commit_peer(peer_id)` — marks committed, bumps revision,
    //      fires the roster delta.
    //   2. Call `room.broadcast_control(joined)` — fans out the `joined` JSON
    //      to all local committed peers.
    //
    // This test drives the full `accept_inbound` path: RegisterPeer → pending →
    // CommitConfirmed → commit_peer → broadcast. An owner-local Alice observer
    // receives the `joined` broadcast and the delta channel sees exactly one
    // event with a revision strictly greater than the pre-admission snapshot.
    //
    // ## Mutation oracle
    //
    // A) Comment out `room.commit_peer(peer_id)` in the `CommitConfirmed` arm
    //    of `serve_control_loop` (join.rs) → delta never fires → `delta_rx.recv()`
    //    on a timeout returns None → assertion panics.
    // B) Comment out `room.broadcast_control(joined)` in the same arm →
    //    Alice's `ctrl_rx.recv()` returns None (timeout) → assertion panics.
    //
    // No Postgres required; uses the in-memory `stream_pair()` transport.
    #[tokio::test]
    async fn fix_b_commit_confirmed_arm_commits_peer_and_broadcasts_joined() {
        let owner_rt = rt(1);
        let from = rt(2);
        let session_id = Uuid::new_v4();
        let fenced = fenced_owned_by(owner_rt, session_id);
        let rooms = Arc::new(AudioRoomManager::new());

        // Alice: owner-local committed peer; subscribes to both the roster delta
        // channel and her own ctrl channel to receive the broadcast.
        let room = rooms.get_or_create(community(), session_id);
        let (alice_id, _, _, _, mut alice_ctrl_rx, _) = room.add_peer("alice".into(), 2).unwrap();
        room.mark_committed(alice_id);
        // Subscribe to roster deltas AFTER alice's join to start clean.
        let mut delta_rx = room.subscribe_roster();
        let _ = delta_rx.try_recv(); // drain alice's own join delta

        let pre_bob_revision = room.roster_snapshot().revision;

        let acceptor = HuddleControlAcceptor::new(
            Arc::clone(&rooms),
            Arc::new(NullTransport) as Arc<dyn RelayPeerTransport>,
            Arc::new(FakeDir::default().with_live_fence(fenced)),
            owner_rt,
            owners_with_live_entry(&rooms, fenced),
        );

        let (owner_stream, mut client) = stream_pair();
        let hello = huddle_hello(from, fenced);
        let served =
            tokio::spawn(async move { acceptor.accept_inbound(from, hello, owner_stream).await });

        // RegisterPeer: puts bob in pending_registered, returns PeerRegistered.
        client
            .send_frame(MeshStreamFrame::Data {
                fenced,
                payload: encode_control(&HuddleControlMsg::RegisterPeerCommitPhase {
                    community_id: *community().as_uuid(),
                    pubkey: "bob".into(),
                    protocol_version: 2,
                })
                .unwrap(),
            })
            .await
            .unwrap();
        let registered = client.recv_frame().await.unwrap().unwrap();
        assert!(
            matches!(registered, MeshStreamFrame::Data { .. }),
            "expected PeerRegistered reply"
        );

        // No delta before CommitConfirmed — pending slot must not publish.
        assert!(
            delta_rx.try_recv().is_err(),
            "Fix-B CommitConfirmed: pending RegisterPeer must not fire a roster delta"
        );

        // CommitConfirmed: triggers commit_peer + broadcast_control in the arm.
        client
            .send_frame(MeshStreamFrame::Data {
                fenced,
                payload: encode_control(&HuddleControlMsg::CommitConfirmed {
                    pubkey: "bob".into(),
                })
                .unwrap(),
            })
            .await
            .unwrap();

        // Alice's ctrl channel receives the joined broadcast.
        let ctrl_msg = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            alice_ctrl_rx.recv(),
        )
        .await
        .expect(
            "Fix-B CommitConfirmed: alice ctrl_rx must receive joined broadcast within 2s\n\
             Mutation oracle B: comment out broadcast_control in CommitConfirmed arm → timeout → RED",
        )
        .expect("Fix-B CommitConfirmed: alice ctrl channel closed");
        let crate::audio::room::PeerCtrl::Json(joined_json) = ctrl_msg else {
            panic!("Fix-B CommitConfirmed: expected Json ctrl message, got Close");
        };
        let joined: serde_json::Value = serde_json::from_str(&joined_json).unwrap();
        assert_eq!(
            joined["type"], "joined",
            "Fix-B CommitConfirmed: broadcast must be a joined message"
        );
        assert_eq!(
            joined["pubkey"], "bob",
            "Fix-B CommitConfirmed: broadcast must name the committed peer"
        );

        // Roster delta channel fires once with a strictly increasing revision.
        let delta = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            delta_rx.recv().await
        })
        .await
        .expect(
            "Fix-B CommitConfirmed: roster delta must arrive within 2s\n\
             Mutation oracle A: comment out commit_peer in CommitConfirmed arm → no delta → \
             timeout → RED",
        )
        .unwrap_or_else(|e| panic!("Fix-B CommitConfirmed: delta channel error: {e:?}"));
        assert!(
            delta.revision > pre_bob_revision,
            "Fix-B CommitConfirmed: delta revision ({}) must be > pre-admission revision ({})",
            delta.revision,
            pre_bob_revision
        );
        assert_eq!(
            delta.joined.as_ref().map(|p| p.pubkey.as_str()),
            Some("bob"),
            "Fix-B CommitConfirmed: delta must be a joined event for bob"
        );

        // Exactly one delta (no spurious extra).
        assert!(
            delta_rx.try_recv().is_err(),
            "Fix-B CommitConfirmed: exactly one delta must fire from commit_peer"
        );

        client.finish().unwrap();
        drop(client);
        served.await.unwrap().unwrap();
    }

    // ── Mixed-version wire compatibility (pre-commit-phase pods) ─────────────

    fn base_entry(pubkey: &str, peer_index: u8) -> base_wire::RosterEntry {
        base_wire::RosterEntry {
            pubkey: pubkey.into(),
            peer_index,
            epoch: 3,
        }
    }

    fn live_entry(pubkey: &str, peer_index: u8) -> RosterEntry {
        RosterEntry {
            pubkey: pubkey.into(),
            peer_index,
            epoch: 3,
        }
    }

    /// Every variant and rejection alternative a pre-commit-phase pod knows
    /// encodes to identical bytes in this build, so neither side misreads the
    /// other. Appending variants must never shift an earlier index.
    #[test]
    fn shared_control_variants_are_byte_identical_to_base_wire() {
        use base_wire as b;
        let community_id = Uuid::from_u128(0xABCD);
        let rejections = [
            (b::RegisterRejection::RoomFull, RegisterRejection::RoomFull),
            (
                b::RegisterRejection::RoomEnded,
                RegisterRejection::RoomEnded,
            ),
            (
                b::RegisterRejection::VersionMismatch {
                    pinned: 2,
                    requested: 1,
                },
                RegisterRejection::VersionMismatch {
                    pinned: 2,
                    requested: 1,
                },
            ),
            (
                b::RegisterRejection::Fenced(b::FenceRejection::StaleGeneration),
                RegisterRejection::Fenced(FenceRejection::StaleGeneration),
            ),
            (
                b::RegisterRejection::Fenced(b::FenceRejection::NoActiveLease),
                RegisterRejection::Fenced(FenceRejection::NoActiveLease),
            ),
            (
                b::RegisterRejection::Fenced(b::FenceRejection::OwnerMismatch),
                RegisterRejection::Fenced(FenceRejection::OwnerMismatch),
            ),
            (
                b::RegisterRejection::Fenced(b::FenceRejection::FutureGeneration),
                RegisterRejection::Fenced(FenceRejection::FutureGeneration),
            ),
        ];
        let mut pairs = vec![
            (
                b::HuddleControlMsg::RegisterPeer {
                    community_id,
                    pubkey: "bob".into(),
                    protocol_version: 2,
                },
                HuddleControlMsg::RegisterPeer {
                    community_id,
                    pubkey: "bob".into(),
                    protocol_version: 2,
                },
            ),
            (
                b::HuddleControlMsg::PeerRegistered {
                    pubkey: "bob".into(),
                    peer_index: 1,
                    epoch: 3,
                    roster: b::RosterSnapshot {
                        revision: 9,
                        peers: vec![base_entry("alice", 0), base_entry("bob", 1)],
                    },
                },
                HuddleControlMsg::PeerRegistered {
                    pubkey: "bob".into(),
                    peer_index: 1,
                    epoch: 3,
                    roster: RosterSnapshot {
                        revision: 9,
                        peers: vec![live_entry("alice", 0), live_entry("bob", 1)],
                    },
                },
            ),
            (
                b::HuddleControlMsg::RosterSnapshot {
                    revision: 4,
                    peers: vec![base_entry("alice", 0)],
                },
                HuddleControlMsg::RosterSnapshot {
                    revision: 4,
                    peers: vec![live_entry("alice", 0)],
                },
            ),
            (
                b::HuddleControlMsg::RosterDelta {
                    revision: 5,
                    joined: Some(base_entry("carol", 2)),
                    left: Some(base_entry("dave", 3)),
                },
                HuddleControlMsg::RosterDelta {
                    revision: 5,
                    joined: Some(live_entry("carol", 2)),
                    left: Some(live_entry("dave", 3)),
                },
            ),
            (
                b::HuddleControlMsg::RosterResync,
                HuddleControlMsg::RosterResync,
            ),
            (
                b::HuddleControlMsg::UnregisterPeer {
                    pubkey: "bob".into(),
                },
                HuddleControlMsg::UnregisterPeer {
                    pubkey: "bob".into(),
                },
            ),
        ];
        pairs.extend(rejections.into_iter().map(|(base, live)| {
            (
                b::HuddleControlMsg::RegisterRejected {
                    pubkey: "bob".into(),
                    reason: base,
                },
                HuddleControlMsg::RegisterRejected {
                    pubkey: "bob".into(),
                    reason: live,
                },
            )
        }));
        for (base, live) in pairs {
            let bytes = encode_control(&live).unwrap();
            assert_eq!(b::encode(&base), bytes, "wire layout diverged for {live:?}");
            assert_eq!(decode_control(&bytes).unwrap(), live);
            assert_eq!(b::decode(&bytes).unwrap(), base);
        }
    }

    /// Transport whose single `open_session_stream` hands out a pre-built
    /// client half (the owner half is served by the test), recording the Hello.
    struct PairTransport(Mutex<Option<MeshStream>>);
    impl RelayPeerTransport for PairTransport {
        fn send_datagram(&self, _to: RuntimeId, _d: MeshDatagram) -> Result<(), MeshError> {
            Ok(())
        }
        fn open_session_stream(
            &self,
            _to: RuntimeId,
            _hello: StreamHello,
        ) -> BoxFuture<'_, Result<MeshStream, MeshError>> {
            let stream = self.0.lock().unwrap().take();
            Box::pin(async move { stream.ok_or_else(|| MeshError::Transport("used".into())) })
        }
        fn set_inbound(&self, _handler: Box<dyn buzz_relay_mesh::InboundHandler>) {}
    }

    /// Owner room with a committed local observer (Alice). Returns the room,
    /// her control receiver and a roster-delta subscription taken after her
    /// own join so only later deltas are observed.
    fn owner_room_with_observer(
        rooms: &AudioRoomManager,
        session_id: Uuid,
    ) -> (
        Arc<Room>,
        tokio::sync::mpsc::Receiver<crate::audio::room::PeerCtrl>,
        tokio::sync::broadcast::Receiver<RoomRosterDelta>,
    ) {
        let room = rooms.get_or_create(community(), session_id);
        let (alice_id, _, _, _, alice_ctrl_rx, _) = room.add_peer("alice".into(), 2).unwrap();
        room.mark_committed(alice_id);
        let delta_rx = room.subscribe_roster();
        (room, alice_ctrl_rx, delta_rx)
    }

    fn spawn_owner(
        rooms: &Arc<AudioRoomManager>,
        owner_rt: RuntimeId,
        from: RuntimeId,
        fenced: FencedHeader,
        owner_stream: MeshStream,
    ) -> JoinHandle<Result<(), MeshError>> {
        let acceptor = HuddleControlAcceptor::new(
            Arc::clone(rooms),
            Arc::new(NullTransport) as Arc<dyn RelayPeerTransport>,
            Arc::new(FakeDir::default().with_live_fence(fenced)),
            owner_rt,
            owners_with_live_entry(rooms, fenced),
        );
        let hello = huddle_hello(from, fenced);
        tokio::spawn(async move { acceptor.accept_inbound(from, hello, owner_stream).await })
    }

    fn joined_controls(
        rx: &mut tokio::sync::mpsc::Receiver<crate::audio::room::PeerCtrl>,
    ) -> Vec<String> {
        std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|c| match c {
                crate::audio::room::PeerCtrl::Json(j) => {
                    let v: serde_json::Value = serde_json::from_str(&j).unwrap();
                    (v["type"] == "joined").then(|| v["pubkey"].as_str().unwrap().to_string())
                }
                crate::audio::room::PeerCtrl::Close => None,
            })
            .collect()
    }

    async fn settle() {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    /// C1: this build's ingress, facing a pre-commit-phase owner (no
    /// capability record), sends only frames the base decoder understands and
    /// latches legacy mode, so it never owes a `CommitConfirmed`.
    #[tokio::test]
    async fn c1_new_ingress_speaks_base_wire_to_legacy_owner() {
        let owner_rt = rt(1);
        let session_id = Uuid::new_v4();
        let fenced = fenced_owned_by(owner_rt, session_id);
        let membership = buzz_relay_mesh::MeshMembership::new(buzz_relay_mesh::GossipRecord::new(
            rt(2),
            vec![],
            1,
        ));
        let mut base_owner_record = buzz_relay_mesh::GossipRecord::new(owner_rt, vec![], 1);
        base_owner_record.capabilities = vec!["huddle-control".into()];
        membership.apply_gossip_record(base_owner_record);

        let (mut owner, client) = stream_pair();
        let base_owner = tokio::spawn(async move {
            let MeshStreamFrame::Data { payload, .. } = owner.recv_frame().await.unwrap().unwrap()
            else {
                panic!("expected a registration frame");
            };
            let register = base_wire::decode(&payload)
                .unwrap_or_else(|e| panic!("base owner cannot decode registration: {e}"));
            let base_wire::HuddleControlMsg::RegisterPeer { pubkey, .. } = register else {
                panic!("expected RegisterPeer, got {register:?}");
            };
            let reply = base_wire::HuddleControlMsg::PeerRegistered {
                pubkey: pubkey.clone(),
                peer_index: 1,
                epoch: 0,
                roster: base_wire::RosterSnapshot {
                    revision: 2,
                    peers: vec![base_entry(&pubkey, 1)],
                },
            };
            owner
                .send_frame(MeshStreamFrame::Data {
                    fenced,
                    payload: base_wire::encode(&reply),
                })
                .await
                .unwrap();
            // Every later frame must also be base-decodable.
            while let Some(frame) = owner.recv_frame().await.unwrap() {
                if let MeshStreamFrame::Data { payload, .. } = frame {
                    base_wire::decode(&payload)
                        .unwrap_or_else(|e| panic!("base owner cannot decode frame: {e}"));
                }
            }
        });

        let (session, mut stream) = dial_remote_owner(
            Arc::new(PairTransport(Mutex::new(Some(client)))),
            rt(2),
            owner_rt,
            fenced,
            community(),
            "bob".into(),
            2,
            &membership,
        )
        .await
        .unwrap();
        assert!(
            !session.commit_phase(),
            "legacy owner must latch legacy mode"
        );
        assert_eq!(session.peer_index(), 1);
        send_clean_close(&mut stream, fenced, "bob").await;
        drop(stream);
        base_owner.await.unwrap();
    }

    /// C2: a pre-commit-phase ingress (base `RegisterPeer`, never confirms)
    /// against this build's owner is published exactly once, at registration,
    /// and every reply is base-decodable.
    #[tokio::test]
    async fn c2_base_ingress_register_publishes_once_on_new_owner() {
        let (owner_rt, from, session_id) = (rt(1), rt(2), Uuid::new_v4());
        let fenced = fenced_owned_by(owner_rt, session_id);
        let rooms = Arc::new(AudioRoomManager::new());
        let (room, mut alice_ctrl_rx, mut delta_rx) = owner_room_with_observer(&rooms, session_id);
        let before = room.roster_snapshot().revision;
        let (owner_stream, mut client) = stream_pair();
        let served = spawn_owner(&rooms, owner_rt, from, fenced, owner_stream);

        client
            .send_frame(MeshStreamFrame::Data {
                fenced,
                payload: base_wire::encode(&base_wire::HuddleControlMsg::RegisterPeer {
                    community_id: *community().as_uuid(),
                    pubkey: "bob".into(),
                    protocol_version: 2,
                }),
            })
            .await
            .unwrap();
        let MeshStreamFrame::Data { payload, .. } = client.recv_frame().await.unwrap().unwrap()
        else {
            panic!("expected PeerRegistered");
        };
        let reply = base_wire::decode(&payload).expect("reply must be base-decodable");
        let base_wire::HuddleControlMsg::PeerRegistered { roster, .. } = reply else {
            panic!("expected PeerRegistered, got {reply:?}");
        };
        assert!(
            roster.peers.iter().any(|p| p.pubkey == "bob"),
            "legacy reply snapshot must already include Bob"
        );
        settle().await;

        assert!(room
            .roster_snapshot()
            .peers
            .iter()
            .any(|p| p.pubkey == "bob"));
        assert_eq!(
            room.roster_snapshot().revision,
            before + 1,
            "exactly one revision bump"
        );
        let deltas: Vec<_> = std::iter::from_fn(|| delta_rx.try_recv().ok()).collect();
        assert_eq!(deltas.len(), 1, "exactly one joined delta; got {deltas:?}");
        assert_eq!(
            deltas[0].joined.as_ref().map(|p| p.pubkey.as_str()),
            Some("bob")
        );
        assert_eq!(joined_controls(&mut alice_ctrl_rx), vec!["bob".to_string()]);

        // The owner's forwarded delta stream stays base-decodable too.
        client.finish().unwrap();
        drop(client);
        served.await.unwrap().unwrap();
    }

    /// C3: with a real `MeshMembership` holding this build's advertised
    /// `capabilities()`, the ingress picks commit-phase mode; the owner holds
    /// Bob back until the confirm, then publishes exactly once.
    #[tokio::test]
    async fn c3_capable_owner_record_selects_commit_phase_hold_back() {
        let (owner_rt, from, session_id) = (rt(1), rt(2), Uuid::new_v4());
        let fenced = fenced_owned_by(owner_rt, session_id);
        let membership = buzz_relay_mesh::MeshMembership::new(buzz_relay_mesh::GossipRecord::new(
            from,
            vec![],
            1,
        ));
        let mut owner_record = buzz_relay_mesh::GossipRecord::new(owner_rt, vec![], 1);
        owner_record.capabilities = crate::mesh_boot::capabilities();
        membership.apply_gossip_record(owner_record);

        let rooms = Arc::new(AudioRoomManager::new());
        let (room, mut alice_ctrl_rx, mut delta_rx) = owner_room_with_observer(&rooms, session_id);
        let (owner_stream, client) = stream_pair();
        let served = spawn_owner(&rooms, owner_rt, from, fenced, owner_stream);

        let (session, mut stream) = dial_remote_owner(
            Arc::new(PairTransport(Mutex::new(Some(client)))),
            from,
            owner_rt,
            fenced,
            community(),
            "bob".into(),
            2,
            &membership,
        )
        .await
        .unwrap();
        // Checkpoint: registration completed (PeerRegistered received), no
        // confirm sent yet.
        settle().await;
        assert!(
            !room
                .roster_snapshot()
                .peers
                .iter()
                .any(|p| p.pubkey == "bob"),
            "capable owner must hold Bob back until CommitConfirmed"
        );
        assert!(delta_rx.try_recv().is_err(), "no delta before confirm");
        assert!(joined_controls(&mut alice_ctrl_rx).is_empty());
        assert!(session.commit_phase());

        stream
            .send_frame(MeshStreamFrame::Data {
                fenced,
                payload: encode_control(&HuddleControlMsg::CommitConfirmed {
                    pubkey: "bob".into(),
                })
                .unwrap(),
            })
            .await
            .unwrap();
        let delta = tokio::time::timeout(Duration::from_secs(2), delta_rx.recv())
            .await
            .expect("confirm must publish")
            .unwrap();
        assert_eq!(
            delta.joined.as_ref().map(|p| p.pubkey.as_str()),
            Some("bob")
        );
        settle().await;
        assert!(delta_rx.try_recv().is_err(), "exactly one delta");
        assert_eq!(joined_controls(&mut alice_ctrl_rx), vec!["bob".to_string()]);

        stream.finish().unwrap();
        drop(stream);
        served.await.unwrap().unwrap();
    }

    /// Transport whose `open_session_stream` installs the capable owner record
    /// (production `capabilities()`) during acquisition, before it returns —
    /// the ordering a real dial has when gossip lands mid-connect.
    struct RecordOnOpenTransport {
        stream: Mutex<Option<MeshStream>>,
        membership: Arc<buzz_relay_mesh::MeshMembership>,
    }
    impl RelayPeerTransport for RecordOnOpenTransport {
        fn send_datagram(&self, _to: RuntimeId, _d: MeshDatagram) -> Result<(), MeshError> {
            Ok(())
        }
        fn open_session_stream(
            &self,
            to: RuntimeId,
            _hello: StreamHello,
        ) -> BoxFuture<'_, Result<MeshStream, MeshError>> {
            let mut record = buzz_relay_mesh::GossipRecord::new(to, vec![], 1);
            record.capabilities = crate::mesh_boot::capabilities();
            self.membership.apply_gossip_record(record);
            let stream = self.stream.lock().unwrap().take();
            Box::pin(async move { stream.ok_or_else(|| MeshError::Transport("used".into())) })
        }
        fn set_inbound(&self, _handler: Box<dyn buzz_relay_mesh::InboundHandler>) {}
    }

    /// Mode is chosen after stream acquisition: an owner record that appears
    /// while the stream opens still selects `RegisterPeerCommitPhase`, the
    /// session latches commit phase, the owner holds the peer back, and a close
    /// before confirm cleans up silently.
    #[tokio::test]
    async fn capability_record_installed_during_open_selects_commit_phase() {
        let (owner_rt, from, session_id) = (rt(1), rt(2), Uuid::new_v4());
        let fenced = fenced_owned_by(owner_rt, session_id);
        let membership = Arc::new(buzz_relay_mesh::MeshMembership::new(
            buzz_relay_mesh::GossipRecord::new(from, vec![], 1),
        ));
        assert!(
            !owner_supports_commit_phase(membership.as_ref(), owner_rt),
            "precondition: no owner record before the dial"
        );

        let rooms = Arc::new(AudioRoomManager::new());
        let (room, mut alice_ctrl_rx, mut delta_rx) = owner_room_with_observer(&rooms, session_id);
        let (mut owner_stream, client) = stream_pair();

        // Tap the registration frame before handing the stream to the owner.
        let (tap_tx, tap_rx) = tokio::sync::oneshot::channel();
        let (relay_owner, relay_client) = stream_pair();
        let served = spawn_owner(&rooms, owner_rt, from, fenced, relay_owner);
        let pump = tokio::spawn(async move {
            let mut relay_client = relay_client;
            let first = owner_stream.recv_frame().await.unwrap().unwrap();
            if let MeshStreamFrame::Data { payload, .. } = &first {
                let _ = tap_tx.send(decode_control(payload).unwrap());
            }
            relay_client.send_frame(first).await.unwrap();
            loop {
                tokio::select! {
                    f = owner_stream.recv_frame() => match f.unwrap() {
                        Some(f) => relay_client.send_frame(f).await.unwrap(),
                        None => { let _ = relay_client.finish(); break; }
                    },
                    f = relay_client.recv_frame() => match f.unwrap() {
                        Some(f) => owner_stream.send_frame(f).await.unwrap(),
                        None => break,
                    },
                }
            }
        });

        let transport = Arc::new(RecordOnOpenTransport {
            stream: Mutex::new(Some(client)),
            membership: Arc::clone(&membership),
        });
        let (session, stream) = dial_remote_owner(
            transport,
            from,
            owner_rt,
            fenced,
            community(),
            "bob".into(),
            2,
            membership.as_ref(),
        )
        .await
        .unwrap();

        let register = tap_rx.await.unwrap();
        assert!(
            matches!(register, HuddleControlMsg::RegisterPeerCommitPhase { .. }),
            "a record installed during open must select commit phase; sent {register:?}"
        );
        assert!(session.commit_phase(), "session must latch commit phase");
        settle().await;
        assert!(
            !room
                .roster_snapshot()
                .peers
                .iter()
                .any(|p| p.pubkey == "bob"),
            "owner must hold Bob back until CommitConfirmed"
        );
        assert!(delta_rx.try_recv().is_err(), "no publish before confirm");
        assert!(joined_controls(&mut alice_ctrl_rx).is_empty());

        // Close before confirm: the pending peer leaves no trace.
        drop(session);
        drop(stream);
        served.await.unwrap().unwrap();
        pump.await.unwrap();
        assert!(
            delta_rx.try_recv().is_err(),
            "precommit close must publish nothing"
        );
        assert!(
            alice_ctrl_rx.try_recv().is_err(),
            "precommit close must fan out neither joined nor left"
        );
        assert!(!room
            .roster_snapshot()
            .peers
            .iter()
            .any(|p| p.pubkey == "bob"));
    }

    /// A confirm never publishes twice: a repeat on a commit-phase stream and
    /// any confirm on a legacy stream (peer already published) change no
    /// revision and fire no delta.
    #[tokio::test]
    async fn duplicate_or_legacy_commit_confirmed_is_a_no_op() {
        for commit_phase in [true, false] {
            let (owner_rt, from, session_id) = (rt(1), rt(2), Uuid::new_v4());
            let fenced = fenced_owned_by(owner_rt, session_id);
            let rooms = Arc::new(AudioRoomManager::new());
            let (room, mut alice_ctrl_rx, mut delta_rx) =
                owner_room_with_observer(&rooms, session_id);
            let (owner_stream, mut client) = stream_pair();
            let served = spawn_owner(&rooms, owner_rt, from, fenced, owner_stream);
            let send = |msg: HuddleControlMsg| MeshStreamFrame::Data {
                fenced,
                payload: encode_control(&msg).unwrap(),
            };
            let register = if commit_phase {
                HuddleControlMsg::RegisterPeerCommitPhase {
                    community_id: *community().as_uuid(),
                    pubkey: "bob".into(),
                    protocol_version: 2,
                }
            } else {
                HuddleControlMsg::RegisterPeer {
                    community_id: *community().as_uuid(),
                    pubkey: "bob".into(),
                    protocol_version: 2,
                }
            };
            client.send_frame(send(register)).await.unwrap();
            client.recv_frame().await.unwrap().unwrap();
            let confirm = || HuddleControlMsg::CommitConfirmed {
                pubkey: "bob".into(),
            };
            client.send_frame(send(confirm())).await.unwrap();
            settle().await;
            let published = room.roster_snapshot().revision;
            let deltas = std::iter::from_fn(|| delta_rx.try_recv().ok()).count();
            assert_eq!(deltas, 1, "commit_phase={commit_phase}: one publication");
            assert_eq!(joined_controls(&mut alice_ctrl_rx).len(), 1);

            client.send_frame(send(confirm())).await.unwrap();
            settle().await;
            assert_eq!(
                room.roster_snapshot().revision,
                published,
                "commit_phase={commit_phase}: repeat confirm must not bump revision"
            );
            assert!(
                delta_rx.try_recv().is_err(),
                "commit_phase={commit_phase}: no extra delta"
            );
            assert!(joined_controls(&mut alice_ctrl_rx).is_empty());

            client.finish().unwrap();
            drop(client);
            served.await.unwrap().unwrap();
        }
    }

    /// `read_owner_control` withholds cross-pod `RosterSnapshot` frames and
    /// ends with `StreamClosed` when a virtual peer's grant read fails.
    #[tokio::test]
    async fn read_owner_control_fails_closed_on_db_error_for_virtual_roster() {
        let state = crate::state::tests::test_state_with_unreachable_database_url(
            "postgres://u@127.0.0.1:1/x",
        )
        .await;
        let control = crate::state::CommunityConnectionControl::new(
            tokio_util::sync::CancellationToken::new(),
        );
        control.set_proven_identity(
            vec![3; 32],
            Some(crate::nip_fi_core::NipFiSession::virtual_for_test(
                "urn:buzz:nip-fi:allowlist:https://a.example.org",
                None,
                7,
            )),
        );
        let community = buzz_core::CommunityId::from_uuid(Uuid::from_u128(7));
        let gate = crate::nip_fi_virtual_trust::AudioLiveGrant::new(&state, community, &control)
            .expect("virtual session is gated");

        let fenced = fenced_owned_by(rt(1), Uuid::new_v4());
        let (mut owner, mut client) = stream_pair();
        let (ctrl_tx, mut ctrl_rx) = tokio::sync::mpsc::channel(4);
        let reader = tokio::spawn(async move {
            read_owner_control(&mut client, fenced, 1, &ctrl_tx, Some(&gate)).await
        });

        owner
            .send_frame(MeshStreamFrame::Data {
                fenced,
                payload: encode_control(&HuddleControlMsg::RosterSnapshot {
                    revision: 2,
                    peers: vec![RosterEntry {
                        pubkey: "bob".into(),
                        peer_index: 1,
                        epoch: 0,
                    }],
                })
                .unwrap(),
            })
            .await
            .unwrap();

        let cause = tokio::time::timeout(std::time::Duration::from_secs(5), reader)
            .await
            .expect("reader returns on DB failure")
            .unwrap();
        assert_eq!(cause, HuddleTeardownCause::StreamClosed);
        assert!(
            ctrl_rx.try_recv().is_err(),
            "roster snapshot must not be delivered on DB failure"
        );
    }

    mod postgres_tests {
        use super::*;
        use buzz_db::nip_fi_virtual::NipFiAllowlistMutation::Applied;
        use buzz_db::CreateCommunityWithOwnerResult::Created;
        use buzz_db::Scope;

        /// After a missed disconnect notification, a revoked virtual ingress
        /// peer stops receiving cross-pod `RosterDelta` and `RosterSnapshot`
        /// updates from `read_owner_control` and closes as `AuthorizationDenied`.
        #[tokio::test]
        #[ignore = "requires Postgres"]
        async fn removed_virtual_grant_stops_cross_pod_owner_roster_updates() {
            let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
                .await
                .expect("connect test database");
            let state = crate::state::tests::test_state_with_database_pool(pool).await;
            let (owner, listener) = (
                nostr::Keys::generate().public_key(),
                nostr::Keys::generate().public_key(),
            );
            let host = format!("fi-join-roster-{}.example.org", Uuid::new_v4().simple());
            let issuer = format!("urn:buzz:nip-fi:allowlist:https://{host}");
            let Created(community) = state
                .db
                .create_community_with_owner(
                    Scope::Fleet,
                    &host,
                    &owner.to_hex(),
                    &nostr::Keys::generate(),
                )
                .await
                .expect("create community")
                .outcome
            else {
                panic!("community created");
            };
            let scope = Scope::Home(community.id);
            state
                .db
                .set_nip_fi_allowlist_enabled(scope.clone(), &host, true)
                .await
                .expect("enable allowlist");
            let now = chrono::Utc::now().timestamp() as u64;
            let edit = |id: u8, add: bool| {
                let (state, scope) = (Arc::clone(&state), scope.clone());
                async move {
                    let (_, outcome) = state
                        .db
                        .mutate_nip_fi_allowlist(
                            scope,
                            owner.as_bytes(),
                            listener.as_bytes(),
                            &[id; 32],
                            now,
                            add,
                        )
                        .await
                        .expect("allowlist edit");
                    assert!(matches!(outcome, Applied { .. }));
                }
            };
            edit(1, true).await;
            let generation = state
                .db
                .nip_fi_virtual_grant(scope.clone(), listener.as_bytes())
                .await
                .unwrap()
                .unwrap();

            let control = crate::state::CommunityConnectionControl::new(
                tokio_util::sync::CancellationToken::new(),
            );
            control.set_proven_identity(
                listener.to_bytes().to_vec(),
                Some(crate::nip_fi_core::NipFiSession::virtual_for_test(
                    &issuer, None, generation,
                )),
            );
            let gate =
                crate::nip_fi_virtual_trust::AudioLiveGrant::new(&state, community.id, &control)
                    .expect("virtual session is gated");

            let fenced = fenced_owned_by(rt(1), Uuid::new_v4());
            let (mut owner_stream, mut client_stream) = stream_pair();
            let (ctrl_tx, mut ctrl_rx) = tokio::sync::mpsc::channel(4);
            let gate_for_task = gate.clone();
            let reader = tokio::spawn(async move {
                read_owner_control(
                    &mut client_stream,
                    fenced,
                    1,
                    &ctrl_tx,
                    Some(&gate_for_task),
                )
                .await
            });

            // Granted: rev 2 delta arrives.
            owner_stream
                .send_frame(MeshStreamFrame::Data {
                    fenced,
                    payload: encode_control(&HuddleControlMsg::RosterDelta {
                        revision: 2,
                        joined: Some(RosterEntry {
                            pubkey: "before".into(),
                            peer_index: 2,
                            epoch: 0,
                        }),
                        left: None,
                    })
                    .unwrap(),
                })
                .await
                .unwrap();
            let first = tokio::time::timeout(std::time::Duration::from_secs(5), ctrl_rx.recv())
                .await
                .expect("granted delta arrives");
            assert!(matches!(
                first,
                Some(axum::extract::ws::Message::Text(t)) if t.contains("before")
            ));

            // Revoke grant in Postgres (no disconnect signal) and send rev 3 delta.
            edit(2, false).await;
            owner_stream
                .send_frame(MeshStreamFrame::Data {
                    fenced,
                    payload: encode_control(&HuddleControlMsg::RosterDelta {
                        revision: 3,
                        joined: Some(RosterEntry {
                            pubkey: "after".into(),
                            peer_index: 3,
                            epoch: 0,
                        }),
                        left: None,
                    })
                    .unwrap(),
                })
                .await
                .unwrap();
            let cause = tokio::time::timeout(std::time::Duration::from_secs(5), reader)
                .await
                .expect("reader exits on revocation")
                .unwrap();
            assert_eq!(cause, HuddleTeardownCause::SessionEnded);
            assert!(
                matches!(
                    ctrl_rx.try_recv(),
                    Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
                ),
                "revoked peer must not receive post-revocation cross-pod delta"
            );
            assert_eq!(
                *control.disconnect_reason().borrow(),
                Some(crate::state::CommunityDisconnectReason::AuthorizationDenied)
            );
            assert!(control.cancellation_token().is_cancelled());

            // Snapshot is equally gated after revocation.
            let snap_control = crate::state::CommunityConnectionControl::new(
                tokio_util::sync::CancellationToken::new(),
            );
            snap_control.set_proven_identity(
                listener.to_bytes().to_vec(),
                Some(crate::nip_fi_core::NipFiSession::virtual_for_test(
                    &issuer, None, generation,
                )),
            );
            let snap_gate = crate::nip_fi_virtual_trust::AudioLiveGrant::new(
                &state,
                community.id,
                &snap_control,
            )
            .expect("virtual session is gated");
            let (mut snap_owner, mut snap_client) = stream_pair();
            let (snap_tx, mut snap_rx) = tokio::sync::mpsc::channel(4);
            let snap_reader = tokio::spawn(async move {
                read_owner_control(&mut snap_client, fenced, 1, &snap_tx, Some(&snap_gate)).await
            });
            snap_owner
                .send_frame(MeshStreamFrame::Data {
                    fenced,
                    payload: encode_control(&HuddleControlMsg::RosterSnapshot {
                        revision: 5,
                        peers: vec![RosterEntry {
                            pubkey: "secret".into(),
                            peer_index: 4,
                            epoch: 0,
                        }],
                    })
                    .unwrap(),
                })
                .await
                .unwrap();
            let snap_cause = tokio::time::timeout(std::time::Duration::from_secs(5), snap_reader)
                .await
                .expect("snapshot reader exits on revocation")
                .unwrap();
            assert_eq!(snap_cause, HuddleTeardownCause::SessionEnded);
            assert!(matches!(
                snap_rx.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
            ));
            assert_eq!(
                *snap_control.disconnect_reason().borrow(),
                Some(crate::state::CommunityDisconnectReason::AuthorizationDenied)
            );
        }
    }
}
