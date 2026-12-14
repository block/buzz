//! Exercise discovery through an authenticated socket and inspect the channel
//! IDs used by the subsequent production artifact requests.
use super::*;
use crate::channel_subscriptions::{fixtures::test_head, initial_sync};
use futures_util::{SinkExt, StreamExt};
use nostr::{Event, EventBuilder, Keys, Kind, NostrSigner, Tag};
use std::{sync::Arc, time::Duration};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::{tungstenite::Message, WebSocketStream};

type Socket = WebSocketStream<TcpStream>;

async fn read(ws: &mut Socket) -> Value {
    let frame = ws.next().await.unwrap().unwrap();
    serde_json::from_str(frame.to_text().unwrap()).unwrap()
}

async fn send(ws: &mut Socket, frame: Value) {
    ws.send(Message::text(frame.to_string())).await.unwrap();
}

#[derive(Clone, Copy, PartialEq)]
enum Reply {
    Complete,
    RosterMovedPastCursor,
    MembershipNotice,
    RepeatedPage,
}

async fn exercise(size: usize, reply: Reply) {
    let keys = Keys::generate();
    let agent = keys.public_key();
    let timestamp = Timestamp::from_secs(1_800_000_000);
    let channels: BTreeSet<_> = (0..size).map(|_| Uuid::new_v4()).collect();
    let mut rosters: Vec<Event> = channels
        .iter()
        .map(|id| {
            EventBuilder::new(Kind::Custom(39002), "")
                .tags([Tag::identifier(id.to_string()), Tag::public_key(agent)])
                .custom_created_at(timestamp)
                .sign_with_keys(&keys)
                .unwrap()
        })
        .collect();
    rosters.sort_by_key(|event| event.id);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let server = async {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        send(&mut ws, json!(["AUTH", "challenge"])).await;
        let auth = read(&mut ws).await;
        send(&mut ws, json!(["OK", auth[1]["id"], true, ""])).await;
        let notices = read(&mut ws).await;
        assert_eq!(notices[2]["kinds"], json!([44100, 44101]));
        send(&mut ws, json!(["EOSE", notices[1]])).await;
        let base = json!({"kinds":[39002], "#t": CHANNEL_TYPES, "#p":[agent]});
        let mut offset = 0;
        let mut closed_page = None;
        loop {
            let frame = read(&mut ws).await;
            assert_eq!(frame[0], "REQ");
            let mut filter = base.clone();
            filter["limit"] = json!(PAGE_SIZE);
            if offset > 0 {
                filter["until"] = json!(timestamp);
                filter["before_id"] = json!(rosters[offset - 1].id);
            }
            assert_eq!(frame[2], filter);
            if let Some(old_id) = closed_page.take() {
                // The previous live REQ had already queued a frame when we
                // closed it. It must not become history on the new page.
                assert_ne!(frame[1], old_id);
                send(&mut ws, json!(["EVENT", old_id, rosters[0]])).await;
                send(&mut ws, json!(["CLOSED", old_id, "closed"])).await;
            }
            if offset > 0 && reply == Reply::RepeatedPage {
                send(&mut ws, json!(["EVENT", frame[1], rosters[0]])).await;
                return;
            }
            if offset > 0 && reply == Reply::MembershipNotice {
                let notice = EventBuilder::new(Kind::Custom(44101), "")
                    .sign_with_keys(&keys)
                    .unwrap();
                send(&mut ws, json!(["EVENT", notices[1], notice])).await;
                return;
            }
            let end = (offset + PAGE_SIZE).min(size);
            for roster in &rosters[offset..end] {
                ws.feed(Message::text(
                    json!(["EVENT", frame[1], roster]).to_string(),
                ))
                .await
                .unwrap();
            }
            send(&mut ws, json!(["EOSE", frame[1]])).await;
            assert_eq!(read(&mut ws).await, json!(["CLOSE", frame[1]]));
            if end - offset < PAGE_SIZE {
                break;
            }
            closed_page = Some(frame[1].clone());
            offset = end;
        }
        if size >= PAGE_SIZE {
            let frame = read(&mut ws).await;
            assert_eq!(frame[0], "COUNT");
            assert_eq!(frame[2], base);
            let count = size + usize::from(reply == Reply::RosterMovedPastCursor);
            send(&mut ws, json!(["COUNT", frame[1], {"count":count}])).await;
            if reply == Reply::RosterMovedPastCursor {
                return;
            }
        }
        let mut subscribed = BTreeSet::new();
        let mut first_watch = None;
        while subscribed.len() < size {
            let frame = read(&mut ws).await;
            assert_eq!(frame[2]["artifact"], "current");
            for channel in frame[2]["#h"].as_array().unwrap() {
                assert!(subscribed.insert(serde_json::from_value::<Uuid>(channel.clone()).unwrap()));
            }
            if let Some((id, head)) = &first_watch {
                // A previously loaded chunk can change before later chunks finish.
                send(&mut ws, json!(["EVENT", id, head])).await;
            } else {
                let channel = serde_json::from_value(frame[2]["#h"][0].clone()).unwrap();
                first_watch = Some((frame[1].clone(), test_head(channel, agent, "true")));
            }
            send(&mut ws, json!(["EOSE", frame[1]])).await;
        }
        assert_eq!(subscribed, channels);
    };
    let client = async {
        let signer: Arc<dyn NostrSigner> = Arc::new(keys.clone());
        let mut relay = RelaySession::connect(&url, &signer, None, &url)
            .await
            .unwrap();
        let result = initial_sync(&mut relay, agent).await;
        match reply {
            Reply::Complete => {
                let (found, rules) = result.unwrap();
                assert_eq!(found, channels);
                assert_eq!(rules.rules().count(), 1, "live edit during initial sync");
            }
            other => {
                let error = result
                    .err()
                    .expect("partial discovery must fail")
                    .to_string();
                assert!(
                    error.contains(match other {
                        Reply::RosterMovedPastCursor => "relay counted",
                        Reply::MembershipNotice => "membership changed",
                        Reply::RepeatedPage => "outside the requested page",
                        Reply::Complete => unreachable!(),
                    }),
                    "{error}"
                );
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(server, client);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn discovers_channels_across_same_second_pages_and_exact_multiples() {
    for size in [PAGE_SIZE - 1, PAGE_SIZE, PAGE_SIZE + 1, PAGE_SIZE * 2] {
        exercise(size, Reply::Complete).await;
    }
}

#[tokio::test]
async fn incomplete_or_interrupted_paging_never_opens_a_rule_subscription() {
    for reply in [
        Reply::RosterMovedPastCursor,
        Reply::MembershipNotice,
        Reply::RepeatedPage,
    ] {
        exercise(PAGE_SIZE, reply).await;
    }
}
