//! EVENT handler — WS dispatcher → ingest pipeline → fan-out.

use buzz_db::Scope;
use std::{collections::HashMap, sync::Arc};

use axum::body::Bytes;
use tracing::{debug, error, info, warn};

use buzz_core::event::StoredEvent;
use buzz_core::kind::{
    event_kind_u32, is_ephemeral, is_unshared_gated_event, KIND_AGENT_OBSERVER_FRAME,
    KIND_AGENT_PRESENCE, KIND_GIFT_WRAP, KIND_PRESENCE_UPDATE, KIND_SOLO_MEMBER_ROLE,
    KIND_TYPING_INDICATOR,
};
use buzz_core::observer::{
    content_looks_like_nip44, OBSERVER_AGENT_TAG, OBSERVER_FRAME_CONTROL, OBSERVER_FRAME_TAG,
    OBSERVER_FRAME_TELEMETRY,
};
use buzz_core::tenant::TenantContext;
use buzz_core::verification::verify_event;
use buzz_core::CommunityId;
use buzz_pubsub::EventTopic;
use nostr::{Event, PublicKey};

use crate::connection::{AuthState, ConnectionState};
use crate::state::AppState;
use crate::subscription::FanoutMatch;

use super::ingest::{reject_with_transport, IngestAuth, IngestError};

/// Increment the rejection counter with a bounded reason label.
fn reject(reason: &'static str) {
    reject_with_transport("ws", reason);
}

/// Bound the `kind` label to prevent cardinality explosion from arbitrary Nostr kinds.
pub(crate) fn bounded_kind_label(kind: u32) -> String {
    match kind {
        0..=9 | 1059 | 1063 => kind.to_string(),
        8000..=8003 | 9000..=9022 | 9030..=9036 => kind.to_string(),
        KIND_SOLO_MEMBER_ROLE => kind.to_string(),
        13534..=13535 => kind.to_string(),
        20000..=29999 => kind.to_string(),
        30023 | 30315 | 39000..=39003 => kind.to_string(),
        40002..=40100 => kind.to_string(),
        41001 | 41010..=41012 => kind.to_string(),
        43001..=43006 => kind.to_string(),
        44100..=44101 => kind.to_string(),
        44200 => kind.to_string(),
        45001..=45003 => kind.to_string(),
        46001..=46012 | 46020 | 46030..=46031 => kind.to_string(),
        48001 | 48100..=48104 | 48106 => kind.to_string(),
        49001 => kind.to_string(),
        _ => "other".to_string(),
    }
}

/// Time one persistent WebSocket EVENT from frame to OK under `outcome`:
/// `accepted`, `not_accepted` (for example a duplicate), or the ingest error
/// class (`invalid`, `auth`, `error`). Failures are timed too, so a slow
/// failing store shows in the latency instead of hiding from it.
fn record_event_processing(start: std::time::Instant, outcome: &'static str) {
    metrics::histogram!("buzz_event_processing_seconds", "outcome" => outcome)
        .record(start.elapsed().as_secs_f64());
}

fn event_frame_for_sub(sub_id: &str, event_json: &str) -> String {
    // A JSON `Value` displays as JSON, so quotes and backslashes are escaped.
    format!(
        r#"["EVENT",{},{}]"#,
        serde_json::Value::from(sub_id),
        event_json
    )
}

fn event_frame_bytes_for_sub(sub_id: &str, event_json: &str) -> Arc<Bytes> {
    Arc::new(Bytes::from(event_frame_for_sub(sub_id, event_json)))
}

fn fanout_frame_cache<'a, I>(sub_ids: I, event_json: &str) -> HashMap<&'a str, Arc<Bytes>>
where
    I: IntoIterator<Item = &'a str>,
{
    let mut frames = HashMap::new();
    for sub_id in sub_ids {
        frames
            .entry(sub_id)
            .or_insert_with(|| event_frame_bytes_for_sub(sub_id, event_json));
    }
    frames
}

/// Queue each match's EVENT frame, to the subscription it was made on only:
/// a match whose registration a same-ID REQ replaced while the gate ran is
/// dropped (see [`SubscriptionRegistry::send_to_holder`]). Returns how many
/// connections could not take a frame.
///
/// A live mention subscription that could not take its frame lost a mention
/// the client cannot see, and was promised every one: delivery to it stops in
/// the same critical section as the failed send, and it is closed with a
/// `CLOSED`, so the client resubscribes and replays history (see
/// [`super::close::close_overflowed_mention_subscription`]). Its failed send
/// does not count toward the connection's slow-client grace, which its other
/// subscriptions keep.
/// The matches here are past the access gates, so nothing more is checked.
fn send_fanout_frames(
    state: &AppState,
    recipients: &[FanoutMatch],
    frames: &HashMap<&str, Arc<Bytes>>,
) -> u32 {
    let mut drop_count = 0u32;
    for found in recipients {
        let frame = frames
            .get(found.sub_id())
            .expect("fan-out frame cache covers every recipient subscription id");
        if found.holder_addressed {
            let sent = state.sub_registry.send_to_addressed_holder(found, || {
                state
                    .conn_manager
                    .try_send_text_bytes_outside_grace(found.conn_id(), Arc::clone(frame))
            });
            match sent {
                Some(crate::subscription::AddressedSend::Lost(retired)) => {
                    drop_count += 1;
                    super::close::close_overflowed_mention_subscription(state, found, retired);
                }
                // The connection is closing; its teardown retires the holder,
                // and a closed channel is not a full buffer.
                Some(crate::subscription::AddressedSend::ConnectionClosed) => drop_count += 1,
                Some(crate::subscription::AddressedSend::Queued) | None => {}
            }
            continue;
        }
        let sent = state.sub_registry.send_to_holder(found, || {
            state
                .conn_manager
                .send_to_text_bytes(found.conn_id(), Arc::clone(frame))
        });
        if sent == Some(false) {
            drop_count += 1;
        }
    }
    drop_count
}

/// Drop recipients without access before fan-out on a private channel.
///
/// Open and channel-less events skip membership filtering (open channel-scoped
/// events pay one visibility lookup; see `channel_visibility_cached`). For a
/// private channel, each recipient is kept only if its connection's
/// authenticated pubkey is a current member; unknown/unauthenticated recipients
/// fail closed. This is the cluster-wide backstop: even if a stale subscription
/// survives on another node after an open->private flip, its events are not
/// delivered here.
///
/// `threaded` is an optional visibility read resolved earlier in the same
/// request (E1 phase-2, §4.8 phase-2 addendum). It is consulted only when its
/// `(community_id, channel_id)` exactly match this fan-out's — a mismatched or
/// absent bundle falls back to the fresh fail-closed lookup below, never to
/// "assume open". Membership checks stay fresh either way; the threaded value
/// only replaces the visibility SELECT.
///
/// A test entry point for plain matches made by hand: production code gates
/// [`FanoutMatch`]es through [`check_fanout_access`].
#[cfg(test)]
pub async fn filter_fanout_by_access(
    state: &AppState,
    community_id: CommunityId,
    stored_event: &StoredEvent,
    matches: Vec<(crate::subscription::ConnId, crate::subscription::SubId)>,
    threaded: Option<&crate::state::ThreadedChannelVisibility>,
) -> Vec<(crate::subscription::ConnId, crate::subscription::SubId)> {
    // Plain matches made by hand: nothing here went through an addressed scope.
    let matches = matches
        .into_iter()
        .map(|key| FanoutMatch {
            key,
            generation: 0,
            addressed: false,
            holder_addressed: false,
        })
        .collect();
    route_fanout_matches(state, community_id, stored_event, matches, threaded)
        .await
        .into_iter()
        .map(|found| found.key)
        .collect()
}

/// The result of the fan-out access gate.
struct FanoutAccess {
    /// Recipients that may receive the event.
    allowed: Vec<FanoutMatch>,
    /// Recipients dropped because a visibility or membership lookup failed,
    /// not because they lack access.
    unverified: Vec<FanoutMatch>,
}

/// The fan-out access gate, also reporting the recipients it dropped only
/// because a lookup failed.
async fn check_non_virtual_fanout_access(
    state: &AppState,
    community_id: CommunityId,
    stored_event: &StoredEvent,
    matches: Vec<FanoutMatch>,
    threaded: Option<&crate::state::ThreadedChannelVisibility>,
) -> FanoutAccess {
    let (matches, unverified_addressed) =
        gate_addressed_recipients(state, community_id, stored_event, matches).await;
    let mut access =
        check_channel_fanout_access(state, community_id, stored_event, matches, threaded).await;
    access.unverified.extend(unverified_addressed);
    access
}

/// Partition matches into non-virtual (ordinary/JWT) and virtual-issuer
/// recipients without touching the database, so ordinary subscribers never
/// wait behind virtual grant verification.
fn partition_virtual_matches(
    state: &AppState,
    matches: Vec<FanoutMatch>,
) -> (Vec<FanoutMatch>, Vec<FanoutMatch>) {
    let mut ordinary = Vec::with_capacity(matches.len());
    let mut virtual_matches = Vec::new();
    for found in matches {
        if state.conn_manager.virtual_grant(found.conn_id()).is_some() {
            virtual_matches.push(found);
        } else {
            ordinary.push(found);
        }
    }
    (ordinary, virtual_matches)
}

/// Verify that every matched virtual-issuer subscriber still holds current
/// live trust before outbound WebSocket delivery, batched by community and
/// deduplicated by distinct principal through the pod's zero-TTL batcher.
///
/// Non-virtual subscribers return `Some(true)` without touching the database.
/// Revoked virtual subscribers are dropped and disconnected through the NIP-FI
/// denial transition; on a database read failure, virtual subscribers fail
/// closed (returned in `unverified` so NIP-AR syncs resync) without closing
/// their sockets, while non-virtual subscribers still receive the event.
async fn gate_virtual_fanout_recipients(
    state: &AppState,
    matches: Vec<FanoutMatch>,
) -> (Vec<FanoutMatch>, Vec<FanoutMatch>) {
    if matches.is_empty() {
        return (matches, Vec::new());
    }
    let mut seen = std::collections::HashSet::with_capacity(matches.len());
    let mut distinct = Vec::with_capacity(matches.len());
    for found in &matches {
        if seen.insert(found.conn_id()) {
            distinct.push(found.conn_id());
        }
    }
    let verdicts = crate::nip_fi_virtual_trust::check_virtual_conns(state, &distinct).await;

    let mut allowed = Vec::with_capacity(matches.len());
    let mut unverified = Vec::new();
    let mut disconnected = std::collections::HashSet::new();
    for found in matches {
        match verdicts.get(&found.conn_id()).copied().flatten() {
            Some(true) => allowed.push(found),
            Some(false) => {
                if disconnected.insert(found.conn_id()) {
                    state.conn_manager.disconnect_nip_fi_conn(found.conn_id());
                }
            }
            None => unverified.push(found),
        }
    }
    (allowed, unverified)
}

/// Single production routing seam shared by live delivery and test helpers:
/// runs non-virtual access checks and NIP-AR sync signals, invokes `on_stage`
/// immediately for ordinary/JWT matches before any virtual-grant DB query,
/// and then verifies virtual matches in one batched read per community.
async fn route_fanout_stages(
    state: &AppState,
    community_id: CommunityId,
    stored: &StoredEvent,
    matches: Vec<FanoutMatch>,
    threaded: Option<&crate::state::ThreadedChannelVisibility>,
    mut on_stage: impl FnMut(Vec<FanoutMatch>),
) {
    state.artifact_syncs.signal_access_change(stored, &matches);
    let access =
        check_non_virtual_fanout_access(state, community_id, stored, matches, threaded).await;
    state
        .artifact_syncs
        .resync_matches(&access.unverified, "resync: access check failed");
    let (ordinary, virtual_matches) = partition_virtual_matches(state, access.allowed);

    let mut emit = |stage: Vec<FanoutMatch>| {
        if stage.is_empty() {
            return;
        }
        let to_send = state.artifact_syncs.divert(stored, stage);
        if !to_send.is_empty() {
            on_stage(to_send);
        }
    };

    emit(ordinary);

    if !virtual_matches.is_empty() {
        let (allowed_virtual, unverified_virtual) =
            gate_virtual_fanout_recipients(state, virtual_matches).await;
        state
            .artifact_syncs
            .resync_matches(&unverified_virtual, "resync: access check failed");
        emit(allowed_virtual);
    }
}

/// Deliver one fan-out batch through [`route_fanout_stages`], serializing the
/// event lazily once and sending ordinary/JWT frames immediately before any
/// virtual grant check starts.
async fn deliver_fanout_matches(
    state: &AppState,
    community_id: CommunityId,
    stored: &StoredEvent,
    matches: Vec<FanoutMatch>,
    threaded: Option<&crate::state::ThreadedChannelVisibility>,
) -> Result<(usize, u32), serde_json::Error> {
    let mut event_json: Option<String> = None;
    let mut serialize_err: Option<serde_json::Error> = None;
    let mut delivered = 0usize;
    let mut drop_count = 0u32;

    route_fanout_stages(state, community_id, stored, matches, threaded, |to_send| {
        if serialize_err.is_some() {
            return;
        }
        let json = match event_json.as_deref() {
            Some(json) => json,
            None => match serde_json::to_string(&stored.event) {
                Ok(json) => event_json.insert(json).as_str(),
                Err(err) => {
                    serialize_err = Some(err);
                    return;
                }
            },
        };
        delivered += to_send.len();
        let frames = fanout_frame_cache(to_send.iter().map(FanoutMatch::sub_id), json);
        drop_count += send_fanout_frames(state, &to_send, &frames);
    })
    .await;

    if let Some(err) = serialize_err {
        return Err(err);
    }
    Ok((delivered, drop_count))
}

/// Access lookups [`gate_addressed_recipients`] runs at once.
const ADDRESSED_ACCESS_LOOKUPS: usize = 16;

/// The read-scope gate for live mention subscriptions (see
/// [`crate::addressed`]). An addressed subscription matches a channel event
/// without naming the channel, so its delivery must itself prove the channel
/// is one the recipient reads. The proof is the set history uses for the same
/// filter: the recipient's cached channel access, which leaves out system and
/// other named-only channels and unlisted open channels. A scoped token's
/// narrowing is already part of the match. The private-channel membership
/// check in [`check_channel_fanout_access`] still applies after this.
///
/// Returns the matches that may continue, and the addressed recipients dropped
/// because the access lookup failed (fail closed, as for visibility).
async fn gate_addressed_recipients(
    state: &AppState,
    community_id: CommunityId,
    stored_event: &StoredEvent,
    matches: Vec<FanoutMatch>,
) -> (Vec<FanoutMatch>, Vec<FanoutMatch>) {
    let Some(channel_id) = stored_event.channel_id else {
        return (matches, Vec::new());
    };
    use futures_util::StreamExt as _;
    // Each addressed match's connection, when it belongs to this community.
    let readers: Vec<Option<Vec<u8>>> = matches
        .iter()
        .map(|found| {
            // The flag the match was made with, never the registry's current
            // answer for the ID: the lookups below await, and a same-ID REQ
            // may have replaced the holder (delivery is fenced on its
            // generation).
            if !found.addressed {
                return None;
            }
            let conn_id = found.conn_id();
            if state.conn_manager.community_for_conn(conn_id) != Some(community_id) {
                return None;
            }
            state.conn_manager.pubkey_for_conn(conn_id)
        })
        .collect();
    // One access read per reader, however many of its subscriptions match,
    // and several readers at once, so a cold cache after a rollout does not
    // hold the worker for one read per reader in turn.
    let distinct: std::collections::HashSet<Vec<u8>> = readers.iter().flatten().cloned().collect();
    let lookups = distinct.into_iter().map(|pubkey| async move {
        let verdict = match state
            .can_read_channel_cached(community_id, &pubkey, channel_id)
            .await
        {
            Ok(readable) => Some(readable),
            Err(e) => {
                warn!(
                    %channel_id,
                    error_kind = %e.kind(),
                    "addressed fan-out: channel access lookup failed"
                );
                None
            }
        };
        (pubkey, verdict)
    });
    let readable: std::collections::HashMap<Vec<u8>, Option<bool>> =
        futures_util::stream::iter(lookups)
            .buffer_unordered(ADDRESSED_ACCESS_LOOKUPS)
            .collect()
            .await;
    let mut passed = Vec::with_capacity(matches.len());
    let mut unverified = Vec::new();
    for (found, reader) in matches.into_iter().zip(&readers) {
        if !found.addressed {
            passed.push(found);
            continue;
        }
        let Some(pubkey) = reader else {
            continue;
        };
        match readable.get(pubkey).copied().flatten() {
            Some(true) => passed.push(found),
            Some(false) => {}
            None => unverified.push(found),
        }
    }
    (passed, unverified)
}

/// The access gate behind [`check_fanout_access`] for channel and global
/// subscriptions.
async fn check_channel_fanout_access(
    state: &AppState,
    community_id: CommunityId,
    stored_event: &StoredEvent,
    matches: Vec<FanoutMatch>,
    threaded: Option<&crate::state::ThreadedChannelVisibility>,
) -> FanoutAccess {
    let verified = |allowed| FanoutAccess {
        allowed,
        unverified: Vec::new(),
    };
    // First enforce the receiver-side tenant label. Subscription indexes are
    // community-scoped, but stale/injected matches and future fan-out helpers
    // must still fail closed at the send chokepoint: a connection bound to
    // community A may never receive an event labelled community B.
    let matches: Vec<_> = matches
        .into_iter()
        .filter(|found| {
            state.conn_manager.community_for_conn(found.conn_id()) == Some(community_id)
        })
        .collect();

    // Author-only kinds (NIP-ER reminders) may only ever be delivered to the
    // event's own author. This gate lives here — the chokepoint shared by the
    // ingest fan-out path and the Redis cross-node `subscribe_local` path, the
    // only paths that route author-only kinds — so no such delivery can bypass
    // it. It runs before (and independent of) the channel-membership filter
    // below because author-only kinds are stored globally (channel_id = None).
    let matches = if buzz_core::kind::is_author_only_event_kind(&stored_event.event) {
        let author = stored_event.event.pubkey.to_bytes();
        matches
            .into_iter()
            .filter(|found| {
                state
                    .conn_manager
                    .pubkey_for_conn(found.conn_id())
                    .is_some_and(|pk| pk == author)
            })
            .collect()
    } else {
        matches
    };

    // Shared-read gate (fan-out): SHARED_GATED_KINDS events fan out to all
    // connections only when carrying ["shared","true"]. Unshared ones are
    // delivered only to the author's own connections, matching REQ semantics.
    let matches = if buzz_core::kind::is_shared_gated_kind(event_kind_u32(&stored_event.event)) {
        let author = stored_event.event.pubkey.to_bytes();
        matches
            .into_iter()
            .filter(|found| {
                let Some(pk) = state.conn_manager.pubkey_for_conn(found.conn_id()) else {
                    return false;
                };
                // Author always receives their own events.
                if pk == author {
                    return true;
                }
                // Foreign connection: allowed only if the event is shared.
                !is_unshared_gated_event(&stored_event.event, &pk)
            })
            .collect()
    } else {
        matches
    };

    // Owner-only kinds (`RESULT_GATED_KINDS`: DM visibility, agent turn
    // metrics, membership notices) reach only the pubkey named in their `p`
    // tag. Same predicate as the pull paths, applied here so local and Redis
    // delivery share it — a kindless `ids:[…]` subscription can otherwise
    // match these events.
    let kind = event_kind_u32(&stored_event.event);
    let matches = if buzz_core::kind::RESULT_GATED_KINDS.contains(&kind) {
        matches
            .into_iter()
            .filter(|found| {
                state
                    .conn_manager
                    .pubkey_for_conn(found.conn_id())
                    .is_some_and(|pk| {
                        buzz_core::filter::reader_authorized_for_event(
                            &stored_event.event,
                            &hex::encode(pk),
                        )
                    })
            })
            .collect()
    } else {
        matches
    };

    let matches = if buzz_db::git_visibility::KINDS.contains(&(kind as i32)) {
        let ids: std::collections::HashSet<_> =
            matches.iter().map(|found| found.conn_id()).collect();
        let recipients: Vec<_> = ids
            .into_iter()
            .filter_map(|id| state.conn_manager.git_subscription_reader(id))
            .collect();
        let allowed = match state
            .db
            .git_metadata_recipients(community_id, stored_event, &recipients)
            .await
        {
            Ok(ids) => ids.into_iter().collect::<std::collections::HashSet<_>>(),
            Err(error) => {
                warn!(error_kind = %error.kind(), "Git metadata access lookup failed");
                return FanoutAccess {
                    allowed: Vec::new(),
                    unverified: matches,
                };
            }
        };
        matches
            .into_iter()
            .filter(|found| allowed.contains(&found.conn_id()))
            .collect()
    } else {
        matches
    };

    let Some(channel_id) = stored_event.channel_id else {
        return verified(matches);
    };
    // Fence 3 (§4.8 phase-2): the threaded value is used only when it was
    // resolved under exactly this (community_id, channel_id); anything else
    // falls through to the fresh lookup. Fence 1: absence of a usable threaded
    // value is never "open" — it is the same fail-closed path as before.
    let visibility = match threaded {
        Some(t) if t.community_id == community_id && t.channel_id == channel_id => {
            Ok(t.visibility.clone())
        }
        _ => {
            state
                .channel_visibility_cached(community_id, channel_id, None)
                .await
        }
    };
    match visibility {
        Ok(v) if v != "private" => return verified(matches),
        Ok(_) => {}
        // A deleted channel grants no one access. That is an answer, not a
        // failed check, so its recipients are not unverified.
        Err(buzz_db::DbError::ChannelNotFound(_)) => return verified(Vec::new()),
        Err(e) => {
            // Fail closed: if we cannot determine visibility, do not leak a
            // possibly-private channel's events.
            warn!(%channel_id, "fan-out access filter: visibility lookup failed: {e}");
            return FanoutAccess {
                allowed: Vec::new(),
                unverified: matches,
            };
        }
    }

    // One membership read for every recipient the cache lacks, not one per
    // recipient: each read would wait on the pool in turn.
    let recipients: Vec<_> = matches
        .into_iter()
        .filter_map(|found| {
            let pubkey = state.conn_manager.pubkey_for_conn(found.conn_id())?;
            Some((found, pubkey))
        })
        .collect();
    let members = state
        .members_cached(
            community_id,
            channel_id,
            recipients.iter().map(|(_, pubkey)| pubkey.clone()),
        )
        .await;
    let mut allowed = Vec::with_capacity(recipients.len());
    let mut unverified = Vec::new();
    for (found, pubkey) in recipients {
        if members.members.contains(&pubkey) {
            allowed.push(found);
        } else if members.unverified.contains(&pubkey) {
            unverified.push(found);
        }
    }
    FanoutAccess {
        allowed,
        unverified,
    }
}

/// Pass fan-out matches through the access gate, and return the ones that
/// receive the event itself. Syncs among the matches get its change signal
/// instead (NIP-AR rule 5), and each fan-out path calls this, so none of them
/// can skip a sync.
#[cfg(test)]
pub(crate) async fn route_fanout_matches(
    state: &AppState,
    community_id: CommunityId,
    stored: &StoredEvent,
    matches: Vec<FanoutMatch>,
    threaded: Option<&crate::state::ThreadedChannelVisibility>,
) -> Vec<FanoutMatch> {
    let mut passed = Vec::new();
    route_fanout_stages(state, community_id, stored, matches, threaded, |stage| {
        passed.extend(stage);
    })
    .await;
    passed
}

/// Deliver one event to this relay's local subscribers through the access gate.
///
/// This is the single guarded send path for relay-local EVENT delivery. It runs
/// `fan_out()` to find matching subscriptions, then `filter_fanout_by_access()`
/// to drop recipients without access (private-channel non-members, author-only
/// kinds delivered to non-authors), then writes the EVENT frames. The invariant
/// it enforces: a registered subscription is never sufficient for delivery —
/// delivery always revalidates access on the sending pod, so a stale
/// subscription surviving a membership/visibility change (e.g. after an
/// open→private flip or a cross-pod cache lag) cannot leak events.
///
/// All relay-local live fan-out routes through here. The two exceptions are
/// `dispatch_persistent_event` (persistent ingest) and `fan_out_pubsub_event`
/// (Redis cross-node), which call `filter_fanout_by_access` inline so the same
/// access gate applies; the latter additionally skips local echoes.
pub(crate) async fn fan_out_event_to_local_subscribers(
    state: &AppState,
    community_id: CommunityId,
    stored: &StoredEvent,
) {
    let matches = state.sub_registry.fan_out_scoped(community_id, stored);
    match deliver_fanout_matches(state, community_id, stored, matches, None).await {
        Ok((delivered, drop_count)) => {
            metrics::histogram!("buzz_fanout_recipients").record(delivered as f64);
            if drop_count > 0 {
                tracing::warn!(
                    event_id = %stored.event.id.to_hex(),
                    drop_count,
                    "fan-out: {drop_count} connection(s) cancelled due to full/closed buffers"
                );
            }
        }
        Err(e) => {
            error!(event_id = %stored.event.id.to_hex(), "Failed to serialize event for fan-out: {e}");
        }
    }
}

/// Deliver a committed relay-signed event once: to other relays through Redis,
/// then to this relay's subscribers. Both sides pass every recipient through
/// the access gate. Clients that miss it read the stored event on their next
/// fetch. Whether Redis accepted it.
pub(crate) async fn deliver_relay_event(
    state: &AppState,
    tenant: &TenantContext,
    stored: &StoredEvent,
) -> bool {
    let community = tenant.community();
    let topic = match stored.channel_id {
        Some(channel) => EventTopic::Channel(channel),
        None => EventTopic::Global,
    };
    state.mark_local_event(community, &stored.event.id);
    let published = match state
        .pubsub
        .publish_event(tenant, topic, &stored.event)
        .await
    {
        Ok(_) => true,
        Err(e) => {
            state
                .local_event_ids
                .invalidate(&(community, stored.event.id.to_bytes()));
            warn!(event_id = %stored.event.id.to_hex(), "Redis publish failed: {e}");
            false
        }
    };
    fan_out_event_to_local_subscribers(state, community, stored).await;
    published
}

/// Fan out one event received from Redis pub/sub to this relay's local subscribers.
#[tracing::instrument(skip_all)]
pub async fn fan_out_pubsub_event(state: &Arc<AppState>, channel_event: buzz_pubsub::ChannelEvent) {
    if take_local_echo(state, &channel_event) {
        return;
    }
    let community_id = channel_event.community_id;
    let route = pubsub_route(&channel_event);
    deliver_pubsub_event(
        state,
        community_id,
        &pubsub_stored_event(channel_event),
        route,
    )
    .await;
}

