//! Relay startup wiring for the inter-relay mesh (`BUZZ_MESH` seam).
//!
//! [`boot_mesh`] is the ONLY place the relay constructs mesh machinery. It
//! returns `None` — and touches nothing — when `BUZZ_MESH=off`, so mesh-off
//! deployments stay byte-identical to a relay built before this module
//! existed. When enabled, it:
//!
//! 1. binds the iroh endpoint on `BUZZ_MESH_BIND_ADDR` (boot-unique keypair =
//!    boot-unique `RuntimeId`),
//! 2. publishes a relay-key-attested [`ReadyRecord`] to the Redis ready
//!    registry and starts the readiness-gated heartbeat,
//! 3. starts the [`MeshRuntime`] loops (accept, reconcile/dial, gossip) and
//!    runs one immediate reconcile pass so seed peers are dialed at boot,
//! 4. spawns a drain watcher: when the relay's `shutting_down` flag flips,
//!    membership gossips `draining=true`, locally-owned huddle leases are
//!    generation-fenced drained, and the heartbeat clears the registry record.
//!
//! Consumers (huddle control plane, reliable-stream tunnels) reach the mesh
//! exclusively through [`MeshHandle`] via `AppState::mesh()` — `None` means
//! "behave exactly like a single-instance relay."

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use crate::settings::registry::EnvSnapshot;

use buzz_relay_mesh::endpoint::MeshEndpoint;
use buzz_relay_mesh::gossip::GossipRecord;
use buzz_relay_mesh::registry::{ReadyRecord, ReadyRegistry};
use buzz_relay_mesh::{
    GoodbyeReason, InboundHandler, MeshDatagram, MeshMembership, MeshRuntime, MeshStatus,
    MeshStream, Profile, RelayMeshMembership, RelayPeerTransport, RuntimeId, StreamHello,
    StreamRole,
};

use crate::config::Config;
use crate::startup_steps::{StartupStep, StepTimer};
use crate::tunnel::directory::SessionDirectory;
use crate::tunnel::reliable::{ReliableFrame, ReliableInbound, ReliableStreamRouter};

/// Handler for one inbound session-stream profile. Called on the accept task;
/// implementations must hand off promptly (spawn) rather than block.
pub type SessionStreamHandler = Box<dyn Fn(RuntimeId, StreamHello, MeshStream) + Send + Sync>;

/// Handler for inbound realtime-media datagrams.
pub type DatagramHandler = Box<dyn Fn(RuntimeId, MeshDatagram) + Send + Sync>;

/// The single [`InboundHandler`] slot owner: fans inbound mesh traffic out to
/// per-profile consumers.
///
/// The transport has exactly one inbound slot (`set_inbound`), but two lanes
/// consume session streams (`HuddleControl`, `ReliableStream`) and one
/// consumes datagrams (`RealtimeMedia`). This dispatcher is installed once by
/// [`boot_mesh`]; consumers register their entrypoints afterwards via the
/// `register_*` methods on [`MeshHandle`]'s dispatcher. Traffic arriving
/// before a slot is registered is logged and dropped — a bounded boot-window
/// race; fencing makes the peer's retry safe.
#[derive(Clone, Default)]
pub struct MeshInboundDispatcher {
    slots: Arc<DispatcherSlots>,
}

#[derive(Default)]
struct DispatcherSlots {
    huddle_control: OnceLock<SessionStreamHandler>,
    reliable_stream: OnceLock<SessionStreamHandler>,
    datagrams: OnceLock<DatagramHandler>,
}

impl MeshInboundDispatcher {
    /// Register the `HuddleControl` session-stream consumer (huddle join lane).
    /// First registration wins; later calls are logged and ignored.
    pub fn register_huddle_control(&self, handler: SessionStreamHandler) {
        if self.slots.huddle_control.set(handler).is_err() {
            tracing::warn!("mesh dispatcher: huddle_control handler already registered — ignored");
        }
    }

    /// Register the `ReliableStream` session-stream consumer (goose/berd lane).
    pub fn register_reliable_stream(&self, handler: SessionStreamHandler) {
        if self.slots.reliable_stream.set(handler).is_err() {
            tracing::warn!("mesh dispatcher: reliable_stream handler already registered — ignored");
        }
    }

    /// Register the realtime-media datagram consumer (huddle audio fan-out).
    pub fn register_datagrams(&self, handler: DatagramHandler) {
        if self.slots.datagrams.set(handler).is_err() {
            tracing::warn!("mesh dispatcher: datagram handler already registered — ignored");
        }
    }
}

impl InboundHandler for MeshInboundDispatcher {
    fn on_datagram(&self, from: RuntimeId, dgram: MeshDatagram) {
        match self.slots.datagrams.get() {
            Some(handler) => handler(from, dgram),
            None => tracing::warn!(
                peer = %from,
                "mesh dispatcher: datagram before handler registration — dropped"
            ),
        }
    }

