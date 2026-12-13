//! End-to-end search visibility lag probe.
//!
//! Periodically publishes a unique `kind:9` message, polls `/query` until it
//! appears (`search_visibility_publish`), optionally edits it with `kind:40003`
//! and polls until the edited text is searchable (`search_visibility_edit`),
//! then deletes it with `kind:5` and polls until it disappears from `/query`
//! (`search_visibility_delete`).

use std::sync::Arc;
use std::time::{Duration, Instant};

use buzz_core::kind::{KIND_DELETION, KIND_STREAM_MESSAGE, KIND_STREAM_MESSAGE_EDIT};
use nostr::{Event, EventBuilder, EventId, Keys, Kind, Tag, Timestamp};
use serde_json::json;

use super::identity::{self, Role};
use super::run::Shared;
use super::scenario::Community;
use super::search::SEARCH_KINDS;
use super::stats::Op;

fn kind(k: u32) -> Kind {
    Kind::Custom(k as u16)
}

/// Runs periodic publish -> edit -> delete visibility probes until the run
/// stops. Intended to be spawned once (on shard 0) when
/// `scenario.search.visibility.probes_per_minute > 0`.
pub(super) async fn probe_loop(shared: Arc<Shared>) {
    let cfg = &shared.scenario.search.visibility;
    if cfg.probes_per_minute <= 0.0 {
        return;
    }
    let Some(community) = shared.communities.first() else {
        return;
    };
    let channels = shared
        .scenario
        .member_channels(community.index, Role::Human, 0);
    let Some(channel) = channels.first().cloned() else {
        return;
    };
    let keys = identity::keys(&shared.scenario.run_id, Role::Human, 0);
    let interval = Duration::from_secs_f64(60.0 / cfg.probes_per_minute);
    let poll_gap = Duration::from_secs_f64(cfg.poll_interval_secs);
    let timeout = Duration::from_secs_f64(cfg.timeout_secs);
    let run_nonce = Timestamp::now().as_secs() as u32;
    let mut stop = shared.stop.clone();
    let mut seq: u32 = 0;

    // Small initial delay so connections settle before the first probe.
    if sleep_or_stop(&mut stop, Duration::from_secs(2).min(interval)).await {
        return;
    }

    while !*stop.borrow() {
        let cycle_start = Instant::now();
        run_cycle(
            &shared,
            community,
            &keys,
            &channel,
            run_nonce,
            seq,
            cfg.check_edits,
            poll_gap,
            timeout,
            &mut stop,
        )
        .await;
        seq = seq.wrapping_add(1);
        let remaining = interval.saturating_sub(cycle_start.elapsed());
        if remaining > Duration::ZERO && sleep_or_stop(&mut stop, remaining).await {
            return;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_cycle(
    shared: &Shared,
    community: &Community,
    keys: &Keys,
    channel: &str,
    run_nonce: u32,
    seq: u32,
    check_edits: bool,
    poll_gap: Duration,
    timeout: Duration,
    stop: &mut tokio::sync::watch::Receiver<bool>,
) {
    let pub_tok = format!("lgvispub{run_nonce:08x}{seq:04x}");
    let msg = match EventBuilder::new(
        kind(KIND_STREAM_MESSAGE),
        format!("visibility probe {pub_tok}"),
    )
    .tags([tag(["h", channel])])
    .sign_with_keys(keys)
    {
        Ok(ev) => ev,
        Err(e) => {
            shared
                .stats
                .err(Op::SearchVisibilityPublish, &format!("sign: {e}"));
            return;
        }
    };
    let msg_id = msg.id;
    let msg_id_hex = msg_id.to_hex();

    if let Err(e) = shared.net.submit(keys, community, &msg, None).await {
        shared
            .stats
            .err(Op::SearchVisibilityPublish, &format!("submit: {e}"));
        return;
    }
    if !poll_until(
        shared,
        community,
        keys,
        channel,
        &pub_tok,
        Op::SearchVisibilityPublish,
        |events| contains_any(events, &[msg_id]),
        poll_gap,
        timeout,
        stop,
    )
    .await
    {
        return;
    }

    let mut active_tok = pub_tok;
    let mut tracked_ids = vec![msg_id];

    if check_edits && !*stop.borrow() {
        let edit_tok = format!("lgvisedt{run_nonce:08x}{seq:04x}");
        let edit = match EventBuilder::new(
            kind(KIND_STREAM_MESSAGE_EDIT),
            format!("visibility probe edited {edit_tok}"),
        )
        .tags([tag(["h", channel]), tag(["e", &msg_id_hex])])
        .sign_with_keys(keys)
        {
            Ok(ev) => ev,
            Err(e) => {
                shared
                    .stats
                    .err(Op::SearchVisibilityEdit, &format!("sign: {e}"));
                return;
            }
        };
        let edit_id = edit.id;
        if let Err(e) = shared.net.submit(keys, community, &edit, None).await {
            shared
                .stats
                .err(Op::SearchVisibilityEdit, &format!("submit: {e}"));
            return;
        }
        tracked_ids.push(edit_id);
        if !poll_until(
            shared,
            community,
            keys,
            channel,
            &edit_tok,
            Op::SearchVisibilityEdit,
            |events| contains_any(events, &tracked_ids),
            poll_gap,
            timeout,
            stop,
        )
        .await
        {
            return;
        }
        active_tok = edit_tok;
    }

    if *stop.borrow() {
        return;
    }

    let del = match EventBuilder::new(kind(KIND_DELETION), "")
        .tags([tag(["h", channel]), tag(["e", &msg_id_hex])])
        .sign_with_keys(keys)
    {
        Ok(ev) => ev,
        Err(e) => {
            shared
                .stats
                .err(Op::SearchVisibilityDelete, &format!("sign: {e}"));
            return;
        }
    };
    if let Err(e) = shared.net.submit(keys, community, &del, None).await {
        shared
            .stats
            .err(Op::SearchVisibilityDelete, &format!("submit: {e}"));
        return;
    }
    let _ = poll_until(
        shared,
        community,
        keys,
        channel,
        &active_tok,
        Op::SearchVisibilityDelete,
        |events| !contains_any(events, &tracked_ids),
        poll_gap,
        timeout,
        stop,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn poll_until(
    shared: &Shared,
    community: &Community,
    keys: &Keys,
    channel: &str,
    token: &str,
    op: Op,
    predicate: impl Fn(&[Event]) -> bool,
    poll_gap: Duration,
    timeout: Duration,
    stop: &mut tokio::sync::watch::Receiver<bool>,
) -> bool {
    let pending = shared.stats.begin(op);
    let deadline = Instant::now() + timeout;
    let filters = json!([{
        "kinds": SEARCH_KINDS,
        "#h": [channel],
        "search": token,
        "search_mode": "fulltext",
        "limit": 10,
    }]);

    let body_bytes = match serde_json::to_vec(&filters) {
        Ok(b) => b,
        Err(e) => {
            pending.err(&format!("encode: {e}"));
            return false;
        }
    };

    loop {
        if *stop.borrow() {
            pending.forget();
            return false;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            pending.err("visibility timeout");
            return false;
        }
        let post_result = tokio::select! {
            _ = stop.changed() => {
                pending.forget();
                return false;
            }
            res = tokio::time::timeout(
                remaining,
                shared.net.post(
                    keys,
                    &community.http_url,
                    "/query",
                    body_bytes.clone(),
                    None,
                ),
            ) => res,
        };
        match post_result {
            Ok(Ok((status, body))) => {
                if Instant::now() >= deadline {
                    pending.err("visibility timeout");
                    return false;
                }
                if status.is_success() {
                    if let Ok(events) = serde_json::from_str::<Vec<Event>>(&body) {
                        if predicate(&events) {
                            pending.ok();
                            return true;
                        }
                    }
                }
            }
            Ok(Err(_)) => {}
            Err(_) => {
                pending.err("visibility timeout");
                return false;
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            pending.err("visibility timeout");
            return false;
        }
        let wait = poll_gap.min(remaining);
        if sleep_or_stop(stop, wait).await {
            pending.forget();
            return false;
        }
    }
}

fn contains_any(events: &[Event], ids: &[EventId]) -> bool {
    events.iter().any(|ev| ids.contains(&ev.id))
}

async fn sleep_or_stop(stop: &mut tokio::sync::watch::Receiver<bool>, dur: Duration) -> bool {
    if *stop.borrow() {
        return true;
    }
    tokio::select! {
        _ = tokio::time::sleep(dur) => *stop.borrow(),
        _ = stop.changed() => *stop.borrow(),
    }
}

fn tag<const N: usize>(parts: [&str; N]) -> Tag {
    Tag::parse(parts).expect("valid static tag")
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use serde_json::Value;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;
    use crate::loadgen::net::Net;
    use crate::loadgen::scenario::Scenario;
    use crate::loadgen::stats::{Snapshot, Stats};

    #[derive(Default)]
    struct MockIndex {
        /// `(event, visible_content)` — simulates an async search index where
        /// edits update the indexed text and deletes remove the doc.
        docs: Vec<(Event, String)>,
    }

    async fn spawn_mock_relay() -> (String, Arc<Mutex<MockIndex>>) {
        let index = Arc::new(Mutex::new(MockIndex::default()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let idx = index.clone();

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let idx = idx.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let header_end;
                    loop {
                        let n = match sock.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = pos + 4;
                            break;
                        }
                    }
                    let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let path = headers
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let content_len: usize = headers
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    while buf.len() < header_end + content_len {
                        let n = match sock.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    let body = &buf[header_end..header_end + content_len];

                    let resp_body = if path == "/events" {
                        let ev: Event = serde_json::from_slice(body).unwrap();
                        let mut guard = idx.lock().unwrap();
                        let k = u32::from(ev.kind.as_u16());
                        if k == KIND_STREAM_MESSAGE {
                            let content = ev.content.clone();
                            guard.docs.push((ev, content));
                        } else if k == KIND_STREAM_MESSAGE_EDIT {
                            if let Some(target) = ev
                                .tags
                                .iter()
                                .find(|t| t.kind().as_str() == "e")
                                .and_then(|t| t.content())
                            {
                                if let Some((_, text)) =
                                    guard.docs.iter_mut().find(|(d, _)| d.id.to_hex() == target)
                                {
                                    *text = ev.content.clone();
                                }
                            }
                        } else if k == KIND_DELETION {
                            if let Some(target) = ev
                                .tags
                                .iter()
                                .find(|t| t.kind().as_str() == "e")
                                .and_then(|t| t.content())
                            {
                                guard.docs.retain(|(d, _)| d.id.to_hex() != target);
                            }
                        }
                        r#"{"accepted":true,"message":""}"#.to_string()
                    } else {
                        let filters: Value = serde_json::from_slice(body).unwrap();
                        let q = filters
                            .as_array()
                            .and_then(|a| a.first())
                            .and_then(|f| f.get("search"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let guard = idx.lock().unwrap();
                        let matched: Vec<Event> = guard
                            .docs
                            .iter()
                            .filter(|(_, text)| !q.is_empty() && text.contains(q))
                            .map(|(ev, _)| ev.clone())
                            .collect();
                        serde_json::to_string(&matched).unwrap()
                    };

                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        resp_body.len(),
                        resp_body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        (format!("http://{addr}"), index)
    }

    #[tokio::test]
    async fn visibility_cycle_records_publish_edit_and_delete() {
        let (http_url, _idx) = spawn_mock_relay().await;
        let toml = format!(
            r#"
run_id = "vis-test"
[target]
ws_url = "ws://127.0.0.1:1"
http_url = "{http_url}"
[shape]
communities = 1
channels_per_community = 2
[population]
humans = 1
agents = 0
channels_per_member = 1
[[ramp]]
users = 1.0
hold_secs = 1
"#
        );
        let scenario = Scenario::parse(&toml).unwrap();
        let net = Net::new(&scenario).await.unwrap();
        let stats = Arc::new(Stats::default());
        let (_tx, mut stop) = tokio::sync::watch::channel(false);
        let shared = Arc::new(Shared::new(scenario, net, stats.clone(), stop.clone()));
        let community = &shared.communities[0];
        let channel = shared
            .scenario
            .member_channels(0, Role::Human, 0)
            .into_iter()
            .next()
            .unwrap();
        let keys = identity::keys(&shared.scenario.run_id, Role::Human, 0);

        run_cycle(
            &shared,
            community,
            &keys,
            &channel,
            42,
            0,
            true,
            Duration::from_millis(20),
            Duration::from_secs(2),
            &mut stop,
        )
        .await;

        let window = stats.snapshot().since(&Snapshot::default());
        for op in [
            Op::SearchVisibilityPublish,
            Op::SearchVisibilityEdit,
            Op::SearchVisibilityDelete,
        ] {
            let s = window.iter().find(|(o, _)| *o == op).unwrap().1;
            assert_eq!(s.count, 1, "expected 1 ok sample for {}", op.name());
            assert_eq!(s.errors, 0, "expected 0 errors for {}", op.name());
        }
    }
}
