//! Cross-pod huddle audio: owner fan-out over the relay mesh.
//!
//! Today a huddle's audio only fans out within a single pod
//! ([`super::room::Room::broadcast_frame`]). Under horizontal scaling, two
//! participants can land on different pods and never hear each other — which is
//! why [`super::handler`] rejects joins with `huddle_audio_unavailable` when the
//! deployment sets `huddle_audio_available = false`. This module removes that
//! wall by routing audio across the mesh to the pod that *owns* the huddle.
//!
//! ## Owner-authoritative model
//!
//! One pod owns a huddle: the holder of the Redis fenced CAS lease for
//! `session_id == channel_id` (the session directory, Perci's lane, exposed to
//! us through [`HuddleOwnerDirectory`]). That pod hosts the single
//! [`Room`](super::room::Room) —
//! the sole allocator of the 0..=254 `peer_index` space, so indices can never
//! collide across pods. Non-owner pods are thin: they register their local
//! clients as *remote peers* in the owner's room over a reliable
//! [`Profile::HuddleControl`] stream, forward those clients' Opus frames to the
//! owner as datagrams, and deliver the owner's fan-out back verbatim.
//!
//! ## The payload invariant (why this needs no wire change)
//!
//! Protocol v1/v2 clients send an opaque client frame and receive the released
//! one-byte `[peer_index]` routing prefix. Protocol v3 adds a per-index `epoch`,
//! so its relay-added prefix is `[peer_index][epoch]`. The relay parses v2/v3
//! frame headers for telemetry only and otherwise forwards client bytes opaquely.
//! Both prefix shapes are routing metadata — they never touch ciphertext — and
//! map directly onto [`MeshDatagram::payload`]. **peer_index is always the first
//! byte of a media datagram payload, both directions**; the remainder is the
//! versioned opaque wire frame and rides unchanged through the split-and-reprefix
//! below. The client's WebSocket wire format stays byte-identical to single-pod
//! fan-out.
//!
//! ## Room stays pure
//!
//! `Room` never learns about the mesh. A remote participant is an ordinary
//! [`AudioPeer`] whose `audio_tx` receiver is drained by a task that wraps each
//! frame in a [`MeshDatagram`] and calls [`RelayPeerTransport::send_datagram`].
//! The in-pod fan-out is reused unchanged; only a peer's *sink* differs.
//!
//! ## Fencing (law, not exempt for media)
//!
//! Every datagram carries a [`FencedHeader`]. Both ends reject frames whose
//! generation is stale for the session — a late datagram from a dead generation
//! is dropped, which for lossy audio is indistinguishable from packet loss and
//! is therefore exactly correct. Monotonicity of `generation` across owner death
//! is guaranteed by the directory's companion INCR counter (session-directory
//! lane); this module trusts that and only enforces "reject < known".

use std::sync::Arc;

use bytes::Bytes;
use tokio::sync::mpsc;
use tracing::{debug, warn};
use uuid::Uuid;

use buzz_core::CommunityId;
use buzz_relay_mesh::{FencedHeader, MeshDatagram, RelayPeerTransport, RuntimeId};

use super::room::AudioRoomManager;

/// The slice of the session directory that huddle audio needs.
///
/// Implemented by the session-directory lane (Perci) over the Redis fenced CAS
/// lease. Kept narrow on purpose: audio only asks "who owns this huddle, and at
/// what generation?" — it never acquires, renews, or releases leases (that is
/// the owning pod's session layer). Returning [`None`] means "no live owner"
/// (the caller may then acquire, on the owner path).
pub trait HuddleOwnerDirectory: Send + Sync + 'static {
    /// Current `{owner_runtime_id, generation}` for a huddle session, or `None`
    /// if no live lease exists. Cheap/cached; called on the join path, not per
    /// frame.
    fn owner_of(&self, session_id: Uuid) -> Option<Ownership>;
}

/// A resolved huddle ownership snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ownership {
    /// Boot-unique mesh endpoint key of the pod currently holding the lease.
    pub owner_runtime_id: RuntimeId,
    /// Fenced generation of this ownership epoch; monotonic per session.
    pub generation: u64,
}