    fn on_session_stream(&self, from: RuntimeId, hello: StreamHello, stream: MeshStream) {
        let StreamRole::Session { profile, .. } = &hello.role else {
            // Control streams are consumed inside the runtime and never reach
            // the inbound slot; anything else here is a peer bug.
            tracing::warn!(peer = %from, "mesh dispatcher: non-session stream role — dropped");
            return;
        };
        let slot = match profile {
            Profile::HuddleControl => &self.slots.huddle_control,
            Profile::ReliableStream => &self.slots.reliable_stream,
            Profile::RealtimeMedia => {
                // Datagram-only profile: a *stream* claiming it is a protocol
                // violation, never a valid session.
                tracing::warn!(
                    peer = %from,
                    "mesh dispatcher: RealtimeMedia arrived as a stream (datagram-only profile) — rejected"
                );
                return;
            }
        };
        match slot.get() {
            Some(handler) => handler(from, hello, stream),
            None => tracing::warn!(
                peer = %from,
                ?profile,
                "mesh dispatcher: session stream before handler registration — dropped"
            ),
        }
    }
}

/// Everything a mesh consumer needs, as one bundle.
#[derive(Clone)]
pub struct MeshHandle {
    /// Redis fenced session directory — the ownership arbiter.
    pub directory: SessionDirectory,
    /// Fenced byte transport to peer runtimes.
    pub transport: Arc<dyn RelayPeerTransport>,
    /// Routing hints: who is alive / draining / dialable.
    pub membership: Arc<dyn RelayMeshMembership>,
    /// This runtime's boot-unique mesh identity.
    pub local_runtime_id: RuntimeId,
    /// Per-profile inbound registration: consumers call
    /// `dispatcher.register_*` to receive their profile's traffic. The
    /// dispatcher itself is already installed as the transport's single
    /// inbound slot by [`boot_mesh`].
    pub dispatcher: MeshInboundDispatcher,
    /// The single local generation floor for huddle audio. Owned here and
    /// shared so the datagram receive path ([`MeshAudioRouter`], constructed
    /// with this same `Arc` by [`wire_mesh_consumers`]) and the non-owner
    /// teardown path (`audio::handler`) consult and clear ONE floor — a
    /// private floor per consumer would let a torn-down session keep
    /// suppressing a rejoin. It is a *local stale-frame guard only*: Redis
    /// fenced CAS remains the ownership arbiter; `forget` clears local
    /// suppression after teardown and never authorizes ownership.
    ///
    /// [`MeshAudioRouter`]: crate::audio::mesh::MeshAudioRouter
    pub audio_fence: Arc<crate::audio::mesh::GenerationFloor>,
    /// The running mesh (status snapshots, shutdown).
    runtime: MeshRuntime,
    /// Per-room huddle owner-lease coordination. Shared with the WS-join owner
    /// path (via `AppState::mesh()`) so the connection that wins the Redis CAS
    /// installs one renewer per room, and with the `HuddleControlAcceptor` (via
    /// [`Self::wire_consumers`]) so inbound control loops fan that renewer's
    /// owner-loss signal. One registry per pod; single source of owner truth.
    pub owners: Arc<crate::audio::join::HuddleOwnerRegistry>,

    /// Test-only directory seam. When `Some`, `effective_directory` returns
    /// this `Arc<dyn HuddleDirectory>` instead of `self.directory`, so handler
    /// tests can inject a `FakeDir` without a live Redis connection.
    ///
    /// Production code never sets this field. Use `for_test_only` to build a
    /// handle with an injected directory, and `effective_directory` where the
    /// real handler reads the directory.
    #[cfg(test)]
    pub(crate) test_directory: Option<Arc<dyn crate::audio::join::HuddleDirectory>>,
}

impl MeshHandle {
    /// The effective directory for `resolve_join_owner_ready`.
    ///
    /// In production, always `&self.directory`. In test builds, returns the
    /// injected `test_directory` when present — this makes the B1 caller
    /// witness possible without a live Redis connection.
    pub(crate) fn effective_directory(&self) -> &dyn crate::audio::join::HuddleDirectory {
        #[cfg(test)]
        if let Some(d) = &self.test_directory {
            return d.as_ref();
        }
        &self.directory
    }

