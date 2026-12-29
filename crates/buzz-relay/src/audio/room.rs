//! Audio room: peer registry and frame fan-out.
//!
//! ```text
//! Client A → WS binary frame → Room::broadcast_frame → Client B, C, ...
//!                                                        (versioned peer prefix)
//! ```
//!
//! Frames are opaque Opus bytes — the relay never decodes audio. Protocol v3
//! adds the occupancy epoch after the peer index; v1/v2 keep their released
//! one-byte peer prefix. `try_send` is used throughout: real-time audio
//! tolerates drops, never queues.

use buzz_core::CommunityId;
use buzz_relay_mesh::FencedHeader;
use bytes::Bytes;
use dashmap::{mapref::entry::Entry, DashMap};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::{broadcast, mpsc};
use uuid::Uuid;

use super::join::HuddleOwnerRegistry;

/// A connected audio peer.
pub struct AudioPeer {
    /// Nostr pubkey hex.
    pub pubkey: String,
    /// Audio frames (binary Opus with peer_index prefix). Drops on full — real-time.
    pub audio_tx: mpsc::Sender<Bytes>,
    /// Control messages (joined/left/close JSON). Separate queue so control
    /// is never starved by audio backpressure.
    pub ctrl_tx: mpsc::Sender<PeerCtrl>,
    /// Stable 0-254 index assigned at join; prefixed onto relayed frames.
    pub peer_index: u8,
    /// Per-index reuse generation. Incremented each time this `peer_index` is
    /// (re)assigned to a new occupant, so a frame authored by a departed peer
    /// can be told apart from one authored by the peer that later reused the
    /// same index. Prefixed onto protocol-v3 relayed frames alongside
    /// `peer_index`.
    pub epoch: u8,
    /// Pinned wire version used to shape outbound relay prefixes without
    /// taking the admission mutex on the per-frame audio hot path.
    pub protocol_version: u8,
    /// True once the admission transaction has committed. Pending (pre-commit)
    /// peers are excluded from roster snapshots so a concurrent joiner cannot
    /// observe a peer that may later fail to commit.
    ///
    /// Set to `true` by [`Room::commit_peer`] (which also bumps the roster
    /// revision and fires the joined delta) or by [`Room::mark_committed`]
    /// (flag only, no delta — used in tests). [Fix 7: FI-TRACE-PENDING-PEER-LEAK]
    pub committed: bool,
}

/// Control message for a single peer (separate from audio frames).
pub enum PeerCtrl {
    /// JSON control message (joined/left/speakers).
    Json(String),
    /// Graceful shutdown signal.
    Close,
}

/// Audio channel capacity per peer: 8 frames = 160ms at 20ms/frame.
pub(crate) const AUDIO_CHANNEL_CAPACITY: usize = 8;
/// Control channel capacity per peer: 32 slots — must never drop joined/left
/// messages, which are state-bearing (they maintain the client's peer_index →
/// pubkey map). Sized generously: even 30 simultaneous join/leave events fit.
const CTRL_CHANNEL_CAPACITY: usize = 32;

/// Defense-in-depth cap on peers per room. A room with N peers generates
/// N×(N−1) frame copies per 20ms tick — 25 peers = 600 copies/tick, which
/// is reasonable. Routing identities rotate through a larger 255-value pool.
const MAX_PEERS_PER_ROOM: usize = 25;

/// One authoritative owner-roster entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RosterPeer {
    /// Nostr pubkey hex.
    pub pubkey: String,
    /// Owner-assigned media routing index.
    pub peer_index: u8,
    /// Per-index reuse generation for `peer_index` (see [`AudioPeer::epoch`]).
    /// Carried in roster snapshots/deltas so receivers can fence media frames
    /// authored by a prior occupant of the same index.
    pub epoch: u8,
}

/// A complete owner-roster snapshot at one monotonic revision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RosterSnapshot {
    /// Owner-monotonic roster revision.
    pub revision: u64,
    /// Complete participants at this revision.
    pub peers: Vec<RosterPeer>,
}

/// One ordered owner-roster mutation. Receivers that miss a revision must
/// replace local state from a fresh [`RosterSnapshot`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RosterDelta {
    /// Owner-monotonic roster revision.
    pub revision: u64,
    /// Newly admitted peer, when this is a join.
    pub joined: Option<RosterPeer>,
    /// Removed peer, when this is a leave.
    pub left: Option<RosterPeer>,
}

/// Successful local admission: peer ID, routing index, per-index epoch,
/// audio/control receivers, and the authoritative roster revision assigned to
/// the join.
pub type PeerAdmission = (
    Uuid,
    u8,
    u8,
    mpsc::Receiver<Bytes>,
    mpsc::Receiver<PeerCtrl>,
    u64,
);

/// Successful pending admission (pre-commit): peer ID, routing index,
/// per-index epoch, audio/control receivers, and the roster revision at the
/// time of pending insert (used as the `roster_revision` in the kind-48101
/// event content — informational snapshot, not the post-commit revision).
pub type PendingPeerAdmission = (
    Uuid,
    u8,
    u8,
    mpsc::Receiver<Bytes>,
    mpsc::Receiver<PeerCtrl>,
    u64, // snapshot revision at pending-insert time
);

/// Successful admission at an owner-assigned index: peer ID, per-index epoch,
/// audio/control receivers, and the roster revision. The routing index is
/// omitted because the caller supplied it.
pub type IndexedPeerAdmission = (
    Uuid,
    u8,
    mpsc::Receiver<Bytes>,
    mpsc::Receiver<PeerCtrl>,
    u64,
);

/// Successful pending admission at an owner-assigned index (pre-commit): peer
/// ID, per-index epoch, audio/control receivers, and the snapshot revision at
/// pending-insert time.
pub type PendingIndexedPeerAdmission = (
    Uuid,
    u8,
    mpsc::Receiver<Bytes>,
    mpsc::Receiver<PeerCtrl>,
    u64, // snapshot revision at pending-insert time
);

/// Reason a peer was refused entry to a room.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmissionError {
    /// The room has been ended (or is shutting down) and no longer admits peers.
    Ended,
    /// The room has hit its participant cap or the requested routing identity
    /// is already active.
    Full,
    /// The room is pinned to a different protocol version than the requested one.
    /// The caller should reply to the WS client with an `upgrade_required` error
    /// and the room's actual `pinned` version, then close the socket.
    VersionMismatch {
        /// Version the room is currently pinned to.
        pinned: u8,
        /// Version the joining client requested.
        requested: u8,
    },
}

/// Peer index allocator + room lifecycle gate.
///
/// The `ended` flag and peer admission are synchronized under the same mutex.
/// `add_peer` holds this lock across the ended check, index allocation, and
/// peer insert — so `mark_ended` (which also acquires this lock) is mutually
/// exclusive with peer admission. This closes the race between the last
/// peer's cleanup path and a concurrent joiner.
struct AdmissionGuard {
    /// Next routing identity to probe. Allocation rotates through the complete
    /// 0..=254 space so a recently departed identity is not immediately reused,
    /// while long-running rooms never consume a finite lifetime admission
    /// budget.
    next_candidate: u8,
    /// Routing identities held by currently connected peers. Owner-assigned
    /// mesh identities share this set with locally allocated identities.
    active_indices: HashSet<u8>,
    /// Per-index reuse generation. `next_epoch_for(idx)` returns the epoch to
    /// stamp on the next occupant of `idx` and advances the counter, so every
    /// (re)assignment of an index gets a distinct, monotonically increasing
    /// (mod 256) epoch. A frame carrying a stale epoch for its index was
    /// authored by a departed occupant and is fenced by receivers.
    index_epochs: HashMap<u8, u8>,
    ended: bool,
    /// Pinned huddle audio protocol version for this room.
    ///
    /// `None` until the first peer admits. The first admission pins the room
    /// to that version; subsequent peers MUST present the same version or
    /// they're rejected with `AdmissionError::VersionMismatch`. The relay
    /// forwards binary frames opaquely either way, so allowing a v1 client
    /// into a v2 room would silently corrupt v2 peers' decode (they'd see
    /// no header where one is expected, and vice versa).
    ///
    /// Pin is per-`Room`-instance and clears when the manager evicts the
    /// Room via [`AudioRoomManager::cleanup_if_empty`] — the next
    /// `get_or_create` for the same community-local channel then constructs a
    /// fresh `Room` with a fresh `AdmissionGuard` (and therefore `None` pin),
    /// so a new generation of joiners can negotiate a new version.
    /// A momentarily-empty-but-not-yet-cleaned-up Room keeps its pin so
    /// reconnecting peers don't accidentally renegotiate mid-call. See
    /// `version_pin_persists_across_peer_churn` for the test that pins
    /// this behavior.
    pinned_version: Option<u8>,
    roster_revision: u64,
}

impl AdmissionGuard {
    fn new() -> Self {
        Self {
            next_candidate: 0,
            active_indices: HashSet::new(),
            index_epochs: HashMap::new(),
            ended: false,
            pinned_version: None,
            roster_revision: 0,
        }
    }

    fn alloc(&mut self) -> Option<(u8, u8)> {
        for _ in 0..255 {
            let idx = self.next_candidate;
            self.next_candidate = if idx == 254 { 0 } else { idx + 1 };
            if self.active_indices.insert(idx) {
                return Some((idx, self.next_epoch_for(idx)));
            }
        }
        None
    }