/// Tracks the highest generation this pod has observed per session, so stale
/// frames are rejected at every hop (fencing law). A session is a channel in a
/// community: channel UUIDs repeat across communities, and each community has
/// its own generation counter. Monotonic-only: a frame is
/// accepted iff its generation is `>=` the highest seen; observing a higher
/// generation advances the floor (and signals a takeover the caller may act on).
#[derive(Default)]
pub struct GenerationFloor {
    seen: dashmap::DashMap<(CommunityId, Uuid), u64>,
}

impl GenerationFloor {
    /// Create an empty floor (no sessions observed yet).
    pub fn new() -> Self {
        Self {
            seen: dashmap::DashMap::new(),
        }
    }

    /// Check a frame's generation against the floor for its session.
    ///
    /// - `Accept` — generation is current (`== floor`) or advances it (`>
    ///   floor`, a takeover we now pin).
    /// - `RejectStale { known }` — generation is below the floor; drop the
    ///   frame. This is the fence.
    pub fn check(
        &self,
        community_id: CommunityId,
        session_id: Uuid,
        generation: u64,
    ) -> FenceVerdict {
        use dashmap::mapref::entry::Entry;
        match self.seen.entry((community_id, session_id)) {
            Entry::Occupied(mut e) => {
                let known = *e.get();
                if generation < known {
                    FenceVerdict::RejectStale { known }
                } else {
                    if generation > known {
                        *e.get_mut() = generation;
                    }
                    FenceVerdict::Accept {
                        advanced: generation > known,
                    }
                }
            }
            Entry::Vacant(e) => {
                e.insert(generation);
                FenceVerdict::Accept { advanced: false }
            }
        }
    }

    /// Drop the floor of a torn-down epoch so a rejoin starts fresh. A floor
    /// above `generation` belongs to a newer owner and stays: teardown can run
    /// after the new owner's media has already arrived.
    pub fn forget(&self, community_id: CommunityId, session_id: Uuid, generation: u64) {
        self.seen
            .remove_if(&(community_id, session_id), |_, floor| *floor <= generation);
    }
}

/// Outcome of a fence check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FenceVerdict {
    /// Frame is live. `advanced` is true when it bumped the floor (takeover).
    Accept {
        /// True when this frame's generation exceeded the prior floor,
        /// signalling an ownership takeover the caller may act on.
        advanced: bool,
    },
    /// Frame is from a superseded generation; drop it.
    RejectStale {
        /// The highest generation observed for this session — the fence floor.
        known: u64,
    },
}

/// Handles inbound mesh media for huddles on this pod.
///
/// Registered as (part of) the relay's [`buzz_relay_mesh::InboundHandler`].
/// Datagrams are delivered to local room peers; the fence is enforced here so
/// no stale media reaches a client. The `HuddleControl` stream path (remote
/// peer registration) is driven from [`super::handler`] on join/leave and is
/// wired in a following change — this type owns the datagram half and the
/// shared fence state both halves consult.
pub struct MeshAudioRouter {
    rooms: Arc<AudioRoomManager>,
    fence: Arc<GenerationFloor>,
    local_runtime_id: RuntimeId,
}

impl MeshAudioRouter {
    /// Construct a router over this pod's rooms, tagged with the local runtime
    /// identity (used to distinguish owner vs non-owner delivery paths).
    pub fn new(rooms: Arc<AudioRoomManager>, local_runtime_id: RuntimeId) -> Self {
        Self::with_fence(rooms, local_runtime_id, Arc::new(GenerationFloor::new()))
    }

    /// Construct a router that enforces an externally owned generation floor.
    ///
    /// Used by the boot wiring (`mesh_boot::wire_mesh_consumers`) so the
    /// datagram hot path and session teardown (`GenerationFloor::forget`,
    /// reached via `MeshHandle::audio_fence`) consult exactly one floor.
    pub fn with_fence(
        rooms: Arc<AudioRoomManager>,
        local_runtime_id: RuntimeId,
        fence: Arc<GenerationFloor>,
    ) -> Self {
        Self {
            rooms,
            fence,
            local_runtime_id,
        }
    }