    /// Construct a minimal `MeshHandle` for handler tests that need a live
    /// mesh (e.g. to reach the B1 owner-release path) without a Redis
    /// connection. The caller must call [`Self::with_test_directory`] afterwards
    /// to inject a fake directory — construction is split so the caller can
    /// use `self.local_runtime_id` to build the scripted directory.
    ///
    /// The returned handle installs no inbound consumers; background loops
    /// bind on loopback and run idle (no peers are dialed).
    #[cfg(test)]
    pub(crate) async fn for_test_only(
        owners: Arc<crate::audio::join::HuddleOwnerRegistry>,
    ) -> Self {
        use std::net::{IpAddr, Ipv4Addr, SocketAddr};

        use buzz_relay_mesh::gossip::GossipRecord;

        let loopback = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
        let endpoint = buzz_relay_mesh::endpoint::MeshEndpoint::bind(loopback)
            .await
            .expect("for_test_only: loopback endpoint");
        let runtime_id = endpoint.runtime_id();
        let record = GossipRecord::new(runtime_id, vec![], 1);
        let membership = MeshMembership::new(record);
        let runtime = MeshRuntime::start(endpoint, membership.clone(), None);
        let membership_arc: Arc<dyn RelayMeshMembership> = Arc::new(membership);

        struct NoopTransport;
        impl RelayPeerTransport for NoopTransport {
            fn send_datagram(
                &self,
                _to: RuntimeId,
                _dgram: MeshDatagram,
            ) -> Result<(), buzz_relay_mesh::MeshError> {
                Ok(())
            }
            fn open_session_stream(
                &self,
                _to: RuntimeId,
                _hello: StreamHello,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<Output = Result<MeshStream, buzz_relay_mesh::MeshError>>
                        + Send
                        + '_,
                >,
            > {
                Box::pin(async { Err(buzz_relay_mesh::MeshError::Transport("noop".into())) })
            }
            fn set_inbound(&self, _handler: Box<dyn InboundHandler>) {}
        }

        let transport: Arc<dyn RelayPeerTransport> = Arc::new(NoopTransport);
        let pool = buzz_pubsub::redis_connection("redis://127.0.0.1:1") // never dialed
            .expect("for_test_only: lazy redis connection");

        MeshHandle {
            directory: SessionDirectory::new(pool),
            transport,
            membership: membership_arc,
            local_runtime_id: runtime_id,
            dispatcher: MeshInboundDispatcher::default(),
            audio_fence: Arc::new(crate::audio::mesh::GenerationFloor::new()),
            runtime,
            owners,
            test_directory: None,
        }
    }

    /// Inject a scripted [`HuddleDirectory`] into this handle so that
    /// [`Self::effective_directory`] returns it. Call after [`Self::for_test_only`]
    /// once you have `self.local_runtime_id` to build the scripted directory.
    ///
    /// [`HuddleDirectory`]: crate::audio::join::HuddleDirectory
    #[cfg(test)]
    pub(crate) fn with_test_directory(
        mut self,
        directory: Arc<dyn crate::audio::join::HuddleDirectory>,
    ) -> Self {
        self.test_directory = Some(directory);
        self
    }

    /// Live `/_mesh` status snapshot.
    pub fn status(&self) -> MeshStatus {
        self.runtime.membership().status()
    }

    /// Register the per-profile inbound consumers on this handle's dispatcher.
    ///
    /// Called once from `main.rs` right after [`boot_mesh`]; see
    /// [`wire_mesh_consumers`] for what gets wired.
    pub fn wire_consumers(
        &self,
        rooms: Arc<crate::audio::AudioRoomManager>,
        demo_echo: bool,
        shutting_down: Arc<AtomicBool>,
    ) {
        wire_mesh_consumers(
            &self.dispatcher,
            self.directory.clone(),
            Arc::clone(&self.transport),
            self.local_runtime_id,
            Arc::clone(&self.audio_fence),
            rooms,
            Arc::clone(&self.owners),
            demo_echo,
            shutting_down,
        )
    }
}

/// Wire the three inbound mesh lanes to their consumers.
///
/// - `RealtimeMedia` datagrams → [`MeshAudioRouter`] fan-in, constructed with
///   the handle's shared `audio_fence` so the datagram hot path and huddle
///   teardown (`GenerationFloor::forget`) enforce exactly one floor.
/// - `HuddleControl` streams → [`HuddleControlAcceptor::accept_inbound`]
///   (owner-side register/unregister control loop).
/// - `ReliableStream` streams → [`ReliableStreamRouter::accept_inbound`], then
///   either the `BUZZ_MESH_DEMO_ECHO` consumer (testbed evidence runs: echo
///   every validated `Data` frame back) or accept/log/close (default — no
///   product session consumer is wired yet).
///
/// Owner-side lease renewal is NOT spawned here: `spawn_observable_renewer`
/// attaches on the *join* path's [`ReliableJoin::Owned`] arm (the pod that
/// acquires the lease renews it), which lands with the first product session
/// consumer. Inbound acceptance never owns a lease, so it never renews one.
///
/// Takes parts rather than `&MeshHandle` so tests can wire a dispatcher
/// without standing up a live `MeshRuntime`.
///
/// [`MeshAudioRouter`]: crate::audio::mesh::MeshAudioRouter
/// [`HuddleControlAcceptor::accept_inbound`]: crate::audio::join::HuddleControlAcceptor::accept_inbound
/// [`ReliableJoin::Owned`]: crate::tunnel::reliable::ReliableJoin::Owned
#[allow(clippy::too_many_arguments)] // boot-only parts bundle, one caller + tests
pub fn wire_mesh_consumers(
    dispatcher: &MeshInboundDispatcher,
    directory: SessionDirectory,
    transport: Arc<dyn RelayPeerTransport>,
    local_runtime_id: RuntimeId,
    audio_fence: Arc<crate::audio::mesh::GenerationFloor>,
    rooms: Arc<crate::audio::AudioRoomManager>,
    owners: Arc<crate::audio::join::HuddleOwnerRegistry>,
    demo_echo: bool,
    shutting_down: Arc<AtomicBool>,
) {
    // RealtimeMedia datagrams: huddle media fan-in over the shared fence.
    // `on_media_datagram` is synchronous and non-blocking (fence check +
    // local room delivery), so it runs inline on the accept task.
    let audio_router = crate::audio::mesh::MeshAudioRouter::with_fence(
        Arc::clone(&rooms),
        local_runtime_id,
        audio_fence,
    );
    dispatcher.register_datagrams(Box::new(move |_from, dgram| {
        audio_router.on_media_datagram(&dgram);
    }));

    // HuddleControl streams: owner-side peer registration for cross-pod
    // huddles. The acceptor validates structurally, then Redis-fences every
    // stateful frame in its control loop.
    let acceptor = Arc::new(crate::audio::join::HuddleControlAcceptor::new(
        rooms,
        Arc::clone(&transport),
        Arc::new(directory.clone()),
        local_runtime_id,
        Arc::clone(&owners),
    ));
    dispatcher.register_huddle_control(Box::new(move |from, hello, stream| {
        let acceptor = Arc::clone(&acceptor);
        tokio::spawn(async move {
            // The acceptor reads this room's owner-loss signal from the shared
            // `HuddleOwnerRegistry` (installed by the local `LocalOwner` join
            // arm). Inbound acceptance owns no lease of its own; it only fans a
            // lease this pod owns into the control loop it serves.
            if let Err(e) = acceptor.accept_inbound(from, hello, stream).await {
                tracing::warn!(peer = %from, "huddle-control stream ended with error: {e}");
            }
        });
    }));

    // ReliableStream streams: owner-side accept. Every session is fence-
    // validated on accept; what happens after depends on the wired consumer.
    let reliable = Arc::new(ReliableStreamRouter::new(
        directory,
        transport,
        local_runtime_id,
    ));
    dispatcher.register_reliable_stream(Box::new(move |from, hello, stream| {
        let router = Arc::clone(&reliable);
        let shutting_down = Arc::clone(&shutting_down);
        tokio::spawn(async move {
            let inbound = match router.accept_inbound(from, hello, stream).await {
                Ok(inbound) => inbound,
                Err(e) => {
                    tracing::warn!(peer = %from, "reliable stream rejected: {e}");
                    return;
                }
            };
            if demo_echo {
                run_demo_echo(router.directory().clone(), inbound, shutting_down).await;
            } else {
                tracing::info!(
                    session_id = %inbound.fenced.session_id,
                    peer = %inbound.from,
                    "reliable stream accepted; no session consumer wired — closing"
                );
            }
        });
    }));
}

/// `BUZZ_MESH_DEMO_ECHO` consumer: echo every validated `Data` frame back to
/// the sender. A transport/session-routing smoke for cross-pod evidence runs —
/// each echoed frame proves fenced validation (Redis directory hit included)
/// on the owner and delivery in both mesh directions. Not a product flow.
/// `pub(crate)` so the join-side probe (`api::mesh_demo`) can exercise the
/// real consumer in its round-trip test.
pub(crate) async fn run_demo_echo(
    directory: SessionDirectory,
    inbound: ReliableInbound,
    shutting_down: Arc<AtomicBool>,
) {
    let session_id = inbound.fenced.session_id;
    let peer = inbound.from;
    let mut stream = inbound.stream;
    tracing::info!(%session_id, %peer, "mesh demo echo: session open");
    let mut drain_tick = tokio::time::interval(std::time::Duration::from_millis(100));
    loop {
        let frame = {
            // A receive can consume bytes before waiting on Redis validation.
            // Keep it alive across housekeeping ticks; only shutdown may cancel it.
            let recv = stream.recv_validated(&directory);
            tokio::pin!(recv);
            loop {
                tokio::select! {
                    _ = drain_tick.tick() => {
                        if shutting_down.load(Ordering::Relaxed) {
                            break None;
                        }
                    }
                    frame = &mut recv => break Some(frame),
                }
            }
        };
        // The pending receive and its mutable stream borrow have ended before
        // the drain response or next echo uses the stream.
        let Some(frame) = frame else {
            if let Some(community_id) = stream.community_id() {
                if let Err(e) = stream
                    .send_goodbye(community_id, GoodbyeReason::Draining)
                    .await
                {
                    tracing::warn!(%session_id, "mesh demo echo: draining goodbye failed: {e}");
                } else {
                    tracing::info!(%session_id, "mesh demo echo: sent draining goodbye");
                }
            } else {
                let _ = stream.finish();
                tracing::info!(%session_id, "mesh demo echo: drain before community latch — closing");
            }
            return;
        };
        match frame {
            Ok(Some(ReliableFrame::Data(payload))) => {
                // recv_validated latched the community from the frame it just
                // validated, so it is always present here.
                let Some(community_id) = stream.community_id() else {
                    tracing::warn!(%session_id, "demo echo: no community after validated Data");
                    return;
                };
                if let Err(e) = stream.send_bytes(community_id, &payload).await {
                    tracing::warn!(%session_id, "demo echo: send failed: {e}");
                    return;
                }
            }
            Ok(Some(ReliableFrame::Goodbye(reason))) => {
                tracing::info!(%session_id, ?reason, "mesh demo echo: goodbye");
                return;
            }
            Ok(None) => {
                tracing::info!(%session_id, "mesh demo echo: stream closed");
                return;
            }
            Err(e) => {
                tracing::warn!(%session_id, "mesh demo echo: recv failed: {e}");
                return;
            }
        }
    }
}

/// Wire protocol version advertised in registry/gossip records.
const PROTO_VERSION: u16 = buzz_relay_mesh::WIRE_VERSION as u16;

/// Capabilities advertised by this build. Everything listed ships in the same
/// binary, so the list is static.
pub(crate) fn capabilities() -> Vec<String> {
    vec![
        "reliable-stream".to_string(),
        "realtime-media".to_string(),
        "huddle-control".to_string(),
        crate::audio::join::HUDDLE_COMMIT_PHASE_CAPABILITY.to_string(),
        buzz_relay_mesh::wire::COMMUNITY_DATAGRAM_CAPABILITY.to_string(),
    ]
}

/// Addresses peers should dial, in preference order:
/// `BUZZ_MESH_ADVERTISE_ADDR` (explicit, classic-LB shapes) →
/// `POD_IP` + actual bound port (k8s Downward API, zero RBAC) →
/// every IP transport addr the endpoint reports (dev/local).
fn advertise_addrs(endpoint: &MeshEndpoint, env: &EnvSnapshot) -> Vec<String> {
    let ip_addrs = endpoint.ip_addrs();
    let bound_port = ip_addrs.first().map(|sock| sock.port()).unwrap_or(0);
    if let Some(addr) = crate::process_env::mesh_advertise_addr(
        env.var(crate::settings::MESH_ADVERTISE_ADDR.name)
            .ok()
            .as_deref(),
        env.var(crate::settings::POD_IP.name).ok().as_deref(),
        bound_port,
    ) {
        return vec![addr];
    }

    ip_addrs.iter().map(|sock| sock.to_string()).collect()
}

/// Boot the mesh, or return `None` when `BUZZ_MESH=off`.
///
/// Never fatal to relay startup by policy? No — a *misconfigured* enabled mesh
/// fails loudly (bind failure, Redis unreachable at publish). An operator who
/// sets `BUZZ_MESH=on` wants the mesh or wants to know why not; silently
/// booting meshless would be the same class of bug as silently dropping to a
/// default tenant.
pub async fn boot_mesh(
    config: &Config,
    env: &EnvSnapshot,
    redis_pool: buzz_pubsub::RedisConnection,
    db: buzz_db::Db,
    relay_keypair: &nostr::Keys,
    shutting_down: Arc<AtomicBool>,
) -> anyhow::Result<Option<MeshHandle>> {
    if !config.mesh.enabled {
        tracing::info!("mesh disabled (BUZZ_MESH is not 'on') — single-instance behavior");
        return Ok(None);
    }

    // Each await that can stall boot is its own startup step, so a pod stuck
    // in `mesh_boot` also shows which part (see `startup_steps`).
    let step = StepTimer::start(StartupStep::MeshBind);
    let endpoint = MeshEndpoint::bind(config.mesh.bind_addr)
        .await
        .map_err(|e| {
            anyhow::anyhow!(
                "mesh endpoint bind on {} failed: {e}",
                config.mesh.bind_addr
            )
        })?;
    step.finish();
    let runtime_id = endpoint.runtime_id();
    let addrs = advertise_addrs(&endpoint, env);
    tracing::info!(
        runtime_id = %runtime_id,
        bind_addr = %config.mesh.bind_addr,
        advertise_addrs = ?addrs,
        "mesh endpoint bound"
    );

    let mut local_record = GossipRecord::new(runtime_id, addrs.clone(), PROTO_VERSION);
    local_record.capabilities = capabilities();
    // Anchor ready-record acceptance to this deployment's relay identity: all
    // pods share the relay signing key, so a seed attested by any other key is
    // foreign and rejected (Wren's review — possession is not authorization).
    let membership = MeshMembership::new(local_record)
        .with_expected_relay_pubkey(relay_keypair.public_key().to_hex());

    let registry = ReadyRegistry::new(redis_pool.clone(), config.mesh.registry_refresh);
    let ready_record = ReadyRecord::new(
        runtime_id,
        relay_keypair,
        addrs,
        PROTO_VERSION,
        capabilities(),
    );

    // First publish is part of boot: if Redis can't take the attested record,
    // peers can never find us — fail loudly now, not quietly forever.
    let step = StepTimer::start(StartupStep::MeshPublish);
    registry
        .publish_ready(&ready_record)
        .await
        .map_err(|e| anyhow::anyhow!("mesh ready-registry publish failed: {e}"))?;
    step.finish();
    tracing::info!(runtime_id = %runtime_id, "mesh ready record published");

    // The heartbeat is shutdown-gated only. Readiness terms deliberately do
    // not gate mesh publication; shutdown clears the record.
    let hb_flag = Arc::clone(&shutting_down);
    buzz_relay_mesh::runtime::spawn_registry_heartbeat(
        registry.clone(),
        ready_record,
        Arc::new(move || !hb_flag.load(Ordering::Relaxed)),
    );

    let runtime = MeshRuntime::start(endpoint, membership, Some(registry));
    let owners = Arc::new(crate::audio::join::HuddleOwnerRegistry::new());
    // Dial seed peers now rather than waiting for the first reconcile tick.
    let step = StepTimer::start(StartupStep::MeshInitialReconcile);
    runtime.reconcile_now().await;
    step.finish();

    // Drain watcher: SIGTERM flips `shutting_down`; gossip `draining=true` so
    // peers stop routing new sessions here, then actively drain locally-owned
    // huddles so clients rejoin and Redis leases release inside the graceful window.
    {
        let runtime = runtime.clone();
        let owners = Arc::clone(&owners);
        let flag = shutting_down;
        tokio::spawn(async move {
            loop {
                if flag.load(Ordering::Relaxed) {
                    runtime.membership().begin_drain();
                    let huddle_drained = owners.drain_all();
                    tracing::info!(
                        huddle_drained,
                        "mesh drain started (draining=true gossiped)"
                    );
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        });
    }

    let membership_arc: Arc<dyn RelayMeshMembership> = Arc::new(runtime.membership().clone());
    let transport: Arc<dyn RelayPeerTransport> = Arc::new(runtime.clone());

    // Install the profile dispatcher as the transport's single inbound slot.
    // Consumers (huddle control, reliable-stream) register their entrypoints
    // on the handle's dispatcher after AppState wiring.
    let dispatcher = MeshInboundDispatcher::default();
    transport.set_inbound(Box::new(dispatcher.clone()));

    Ok(Some(MeshHandle {
        directory: SessionDirectory::with_db(redis_pool, db),
        transport,
        membership: membership_arc,
        local_runtime_id: runtime_id,
        dispatcher,
        audio_fence: Arc::new(crate::audio::mesh::GenerationFloor::new()),
        runtime,
        owners,
        #[cfg(test)]
        test_directory: None,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_env() -> EnvSnapshot {
        EnvSnapshot::from_pairs(&crate::settings::RELAY_SETTINGS, []).expect("empty env")
    }

    /// BUZZ_MESH=off must be a hard no-op: no endpoint bind, no Redis write,
    /// no background task — `boot_mesh` returns `None` before touching
    /// anything. The Redis pool here points nowhere routable; if the off path
    /// ever reached Redis this test would hang/fail.
    #[tokio::test]
    async fn mesh_off_boots_nothing() {
        let mut config = crate::config::Config::for_test(); // [FI-TRACE-ENV-RACE]
        config.mesh.enabled = false;
        let pool = buzz_pubsub::redis_connection("redis://127.0.0.1:1") // unroutable
            .unwrap();
        let keys = nostr::Keys::generate();
        let db = buzz_db::Db::from_pool(
            sqlx::postgres::PgPoolOptions::new()
                .max_connections(1)
                .connect_lazy("postgres://unused:unused@127.0.0.1:1/unused") // sadscan:disable np.postgres.1
                .expect("lazy database pool"),
        );
        let handle = boot_mesh(
            &config,
            &test_env(),
            pool,
            db,
            &keys,
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .expect("off path is never an error");
        assert!(handle.is_none());
    }

    /// Each await in `boot_mesh` that can stall startup is its own startup
    /// step, so a stuck or failed boot names the step. With Redis unreachable,
    /// `mesh_bind` and `mesh_publish` both end and the reconcile step never
    /// starts.
    #[test]
    fn mesh_boot_sub_steps_name_the_step_that_failed() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};

        use crate::startup_steps::{CURRENT_METRIC, SECONDS_METRIC};

        // Held around `block_on`, not across an `.await`: the step timers fire
        // the log callsites `startup_steps::tests` capture.
        let _tracing = crate::test_support::tracing_dispatch_lock();
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let result = metrics::with_local_recorder(&recorder, || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    let mut config = crate::config::Config::for_test(); // [FI-TRACE-ENV-RACE]
                    config.mesh.enabled = true;
                    config.mesh.bind_addr = "127.0.0.1:0".parse().unwrap();
                    let pool = buzz_pubsub::redis_connection("redis://127.0.0.1:1") // refused
                        .unwrap();
                    let db = buzz_db::Db::from_pool(
                        sqlx::postgres::PgPoolOptions::new()
                            .max_connections(1)
                            .connect_lazy("postgres://unused:unused@127.0.0.1:1/unused") // sadscan:disable np.postgres.1
                            .expect("lazy database pool"),
                    );
                    let keys = nostr::Keys::generate();
                    boot_mesh(
                        &config,
                        &test_env(),
                        pool,
                        db,
                        &keys,
                        Arc::new(AtomicBool::new(false)),
                    )
                    .await
                })
        });
        let Err(err) = result else {
            panic!("boot must fail when Redis is unreachable");
        };
        assert!(err.to_string().contains("publish"), "{err}");

        let gauges: std::collections::HashMap<(String, String), f64> = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter_map(|(key, _, _, value)| {
                let key = key.key();
                let phase = key
                    .labels()
                    .find(|l| l.key() == "phase")?
                    .value()
                    .to_owned();
                match value {
                    DebugValue::Gauge(v) => Some(((key.name().to_owned(), phase), v.into_inner())),
                    _ => None,
                }
            })
            .collect();
        let get = |metric: &str, phase: &str| gauges.get(&(metric.to_owned(), phase.to_owned()));
        for phase in ["mesh_bind", "mesh_publish"] {
            assert_eq!(get(CURRENT_METRIC, phase), Some(&0.0), "{phase} must end");
            assert!(get(SECONDS_METRIC, phase).is_some(), "{phase} duration");
        }
        assert_eq!(get(CURRENT_METRIC, "mesh_initial_reconcile"), None);
    }

    /// Peers pick the older format for a relay that does not list these, so a
    /// missing entry would go unnoticed.
    #[test]
    fn this_build_advertises_every_wire_format_it_reads() {
        let advertised = capabilities();
        for capability in [
            crate::audio::join::HUDDLE_COMMIT_PHASE_CAPABILITY,
            buzz_relay_mesh::wire::COMMUNITY_DATAGRAM_CAPABILITY,
        ] {
            assert!(
                advertised.iter().any(|c| c == capability),
                "{capability} is not advertised"
            );
        }
    }

    /// Blocker fix (Wren review of 8b077fdb): absent `BUZZ_MESH`, the mesh is
    /// OFF — an env-untouched image upgrade must not bind or write Redis.
    #[test]
    fn mesh_defaults_off_when_env_absent() {
        // `Config::from_env` in the test env has no BUZZ_MESH set unless a
        // caller exported it; assert the fail-safe reading.
        if std::env::var("BUZZ_MESH").is_ok() {
            return; // externally forced — skip rather than assert a lie
        }
        let config = crate::config::Config::for_test(); // [FI-TRACE-ENV-RACE]
        assert!(!config.mesh.enabled, "BUZZ_MESH absent must mean mesh off");
    }

    use std::sync::Mutex;

    use buzz_relay_mesh::{
        BoxFuture, FencedHeader, MeshError, MeshStreamFrame, StreamRecvHalf, StreamSendHalf,
    };

    struct StubSend;
    impl StreamSendHalf for StubSend {
        fn send_frame(&mut self, _frame: MeshStreamFrame) -> BoxFuture<'_, Result<(), MeshError>> {
            Box::pin(async { Ok(()) })
        }
        fn finish(&mut self) -> Result<(), MeshError> {
            Ok(())
        }
    }
    struct StubRecv;
    impl StreamRecvHalf for StubRecv {
        fn recv_frame(&mut self) -> BoxFuture<'_, Result<Option<MeshStreamFrame>, MeshError>> {
            Box::pin(async { Ok(None) })
        }
    }