    /// Epoch to stamp on the next occupant of `idx`, advancing the per-index
    /// counter. The first occupant of an index gets epoch 0; each later reuse
    /// increments (wrapping at 256, which is astronomically larger than the
    /// number of in-flight frames a stale occupant could have queued).
    fn next_epoch_for(&mut self, idx: u8) -> u8 {
        let slot = self.index_epochs.entry(idx).or_insert(0);
        let epoch = *slot;
        *slot = slot.wrapping_add(1);
        epoch
    }
}

/// Persist a committed room's ending before releasing its admission gate.
#[async_trait::async_trait]
pub(crate) trait RoomEndHandler: Send + Sync {
    async fn finish(&self, room: &Room, participant: Option<&str>) -> bool;
}

/// A single audio room for one channel.
pub struct Room {
    /// Community this room belongs to.
    pub community_id: CommunityId,
    /// Channel UUID this room belongs to.
    pub channel_id: Uuid,
    /// Connected peers keyed by peer UUID.
    pub peers: DashMap<Uuid, AudioPeer>,
    /// Admission gate: index allocator + ended flag under one lock.
    guard: std::sync::Mutex<AdmissionGuard>,
    /// Ordered authoritative roster mutations. Lag is recoverable from
    /// [`Self::roster_snapshot`], so the owner never blocks admission.
    roster_tx: broadcast::Sender<RosterDelta>,
    pub(crate) end_handler: std::sync::OnceLock<Arc<dyn RoomEndHandler>>,
    /// Owner and generation of the newest cross-pod registration that passed
    /// validation. See [`Self::is_admitted_fence`].
    admitted_fence: std::sync::Mutex<Option<FencedHeader>>,
    /// Registry and generation this pod owns the room under, once a local join
    /// has resolved it. See [`Self::set_owner`].
    owner: std::sync::Mutex<Option<(Arc<HuddleOwnerRegistry>, u64)>>,
}

impl Room {
    /// Create an empty room for the given community-local channel.
    pub fn new(community_id: CommunityId, channel_id: Uuid) -> Self {
        let (roster_tx, _) = broadcast::channel(64);
        Self {
            community_id,
            channel_id,
            peers: DashMap::new(),
            guard: std::sync::Mutex::new(AdmissionGuard::new()),
            roster_tx,
            end_handler: std::sync::OnceLock::new(),
            admitted_fence: std::sync::Mutex::new(None),
            owner: std::sync::Mutex::new(None),
        }
    }

    /// Record that this pod owns the room under `generation`. Whichever
    /// connection removes the room then releases that owner entry with it, also
    /// one that joined before this pod became the owner. An older generation
    /// cannot replace a newer one.
    pub(crate) fn set_owner(&self, owners: &Arc<HuddleOwnerRegistry>, generation: u64) {
        if let Ok(mut owner) = self.owner.lock() {
            if owner
                .as_ref()
                .is_none_or(|(_, current)| *current <= generation)
            {
                *owner = Some((Arc::clone(owners), generation));
            }
        }
    }

    /// The newest generation this pod has owned the room under. Known from the
    /// owner join's slot on, before that join commits.
    pub(crate) fn owner_generation(&self) -> Option<u64> {
        let owner = self.owner.lock().ok()?;
        owner.as_ref().map(|(_, generation)| *generation)
    }

    fn release_owner(&self) {
        if let Ok(mut owner) = self.owner.lock() {
            if let Some((owners, generation)) = owner.take() {
                owners.release(self.community_id, self.channel_id, generation);
            }
        }
    }

    /// Close an empty room for good, so that a remote registration still holding
    /// it cannot take a slot after its removal. Returns `false` if a peer is
    /// left, or if a finalizer is still ending the room and this is not its
    /// caller (`finalized`).
    fn close_if_empty(&self, finalized: bool) -> bool {
        let Ok(mut g) = self.guard.lock() else {
            return false;
        };
        let finalizing = g.ended && self.end_handler.get().is_some() && !finalized;
        if finalizing || !self.peers.is_empty() {
            return false;
        }
        g.ended = true;
        true
    }

    /// Take a peer out and free its index for a later allocator rotation.
    fn take_peer(&self, g: &mut AdmissionGuard, peer_id: Uuid) -> Option<AudioPeer> {
        let (_, peer) = self.peers.remove(&peer_id)?;
        g.active_indices.remove(&peer.peer_index);
        Some(peer)
    }

    /// Announce that a published peer has left.
    fn publish_left(&self, g: &mut AdmissionGuard, peer: AudioPeer) -> RosterDelta {
        g.roster_revision = g.roster_revision.wrapping_add(1);
        let delta = RosterDelta {
            revision: g.roster_revision,
            joined: None,
            left: Some(RosterPeer {
                pubkey: peer.pubkey,
                peer_index: peer.peer_index,
                epoch: peer.epoch,
            }),
        };
        let _ = self.roster_tx.send(delta.clone());
        delta
    }

    /// Close the room to new peers if it is empty. Only the first caller to see
    /// it empty gets `true`, so two peers that leave together end it once.
    fn end_if_empty(&self, g: &mut AdmissionGuard) -> bool {
        let ends = !g.ended && self.peers.is_empty();
        g.ended |= ends;
        ends
    }

    /// Record the fence of a validated cross-pod registration: on the owner pod
    /// when it admits a remote peer, on the other pod when the owner accepts
    /// its client. A late registration cannot replace a newer generation.
    pub(crate) fn admit_fence(&self, fenced: FencedHeader) {
        if let Ok(mut admitted) = self.admitted_fence.lock() {
            if admitted.is_none_or(|current| current.generation <= fenced.generation) {
                *admitted = Some(fenced);
            }
        }
    }

    /// Whether `fenced` is this room's admitted owner and generation. A
    /// datagram that names no community must match it, or a late packet from
    /// another community's huddle on the same channel UUID would pass.
    pub(crate) fn is_admitted_fence(&self, fenced: &FencedHeader) -> bool {
        self.admitted_fence
            .lock()
            .is_ok_and(|admitted| admitted.as_ref() == Some(fenced))
    }

    /// Mark the room as ended. After this returns, no new `add_peer` can
    /// succeed — they'll see `ended == true` under the same lock.
    /// Returns `true` if the room is empty (safe to archive + emit 48103).
    /// Returns `false` if a peer snuck in before we acquired the lock.
    pub fn mark_ended(&self) -> bool {
        if let Ok(mut g) = self.guard.lock() {
            g.ended = true;
            self.peers.is_empty()
        } else {
            false
        }
    }

    /// Undo `mark_ended` — used when archive needs to be rolled back.
    pub fn clear_ended(&self) {
        if let Ok(mut g) = self.guard.lock() {
            g.ended = false;
        }
    }

    /// Add a peer. Returns `(peer_id, peer_index, audio_rx, ctrl_rx)` on
    /// success, or an [`AdmissionError`] explaining why the peer was rejected.
    ///
    /// `requested_version` is the huddle audio protocol version the peer
    /// negotiated in its WS auth message. The first successful admission
    /// pins the room to that version; later admits must match the pin or
    /// they receive [`AdmissionError::VersionMismatch`].
    ///
    /// The cap check, ended check, version pin, index allocation, and peer
    /// insert all happen under the admission guard lock — mutually exclusive
    /// with `mark_ended` and with any concurrent `add_peer` that might race
    /// the version pin.
    ///
    /// Error precedence is deliberate: `Ended` > `Full` > `VersionMismatch`.
    /// A "no seat available" error wins over version mismatch because a
    /// client that couldn't join either way shouldn't learn the room's
    /// pinned protocol version — that's a (mild) information leak. The cap
    /// check lives inside the lock so two concurrent joiners can't both
    /// pass it; the per-room index space (255) plus the soft cap
    /// (`MAX_PEERS_PER_ROOM`) is then a single, race-free invariant.
    pub fn add_peer(
        &self,
        pubkey: String,
        requested_version: u8,
    ) -> Result<PeerAdmission, AdmissionError> {
        let mut g = self.guard.lock().map_err(
            |_| AdmissionError::Ended, /* poisoned ≈ shutting down */
        )?;
        if g.ended {
            return Err(AdmissionError::Ended);
        }
        if self.peers.len() >= MAX_PEERS_PER_ROOM {
            return Err(AdmissionError::Full);
        }
        if let Some(pinned) = g.pinned_version {
            if pinned != requested_version {
                return Err(AdmissionError::VersionMismatch {
                    pinned,
                    requested: requested_version,
                });
            }
        }
        let (peer_index, epoch) = g.alloc().ok_or(AdmissionError::Full)?;
        // Pin the room version on the first successful index allocation. We
        // pin *after* alloc so a Full error doesn't accidentally set the
        // version for a peer that didn't actually join.
        g.pinned_version.get_or_insert(requested_version);
        let peer_id = Uuid::new_v4();
        let (audio_tx, audio_rx) = mpsc::channel(AUDIO_CHANNEL_CAPACITY);
        let (ctrl_tx, ctrl_rx) = mpsc::channel(CTRL_CHANNEL_CAPACITY);
        self.peers.insert(
            peer_id,
            AudioPeer {
                pubkey: pubkey.clone(),
                audio_tx,
                ctrl_tx,
                peer_index,
                epoch,
                protocol_version: requested_version,
                committed: false, // marked true by mark_committed after tx commit
            },
        );
        g.roster_revision = g.roster_revision.wrapping_add(1);
        let revision = g.roster_revision;
        let delta = RosterDelta {
            revision,
            joined: Some(RosterPeer {
                pubkey,
                peer_index,
                epoch,
            }),
            left: None,
        };
        let _ = self.roster_tx.send(delta);
        drop(g); // Release lock after ordered roster publication.
        Ok((peer_id, peer_index, epoch, audio_rx, ctrl_rx, revision))
    }

