//! RoomService test boundary shared by HTTP and sweep integration tests.
use axum::{routing::post, Router};
use livekit_protocol::ParticipantInfo;
use prost::Message;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

pub(super) struct Mock {
    pub rooms: Arc<Mutex<HashMap<String, Vec<ParticipantInfo>>>>,
    pub removed: Arc<Mutex<Vec<(String, String)>>>,
    pub control: Arc<super::Control>,
    pub server: tokio::task::JoinHandle<()>,
}
impl Mock {
    pub async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let rooms = Arc::new(Mutex::new(HashMap::<String, Vec<ParticipantInfo>>::new()));
        let removed = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let listed = rooms.clone();
        let participants = rooms.clone();
        let removals = removed.clone();
        let server = tokio::spawn(async move {
            axum::serve(
            listener,
            Router::new()
                .route(
                    "/twirp/livekit.RoomService/ListRooms",
                    post(move || {
                        let rooms = listed
                            .lock()
                            .unwrap()
                            .keys()
                            .map(|name| livekit_protocol::Room {
                                name: name.clone(),
                                ..Default::default()
                            })
                            .collect();
                        async move { livekit_protocol::ListRoomsResponse { rooms }.encode_to_vec() }
                    }),
                )
                .route(
                    "/twirp/livekit.RoomService/ListParticipants",
                    post(move |body: axum::body::Bytes| {
                        let req = livekit_protocol::ListParticipantsRequest::decode(body).unwrap();
                        let participants = participants
                            .lock()
                            .unwrap()
                            .get(&req.room)
                            .cloned()
                            .unwrap_or_default();
                        async move {
                            livekit_protocol::ListParticipantsResponse { participants }
                                .encode_to_vec()
                        }
                    }),
                )
                .route(
                    "/twirp/livekit.RoomService/RemoveParticipant",
                    post(move |body: axum::body::Bytes| {
                        let req = livekit_protocol::RoomParticipantIdentity::decode(body).unwrap();
                        removals.lock().unwrap().push((req.room, req.identity));
                        async { Vec::<u8>::new() }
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
                lease: Duration::from_secs(20),
                sweep_tick: Duration::from_secs(5),
            })
            .await
            .unwrap(),
        );
        removed.lock().unwrap().clear();
        Self {
            rooms,
            removed,
            control,
            server,
        }
    }
}