    fn stub_stream() -> MeshStream {
        MeshStream::new(Box::new(StubSend), Box::new(StubRecv))
    }

    struct PausedRecv {
        started: Option<tokio::sync::oneshot::Sender<()>>,
        resume: Option<tokio::sync::oneshot::Receiver<()>>,
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl StreamRecvHalf for PausedRecv {
        fn recv_frame(&mut self) -> BoxFuture<'_, Result<Option<MeshStreamFrame>, MeshError>> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            let started = self.started.take();
            let resume = self.resume.take();
            Box::pin(async move {
                if let Some(started) = started {
                    let _ = started.send(());
                }
                if let Some(resume) = resume {
                    resume.await.expect("test resumes the in-flight receive");
                }
                Ok(None)
            })
        }
    }

    /// Housekeeping must retain a receive that already consumed transport state.
    /// Returning to recv_frame after a tick loses that state and closes the stream.
    #[tokio::test(start_paused = true)]
    async fn demo_echo_retains_pending_receive_across_housekeeping_ticks() {
        let pool = buzz_pubsub::redis_connection("redis://127.0.0.1:1").expect("test pool");
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let fenced = FencedHeader {
            session_id: uuid::Uuid::new_v4(),
            generation: 1,
            owner_runtime_id: rid(1),
        };
        let stream = MeshStream::new(
            Box::new(StubSend),
            Box::new(PausedRecv {
                started: Some(started_tx),
                resume: Some(resume_rx),
                calls: Arc::clone(&calls),
            }),
        );
        let worker = tokio::spawn(run_demo_echo(
            SessionDirectory::new(pool),
            ReliableInbound {
                fenced,
                from: rid(2),
                stream: crate::tunnel::reliable::ReliableMeshStream::new_inbound(fenced, stream),
            },
            Arc::new(AtomicBool::new(false)),
        ));
        started_rx
            .await
            .expect("production consumer started receiving");
        tokio::time::advance(std::time::Duration::from_millis(300)).await;
        tokio::task::yield_now().await;
        assert_eq!(calls.load(Ordering::Relaxed), 1, "tick restarted a receive");
        assert!(!worker.is_finished(), "tick abandoned the pending receive");
        resume_tx.send(()).expect("receive remains alive");
        worker.await.expect("consumer completed after stream EOF");
    }

