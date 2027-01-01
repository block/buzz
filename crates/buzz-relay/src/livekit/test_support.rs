//! RoomService test boundary shared by HTTP and sweep integration tests.
use axum::{response::IntoResponse, routing::post, Router};
use livekit_protocol::ParticipantInfo;
use prost::Message;
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::Duration,
};

type UpdatePause = (
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
);
type Rooms = (String, HashMap<String, Vec<ParticipantInfo>>);
pub(super) struct Mock {
    pub rooms: Arc<Mutex<HashMap<String, Vec<ParticipantInfo>>>>,
    pub removed: Arc<Mutex<Vec<(String, String)>>>,
    pub control: Arc<super::Control>,
    pub data: Arc<Mutex<Vec<livekit_protocol::SendDataRequest>>>,
    pub updates: Arc<Mutex<Vec<livekit_protocol::UpdateParticipantRequest>>>,
    pub fail_rooms: Arc<std::sync::atomic::AtomicBool>,
    pub fail_probes: Arc<std::sync::atomic::AtomicBool>,
    pub fail_lists: Arc<Mutex<HashSet<String>>>,
    /// Every room's `max_participants`; 0 is no cap.
    pub cap: Arc<std::sync::atomic::AtomicU32>,
    /// One-shot listings, served before `rooms`: a room read before a change.
    pub stale_lists: Arc<Mutex<HashMap<String, Vec<ParticipantInfo>>>>,
    /// One-shot: after a current (not stale) listing of this room, replace
    /// every room with these, as a renewal landing right after that read.
    pub change_after_list: Arc<Mutex<Option<Rooms>>>,
    /// Room SIDs that differ from the default `RM_{name}`: a recreated room.
    pub sids: Arc<Mutex<HashMap<String, String>>>,
    /// One-shot: after listing this room, recreate it under a new SID.
    pub replace_after_list: Arc<Mutex<Option<String>>>,
    pub fail_removals: Arc<Mutex<HashSet<(String, String)>>>,
    pub pause_next_update: Arc<Mutex<Option<UpdatePause>>>,
    pub fail_updates: Arc<Mutex<HashSet<(String, String)>>>,
    pub server: tokio::task::JoinHandle<()>,
}
pub(super) struct TestConfig {
    pub lease: Duration,
    pub tick: Duration,
    pub barrier: Option<Arc<super::renew::RenewalBarrier>>,
}
impl Default for TestConfig {
    fn default() -> Self {
        Self {
            lease: Duration::from_secs(20),
            tick: Duration::from_secs(5),
            barrier: None,
        }
    }
}
impl Mock {
    pub async fn start() -> Self {
        Self::configured(TestConfig::default()).await
    }
    pub async fn configured(config: TestConfig) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let rooms = Arc::new(Mutex::new(HashMap::<String, Vec<ParticipantInfo>>::new()));
        let removed = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let updates = Arc::new(Mutex::new(
            Vec::<livekit_protocol::UpdateParticipantRequest>::new(),
        ));
        let pause_next_update = Arc::new(Mutex::new(None::<UpdatePause>));
        let update_pause = pause_next_update.clone();
        let fail_updates = Arc::new(Mutex::new(HashSet::<(String, String)>::new()));
        let fail_lists = Arc::new(Mutex::new(HashSet::<String>::new()));
        let list_failures = fail_lists.clone();
        let stale_lists = Arc::new(Mutex::new(HashMap::<String, Vec<ParticipantInfo>>::new()));
        let stale = stale_lists.clone();
        let change_after_list = Arc::new(Mutex::new(None::<Rooms>));
        let change = change_after_list.clone();
        let sids = Arc::new(Mutex::new(HashMap::<String, String>::new()));
        let room_sids = sids.clone();
        let replaced_sids = sids.clone();
        let replace_after_list = Arc::new(Mutex::new(None::<String>));
        let replace = replace_after_list.clone();
        let fail_rooms = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let room_failure = fail_rooms.clone();
        let cap = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let room_cap = cap.clone();
        let fail_removals = Arc::new(Mutex::new(HashSet::<(String, String)>::new()));
        let removal_failures = fail_removals.clone();
        let fail_probes = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let probe_failures = fail_probes.clone();
        let data = Arc::new(Mutex::new(Vec::<livekit_protocol::SendDataRequest>::new()));
        let sent_data = data.clone();
        let written = updates.clone();
        let failures = fail_updates.clone();
        let updated_rooms = rooms.clone();
        let listed = rooms.clone();
        let participants = rooms.clone();
        let got = rooms.clone();
        let got_failures = fail_lists.clone();
        let removals = removed.clone();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new()
                    .route(
                        "/twirp/livekit.RoomService/ListRooms",
                        post(move || {
                            let fail = room_failure.load(std::sync::atomic::Ordering::Relaxed);
                            // Hold one lock at a time: ListParticipants takes
                            // `rooms` then `sids`.
                            let names: Vec<String> =
                                listed.lock().unwrap().keys().cloned().collect();
                            let sids = room_sids.lock().unwrap();
                            let rooms = names
                                .into_iter()
                                .map(|name| livekit_protocol::Room {
                                    sid: sids
                                        .get(&name)
                                        .cloned()
                                        .unwrap_or_else(|| format!("RM_{name}")),
                                    name,
                                    max_participants: room_cap
                                        .load(std::sync::atomic::Ordering::Relaxed),
                                    ..Default::default()
                                })
                                .collect();
                            async move {
                                if fail {
                                    axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response()
                                } else {
                                    livekit_protocol::ListRoomsResponse { rooms }
                                        .encode_to_vec()
                                        .into_response()
                                }
                            }
                        }),
                    )
                    .route(
                        "/twirp/livekit.RoomService/ListParticipants",
                        post(move |body: axum::body::Bytes| {
                            let req =
                                livekit_protocol::ListParticipantsRequest::decode(body).unwrap();
                            let old = stale.lock().unwrap().remove(&req.room);
                            let fail =
                                old.is_none() && list_failures.lock().unwrap().contains(&req.room);
                            let participants = old.unwrap_or_else(|| {
                                let mut rooms = participants.lock().unwrap();
                                let listed = rooms.get(&req.room).cloned().unwrap_or_default();
                                let mut change = change.lock().unwrap();
                                if change.as_ref().is_some_and(|(room, _)| *room == req.room) {
                                    *rooms = change.take().unwrap().1;
                                }
                                let mut replace = replace.lock().unwrap();
                                if replace.as_deref() == Some(req.room.as_str()) {
                                    replace.take();
                                    replaced_sids
                                        .lock()
                                        .unwrap()
                                        .insert(req.room.clone(), format!("RM_{}_next", req.room));
                                }
                                listed
                            });
                            async move {
                                if fail {
                                    (
                                        axum::http::StatusCode::SERVICE_UNAVAILABLE,
                                        r#"{"code":"unavailable","msg":"injected"}"#,
                                    )
                                        .into_response()
                                } else {
                                    livekit_protocol::ListParticipantsResponse { participants }
                                        .encode_to_vec()
                                        .into_response()
                                }
                            }
                        }),
                    )
                    .route(
                        "/twirp/livekit.RoomService/GetParticipant",
                        post(move |body: axum::body::Bytes| {
                            let req =
                                livekit_protocol::RoomParticipantIdentity::decode(body).unwrap();
                            let fail = got_failures.lock().unwrap().contains(&req.room);
                            let found = got
                                .lock()
                                .unwrap()
                                .get(&req.room)
                                .and_then(|p| p.iter().find(|p| p.identity == req.identity))
                                .cloned();
                            async move {
                                match (fail, found) {
                                    (false, Some(info)) => info.encode_to_vec().into_response(),
                                    (true, _) => (
                                        axum::http::StatusCode::SERVICE_UNAVAILABLE,
                                        r#"{"code":"unavailable","msg":"injected"}"#,
                                    )
                                        .into_response(),
                                    (false, None) => (
                                        axum::http::StatusCode::NOT_FOUND,
                                        r#"{"code":"not_found","msg":"participant does not exist"}"#,
                                    )
                                        .into_response(),
                                }
                            }
                        }),
                    )
                    .route(
                        "/twirp/livekit.RoomService/SendData",
                        post(move |body: axum::body::Bytes| {
                            let req = livekit_protocol::SendDataRequest::decode(body).unwrap();
                            sent_data.lock().unwrap().push(req);
                            async { Vec::<u8>::new() }
                        }),
                    )
                    .route(
                        "/twirp/livekit.RoomService/UpdateParticipant",
                        post(move |body: axum::body::Bytes| {
                            let req =
                                livekit_protocol::UpdateParticipantRequest::decode(body).unwrap();
                            let pause = update_pause.lock().unwrap().take();
                            let written = written.clone();
                            let failures = failures.clone();
                            let updated_rooms = updated_rooms.clone();
                            async move {
                                if let Some((arrived, release)) = pause {
                                    let _ = arrived.send(());
                                    let _ = release.await;
                                }
                                written.lock().unwrap().push(req.clone());
                                if failures
                                .lock()
                                .unwrap()
                                .contains(&(req.room.clone(), req.identity.clone()))
                            {
                                (
                                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                                    r#"{"code":"unavailable","msg":"injected"}"#,
                                )
                                    .into_response()
                            } else {
                                let mut rooms = updated_rooms.lock().unwrap();
                                let info = rooms.get_mut(&req.room).and_then(|infos| {
                                    infos.iter_mut().find(|p| p.identity == req.identity)
                                });
                                if let Some(info) = info {
                                    if let Some(permission) = req.permission {
                                        info.permission = Some(permission);
                                    }
                                    for (key, value) in req.attributes {
                                        if value.is_empty() {
                                            info.attributes.remove(&key);
                                        } else {
                                            info.attributes.insert(key, value);
                                        }
                                    }
                                    info.encode_to_vec().into_response()
                                } else {
                                    (
                                        axum::http::StatusCode::NOT_FOUND,
                                        r#"{"code":"not_found","msg":"absent"}"#,
                                    )
                                        .into_response()
                                }
                                }
                            }
                        }),
                    )
                    .route(
                        "/twirp/livekit.RoomService/RemoveParticipant",
                        post(move |body: axum::body::Bytes| {
                            let req =
                                livekit_protocol::RoomParticipantIdentity::decode(body).unwrap();
                            let key = (req.room, req.identity);
                            // Probes are not evictions; `removed` lists only real seats.
                            let probe = key.0.starts_with("buzz-http-test:probe:");
                            if !probe {
                                removals.lock().unwrap().push(key.clone());
                            }
                            let fail = removal_failures.lock().unwrap().contains(&key)
                                || probe
                                    && probe_failures.load(std::sync::atomic::Ordering::Relaxed);
                            async move {
                                if fail {
                                    (
                                        axum::http::StatusCode::SERVICE_UNAVAILABLE,
                                        r#"{"code":"unavailable","msg":"injected"}"#,
                                    )
                                        .into_response()
                                } else {
                                    Vec::<u8>::new().into_response()
                                }
                            }
                        }),
                    ),
            )
            .await
            .unwrap();
        });
        let control = Arc::new(
            super::Control::connect(super::LiveKitConfig {
                url: format!("ws://{address}"),
                api_url: format!("http://{address}"),
                prefix: "buzz-http-test".into(),
                api_key: "test".into(),
                api_secret: "test-secret".into(),
                lease: config.lease,
                sweep_tick: config.tick,
            })
            .await
            .unwrap(),
        );
        *control.renewal_barrier.lock().unwrap() = config.barrier;
        Self {
            rooms,
            removed,
            control,
            updates,
            data,
            pause_next_update,
            fail_updates,
            fail_removals,
            fail_lists,
            cap,
            stale_lists,
            change_after_list,
            sids,
            replace_after_list,
            fail_rooms,
            fail_probes,
            server,
        }
    }
}