/// Report whether `channel_event` is the Redis echo of an event this relay
/// already fanned out in-process, consuming the echo record if so.
///
/// The dedup key is `(community_id, event_id)` — a same-id event arriving for a
/// *different* community is a distinct delivery and must not be suppressed.
/// The cache has TTL-based eviction (60s) so entries are bounded regardless of
/// subscriber health.
///
/// An event can be published to two topics: its channel's, and an addressed
/// partition. Each topic's echo is recorded and consumed separately (the
/// addressed one in `local_addressed_event_ids`), so the first echo back does
/// not consume the record the second needs.
pub(crate) fn take_local_echo(state: &AppState, channel_event: &buzz_pubsub::ChannelEvent) -> bool {
    let echo_key = (
        channel_event.community_id,
        channel_event.event.id.to_bytes(),
    );
    let record = match channel_event.topic {
        buzz_pubsub::EventTopic::Addressed => &state.local_addressed_event_ids,
        buzz_pubsub::EventTopic::Channel(_) | buzz_pubsub::EventTopic::Global => {
            &state.local_event_ids
        }
    };
    if record.get(&echo_key).is_some() {
        record.invalidate(&echo_key);
        return true;
    }
    false
}

/// The `StoredEvent` a Redis event fans out as.
///
/// The publishing relay resolved the channel id: the `Channel(id)` topic's own
/// id, the addressed envelope's id, or none for a channel-less event, which
/// selects the global subscriber index. It never comes from the event's tags.
pub(crate) fn pubsub_stored_event(channel_event: buzz_pubsub::ChannelEvent) -> StoredEvent {
    StoredEvent::new(channel_event.event, channel_event.channel_id)
}

/// Which subscription scopes the topic `channel_event` arrived on delivers to.
pub(crate) fn pubsub_route(
    channel_event: &buzz_pubsub::ChannelEvent,
) -> crate::subscription::FanoutRoute {
    match channel_event.topic {
        buzz_pubsub::EventTopic::Addressed => crate::subscription::FanoutRoute::Addressed,
        buzz_pubsub::EventTopic::Channel(_) | buzz_pubsub::EventTopic::Global => {
            crate::subscription::FanoutRoute::Channel
        }
    }
}

/// Deliver one Redis event that is not a local echo to this relay's local
/// subscribers, through the access gate.
pub(crate) async fn deliver_pubsub_event(
    state: &Arc<AppState>,
    community_id: CommunityId,
    stored: &StoredEvent,
    route: crate::subscription::FanoutRoute,
) {
    let matches = state
        .sub_registry
        .fan_out_routed(community_id, stored, route);
    metrics::counter!("buzz_multinode_fanout_total").increment(1);
    match deliver_fanout_matches(state, community_id, stored, matches, None).await {
        Ok((_, drop_count)) => {
            if drop_count > 0 {
                tracing::warn!(
                    event_id = %stored.event.id.to_hex(),
                    drop_count,
                    "multi-node fan-out: {drop_count} connection(s) dropped"
                );
            }
        }
        Err(e) => {
            tracing::error!("Failed to serialize event for multi-node fan-out: {e}");
        }
    }
}

/// Schedule post-commit delivery/side effects for a stored event.
///
/// This intentionally returns after only the bounded audit enqueue has completed:
/// NIP-01 `OK` means the event was durably accepted, not that Redis publish,
/// local fan-out, or workflow triggering have completed. Keeping audit enqueue on
/// the awaited path preserves the bounded-channel backpressure posture when the
/// audit DB is overloaded; the spawned task still runs the same guarded fan-out
/// path, Redis publish, `mark_local_event` echo dedupe, and delivery metrics as
/// the former inline path.
pub(crate) async fn dispatch_persistent_event(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    stored_event: &StoredEvent,
    kind_u32: u32,
    actor_pubkey_hex: &str,
    threaded_visibility: Option<crate::state::ThreadedChannelVisibility>,
) -> usize {
    let event_id_hex = stored_event.event.id.to_hex();
    enqueue_event_created_audit(
        tenant,
        state,
        stored_event,
        kind_u32,
        actor_pubkey_hex,
        &event_id_hex,
    )
    .await;

    let tenant = tenant.clone();
    let state = Arc::clone(state);
    let stored_event = stored_event.clone();
    let actor_pubkey_hex = actor_pubkey_hex.to_owned();

    metrics::counter!("buzz_post_commit_dispatch_scheduled_total").increment(1);
    tokio::spawn(async move {
        let (recipients, _) = dispatch_persistent_event_inner(
            &tenant,
            &state,
            &stored_event,
            kind_u32,
            &actor_pubkey_hex,
            false,
            threaded_visibility,
        )
        .await;
        debug!(
            event_id = %event_id_hex,
            recipients,
            "post-commit dispatch complete"
        );
    });

    0
}

/// [`dispatch_persistent_event`] awaited, for a caller that retries when
/// the first Redis publish failed. Whether Redis accepted it.
pub(crate) async fn dispatch_persistent_event_awaited(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    stored_event: &StoredEvent,
    kind_u32: u32,
    actor_pubkey_hex: &str,
) -> bool {
    dispatch_persistent_event_inner(
        tenant,
        state,
        stored_event,
        kind_u32,
        actor_pubkey_hex,
        true,
        None,
    )
    .await
    .1
}

/// Run post-commit delivery/side effects for a stored event: the local
/// recipient count, and whether the first Redis publish succeeded.
async fn dispatch_persistent_event_inner(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    stored_event: &StoredEvent,
    kind_u32: u32,
    actor_pubkey_hex: &str,
    enqueue_audit: bool,
    threaded_visibility: Option<crate::state::ThreadedChannelVisibility>,
) -> (usize, bool) {
    // No `crate::conformance` emit here — the spec doesn't have a
    // separate fan-out action. Acceptance was already recorded at the
    // ingest seam (`crates/buzz-relay/src/handlers/ingest.rs`'s
    // WriteInsert/WriteInsertGlobal/WriteDuplicate emit). The fan-out
    // surfaces as `ReadMessageRows` observations on the subscriber side
    // (read seam in req.rs, emitted by the held-back read-seam diff).
    let event_id_hex = stored_event.event.id.to_hex();

    let topic = match stored_event.channel_id {
        Some(channel_id) => EventTopic::Channel(channel_id),
        None => EventTopic::Global,
    };
    let published =
        super::artifact_sync::publish_reliably(state, tenant, topic, stored_event).await;

    let matches = state
        .sub_registry
        .fan_out_scoped(tenant.community(), stored_event);
    let match_count = match deliver_fanout_matches(
        state,
        tenant.community(),
        stored_event,
        matches,
        threaded_visibility.as_ref(),
    )
    .await
    {
        Ok((delivered, drop_count)) => {
            metrics::histogram!("buzz_fanout_recipients").record(delivered as f64);
            debug!(
                event_id = %event_id_hex,
                channel_id = ?stored_event.channel_id,
                match_count = delivered,
                "Fan-out"
            );
            if drop_count > 0 {
                tracing::warn!(
                    event_id = %event_id_hex,
                    drop_count,
                    "fan-out: {drop_count} connection(s) cancelled due to full/closed buffers"
                );
            }
            delivered
        }
        Err(e) => {
            error!(event_id = %event_id_hex, "Failed to serialize event for fan-out: {e}");
            metrics::counter!("buzz_post_commit_dispatch_errors_total", "stage" => "serialize")
                .increment(1);
            return (0, published);
        }
    };

    // Search indexing needs no step here: Postgres search reads the stored
    // event row, and with OpenSearch on, the transaction that stored the event
    // also queued its search outbox row for the indexer.

    if enqueue_audit {
        enqueue_event_created_audit(
            tenant,
            state,
            stored_event,
            kind_u32,
            actor_pubkey_hex,
            &event_id_hex,
        )
        .await;
    }

    // Skip workflow triggering for workflow-execution kinds and relay-signed workflow messages.
    let is_relay_workflow_msg = stored_event.event.pubkey == state.relay_keypair.public_key()
        && stored_event
            .event
            .tags
            .iter()
            .any(|t| t.as_slice().first().map(|s| s.as_str()) == Some("buzz:workflow"));

    if !buzz_core::kind::is_workflow_execution_kind(kind_u32)
        && !buzz_core::kind::is_command_kind(kind_u32)
        && !is_relay_workflow_msg
        && kind_u32 != KIND_GIFT_WRAP
    {
        let workflow_engine = Arc::clone(&state.workflow_engine);
        let workflow_event = stored_event.clone();
        let trigger_kind = kind_u32.to_string();
        let workflow_community_host = tenant.host().to_owned();
        // The event was stored under `tenant.community()`; `StoredEvent` does
        // not carry the community, so pass it explicitly. The same channel UUID
        // can exist in another community — scoping the workflow lookup to this
        // community keeps a colliding channel id in B from triggering A's
        // workflows.
        let workflow_community = tenant.community();
        tokio::spawn(async move {
            if let Err(e) = workflow_engine
                .on_event(workflow_community, &workflow_event)
                .await
            {
                tracing::error!(event_id = ?workflow_event.event.id, "Workflow trigger failed: {e}");
            } else {
                metrics::counter!(
                    "buzz_workflow_runs_total",
                    "trigger" => trigger_kind,
                    "community" => workflow_community_host
                )
                .increment(1);
            }
        });
    }

    // Offline-mention safety net (#1743): if a channel message *explicitly*
    // @mentions an agent (bot member) that has no presence key, the fan-out
    // above delivered nothing to it — it has no live subscription. Rather
    // than let the mention silently vanish, emit a system notice into the
    // channel so the sender and any human observer can see the target is
    // offline. Only `mention` tags count (not structural reply-author `p`
    // tags from buildReplyTags). Spawned so it never adds latency to
    // dispatch; best-effort (never blocks or fails the event).
    //
    // Presence is a reachability warning only — not a delivery receipt that
    // a particular harness subscription admitted the event (see also #2386).
    if kind_u32 == buzz_core::kind::KIND_STREAM_MESSAGE {
        if let Some(channel_id) = stored_event.channel_id {
            let mentioned = explicit_mention_pubkeys_from_tags(&stored_event.event.tags);
            if !mentioned.is_empty() {
                let tenant = tenant.clone();
                let state = Arc::clone(state);
                tokio::spawn(async move {
                    notify_offline_agent_mentions(&tenant, &state, channel_id, mentioned).await;
                });
            }
        }
    }

    (match_count, published)
}

/// Collect explicit `@mention` targets from event tags.
///
/// Producers emit `["mention", pubkey]` in parallel with `p` for intentional
/// authored @mentions (SDK/CLI `build_message`, Desktop ordinary composer /
/// `buildReplyTags` mention loop, Mobile `SendMessage`). The non-member
/// "send without inviting" path also uses bare `mention` tags.
/// Structural reply-author `p` alone must **not** count (Brad #2296 / #1862).
///
/// - Dedupes first-seen hex (lowercased)
/// - Skips malformed tags (missing/empty pubkey)
/// - Ignores bare `p` tags entirely
pub(crate) fn explicit_mention_pubkeys_from_tags(tags: &nostr::Tags) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for t in tags.iter() {
        if t.kind().to_string() != "mention" {
            continue;
        }
        let Some(raw) = t.content() else {
            continue;
        };
        let hex = raw.trim().to_ascii_lowercase();
        if hex.is_empty() {
            continue;
        }
        if seen.insert(hex.clone()) {
            out.push(hex);
        }
    }
    out
}

/// Pure selection: mentioned bot hexes with no presence key (offline).
/// Presence (any status value) means "not offline" for this warning — we do
/// **not** treat offline presence statuses specially and we never claim delivery.
pub(crate) fn select_offline_mentioned_bots(
    mentioned_hex: &[String],
    bot_hexes: &std::collections::HashSet<String>,
    present: &std::collections::HashMap<String, String>,
) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for hex in mentioned_hex {
        if !bot_hexes.contains(hex) {
            continue;
        }
        if present.contains_key(hex) {
            continue;
        }
        if seen.insert(hex.clone()) {
            out.push(hex.clone());
        }
    }
    out
}

/// Emit a system notice for any *explicitly* @mentioned agent (bot member)
/// that is offline when the mention is dispatched (#1743).
///
/// Best-effort and side-effect-only: presence/DB lookups or emit failures are
/// logged and skipped — they never fail the original message ingest (caller
/// already identical-spawned after dispatch).
///
/// Only agents that are (a) bot members of this community and (b) have no
/// presence key are reported. Human `p` / non-bot primary tags never emit an
/// agent notice. Online agents (any presence key) are never flagged.
async fn notify_offline_agent_mentions(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    channel_id: uuid::Uuid,
    mentioned_hex: Vec<String>,
) {
    use nostr::PublicKey;

    let bots = match state.db.get_bot_members(Scope::Community(tenant.community())).await {
        Ok(bots) => bots,
        Err(e) => {
            warn!(channel = %channel_id, error = %e, "offline-mention: bot lookup failed");
            return;
        }
    };
    if bots.is_empty() {
        return;
    }
    let mut bot_names: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for b in &bots {
        let hex = hex::encode(&b.pubkey);
        let name = b
            .display_name
            .clone()
            .unwrap_or_else(|| format!("agent {}", &hex[..hex.len().min(8)]));
        bot_names.insert(hex, name);
    }

    let mentioned_bots: Vec<(String, PublicKey)> = mentioned_hex
        .iter()
        .filter(|hex| bot_names.contains_key(*hex))
        .filter_map(|hex| PublicKey::from_hex(hex).ok().map(|pk| (hex.clone(), pk)))
        .collect();
    if mentioned_bots.is_empty() {
        return;
    }

    let pubkeys: Vec<PublicKey> = mentioned_bots.iter().map(|(_, pk)| *pk).collect();
    let present = match state.pubsub.get_presence_bulk(tenant, &pubkeys).await {
        Ok(map) => map,
        Err(e) => {
            // Presence failure must not affect the original message (already accepted).
            warn!(channel = %channel_id, error = %e, "offline-mention: presence lookup failed");
            return;
        }
    };

    let bot_hex_set: std::collections::HashSet<String> =
        mentioned_bots.iter().map(|(hex, _)| hex.clone()).collect();
    let candidate_hex: Vec<String> = mentioned_bots.iter().map(|(hex, _)| hex.clone()).collect();
    let offline = select_offline_mentioned_bots(&candidate_hex, &bot_hex_set, &present);
    for hex in &offline {
        let name = bot_names
            .get(hex)
            .cloned()
            .unwrap_or_else(|| "agent".to_string());
        let content = serde_json::json!({
            "type": "agent_mention_undelivered",
            "agent_pubkey": hex,
            "agent_name": name,
            "message": format!("{name} is offline and may not see this mention."),
        });
        if let Err(e) =
            crate::handlers::side_effects::emit_system_message(
                tenant,
                state,
                channel_id,
                content,
                chrono::Utc::now(),
            )
                .await
        {
            // Emit failure must not fail the original message (already accepted).
            warn!(channel = %channel_id, error = %e, "offline-mention: system notice emit failed");
        } else {
            metrics::counter!("buzz_agent_mention_undelivered_total").increment(1);
        }
    }
}

async fn enqueue_event_created_audit(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    stored_event: &StoredEvent,
    kind_u32: u32,
    actor_pubkey_hex: &str,
    event_id_hex: &str,
) {
    let Some(audit_tx) = &state.audit_tx else {
        return;
    };
    // Audit via bounded channel (capacity 1000). Uses .send().await so entries
    // are never silently dropped — backpressure propagates to the event handler
    // if the queue is full. This is intentional: the audit advisory lock already
    // serializes writes (at most 1 in-flight), so a full queue means the audit
    // DB is genuinely overloaded and the relay should slow down rather than
    // accumulate unbounded in-memory state. DB write failures in the worker are
    // logged but not retried (same as the previous per-event tokio::spawn).
    let audit_entry = buzz_audit::NewAuditEntry {
        community_id: tenant.community(),
        action: buzz_audit::AuditAction::EventCreated,
        // Record the *actor* the caller resolved (authenticated principal for
        // ingest, triggering user for workflow posts), not `stored_event.event
        // .pubkey`. For relay-signed events (workflow sink, side-effect emits)
        // the claimed author is the relay key, so deriving from the event would
        // erase the human behind the action from the audit trail. This mirrors
        // the pre-rewrite semantics, ported to the raw-bytes column.
        actor_pubkey: hex::decode(actor_pubkey_hex).ok(),
        object_id: Some(event_id_hex.to_owned()),
        detail: serde_json::json!({
            "event_kind": kind_u32,
            "channel_id": stored_event.channel_id,
        }),
    };
    if let Err(e) = audit_tx.send(audit_entry).await {
        error!(event_id = %event_id_hex, "Audit channel closed — entry lost: {e}");
        metrics::counter!("buzz_audit_send_errors_total").increment(1);
    }
}

/// Handle an EVENT message from a WebSocket connection.
///
/// Extracts auth from the WS connection, dispatches ephemeral events locally,
/// and delegates persistent events to [`super::ingest::ingest_event`].
#[tracing::instrument(skip_all, fields(event_id, kind))]
pub async fn handle_event(event: Event, conn: Arc<ConnectionState>, state: Arc<AppState>) {
    let start = std::time::Instant::now();
    let event_id_hex = event.id.to_hex();
    let kind_u32 = event_kind_u32(&event);
    let mut write = crate::access::WriteLog::new(&conn, &event);
    let kind_str = bounded_kind_label(kind_u32);

    // Record the declared span fields now that we have the values.
    tracing::Span::current()
        .record("event_id", event_id_hex.as_str())
        .record("kind", kind_u32);

    debug!(event_id = %event_id_hex, kind = kind_u32, "EVENT");
    // Fleet-wide received counter: kind-only, no community tag.
    // Rationale: bounded_kind_label passes through all 10k values in
    // 20000..=29999 (client-controlled ephemeral range). Crossing kind ×
    // community would produce up to millions of series. Keep kind fleet-wide.
    metrics::counter!("buzz_events_received_total", "kind" => kind_str).increment(1);
    // Per-community volume counter: community-only, no kind tag.
    // Use this for per-community throughput graphs; the fleet counter above
    // for per-kind breakdowns.
    metrics::counter!(
        "buzz_community_events_received_total",
        "community" => conn.tenant.host().to_owned()
    )
    .increment(1);

    let (conn_id, pubkey_bytes, auth_pubkey, scopes, channel_ids) = {
        match conn.auth_state_snapshot() {
            AuthState::Authenticated(ctx) => (
                conn.conn_id,
                ctx.pubkey.to_bytes().to_vec(),
                ctx.pubkey,
                ctx.scopes.clone(),
                ctx.channel_ids.clone(),
            ),
            _ => {
                reject("auth");
                write.ok(
                    &conn,
                    &event_id_hex,
                    false,
                    "auth-required: not authenticated",
                );
                return;
            }
        }
    };

    // Must run before both ephemeral and persistent branches. Persistent
    // events get a second check inside ingest_event() (step 3), but
    // ephemeral events bypass the pipeline entirely.
    let is_gift_wrap = kind_u32 == KIND_GIFT_WRAP;
    if event.pubkey != auth_pubkey && !is_gift_wrap {
        reject("invalid");
        write.ok(
            &conn,
            &event_id_hex,
            false,
            "invalid: event pubkey does not match authenticated identity",
        );
        return;
    }

    if kind_u32 == buzz_core::kind::KIND_NIP_FI_ASSERTION {
        reject("invalid");
        write.ok(
            &conn,
            &event_id_hex,
            false,
            "invalid: NIP-FI assertions cannot be published",
        );
        return;
    }

    if kind_u32 == buzz_core::kind::KIND_AUTH {
        reject("invalid");
        write.ok(
            &conn,
            &event_id_hex,
            false,
            "invalid: AUTH events cannot be submitted via EVENT",
        );
        return;
    }

    if let Err(message) = crate::admission::migration::validate_kind(&event) {
        reject("invalid");
        write.ok(&conn, &event_id_hex, false, message);
        return;
    }

    // Ingest rejects relay-only kinds, but ephemeral kinds never reach it.
    if is_ephemeral(kind_u32) && buzz_core::kind::is_relay_only_kind(kind_u32) {
        reject("restricted");
        write.ok(&conn, &event_id_hex, false, "restricted: relay-only kind");
        return;
    }

    // Observer frames and ephemeral kinds return before ingest, so they take
    // the ban / timeout write-block here. Persistent kinds get the same check
    // in ingest, and so does NIP-43 leave (28936), which is ephemeral-range but
    // ingested.
    if kind_u32 == KIND_AGENT_OBSERVER_FRAME
        || (is_ephemeral(kind_u32) && kind_u32 != buzz_core::kind::KIND_NIP43_LEAVE_REQUEST)
    {
        if let Err(e) =
            super::ingest::enforce_write_restriction(&state, &conn.tenant, kind_u32, &auth_pubkey)
                .await
        {
            let (message, reason) = match e.into_legacy() {
                // `into_legacy` never returns `Ban` or `NipFiDenied`; fail closed here.
                IngestError::Internal(_)
                | IngestError::Migration(_)
                | IngestError::Ban { .. }
                | IngestError::NipFiDenied(_) => (
                    "error: internal error checking restriction state".to_string(),
                    "error",
                ),
                IngestError::AuthFailed(m)
                | IngestError::Rejected(m)
                | IngestError::CanvasConflict(m) => (m, "auth"),
            };
            reject(reason);
            write.ok(&conn, &event_id_hex, false, &message);
            return;
        }
    }

    if kind_u32 == KIND_AGENT_OBSERVER_FRAME {
        if !scopes.is_empty() && !scopes.contains(&buzz_auth::Scope::MessagesWrite) {
            reject("scope");
            write.ok(
                &conn,
                &event_id_hex,
                false,
                "restricted: insufficient scope for agent observer frames",
            );
            return;
        }
        // P1-b: acquire an effect permit before the observer handler's
        // side effects (owner/cache checks, local_event_ids update, Redis
        // fan-out, OK ack). Without this, a frame accepted just before
        // expiry can complete post-expiry effects past identity revocation.
        // [FI-TRACE-LEASE-BOUND]
        //
        // Test hook: fires immediately before acquire_effect.
        // [nip_fi_test_hooks::observer_event_hook]
        #[cfg(test)]
        crate::nip_fi_test_hooks::before_observer_event(conn.tenant.community()).await;
        let _observer_permit = match conn.nip_fi_gate.acquire_effect().await {
            Ok(permit) => permit,
            Err(crate::nip_fi_gate::SessionExpired) => {
                // Fix 4: post-upgrade expiry is an authorization_denied event when
                // an FI assertion is present. Gate is off_mode when no assertion
                // exists, so SessionExpired here always implies an active FI session.
                // [FI-TRACE-DENIAL-ORACLE, NIP-FI §authorization_denied]
                write.ok(
                    &conn,
                    &event_id_hex,
                    false,
                    "restricted: authorization denied",
                );
                return;
            }
        };
        handle_agent_observer_event(event, conn_id, &event_id_hex, conn, state, &mut write).await;
        return;
    }

    // Scope enforcement for ephemeral kinds: require MessagesWrite.
    // Persistent events skip this gate and rely on
    // ingest_event()'s per-kind scope allowlist instead, so a token with
    // only ChannelsWrite can still submit kind:9002 via WS.
    //
    // NIP-43 leave (28936) sits in the ephemeral range but is a membership
    // command: it must reach ingest, which removes membership and revokes
    // live access.
    if is_ephemeral(kind_u32) && kind_u32 != buzz_core::kind::KIND_NIP43_LEAVE_REQUEST {
        if !scopes.is_empty() && !scopes.contains(&buzz_auth::Scope::MessagesWrite) {
            reject("scope");
            write.ok(
                &conn,
                &event_id_hex,
                false,
                "restricted: insufficient scope for ephemeral events",
            );
            return;
        }
        // Cached: this runs per ephemeral event. Persistent ingest keeps the
        // uncached read as its durable write fence.
        match state
            .is_community_active_cached(conn.tenant.community())
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                reject("restricted");
                write.ok(
                    &conn,
                    &event_id_hex,
                    false,
                    "restricted: community writes are fenced",
                );
                return;
            }
            Err(error) => {
                reject("error");
                tracing::warn!(%error, event_id = %event_id_hex, "failed to check ephemeral-event community lifecycle");
                write.ok(&conn, &event_id_hex, false, "error: internal server error");
                return;
            }
        }
        // B2: acquire effect permit immediately before the irreversible
        // ephemeral publication (Redis/local fan-out or presence mutation).
        // [FI-TRACE-LEASE-BOUND, B2 seam: ephemeral EVENT]
        let _event_permit = match conn.nip_fi_gate.acquire_effect().await {
            Ok(permit) => permit,
            Err(crate::nip_fi_gate::SessionExpired) => {
                // Fix 4: [FI-TRACE-DENIAL-ORACLE]
                write.ok(
                    &conn,
                    &event_id_hex,
                    false,
                    "restricted: authorization denied",
                );
                return;
            }
        };
        match handle_ephemeral_event(
            event,
            conn_id,
            pubkey_bytes,
            auth_pubkey,
            Arc::clone(&conn),
            state,
        )
        .await
        {
            Ok(()) => {
                write.ok(&conn, &event_id_hex, true, "");
            }
            Err(e) => {
                // Rejections carry the ingest taxonomy so backend failures
                // count as `error` — a Redis presence-storage outage is a
                // server fault, not client misbehavior — while genuine
                // client-input rejections (bad signature, non-member
                // sender) stay `invalid`. The ephemeral handler only emits
                // fixed, sanitized message strings, so unlike the
                // persistent arm below, `Internal` text is safe to forward
                // verbatim.
                let (message, reason) = match e.into_legacy() {
                    IngestError::Rejected(message) => (message, "invalid"),
                    IngestError::CanvasConflict(message) => (message, "invalid"),
                    IngestError::AuthFailed(message) => (message, "auth"),
                    IngestError::Internal(message) => (message, "error"),
                    IngestError::Migration(refusal) => (refusal.message(), "rate-limited"),
                    // `into_legacy` never returns `Ban` or `NipFiDenied`; fail closed here.
                    IngestError::Ban { .. } | IngestError::NipFiDenied(_) => {
                        ("error: internal server error".to_string(), "error")
                    }
                };
                reject(reason);
                write.ok(&conn, &event_id_hex, false, &message);
            }
        }
        return;
    }

    // The permit below is refused once the session's deadline, which the
    // assertion's own deadline bounds, has passed, and is held through
    // ingest: a class is recorded only while its assertion is live.
    let ingest_auth = IngestAuth::Nip42 {
        pubkey: auth_pubkey,
        scopes,
        channel_ids,
        conn_id,
        issuer: conn
            .nip_fi_assertion
            .as_ref()
            .map(buzz_auth::VerifiedAssertion::actor_class),
    };

    // B2: acquire effect permit immediately before the persistent ingest call.
    // The permit is held through ingest_event() (DB write + side effects +
    // fan-out) and the OK send.
    // [FI-TRACE-LEASE-BOUND, B2 seam: persistent EVENT]
    //
    // Test hook: fires immediately before acquire_effect so a test can arm
    // expiry in the async gap between handler dispatch and permit acquisition.
    // [nip_fi_test_hooks::event_ingest_hook]
    #[cfg(test)]
    crate::nip_fi_test_hooks::before_event_ingest(conn.tenant.community()).await;
    let _event_permit = match conn.nip_fi_gate.acquire_effect().await {
        Ok(permit) => permit,
        Err(crate::nip_fi_gate::SessionExpired) => {
            // Fix 4: [FI-TRACE-DENIAL-ORACLE]
            write.ok(
                &conn,
                &event_id_hex,
                false,
                "restricted: authorization denied",
            );
            return;
        }
    };

    // Only schedule instructions and agent role grants consume deferred admission; avoid locking
    // `nip_fi_gate` / `auth_state` or allocating strings on ordinary live events.
    let deferred = matches!(
        kind_u32,
        buzz_core::kind::KIND_SCHEDULE_INSTRUCTION | buzz_core::kind::KIND_AGENT_ROLE_GRANT
    )
    .then(|| super::ingest::DeferredActionAdmission {
        nip_fi: conn.nip_fi_assertion.as_ref().map(|a| {
            super::ingest::DeferredNipFi::from_assertion(
                a,
                conn.nip_fi_gate.admitted_at_mono,
                conn.nip_fi_gate.admitted_at_storage,
            )
        }),
        nip_oa_auth_tag: conn.nip_fi_gate.nip_oa_auth_tag(),
        admitted_owner: conn
            .nip_fi_assertion
            .as_ref()
            .and_then(|a| a.owner().map(|pk| pk.to_bytes()))
            .or_else(|| match conn.auth_state_snapshot() {
                crate::connection::AuthState::Authenticated(ctx) => {
                    ctx.agent_owner_pubkey.map(|pk| pk.to_bytes())
                }
                _ => None,
            }),
    });

    match super::ingest::ingest_event_with_deferred_admission(
        &state,
        &conn.tenant,
        event,
        ingest_auth,
        deferred,
    )
    .await
    {
        Ok(result) => {
            if result.accepted {
                // buzz_events_stored_total is emitted inside ingest_event()
                // (shared WS/HTTP seam), not here.
                info!(
                    event_id = %result.event_id,
                    kind = kind_u32,
                    conn_id = %conn_id,
                    "Event ingested"
                );
            }
            record_event_processing(
                start,
                if result.accepted {
                    "accepted"
                } else {
                    "not_accepted"
                },
            );
            write.ok(&conn, &result.event_id, result.accepted, &result.message);
        }
        Err(e) => {
            let e = e.into_legacy();
            // Sanitize internal errors — don't leak DB/system details over WS.
            let (msg, reason) = match &e {
                IngestError::Rejected(m) => (m.clone(), "invalid"),
                IngestError::CanvasConflict(m) => (m.clone(), "invalid"),
                IngestError::AuthFailed(m) => (m.clone(), "auth"),
                IngestError::Migration(refusal) => (refusal.message(), "rate-limited"),
                // `into_legacy` never returns `Ban` or `NipFiDenied`; fail closed here.
                IngestError::Internal(_)
                | IngestError::Ban { .. }
                | IngestError::NipFiDenied(_) => {
                    ("error: internal server error".to_string(), "error")
                }
            };
            record_event_processing(start, reason);
            reject(reason);
            write.ok(&conn, &event_id_hex, false, &msg);
        }
    }
}