    /// Add a non-owner ingress peer at the index already allocated by the
    /// authoritative owner. No client-visible state is emitted before this
    /// succeeds, so a remote client has exactly one identity end-to-end.
    ///
    /// Fires the joined delta immediately (pre-commit). Use
    /// [`Self::add_peer_at_index_pending`] + [`Self::commit_peer`] on paths
    /// where the admission transaction has not yet committed.
    pub fn add_peer_at_index(
        &self,
        pubkey: String,
        requested_version: u8,
        peer_index: u8,
    ) -> Result<IndexedPeerAdmission, AdmissionError> {
        let mut g = self.guard.lock().map_err(|_| AdmissionError::Ended)?;
        if g.ended {
            return Err(AdmissionError::Ended);
        }
        if self.peers.len() >= MAX_PEERS_PER_ROOM || g.active_indices.contains(&peer_index) {
            return Err(AdmissionError::Full);
        }
        if let Some(pinned) = g.pinned_version {
            if pinned != requested_version {
                return Err(AdmissionError::VersionMismatch {
                    pinned,
                    requested: requested_version,
                });
            }
        }
        g.pinned_version.get_or_insert(requested_version);
        g.active_indices.insert(peer_index);
        let epoch = g.next_epoch_for(peer_index);
        // Continue local allocation after the newest owner-assigned identity.
        // The cursor wraps, so a high mesh index cannot burn the lower space.
        g.next_candidate = if peer_index == 254 { 0 } else { peer_index + 1 };

        let peer_id = Uuid::new_v4();
        let (audio_tx, audio_rx) = mpsc::channel(AUDIO_CHANNEL_CAPACITY);
        let (ctrl_tx, ctrl_rx) = mpsc::channel(CTRL_CHANNEL_CAPACITY);
        self.peers.insert(
            peer_id,
            AudioPeer {
                pubkey: pubkey.clone(),
                audio_tx,
                ctrl_tx,
                peer_index,
                epoch,
                protocol_version: requested_version,
                committed: false, // marked true by mark_committed after tx commit
            },
        );
        g.roster_revision = g.roster_revision.wrapping_add(1);
        let revision = g.roster_revision;
        let delta = RosterDelta {
            revision,
            joined: Some(RosterPeer {
                pubkey,
                peer_index,
                epoch,
            }),
            left: None,
        };
        let _ = self.roster_tx.send(delta);
        drop(g);
        Ok((peer_id, epoch, audio_rx, ctrl_rx, revision))
    }

    /// Remove a peer and release its routing identity for a later allocator
    /// rotation. Returns the ordered roster delta when the peer existed.
    ///
    /// **Only call this for committed peers.** For pending (uncommitted) slots
    /// use [`Self::remove_peer_silent`] — calling this on a pending peer emits
    /// a phantom `left` delta for a join that was never published.
    pub fn remove_peer(&self, peer_id: Uuid) -> Option<RosterDelta> {
        let Ok(mut g) = self.guard.lock() else {
            return None;
        };
        let peer = self.take_peer(&mut g, peer_id)?;
        Some(self.publish_left(&mut g, peer))
    }

    /// Remove a pending (uncommitted) peer slot without emitting any roster
    /// delta or bumping the revision. Use on every rollback/teardown path for
    /// peers whose admission was never published (i.e. [`Self::commit_peer`]
    /// was never called for this `peer_id`).
    ///
    /// Because `add_peer_pending` made no revision bump, the slot is invisible
    /// to observers; this removal must also be invisible.
    ///
    /// Returns `true` when the slot existed and was removed, `false` if the
    /// peer was not found (safe no-op — already removed elsewhere).
    /// [Fix B: FI-TRACE-COMMIT-BEFORE-PUBLISH]
    pub fn remove_peer_silent(&self, peer_id: Uuid) -> bool {
        let Ok(mut g) = self.guard.lock() else {
            return false;
        };
        // No roster_revision bump, no roster_tx send — the peer was pending.
        self.take_peer(&mut g, peer_id).is_some()
    }

    /// Add a peer without publishing the admission. Returns
    /// `(peer_id, peer_index, epoch, audio_rx, ctrl_rx)` on success, or an
    /// [`AdmissionError`] explaining why the peer was rejected.
    ///
    /// Unlike [`Self::add_peer`], this method does **not** advance the roster
    /// revision or emit a delta on [`Self::roster_tx`]. The peer is inserted
    /// with `committed = false` and remains invisible to
    /// [`Self::roster_snapshot`] and to consumers of the roster broadcast
    /// channel until [`Self::commit_peer`] is called.
    ///
    /// Use this on paths where the actual DB admission transaction has not yet
    /// committed: callers call [`Self::commit_peer`] once the transaction
    /// succeeds (or [`Self::remove_peer`] on rollback).
    ///
    /// The cap check, ended check, version pin, and index allocation all happen
    /// under the admission guard lock — identical to [`Self::add_peer`].
    pub fn add_peer_pending(
        &self,
        pubkey: String,
        requested_version: u8,
    ) -> Result<PendingPeerAdmission, AdmissionError> {
        let mut g = self.guard.lock().map_err(|_| AdmissionError::Ended)?;
        if g.ended {
            return Err(AdmissionError::Ended);
        }
        if self.peers.len() >= MAX_PEERS_PER_ROOM {
            return Err(AdmissionError::Full);
        }
        if let Some(pinned) = g.pinned_version {
            if pinned != requested_version {
                return Err(AdmissionError::VersionMismatch {
                    pinned,
                    requested: requested_version,
                });
            }
        }
        let (peer_index, epoch) = g.alloc().ok_or(AdmissionError::Full)?;
        g.pinned_version.get_or_insert(requested_version);
        let snapshot_revision = g.roster_revision;
        let peer_id = Uuid::new_v4();
        let (audio_tx, audio_rx) = mpsc::channel(AUDIO_CHANNEL_CAPACITY);
        let (ctrl_tx, ctrl_rx) = mpsc::channel(CTRL_CHANNEL_CAPACITY);
        self.peers.insert(
            peer_id,
            AudioPeer {
                pubkey,
                audio_tx,
                ctrl_tx,
                peer_index,
                epoch,
                protocol_version: requested_version,
                committed: false, // commit_peer publishes the admission
            },
        );
        // No roster_revision bump; no roster_tx send — deferred to commit_peer.
        drop(g);
        Ok((
            peer_id,
            peer_index,
            epoch,
            audio_rx,
            ctrl_rx,
            snapshot_revision,
        ))
    }

    /// Add a non-owner ingress peer at the index already allocated by the
    /// authoritative owner, without publishing the admission.
    ///
    /// The pending peer is invisible to [`Self::roster_snapshot`] and to the
    /// roster broadcast channel until [`Self::commit_peer`] is called.
    ///
    /// See [`Self::add_peer_pending`] for the rationale.
    pub fn add_peer_at_index_pending(
        &self,
        pubkey: String,
        requested_version: u8,
        peer_index: u8,
    ) -> Result<PendingIndexedPeerAdmission, AdmissionError> {
        let mut g = self.guard.lock().map_err(|_| AdmissionError::Ended)?;
        if g.ended {
            return Err(AdmissionError::Ended);
        }
        if self.peers.len() >= MAX_PEERS_PER_ROOM || g.active_indices.contains(&peer_index) {
            return Err(AdmissionError::Full);
        }
        if let Some(pinned) = g.pinned_version {
            if pinned != requested_version {
                return Err(AdmissionError::VersionMismatch {
                    pinned,
                    requested: requested_version,
                });
            }
        }
        g.pinned_version.get_or_insert(requested_version);
        g.active_indices.insert(peer_index);
        let epoch = g.next_epoch_for(peer_index);
        g.next_candidate = if peer_index == 254 { 0 } else { peer_index + 1 };
        let snapshot_revision = g.roster_revision;
        let peer_id = Uuid::new_v4();
        let (audio_tx, audio_rx) = mpsc::channel(AUDIO_CHANNEL_CAPACITY);
        let (ctrl_tx, ctrl_rx) = mpsc::channel(CTRL_CHANNEL_CAPACITY);
        self.peers.insert(
            peer_id,
            AudioPeer {
                pubkey,
                audio_tx,
                ctrl_tx,
                peer_index,
                epoch,
                protocol_version: requested_version,
                committed: false, // commit_peer publishes the admission
            },
        );
        // No roster_revision bump; no roster_tx send — deferred to commit_peer.
        drop(g);
        Ok((peer_id, epoch, audio_rx, ctrl_rx, snapshot_revision))
    }