    /// Shared fence state, so the `HuddleControl` stream path (join/leave) and
    /// the datagram path enforce one generation floor per session.
    pub fn fence(&self) -> Arc<GenerationFloor> {
        Arc::clone(&self.fence)
    }

    /// This pod's mesh runtime identity.
    pub fn local_runtime_id(&self) -> RuntimeId {
        self.local_runtime_id
    }

    /// Deliver an inbound media datagram to the addressed local huddle.
    ///
    /// The payload is `[peer_index][client frame]` for protocol v1/v2, or
    /// `[peer_index][epoch][client frame]` for v3 — already prefixed by the
    /// sender (the owner, when fanning out to us; or a non-owner client's pod,
    /// when we are the owner). We fence, then push the payload into every
    /// *local* peer's audio sink **except** the peer whose index authored it,
    /// mirroring `broadcast_frame`'s "everyone but the sender" rule so a speaker
    /// never hears themselves.
    ///
    /// Returns the fence verdict for observability/tests, or `None` when the
    /// datagram could not be tied to one community. Does not itself
    /// re-fan across the mesh: if we are the owner, cross-pod fan-out happens
    /// through the remote peers' mesh sinks during `broadcast_frame`, so an
    /// owner-side inbound datagram only needs local delivery here.
    pub fn on_media_datagram(&self, dgram: &MeshDatagram) -> Option<FenceVerdict> {
        let session_id = dgram.fenced.session_id;
        let community_id = self.community_of(dgram)?;
        let verdict = self
            .fence
            .check(community_id, session_id, dgram.fenced.generation);
        if let FenceVerdict::RejectStale { known } = verdict {
            debug!(
                %session_id,
                frame_generation = dgram.fenced.generation,
                known_generation = known,
                "dropping stale-generation media datagram (fence)"
            );
            return Some(verdict);
        }

        let Some(room) = self.rooms.get(community_id, session_id) else {
            // No local room for this session: nothing to deliver to. Not an
            // error — membership can race a datagram in flight.
            return Some(verdict);
        };

        let Some((&author_index, rest)) = dgram.payload.split_first() else {
            warn!(%session_id, "empty media datagram payload — dropping");
            return Some(verdict);
        };
        // Reconstruct the exact versioned on-wire frame the local fan-out uses.
        // `rest` is the opaque client frame for v1/v2, or `[epoch][client frame]`
        // for v3; only `peer_index` (the author's routing index) is split off for
        // the skip-self check. Hand peers the already-prefixed bytes without
        // interpreting the negotiated payload shape.
        let mut prefixed = bytes::BytesMut::with_capacity(dgram.payload.len());
        prefixed.extend_from_slice(&[author_index]);
        prefixed.extend_from_slice(rest);
        let prefixed = prefixed.freeze();

        room.deliver_prefixed(author_index, prefixed);
        Some(verdict)
    }

    /// The community a datagram belongs to.
    ///
    /// Mesh peers are attested relays, so the id they name is server-to-server
    /// data, not client input. A pod running the release before the community
    /// field names none. It is then accepted only for the one local room of the
    /// channel, and only from the owner and generation that room admitted.
    /// Anything else is dropped before it can move a fence.
    fn community_of(&self, dgram: &MeshDatagram) -> Option<CommunityId> {
        match dgram.community_id {
            Some(community_id) => Some(CommunityId::from_uuid(community_id)),
            None => self
                .rooms
                .get_unambiguous_by_channel(dgram.fenced.session_id)
                .filter(|room| room.is_admitted_fence(&dgram.fenced))
                .map(|room| room.community_id),
        }
    }
}

/// Sends one huddle's media to one pod. Every datagram gets the huddle's
/// community and fence, and the next sequence number.
pub struct HuddleMediaSender {
    transport: Arc<dyn RelayPeerTransport>,
    to: RuntimeId,
    community_id: CommunityId,
    fenced: FencedHeader,
    /// Per-datagram monotonic sequence for loss/reorder observability.
    seq: u64,
}