/// Handle ephemeral events (kind 20000–29999) submitted over WebSocket —
/// never stored. Typing indicators may also arrive over HTTP; see
/// [`publish_http_typing`].
///
/// Rejections are typed with the ingest taxonomy: [`IngestError::Rejected`]
/// is a client-input refusal (stays `invalid` in the rejection counter),
/// while [`IngestError::Internal`] is a backend failure — e.g. a Redis
/// presence-storage outage — which the dispatcher counts as `error`. Every
/// message is a fixed, sanitized string that is forwarded verbatim.
async fn handle_ephemeral_event(
    event: Event,
    conn_id: uuid::Uuid,
    pubkey_bytes: Vec<u8>,
    auth_pubkey: nostr::PublicKey,
    conn: Arc<ConnectionState>,
    state: Arc<AppState>,
) -> Result<(), IngestError> {
    let event_clone = event.clone();
    let event_id = event.id.to_hex();
    let verify_result = tokio::task::spawn_blocking(move || verify_event(&event_clone)).await;

    match verify_result {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return Err(IngestError::Rejected(format!("invalid: {e}"))),
        Err(_) => return Err(IngestError::Internal("error: internal error".to_string())),
    }

    if event_kind_u32(&event) == KIND_AGENT_PRESENCE {
        return set_agent_presence(&state, &conn.tenant, &event, &auth_pubkey).await;
    }

    // Special handling for presence events (kind:20001).
    if event_kind_u32(&event) == KIND_PRESENCE_UPDATE {
        // Accept both bare strings ("online") and legacy JSON ({"status":"online"}).
        let raw = event.content.to_string();
        let status = if raw.starts_with('{') {
            serde_json::from_str::<serde_json::Value>(&raw)
                .ok()
                .and_then(|v| v.get("status")?.as_str().map(String::from))
                .unwrap_or(raw)
        } else if raw.len() > 128 {
            let mut end = 128;
            while !raw.is_char_boundary(end) {
                end -= 1;
            }
            raw[..end].to_string()
        } else {
            raw
        };

        // Presence mutation is the inclusion contract for the live fan-out
        // below: a client that observes the fanned-out event treats a later
        // snapshot as reflecting it (see `synthesize_presence` in
        // `api/bridge.rs`, which reads Redis). If the mutation failed we
        // published nothing — so we must also fan out nothing and reject the
        // ACK, or a snapshot later "confirms" stale storage over a live event
        // the sender believes was delivered.
        if status == "offline" {
            if let Err(e) = state
                .pubsub
                .clear_presence(&conn.tenant, &auth_pubkey)
                .await
            {
                warn!(
                    conn_id = %conn_id,
                    event_id = %event_id,
                    "Presence clear failed, refusing publish and fan-out: {e}"
                );
                // Internal, not Rejected: a storage outage is a server
                // failure, so the dispatcher must count it under the
                // `error` reason, not as client-invalid input.
                return Err(IngestError::Internal(
                    "error: presence storage unavailable".to_string(),
                ));
            }
        } else if let Err(e) = state
            .pubsub
            .set_presence(&conn.tenant, &auth_pubkey, &status)
            .await
        {
            warn!(
                conn_id = %conn_id,
                event_id = %event_id,
                "Presence set failed, refusing publish and fan-out: {e}"
            );
            // Internal for the same reason as the clear arm above.
            return Err(IngestError::Internal(
                "error: presence storage unavailable".to_string(),
            ));
        }

        // Presence is a channel-less ephemeral event. After updating Redis
        // presence state, let it fall through to the shared global ephemeral
        // publish/fan-out path below so other relay nodes receive the live delta.
    }

    if let Some(ch_id) = super::ingest::extract_channel_id(&event) {
        publish_channel_ephemeral(&state, &conn.tenant, event, ch_id, &pubkey_bytes).await?;
    } else {
        // Channel-less ephemeral events (e.g., NIP-AB pairing kind:24134).
        //
        // Sentinel pattern: we use `Uuid::nil()` (all-zeros UUID) as a
        // "global channel" routing key in Redis pub/sub. This lets other relay
        // nodes receive and fan out these events without any real channel_id.
        // The nil UUID is ONLY a Redis routing key — it never reaches the DB.
        // On the receiving end (main.rs subscriber loop), `is_nil()` is checked
        // and converted back to `None` so `fan_out()` uses the global index.
        state.mark_local_event(conn.tenant.community(), &event.id);

        if let Err(e) = state
            .pubsub
            .publish_event(&conn.tenant, EventTopic::Global, &event)
            .await
        {
            state
                .local_event_ids
                .invalidate(&(conn.tenant.community(), event.id.to_bytes()));
            warn!(conn_id = %conn_id, event_id = %event_id, "Ephemeral global publish failed: {e}");
        }

        // Direct fan-out to local WS subscribers through the guarded send path.
        // Pass channel_id=None so fan_out() uses the global subscriber index;
        // filter_fanout_by_access no-ops for channel-less events except the
        // author-only-kind gate.
        let stored_event = StoredEvent::new(event.clone(), None);
        fan_out_event_to_local_subscribers(&state, conn.tenant.community(), &stored_event).await;
    }

    Ok(())
}

/// Most agents one agent presence event (kind:20003) may name.
const MAX_AGENT_PRESENCE: usize = 256;

/// The status and distinct agents an agent presence event names.
fn agent_presence_request(event: &Event) -> Result<(&str, Vec<PublicKey>), IngestError> {
    let status = event.content.as_str();
    if !matches!(status, "online" | "away" | "offline") {
        return Err(IngestError::Rejected(
            "invalid: agent presence must be online, away or offline".into(),
        ));
    }
    let mut agents = Vec::new();
    for tag in event.tags.iter() {
        let values = tag.as_slice();
        if values.first().map(String::as_str) != Some("p") {
            continue;
        }
        let agent = values
            .get(1)
            .and_then(|hex| PublicKey::from_hex(hex).ok())
            .ok_or_else(|| IngestError::Rejected("invalid: agent presence p tag".into()))?;
        if !agents.contains(&agent) {
            agents.push(agent);
        }
    }
    if agents.is_empty() || agents.len() > MAX_AGENT_PRESENCE {
        return Err(IngestError::Rejected(format!(
            "invalid: agent presence must name 1 to {MAX_AGENT_PRESENCE} agents"
        )));
    }
    Ok((status, agents))
}

/// Stores an owner's presence for its agents (kind:20003), the way each
/// agent's own kind:20001 would be stored, so the presence snapshot reads it
/// back unchanged. Agents the signer does not own are skipped rather than
/// failing the rest, as an owner's list can be briefly stale. Not fanned out:
/// live presence is matched by author, and the author here is the owner.
async fn set_agent_presence(
    state: &AppState,
    tenant: &TenantContext,
    event: &Event,
    owner: &PublicKey,
) -> Result<(), IngestError> {
    let (status, agents) = agent_presence_request(event)?;
    let community = tenant.community();
    let owner_bytes = owner.to_bytes().to_vec();
    let key = |agent: &PublicKey| (community, agent.to_bytes().to_vec(), owner_bytes.clone());
    // An owner link never changes once made, so a cached `true` is final. A
    // missing one may just not be made yet (an agent that has not signed in),
    // so only `true` is cached here and the rest are asked again, in one query
    // bounded by the event's own agents.
    let (mut owned, unknown): (Vec<_>, Vec<_>) = agents
        .into_iter()
        .partition(|agent| state.observer_owner_cache.get(&key(agent)) == Some(true));
    if !unknown.is_empty() {
        let candidates: Vec<Vec<u8>> = unknown.iter().map(|a| a.to_bytes().to_vec()).collect();
        let linked = state
            .db
            .owned_agents_among(Scope::Home(community), &owner_bytes, &candidates)
            .await
            .map_err(|e| {
                warn!(event_id = %event.id.to_hex(), "agent presence owner lookup failed: {e}");
                IngestError::Internal("error: agent ownership unavailable".into())
            })?;
        for agent in unknown {
            if linked.iter().any(|pubkey| pubkey[..] == agent.to_bytes()) {
                state.observer_owner_cache.insert(key(&agent), true);
                owned.push(agent);
            }
        }
    }
    let stored = if status == "offline" {
        state.pubsub.clear_presence_many(tenant, &owned).await
    } else {
        state.pubsub.set_presence_many(tenant, &owned, status).await
    };
    stored.map_err(|e| {
        warn!(event_id = %event.id.to_hex(), "agent presence storage failed: {e}");
        IngestError::Internal("error: presence storage unavailable".into())
    })
}

/// Publishes a verified channel-scoped ephemeral event to the channel's live
/// subscribers, on this node and through Redis to the others. The sender must
/// be a channel member, and the channel must not be a group.
async fn publish_channel_ephemeral(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    event: Event,
    ch_id: uuid::Uuid,
    pubkey_bytes: &[u8],
) -> Result<(), IngestError> {
    // The membership gate reads this row anyway, so fetching it here costs
    // no extra query on the per-pulse typing path.
    let channel = super::ingest::load_channel_for_write(tenant, state, ch_id).await?;
    publish_channel_ephemeral_read(state, tenant, event, ch_id, pubkey_bytes, channel).await
}

/// [`publish_channel_ephemeral`] after its channel read: `channel` is the
/// row read before the membership gate, `None` if it was missing then.
pub(super) async fn publish_channel_ephemeral_read(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    event: Event,
    ch_id: uuid::Uuid,
    pubkey_bytes: &[u8],
    channel: Option<buzz_db::channel::ChannelRecord>,
) -> Result<(), IngestError> {
    // Membership refusals are client-input rejections, and the shared
    // gate's message text is surfaced verbatim.
    super::ingest::check_channel_membership(
        tenant.community(),
        state,
        ch_id,
        pubkey_bytes,
        channel.as_ref(),
        super::ingest::ChannelWrite::Post,
    )
    .await?;
    // The gate refuses a channel that is still missing, so a miss that
    // passed it is a channel created since, which may be a group whose
    // creator the gate just passed. Refuse it rather than publish without
    // the group check; typing is resent on the next pulse.
    let Some(channel) = channel else {
        return Err(IngestError::Rejected("invalid: channel not found".into()));
    };
    // A group is open, so anything published to it reaches anyone who names it.
    if super::groups::is_group(&channel.channel_type) {
        return Err(IngestError::Rejected(format!(
            "invalid: {}",
            super::groups::GROUP_TAKES_NO_POSTS
        )));
    }

    // Mark as local before Redis publish to prevent double-delivery when
    // the event comes back through the Redis subscriber loop.
    state.mark_local_event(tenant.community(), &event.id);

    if let Err(e) = state
        .pubsub
        .publish_event(tenant, EventTopic::Channel(ch_id), &event)
        .await
    {
        state
            .local_event_ids
            .invalidate(&(tenant.community(), event.id.to_bytes()));
        warn!(event_id = %event.id.to_hex(), "Ephemeral publish failed: {e}");
    }

    // Direct fan-out to local WS subscribers, through the guarded send path
    // so a stale subscription on a removed/non-member connection cannot
    // receive this private-channel ephemeral event.
    // Pass the channel_id so fan_out() uses the channel-kind index.
    let stored_event = StoredEvent::new(event, Some(ch_id));
    fan_out_event_to_local_subscribers(state, tenant.community(), &stored_event).await;
    Ok(())
}

/// Upper bound on the serialized JSON of an HTTP typing indicator. Real
/// indicators carry empty content and at most three short tags (`h`, root
/// `e`, reply `e`), about 600 bytes with id, pubkey and sig. Measuring the
/// serialized event, not just content and tag values, also counts tag
/// structure, so many empty tags cannot slip a near-body-limit event past the
/// cap and into fan-out to every subscriber.
const MAX_HTTP_TYPING_BYTES: usize = 2048;

/// Publishes a typing indicator (kind:20002) submitted through HTTP
/// `POST /events`, for clients that sign but hold no WebSocket, such as
/// app-hosted agents. Applies the gates the WebSocket path applies to
/// ephemeral events, then the same channel publish. The caller has already
/// authenticated `auth_pubkey` and enforced relay membership.
pub(crate) async fn publish_http_typing(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    event: Event,
    auth_pubkey: PublicKey,
) -> Result<(), IngestError> {
    if event.pubkey != auth_pubkey {
        return Err(IngestError::AuthFailed(
            "invalid: event pubkey does not match authenticated identity".into(),
        ));
    }
    let ch_id = super::ingest::extract_channel_id(&event).ok_or_else(|| {
        IngestError::Rejected("invalid: typing indicator needs a channel UUID h tag".into())
    })?;
    if nostr::JsonUtil::as_json(&event).len() > MAX_HTTP_TYPING_BYTES {
        return Err(IngestError::Rejected(format!(
            "invalid: typing indicator too large (max {MAX_HTTP_TYPING_BYTES} bytes serialized)"
        )));
    }
    let event_clone = event.clone();
    match tokio::task::spawn_blocking(move || verify_event(&event_clone)).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return Err(IngestError::Rejected(format!("invalid: {e}"))),
        Err(_) => return Err(IngestError::Internal("error: internal error".into())),
    }
    // Same restriction gate and serving-fence cache as the WebSocket
    // ephemeral path: this runs per typing pulse.
    super::ingest::enforce_write_restriction(state, tenant, KIND_TYPING_INDICATOR, &auth_pubkey)
        .await?;
    super::ingest::map_serving_fence_state(
        state.is_community_active_cached(tenant.community()).await,
    )?;
    publish_channel_ephemeral(state, tenant, event, ch_id, auth_pubkey.as_bytes()).await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AgentObserverDirection {
    Telemetry,
    Control,
}

#[derive(Debug, Clone, Copy)]
struct AgentObserverRoute {
    agent: PublicKey,
    owner: PublicKey,
    direction: AgentObserverDirection,
}

/// Check + bump the per-agent observer telemetry limit (100/sec window).
///
/// Observer frames are ephemeral, but the rejection is visible to the sender.
/// Scope the counter by community so an agent key active in one tenant does not
/// consume another tenant's logical rate budget.
fn observer_frame_rate_limited(
    state: &AppState,
    community_id: CommunityId,
    agent_key: [u8; 32],
) -> bool {
    let now = std::time::Instant::now();
    let mut entry = state
        .observer_rate_limiter
        .entry((community_id, agent_key))
        .or_insert((0, now));
    let (count, window_start) = entry.value_mut();
    if now.duration_since(*window_start).as_secs() >= 1 {
        *count = 1;
        *window_start = now;
        false
    } else {
        *count += 1;
        *count > 100
    }
}

/// Handle encrypted agent observer frames (kind 24200) sent over WebSocket.
///
/// The publish rules are [`publish_agent_observer_frame`]'s; this maps its
/// outcome onto the OK frame.
async fn handle_agent_observer_event(
    event: Event,
    conn_id: uuid::Uuid,
    event_id_hex: &str,
    conn: Arc<ConnectionState>,
    state: Arc<AppState>,
    write: &mut crate::access::WriteLog,
) {
    // A connection that authenticated via NIP-OA already proved its owner.
    let session_owner = match conn.auth_state_snapshot() {
        crate::connection::AuthState::Authenticated(ctx) => ctx.agent_owner_pubkey,
        _ => None,
    };
    match publish_agent_observer_frame(&state, &conn.tenant, event, session_owner.as_ref()).await {
        Ok(()) => write.ok(&conn, event_id_hex, true, ""),
        Err(e) => {
            let (reason, message) = match e.into_legacy() {
                IngestError::AuthFailed(m) => ("auth", m),
                IngestError::Internal(m) => {
                    warn!(conn_id = %conn_id, event_id = %event_id_hex, "agent observer frame failed: {m}");
                    ("error", "error: internal server error".to_string())
                }
                IngestError::Rejected(m) | IngestError::CanvasConflict(m) => ("invalid", m),
                // Admission refusals that cannot reach the observer handler fail closed.
                IngestError::Ban { .. }
                | IngestError::NipFiDenied(_)
                | IngestError::Migration(_) => ("error", "error: internal error".to_string()),
            };
            reject(reason);
            write.ok(&conn, event_id_hex, false, &message);
        }
    }
}

/// Publish an observer frame (kind 24200) received over HTTP `POST /events`.
///
/// Agents that publish only over HTTP send their telemetry, such as a
/// `control_result`, this way. The NIP-98 caller must be the frame's author;
/// the rest are the WebSocket rules ([`publish_agent_observer_frame`]).
pub(crate) async fn publish_http_agent_observer(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    event: Event,
    auth_pubkey: PublicKey,
) -> Result<(), IngestError> {
    if event.pubkey != auth_pubkey {
        return Err(IngestError::AuthFailed(
            "invalid: event pubkey does not match authenticated identity".into(),
        ));
    }
    super::ingest::enforce_write_restriction(
        state,
        tenant,
        KIND_AGENT_OBSERVER_FRAME,
        &auth_pubkey,
    )
    .await?;
    super::ingest::map_serving_fence_state(
        state.is_community_active_cached(tenant.community()).await,
    )?;
    publish_agent_observer_frame(state, tenant, event, None).await
}

/// Verify, authorize and fan out one encrypted agent observer frame
/// (kind 24200), for every transport.
///
/// Frames are never stored: they go to local subscribers and, through Redis,
/// to other nodes. The frame must be signed, within ±5 minutes of now, and
/// either agent-to-owner telemetry or owner-to-agent control between an agent
/// and its owner (`agent_owner_pubkey`). Telemetry is rate limited per agent;
/// control frames are not. An unknown `frame` value is accepted and dropped.
/// `session_owner`, the publisher's NIP-OA-verified owner when the transport
/// knows it, skips the ownership lookup when it matches. Subscription is gated
/// in the REQ handler by the cleartext `p` tag.
pub(crate) async fn publish_agent_observer_frame(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    event: Event,
    session_owner: Option<&PublicKey>,
) -> Result<(), IngestError> {
    let event_clone = event.clone();
    match tokio::task::spawn_blocking(move || verify_event(&event_clone)).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return Err(IngestError::Rejected(format!("invalid: {e}"))),
        Err(_) => return Err(IngestError::Internal("error: internal error".into())),
    }

    let now = chrono::Utc::now().timestamp();
    let event_ts = event.created_at.as_secs() as i64;
    if (event_ts - now).unsigned_abs() > 300 {
        return Err(IngestError::Rejected(
            "invalid: observer frame timestamp outside ±5 minute freshness window".into(),
        ));
    }

    let Some(route) = agent_observer_route(&event).map_err(IngestError::Rejected)? else {
        // Unknown frame value — silently drop, no error to publisher.
        return Ok(());
    };

    let community = tenant.community();
    let agent_bytes = route.agent.to_bytes().to_vec();
    let owner_bytes = route.owner.to_bytes().to_vec();
    let cache_key = (community, agent_bytes.clone(), owner_bytes.clone());
    let is_owner = if session_owner == Some(&route.owner) {
        true
    } else if let Some(cached) = state.observer_owner_cache.get(&cache_key) {
        cached
    } else {
        let is_owner = state
            .db
            .is_agent_owner(Scope::Home(community), &agent_bytes, &owner_bytes)
            .await
            .map_err(|e| {
                IngestError::Internal(format!("agent observer owner check failed: {e}"))
            })?;
        state.observer_owner_cache.insert(cache_key, is_owner);
        is_owner
    };
    if !is_owner {
        return Err(IngestError::AuthFailed(
            "restricted: observer frame is not authorized for this agent owner".into(),
        ));
    }

    // Rate limit telemetry frames only (100/sec per agent).
    // Control frames (owner → agent) bypass the limiter — they are rare and must not
    // be starved by bursty telemetry from the agent.
    if matches!(route.direction, AgentObserverDirection::Telemetry) {
        let agent_key: [u8; 32] = route.agent.to_bytes();
        if observer_frame_rate_limited(state, community, agent_key) {
            return Err(IngestError::Rejected(
                "rate-limited: observer frame rate exceeded (100/sec per agent)".into(),
            ));
        }
    }

    state.mark_local_event(community, &event.id);
    if let Err(e) = state
        .pubsub
        .publish_event(tenant, EventTopic::Global, &event)
        .await
    {
        state
            .local_event_ids
            .invalidate(&(community, event.id.to_bytes()));
        warn!(event_id = %event.id.to_hex(), "Agent observer publish failed: {e}");
    }

    debug!(
        event_id = %event.id.to_hex(),
        agent = %route.agent.to_hex(),
        owner = %route.owner.to_hex(),
        direction = ?route.direction,
        "Agent observer fan-out"
    );
    let stored_event = StoredEvent::new(event, None);
    fan_out_event_to_local_subscribers(state, community, &stored_event).await;
    Ok(())
}

fn agent_observer_route(event: &Event) -> Result<Option<AgentObserverRoute>, String> {
    if !content_looks_like_nip44(&event.content) {
        return Err("invalid: observer content must be NIP-44 encrypted".into());
    }

    let recipient = parse_single_pubkey_tag(event, "p")?;
    let agent = parse_single_pubkey_tag(event, OBSERVER_AGENT_TAG)?;
    let frame = single_tag_content(event, OBSERVER_FRAME_TAG)?;

    let (owner, direction, expected_frame) = if event.pubkey == agent && recipient != agent {
        (
            recipient,
            AgentObserverDirection::Telemetry,
            OBSERVER_FRAME_TELEMETRY,
        )
    } else if recipient == agent && event.pubkey != agent {
        (
            event.pubkey,
            AgentObserverDirection::Control,
            OBSERVER_FRAME_CONTROL,
        )
    } else {
        return Err(
            "invalid: observer frame must be agent-to-owner telemetry or owner-to-agent control"
                .into(),
        );
    };

    if frame != expected_frame {
        // Unknown frame value — silently drop without notifying the publisher.
        return Ok(None);
    }

    Ok(Some(AgentObserverRoute {
        agent,
        owner,
        direction,
    }))
}

fn parse_single_pubkey_tag(event: &Event, tag_name: &str) -> Result<PublicKey, String> {
    let value = single_tag_content(event, tag_name)?;
    PublicKey::from_hex(value)
        .map_err(|_| format!("invalid: observer {tag_name} tag must be a hex pubkey"))
}