    /// Mark a peer as committed after its admission transaction succeeds.
    ///
    /// Committed peers appear in [`Self::roster_snapshot`]; pending (pre-commit)
    /// peers are excluded so a concurrent joiner's snapshot cannot contain a
    /// peer that may later fail to commit. [Fix 7: FI-TRACE-PENDING-PEER-LEAK]
    ///
    /// Callers that also need to advance the roster revision and fire the
    /// joined delta (the production paths) should use [`Self::commit_peer`]
    /// instead, which is atomic over all three operations.
    pub fn mark_committed(&self, peer_id: Uuid) {
        if let Some(mut peer) = self.peers.get_mut(&peer_id) {
            peer.committed = true;
        }
    }

    /// Publish a pending peer's admission atomically.
    ///
    /// Marks the peer as committed (visible in [`Self::roster_snapshot`] and
    /// resync payloads), increments the roster revision, and emits the joined
    /// [`RosterDelta`] on the broadcast channel so existing
    /// `serve_control_loop` streams and roster subscribers see it.
    ///
    /// This is the "commit" half of the two-phase admission sequence used by
    /// both the owner-local path (called from `commit_participant_join` after
    /// the DB transaction commits) and the cross-pod path (called from
    /// `serve_control_loop` when `CommitConfirmed` arrives from the ingress).
    ///
    /// Returns the roster revision assigned to this admission, or `None` if
    /// the peer no longer exists (it was removed before confirmation arrived —
    /// safe to treat as a no-op). [Fix B: FI-TRACE-COMMIT-BEFORE-PUBLISH]
    pub fn commit_peer(&self, peer_id: Uuid) -> Option<u64> {
        let mut g = self.guard.lock().ok()?;
        let mut entry = self.peers.get_mut(&peer_id)?;
        entry.committed = true;
        let peer_index = entry.peer_index;
        let epoch = entry.epoch;
        let pubkey = entry.pubkey.clone();
        drop(entry); // release DashMap write guard before lock scope ends
        g.roster_revision = g.roster_revision.wrapping_add(1);
        let revision = g.roster_revision;
        let delta = RosterDelta {
            revision,
            joined: Some(RosterPeer {
                pubkey,
                peer_index,
                epoch,
            }),
            left: None,
        };
        let _ = self.roster_tx.send(delta);
        Some(revision)
    }

    /// Remove a peer AND atomically check if the room should end.
    /// If the room is now empty, sets `ended = true` under the same lock
    /// acquisition that removes the peer — no window for a concurrent
    /// `add_peer` to sneak in between removal and the ended flag.
    /// Returns `(roster_delta, should_auto_end)`.
    ///
    /// **Only call this for committed peers.** For pending slots use
    /// [`Self::remove_peer_silent_and_check_ended`].
    pub fn remove_peer_and_check_ended(&self, peer_id: Uuid) -> Option<(RosterDelta, bool)> {
        let mut g = self.guard.lock().ok()?;
        let peer = self.take_peer(&mut g, peer_id)?;
        let should_end = self.end_if_empty(&mut g);
        Some((self.publish_left(&mut g, peer), should_end))
    }

    /// Like [`Self::remove_peer_silent`] but also atomically checks if the
    /// room should end (no committed peers remain). Used on teardown paths
    /// for pending slots where the room may become empty without ever having
    /// had a visible participant.
    ///
    /// No delta is emitted; the revision is not bumped.
    /// Returns `(existed, should_auto_end)`.
    /// [Fix B: FI-TRACE-COMMIT-BEFORE-PUBLISH]
    pub fn remove_peer_silent_and_check_ended(&self, peer_id: Uuid) -> (bool, bool) {
        let Ok(mut g) = self.guard.lock() else {
            return (false, false);
        };
        // No revision bump, no delta.
        if self.take_peer(&mut g, peer_id).is_none() {
            return (false, false);
        }
        (true, self.end_if_empty(&mut g))
    }

    /// Remove the local slot of a client that this pod forwards to another
    /// owner. The other owner decides when the huddle ends, unless a local join
    /// has committed here: then this pod has taken the huddle over.
    ///
    /// Returns `true` if the caller must end the huddle: this was the last
    /// client, and it left by itself. A client that was told to rejoin
    /// (`left_by_itself` is false) never ends it. The answer belongs to this
    /// removal, so keep it: the room can be empty later because of a client that
    /// must rejoin.
    pub(crate) fn remove_forwarded_peer(&self, peer_id: Uuid, left_by_itself: bool) -> bool {
        let Ok(mut g) = self.guard.lock() else {
            return false;
        };
        let Some(peer) = self.take_peer(&mut g, peer_id) else {
            return false;
        };
        let owned_here = self.end_handler.get().is_some();
        let should_end = left_by_itself && owned_here && self.end_if_empty(&mut g);
        if peer.committed {
            self.publish_left(&mut g, peer);
        }
        should_end
    }

    /// Fan-out a binary frame to all peers except the sender. Protocol v3
    /// prepends the sender's `peer_index` and per-index `epoch`; v1/v2 retain
    /// their released one-byte `peer_index` prefix. Drops on full buffer —
    /// real-time audio never queues.
    pub fn broadcast_frame(&self, sender_id: Uuid, frame: Bytes) {
        let (sender_index, sender_epoch, protocol_version) = match self.peers.get(&sender_id) {
            Some(p) => (p.peer_index, p.epoch, p.protocol_version),
            None => return,
        };

        let prefix_len = if protocol_version >= 3 { 2 } else { 1 };
        let mut prefixed = bytes::BytesMut::with_capacity(prefix_len + frame.len());
        prefixed.extend_from_slice(&[sender_index]);
        if protocol_version >= 3 {
            prefixed.extend_from_slice(&[sender_epoch]);
        }
        prefixed.extend_from_slice(&frame);
        let prefixed = prefixed.freeze();

        for entry in self.peers.iter() {
            if *entry.key() == sender_id {
                continue;
            }
            let _ = entry.audio_tx.try_send(prefixed.clone());
        }
    }

    /// Deliver an already-`[peer_index]`-prefixed frame that arrived over the
    /// mesh to every local peer except the one whose `peer_index` authored it.
    ///
    /// Used by the cross-pod media path ([`super::mesh`]): the frame is
    /// byte-identical to what `broadcast_frame` produces, but the author is a
    /// *remote* participant identified only by its (owner-assigned) index, not
    /// a local peer UUID. Skipping by index keeps a participant whose own frame
    /// round-tripped owner→back-to-their-pod from hearing themselves. Drops on
    /// full — real-time audio never queues.
    pub fn deliver_prefixed(&self, author_index: u8, prefixed: Bytes) {
        for entry in self.peers.iter() {
            if entry.peer_index == author_index {
                continue;
            }
            let _ = entry.audio_tx.try_send(prefixed.clone());
        }
    }

    /// Send a JSON control message to all peers via the control channel.
    /// Separate from audio so control is never starved by audio backpressure.
    /// Control messages (joined/left) are state-bearing — the client's
    /// peer_index→pubkey map depends on receiving every one. Saturation is
    /// therefore terminal for that receiver: dropping its sender closes the
    /// queue, forcing a reconnect with a fresh authoritative admission snapshot.
    pub fn broadcast_control(&self, json: String) {
        for mut entry in self.peers.iter_mut() {
            if entry
                .ctrl_tx
                .try_send(PeerCtrl::Json(json.clone()))
                .is_err()
            {
                let (replacement_tx, replacement_rx) = mpsc::channel(1);
                drop(replacement_rx);
                let old_tx = std::mem::replace(&mut entry.ctrl_tx, replacement_tx);
                drop(old_tx);
                tracing::warn!(
                    peer_id = %entry.key(),
                    "control channel full — closing receiver for authoritative roster resync"
                );
            }
        }
    }

    /// Like [`Self::broadcast_control`] but skips the peer identified by
    /// `except_id`. Used for the joining peer's own bootstrap delivery: the
    /// joiner's `joined` frame is written directly to the connection's `ctrl_tx`
    /// (ordered before task spawns) rather than via `peer_ctrl_rx`, so existing
    /// peers get the announcement and the joiner gets an unambiguous bootstrap.
    pub fn broadcast_control_except(&self, except_id: Uuid, json: String) {
        for mut entry in self.peers.iter_mut() {
            if *entry.key() == except_id {
                continue;
            }
            if entry
                .ctrl_tx
                .try_send(PeerCtrl::Json(json.clone()))
                .is_err()
            {
                let (replacement_tx, replacement_rx) = mpsc::channel(1);
                drop(replacement_rx);
                let old_tx = std::mem::replace(&mut entry.ctrl_tx, replacement_tx);
                drop(old_tx);
                tracing::warn!(
                    peer_id = %entry.key(),
                    "control channel full — closing receiver for authoritative roster resync"
                );
            }
        }
    }

    /// Subscribe to ordered roster mutations. A lagged receiver must call
    /// [`Self::roster_snapshot`] and continue from that snapshot's revision.
    pub fn subscribe_roster(&self) -> broadcast::Receiver<RosterDelta> {
        self.roster_tx.subscribe()
    }