    fn rid(byte: u8) -> RuntimeId {
        RuntimeId([byte; 32])
    }

    fn session_hello(sender: RuntimeId, profile: Profile) -> StreamHello {
        StreamHello {
            sender,
            role: buzz_relay_mesh::StreamRole::Session {
                fenced: FencedHeader {
                    session_id: uuid::Uuid::nil(),
                    generation: 1,
                    owner_runtime_id: sender,
                },
                profile,
            },
        }
    }

    #[test]
    fn dispatcher_routes_session_streams_by_profile() {
        let dispatcher = MeshInboundDispatcher::default();
        let huddle_hits: Arc<Mutex<Vec<RuntimeId>>> = Arc::new(Mutex::new(vec![]));
        let reliable_hits: Arc<Mutex<Vec<RuntimeId>>> = Arc::new(Mutex::new(vec![]));

        let h = Arc::clone(&huddle_hits);
        dispatcher.register_huddle_control(Box::new(move |from, _hello, _stream| {
            h.lock().unwrap().push(from);
        }));
        let r = Arc::clone(&reliable_hits);
        dispatcher.register_reliable_stream(Box::new(move |from, _hello, _stream| {
            r.lock().unwrap().push(from);
        }));

        dispatcher.on_session_stream(
            rid(1),
            session_hello(rid(1), Profile::HuddleControl),
            stub_stream(),
        );
        dispatcher.on_session_stream(
            rid(2),
            session_hello(rid(2), Profile::ReliableStream),
            stub_stream(),
        );
        // Datagram-only profile arriving as a stream: rejected, routed nowhere.
        dispatcher.on_session_stream(
            rid(3),
            session_hello(rid(3), Profile::RealtimeMedia),
            stub_stream(),
        );

        assert_eq!(*huddle_hits.lock().unwrap(), vec![rid(1)]);
        assert_eq!(*reliable_hits.lock().unwrap(), vec![rid(2)]);
    }