impl HuddleMediaSender {
    /// Build a sender whose sequence starts at zero.
    pub fn new(
        transport: Arc<dyn RelayPeerTransport>,
        to: RuntimeId,
        community_id: CommunityId,
        fenced: FencedHeader,
    ) -> Self {
        Self {
            transport,
            to,
            community_id,
            fenced,
            seq: 0,
        }
    }

    /// The session fence stamped on every datagram.
    pub fn fenced(&self) -> FencedHeader {
        self.fenced
    }

    /// Send one already-prefixed payload. A disconnected peer or an oversize
    /// frame drops it: realtime audio never blocks on one bad link.
    pub fn send(&mut self, payload: Vec<u8>) {
        let dgram = MeshDatagram {
            community_id: Some(*self.community_id.as_uuid()),
            fenced: self.fenced,
            seq: self.seq,
            payload,
        };
        self.seq = self.seq.wrapping_add(1);
        if let Err(e) = self.transport.send_datagram(self.to, dgram) {
            debug!(to = %self.to, "huddle media datagram send failed: {e}");
        }
    }
}

/// A sink that forwards a remote peer's fanned-out frames onto the mesh.
///
/// Constructed on the owner pod for each *remote* participant: the owner's
/// `Room` sees the remote peer as an ordinary [`AudioPeer`] whose `audio_tx`
/// feeds this task, which sends each frame to the pod that hosts that
/// participant.
pub fn spawn_remote_peer_sink(mut sender: HuddleMediaSender, mut frames: mpsc::Receiver<Bytes>) {
    tokio::spawn(async move {
        while let Some(frame) = frames.recv().await {
            sender.send(frame.to_vec());
        }
        debug!(to = %sender.to, "remote peer sink closed");
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rt(b: u8) -> RuntimeId {
        RuntimeId([b; 32])
    }

    fn community(id: u128) -> CommunityId {
        CommunityId::from_uuid(Uuid::from_u128(id))
    }

    fn fenced(session: Uuid, generation: u64) -> FencedHeader {
        FencedHeader {
            session_id: session,
            generation,
            owner_runtime_id: rt(0xAA),
        }
    }

    fn media(
        community_id: Option<CommunityId>,
        session: Uuid,
        generation: u64,
        payload: Vec<u8>,
    ) -> MeshDatagram {
        MeshDatagram {
            community_id: community_id.map(|id| *id.as_uuid()),
            fenced: fenced(session, generation),
            seq: 0,
            payload,
        }
    }

    /// One community's room for `channel`, with one local listener. The frames
    /// under test are authored by index 9, so the listener must hear them.
    struct Listener {
        community_id: CommunityId,
        peer_id: Uuid,
        audio_rx: mpsc::Receiver<Bytes>,
    }

    impl Listener {
        fn join(rooms: &AudioRoomManager, community_id: CommunityId, channel: Uuid) -> Self {
            let (peer_id, _, _, audio_rx, _, _) = rooms
                .get_or_create(community_id, channel)
                .add_peer("listener".into(), 1)
                .expect("room admits the listener");
            Self {
                community_id,
                peer_id,
                audio_rx,
            }
        }

        fn room(&self, rooms: &AudioRoomManager, channel: Uuid) -> Arc<super::super::room::Room> {
            rooms.get(self.community_id, channel).expect("room exists")
        }

        fn leave(&self, rooms: &AudioRoomManager, channel: Uuid) {
            let room = self.room(rooms, channel);
            room.remove_peer(self.peer_id);
            assert!(rooms.cleanup_if_empty(&room));
        }

        fn heard(&mut self) -> Option<Bytes> {
            self.audio_rx.try_recv().ok()
        }
    }

    /// Two communities whose channels share one UUID, both with a live room.
    fn colliding_rooms() -> (Arc<AudioRoomManager>, MeshAudioRouter, Uuid, [Listener; 2]) {
        let rooms = Arc::new(AudioRoomManager::new());
        let router = MeshAudioRouter::new(Arc::clone(&rooms), rt(1));
        let channel = Uuid::new_v4();
        let listeners = [1, 2].map(|id| Listener::join(&rooms, community(id), channel));
        (rooms, router, channel, listeners)
    }

    #[test]
    fn fence_accepts_first_and_equal_and_higher() {
        let f = GenerationFloor::new();
        let s = Uuid::new_v4();
        assert_eq!(
            f.check(community(1), s, 5),
            FenceVerdict::Accept { advanced: false }
        );
        assert_eq!(
            f.check(community(1), s, 5),
            FenceVerdict::Accept { advanced: false }
        );
        assert_eq!(
            f.check(community(1), s, 6),
            FenceVerdict::Accept { advanced: true }
        );
    }

    #[test]
    fn fence_rejects_stale_after_advance() {
        let f = GenerationFloor::new();
        let s = Uuid::new_v4();
        assert_eq!(
            f.check(community(1), s, 10),
            FenceVerdict::Accept { advanced: false }
        );
        // A late frame from the superseded generation is rejected.
        assert_eq!(
            f.check(community(1), s, 9),
            FenceVerdict::RejectStale { known: 10 }
        );
        // The floor is unchanged by a rejected frame.
        assert_eq!(
            f.check(community(1), s, 10),
            FenceVerdict::Accept { advanced: false }
        );
    }

    #[test]
    fn fence_is_per_session() {
        let f = GenerationFloor::new();
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        assert_eq!(
            f.check(community(1), a, 7),
            FenceVerdict::Accept { advanced: false }
        );
        // A different session starts its own floor.
        assert_eq!(
            f.check(community(1), b, 1),
            FenceVerdict::Accept { advanced: false }
        );
        assert_eq!(
            f.check(community(1), a, 6),
            FenceVerdict::RejectStale { known: 7 }
        );
    }

    /// Each community has its own generation counter, so a high generation in
    /// one must not fence the same channel UUID in another, and closing one
    /// must not reopen the other to stale frames.
    #[test]
    fn fence_is_per_community() {
        let f = GenerationFloor::new();
        let s = Uuid::new_v4();
        let fresh = FenceVerdict::Accept { advanced: false };
        assert_eq!(f.check(community(1), s, 50), fresh);
        assert_eq!(f.check(community(2), s, 1), fresh);

        f.forget(community(2), s, 1);
        assert_eq!(
            f.check(community(1), s, 49),
            FenceVerdict::RejectStale { known: 50 }
        );
    }

    #[test]
    fn fence_forget_resets_floor() {
        let f = GenerationFloor::new();
        let s = Uuid::new_v4();
        f.check(community(1), s, 20);
        f.forget(community(1), s, 20);
        // After forget, a lower generation is accepted as a fresh floor —
        // used on room-end/teardown so a rejoin isn't fenced by a dead session.
        assert_eq!(
            f.check(community(1), s, 3),
            FenceVerdict::Accept { advanced: false }
        );
    }

    /// The new owner's media can arrive before the old epoch's teardown runs.
    #[test]
    fn fence_forget_keeps_a_newer_floor() {
        let f = GenerationFloor::new();
        let s = Uuid::new_v4();
        f.check(community(1), s, 8);
        f.forget(community(1), s, 7);
        assert_eq!(
            f.check(community(1), s, 7),
            FenceVerdict::RejectStale { known: 8 }
        );
    }

    #[test]
    fn router_drops_stale_datagram_without_delivering() {
        let (_rooms, router, channel, [mut listener, _]) = colliding_rooms();
        let a = Some(listener.community_id);
        let live = media(a, channel, 5, vec![9, 1]);
        assert!(matches!(
            router.on_media_datagram(&live),
            Some(FenceVerdict::Accept { .. })
        ));
        assert_eq!(listener.heard(), Some(Bytes::from_static(&[9, 1])));

        let stale = media(a, channel, 4, vec![9, 2]);
        assert_eq!(
            router.on_media_datagram(&stale),
            Some(FenceVerdict::RejectStale { known: 5 })
        );
        assert_eq!(listener.heard(), None);
    }

    #[test]
    fn router_tolerates_missing_room_and_empty_payload() {
        let (_rooms, router, channel, [listener, _]) = colliding_rooms();
        let a = Some(listener.community_id);
        for datagram in [
            media(a, Uuid::new_v4(), 1, vec![7, 8]),
            media(a, channel, 1, vec![]),
        ] {
            assert!(matches!(
                router.on_media_datagram(&datagram),
                Some(FenceVerdict::Accept { .. })
            ));
        }
    }

    /// Both rooms are live: each community hears its own frame and no other,
    /// although their generations are far apart.
    #[test]
    fn router_delivers_only_to_the_named_community() {
        let (_rooms, router, channel, [mut a, mut b]) = colliding_rooms();
        router.on_media_datagram(&media(Some(a.community_id), channel, 50, vec![9, 0xA]));
        router.on_media_datagram(&media(Some(b.community_id), channel, 1, vec![9, 0xB]));

        assert_eq!(a.heard(), Some(Bytes::from_static(&[9, 0xA])));
        assert_eq!(b.heard(), Some(Bytes::from_static(&[9, 0xB])));
        assert_eq!((a.heard(), b.heard()), (None, None));
    }

    /// One community's room has closed here, so the channel UUID now names a
    /// single room. A frame still in flight for the closed one must not reach
    /// it.
    #[test]
    fn router_drops_late_datagram_after_its_community_left() {
        let (rooms, router, channel, [a, mut b]) = colliding_rooms();
        a.leave(&rooms, channel);

        router.on_media_datagram(&media(Some(a.community_id), channel, 3, vec![9, 0xA]));
        assert_eq!(b.heard(), None);
    }

    /// A pod on the previous release names no community. Its frames keep
    /// working while the channel UUID names one room, and drop when it names
    /// two.
    #[test]
    fn router_accepts_unnamed_community_only_when_unambiguous() {
        let (rooms, router, channel, [a, mut b]) = colliding_rooms();
        b.room(&rooms, channel).admit_fence(fenced(channel, 3));
        let unnamed = media(None, channel, 3, vec![9, 0xB]);
        assert_eq!(router.on_media_datagram(&unnamed), None);
        assert_eq!(b.heard(), None);

        a.leave(&rooms, channel);
        assert!(router.on_media_datagram(&unnamed).is_some());
        assert_eq!(b.heard(), Some(Bytes::from_static(&[9, 0xB])));
    }

    /// Community A's huddle has closed here, but its unnamed frames are still
    /// in flight and B is the only room left. They must not reach B or raise
    /// B's floor, or B would stay silent, even after its owner drains and it
    /// rejoins. Holds with B's owner on another pod and on this one.
    #[test]
    fn late_unnamed_datagram_cannot_fence_out_another_community() {
        for owner in [rt(0xAA), rt(1)] {
            let (rooms, router, channel, [a, mut b]) = colliding_rooms();
            let community_b = b.community_id;
            let epoch = |generation, owner_runtime_id| FencedHeader {
                owner_runtime_id,
                ..fenced(channel, generation)
            };
            let unnamed = |fenced| MeshDatagram {
                fenced,
                ..media(None, channel, 0, vec![9, 0xF])
            };
            a.leave(&rooms, channel);

            // Nothing was admitted across pods yet, so nothing can match.
            assert_eq!(router.on_media_datagram(&unnamed(epoch(1, owner))), None);

            for generation in [1, 2] {
                b.room(&rooms, channel)
                    .admit_fence(epoch(generation, owner));
                // A registration that finishes late changes nothing.
                b.room(&rooms, channel)
                    .admit_fence(epoch(generation - 1, owner));
                for late in [epoch(7, rt(7)), epoch(generation, rt(7)), epoch(7, owner)] {
                    assert_eq!(router.on_media_datagram(&unnamed(late)), None);
                    assert_eq!(b.heard(), None);
                }
                let own = epoch(generation, owner);
                for datagram in [
                    unnamed(own),
                    media(Some(community_b), channel, generation, vec![9, 0xF]),
                ] {
                    assert!(matches!(
                        router.on_media_datagram(&datagram),
                        Some(FenceVerdict::Accept { .. })
                    ));
                    assert_eq!(b.heard(), Some(Bytes::from_static(&[9, 0xF])));
                }

                // B's owner drains: teardown, then the client rejoins.
                router.fence().forget(community_b, channel, generation);
                b.leave(&rooms, channel);
                b = Listener::join(&rooms, community_b, channel);
            }
        }
    }
}