    /// Capture a complete roster and its revision atomically with respect to
    /// admission/removal. Subscribe before calling this to close the
    /// snapshot-to-delta race; stale deltas at or below `revision` are ignored.
    ///
    /// Only includes peers that have been committed (via [`Self::mark_committed`]).
    /// Pending (pre-commit) peers are excluded so a concurrent joiner's snapshot
    /// cannot leak a peer that may later fail admission.
    /// [Fix 7: FI-TRACE-PENDING-PEER-LEAK]
    pub fn roster_snapshot(&self) -> RosterSnapshot {
        let g = self.guard.lock().unwrap_or_else(|e| e.into_inner());
        let mut peers = self
            .peers
            .iter()
            .filter(|e| e.committed)
            .map(|e| RosterPeer {
                pubkey: e.pubkey.clone(),
                peer_index: e.peer_index,
                epoch: e.epoch,
            })
            .collect::<Vec<_>>();
        peers.sort_by_key(|peer| peer.peer_index);
        RosterSnapshot {
            revision: g.roster_revision,
            peers,
        }
    }

    /// All `(pubkey, peer_index)` pairs in the room.
    pub fn peer_pubkeys(&self) -> Vec<(String, u8)> {
        self.peers
            .iter()
            .map(|e| (e.pubkey.clone(), e.peer_index))
            .collect()
    }

    /// True if no peers remain in the room.
    pub fn is_empty(&self) -> bool {
        self.peers.is_empty()
    }
}

/// Global registry of active audio rooms.
pub struct AudioRoomManager {
    rooms: DashMap<(CommunityId, Uuid), Arc<Room>>,
}

impl AudioRoomManager {
    /// Create an empty room manager.
    pub fn new() -> Self {
        Self {
            rooms: DashMap::new(),
        }
    }

    /// Get an existing room or create a new one.
    ///
    /// Channel UUIDs are only unique inside a community. The room key must
    /// carry both labels so two tenants that legitimately reuse the same UUID
    /// never share peer lists, protocol pins, or audio frames.
    pub fn get_or_create(&self, community_id: CommunityId, channel_id: Uuid) -> Arc<Room> {
        self.rooms
            .entry((community_id, channel_id))
            .or_insert_with(|| Arc::new(Room::new(community_id, channel_id)))
            .clone()
    }

    /// Look up an existing community-local room without creating one.
    pub fn get(&self, community_id: CommunityId, channel_id: Uuid) -> Option<Arc<Room>> {
        self.rooms
            .get(&(community_id, channel_id))
            .map(|room| room.clone())
    }

    /// Look up a room for a mesh datagram that carries only a channel UUID.
    ///
    /// Only for datagrams from a pod on the release before the media envelope
    /// named its community; remove it with that layout. If two active
    /// communities use the same channel UUID, routing would be ambiguous, so
    /// fail closed. Every other lookup uses [`Self::get`].
    pub fn get_unambiguous_by_channel(&self, channel_id: Uuid) -> Option<Arc<Room>> {
        let mut matches = self
            .rooms
            .iter()
            .filter(|entry| entry.key().1 == channel_id)
            .map(|entry| Arc::clone(entry.value()));
        let room = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        Some(room)
    }

    /// Get or create the room and run `admit` on it, in one step for its key. A
    /// cleanup cannot remove the room between the two, so a slot that `admit`
    /// takes is always in the room that the key maps to. A refusal adds no room.
    /// `admit` holds the key's lock: it must not use this manager.
    pub(crate) fn admit<T, E>(
        &self,
        community_id: CommunityId,
        channel_id: Uuid,
        admit: impl FnOnce(&Room) -> Result<T, E>,
    ) -> Result<(Arc<Room>, T), E> {
        match self.rooms.entry((community_id, channel_id)) {
            Entry::Occupied(room) => {
                let admitted = admit(room.get())?;
                Ok((Arc::clone(room.get()), admitted))
            }
            Entry::Vacant(vacant) => {
                let room = Arc::new(Room::new(community_id, channel_id));
                let admitted = admit(&room)?;
                vacant.insert(Arc::clone(&room));
                Ok((room, admitted))
            }
        }
    }

    /// Remove only this room instance after its finalizer has settled.
    pub(crate) fn cleanup_ended_room(&self, expected: &Arc<Room>) -> bool {
        self.remove(expected, true)
    }

    /// End the huddle of a room whose last participant has left, then remove the
    /// room. If the ending fails, the room stays for the next join.
    pub(crate) async fn end_huddle(&self, room: &Arc<Room>, participant: Option<&str>) {
        if let Some(handler) = room.end_handler.get() {
            if !handler.finish(room, participant).await {
                return;
            }
        }
        self.cleanup_ended_room(room);
    }

    /// Clean up after [`Room::remove_forwarded_peer`], with its answer.
    pub(crate) async fn finish_forwarded_leave(
        &self,
        room: &Arc<Room>,
        should_end: bool,
        participant: Option<&str>,
    ) {
        if should_end {
            self.end_huddle(room, participant).await;
        } else {
            self.cleanup_if_empty(room);
        }
    }

    /// Remove only this room instance if it has no peers and no finalizer is
    /// ending it. For a forwarding client that must rejoin because its owner went
    /// away: the huddle goes on. Returns `true` if the room was removed.
    pub(crate) fn cleanup_if_empty(&self, expected: &Arc<Room>) -> bool {
        self.remove(expected, false)
    }

    /// Remove `expected` and release its owner entry in one step. No join can
    /// make a new room under the key until it returns, so a room never sees the
    /// owner entry of the one it replaced.
    fn remove(&self, expected: &Arc<Room>, finalized: bool) -> bool {
        self.rooms
            .remove_if(&(expected.community_id, expected.channel_id), |_, room| {
                let removed = Arc::ptr_eq(room, expected) && room.close_if_empty(finalized);
                if removed {
                    room.release_owner();
                }
                removed
            })
            .is_some()
    }
}