    #[test]
    fn dispatcher_drops_traffic_before_registration_and_keeps_first_handler() {
        let dispatcher = MeshInboundDispatcher::default();

        // Pre-registration traffic must not panic — logged and dropped.
        dispatcher.on_session_stream(
            rid(1),
            session_hello(rid(1), Profile::HuddleControl),
            stub_stream(),
        );
        dispatcher.on_datagram(
            rid(1),
            MeshDatagram {
                community_id: Some(uuid::Uuid::nil()),
                fenced: FencedHeader {
                    session_id: uuid::Uuid::nil(),
                    generation: 1,
                    owner_runtime_id: rid(1),
                },
                seq: 0,
                payload: vec![],
            },
        );

        let first: Arc<Mutex<u32>> = Arc::new(Mutex::new(0));
        let f = Arc::clone(&first);
        dispatcher.register_datagrams(Box::new(move |_, _| *f.lock().unwrap() += 1));
        // Second registration is ignored; the first handler keeps the slot.
        dispatcher.register_datagrams(Box::new(|_, _| panic!("second handler must not win")));

        dispatcher.on_datagram(
            rid(2),
            MeshDatagram {
                community_id: Some(uuid::Uuid::nil()),
                fenced: FencedHeader {
                    session_id: uuid::Uuid::nil(),
                    generation: 1,
                    owner_runtime_id: rid(2),
                },
                seq: 1,
                payload: vec![],
            },
        );
        assert_eq!(*first.lock().unwrap(), 1);
    }