fn single_tag_content<'a>(event: &'a Event, tag_name: &str) -> Result<&'a str, String> {
    let mut values = event
        .tags
        .iter()
        .filter(|tag| tag.kind().to_string() == tag_name)
        .filter_map(|tag| tag.content());
    let Some(value) = values.next() else {
        return Err(format!("invalid: observer frame missing {tag_name} tag"));
    };
    if values.next().is_some() {
        return Err(format!(
            "invalid: observer frame has multiple {tag_name} tags"
        ));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::AtomicU8;
    use std::sync::Arc;

    use buzz_core::kind::{
        KIND_AGENT_OBSERVER_FRAME, KIND_CANVAS, KIND_FORUM_COMMENT, KIND_FORUM_POST,
        KIND_FORUM_VOTE, KIND_PRESENCE_UPDATE, KIND_STREAM_MESSAGE, KIND_STREAM_MESSAGE_DIFF,
    };
    use buzz_core::observer::{
        encrypt_observer_payload, OBSERVER_AGENT_TAG, OBSERVER_FRAME_CONTROL, OBSERVER_FRAME_TAG,
        OBSERVER_FRAME_TELEMETRY,
    };
    use nostr::{EventBuilder, Keys, Kind, Tag};
    use tokio::sync::{mpsc, Mutex};
    use tokio_util::sync::CancellationToken;
    use uuid::Uuid;

    #[test]
    fn fanout_event_frame_matches_legacy_format_byte_for_byte() {
        let sub_id = "sub-id";
        let event_json = r#"{"id":"abc","tags":[["p","target"]],"content":"hello"}"#;
        let expected = format!(r#"["EVENT","{}",{}]"#, sub_id, event_json);

        assert_eq!(super::event_frame_for_sub(sub_id, event_json), expected);
        assert_eq!(
            super::event_frame_bytes_for_sub(sub_id, event_json)
                .as_ref()
                .as_ref(),
            expected.as_bytes()
        );
    }

    #[test]
    fn fanout_event_frame_escapes_sub_id() {
        for sub_id in [r#"quote"d"#, r"back\slash", r#"a","b"#] {
            let frame = super::event_frame_for_sub(sub_id, r#"{"id":"abc"}"#);
            let parsed: serde_json::Value = serde_json::from_str(&frame).expect(&frame);
            assert_eq!(parsed, serde_json::json!(["EVENT", sub_id, {"id": "abc"}]));
        }
    }

    #[test]
    fn fanout_frame_cache_reuses_frames_within_one_cycle_only() {
        let event_json = r#"{"id":"abc"}"#;
        let frames = super::fanout_frame_cache(["same", "other", "same"], event_json);

        assert_eq!(frames.len(), 2, "duplicate sub ids share one cached frame");
        assert_eq!(
            frames.get("same").expect("same frame").as_ref().as_ref(),
            format!(r#"["EVENT","same",{}]"#, event_json).as_bytes()
        );

        let next_cycle = super::fanout_frame_cache(["same"], event_json);
        assert!(
            !Arc::ptr_eq(
                frames.get("same").expect("same frame"),
                next_cycle.get("same").expect("same frame in next cycle")
            ),
            "fan-out frame sharing must not escape a single cycle"
        );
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
                super::super::ingest::requires_h_channel_scope(kind),
                "kind {kind} should require h"
            );
        }
    }

    #[test]
    fn non_channel_kinds_do_not_require_h_tags() {
        assert!(
            !super::super::ingest::requires_h_channel_scope(nostr::Kind::Reaction.as_u16().into()),
            "reactions derive channel from the target event"
        );
        assert!(
            !super::super::ingest::requires_h_channel_scope(KIND_PRESENCE_UPDATE),
            "presence updates are global/ephemeral"
        );
    }

    #[test]
    fn agent_presence_request_names_distinct_agents_with_a_known_status() {
        let owner = Keys::generate();
        let agent = Keys::generate().public_key().to_hex();
        let event = |status: &str, tags: Vec<Vec<String>>| {
            EventBuilder::new(Kind::Custom(super::KIND_AGENT_PRESENCE as u16), status)
                .tags(tags.into_iter().map(|tag| Tag::parse(tag).unwrap()))
                .sign_with_keys(&owner)
                .unwrap()
        };
        let p = |hex: &str| vec!["p".to_string(), hex.to_string()];

        let ok = event(
            "away",
            vec![p(&agent), p(&agent), vec!["h".into(), "x".into()]],
        );
        let (status, agents) = super::agent_presence_request(&ok).unwrap();
        assert_eq!(status, "away");
        assert_eq!(agents.len(), 1, "duplicates collapse, other tags ignored");

        for bad in [
            event("busy", vec![p(&agent)]),
            event("online", vec![]),
            event("online", vec![p("not-a-pubkey")]),
            event(
                "online",
                (0..=super::MAX_AGENT_PRESENCE)
                    .map(|_| p(&Keys::generate().public_key().to_hex()))
                    .collect(),
            ),
        ] {
            assert!(
                matches!(
                    super::agent_presence_request(&bad),
                    Err(super::IngestError::Rejected(_))
                ),
                "{:?} must be rejected",
                bad.content
            );
        }
    }

    #[test]
    fn agent_observer_route_accepts_agent_to_owner_telemetry() {
        let agent = Keys::generate();
        let owner = Keys::generate();
        let encrypted = encrypt_observer_payload(
            &agent,
            &owner.public_key(),
            &serde_json::json!({"type": "acp_read"}),
        )
        .expect("encrypt observer payload");
        let event = EventBuilder::new(Kind::Custom(KIND_AGENT_OBSERVER_FRAME as u16), encrypted)
            .tags([
                Tag::parse(["p", &owner.public_key().to_hex()]).expect("p tag"),
                Tag::parse([OBSERVER_AGENT_TAG, &agent.public_key().to_hex()]).expect("agent tag"),
                Tag::parse([OBSERVER_FRAME_TAG, OBSERVER_FRAME_TELEMETRY]).expect("frame tag"),
            ])
            .sign_with_keys(&agent)
            .expect("sign event");

        let route = super::agent_observer_route(&event)
            .expect("observer route")
            .expect("route should be Some");
        assert_eq!(route.agent, agent.public_key());
        assert_eq!(route.owner, owner.public_key());
        assert_eq!(route.direction, super::AgentObserverDirection::Telemetry);
    }

    #[test]
    fn agent_observer_route_accepts_owner_to_agent_control() {
        let agent = Keys::generate();
        let owner = Keys::generate();
        let encrypted = encrypt_observer_payload(
            &owner,
            &agent.public_key(),
            &serde_json::json!({"type": "cancel_turn"}),
        )
        .expect("encrypt observer payload");
        let event = EventBuilder::new(Kind::Custom(KIND_AGENT_OBSERVER_FRAME as u16), encrypted)
            .tags([
                Tag::parse(["p", &agent.public_key().to_hex()]).expect("p tag"),
                Tag::parse([OBSERVER_AGENT_TAG, &agent.public_key().to_hex()]).expect("agent tag"),
                Tag::parse([OBSERVER_FRAME_TAG, OBSERVER_FRAME_CONTROL]).expect("frame tag"),
            ])
            .sign_with_keys(&owner)
            .expect("sign event");

        let route = super::agent_observer_route(&event)
            .expect("observer route")
            .expect("route should be Some");
        assert_eq!(route.agent, agent.public_key());
        assert_eq!(route.owner, owner.public_key());
        assert_eq!(route.direction, super::AgentObserverDirection::Control);
    }

    #[test]
    fn agent_observer_route_rejects_plaintext_content() {
        let agent = Keys::generate();
        let owner = Keys::generate();
        let event = EventBuilder::new(
            Kind::Custom(KIND_AGENT_OBSERVER_FRAME as u16),
            "not encrypted",
        )
        .tags([
            Tag::parse(["p", &owner.public_key().to_hex()]).expect("p tag"),
            Tag::parse([OBSERVER_AGENT_TAG, &agent.public_key().to_hex()]).expect("agent tag"),
            Tag::parse([OBSERVER_FRAME_TAG, OBSERVER_FRAME_TELEMETRY]).expect("frame tag"),
        ])
        .sign_with_keys(&agent)
        .expect("sign event");

        let err = super::agent_observer_route(&event).expect_err("route should reject plaintext");
        assert!(err.contains("NIP-44"));
    }

    #[tokio::test]
    async fn observer_frame_rate_limiter_is_scoped_by_community() {
        let state = fanout_access::test_state().await;
        let agent_key = Keys::generate().public_key().to_bytes();
        let community_a = buzz_core::tenant::CommunityId::from_uuid(uuid::Uuid::from_u128(0xAAAA));
        let community_b = buzz_core::tenant::CommunityId::from_uuid(uuid::Uuid::from_u128(0xBBBB));

        for _ in 0..100 {
            assert!(!super::observer_frame_rate_limited(
                &state,
                community_a,
                agent_key
            ));
        }
        assert!(super::observer_frame_rate_limited(
            &state,
            community_a,
            agent_key
        ));
        assert!(
            !super::observer_frame_rate_limited(&state, community_b, agent_key),
            "A's exhausted budget must not rate-limit the same agent key in B"
        );
    }

    #[tokio::test]
    async fn observer_owner_cache_is_scoped_to_community() {
        let state = fanout_access::test_state().await;
        let agent = Keys::generate();
        let owner = Keys::generate();
        let agent_bytes = agent.public_key().to_bytes().to_vec();
        let owner_bytes = owner.public_key().to_bytes().to_vec();
        let community_a = buzz_core::CommunityId::from_uuid(Uuid::new_v4());
        let community_b = buzz_core::CommunityId::from_uuid(Uuid::new_v4());

        state.observer_owner_cache.insert(
            (community_a, agent_bytes.clone(), owner_bytes.clone()),
            true,
        );
        assert_eq!(
            state.observer_owner_cache.get(&(
                community_b,
                agent_bytes.clone(),
                owner_bytes.clone()
            )),
            None,
            "A cached allow must not populate B's observer authorization key"
        );
        state.observer_owner_cache.insert(
            (community_b, agent_bytes.clone(), owner_bytes.clone()),
            false,
        );

        let encrypted = encrypt_observer_payload(
            &agent,
            &owner.public_key(),
            &serde_json::json!({"type": "acp_read"}),
        )
        .expect("encrypt observer payload");
        let event = EventBuilder::new(Kind::Custom(KIND_AGENT_OBSERVER_FRAME as u16), encrypted)
            .tags([
                Tag::parse(["p", &owner.public_key().to_hex()]).expect("p tag"),
                Tag::parse([OBSERVER_AGENT_TAG, &agent.public_key().to_hex()]).expect("agent tag"),
                Tag::parse([OBSERVER_FRAME_TAG, OBSERVER_FRAME_TELEMETRY]).expect("frame tag"),
            ])
            .sign_with_keys(&agent)
            .expect("sign event");

        let (send_tx, mut send_rx) = mpsc::channel(1);
        let (ctrl_tx, _ctrl_rx) = mpsc::channel(1);
        let (terminal_ctrl_tx, _terminal_ctrl_rx) = mpsc::channel(1);
        let conn = Arc::new(crate::connection::ConnectionState {
            refusal_budget: Default::default(),
            conn_id: Uuid::new_v4(),
            tenant: buzz_core::TenantContext::resolved(community_b, "b.example"),
            remote_addr: "127.0.0.1:1234".parse().expect("socket addr"),
            auth_state: std::sync::Mutex::new(crate::connection::AuthState::Authenticated(
                buzz_auth::AuthContext {
                    pubkey: agent.public_key(),
                    scopes: vec![],
                    channel_ids: None,
                    auth_method: buzz_auth::AuthMethod::Nip42,
                    agent_owner_pubkey: None,
                },
            )),
            subscriptions: Arc::new(Mutex::new(HashMap::new())),
            send_tx,
            ctrl_tx,
            terminal_ctrl_tx,
            cancel: CancellationToken::new(),
            backpressure_count: Arc::new(AtomicU8::new(0)),
            grace_limit: 3,
            nip_fi_assertion: None,
            session_deadline: None,
            nip_fi_gate: crate::nip_fi_gate::SessionAdmissionGate::off_mode(
                CancellationToken::new(),
            ),
            community_control: crate::state::CommunityConnectionControl::new(
                CancellationToken::new(),
            ),
        });

        let mut write = crate::access::WriteLog::new(&conn, &event);
        super::handle_agent_observer_event(
            event.clone(),
            conn.conn_id,
            &event.id.to_hex(),
            conn,
            state,
            &mut write,
        )
        .await;

        let axum::extract::ws::Message::Text(text) =
            send_rx.try_recv().expect("observer rejection sent")
        else {
            panic!("expected text relay message");
        };
        let frame: serde_json::Value = serde_json::from_str(&text).expect("relay frame JSON");
        assert_eq!(frame[0], "OK");
        assert_eq!(frame[2], false);
        assert_eq!(
            frame[3],
            "restricted: observer frame is not authorized for this agent owner"
        );
    }

    // PostgreSQL/Redis tests are discovered by the isolated postgres-ci lane.
    mod presence_storage_postgres_tests {
        use super::*;
        use buzz_core::{CommunityId, TenantContext};
        use nostr::Filter;

        async fn exercise(storage_available: bool, statuses: &[&str]) {
            let redis_url = std::env::var("REDIS_URL").expect("test Redis URL required");
            // Pick an unused local endpoint for a real connection failure.
            let dead_socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let dead_port = dead_socket.local_addr().unwrap().port();
            drop(dead_socket);
            let dead_url = format!("redis://127.0.0.1:{dead_port}");
            let state = fanout_access::test_state_with_redis_url(if storage_available {
                &redis_url
            } else {
                &dead_url
            })
            .await;
            let pool = sqlx::PgPool::connect(&state.config.database_url)
                .await
                .unwrap();
            let community_uuid = Uuid::new_v4();
            let host = format!("presence-storage-{}.example", community_uuid.simple());
            sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
                .bind(community_uuid)
                .bind(&host)
                .execute(&pool)
                .await
                .expect("seed active community");
            let tenant = TenantContext::resolved(CommunityId::from_uuid(community_uuid), host);
            let keys = Keys::generate();
            let (send_tx, mut send_rx) = mpsc::channel(10);
            let (ctrl_tx, _ctrl_rx) = mpsc::channel(10);
            let conn = Arc::new(crate::connection::ConnectionState {
                refusal_budget: Default::default(),
                conn_id: Uuid::new_v4(),
                tenant: tenant.clone(),
                remote_addr: "127.0.0.1:1234".parse().unwrap(),
                auth_state: std::sync::Mutex::new(crate::connection::AuthState::Authenticated(
                    buzz_auth::AuthContext {
                        pubkey: keys.public_key(),
                        scopes: vec![],
                        channel_ids: None,
                        auth_method: buzz_auth::AuthMethod::Nip42,
                        agent_owner_pubkey: None,
                    },
                )),
                subscriptions: Arc::new(Mutex::new(HashMap::new())),
                send_tx,
                ctrl_tx,
                terminal_ctrl_tx: {
                    let (tx, _) = mpsc::channel(1);
                    tx
                },
                cancel: CancellationToken::new(),
                backpressure_count: Arc::new(AtomicU8::new(0)),
                grace_limit: 3,
                nip_fi_assertion: None,
                session_deadline: None,
                nip_fi_gate: crate::nip_fi_gate::SessionAdmissionGate::off_mode(
                    CancellationToken::new(),
                ),
                community_control: crate::state::CommunityConnectionControl::new(
                    CancellationToken::new(),
                ),
            });
            let watcher = Uuid::new_v4();
            let (tx, mut rx) = mpsc::channel(10);
            let (ctrl, _ctrl_rx) = mpsc::channel(10);
            state.conn_manager.register(
                watcher,
                tx,
                ctrl,
                tokio::sync::mpsc::channel(1).0,
                None,
                CancellationToken::new(),
                tenant.community(),
                Arc::new(AtomicU8::new(0)),
                Arc::new(Mutex::new(HashMap::new())),
                3,
                crate::state::CommunityConnectionControl::new(
                    tokio_util::sync::CancellationToken::new(),
                ),
            );
            state.sub_registry.register_scoped(
                tenant.community(),
                watcher,
                "presence".into(),
                vec![Filter::new().kind(Kind::Custom(KIND_PRESENCE_UPDATE as u16))],
                None,
            );
            // Online followed by offline also proves DEL removes an existing value.
            for &status in statuses {
                let event = EventBuilder::new(Kind::Custom(KIND_PRESENCE_UPDATE as u16), status)
                    .sign_with_keys(&keys)
                    .unwrap();
                super::super::handle_event(event.clone(), conn.clone(), state.clone()).await;
                let axum::extract::ws::Message::Text(text) = send_rx.try_recv().expect("ACK")
                else {
                    panic!("expected text ACK");
                };
                let ack: serde_json::Value = serde_json::from_str(&text).unwrap();
                assert_eq!(ack[0], "OK");
                assert_eq!(ack[1], event.id.to_hex());
                assert_eq!(ack[2], storage_available);
                if storage_available {
                    assert_eq!(ack[3], "");
                    let stored = state
                        .pubsub
                        .get_presence(&tenant, &keys.public_key())
                        .await
                        .unwrap();
                    assert_eq!(stored.as_deref(), (status != "offline").then_some(status));
                    let axum::extract::ws::Message::Text(text) =
                        rx.try_recv().expect("live fanout")
                    else {
                        panic!("expected text event");
                    };
                    let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
                    assert_eq!(frame[0], "EVENT");
                    assert_eq!(frame[2]["id"], event.id.to_hex());
                } else {
                    assert_eq!(ack[3], "error: presence storage unavailable");
                    assert!(state
                        .local_event_ids
                        .get(&(tenant.community(), event.id.to_bytes()))
                        .is_none());
                }
                assert!(rx.try_recv().is_err(), "no extra or rejected-event fanout");
                assert!(send_rx.try_recv().is_err(), "exactly one ACK");
            }
            sqlx::query("DELETE FROM communities WHERE id = $1")
                .bind(community_uuid)
                .execute(&pool)
                .await
                .unwrap();
        }

        #[tokio::test]
        #[ignore = "requires PostgreSQL and Redis"]
        async fn rejects_online_when_presence_storage_fails() {
            exercise(false, &["online"]).await;
        }

        #[tokio::test]
        #[ignore = "requires PostgreSQL and Redis"]
        async fn rejects_offline_when_presence_storage_fails() {
            exercise(false, &["offline"]).await;
        }

        #[tokio::test]
        #[ignore = "requires PostgreSQL and Redis"]
        async fn accepts_stores_and_fans_out_online_and_offline() {
            exercise(true, &["online", "offline"]).await;
        }

        /// An owner's batch (kind:20003) stores presence for the agents it
        /// owns, skips any it does not, and never touches its own presence.
        #[tokio::test]
        #[ignore = "requires PostgreSQL and Redis"]
        async fn agent_presence_stores_only_owned_agents() {
            let redis_url = std::env::var("REDIS_URL").expect("test Redis URL required");
            let state = fanout_access::test_state_with_redis_url(&redis_url).await;
            let pool = sqlx::PgPool::connect(&state.config.database_url)
                .await
                .unwrap();
            let community_uuid = Uuid::new_v4();
            let host = format!("agent-presence-{}.example", community_uuid.simple());
            sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
                .bind(community_uuid)
                .bind(&host)
                .execute(&pool)
                .await
                .unwrap();
            let tenant = TenantContext::resolved(CommunityId::from_uuid(community_uuid), host);
            let owner = Keys::generate();
            let other = Keys::generate();
            let (mine, theirs) = (Keys::generate(), Keys::generate());
            for (user, user_owner) in [
                (&owner, None),
                (&other, None),
                (&mine, Some(&owner)),
                (&theirs, Some(&other)),
            ] {
                sqlx::query(
                    "INSERT INTO users (community_id, pubkey, agent_owner_pubkey) VALUES ($1, $2, $3)",
                )
                .bind(community_uuid)
                .bind(user.public_key().to_bytes().to_vec())
                .bind(user_owner.map(|key| key.public_key().to_bytes().to_vec()))
                .execute(&pool)
                .await
                .unwrap();
            }
            let (send_tx, _send_rx) = mpsc::channel(10);
            let conn = Arc::new(crate::connection::ConnectionState {
                refusal_budget: Default::default(),
                conn_id: Uuid::new_v4(),
                tenant: tenant.clone(),
                remote_addr: "127.0.0.1:1234".parse().unwrap(),
                auth_state: std::sync::Mutex::new(crate::connection::AuthState::Authenticated(
                    buzz_auth::AuthContext {
                        pubkey: owner.public_key(),
                        scopes: vec![],
                        channel_ids: None,
                        auth_method: buzz_auth::AuthMethod::Nip42,
                        agent_owner_pubkey: None,
                    },
                )),
                subscriptions: Arc::new(Mutex::new(HashMap::new())),
                send_tx,
                ctrl_tx: mpsc::channel(1).0,
                terminal_ctrl_tx: mpsc::channel(1).0,
                cancel: CancellationToken::new(),
                backpressure_count: Arc::new(AtomicU8::new(0)),
                grace_limit: 3,
                nip_fi_assertion: None,
                session_deadline: None,
                nip_fi_gate: crate::nip_fi_gate::SessionAdmissionGate::off_mode(
                    CancellationToken::new(),
                ),
                community_control: crate::state::CommunityConnectionControl::new(
                    CancellationToken::new(),
                ),
            });
            let send = |status: &str| {
                let event = EventBuilder::new(
                    Kind::Custom(super::super::KIND_AGENT_PRESENCE as u16),
                    status,
                )
                .tags([
                    Tag::parse(["p", &mine.public_key().to_hex()]).unwrap(),
                    Tag::parse(["p", &theirs.public_key().to_hex()]).unwrap(),
                ])
                .sign_with_keys(&owner)
                .unwrap();
                super::super::handle_ephemeral_event(
                    event,
                    conn.conn_id,
                    owner.public_key().to_bytes().to_vec(),
                    owner.public_key(),
                    Arc::clone(&conn),
                    Arc::clone(&state),
                )
            };
            let everyone = [mine.public_key(), theirs.public_key(), owner.public_key()];
            // A `false` cached before the link existed must not hide it now.
            for agent in [&mine, &theirs] {
                state.observer_owner_cache.insert(
                    (
                        tenant.community(),
                        agent.public_key().to_bytes().to_vec(),
                        owner.public_key().to_bytes().to_vec(),
                    ),
                    false,
                );
            }

            send("online").await.expect("owner batch accepted");
            let stored = state
                .pubsub
                .get_presence_bulk(&tenant, &everyone)
                .await
                .unwrap();
            assert_eq!(
                stored.get(&mine.public_key().to_hex()).map(String::as_str),
                Some("online")
            );
            assert_eq!(stored.len(), 1, "only the owned agent: {stored:?}");

            send("offline").await.expect("owner clear accepted");
            let stored = state
                .pubsub
                .get_presence_bulk(&tenant, &everyone)
                .await
                .unwrap();
            assert!(stored.is_empty(), "offline clears it: {stored:?}");
        }

        /// Production-seam regression for the rejection classification: a
        /// Redis presence-storage outage must count as a server `error`,
        /// never as client `invalid`, while a genuinely invalid event
        /// through the same seam stays `invalid`. Both rejections still ACK
        /// `false` with no fan-out and no local-event marker (the shared
        /// storage guard is unchanged); only the counter routing is under
        /// test here.
        ///
        /// The recorder guard form (not `metrics::with_local_recorder`,
        /// whose closure cannot host an await) keeps the thread-local
        /// recorder installed across the `.await` points of this
        /// single-threaded test runtime — the same convention as the
        /// buzz-db route-decision counter tests. The isolated postgres-ci
        /// lane runs each test in its own nextest process, so no parallel
        /// test can race this counter snapshot.
        #[tokio::test]
        #[ignore = "requires PostgreSQL"]
        async fn counts_presence_storage_failure_as_error_not_invalid() {
            // Pick an unused local endpoint for a real connection failure.
            let dead_socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let dead_port = dead_socket.local_addr().unwrap().port();
            drop(dead_socket);
            let dead_url = format!("redis://127.0.0.1:{dead_port}");
            let state = fanout_access::test_state_with_redis_url(&dead_url).await;
            let pool = sqlx::PgPool::connect(&state.config.database_url)
                .await
                .unwrap();
            let community_uuid = Uuid::new_v4();
            let host = format!("presence-metrics-{}.example", community_uuid.simple());
            sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
                .bind(community_uuid)
                .bind(&host)
                .execute(&pool)
                .await
                .expect("seed active community");
            let tenant = TenantContext::resolved(CommunityId::from_uuid(community_uuid), host);
            let keys = Keys::generate();
            let (send_tx, mut send_rx) = mpsc::channel(10);
            let (ctrl_tx, _ctrl_rx) = mpsc::channel(10);
            let conn = Arc::new(crate::connection::ConnectionState {
                refusal_budget: Default::default(),
                conn_id: Uuid::new_v4(),
                tenant: tenant.clone(),
                remote_addr: "127.0.0.1:1234".parse().unwrap(),
                auth_state: std::sync::Mutex::new(crate::connection::AuthState::Authenticated(
                    buzz_auth::AuthContext {
                        pubkey: keys.public_key(),
                        scopes: vec![],
                        channel_ids: None,
                        auth_method: buzz_auth::AuthMethod::Nip42,
                        agent_owner_pubkey: None,
                    },
                )),
                subscriptions: Arc::new(Mutex::new(HashMap::new())),
                send_tx,
                ctrl_tx,
                terminal_ctrl_tx: {
                    let (tx, _) = mpsc::channel(1);
                    tx
                },
                cancel: CancellationToken::new(),
                backpressure_count: Arc::new(AtomicU8::new(0)),
                grace_limit: 3,
                nip_fi_assertion: None,
                session_deadline: None,
                nip_fi_gate: crate::nip_fi_gate::SessionAdmissionGate::off_mode(
                    CancellationToken::new(),
                ),
                community_control: crate::state::CommunityConnectionControl::new(
                    CancellationToken::new(),
                ),
            });
            // Same watcher registration as the ACK/fan-out cases, proving
            // the storage failure still reaches no subscriber while its
            // rejection is counted under `error`.
            let watcher = Uuid::new_v4();
            let (tx, mut rx) = mpsc::channel(10);
            let (ctrl, _ctrl_rx) = mpsc::channel(10);
            state.conn_manager.register(
                watcher,
                tx,
                ctrl,
                tokio::sync::mpsc::channel(1).0,
                None,
                CancellationToken::new(),
                tenant.community(),
                Arc::new(AtomicU8::new(0)),
                Arc::new(Mutex::new(HashMap::new())),
                3,
                crate::state::CommunityConnectionControl::new(
                    tokio_util::sync::CancellationToken::new(),
                ),
            );
            state.sub_registry.register_scoped(
                tenant.community(),
                watcher,
                "presence".into(),
                vec![Filter::new().kind(Kind::Custom(KIND_PRESENCE_UPDATE as u16))],
                None,
            );

            let valid = EventBuilder::new(Kind::Custom(KIND_PRESENCE_UPDATE as u16), "online")
                .sign_with_keys(&keys)
                .unwrap();
            // Invalid control through the same production seam: identical
            // event, signature no longer verifies. The id is unchanged (it
            // does not cover the signature), so ACKs are told apart by
            // order and message text below.
            use nostr::JsonUtil as _;
            let mut json: serde_json::Value =
                serde_json::from_str(&valid.as_json()).expect("parse event json");
            json["sig"] = serde_json::Value::String("0".repeat(128));
            let tampered = nostr::Event::from_json(json.to_string()).expect("parse tampered");

            let recorder = metrics_util::debugging::DebuggingRecorder::new();
            let snapshotter = recorder.snapshotter();
            let acks: Vec<serde_json::Value> = {
                let _guard = metrics::set_default_local_recorder(&recorder);
                super::super::handle_event(valid.clone(), conn.clone(), state.clone()).await;
                super::super::handle_event(tampered, conn.clone(), state.clone()).await;
                (0..2)
                    .map(|_| {
                        let axum::extract::ws::Message::Text(text) =
                            send_rx.try_recv().expect("ACK")
                        else {
                            panic!("expected text ACK");
                        };
                        serde_json::from_str(&text).unwrap()
                    })
                    .collect()
            };

            // Storage failure: rejected ACK, no fan-out frame, no marker.
            assert_eq!(acks[0][0], "OK");
            assert_eq!(acks[0][1], valid.id.to_hex());
            assert_eq!(acks[0][2], false);
            assert_eq!(acks[0][3], "error: presence storage unavailable");
            // Invalid control through the same dispatcher arm.
            assert_eq!(acks[1][0], "OK");
            assert_eq!(acks[1][1], valid.id.to_hex());
            assert_eq!(acks[1][2], false);
            assert!(
                acks[1][3].as_str().unwrap().starts_with("invalid:"),
                "tampered control must stay an invalid rejection, got: {}",
                acks[1][3]
            );
            assert!(rx.try_recv().is_err(), "no fan-out for either rejection");
            assert!(send_rx.try_recv().is_err(), "exactly two ACKs");
            assert!(state
                .local_event_ids
                .get(&(tenant.community(), valid.id.to_bytes()))
                .is_none());

            let mut rejections: Vec<(String, String, u64)> = snapshotter
                .snapshot()
                .into_vec()
                .into_iter()
                .filter(|(key, ..)| key.key().name() == "buzz_events_rejected_total")
                .map(|(key, _, _, value)| {
                    let metrics_util::debugging::DebugValue::Counter(count) = value else {
                        panic!("buzz_events_rejected_total must be a counter");
                    };
                    let labels: Vec<_> = key.key().labels().collect();
                    let label = |name: &str| {
                        labels
                            .iter()
                            .find(|l| l.key() == name)
                            .map(|l| l.value().to_owned())
                            .unwrap_or_default()
                    };
                    (label("transport"), label("reason"), count)
                })
                .collect();
            rejections.sort();
            assert_eq!(
                rejections,
                vec![
                    ("ws".to_owned(), "error".to_owned(), 1),
                    ("ws".to_owned(), "invalid".to_owned(), 1),
                ],
                "storage outage must count as reason=\"error\" and the tampered \
                 control as reason=\"invalid\"; got {rejections:?}"
            );

            sqlx::query("DELETE FROM communities WHERE id = $1")
                .bind(community_uuid)
                .execute(&pool)
                .await
                .unwrap();
        }
    }

    mod pubsub_fanout {
        use std::collections::HashMap;
        use std::sync::atomic::AtomicU8;
        use std::sync::Arc;

        use axum::extract::ws::Message;
        use buzz_core::kind::{KIND_MEMBER_ADDED_NOTIFICATION, KIND_PRESENCE_UPDATE};
        use buzz_pubsub::{ChannelEvent, EventTopic};
        use nostr::{EventBuilder, Filter, Keys, Kind};
        use tokio::sync::{mpsc, Mutex};
        use tokio_util::sync::CancellationToken;
        use uuid::Uuid;

        use crate::handlers::event::fan_out_pubsub_event;
        use crate::state::AppState;

        async fn test_state() -> Arc<AppState> {
            super::fanout_access::test_state().await
        }

        fn register_global_sub(
            state: &AppState,
            sub_id: &str,
            filter: Filter,
            pubkey: Option<Vec<u8>>,
        ) -> (Uuid, mpsc::Receiver<Message>) {
            let conn_id = Uuid::new_v4();
            let (tx, rx) = mpsc::channel(10);
            let (ctrl_tx, _ctrl_rx) = mpsc::channel(10);
            state.conn_manager.register(
                conn_id,
                tx,
                ctrl_tx,
                tokio::sync::mpsc::channel(1).0,
                None,
                CancellationToken::new(),
                buzz_core::tenant::CommunityId::from_uuid(Uuid::nil()),
                Arc::new(AtomicU8::new(0)),
                Arc::new(Mutex::new(HashMap::new())),
                3,
                crate::state::CommunityConnectionControl::new(
                    tokio_util::sync::CancellationToken::new(),
                ),
            );
            if let Some(pubkey) = pubkey {
                state.conn_manager.set_authenticated_pubkey(conn_id, pubkey);
            }
            state
                .sub_registry
                .register(conn_id, sub_id.to_string(), vec![filter], None);
            (conn_id, rx)
        }

        fn register_presence_sub(
            state: &AppState,
            sub_id: &str,
        ) -> (Uuid, mpsc::Receiver<Message>) {
            register_global_sub(
                state,
                sub_id,
                Filter::new().kind(Kind::Custom(KIND_PRESENCE_UPDATE as u16)),
                None,
            )
        }

        fn register_membership_sub(
            state: &AppState,
            sub_id: &str,
            target: &Keys,
        ) -> (Uuid, mpsc::Receiver<Message>) {
            register_global_sub(
                state,
                sub_id,
                Filter::new()
                    .kind(Kind::Custom(KIND_MEMBER_ADDED_NOTIFICATION as u16))
                    .pubkey(target.public_key()),
                Some(target.public_key().to_bytes().to_vec()),
            )
        }

        fn presence_event(status: &str) -> nostr::Event {
            EventBuilder::new(Kind::Custom(KIND_PRESENCE_UPDATE as u16), status)
                .sign_with_keys(&Keys::generate())
                .expect("sign presence")
        }

        fn membership_event(target: &Keys, channel_id: Uuid) -> nostr::Event {
            EventBuilder::new(Kind::Custom(KIND_MEMBER_ADDED_NOTIFICATION as u16), "{}")
                .tags([
                    nostr::Tag::parse(["p", &target.public_key().to_hex()]).expect("p tag"),
                    nostr::Tag::parse(["h", &channel_id.to_string()]).expect("h tag"),
                ])
                .sign_with_keys(&Keys::generate())
                .expect("sign membership notification")
        }

        fn event_from_ws_message(msg: Message) -> nostr::Event {
            let Message::Text(text) = msg else {
                panic!("expected text ws message");
            };
            let v: serde_json::Value = serde_json::from_str(&text).expect("EVENT frame JSON");
            assert_eq!(v[0], "EVENT");
            serde_json::from_value(v[2].clone()).expect("nostr event")
        }

        /// Owner-only kinds arriving over Redis reach only the `p`-tagged owner,
        /// even through a kindless `ids:[…]` subscription on a foreign
        /// connection, and fail closed when no owner is tagged.
        #[tokio::test]
        async fn pubsub_owner_only_kinds_reach_only_the_owner() {
            for kind in [
                buzz_core::kind::KIND_DM_VISIBILITY,
                buzz_core::kind::KIND_AGENT_TURN_METRIC,
            ] {
                let state = test_state().await;
                let owner = Keys::generate();
                let stranger = Keys::generate();
                let tagged = EventBuilder::new(Kind::Custom(kind as u16), "{}")
                    .tags([nostr::Tag::parse(["p", &owner.public_key().to_hex()]).expect("p")])
                    .sign_with_keys(&Keys::generate())
                    .expect("sign");
                let untagged = EventBuilder::new(Kind::Custom(kind as u16), "{}")
                    .sign_with_keys(&Keys::generate())
                    .expect("sign");
                let ids_sub = |who: &Keys| {
                    register_global_sub(
                        &state,
                        "ids",
                        Filter::new().ids([tagged.id, untagged.id]),
                        Some(who.public_key().to_bytes().to_vec()),
                    )
                    .1
                };
                let mut owner_rx = ids_sub(&owner);
                let mut stranger_rx = ids_sub(&stranger);

                for event in [tagged.clone(), untagged] {
                    fan_out_pubsub_event(
                        &state,
                        ChannelEvent {
                            community_id: buzz_core::tenant::CommunityId::from_uuid(Uuid::nil()),
                            topic: EventTopic::Global,
                            channel_id: None,
                            event,
                        },
                    )
                    .await;
                }

                let delivered =
                    event_from_ws_message(owner_rx.try_recv().expect("owner delivered"));
                assert_eq!(delivered.id, tagged.id, "kind {kind}");
                assert!(
                    owner_rx.try_recv().is_err(),
                    "kind {kind}: untagged event must not deliver"
                );
                assert!(
                    stranger_rx.try_recv().is_err(),
                    "kind {kind}: stranger must not receive"
                );
            }
        }

        /// Same-pod dispatch applies the owner-only gate: owner-only kinds
        /// published on this pod reach only the `p`-tagged owner, never a
        /// foreign kindless `ids:[…]` subscription, and no one when untagged.
        #[tokio::test]
        async fn dispatch_owner_only_kinds_reach_only_the_owner() {
            for kind in [
                buzz_core::kind::KIND_DM_VISIBILITY,
                buzz_core::kind::KIND_AGENT_TURN_METRIC,
            ] {
                let state = test_state().await;
                let tenant = buzz_core::tenant::TenantContext::resolved(
                    buzz_core::tenant::CommunityId::from_uuid(Uuid::nil()),
                    "dispatch.test",
                );
                let owner = Keys::generate();
                let stranger = Keys::generate();
                let tagged = EventBuilder::new(Kind::Custom(kind as u16), "{}")
                    .tags([nostr::Tag::parse(["p", &owner.public_key().to_hex()]).expect("p")])
                    .sign_with_keys(&Keys::generate())
                    .expect("sign");
                let untagged = EventBuilder::new(Kind::Custom(kind as u16), "{}")
                    .sign_with_keys(&Keys::generate())
                    .expect("sign");
                let ids_sub = |who: &Keys| {
                    register_global_sub(
                        &state,
                        "ids",
                        Filter::new().ids([tagged.id, untagged.id]),
                        Some(who.public_key().to_bytes().to_vec()),
                    )
                    .1
                };
                let mut owner_rx = ids_sub(&owner);
                let mut stranger_rx = ids_sub(&stranger);

                for event in [tagged.clone(), untagged] {
                    let author = event.pubkey.to_hex();
                    super::super::dispatch_persistent_event_inner(
                        &tenant,
                        &state,
                        &buzz_core::StoredEvent::new(event, None),
                        kind,
                        &author,
                        false,
                        None,
                    )
                    .await;
                }

                let delivered =
                    event_from_ws_message(owner_rx.try_recv().expect("owner delivered"));
                assert_eq!(delivered.id, tagged.id, "kind {kind}");
                assert!(
                    owner_rx.try_recv().is_err(),
                    "kind {kind}: untagged event must not deliver"
                );
                assert!(
                    stranger_rx.try_recv().is_err(),
                    "kind {kind}: stranger must not receive"
                );
            }
        }

        #[tokio::test]
        async fn global_presence_pubsub_event_fans_out_to_local_subscribers() {
            let state = test_state().await;
            let (_conn_id, mut rx) = register_presence_sub(&state, "presence");
            let event = presence_event("online");
            let event_id = event.id;

            fan_out_pubsub_event(
                &state,
                ChannelEvent {
                    community_id: buzz_core::tenant::CommunityId::from_uuid(Uuid::nil()),
                    topic: EventTopic::Global,
                    channel_id: None,
                    event,
                },
            )
            .await;

            let delivered = event_from_ws_message(rx.try_recv().expect("presence delivered"));
            assert_eq!(delivered.id, event_id);
            assert!(rx.try_recv().is_err(), "presence is delivered once");
        }

        #[tokio::test]
        async fn local_echo_presence_pubsub_event_is_not_delivered_twice() {
            let state = test_state().await;
            let (_conn_id, mut rx) = register_presence_sub(&state, "presence");
            let event = presence_event("online");

            let community = buzz_core::tenant::CommunityId::from_uuid(Uuid::nil());
            state.mark_local_event(community, &event.id);
            fan_out_pubsub_event(
                &state,
                ChannelEvent {
                    community_id: community,
                    topic: EventTopic::Global,
                    channel_id: None,
                    event,
                },
            )
            .await;

            assert!(
                rx.try_recv().is_err(),
                "Redis echo of locally fanned-out presence must be suppressed"
            );
        }

        #[tokio::test]
        async fn local_echo_suppression_is_scoped_to_its_community() {
            // Non-interference: a local publish of event X in community A must
            // NOT suppress delivery of a *distinct* event sharing X's id arriving
            // via Redis for community B. The echo-dedup key is
            // `(community_id, event_id)`, so marking A/X leaves B/X deliverable.
            // Before this fix the cache was keyed on the bare event id, so an
            // action in A would silently drop B's same-id delivery for the TTL.
            let state = test_state().await;
            let (_conn_id, mut rx) = register_presence_sub(&state, "presence");

            // The subscriber registers under the nil community (see
            // `register_global_sub`), so B — the community whose delivery must
            // survive — is nil. A is a *foreign* community: a local mark there
            // must be irrelevant to B's fan-out.
            let community_a = buzz_core::tenant::CommunityId::from_uuid(Uuid::new_v4());
            let community_b = buzz_core::tenant::CommunityId::from_uuid(Uuid::nil());

            // Same Nostr event id, delivered for community B.
            let event = presence_event("online");
            let event_id = event.id;

            // A locally published this id; mark it for A only.
            state.mark_local_event(community_a, &event_id);

            // B's same-id event arrives via the Redis subscriber path.
            fan_out_pubsub_event(
                &state,
                ChannelEvent {
                    community_id: community_b,
                    topic: EventTopic::Global,
                    channel_id: None,
                    event,
                },
            )
            .await;

            let delivered = event_from_ws_message(
                rx.try_recv()
                    .expect("B's same-id event must be delivered — A's local mark is B-irrelevant"),
            );
            assert_eq!(delivered.id, event_id);
        }

        #[tokio::test]
        async fn global_membership_pubsub_event_fans_out_by_p_tag() {
            let state = test_state().await;
            let target = Keys::generate();
            let other = Keys::generate();
            let (_target_conn, mut target_rx) =
                register_membership_sub(&state, "membership-target", &target);
            let (_other_conn, mut other_rx) =
                register_membership_sub(&state, "membership-other", &other);
            let event = membership_event(&target, Uuid::new_v4());
            let event_id = event.id;

            fan_out_pubsub_event(
                &state,
                ChannelEvent {
                    community_id: buzz_core::tenant::CommunityId::from_uuid(Uuid::nil()),
                    topic: EventTopic::Global,
                    channel_id: None,
                    event,
                },
            )
            .await;

            let delivered = event_from_ws_message(
                target_rx
                    .try_recv()
                    .expect("target receives membership notification"),
            );
            assert_eq!(delivered.id, event_id);
            assert!(
                other_rx.try_recv().is_err(),
                "membership notification should only reach matching #p subscribers"
            );
        }

        async fn redis_url_if_available() -> Option<String> {
            let redis_url =
                std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string());
            let pool = buzz_pubsub::redis_connection(&redis_url).ok()?;
            let mut conn = pool.clone();
            redis::cmd("PING")
                .query_async::<String>(&mut conn)
                .await
                .ok()?;
            Some(redis_url)
        }

        fn spawn_pubsub_fanout_loop(state: Arc<AppState>) -> tokio::task::JoinHandle<()> {
            let mut rx = state.pubsub.subscribe_local();
            tokio::spawn(async move {
                while let Ok(channel_event) = rx.recv().await {
                    fan_out_pubsub_event(&state, channel_event).await;
                }
            })
        }

        #[tokio::test]
        async fn redis_presence_publish_reaches_second_relay_and_suppresses_origin_echo() {
            let Some(redis_url) = redis_url_if_available().await else {
                eprintln!("skipping Redis round-trip presence fan-out test: Redis unavailable");
                return;
            };

            let origin = super::fanout_access::test_state_with_redis_url(&redis_url).await;
            let receiver = super::fanout_access::test_state_with_redis_url(&redis_url).await;

            let origin_subscriber = tokio::spawn(origin.pubsub.clone().run_subscriber());
            let receiver_subscriber = tokio::spawn(receiver.pubsub.clone().run_subscriber());
            let origin_fanout = spawn_pubsub_fanout_loop(origin.clone());
            let receiver_fanout = spawn_pubsub_fanout_loop(receiver.clone());

            let (_origin_conn, mut origin_rx) = register_presence_sub(&origin, "origin-presence");
            let (_receiver_conn, mut receiver_rx) =
                register_presence_sub(&receiver, "receiver-presence");

            // Under the community-scoped bus, Redis delivery is demand-driven:
            // a relay only PSUBSCRIBEs `buzz:{community}:global` after it retains
            // interest in that topic. Both relays share one explicit tenant and
            // retain Global before publishing — origin too, so the echo-
            // suppression assertion still exercises `mark_local_event` against a
            // relay that *is* subscribed (the case that matters).
            let tenant = buzz_core::tenant::TenantContext::resolved(
                buzz_core::tenant::CommunityId::from_uuid(Uuid::nil()),
                "test",
            );
            origin
                .pubsub
                .retain_topic(&tenant, EventTopic::Global)
                .await;
            receiver
                .pubsub
                .retain_topic(&tenant, EventTopic::Global)
                .await;

            // Match buzz-pubsub's own Redis round-trip test: give PSUBSCRIBE a
            // bounded moment to attach before publishing the single test event.
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;

            let event = presence_event("online");
            let event_id = event.id;
            origin.mark_local_event(tenant.community(), &event.id);
            origin
                .pubsub
                .publish_event(&tenant, EventTopic::Global, &event)
                .await
                .expect("publish presence through Redis");

            let delivered =
                tokio::time::timeout(std::time::Duration::from_secs(2), receiver_rx.recv())
                    .await
                    .expect("presence reached second relay")
                    .expect("receiver connection still open");
            let delivered = event_from_ws_message(delivered);
            assert_eq!(delivered.id, event_id);
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(100), receiver_rx.recv())
                    .await
                    .is_err(),
                "second relay receives the presence event exactly once"
            );
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(250), origin_rx.recv())
                    .await
                    .is_err(),
                "origin relay suppresses the Redis echo after local fan-out"
            );

            origin_subscriber.abort();
            receiver_subscriber.abort();
            origin_fanout.abort();
            receiver_fanout.abort();
        }
    }

    mod fanout_access {
        use std::collections::HashMap;
        use std::sync::atomic::AtomicU8;
        use std::sync::Arc;

        use buzz_core::StoredEvent;
        use nostr::{EventBuilder, Keys, Kind};
        use tokio::sync::{mpsc, Mutex};
        use tokio_util::sync::CancellationToken;
        use uuid::Uuid;

        use crate::handlers::event::filter_fanout_by_access;
        use crate::state::AppState;

        pub(super) fn test_config() -> crate::config::Config {
            let mut config = crate::config::Config::for_test(); // [FI-TRACE-ENV-RACE]
            config.require_relay_membership = false;
            config.redis_url = "redis://127.0.0.1:1".to_string();
            config
        }

        pub(super) async fn test_state_with_redis_url(redis_url: &str) -> Arc<AppState> {
            let mut config = test_config();
            config.redis_url = redis_url.to_string();
            let pool = sqlx::PgPool::connect_lazy(&config.database_url).expect("lazy pg pool");
            let db = buzz_db::Db::from_pool(pool.clone());
            let redis_pool = buzz_pubsub::redis_connection(&config.redis_url).expect("redis pool");
            let pubsub = Arc::new(
                buzz_pubsub::PubSubManager::new(&config.redis_url, redis_pool.clone())
                    .await
                    .expect("pubsub manager"),
            );
            let audit = buzz_audit::AuditService::new(buzz_db::AuditLog::from_pool(pool.clone()));
            let auth = buzz_auth::AuthService::new();
            let search =
                buzz_search::SearchService::new(buzz_db::SearchStore::from_pool(pool.clone()));
            let workflow_engine = Arc::new(buzz_workflow::WorkflowEngine::new(
                db.clone(),
                buzz_workflow::WorkflowConfig::default(),
            ));
            let media_storage =
                buzz_media::MediaStorage::new(&config.media).expect("media storage");
            let (state, _audit_shutdown) = AppState::new(
                config,
                db,
                redis_pool,
                audit,
                pubsub,
                auth,
                search,
                workflow_engine,
                Keys::generate(),
                media_storage,
            );
            Arc::new(state)
        }

        pub(super) async fn test_state() -> Arc<AppState> {
            test_state_with_redis_url("redis://127.0.0.1:1").await
        }

        /// Real-PG, real-Redis state that hands back the audit shutdown handle so
        /// a test can drain queued audit entries before asserting on `audit_log`.
        /// `None` when Postgres or Redis is unavailable (test skips).
        pub(super) async fn audit_state() -> Option<(
            Arc<AppState>,
            crate::state::AuditShutdownHandle,
            sqlx::PgPool,
        )> {
            let mut config = test_config();
            config.redis_url = "redis://127.0.0.1:6379".to_string();
            let pool = sqlx::PgPool::connect(&config.database_url).await.ok()?;
            // Require a real Redis so dispatch's publish_event doesn't error-log.
            let redis_pool = buzz_pubsub::redis_connection(&config.redis_url).ok()?;
            redis::cmd("PING")
                .query_async::<String>(&mut redis_pool.clone())
                .await
                .ok()?;
            let db = buzz_db::Db::from_pool(pool.clone());
            let pubsub = Arc::new(
                buzz_pubsub::PubSubManager::new(&config.redis_url, redis_pool.clone())
                    .await
                    .ok()?,
            );
            let audit = buzz_audit::AuditService::new(buzz_db::AuditLog::from_pool(pool.clone()));
            let auth = buzz_auth::AuthService::new();
            let search =
                buzz_search::SearchService::new(buzz_db::SearchStore::from_pool(pool.clone()));
            let workflow_engine = Arc::new(buzz_workflow::WorkflowEngine::new(
                db.clone(),
                buzz_workflow::WorkflowConfig::default(),
            ));
            let media_storage = buzz_media::MediaStorage::new(&config.media).ok()?;
            let (state, audit_shutdown) = AppState::new(
                config,
                db,
                redis_pool,
                audit,
                pubsub,
                auth,
                search,
                workflow_engine,
                Keys::generate(),
                media_storage,
            );
            Some((Arc::new(state), audit_shutdown, pool))
        }

        fn register_conn(state: &AppState, pubkey: Option<Vec<u8>>) -> Uuid {
            let conn_id = Uuid::new_v4();
            let (tx, _rx) = mpsc::channel(1);
            let (ctrl_tx, _ctrl_rx) = mpsc::channel(1);
            state.conn_manager.register(
                conn_id,
                tx,
                ctrl_tx,
                tokio::sync::mpsc::channel(1).0,
                None,
                CancellationToken::new(),
                buzz_core::tenant::CommunityId::from_uuid(Uuid::nil()),
                Arc::new(AtomicU8::new(0)),
                Arc::new(Mutex::new(HashMap::new())),
                3,
                crate::state::CommunityConnectionControl::new(
                    tokio_util::sync::CancellationToken::new(),
                ),
            );
            if let Some(pk) = pubkey {
                state.conn_manager.set_authenticated_pubkey(conn_id, pk);
            }
            conn_id
        }

        fn channel_event(channel_id: Option<Uuid>) -> StoredEvent {
            let event = EventBuilder::new(Kind::Custom(9), "{}")
                .sign_with_keys(&Keys::generate())
                .expect("sign event");
            StoredEvent::new(event, channel_id)
        }

        #[tokio::test]
        async fn channel_less_event_passes_through() {
            let state = test_state().await;
            let conn = register_conn(&state, Some(vec![1u8; 32]));
            let matches = vec![(conn, "s".to_string())];
            let out = filter_fanout_by_access(
                &state,
                buzz_core::tenant::CommunityId::from_uuid(Uuid::nil()),
                &channel_event(None),
                matches.clone(),
                None,
            )
            .await;
            assert_eq!(out, matches);
        }

        /// The shared gate used by same-pod dispatch and Redis delivery keeps
        /// only the `p`-tagged owner for owner-only kinds.
        #[tokio::test]
        async fn owner_only_kinds_keep_only_the_owner() {
            let state = test_state().await;
            let community_id = buzz_core::tenant::CommunityId::from_uuid(Uuid::nil());
            let owner = Keys::generate();
            let owner_conn = register_conn(&state, Some(owner.public_key().to_bytes().to_vec()));
            let stranger_conn = register_conn(&state, Some(vec![9u8; 32]));
            let anon_conn = register_conn(&state, None);
            let matches = vec![
                (owner_conn, "s".to_string()),
                (stranger_conn, "s".to_string()),
                (anon_conn, "s".to_string()),
            ];
            for kind in [
                buzz_core::kind::KIND_DM_VISIBILITY,
                buzz_core::kind::KIND_AGENT_TURN_METRIC,
            ] {
                let event = EventBuilder::new(Kind::Custom(kind as u16), "{}")
                    .tags([nostr::Tag::parse(["p", &owner.public_key().to_hex()]).expect("p")])
                    .sign_with_keys(&Keys::generate())
                    .expect("sign");
                let out = filter_fanout_by_access(
                    &state,
                    community_id,
                    &StoredEvent::new(event, None),
                    matches.clone(),
                    None,
                )
                .await;
                assert_eq!(out, vec![(owner_conn, "s".to_string())], "kind {kind}");
            }
        }

        #[tokio::test]
        async fn open_channel_event_passes_through_unfiltered() {
            let state = test_state().await;
            let channel_id = Uuid::new_v4();
            let community_id = buzz_core::tenant::CommunityId::from_uuid(Uuid::nil());
            state
                .channel_visibility_cache
                .insert((community_id, channel_id), "open".to_string());
            // A connection with no authenticated pubkey would be dropped on a
            // private channel; on open it must pass untouched.
            let conn = register_conn(&state, None);
            let matches = vec![(conn, "s".to_string())];
            let out = filter_fanout_by_access(
                &state,
                community_id,
                &channel_event(Some(channel_id)),
                matches.clone(),
                None,
            )
            .await;
            assert_eq!(out, matches);
        }

        #[tokio::test]
        async fn private_channel_keeps_member_drops_non_member_and_unknown() {
            let state = test_state().await;
            let channel_id = Uuid::new_v4();
            let community_id = buzz_core::tenant::CommunityId::from_uuid(Uuid::nil());
            state
                .channel_visibility_cache
                .insert((community_id, channel_id), "private".to_string());

            let member_pk = vec![1u8; 32];
            let non_member_pk = vec![2u8; 32];
            state
                .membership_cache
                .seed_member((community_id, channel_id, member_pk.clone()), true);
            state
                .membership_cache
                .seed_member((community_id, channel_id, non_member_pk.clone()), false);

            let member = register_conn(&state, Some(member_pk));
            let non_member = register_conn(&state, Some(non_member_pk));
            let unauthed = register_conn(&state, None);

            let matches = vec![
                (member, "m".to_string()),
                (non_member, "n".to_string()),
                (unauthed, "u".to_string()),
            ];
            let out = filter_fanout_by_access(
                &state,
                community_id,
                &channel_event(Some(channel_id)),
                matches,
                None,
            )
            .await;
            assert_eq!(out, vec![(member, "m".to_string())]);
        }

        #[tokio::test]
        async fn author_only_reminder_delivers_to_author_only() {
            let state = test_state().await;

            let author_keys = Keys::generate();
            let author_pk = author_keys.public_key().to_bytes().to_vec();
            let other_pk = vec![9u8; 32];

            // KIND_EVENT_REMINDER (30300) is in AUTHOR_ONLY_KINDS and is stored
            // globally (channel_id = None), so the gate must apply independent
            // of any channel-membership check.
            let reminder = EventBuilder::new(
                Kind::Custom(buzz_core::kind::KIND_EVENT_REMINDER as u16),
                "{}",
            )
            .sign_with_keys(&author_keys)
            .expect("sign reminder");
            let stored = StoredEvent::new(reminder, None);

            let author_conn = register_conn(&state, Some(author_pk));
            let other_conn = register_conn(&state, Some(other_pk));
            let unauthed_conn = register_conn(&state, None);

            let matches = vec![
                (author_conn, "a".to_string()),
                (other_conn, "o".to_string()),
                (unauthed_conn, "u".to_string()),
            ];
            let out = filter_fanout_by_access(
                &state,
                buzz_core::tenant::CommunityId::from_uuid(Uuid::nil()),
                &stored,
                matches,
                None,
            )
            .await;

            // Only the author's subscription survives; the non-author and the
            // unauthenticated connection are both dropped.
            assert_eq!(out, vec![(author_conn, "a".to_string())]);
        }

        // -- E1 phase-2: threaded-visibility fences (§4.8 phase-2 addendum) --

        /// Fence 3: a threaded visibility resolved under a different
        /// (community, channel) must be ignored — the filter falls back to
        /// the fresh fail-closed lookup, not the threaded value.
        #[tokio::test]
        async fn threaded_visibility_mismatch_falls_back_to_fresh_lookup() {
            let state = test_state().await;
            let channel_id = Uuid::new_v4();
            let community_id = buzz_core::tenant::CommunityId::from_uuid(Uuid::nil());
            // Fresh lookup path resolves private via the fail-safe cache.
            state
                .channel_visibility_cache
                .insert((community_id, channel_id), "private".to_string());

            // Threaded value says "open" but for a DIFFERENT channel.
            let threaded = crate::state::ThreadedChannelVisibility {
                community_id,
                channel_id: Uuid::new_v4(),
                visibility: "open".to_string(),
            };

            // Unauthenticated conn: kept on open, dropped on private.
            let conn = register_conn(&state, None);
            let matches = vec![(conn, "s".to_string())];
            let out = filter_fanout_by_access(
                &state,
                community_id,
                &channel_event(Some(channel_id)),
                matches,
                Some(&threaded),
            )
            .await;
            assert!(
                out.is_empty(),
                "mismatched threaded visibility must not be consulted; \
                 fresh lookup says private → unauthenticated conn dropped"
            );
        }

        /// Matching threaded `private` gates recipients without a DB read,
        /// identically to the fresh-lookup private path.
        #[tokio::test]
        async fn threaded_visibility_private_filters_members_only() {
            let state = test_state().await;
            let channel_id = Uuid::new_v4();
            let community_id = buzz_core::tenant::CommunityId::from_uuid(Uuid::nil());

            let member_pk = vec![1u8; 32];
            let non_member_pk = vec![2u8; 32];
            state
                .membership_cache
                .seed_member((community_id, channel_id, member_pk.clone()), true);
            state
                .membership_cache
                .seed_member((community_id, channel_id, non_member_pk.clone()), false);

            let threaded = crate::state::ThreadedChannelVisibility {
                community_id,
                channel_id,
                visibility: "private".to_string(),
            };

            let member = register_conn(&state, Some(member_pk));
            let non_member = register_conn(&state, Some(non_member_pk));
            let matches = vec![(member, "m".to_string()), (non_member, "n".to_string())];
            let out = filter_fanout_by_access(
                &state,
                community_id,
                &channel_event(Some(channel_id)),
                matches,
                Some(&threaded),
            )
            .await;
            assert_eq!(out, vec![(member, "m".to_string())]);
        }

        /// Matching threaded `open` passes recipients through with no
        /// visibility SELECT (no visibility cache entry exists and the lazy
        /// PG pool in `test_state` would error a fresh lookup → fail closed;
        /// passing through proves the threaded value was used).
        #[tokio::test]
        async fn threaded_visibility_open_passes_through() {
            let state = test_state().await;
            let channel_id = Uuid::new_v4();
            let community_id = buzz_core::tenant::CommunityId::from_uuid(Uuid::nil());

            let threaded = crate::state::ThreadedChannelVisibility {
                community_id,
                channel_id,
                visibility: "open".to_string(),
            };

            let conn = register_conn(&state, None);
            let matches = vec![(conn, "s".to_string())];
            let out = filter_fanout_by_access(
                &state,
                community_id,
                &channel_event(Some(channel_id)),
                matches.clone(),
                Some(&threaded),
            )
            .await;
            assert_eq!(out, matches);
        }
        /// A sync among the fan-out matches must resync when the access gate
        /// cannot check it: the gate drops the change, so the sync's copy is
        /// no longer exact. Runs through both production fan-out entries.
        /// Mutation: drop the `resync_matches` call in `route_fanout_matches`
        /// → the failed lookups leave every sync open with no resync → RED.
        #[tokio::test]
        async fn failed_access_lookup_resyncs_the_syncs_it_drops() {
            let state = test_state().await;
            // Every database lookup now fails at once.
            state.db.pool().close().await;
            let community_id = buzz_core::tenant::CommunityId::from_uuid(Uuid::nil());
            let pk = vec![1u8; 32];
            let artifact = |channel_id| {
                let event = EventBuilder::new(Kind::Custom(45010), "{}")
                    .tags([nostr::Tag::parse(["d", &Uuid::new_v4().to_string()]).expect("d")])
                    .sign_with_keys(&Keys::generate())
                    .expect("sign");
                StoredEvent::new(event, Some(channel_id))
            };
            let sync_on = |channel_id| {
                let conn = register_conn(&state, Some(pk.clone()));
                state.sub_registry.register_channels_scoped(
                    community_id,
                    conn,
                    "s".to_string(),
                    vec![nostr::Filter::new()],
                    vec![channel_id],
                );
                state.artifact_syncs.insert_idle(conn, "s");
                conn
            };
            let private = |channel_id| {
                state
                    .channel_visibility_cache
                    .insert((community_id, channel_id), "private".to_string());
            };

            // Control: a member whose access is known gets the change signal.
            let known = Uuid::new_v4();
            private(known);
            state
                .membership_cache
                .seed_member((community_id, known, pk.clone()), true);
            let conn = sync_on(known);
            super::super::fan_out_event_to_local_subscribers(
                &state,
                community_id,
                &artifact(known),
            )
            .await;
            assert_eq!(state.artifact_syncs.pending_resync(conn, "s"), None);

            // The visibility lookup fails (local fan-out).
            let channel_id = Uuid::new_v4();
            let conn = sync_on(channel_id);
            super::super::fan_out_event_to_local_subscribers(
                &state,
                community_id,
                &artifact(channel_id),
            )
            .await;
            assert_eq!(
                state.artifact_syncs.pending_resync(conn, "s"),
                Some("resync: access check failed"),
                "visibility lookup"
            );

            // Drop the known user's whole snapshot so this must read the DB.
            state.membership_cache.invalidate(community_id, &pk);
            // The membership lookup fails (Redis fan-out).
            let channel_id = Uuid::new_v4();
            private(channel_id);
            let conn = sync_on(channel_id);
            super::super::fan_out_pubsub_event(
                &state,
                buzz_pubsub::ChannelEvent {
                    community_id,
                    topic: buzz_pubsub::EventTopic::Channel(channel_id),
                    channel_id: Some(channel_id),
                    event: artifact(channel_id).event,
                },
            )
            .await;
            assert_eq!(
                state.artifact_syncs.pending_resync(conn, "s"),
                Some("resync: access check failed"),
                "membership lookup"
            );
        }

        /// A refused WebSocket EVENT writes one `write` access line with the
        /// OK's fixed prefix as its reason, and never the event's content or
        /// tag values.
        #[tokio::test]
        async fn refused_ws_event_writes_one_access_line_without_its_content() {
            let state = test_state().await;
            let (conn, mut send_rx) =
                crate::connection::tests::test_conn_with_auth(crate::connection::AuthState::Failed);
            let event = EventBuilder::new(Kind::Custom(9), "secret words")
                .tag(nostr::Tag::parse(["h", "secret-channel"]).unwrap())
                .sign_with_keys(&Keys::generate())
                .unwrap();
            let (guard, out) = crate::access::tests::capture_scoped();
            super::super::handle_event(event.clone(), conn, state).await;
            drop(guard);

            let axum::extract::ws::Message::Text(ack) = send_rx.try_recv().expect("OK") else {
                panic!("expected text OK");
            };
            assert!(ack.contains("auth-required"), "{ack}");
            assert!(!out.raw().contains("secret"), "{}", out.raw());
            let lines = out.lines();
            assert_eq!(lines.len(), 1, "{lines:?}");
            let line = &lines[0];
            assert_eq!(line["event"], "write", "{line}");
            assert_eq!(line["outcome"], "rejected", "{line}");
            assert_eq!(line["reason"], "auth-required", "{line}");
            assert_eq!(line["kind"], 9, "{line}");
            assert_eq!(line["event_id"], event.id.to_hex(), "{line}");
            assert!(line.get("pubkey").is_none(), "{line}");
        }
    }

    /// A live mention subscription replaced by a same-ID REQ while its match
    /// is in flight (gate, then send). The match carries the flag and the
    /// registration generation it was made with; the gate trusts the flag and
    /// the send is fenced on the generation.
    mod addressed_replacement {
        use buzz_core::tenant::CommunityId;
        use buzz_core::StoredEvent;
        use nostr::{EventBuilder, Filter, Keys, Kind, Tag};
        use std::collections::HashMap;
        use std::sync::atomic::AtomicU8;
        use std::sync::Arc;
        use tokio::sync::{mpsc, Mutex};
        use tokio_util::sync::CancellationToken;
        use uuid::Uuid;

        use crate::handlers::event::{
            fanout_frame_cache, route_fanout_matches, send_fanout_frames,
        };
        use crate::state::AppState;
        use crate::subscription::{AddressedAccess, FanoutMatch, SubscriptionScope};

        const SUB: &str = "m";

        struct Reader {
            conn: Uuid,
            pubkey: String,
            rx: mpsc::Receiver<axum::extract::ws::Message>,
            cancel: CancellationToken,
        }

        fn community() -> CommunityId {
            CommunityId::from_uuid(Uuid::nil())
        }

        /// A connection that keeps its outbound queue, and whose reader can
        /// read exactly `readable` (both access halves cached, no database).
        fn reader(state: &AppState, readable: Vec<Uuid>) -> Reader {
            reader_with_buffer(state, readable, 8, 3)
        }

        /// [`reader`] with an outbound buffer of `buffer` frames and a grace
        /// limit of `grace` consecutive full buffers before the connection is
        /// cancelled as a slow client.
        fn reader_with_buffer(
            state: &AppState,
            readable: Vec<Uuid>,
            buffer: usize,
            grace: u8,
        ) -> Reader {
            let keys = Keys::generate();
            let pubkey = keys.public_key();
            let conn = Uuid::new_v4();
            let (tx, rx) = mpsc::channel(buffer);
            let (ctrl_tx, _ctrl_rx) = mpsc::channel(1);
            let cancel = CancellationToken::new();
            state.conn_manager.register(
                conn,
                tx,
                ctrl_tx,
                tokio::sync::mpsc::channel(1).0,
                None,
                cancel.clone(),
                community(),
                Arc::new(AtomicU8::new(0)),
                Arc::new(Mutex::new(HashMap::new())),
                grace,
                crate::state::CommunityConnectionControl::new(CancellationToken::new()),
            );
            state
                .conn_manager
                .set_authenticated_pubkey(conn, pubkey.to_bytes().to_vec());
            state.seed_accessible_channels(community(), pubkey.to_bytes().to_vec(), readable);
            Reader {
                conn,
                pubkey: pubkey.to_hex(),
                rx,
                cancel,
            }
        }

        fn mention_of(pubkey: &str, channel: Uuid) -> StoredEvent {
            let event = EventBuilder::new(Kind::Custom(9), "hi")
                .tags([Tag::parse(["p", pubkey]).expect("p tag")])
                .sign_with_keys(&Keys::generate())
                .expect("sign");
            StoredEvent::new(event, Some(channel))
        }

        fn register_plain(state: &AppState, reader: &Reader, channel: Uuid) {
            state.sub_registry.register_filters_scoped(
                community(),
                reader.conn,
                SUB.to_string(),
                vec![(
                    Filter::new().kind(Kind::Custom(9)),
                    SubscriptionScope::channels([channel]),
                )],
            );
        }

        fn register_addressed(state: &AppState, reader: &Reader) {
            state.sub_registry.register_filters_scoped(
                community(),
                reader.conn,
                SUB.to_string(),
                vec![(
                    Filter::new().kind(Kind::Custom(9)).custom_tags(
                        nostr::SingleLetterTag::lowercase(nostr::Alphabet::P),
                        [reader.pubkey.clone()],
                    ),
                    SubscriptionScope::default().with_addressed(AddressedAccess::default()),
                )],
            );
        }

        fn deliver(state: &AppState, matches: &[FanoutMatch], event: &StoredEvent) -> u32 {
            let json = serde_json::to_string(&event.event).expect("event json");
            let frames = fanout_frame_cache(matches.iter().map(FanoutMatch::sub_id), &json);
            send_fanout_frames(state, matches, &frames)
        }

        async fn state_with_open(channel: Uuid) -> Arc<AppState> {
            let state = super::fanout_access::test_state().await;
            state
                .channel_visibility_cache
                .insert((community(), channel), "open".to_string());
            state
        }

        /// The gate applies to a match because of how the match was made, not
        /// because of what holds the ID by the time the gate runs. An addressed
        /// match whose holder became a plain subscription still has to pass the
        /// gate, and a reader of an unlisted channel does not.
        ///
        /// Mutation: gate on the registry's current answer for the ID instead
        /// of `FanoutMatch::addressed` → the unreadable mention passes (RED).
        #[tokio::test]
        async fn the_gate_uses_the_flag_the_match_was_made_with() {
            let channel = Uuid::new_v4();
            let state = state_with_open(channel).await;
            let reader = reader(&state, Vec::new());
            let event = mention_of(&reader.pubkey, channel);

            register_addressed(&state, &reader);
            let matches = state.sub_registry.fan_out_scoped(community(), &event);
            assert_eq!(matches.len(), 1);
            assert!(matches[0].addressed);
            // The holder becomes a plain subscription before the gate runs.
            register_plain(&state, &reader, channel);
            let passed = route_fanout_matches(&state, community(), &event, matches, None).await;
            assert!(
                passed.is_empty(),
                "an unreadable channel is gated: {passed:?}"
            );

            // Control: the same reader of a readable channel passes the gate.
            let readable = Uuid::new_v4();
            state
                .channel_visibility_cache
                .insert((community(), readable), "open".to_string());
            state.seed_accessible_channels(
                community(),
                hex::decode(&reader.pubkey).expect("hex pubkey"),
                vec![readable],
            );
            register_addressed(&state, &reader);
            let event = mention_of(&reader.pubkey, readable);
            let matches = state.sub_registry.fan_out_scoped(community(), &event);
            let passed = route_fanout_matches(&state, community(), &event, matches, None).await;
            assert_eq!(passed.len(), 1, "a readable channel is delivered");
        }

        /// A match is queued only on the registration it was made on, in both
        /// directions, and a plain match never skips the gate by way of a
        /// replacement.
        ///
        /// Mutation: send without `send_to_holder`'s generation check → the
        /// unreadable mention is queued to the addressed replacement, and the
        /// addressed match is queued to the plain replacement (RED).
        #[tokio::test]
        async fn a_match_is_not_sent_to_the_registration_that_replaced_its_holder() {
            let channel = Uuid::new_v4();
            let state = state_with_open(channel).await;
            let mut reader = reader(&state, Vec::new());
            let event = mention_of(&reader.pubkey, channel);

            // Plain match, which skips the addressed gate; replaced by an
            // addressed holder before the send. The reader cannot read the
            // channel, so delivering it would be a leak.
            register_plain(&state, &reader, channel);
            let matches = state.sub_registry.fan_out_scoped(community(), &event);
            assert_eq!(matches.len(), 1);
            assert!(!matches[0].addressed);
            let passed = route_fanout_matches(&state, community(), &event, matches, None).await;
            assert_eq!(passed.len(), 1, "a plain match passes the gate");
            register_addressed(&state, &reader);
            assert_eq!(deliver(&state, &passed, &event), 0);
            assert!(
                reader.rx.try_recv().is_err(),
                "nothing queued: plain to addressed"
            );

            // Addressed match that passed the gate; replaced by a plain holder
            // before the send.
            let readable = Uuid::new_v4();
            state
                .channel_visibility_cache
                .insert((community(), readable), "open".to_string());
            state.seed_accessible_channels(
                community(),
                hex::decode(&reader.pubkey).expect("hex pubkey"),
                vec![readable],
            );
            let event = mention_of(&reader.pubkey, readable);
            register_addressed(&state, &reader);
            let matches = state.sub_registry.fan_out_scoped(community(), &event);
            let passed = route_fanout_matches(&state, community(), &event, matches, None).await;
            assert_eq!(passed.len(), 1);
            assert!(passed[0].addressed);
            register_plain(&state, &reader, readable);
            assert_eq!(deliver(&state, &passed, &event), 0);
            assert!(
                reader.rx.try_recv().is_err(),
                "nothing queued: addressed to plain"
            );

            // Control: with no replacement the same match is queued.
            register_addressed(&state, &reader);
            let matches = state.sub_registry.fan_out_scoped(community(), &event);
            let passed = route_fanout_matches(&state, community(), &event, matches, None).await;
            assert_eq!(deliver(&state, &passed, &event), 0);
            assert!(reader.rx.try_recv().is_ok(), "the current holder gets it");
        }

        /// A mention for `reader`, matched and gated as the fan-out does:
        /// through the channel (`Some`) or, for a channel-less event, through
        /// the subscription's global scope (`None`).
        async fn mention_matches(
            state: &AppState,
            reader: &Reader,
            channel: Option<Uuid>,
        ) -> (StoredEvent, Vec<FanoutMatch>) {
            let event = match channel {
                Some(channel) => mention_of(&reader.pubkey, channel),
                None => {
                    let event = EventBuilder::new(Kind::Custom(9), "hi")
                        .tags([Tag::parse(["p", &reader.pubkey]).expect("p tag")])
                        .sign_with_keys(&Keys::generate())
                        .expect("sign");
                    StoredEvent::new(event, None)
                }
            };
            let matches = state.sub_registry.fan_out_scoped(community(), &event);
            let passed = route_fanout_matches(state, community(), &event, matches, None).await;
            assert_eq!(passed.len(), 1);
            (event, passed)
        }

        /// A client whose one-frame outbound buffer is full and whose live
        /// mention subscription is matched by a mention: the frame is lost, so
        /// delivery to that subscription stops at once and its close starts
        /// (counted once), while the connection stays up. A second mention is
        /// not even attempted, so nothing can follow the lost one.
        async fn full_buffer_closes_the_subscription(channel: Option<Uuid>) {
            let readable = Uuid::new_v4();
            let state = state_with_open(readable).await;
            let reader = reader_with_buffer(&state, vec![readable], 1, 100);
            register_addressed(&state, &reader);
            assert!(state
                .conn_manager
                .send_to(reader.conn, "earlier frame".to_string()));
            // The buffer (one frame) is now full.
            let channel = channel.map(|_| readable);
            let (event, passed) = mention_matches(&state, &reader, channel).await;
            assert!(passed[0].holder_addressed);

            let recorder = metrics_util::debugging::DebuggingRecorder::new();
            let snapshotter = recorder.snapshotter();
            let lost = metrics::with_local_recorder(&recorder, || deliver(&state, &passed, &event));
            assert_eq!(lost, 1, "the frame is lost");
            let next = metrics::with_local_recorder(&recorder, || deliver(&state, &passed, &event));
            assert_eq!(next, 0, "a silenced subscription is not sent to");

            assert!(!reader.cancel.is_cancelled(), "the connection stays up");
            let closes: u64 = snapshotter
                .snapshot()
                .into_vec()
                .into_iter()
                .filter(|(key, ..)| key.key().name() == "buzz_addressed_buffer_closes_total")
                .map(|(.., value)| match value {
                    metrics_util::debugging::DebugValue::Counter(n) => n,
                    other => panic!("expected a counter, got {other:?}"),
                })
                .sum();
            assert_eq!(closes, 1, "one close, counted once");
        }

        /// Mutation: cancel the connection for an addressed holder in
        /// `send_fanout_frames` → it is cancelled (RED). Skip the silencing
        /// check in `send_to_holder` → the second mention is attempted (RED).
        #[tokio::test]
        async fn a_full_buffer_on_an_addressed_holder_closes_the_subscription() {
            full_buffer_closes_the_subscription(Some(Uuid::new_v4())).await;
        }

        /// A channel-less mention reaches the subscription through its global
        /// scope, not the addressed one; losing it closes the subscription too.
        ///
        /// Mutation: key the close on the match's channel-scope flag
        /// (`addressed`) instead of the subscription (`holder_addressed`) →
        /// nothing is closed (RED).
        #[tokio::test]
        async fn a_full_buffer_on_a_channel_less_mention_closes_the_subscription() {
            full_buffer_closes_the_subscription(None).await;
        }

        /// A mention sent to a connection whose outbound channel is closed
        /// (an ordinary disconnect) is not a full buffer: through the real
        /// fan-out send, nothing counts in `buzz_addressed_buffer_closes_total`
        /// and the holder stays deliverable until teardown retires it.
        ///
        /// Mutation: map tokio's `TrySendError::Closed` to `FrameSend::Full` in
        /// `try_send_text_bytes_outside_grace` → a close is counted (RED).
        #[tokio::test]
        async fn a_mention_to_a_closed_connection_counts_no_buffer_close() {
            let readable = Uuid::new_v4();
            let state = state_with_open(readable).await;
            let reader = reader_with_buffer(&state, vec![readable], 4, 100);
            register_addressed(&state, &reader);
            let (event, passed) = mention_matches(&state, &reader, Some(readable)).await;
            let Reader { rx, .. } = reader;
            drop(rx);

            let recorder = metrics_util::debugging::DebuggingRecorder::new();
            let snapshotter = recorder.snapshotter();
            let lost = metrics::with_local_recorder(&recorder, || deliver(&state, &passed, &event));
            assert_eq!(lost, 1, "the frame is not queued");
            let closes: u64 = snapshotter
                .snapshot()
                .into_vec()
                .into_iter()
                .filter(|(key, ..)| key.key().name() == "buzz_addressed_buffer_closes_total")
                .map(|(.., value)| match value {
                    metrics_util::debugging::DebugValue::Counter(n) => n,
                    other => panic!("expected a counter, got {other:?}"),
                })
                .sum();
            assert_eq!(closes, 0, "a closed channel is not a full buffer");
        }

        /// A plain subscription on a full buffer keeps the existing slow-client
        /// grace: the connection is cancelled only after `grace` consecutive
        /// failed deliveries.
        ///
        /// Mutation: cancel for any holder, not only an addressed one → the
        /// connection is cancelled on the first lost frame (RED).
        #[tokio::test]
        async fn a_full_buffer_on_a_plain_subscription_does_not_cancel_early() {
            let readable = Uuid::new_v4();
            let state = state_with_open(readable).await;
            let reader = reader_with_buffer(&state, vec![readable], 1, 3);
            register_plain(&state, &reader, readable);
            assert!(state
                .conn_manager
                .send_to(reader.conn, "earlier frame".to_string()));
            // The buffer (one frame) is now full.
            let event = mention_of(&reader.pubkey, readable);
            let matches = state.sub_registry.fan_out_scoped(community(), &event);
            assert_eq!(matches.len(), 1);
            assert!(!matches[0].holder_addressed);
            let passed = route_fanout_matches(&state, community(), &event, matches, None).await;

            let mut cancelled_after = None;
            for failed in 1..=3 {
                assert_eq!(deliver(&state, &passed, &event), 1, "the frame is lost");
                if reader.cancel.is_cancelled() && cancelled_after.is_none() {
                    cancelled_after = Some(failed);
                }
            }
            assert_eq!(
                cancelled_after,
                Some(3),
                "cancelled by the grace, not early"
            );
        }
    }

    // ---------------------------------------------------------------------
    // Red-team — Attack 4 (cross-community read)
    // ---------------------------------------------------------------------
    //
    // Spec property pinned: `Inv_NonInterference` / `Inv_ReadConfinement` /
    // `Inv_LabelPropagation` from `docs/spec/MultiTenantRelay.tla` (lines
    // 985+). Seam action this exercises: `ReadMessageRows` for the receiving
    // connection — the relay must never deliver to a community-A connection an
    // event labelled `{B}` for any `B != A`.
    //
    // Mutation class (per the TLA+ header lines 43-91): M1/M3/M12 family —
    // unscoped read/fan-out paths where the receiver's tenant is not consulted
    // against the event's tenant.
    //
    // What this module proves about the code at `fb0d6a4ea`:
    //
    //  * `ConnEntry` (`crates/buzz-relay/src/state.rs:30-44`) records
    //    `authenticated_pubkey` but NO community/tenant binding. The fan-out
    //    path has no way to ask "what community is this socket bound to."
    //  * `SubscriptionRegistry` (`crates/buzz-relay/src/subscription.rs:57+`)
    //    indexes subscriptions by `(channel_id, kind)` / `(kind, #p)` / `kind`
    //    / wildcard — never by community.
    //  * `filter_fanout_by_access` (this file, line 62) accepts the *event*'s
    //    `community_id` (from the publishing tenant / Redis topic) but never
    //    compares it to the *receiving* connection's tenant. For channel-less
    //    (global) events the function short-circuits to `return matches`
    //    (line 89-91) — pass-through with no isolation check.
    //
    // Consequence: when a single pod hosts connections from multiple
    // communities (the rewrite's explicit design — stateless workers, any pod
    // serves any community), a same-pod ingest of a community-B global event
    // matches and delivers to a community-A connection whose subscription's
    // event-content predicates happen to match (e.g. a presence sub keyed on a
    // pubkey that exists in both communities, an `#p`-tagged membership
    // notification, or any wildcard global sub). That is the literal negation
    // of `Inv_NonInterference`.
    //
    // The two tests below pin the contract. The first documents the current
    // (broken) behavior so the gap is named in code; it MUST be deleted in the
    // same change that fixes the leak. The second is the regression guard —
    // it goes red on this revision (the relay delivers the cross-community
    // event) and turns green when the structural fix lands: connection-level
    // tenant binding (`ConnEntry { community: CommunityId, .. }`) plus a
    // tenant cross-check in `filter_fanout_by_access` such that a match where
    // `conn.community != event.community` is dropped.
    //
    // Routing: per Eva (lane partition, fb0d6a4ea handoff thread), the patch
    // is owned by Max — the same structural fix his reminder-fanout lane
    // already needs. This module is the spec for "closed."
    mod redteam {
        use std::collections::HashMap;
        use std::sync::atomic::AtomicU8;
        use std::sync::Arc;

        use buzz_core::kind::KIND_PRESENCE_UPDATE;
        use buzz_core::StoredEvent;
        use nostr::{EventBuilder, Keys, Kind};
        use tokio::sync::{mpsc, Mutex};
        use tokio_util::sync::CancellationToken;
        use uuid::Uuid;

        use crate::handlers::event::filter_fanout_by_access;
        use crate::state::AppState;

        async fn test_state() -> Arc<AppState> {
            super::fanout_access::test_state().await
        }

        fn register_conn(
            state: &AppState,
            community_id: buzz_core::tenant::CommunityId,
            pubkey: Option<Vec<u8>>,
        ) -> Uuid {
            let conn_id = Uuid::new_v4();
            let (tx, _rx) = mpsc::channel(1);
            let (ctrl_tx, _ctrl_rx) = mpsc::channel(1);
            state.conn_manager.register(
                conn_id,
                tx,
                ctrl_tx,
                tokio::sync::mpsc::channel(1).0,
                None,
                CancellationToken::new(),
                community_id,
                Arc::new(AtomicU8::new(0)),
                Arc::new(Mutex::new(HashMap::new())),
                3,
                crate::state::CommunityConnectionControl::new(
                    tokio_util::sync::CancellationToken::new(),
                ),
            );
            if let Some(pk) = pubkey {
                state.conn_manager.set_authenticated_pubkey(conn_id, pk);
            }
            conn_id
        }

        /// Regression gate for the Inv_NonInterference fix.
        ///
        /// This test asserts the CORRECT shape: when the receiving
        /// connection is bound to community A and the event is labelled
        /// community B, `filter_fanout_by_access` must drop the recipient.
        ///
        /// This regression failed on `fb0d6a4ea` (the red-team artifact;
        /// the leak was the failure). The structural fix it pins:
        ///
        ///   1. `ConnEntry` carries a `community: CommunityId` set when the
        ///      socket's host resolves at handshake.
        ///   2. `ConnectionManager` exposes
        ///      `community_for_conn(conn_id) -> Option<CommunityId>`.
        ///   3. `filter_fanout_by_access` (or a wrapper at the call sites)
        ///      drops any `(conn_id, sub_id)` where
        ///      `community_for_conn(conn_id) != Some(event_community)`.
        ///
        /// Turning this test green is the definition of "Attack 4 is
        /// closed" for the global-event seam.
        #[tokio::test]
        async fn channel_less_event_must_drop_recipient_in_different_community() {
            let state = test_state().await;

            // Same pubkey on two different community-bound sockets — the
            // multi-tenant pod case the rewrite must serve safely.
            let shared_pk = vec![7u8; 32];
            let community_a = buzz_core::tenant::CommunityId::from_uuid(Uuid::from_u128(0xAAAA));
            let community_b = buzz_core::tenant::CommunityId::from_uuid(Uuid::from_u128(0xBBBB));
            let a_socket = register_conn(&state, community_a, Some(shared_pk.clone()));

            let presence = EventBuilder::new(Kind::Custom(KIND_PRESENCE_UPDATE as u16), "online")
                .sign_with_keys(&Keys::generate())
                .expect("sign presence");
            let stored = StoredEvent::new(presence, None);

            let matches = vec![(a_socket, "presence".to_string())];
            let out = filter_fanout_by_access(&state, community_b, &stored, matches, None).await;

            // Correct behavior: A-socket dropped because its tenant != B.
            assert!(
                out.is_empty(),
                "Inv_NonInterference: a connection bound to community A \
                 must not receive a community-B event. Got: {out:?}"
            );
        }

        #[test]
        fn offline_mentioned_bots_selects_only_offline_bot_members() {
            use std::collections::{HashMap, HashSet};

            let alice = "aa".repeat(32);
            let bob = "bb".repeat(32);
            let human = "cc".repeat(32);

            // alice + bob are bot members; human is not a bot.
            let bots: HashSet<String> = [alice.clone(), bob.clone()].into_iter().collect();

            // alice is online (present), bob is offline (absent).
            let mut present: HashMap<String, String> = HashMap::new();
            present.insert(alice.clone(), "online".to_string());

            let mentioned = vec![alice.clone(), bob.clone(), human.clone()];
            let offline =
                crate::handlers::event::select_offline_mentioned_bots(&mentioned, &bots, &present);

            // Only bob: alice is online, human is not a bot member.
            assert_eq!(offline, vec![bob]);
        }

        #[test]
        fn offline_mentioned_bots_empty_when_all_online_or_non_bots() {
            use std::collections::{HashMap, HashSet};
            let alice = "aa".repeat(32);
            let bots: HashSet<String> = [alice.clone()].into_iter().collect();
            let mut present: HashMap<String, String> = HashMap::new();
            present.insert(alice.clone(), "away".to_string());
            // alice present (any status) => not flagged; unknown pubkey not a bot.
            let mentioned = vec![alice, "dd".repeat(32)];
            assert!(crate::handlers::event::select_offline_mentioned_bots(
                &mentioned, &bots, &present
            )
            .is_empty());
        }

        #[test]
        fn offline_mentioned_bots_dedupes_duplicate_mentions() {
            use std::collections::{HashMap, HashSet};
            let bob = "bb".repeat(32);
            let bots: HashSet<String> = [bob.clone()].into_iter().collect();
            let present: HashMap<String, String> = HashMap::new();
            let mentioned = vec![bob.clone(), bob.clone(), bob.clone()];
            let offline =
                crate::handlers::event::select_offline_mentioned_bots(&mentioned, &bots, &present);
            assert_eq!(offline, vec![bob]);
        }

        #[test]
        fn explicit_mention_tags_ignore_structural_p_only() {
            // Brad matrix: buildReplyTags-style structural author `p` alone → no notice candidates.
            let tags =
                nostr::Tags::from_list(vec![nostr::Tag::parse(["p", &"aa".repeat(32)]).unwrap()]);
            assert!(crate::handlers::event::explicit_mention_pubkeys_from_tags(&tags).is_empty());
        }

        #[test]
        fn explicit_mention_tags_collect_mention_kind_only() {
            let bot = "bb".repeat(32);
            let human = "cc".repeat(32);
            let tags = nostr::Tags::from_list(vec![
                // structural reply author p — must not count
                nostr::Tag::parse(["p", &"aa".repeat(32)]).unwrap(),
                // human p recipient — not a mention tag
                nostr::Tag::parse(["p", &human]).unwrap(),
                // explicit composer mentions
                nostr::Tag::custom(nostr::TagKind::Custom("mention".into()), [&bot]),
                nostr::Tag::custom(nostr::TagKind::Custom("mention".into()), [&human]),
            ]);
            let found = crate::handlers::event::explicit_mention_pubkeys_from_tags(&tags);
            assert_eq!(found, vec![bot, human]);
        }

        #[test]
        fn explicit_mention_tags_dedupe_and_skip_malformed() {
            let bot = "bb".repeat(32);
            let tags = nostr::Tags::from_list(vec![
                nostr::Tag::custom(nostr::TagKind::Custom("mention".into()), [&bot]),
                // duplicate
                nostr::Tag::custom(
                    nostr::TagKind::Custom("mention".into()),
                    [&bot.to_ascii_uppercase()],
                ),
                // empty content — custom with no values may omit content
                nostr::Tag::custom(
                    nostr::TagKind::Custom("mention".into()),
                    Vec::<String>::new(),
                ),
                // wrong kind still ignored
                nostr::Tag::parse(["p", &bot]).unwrap(),
            ]);
            let found = crate::handlers::event::explicit_mention_pubkeys_from_tags(&tags);
            assert_eq!(found, vec![bot]);
        }

        #[test]
        fn explicit_mention_from_sdk_style_tags_not_structural_p() {
            // Contract: intentional mentions carry parallel p+mention; structural
            // reply author is p-only and must not extract.
            let author = "aa".repeat(32);
            let offline_bot = "bb".repeat(32);
            let structural_only = nostr::Tags::from_list(vec![
                nostr::Tag::parse(["p", &author]).unwrap(),
                nostr::Tag::parse(["h", "00000000-0000-0000-0000-000000000001"]).unwrap(),
            ]);
            assert!(
                crate::handlers::event::explicit_mention_pubkeys_from_tags(&structural_only)
                    .is_empty()
            );

            let intentional = nostr::Tags::from_list(vec![
                nostr::Tag::parse(["p", &author]).unwrap(),
                nostr::Tag::parse(["h", "00000000-0000-0000-0000-000000000001"]).unwrap(),
                nostr::Tag::parse(["p", &offline_bot]).unwrap(),
                nostr::Tag::custom(
                    nostr::TagKind::Custom("mention".into()),
                    [&offline_bot],
                ),
            ]);
            assert_eq!(
                crate::handlers::event::explicit_mention_pubkeys_from_tags(&intentional),
                vec![offline_bot.clone()]
            );

            use std::collections::{HashMap, HashSet};
            let bots: HashSet<String> = [offline_bot.clone()].into_iter().collect();
            let present: HashMap<String, String> = HashMap::new();
            let mentioned =
                crate::handlers::event::explicit_mention_pubkeys_from_tags(&intentional);
            assert_eq!(
                crate::handlers::event::select_offline_mentioned_bots(
                    &mentioned, &bots, &present
                ),
                vec![offline_bot]
            );
        }

        #[test]
        fn offline_matrix_explicit_offline_bot_only() {
            use std::collections::{HashMap, HashSet};
            let online_bot = "aa".repeat(32);
            let offline_bot = "bb".repeat(32);
            let human = "cc".repeat(32);
            let bots: HashSet<String> = [online_bot.clone(), offline_bot.clone()]
                .into_iter()
                .collect();
            let mut present = HashMap::new();
            present.insert(online_bot.clone(), "online".to_string());

            // human p only → not selected (not bot)
            assert!(crate::handlers::event::select_offline_mentioned_bots(
                &[human.clone()],
                &bots,
                &present
            )
            .is_empty());

            // online agent → no notice
            assert!(crate::handlers::event::select_offline_mentioned_bots(
                &[online_bot.clone()],
                &bots,
                &present
            )
            .is_empty());

            // offline agent → exactly one
            assert_eq!(
                crate::handlers::event::select_offline_mentioned_bots(
                    &[offline_bot.clone()],
                    &bots,
                    &present
                ),
                vec![offline_bot.clone()]
            );

            // mix: only offline bot
            assert_eq!(
                crate::handlers::event::select_offline_mentioned_bots(
                    &[online_bot, offline_bot.clone(), human],
                    &bots,
                    &present
                ),
                vec![offline_bot]
            );
        }
    }

    // ── W2 (event barrier): expiry fired mid-flight blocks persistent EVENT ingest ──
    //
    // Arms `before_event_ingest` — the hook immediately before `acquire_effect()`
    // in the persistent EVENT path. Dispatches `handle_event` with a live gate,
    // waits for the hook to signal the handler reached the permit boundary,
    // fires the gate expiry (cancel), then releases the hook. The handler tries
    // `acquire_effect()` and gets `SessionExpired`, returns without calling
    // `ingest_event()` (no DB write, no fan-out).
    //
    // The mutation evidence proves the permit sits at the ingest boundary:
    //   A) Delete `before_event_ingest(...)` from event.rs → handler never
    //      stalls at the hook → cancel fires before acquire_effect (race).
    //      Without the hook the test is non-deterministic.
    //   B) Remove `acquire_effect()` from event.rs → handler calls `ingest_event`
    //      despite the cancel → DB write is attempted → `send_rx` gets OK(true)
    //      or a DB error response, NOT a "session expired" OK(false) → assertion panics.
    //   C) Swap the gate to off_mode → acquire_effect always succeeds after cancel
    //      → same as (B), assertion panics.
    //
    // This test also lives in `postgres_tests` (ignored, requiring real Postgres):
    // the durable DB assertion and publication-counter assertion are wired there.
    // See `postgres_tests::w2_event_ingest_barrier_expiry_mid_flight_blocks_persistence`
    // below for the full witness including the publication oracle.

    // ── postgres_tests: W2 durable + publication oracle ───────────────────────
    //
    // Selected by the `postgres-ci` nextest profile filter
    // (`test(/postgres_tests::/)`) which also passes `--run-ignored ignored-only`.
    // These tests require a real Postgres instance; the URL is resolved from
    // `state.config.database_url` (set by `DATABASE_URL` env var in CI, same
    // source `test_state()` uses — no hard-coded URL).
    mod postgres_tests {
        use buzz_db::Scope;

        /// An authenticated WebSocket connection for `keys` in `tenant`, and
        /// the receiver its OK frames land on.
        fn authed_conn(
            keys: &nostr::Keys,
            tenant: buzz_core::tenant::TenantContext,
            scopes: Vec<buzz_auth::Scope>,
        ) -> (
            std::sync::Arc<crate::connection::ConnectionState>,
            tokio::sync::mpsc::Receiver<axum::extract::ws::Message>,
        ) {
            use tokio::sync::mpsc;
            use tokio_util::sync::CancellationToken;
            let deadline = chrono::Utc::now() + chrono::Duration::hours(1);
            let cancel = CancellationToken::new();
            let (send_tx, send_rx) = mpsc::channel(8);
            let (ctrl_tx, _) = mpsc::channel(8);
            let (terminal_ctrl_tx, _) = mpsc::channel(1);
            let conn = std::sync::Arc::new(crate::connection::ConnectionState {
                refusal_budget: Default::default(),
                conn_id: uuid::Uuid::new_v4(),
                tenant,
                remote_addr: "127.0.0.1:1234".parse().unwrap(),
                auth_state: std::sync::Mutex::new(crate::connection::AuthState::Authenticated(
                    buzz_auth::AuthContext {
                        pubkey: keys.public_key(),
                        scopes,
                        channel_ids: None,
                        auth_method: buzz_auth::AuthMethod::Nip42,
                        agent_owner_pubkey: None,
                    },
                )),
                subscriptions: std::sync::Arc::new(tokio::sync::Mutex::new(
                    std::collections::HashMap::new(),
                )),
                send_tx,
                ctrl_tx,
                terminal_ctrl_tx,
                community_control: crate::state::CommunityConnectionControl::new(cancel.clone()),
                cancel: cancel.clone(),
                backpressure_count: std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0)),
                grace_limit: 3,
                nip_fi_assertion: None,
                session_deadline: Some(deadline),
                nip_fi_gate: crate::nip_fi_gate::SessionAdmissionGate::new(deadline, cancel),
            });
            (conn, send_rx)
        }

        /// Send `event` on a fresh connection for `keys` and return its OK frame.
        async fn ok_frame(
            state: &std::sync::Arc<crate::state::AppState>,
            tenant: &buzz_core::tenant::TenantContext,
            keys: &nostr::Keys,
            event: nostr::Event,
        ) -> String {
            ok_frame_scoped(state, tenant, keys, event, vec![]).await
        }

        /// [`ok_frame`] with explicit token scopes, so a stored kind gets past
        /// ingest's scope check to the restriction and fence checks.
        async fn ok_frame_scoped(
            state: &std::sync::Arc<crate::state::AppState>,
            tenant: &buzz_core::tenant::TenantContext,
            keys: &nostr::Keys,
            event: nostr::Event,
            scopes: Vec<buzz_auth::Scope>,
        ) -> String {
            let (conn, mut rx) = authed_conn(keys, tenant.clone(), scopes);
            super::super::handle_event(event, conn, std::sync::Arc::clone(state)).await;
            match rx
                .try_recv()
                .expect("handle_event must answer with an OK frame")
            {
                axum::extract::ws::Message::Text(t) => t.to_string(),
                other => panic!("expected a Text frame, got {other:?}"),
            }
        }

        /// Fresh community with an agent owned by a banned owner.
        async fn banned_owner_fixture() -> (
            std::sync::Arc<crate::state::AppState>,
            buzz_core::tenant::TenantContext,
            nostr::Keys,
            nostr::Keys,
        ) {
            let state = crate::state::tests::test_state().await;
            let host = format!("ws-ban-gate-{}.test", uuid::Uuid::new_v4().simple());
            let community = state
                .db
                .ensure_configured_community(Scope::Fleet, &host)
                .await
                .expect("ensure community")
                .id;
            let tenant = buzz_core::tenant::TenantContext::resolved(community, host);
            let (owner, agent) = (nostr::Keys::generate(), nostr::Keys::generate());
            for keys in [&owner, &agent] {
                state
                    .db
                    .ensure_user(Scope::Home(community), keys.public_key().as_bytes())
                    .await
                    .expect("ensure user");
            }
            state
                .db
                .set_agent_owner(
                    Scope::Home(community),
                    agent.public_key().as_bytes(),
                    owner.public_key().as_bytes(),
                )
                .await
                .expect("set agent owner");
            let owner_bytes = owner.public_key().to_bytes();
            state
                .db
                .ban_community_member(
                    Scope::Home(community),
                    &owner_bytes,
                    &owner_bytes,
                    None,
                    None,
                )
                .await
                .expect("ban owner");
            (state, tenant, owner, agent)
        }

        /// Ephemeral events return before ingest, so they carry their own ban
        /// gate: a banned sender's ephemeral event is refused.
        /// Mutation: drop the ephemeral/observer gate in `handle_event` → RED.
        #[tokio::test]
        #[ignore = "requires Postgres — runs in postgres-ci nextest lane"]
        async fn banned_sender_ephemeral_event_is_refused() {
            let (state, tenant, owner, _agent) = banned_owner_fixture().await;
            let ephemeral = nostr::EventBuilder::new(nostr::Kind::Custom(20_555), "typing")
                .sign_with_keys(&owner)
                .expect("sign ephemeral");
            let frame = ok_frame(&state, &tenant, &owner, ephemeral).await;
            assert!(
                frame.contains("false") && frame.contains("blocked: you are banned"),
                "banned sender's ephemeral event must be refused; got {frame}"
            );
        }

        /// Observer frames return before ingest too: one from a banned
        /// owner's agent is refused.
        /// Mutation: drop the ephemeral/observer gate in `handle_event` → RED.
        #[tokio::test]
        #[ignore = "requires Postgres — runs in postgres-ci nextest lane"]
        async fn banned_owners_agent_observer_frame_is_refused() {
            let (state, tenant, owner, agent) = banned_owner_fixture().await;
            // A well-formed telemetry frame, so only the ban gate can refuse it.
            let encrypted = super::encrypt_observer_payload(
                &agent,
                &owner.public_key(),
                &serde_json::json!({"type": "acp_read"}),
            )
            .expect("encrypt observer payload");
            let observer = nostr::EventBuilder::new(
                nostr::Kind::Custom(buzz_core::kind::KIND_AGENT_OBSERVER_FRAME as u16),
                encrypted,
            )
            .tags([
                nostr::Tag::parse(["p", &owner.public_key().to_hex()]).expect("p tag"),
                nostr::Tag::parse([super::OBSERVER_AGENT_TAG, &agent.public_key().to_hex()])
                    .expect("agent tag"),
                nostr::Tag::parse([super::OBSERVER_FRAME_TAG, super::OBSERVER_FRAME_TELEMETRY])
                    .expect("frame tag"),
            ])
            .sign_with_keys(&agent)
            .expect("sign observer frame");
            let frame = ok_frame(&state, &tenant, &agent, observer).await;
            assert!(
                frame.contains("false") && frame.contains("blocked: you are banned"),
                "banned owner's agent observer frame must be refused; got {frame}"
            );
        }

        /// Fresh community with one unrestricted user.
        async fn unrestricted_fixture() -> (
            std::sync::Arc<crate::state::AppState>,
            buzz_core::tenant::TenantContext,
            nostr::Keys,
        ) {
            let state = crate::state::tests::test_state().await;
            let host = format!("ws-cache-gate-{}.test", uuid::Uuid::new_v4().simple());
            let community = state
                .db
                .ensure_configured_community(Scope::Fleet, &host)
                .await
                .expect("ensure community")
                .id;
            let tenant = buzz_core::tenant::TenantContext::resolved(community, host);
            let user = nostr::Keys::generate();
            state
                .db
                .ensure_user(Scope::Home(community), user.public_key().as_bytes())
                .await
                .expect("ensure user");
            (state, tenant, user)
        }

        fn typing_event(keys: &nostr::Keys) -> nostr::Event {
            nostr::EventBuilder::new(nostr::Kind::Custom(20_555), "typing")
                .sign_with_keys(keys)
                .expect("sign ephemeral")
        }

        /// The ephemeral gate reads the cached restriction row: a cached ban
        /// refuses a sender Postgres has never restricted, and a cached
        /// timeout that has since expired admits (the verdict is taken now).
        /// Mutation: call the uncached `enforce_write_restriction` → RED.
        #[tokio::test]
        #[ignore = "requires Postgres — runs in postgres-ci nextest lane"]
        async fn ephemeral_gate_uses_cached_restriction_row() {
            let (state, tenant, user) = unrestricted_fixture().await;
            let key = (tenant.community(), user.public_key().to_bytes().to_vec());

            state.seed_restriction(
                key.clone(),
                buzz_db::moderation::RestrictionState {
                    banned: true,
                    own_banned: true,
                    muted_until: None,
                },
            );
            let frame = ok_frame(&state, &tenant, &user, typing_event(&user)).await;
            assert!(
                frame.contains("false") && frame.contains("blocked: you are banned"),
                "a cached ban must refuse the ephemeral event; got {frame}"
            );

            state.seed_restriction(
                key,
                buzz_db::moderation::RestrictionState {
                    banned: false,
                    own_banned: false,
                    muted_until: Some(chrono::Utc::now() - chrono::Duration::seconds(1)),
                },
            );
            let frame = ok_frame(&state, &tenant, &user, typing_event(&user)).await;
            assert!(
                frame.contains(",true,"),
                "a cached timeout that has expired must not refuse; got {frame}"
            );
        }

        /// The ephemeral community fence reads the cached serving state.
        /// Mutation: call the uncached `is_community_active` → RED.
        #[tokio::test]
        #[ignore = "requires Postgres — runs in postgres-ci nextest lane"]
        async fn ephemeral_fence_uses_cached_serving_state() {
            let (state, tenant, user) = unrestricted_fixture().await;
            state.community_active.seed(tenant.community(), false);
            let frame = ok_frame(&state, &tenant, &user, typing_event(&user)).await;
            assert!(
                frame.contains("false") && frame.contains("community writes are fenced"),
                "a cached fenced community must refuse the ephemeral event; got {frame}"
            );
        }

        /// A miss fills both caches from Postgres, so the next pulse skips it.
        #[tokio::test]
        #[ignore = "requires Postgres — runs in postgres-ci nextest lane"]
        async fn ephemeral_gates_fill_caches_on_miss() {
            let (state, tenant, user) = unrestricted_fixture().await;
            ok_frame(&state, &tenant, &user, typing_event(&user)).await;
            assert_eq!(
                state
                    .community_active
                    .entry(&tenant.community())
                    .map(|(active, _)| active),
                Some(true)
            );
            assert_eq!(
                state
                    .restriction_cache
                    .entry(&(tenant.community(), user.public_key().to_bytes().to_vec()))
                    .map(|(state, _)| state),
                Some(buzz_db::moderation::RestrictionState::default())
            );
        }

        fn text_note(keys: &nostr::Keys) -> nostr::Event {
            nostr::EventBuilder::new(nostr::Kind::TextNote, "stored")
                .sign_with_keys(keys)
                .expect("sign text note")
        }

        /// Stored writes read the restriction through the cache, and only
        /// while the entry is younger than 10 s: a cached ban on a sender
        /// Postgres has never restricted refuses a stored write while fresh
        /// and 9 s old, and the same row 10 s old is reread and admits it.
        /// The ages are literals, so the bound a pod that misses an
        /// invalidation serves stale rows for is pinned independently of
        /// `RESTRICTION_CACHE_MAX_AGE`.
        /// Mutation: make ingest read the restriction uncached, drop the
        /// max-age check, or raise `RESTRICTION_CACHE_MAX_AGE` above 10 s
        /// → RED.
        #[tokio::test]
        #[ignore = "requires Postgres — runs in postgres-ci nextest lane"]
        async fn stored_writes_honor_cached_ban_until_it_ages_out() {
            let (state, tenant, user) = unrestricted_fixture().await;
            let key = (tenant.community(), user.public_key().to_bytes().to_vec());
            let banned = buzz_db::moderation::RestrictionState {
                banned: true,
                own_banned: true,
                muted_until: None,
            };
            let scopes = buzz_auth::Scope::all_non_admin();

            state.seed_restriction(key.clone(), banned.clone());
            let frame =
                ok_frame_scoped(&state, &tenant, &user, text_note(&user), scopes.clone()).await;
            assert!(
                frame.contains("blocked: you are banned"),
                "a fresh cached ban must refuse a stored write; got {frame}"
            );

            let aged = |secs| {
                std::time::Instant::now()
                    .checked_sub(std::time::Duration::from_secs(secs))
                    .expect("instant in the past")
            };
            state
                .restriction_cache
                .seed_read_at(key.clone(), banned.clone(), aged(9));
            let frame =
                ok_frame_scoped(&state, &tenant, &user, text_note(&user), scopes.clone()).await;
            assert!(
                frame.contains("blocked: you are banned"),
                "a 9 s old cached ban must still refuse a stored write; got {frame}"
            );

            state.restriction_cache.seed_read_at(key, banned, aged(10));
            let frame = ok_frame_scoped(&state, &tenant, &user, text_note(&user), scopes).await;
            assert!(
                frame.contains(",true,"),
                "an aged-out cached ban must be reread from Postgres; got {frame}"
            );
        }

        /// Every persistent ingest is timed under its outcome, failures
        /// included, so a failing store cannot hide from the latency.
        /// Mutation: drop `record_event_processing` from the `Err` arm → RED.
        #[tokio::test(flavor = "current_thread")]
        #[ignore = "requires Postgres — runs in postgres-ci nextest lane"]
        async fn event_processing_is_timed_for_accepted_and_refused_ingest() {
            let (state, tenant, user) = unrestricted_fixture().await;
            let scopes = buzz_auth::Scope::all_non_admin();
            let recorder = metrics_util::debugging::DebuggingRecorder::new();
            let snapshotter = recorder.snapshotter();
            {
                let _guard = metrics::set_default_local_recorder(&recorder);
                let frame =
                    ok_frame_scoped(&state, &tenant, &user, text_note(&user), scopes.clone()).await;
                assert!(frame.contains(",true,"), "{frame}");
                state.seed_restriction(
                    (tenant.community(), user.public_key().to_bytes().to_vec()),
                    buzz_db::moderation::RestrictionState {
                        banned: true,
                        own_banned: true,
                        muted_until: None,
                    },
                );
                let frame = ok_frame_scoped(&state, &tenant, &user, text_note(&user), scopes).await;
                assert!(frame.contains("blocked: you are banned"), "{frame}");
            }
            let mut timed: Vec<(String, usize)> = snapshotter
                .snapshot()
                .into_vec()
                .into_iter()
                .filter(|(key, ..)| key.key().name() == "buzz_event_processing_seconds")
                .map(|(key, _, _, value)| {
                    let metrics_util::debugging::DebugValue::Histogram(samples) = value else {
                        panic!("buzz_event_processing_seconds must be a histogram");
                    };
                    let outcome = key
                        .key()
                        .labels()
                        .find(|l| l.key() == "outcome")
                        .map(|l| l.value().to_owned())
                        .unwrap_or_default();
                    (outcome, samples.len())
                })
                .collect();
            timed.sort();
            assert_eq!(timed, [("accepted".to_owned(), 1), ("auth".to_owned(), 1)]);
        }

        /// Stored writes skip the cached serving state: a cached "fenced"
        /// for a community Postgres says is active does not refuse them.
        /// Mutation: make ingest's fence call `is_community_active_cached` → RED.
        #[tokio::test]
        #[ignore = "requires Postgres — runs in postgres-ci nextest lane"]
        async fn stored_writes_ignore_cached_fence() {
            let (state, tenant, user) = unrestricted_fixture().await;
            state.community_active.seed(tenant.community(), false);
            let frame = ok_frame_scoped(
                &state,
                &tenant,
                &user,
                text_note(&user),
                buzz_auth::Scope::all_non_admin(),
            )
            .await;
            assert!(
                frame.contains(",true,"),
                "a stored write must read the serving state from Postgres; got {frame}"
            );
        }

        // W2 full witness: event-ingest barrier + durable absence + publication oracle.
        //
        // Extends the unit-level W2 barrier test with two Postgres-required assertions:
        //   1. Durable DB absence: the event row is NOT in the `events` table.
        //   2. Publication oracle: `before_event_publish` counter is 0, proving
        //      `dispatch_persistent_event_inner` (and thus `publish_event`) was never
        //      called — not a proxy, the real publication boundary.
        //
        // Mutation evidence:
        //   Remove `acquire_effect()` from event.rs → ingest_event is called →
        //   dispatch_persistent_event_inner runs → before_event_publish fires →
        //   publish_count = 1 → `assert_eq!(publish_count, 0)` panics.
        //   AND: the row IS in the DB → COUNT(*) = 1 → DB assertion panics.
        #[tokio::test]
        #[ignore = "requires Postgres — runs in postgres-ci nextest lane"]
        async fn w2_event_ingest_barrier_expiry_mid_flight_blocks_persistence() {
            use std::collections::HashMap;
            use std::sync::atomic::Ordering;
            use std::sync::Arc;
            use tokio::sync::mpsc;
            use tokio_util::sync::CancellationToken;
            use uuid::Uuid;

            let key = nostr::Keys::generate();
            let deadline = chrono::Utc::now() + chrono::Duration::hours(1);

            let cancel = CancellationToken::new();
            let gate = crate::nip_fi_gate::SessionAdmissionGate::new(deadline, cancel.clone());

            let community = buzz_core::tenant::CommunityId::from_uuid(Uuid::new_v4());

            let (send_tx, mut send_rx) = mpsc::channel::<axum::extract::ws::Message>(8);
            let (ctrl_tx, _ctrl_rx) = mpsc::channel::<axum::extract::ws::Message>(8);
            let (terminal_ctrl_tx, _terminal_ctrl_rx) =
                mpsc::channel::<axum::extract::ws::Message>(1);

            let conn = Arc::new(crate::connection::ConnectionState {
                refusal_budget: Default::default(),
                conn_id: Uuid::new_v4(),
                tenant: buzz_core::tenant::TenantContext::resolved(
                    community,
                    "test.local".to_string(),
                ),
                remote_addr: "127.0.0.1:1234".parse().unwrap(),
                auth_state: std::sync::Mutex::new(crate::connection::AuthState::Authenticated(
                    buzz_auth::AuthContext {
                        pubkey: key.public_key(),
                        scopes: vec![],
                        channel_ids: None,
                        auth_method: buzz_auth::AuthMethod::Nip42,
                        agent_owner_pubkey: None,
                    },
                )),
                subscriptions: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
                send_tx,
                ctrl_tx,
                terminal_ctrl_tx,
                cancel: cancel.clone(),
                backpressure_count: Arc::new(std::sync::atomic::AtomicU8::new(0)),
                grace_limit: 3,
                nip_fi_assertion: None,
                session_deadline: Some(deadline),
                nip_fi_gate: gate,
                community_control: crate::state::CommunityConnectionControl::new(cancel.clone()),
            });

            // Kind:1 TextNote with no #h tag — no DB calls before before_event_ingest.
            let event = nostr::EventBuilder::new(nostr::Kind::TextNote, "w2 postgres barrier test")
                .sign_with_keys(&key)
                .unwrap();
            let event_id_bytes = event.id.to_bytes();

            let state = crate::state::tests::test_state().await;

            // Register the publication counter BEFORE arming the hook, so any
            // concurrent dispatch for this community is also counted.
            let publish_count =
                crate::nip_fi_test_hooks::event_publish_counter::register(community);

            // Arm the barrier at the persistent EVENT seam.
            let (arrived_rx, release) = crate::nip_fi_test_hooks::event_ingest_hook::arm(community);

            let conn2 = Arc::clone(&conn);
            let state2 = Arc::clone(&state);
            let handle = tokio::spawn(async move {
                super::super::handle_event(event, conn2, state2).await;
            });

            // Wait for the handler to reach before_event_ingest.
            tokio::time::timeout(std::time::Duration::from_secs(5), arrived_rx)
                .await
                .expect("W2: handler must reach before_event_ingest within 5s")
                .expect("arrived channel closed");

            // Fire expiry: cancel so acquire_effect returns SessionExpired.
            cancel.cancel();

            // Release — handler resumes, calls acquire_effect(), gets SessionExpired.
            release.notify_one();

            tokio::time::timeout(std::time::Duration::from_secs(5), handle)
                .await
                .expect("W2: handle_event must return within 5s")
                .expect("handle_event task must not panic");

            // ── Frame assertions ───────────────────────────────────────────────────
            let frame = send_rx
                .try_recv()
                .expect("W2: an 'authorization denied' OK(false) must be sent on gate denial");
            match frame {
                axum::extract::ws::Message::Text(t) => {
                    assert!(
                        t.contains("authorization denied"),
                        "W2: frame must contain 'authorization denied'; got: {t}"
                    );
                    assert!(t.contains("false"), "W2: frame must be OK(false); got: {t}");
                }
                other => panic!("W2: expected Text frame, got {other:?}"),
            }
            assert!(
                send_rx.try_recv().is_err(),
                "W2: no additional frames must be sent after session-expired denial"
            );

            // ── Publication oracle: real publication boundary ──────────────────────
            //
            // `before_event_publish` fires immediately before `publish_event` in
            // `dispatch_persistent_event_inner`. Zero calls proves `publish_event`
            // was never reached — not a proxy, the actual publication boundary.
            //
            // Mutation evidence:
            //   Remove `acquire_effect()` → dispatch_persistent_event_inner runs →
            //   before_event_publish fires → publish_count = 1 → assertion panics.
            let publish_attempts = publish_count.load(Ordering::Relaxed);
            crate::nip_fi_test_hooks::event_publish_counter::deregister(community);
            assert_eq!(
                publish_attempts, 0,
                "W2: publish_event must NOT be called — \
                 dispatch_persistent_event_inner must not have been reached \
                 when acquire_effect returns SessionExpired; \
                 got {publish_attempts} publish attempt(s)"
            );

            // ── Durable DB assertion ───────────────────────────────────────────────
            //
            // Requires real Postgres. Confirms the event row is absent from `events`.
            // Connects to the same database `test_state()` built its pool from
            // (`state.config.database_url` ← `DATABASE_URL` env var in CI).
            //
            // Mutation evidence:
            //   Remove `acquire_effect()` → ingest_event is attempted → with a real DB,
            //   the row IS inserted → COUNT(*) = 1 → assertion panics.
            let pool = sqlx::PgPool::connect(&state.config.database_url)
                .await
                .expect("W2: Postgres must be reachable at state.config.database_url");
            let event_id_hex = hex::encode(event_id_bytes);
            let row_count: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM events WHERE id = decode($1, 'hex')")
                    .bind(&event_id_hex)
                    .fetch_one(&pool)
                    .await
                    .expect("W2: event row count query");

            assert_eq!(
                row_count, 0,
                "W2: event row must NOT be in the DB — \
                 ingest_event must not have been called when acquire_effect returns SessionExpired; \
                 found {row_count} row(s)"
            );
        }

        // ── P1-b: agent-observer EVENT gate — barrier expiry blocks fan-out + ack ─────
        //
        // Arms `before_observer_event` — the hook immediately before `acquire_effect()`
        // in the `KIND_AGENT_OBSERVER_FRAME` branch of `handle_event`. Dispatches
        // `handle_event` with a valid NIP-44-encrypted agent telemetry event and the
        // authenticated session's `agent_owner_pubkey` set to the event's owner (fast
        // path: skips DB ownership lookup). Waits for the hook, fires expiry, then
        // releases. The handler must return OK(false, "restricted: authorization denied").
        //
        // With the permit REMOVED, the handler proceeds into `handle_agent_observer_event`:
        // owner fast-path succeeds → rate limit passes → `mark_local_event` + `publish_event`
        // + `fan_out_event_to_local_subscribers` + `conn.send(OK(true, ""))` are reached.
        // The OK(true) response differs from the expected "authorization denied" → assertion panics.
        // This proves the permit gate blocked at the real fan-out + ack seam.
        //
        // Hook location: `handlers/event.rs`, immediately before `acquire_effect()`
        // in the KIND_AGENT_OBSERVER_FRAME branch.
        //
        // Mutation evidence:
        //   A) Delete `#[cfg(test)] before_observer_event(...)` from event.rs →
        //      hook never fires → `arrived_rx` times out → test panics.
        //   B) Remove `acquire_effect()` from the observer branch →
        //      handler proceeds to fan-out → OK(true, "") sent →
        //      `t.contains("authorization denied")` assertion panics.
        //   C) Change gate to `off_mode` → `acquire_effect()` always succeeds →
        //      same as (B).
        #[tokio::test]
        #[ignore = "requires Postgres: the observer write gate reads restriction state"]
        async fn p1b_agent_observer_event_barrier_expiry_blocks_fanout_and_ack() {
            use crate::handlers::event::handle_event;
            use buzz_core::kind::KIND_AGENT_OBSERVER_FRAME;
            use buzz_core::observer::{
                encrypt_observer_payload, OBSERVER_AGENT_TAG, OBSERVER_FRAME_TAG,
                OBSERVER_FRAME_TELEMETRY,
            };
            use nostr::{EventBuilder, Keys, Kind, Tag};
            use std::collections::HashMap;
            use std::sync::Arc;
            use tokio::sync::mpsc;
            use tokio_util::sync::CancellationToken;
            use uuid::Uuid;

            // agent sends, owner receives — agent is the conn's authenticating key.
            let agent_keys = Keys::generate();
            let owner_keys = Keys::generate();
            let deadline = chrono::Utc::now() + chrono::Duration::hours(1);

            let cancel = CancellationToken::new();
            let gate = crate::nip_fi_gate::SessionAdmissionGate::new(deadline, cancel.clone());

            // Distinct community to avoid hook interference with other tests.
            let community =
                buzz_core::tenant::CommunityId::from_uuid(Uuid::from_u128(0x0000_0001_1B00_0000));

            let (send_tx, mut send_rx) = mpsc::channel::<axum::extract::ws::Message>(8);
            let (ctrl_tx, _ctrl_rx) = mpsc::channel::<axum::extract::ws::Message>(8);
            let (terminal_ctrl_tx, _terminal_ctrl_rx) =
                mpsc::channel::<axum::extract::ws::Message>(1);

            let conn = Arc::new(crate::connection::ConnectionState {
                refusal_budget: Default::default(),
                conn_id: Uuid::new_v4(),
                tenant: buzz_core::tenant::TenantContext::resolved(
                    community,
                    "test.local".to_string(),
                ),
                remote_addr: "127.0.0.1:1234".parse().unwrap(),
                auth_state: std::sync::Mutex::new(crate::connection::AuthState::Authenticated(
                    buzz_auth::AuthContext {
                        pubkey: agent_keys.public_key(),
                        scopes: vec![],
                        channel_ids: None,
                        auth_method: buzz_auth::AuthMethod::Nip42,
                        // Fast path: session owner matches the event's target owner,
                        // so `handle_agent_observer_event` skips the DB ownership lookup.
                        agent_owner_pubkey: Some(owner_keys.public_key()),
                    },
                )),
                subscriptions: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
                send_tx,
                ctrl_tx,
                terminal_ctrl_tx,
                cancel: cancel.clone(),
                backpressure_count: Arc::new(std::sync::atomic::AtomicU8::new(0)),
                grace_limit: 3,
                nip_fi_assertion: None,
                session_deadline: Some(deadline),
                nip_fi_gate: gate,
                community_control: crate::state::CommunityConnectionControl::new(cancel.clone()),
            });

            // Build a valid KIND_AGENT_OBSERVER_FRAME telemetry event:
            //   - content: NIP-44 encrypted (passes content_looks_like_nip44 length check)
            //   - tags: p = owner, agent = agent, frame = "telemetry"
            //   - signed by agent key (event.pubkey == agent, recipient != agent → Telemetry)
            // Without the permit, the handler reaches mark_local_event + publish + fanout + OK(true).
            let encrypted = encrypt_observer_payload(
                &agent_keys,
                &owner_keys.public_key(),
                &serde_json::json!({"type": "p1b_barrier_test"}),
            )
            .expect("P1-b: encrypt observer payload");

            let event =
                EventBuilder::new(Kind::Custom(KIND_AGENT_OBSERVER_FRAME as u16), encrypted)
                    .tags([
                        Tag::parse(["p", &owner_keys.public_key().to_hex()]).expect("p tag"),
                        Tag::parse([OBSERVER_AGENT_TAG, &agent_keys.public_key().to_hex()])
                            .expect("agent tag"),
                        Tag::parse([OBSERVER_FRAME_TAG, OBSERVER_FRAME_TELEMETRY])
                            .expect("frame tag"),
                    ])
                    .sign_with_keys(&agent_keys)
                    .unwrap();

            let state = crate::state::tests::test_state().await;

            // Arm the barrier: fires when handle_event reaches before_observer_event.
            let (arrived_rx, release) =
                crate::nip_fi_test_hooks::observer_event_hook::arm(community);

            let conn2 = Arc::clone(&conn);
            let state2 = Arc::clone(&state);
            let handle = tokio::spawn(async move { handle_event(event, conn2, state2).await });

            // Wait for the handler to reach the permit boundary.
            tokio::time::timeout(std::time::Duration::from_secs(5), arrived_rx)
                .await
                .expect("P1-b: handler must reach before_observer_event within 5s")
                .expect("arrived channel closed");

            // Fire expiry.
            cancel.cancel();

            // Release — handler tries acquire_effect(), gets SessionExpired.
            release.notify_one();

            tokio::time::timeout(std::time::Duration::from_secs(5), handle)
                .await
                .expect("P1-b: handle_event must return within 5s after hook release")
                .expect("handle_event task must not panic");

            // An OK(false, "restricted: authorization denied") frame must have been sent.
            // Mutation-red (remove acquire_effect): handler reaches fan-out → OK(true, "") →
            // `t.contains("authorization denied")` fails → test panics.
            let frame = send_rx
                .try_recv()
                .expect("P1-b: handler must send OK(false) on expired gate");
            match frame {
                axum::extract::ws::Message::Text(t) => {
                    assert!(
                        t.contains("authorization denied"),
                        "P1-b: OK frame must contain 'authorization denied'; got: {t}"
                    );
                    assert!(
                        t.contains("false"),
                        "P1-b: OK frame must be OK(false); got: {t}"
                    );
                }
                other => panic!("P1-b: expected Text OK frame, got {other:?}"),
            }
        }

        /// Regression guard: the `EventCreated` audit entry must record the
        /// caller-resolved *actor*, not the stored event's claimed author. For
        /// relay-signed events (workflow posts, side-effect emits) the event
        /// author is the relay key, while the actor is the human who triggered
        /// the action — deriving the audit actor from `event.pubkey` would erase
        /// that human from the trail. This test signs the event with one key and
        /// passes a *different* actor hex, then asserts `audit_log.actor_pubkey`
        /// is the actor, not the signer.
        #[tokio::test]
        #[ignore = "requires Postgres and Redis — runs in postgres-ci nextest lane"]
        async fn audit_records_caller_actor_not_relay_signer_for_relay_signed_event() {
            use buzz_core::event::StoredEvent;
            use buzz_core::kind::KIND_PRESENCE_UPDATE;
            use buzz_core::tenant::{CommunityId, TenantContext};
            use nostr::{EventBuilder, Keys, Kind};
            use uuid::Uuid;

            let Some((state, audit_shutdown, pool)) = super::fanout_access::audit_state().await
            else {
                eprintln!("skipping audit-actor provenance test: Postgres/Redis unavailable");
                return;
            };

            // Seed a community so the audit_log FK is satisfiable.
            let community_uuid = Uuid::new_v4();
            let host = format!("audit-actor-test-{}.example", community_uuid.simple());
            sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
                .bind(community_uuid)
                .bind(&host)
                .execute(&pool)
                .await
                .expect("seed community");
            let tenant = TenantContext::resolved(CommunityId::from_uuid(community_uuid), host);

            // Relay-signed event tagged buzz:workflow so workflow triggering is
            // skipped; the signer is the RELAY key, distinct from the actor.
            let signer = &state.relay_keypair;
            let actor = Keys::generate();
            let actor_hex = actor.public_key().to_hex();
            assert_ne!(
                signer.public_key().to_hex(),
                actor_hex,
                "test precondition: relay signer must differ from actor"
            );
            let event = EventBuilder::new(Kind::from(KIND_PRESENCE_UPDATE as u16), "online")
                .tags([nostr::Tag::parse(["buzz:workflow", "true"]).expect("workflow tag")])
                .sign_with_keys(signer)
                .expect("sign relay event");
            let event_id_hex = event.id.to_hex();
            let stored = StoredEvent::new(event, None);

            super::super::dispatch_persistent_event_inner(
                &tenant,
                &state,
                &stored,
                KIND_PRESENCE_UPDATE,
                &actor_hex,
                true,
                None,
            )
            .await;

            // Flush the audit worker so the row is committed before we read it.
            audit_shutdown
                .drain(std::time::Duration::from_secs(5))
                .await;

            let actor_bytes: Vec<u8> = sqlx::query_scalar(
                "SELECT actor_pubkey FROM audit_log \
                 WHERE community_id = $1 AND object_id = $2",
            )
            .bind(community_uuid)
            .bind(&event_id_hex)
            .fetch_one(&pool)
            .await
            .expect("audit row written");

            assert_eq!(
                actor_bytes,
                actor.public_key().to_bytes().to_vec(),
                "audit must record the caller-supplied actor"
            );
            assert_ne!(
                actor_bytes,
                signer.public_key().to_bytes().to_vec(),
                "audit must NOT record the relay signer as the actor"
            );
        }

        /// Integrated isolation: a community resolved from the request's
        /// `TenantContext` at relay ingest lands in *that* community's audit
        /// chain and nothing else. This is the conformance `audit_log` row's
        /// "one chain per community" obligation proven through the *relay* path
        /// (`dispatch_persistent_event`), not just the direct `AuditService::log`
        /// call that `buzz_audit::service::tests::chains_are_independent_per_community`
        /// covers — it pins that the host→`TenantContext`→chain wiring keeps
        /// tenants isolated end-to-end. No WS-AUTH in the loop, so it is not
        /// blocked on the NIP-42 work: it drives the dispatch fn directly with
        /// two explicit tenants.
        #[tokio::test]
        #[ignore = "requires Postgres and Redis — runs in postgres-ci nextest lane"]
        async fn audit_chain_is_isolated_per_tenant_through_relay_ingest() {
            use buzz_audit::AuditService;
            use buzz_core::event::StoredEvent;
            use buzz_core::kind::KIND_PRESENCE_UPDATE;
            use buzz_core::tenant::{CommunityId, TenantContext};
            use nostr::{EventBuilder, Keys, Kind};
            use uuid::Uuid;

            let Some((state, audit_shutdown, pool)) = super::fanout_access::audit_state().await
            else {
                eprintln!("skipping audit isolation test: Postgres/Redis unavailable");
                return;
            };

            // Two communities on the same relay process / same Postgres.
            let mut tenants = Vec::new();
            for label in ["a", "b"] {
                let id = Uuid::new_v4();
                let host = format!("audit-iso-{label}-{}.example", id.simple());
                sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
                    .bind(id)
                    .bind(&host)
                    .execute(&pool)
                    .await
                    .expect("seed community");
                tenants.push((
                    id,
                    TenantContext::resolved(CommunityId::from_uuid(id), host),
                ));
            }
            let (a_id, tenant_a) = &tenants[0];
            let (b_id, tenant_b) = &tenants[1];

            // Ingest one event under each tenant. Each event is signed by an
            // arbitrary actor; the audit community comes from the *tenant*, not
            // the event — that is the property under test. The two events carry
            // distinct content so they get distinct ids: that is what makes the
            // cross-leak assertions below non-trivial (each id must appear only
            // in its own community's chain).
            let actor = Keys::generate();
            let actor_hex = actor.public_key().to_hex();
            let ingest = |tenant: &TenantContext, content: &str| {
                let event = EventBuilder::new(Kind::from(KIND_PRESENCE_UPDATE as u16), content)
                    .sign_with_keys(&actor)
                    .expect("sign event");
                let object_id = event.id.to_hex();
                let stored = StoredEvent::new(event, None);
                (object_id, stored, tenant.clone())
            };
            let (a_object, a_stored, ta) = ingest(tenant_a, "online-a");
            let (b_object, b_stored, tb) = ingest(tenant_b, "online-b");
            assert_ne!(
                a_object, b_object,
                "test precondition: the two events must have distinct ids"
            );

            super::super::dispatch_persistent_event_inner(
                &ta,
                &state,
                &a_stored,
                KIND_PRESENCE_UPDATE,
                &actor_hex,
                true,
                None,
            )
            .await;
            super::super::dispatch_persistent_event_inner(
                &tb,
                &state,
                &b_stored,
                KIND_PRESENCE_UPDATE,
                &actor_hex,
                true,
                None,
            )
            .await;

            audit_shutdown
                .drain(std::time::Duration::from_secs(5))
                .await;

            // Read each chain back through the operator-internal API.
            let svc = AuditService::new(buzz_db::AuditLog::from_pool(pool.clone()));
            let a_rows = svc
                .get_entries(CommunityId::from_uuid(*a_id), 1, 1000)
                .await
                .expect("read A chain");
            let b_rows = svc
                .get_entries(CommunityId::from_uuid(*b_id), 1, 1000)
                .await
                .expect("read B chain");

            // A's chain contains A's event and never B's; reverse holds too.
            assert!(
                a_rows.iter().all(|e| e.community_id == *a_id),
                "A read leaked another community's rows"
            );
            assert!(
                a_rows
                    .iter()
                    .any(|e| e.object_id.as_deref() == Some(a_object.as_str())),
                "A's ingested event is missing from A's chain"
            );
            assert!(
                !a_rows
                    .iter()
                    .any(|e| e.object_id.as_deref() == Some(b_object.as_str())),
                "B's event id appeared in A's audit chain — tenant isolation broken"
            );
            assert!(
                b_rows.iter().all(|e| e.community_id == *b_id),
                "B read leaked another community's rows"
            );
            assert!(
                !b_rows
                    .iter()
                    .any(|e| e.object_id.as_deref() == Some(a_object.as_str())),
                "A's event id appeared in B's audit chain — tenant isolation broken"
            );

            // Each chain verifies independently over its own range.
            let a_max = a_rows.iter().map(|e| e.seq).max().expect("A has entries");
            let b_max = b_rows.iter().map(|e| e.seq).max().expect("B has entries");
            assert!(
                svc.verify_chain(CommunityId::from_uuid(*a_id), 1, a_max)
                    .await
                    .expect("verify A"),
                "A's chain must verify independently"
            );
            assert!(
                svc.verify_chain(CommunityId::from_uuid(*b_id), 1, b_max)
                    .await
                    .expect("verify B"),
                "B's chain must verify independently"
            );
        }
    }
}