impl Default for AudioRoomManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh_room() -> Room {
        Room::new(CommunityId::from_uuid(Uuid::new_v4()), Uuid::new_v4())
    }

    #[test]
    fn owner_assigned_index_is_preserved_and_reserved() {
        let room = fresh_room();
        let (_local_id, local_index, ..) = room.add_peer("owner-local".into(), 2).unwrap();
        assert_eq!(local_index, 0);

        let (remote_id, _epoch, _audio, _ctrl, _revision) = room
            .add_peer_at_index("remote".into(), 2, 7)
            .expect("owner-assigned index admits");
        assert_eq!(room.peers.get(&remote_id).unwrap().peer_index, 7);

        let (_next_id, next_index, ..) = room.add_peer("next-local".into(), 2).unwrap();
        assert_eq!(
            next_index, 8,
            "local allocation cannot collide with owner index"
        );
    }

    #[test]
    fn active_owner_assigned_index_cannot_be_readmitted() {
        let room = fresh_room();
        let (_remote_id, _epoch, _audio, _ctrl, _revision) = room
            .add_peer_at_index("remote".into(), 2, 7)
            .expect("owner-assigned index admits");

        let result = room.add_peer_at_index("replacement".into(), 2, 7);
        assert!(
            matches!(result, Err(AdmissionError::Full)),
            "an active owner-assigned index must not identify another socket"
        );
    }

    #[test]
    fn owner_assigned_high_index_does_not_exhaust_local_allocation() {
        let room = fresh_room();
        let (remote_id, _epoch, _audio, _ctrl, _revision) = room
            .add_peer_at_index("remote".into(), 2, 254)
            .expect("high owner-assigned index admits");
        room.remove_peer(remote_id).expect("remote peer leaves");

        let (_local_id, local_index, ..) = room
            .add_peer("local".into(), 2)
            .expect("a high owner index must not burn lower routing identities");
        assert_eq!(local_index, 0);
    }

    #[test]
    fn roster_revisions_are_ordered_and_snapshot_is_authoritative() {
        let room = fresh_room();
        let mut deltas = room.subscribe_roster();
        let (alice, alice_index, ..) = room.add_peer("alice".into(), 2).unwrap();
        let (bob, bob_index, ..) = room.add_peer("bob".into(), 2).unwrap();
        // Mark both peers committed so they appear in snapshots.
        room.mark_committed(alice);
        room.mark_committed(bob);
        room.remove_peer(alice);

        assert_eq!(deltas.try_recv().unwrap().revision, 1);
        assert_eq!(deltas.try_recv().unwrap().revision, 2);
        let leave = deltas.try_recv().unwrap();
        assert_eq!(leave.revision, 3);
        assert_eq!(
            leave.left.as_ref().map(|peer| peer.peer_index),
            Some(alice_index)
        );

        let snapshot = room.roster_snapshot();
        assert_eq!(snapshot.revision, 3);
        assert_eq!(
            snapshot.peers,
            vec![RosterPeer {
                pubkey: "bob".into(),
                peer_index: bob_index,
                epoch: 0,
            }]
        );
    }

    /// First peer's `requested_version` becomes the room's pin; later peers
    /// requesting the same version are admitted normally.
    #[test]
    fn first_admit_pins_version_and_matching_admits_succeed() {
        let room = fresh_room();

        let first = room
            .add_peer("alice".to_string(), 2)
            .expect("first peer admits");
        let second = room
            .add_peer("bob".to_string(), 2)
            .expect("matching version admits");

        assert_eq!(room.peers.len(), 2);
        // peer_index allocation is monotonic from 0 inside a fresh room.
        assert_eq!(first.1, 0);
        assert_eq!(second.1, 1);
    }

    /// A peer requesting a different protocol version than the pinned one
    /// is refused with `VersionMismatch` and never appears in the peer map.
    #[test]
    fn admit_rejects_mismatched_version() {
        let room = fresh_room();
        let _ = room
            .add_peer("alice".to_string(), 2)
            .expect("first peer admits");

        let err = room
            .add_peer("bob".to_string(), 1)
            .expect_err("mismatched version must be rejected");
        match err {
            AdmissionError::VersionMismatch { pinned, requested } => {
                assert_eq!(pinned, 2);
                assert_eq!(requested, 1);
            }
            other => panic!("expected VersionMismatch, got {other:?}"),
        }

        // The rejected peer must not appear in the peer map, and the index
        // space must not have been consumed by the failed admit.
        assert_eq!(room.peers.len(), 1);
    }

    /// `add_peer` rejects requests after the room is marked ended even if the
    /// version matches.
    #[test]
    fn admit_after_mark_ended_returns_ended() {
        let room = fresh_room();
        assert!(room.mark_ended());
        let err = room
            .add_peer("alice".to_string(), 1)
            .expect_err("ended room must refuse");
        assert!(matches!(err, AdmissionError::Ended));
    }

    /// Per Max's review checklist: an empty-and-cleaned-up room (via the
    /// manager's `cleanup_if_empty`) becomes a fresh room on the next
    /// `get_or_create`, with no pin carried over.
    #[test]
    fn manager_cleanup_resets_version_pin() {
        let manager = AudioRoomManager::new();
        let community_id = CommunityId::from_uuid(Uuid::new_v4());
        let channel_id = Uuid::new_v4();

        let room1 = manager.get_or_create(community_id, channel_id);
        let (peer_id, _, _, _, _, _) = room1
            .add_peer("alice".to_string(), 2)
            .expect("first peer admits");
        // Last peer leaves and ends the room atomically.
        let (_, ended) = room1
            .remove_peer_and_check_ended(peer_id)
            .expect("peer existed");
        assert!(ended, "single-peer room should end on its last departure");
        assert!(manager.cleanup_if_empty(&room1));

        // Next joiner with a different version on the same channel id gets a
        // brand-new room (no v=2 pin carried over from the prior generation).
        let room2 = manager.get_or_create(community_id, channel_id);
        let _ = room2
            .add_peer("bob".to_string(), 1)
            .expect("fresh room must accept any version");
    }

    /// Records whether the room's key was locked when it was woken.
    struct KeyLockProbe {
        manager: Arc<AudioRoomManager>,
        key: (CommunityId, Uuid),
        locked: std::sync::Mutex<Option<bool>>,
    }

    impl KeyLockProbe {
        fn is_locked(&self) -> bool {
            self.manager.rooms.try_get(&self.key).is_locked()
        }
    }

    impl std::task::Wake for KeyLockProbe {
        fn wake(self: Arc<Self>) {
            *self.locked.lock().unwrap() = Some(self.is_locked());
        }
    }

    struct Fixture {
        manager: Arc<AudioRoomManager>,
        owners: Arc<HuddleOwnerRegistry>,
        key: (CommunityId, Uuid),
    }

    impl Fixture {
        fn new() -> Self {
            Self {
                manager: Arc::new(AudioRoomManager::new()),
                owners: Arc::new(HuddleOwnerRegistry::new()),
                key: (CommunityId::from_uuid(Uuid::new_v4()), Uuid::new_v4()),
            }
        }

        fn probe(&self) -> Arc<KeyLockProbe> {
            Arc::new(KeyLockProbe {
                manager: Arc::clone(&self.manager),
                key: self.key,
                locked: std::sync::Mutex::new(None),
            })
        }

        /// Take a slot as a local join does.
        fn join(&self) -> (Arc<Room>, Uuid) {
            let admitted = self.manager.admit(self.key.0, self.key.1, |room| {
                room.add_peer_pending("peer".into(), 2)
            });
            let (room, slot) = admitted.unwrap();
            (room, slot.0)
        }

        /// What a local join leaves once this pod owns the room.
        fn own(&self, room: &Room, generation: u64) {
            self.owners
                .install_for_test(self.key.0, self.key.1, generation);
            room.set_owner(&self.owners, generation);
            let _ = room.end_handler.set(Arc::new(NoopRoomEnd));
        }

        fn is_owner(&self) -> bool {
            self.owners.has_entry(self.key.0, self.key.1)
        }
    }

    struct NoopRoomEnd;

    #[async_trait::async_trait]
    impl RoomEndHandler for NoopRoomEnd {
        async fn finish(&self, _room: &Room, _participant: Option<&str>) -> bool {
            true
        }
    }

    /// The room's key stays locked while the owner entry is released. A join
    /// that made a new room before that would leave a remote registration
    /// checking the old lease for the new room.
    #[test]
    fn owner_entry_is_released_while_the_room_key_is_locked() {
        let f = Fixture::new();
        let (room, last) = f.join();
        f.own(&room, 7);
        let released = f.owners.release_token_for_test(f.key.0, f.key.1);
        let probe = f.probe();
        let waker = std::task::Waker::from(Arc::clone(&probe));
        let mut wait = std::pin::pin!(released.cancelled());
        let mut context = std::task::Context::from_waker(&waker);
        assert!(std::future::Future::poll(wait.as_mut(), &mut context).is_pending());

        assert!(!f.manager.cleanup_ended_room(&room), "the room is in use");
        assert!(f.is_owner());
        assert_eq!(room.remove_peer_silent_and_check_ended(last), (true, true));
        assert!(f.manager.cleanup_ended_room(&room));
        assert_eq!(*probe.locked.lock().unwrap(), Some(true));
        assert!(!f.is_owner());

        let (next, next_peer) = f.join();
        f.own(&next, 8);
        // Empty too, so only the room instance tells the two apart.
        next.remove_peer(next_peer).unwrap();
        assert!(!Arc::ptr_eq(&next, &room));
        assert!(!f.manager.cleanup_ended_room(&room), "not this room");
        assert!(!f.manager.cleanup_if_empty(&room), "not this room");
        assert!(f.is_owner());
    }

    /// A connection that forwarded to another pod leaves, and cleans up only
    /// after this pod has taken the huddle over. While the owner is ending the
    /// room, the owner removes it. If nobody is ending it, the late cleanup
    /// removes it and releases the owner entry too.
    #[test]
    fn late_forwarding_leave_never_separates_a_room_from_its_owner_entry() {
        for owner_ending in [true, false] {
            let f = Fixture::new();
            let (room, forwarded) = f.join();
            let (_, owner_peer) = f.join();
            f.own(&room, 7);
            if owner_ending {
                assert!(!room.remove_forwarded_peer(forwarded, true));
                let (_, ended) = room.remove_peer_and_check_ended(owner_peer).unwrap();
                assert!(ended);
                assert!(!f.manager.cleanup_if_empty(&room));
                assert!(f.is_owner());
                assert!(f.manager.cleanup_ended_room(&room));
            } else {
                let (_, ended) = room.remove_peer_and_check_ended(owner_peer).unwrap();
                assert!(!ended, "the forwarded peer is still here");
                assert!(!room.remove_forwarded_peer(forwarded, false));
                assert!(f.manager.cleanup_if_empty(&room));
            }
            assert!(!f.is_owner(), "owner_ending={owner_ending}");
            assert!(f.manager.get(f.key.0, f.key.1).is_none());
            // A remote registration that looked the room up before its removal.
            assert_eq!(
                room.add_peer_pending("remote".into(), 2).unwrap_err(),
                AdmissionError::Ended
            );
        }
    }

    /// Whoever marked the room as ended also ends the huddle.
    #[test]
    fn last_leave_does_not_end_a_room_that_is_already_marked_ended() {
        let (room, last) = Fixture::new().join();
        assert!(!room.mark_ended(), "one is left");
        let (_, should_end) = room.remove_peer_and_check_ended(last).unwrap();
        assert!(!should_end);
    }

    /// The answer whether a forwarded client ends the huddle belongs to its own
    /// removal. Both clients are gone before either one cleans up.
    #[test]
    fn forwarded_client_ends_the_huddle_only_if_it_goes_last_and_by_itself() {
        for (owned_here, last_left_by_itself) in [(true, true), (true, false), (false, true)] {
            let f = Fixture::new();
            let (room, first) = f.join();
            let (_, last) = f.join();
            if owned_here {
                f.own(&room, 7);
            }
            room.commit_peer(first);
            let mut roster = room.subscribe_roster();

            assert!(!room.remove_forwarded_peer(first, true), "one is left");
            let ends = room.remove_forwarded_peer(last, last_left_by_itself);
            // The caller that ends the huddle removes the room, nobody else.
            let removed = f.manager.cleanup_if_empty(&room);
            // Only the first one was committed. A pending slot leaves silently.
            let announced = std::iter::from_fn(|| roster.try_recv().ok()).count();
            let expected = owned_here && last_left_by_itself;
            assert_eq!((ends, removed, announced), (expected, !expected, 1));
        }
    }

    /// The room releases its newest owner generation, whichever join recorded it
    /// last. An older entry left by an owner that lost its lease goes too: every
    /// later join of the huddle would find it and close at once.
    #[test]
    fn room_releases_its_newest_owner_generation_and_any_older_entry() {
        for entry in [8, 7] {
            let f = Fixture::new();
            let (room, last) = f.join();
            f.own(&room, entry);
            room.set_owner(&f.owners, 8);
            room.set_owner(&f.owners, 7);
            room.remove_peer_silent_and_check_ended(last);
            assert!(f.manager.cleanup_ended_room(&room));
            assert!(!f.is_owner(), "entry {entry} kept");
        }
    }

    /// A local join looks the room up and takes its slot under one lock, so a
    /// cleanup cannot remove the room in between and leave the join in a room
    /// that nothing can find.
    #[test]
    fn join_takes_its_slot_while_the_room_key_is_locked() {
        let f = Fixture::new();
        let probe = f.probe();
        let refused = f.manager.admit(f.key.0, f.key.1, |_| Err::<(), _>(()));
        assert!(refused.is_err());
        assert!(
            f.manager.get(f.key.0, f.key.1).is_none(),
            "no room for a refused join"
        );

        let admitted = f.manager.admit(f.key.0, f.key.1, |room| {
            room.add_peer_pending("peer".into(), 2)
                .map(|_| probe.is_locked())
        });
        let (room, locked) = admitted.unwrap();
        assert!(locked);
        assert!(!f.manager.cleanup_if_empty(&room));
        assert!(Arc::ptr_eq(
            &room,
            &f.manager.get(f.key.0, f.key.1).unwrap()
        ));
    }

    #[test]
    fn manager_isolates_same_channel_uuid_across_communities() {
        let manager = AudioRoomManager::new();
        let channel_id = Uuid::new_v4();
        let community_a = CommunityId::from_uuid(Uuid::new_v4());
        let community_b = CommunityId::from_uuid(Uuid::new_v4());

        let room_a = manager.get_or_create(community_a, channel_id);
        assert!(Arc::ptr_eq(
            &manager
                .get_unambiguous_by_channel(channel_id)
                .expect("one matching room is unambiguous"),
            &room_a
        ));
        let room_b = manager.get_or_create(community_b, channel_id);

        assert!(
            !Arc::ptr_eq(&room_a, &room_b),
            "same channel UUID in two communities must create distinct rooms"
        );
        assert_eq!(room_a.community_id, community_a);
        assert_eq!(room_b.community_id, community_b);
        assert!(
            manager.get_unambiguous_by_channel(channel_id).is_none(),
            "community-free mesh lookup must fail closed on a UUID collision"
        );

        room_a
            .add_peer("alice".to_string(), 1)
            .expect("A peer admits");
        assert_eq!(room_a.peer_pubkeys(), vec![("alice".to_string(), 0)]);
        assert!(
            room_b.peer_pubkeys().is_empty(),
            "A room peers must not appear in B's same-UUID room"
        );
    }

    /// Peer indices rotate instead of being immediately reused, which gives
    /// queued media and cleanup work time to drain without imposing a lifetime
    /// admission budget on the room.
    #[test]
    fn peer_indices_are_not_reused_within_a_room_generation() {
        let room = fresh_room();
        let (alice_id, alice_idx, _, _, _, _) =
            room.add_peer("alice".to_string(), 2).expect("alice admits");
        let (_keeper_id, keeper_idx, _, _, _, _) = room
            .add_peer("keeper".to_string(), 2)
            .expect("keeper admits");

        room.remove_peer(alice_id).expect("alice leaves");
        let (_, bob_idx, _, _, _, _) = room
            .add_peer("bob".to_string(), 2)
            .expect("bob admits at v=2");

        assert_eq!(alice_idx, 0);
        assert_eq!(keeper_idx, 1);
        assert_eq!(
            bob_idx, 2,
            "a departed peer index must not be immediately reused",
        );
    }

    /// A reused peer index carries a distinct epoch from its prior occupant,
    /// so receivers can fence media authored before the reassignment. Rotation
    /// still holds (the index is not immediately reused), but even after the
    /// allocator wraps back, the epoch advances.
    #[test]
    fn reused_peer_index_gets_a_distinct_epoch() {
        let room = fresh_room();
        // First occupant of index 0 gets epoch 0.
        let (alice_id, alice_index, alice_epoch, ..) =
            room.add_peer("alice".into(), 2).expect("alice admits");
        assert_eq!(alice_index, 0);
        assert_eq!(alice_epoch, 0);
        room.remove_peer(alice_id).expect("alice leaves");

        // Force the allocator cursor back to 0 so the next admit reuses index 0.
        // A single owner-assigned admit at 254 sets next_candidate to wrap to 0.
        let (_high_id, high_epoch, ..) = room
            .add_peer_at_index("high".into(), 2, 254)
            .expect("high owner index admits");
        assert_eq!(high_epoch, 0, "index 254 is a first occupant");

        let (_bob_id, bob_index, bob_epoch, ..) =
            room.add_peer("bob".into(), 2).expect("bob admits");
        assert_eq!(bob_index, 0, "cursor wrapped to reuse index 0");
        assert_eq!(
            bob_epoch, 1,
            "reused index 0 must advance its epoch past alice's"
        );
    }

    /// The epoch stamped on a fanned-out v3 frame matches the sender's current
    /// per-index epoch. Released v2 retains its one-byte prefix so old v2
    /// clients cannot share a room with v3 clients while decoding different
    /// binary layouts under the same negotiated version.
    #[test]
    fn broadcast_frame_uses_the_prefix_for_the_pinned_version() {
        let v2_room = fresh_room();
        let (v2_sender_id, v2_sender_index, ..) = v2_room
            .add_peer("v2-sender".into(), 2)
            .expect("v2 sender admits");
        let (_v2_listener_id, _, _, mut v2_listener_rx, _, _) = v2_room
            .add_peer("v2-listener".into(), 2)
            .expect("v2 listener admits");
        v2_room.broadcast_frame(v2_sender_id, Bytes::from_static(&[0xAB, 0xCD]));
        let v2_frame = v2_listener_rx
            .try_recv()
            .expect("v2 listener receives frame");
        assert_eq!(&v2_frame[..1], &[v2_sender_index]);
        assert_eq!(&v2_frame[1..], &[0xAB, 0xCD]);

        let v3_room = fresh_room();
        let (v3_sender_id, v3_sender_index, v3_sender_epoch, ..) = v3_room
            .add_peer("v3-sender".into(), 3)
            .expect("v3 sender admits");
        let (_v3_listener_id, _, _, mut v3_listener_rx, _, _) = v3_room
            .add_peer("v3-listener".into(), 3)
            .expect("v3 listener admits");
        v3_room.broadcast_frame(v3_sender_id, Bytes::from_static(&[0xAB, 0xCD]));
        let v3_frame = v3_listener_rx
            .try_recv()
            .expect("v3 listener receives frame");
        assert_eq!(&v3_frame[..2], &[v3_sender_index, v3_sender_epoch]);
        assert_eq!(&v3_frame[2..], &[0xAB, 0xCD]);
    }

    #[test]
    fn one_seated_peer_survives_more_than_index_space_reconnects() {
        let room = fresh_room();
        let (_keeper_id, keeper_index, ..) =
            room.add_peer("keeper".into(), 2).expect("keeper admits");

        for cycle in 0..300 {
            let (peer_id, peer_index, ..) = room
                .add_peer(format!("reconnect-{cycle}"), 2)
                .unwrap_or_else(|error| panic!("cycle {cycle} must admit: {error:?}"));
            assert_ne!(peer_index, keeper_index);
            room.remove_peer(peer_id).expect("reconnecting peer leaves");
        }
    }

    /// Protocol version pinning persists across peer churn even while routing
    /// identities rotate for later reuse.
    #[test]
    fn version_pin_persists_across_peer_churn() {
        let room = fresh_room();
        let (alice_id, _, _, _, _, _) =
            room.add_peer("alice".to_string(), 2).expect("alice admits");
        let (_keeper_id, _, _, _, _, _) = room
            .add_peer("keeper".to_string(), 2)
            .expect("keeper admits");
        room.remove_peer(alice_id);

        let err = room
            .add_peer("carol".to_string(), 1)
            .expect_err("v=1 must still be refused — room is pinned v=2");
        assert!(matches!(
            err,
            AdmissionError::VersionMismatch {
                pinned: 2,
                requested: 1
            }
        ));
    }

    /// Fix 7 / F7a: a pending (pre-commit) peer must NOT appear in
    /// `roster_snapshot`; only after `mark_committed` is the peer visible.
    ///
    /// This is the direct witness for the ghost-peer-leak fix: before the fix,
    /// `roster_snapshot` included every peer regardless of commit status, so an
    /// admission snapshot taken between `add_peer` and `commit_participant_join`
    /// could broadcast a pending peer to existing clients. After the fix, the
    /// snapshot is empty until the commit calls `mark_committed`.
    ///
    /// ## Mutation oracle
    ///
    /// A) Remove the `filter(|e| e.committed)` from `Room::roster_snapshot` →
    ///    the first assertion (`snapshot.peers.is_empty()`) panics: the pending
    ///    peer appears in the snapshot before commit.
    ///
    /// B) Remove the `committed: false` initialisation from `Room::add_peer` /
    ///    `add_peer_at_index` → the peer starts committed, so the pending check
    ///    is bypassed — same effect as (A).
    ///
    /// C) Remove `mark_committed` from `commit_participant_join` (or from
    ///    `Room::mark_committed` itself) → the peer stays pending even after a
    ///    real commit; all subsequent snapshots are empty →
    ///    the second assertion (`snapshot.peers.len() == 1`) panics.
    #[test]
    fn f7a_pending_peer_excluded_from_snapshot_until_committed() {
        let room = fresh_room();

        // Add a peer — it starts in the pending (pre-commit) state.
        let (peer_id, peer_index, _, _, _, _) =
            room.add_peer("alice".to_string(), 2).expect("alice admits");

        // Snapshot taken while peer is still pending must be empty.
        let snapshot_before = room.roster_snapshot();
        assert!(
            snapshot_before.peers.is_empty(),
            "F7a: a pending (pre-commit) peer must not appear in roster_snapshot; \
             got {snapshot_before:?}\n\
             Mutation oracle: remove `filter(|e| e.committed)` from \
             `Room::roster_snapshot` → this assertion panics"
        );

        // Commit the peer — now it is visible in snapshots.
        room.mark_committed(peer_id);
        let snapshot_after = room.roster_snapshot();
        assert_eq!(
            snapshot_after.peers.len(),
            1,
            "F7a: after mark_committed the peer must appear in roster_snapshot; \
             got {snapshot_after:?}\n\
             Mutation oracle: remove the `mark_committed` call from \
             `commit_participant_join` → snapshot stays empty → this assertion panics"
        );
        assert_eq!(
            snapshot_after.peers[0].pubkey, "alice",
            "F7a: committed peer in snapshot must carry the correct pubkey"
        );
        assert_eq!(
            snapshot_after.peers[0].peer_index, peer_index,
            "F7a: committed peer in snapshot must carry the correct peer_index"
        );
    }

    // ── Option-B (commit-before-publish) witnesses ────────────────────────────
    //
    // These three tests pin the invariant "failed admissions invisible to all
    // observers" and the complementary "successful commit produces exactly one
    // joined delta with a monotone revision".
    //
    // Mutation oracle guidance (in parentheses after each assertion):
    //   – Swap `add_peer_pending` → `add_peer` on the remote path →
    //     WITNESS 1 RED (delta appears before remove_peer).
    //   – Skip `commit_peer` on rollback → WITNESS 2 RED (delta emitted while
    //     slot is still present after rollback).
    //   – Remove the roster_revision increment from `commit_peer` → WITNESS 3
    //     RED (revision does not advance past snapshot value).

    /// Fix-B witness 1: a pending peer removed before `commit_peer` emits NO
    /// delta of any kind — no joined, no left. This covers the remote failure
    /// path: ingress rolls back → stream closes → teardown calls
    /// `remove_peer_silent` on the pending slot → the slot was never visible.
    ///
    /// Mutation oracle: publish at registration (swap to `add_peer`) → RED —
    /// a joined delta is in the channel before the removal and `try_recv`
    /// finds it.
    #[test]
    fn b1_pending_peer_removed_before_commit_emits_no_delta() {
        let room = fresh_room();
        // Subscribe before any mutation so we observe everything.
        let mut deltas = room.subscribe_roster();

        // Add Alice (committed) so the room is non-empty.
        let (alice_id, ..) = room.add_peer("alice".into(), 2).unwrap();
        room.mark_committed(alice_id);
        // Drain alice's joined delta.
        let _ = deltas.try_recv().unwrap();

        // Add Bob as pending (remote-path deferral).
        let (bob_id, ..) = room.add_peer_pending("bob".into(), 2).unwrap();

        // Simulate rollback: remove the pending slot silently (Fix-B path).
        room.remove_peer_silent(bob_id);

        // The delta channel must be completely empty — no joined AND no left
        // for Bob. Bob was never visible; his removal must be invisible too.
        assert!(
            deltas.try_recv().is_err(),
            "remove_peer_silent on a pending peer must emit NO delta of any kind"
        );
    }

    /// Fix-B witness 2: `commit_peer` after a successful DB commit emits
    /// exactly one joined delta and marks the peer visible in snapshots.
    ///
    /// Mutation oracle: remove the `commit_peer` call (skip publish on success)
    /// → RED — delta channel stays empty, snapshot omits the peer.
    #[test]
    fn b2_commit_peer_emits_exactly_one_joined_delta_and_marks_visible() {
        let room = fresh_room();
        let mut deltas = room.subscribe_roster();

        let (peer_id, peer_index, epoch, ..) = room.add_peer_pending("charlie".into(), 2).unwrap();

        // Before commit: peer absent from snapshot.
        let pre = room.roster_snapshot();
        assert!(
            pre.peers.iter().all(|p| p.pubkey != "charlie"),
            "pending peer must be absent from snapshot before commit"
        );
        assert!(
            deltas.try_recv().is_err(),
            "no delta must be emitted before commit_peer"
        );

        // Simulate successful DB commit.
        let revision = room
            .commit_peer(peer_id)
            .expect("commit_peer must return Some");

        // Exactly one joined delta.
        let delta = deltas
            .try_recv()
            .expect("joined delta expected after commit_peer");
        assert!(
            deltas.try_recv().is_err(),
            "exactly one delta must be emitted by commit_peer"
        );
        assert_eq!(
            delta.joined.as_ref().map(|p| p.pubkey.as_str()),
            Some("charlie"),
            "joined delta must name the committed peer"
        );
        assert_eq!(
            delta.joined.as_ref().map(|p| p.peer_index),
            Some(peer_index),
            "joined delta must carry the correct peer_index"
        );
        assert_eq!(
            delta.joined.as_ref().map(|p| p.epoch),
            Some(epoch),
            "joined delta must carry the correct epoch"
        );
        assert_eq!(
            delta.revision, revision,
            "delta revision must match commit_peer return"
        );

        // Post-commit: peer visible in snapshot with matching revision.
        let post = room.roster_snapshot();
        assert!(
            post.peers.iter().any(|p| p.pubkey == "charlie"),
            "committed peer must appear in snapshot after commit_peer"
        );
        assert_eq!(
            post.revision, revision,
            "snapshot revision must equal the commit_peer revision"
        );
    }

    /// Fix-B witness 3: revision ordering is preserved when a pending peer
    /// commits between two other committed peers.  The committed peer gets a
    /// revision strictly greater than the pre-admit snapshot and strictly less
    /// than the next leave's revision.
    ///
    /// Mutation oracle: remove the `roster_revision` increment from
    /// `commit_peer` → RED — revision does not advance past snapshot value.
    #[test]
    fn b3_commit_peer_revision_is_monotone_between_concurrent_events() {
        let room = fresh_room();
        let mut deltas = room.subscribe_roster();

        // Add Alice (committed immediately — normal path).
        let (alice_id, ..) = room.add_peer("alice".into(), 2).unwrap();
        room.mark_committed(alice_id);
        let alice_delta = deltas.try_recv().unwrap();
        let rev_after_alice = alice_delta.revision;

        // Add Bob as pending — no delta yet, revision unchanged.
        let (bob_id, ..) = room.add_peer_pending("bob".into(), 2).unwrap();
        assert!(
            deltas.try_recv().is_err(),
            "pending add must not advance revision"
        );
        assert_eq!(
            room.roster_snapshot().revision,
            rev_after_alice,
            "snapshot revision must not advance for pending peer"
        );

        // Commit Bob (simulates ingress tx commit + CommitConfirmed).
        let bob_revision = room
            .commit_peer(bob_id)
            .expect("commit_peer must return Some");
        assert!(
            bob_revision > rev_after_alice,
            "bob's commit revision ({bob_revision}) must be > alice's ({rev_after_alice})"
        );
        let bob_delta = deltas.try_recv().unwrap();
        assert_eq!(bob_delta.revision, bob_revision);

        // Alice leaves — her leave revision must be > Bob's commit revision.
        room.remove_peer(alice_id).unwrap();
        let leave_delta = deltas.try_recv().unwrap();
        assert!(
            leave_delta.revision > bob_revision,
            "leave revision ({}) must be > bob commit revision ({})",
            leave_delta.revision,
            bob_revision
        );
    }

    // ── end Option-B witnesses ────────────────────────────────────────────────

    /// Per Sami/Perci's review: when a room is both at-capacity AND the
    /// joiner's protocol version doesn't match the pin, the error must be
    /// `Full` — not `VersionMismatch`. A client that couldn't get a seat
    /// either way shouldn't learn the room's pinned protocol version.
    /// This also pins the in-lock cap check (the old code's outside-lock
    /// cap check meant the version error could win in a race).
    #[test]
    fn admit_full_wins_over_version_mismatch() {
        let room = fresh_room();
        // Fill the room with v=2 peers right up to the soft cap.
        for i in 0..MAX_PEERS_PER_ROOM {
            room.add_peer(format!("peer-{i}"), 2)
                .expect("seed admit must succeed");
        }
        // Next joiner is BOTH over the cap AND requests the wrong version.
        let err = room
            .add_peer("over-cap-and-wrong-version".to_string(), 1)
            .expect_err("over-cap + wrong-version joiner must be rejected");
        assert!(
            matches!(err, AdmissionError::Full),
            "expected Full to win over VersionMismatch, got {err:?}",
        );
        // And the room state must be unchanged.
        assert_eq!(room.peers.len(), MAX_PEERS_PER_ROOM);
    }
}