    /// The load-bearing wiring invariant: the datagram consumer registered by
    /// `wire_mesh_consumers` enforces the SAME `GenerationFloor` that
    /// `MeshHandle.audio_fence` exposes to huddle teardown. A datagram
    /// arriving through the dispatcher must advance the shared floor so a
    /// later `forget` on the handle's fence actually clears the hot path's
    /// suppression state.
    #[tokio::test]
    async fn wired_datagram_consumer_shares_the_handle_fence() {
        struct NoopTransport;
        impl buzz_relay_mesh::RelayPeerTransport for NoopTransport {
            fn send_datagram(&self, _to: RuntimeId, _dgram: MeshDatagram) -> Result<(), MeshError> {
                Ok(())
            }
            fn open_session_stream(
                &self,
                _to: RuntimeId,
                _hello: StreamHello,
            ) -> std::pin::Pin<
                Box<dyn std::future::Future<Output = Result<MeshStream, MeshError>> + Send + '_>,
            > {
                Box::pin(async { Err(MeshError::Transport("unused".into())) })
            }
            fn set_inbound(&self, _handler: Box<dyn InboundHandler>) {}
        }

        let dispatcher = MeshInboundDispatcher::default();
        let fence = Arc::new(crate::audio::mesh::GenerationFloor::new());
        let pool = buzz_pubsub::redis_connection("redis://127.0.0.1:1") // never dialed
            .unwrap();
        wire_mesh_consumers(
            &dispatcher,
            SessionDirectory::new(pool),
            Arc::new(NoopTransport),
            rid(9),
            Arc::clone(&fence),
            Arc::new(crate::audio::AudioRoomManager::new()),
            Arc::new(crate::audio::join::HuddleOwnerRegistry::new()),
            false,
            Arc::new(AtomicBool::new(false)),
        );

        let session = uuid::Uuid::new_v4();
        let community = buzz_core::CommunityId::from_uuid(uuid::Uuid::new_v4());
        dispatcher.on_datagram(
            rid(1),
            MeshDatagram {
                community_id: Some(*community.as_uuid()),
                fenced: FencedHeader {
                    session_id: session,
                    generation: 7,
                    owner_runtime_id: rid(9),
                },
                seq: 0,
                payload: vec![0, 1, 2],
            },
        );

        // The shared fence observed the datagram's generation: a stale check
        // through the HANDLE's Arc is rejected, proving one floor, not two.
        assert_eq!(
            fence.check(community, session, 6),
            crate::audio::mesh::FenceVerdict::RejectStale { known: 7 }
        );
        // And `forget` through the handle's Arc clears the hot path's floor.
        fence.forget(community, session, 7);
        assert!(matches!(
            fence.check(community, session, 1),
            crate::audio::mesh::FenceVerdict::Accept { .. }
        ));
    }
}
