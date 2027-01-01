//! REQ handler — subscribe, deliver historical events, then EOSE.

mod channel_name;

use std::collections::HashSet;
use std::sync::Arc;

use tracing::{debug, warn};

use buzz_core::filter::filters_match;
use buzz_core::kind::{
    is_unshared_gated_event, AUTHOR_ONLY_KINDS, KIND_AGENT_ENGRAM, KIND_AGENT_OBSERVER_FRAME,
    KIND_HUDDLE_LIVENESS, P_GATED_KINDS, RESULT_GATED_KINDS, SHARED_GATED_KINDS,
};
use buzz_core::tenant::TenantContext;
use buzz_db::EventQuery;
use buzz_pubsub::EventTopic;
use hex;
use nostr::Filter;

use buzz_auth::Scope;

use crate::connection::{AuthState, ConnectionState};
use crate::protocol::RelayMessage;
use crate::state::AppState;
use crate::subscription::SubscriptionScope;

pub(crate) const MAX_SUBSCRIPTIONS: usize = 1024;

/// Maximum aggregate number of explicit `#h` values accepted in one REQ,
/// COUNT, HTTP `/query`, or HTTP `/count` request.
///
/// Cache-missed channels are confirmed in one membership query, so the DB cost
/// does not grow with the count. A live WS subscription still gives each
/// authorized channel a fan-out index entry and a Redis topic retain; the
/// reader's real membership bounds that part.
pub(crate) const MAX_EXPLICIT_CHANNEL_VALUES: usize = 2048;

/// Maximum huddle sessions one liveness REQ looks up. Each linked session
/// costs a sequential mesh-directory lookup.
const MAX_HUDDLE_LIVENESS_SESSIONS: usize = 128;

/// Maximum `query_events` calls in flight per multi-filter REQ / bridge query.
///
/// NIP-01 gives each filter its own DB query (OR semantics — see the comment at
/// the historical-delivery loop). Those queries are independent reads, so they
/// may overlap; this bound keeps one request from monopolising the Postgres
/// pool. Post-processing stays strictly in filter order (`buffered`, not
/// `buffer_unordered`), so dedupe/trace/error semantics are unchanged.
pub(crate) const FILTER_QUERY_CONCURRENCY: usize = 4;

// Guard: keep the bound a small fraction of any sane Postgres pool size.
// Raising it past this range requires re-running the relay bench and
// reconsidering pool contention (see docs above). Compile-time — violating
// the range fails the build.
const _: () = assert!(FILTER_QUERY_CONCURRENCY >= 2 && FILTER_QUERY_CONCURRENCY <= 8);

/// Admit a `REQ` and handle it inline. The read loop admits before it spawns
/// the handler, so arrival order decides ownership; this is the same path for
/// callers that run the handler in place.
#[cfg(test)]
pub async fn handle_req(
    sub_id: String,
    filters: Vec<Filter>,
    before_ids: Vec<Option<Vec<u8>>>,
    conn: Arc<ConnectionState>,
    state: Arc<AppState>,
) {
    let Ok(owner) = super::close::admit(&sub_id, &conn).await else {
        return;
    };
    handle_admitted_req(sub_id, owner, filters, before_ids, conn, state).await;
}

/// Handle a REQ message: register the subscription, deliver historical events, then send EOSE.
///
/// The REQ was admitted by `close::admit` with `owner`. Every exit before
/// the claim refuses through `close_if_owner`, so a request that a newer
/// same-ID `REQ` or a `CLOSE` superseded during its access checks sends
/// nothing and registers nothing.
pub async fn handle_admitted_req(
    sub_id: String,
    owner: u64,
    filters: Vec<Filter>,
    before_ids: Vec<Option<Vec<u8>>>,
    conn: Arc<ConnectionState>,
    state: Arc<AppState>,
) {
    let mut access = crate::access::ReadLog::req(&conn, &sub_id, &filters);
    let (conn_id, pubkey, token_channel_ids, authority_only) = {
        match conn.auth_state_snapshot() {
            AuthState::Authenticated(ctx) => {
                // A key admitted only as a named authority holds no scope; its
                // reads are narrowed to its grants below.
                if !ctx.scopes.is_empty()
                    && !ctx.scopes.contains(&Scope::MessagesRead)
                    && !crate::api::relay_members::is_authority_only(&ctx.scopes)
                {
                    super::close::refuse_if_owner_with_notice(
                        &sub_id,
                        owner,
                        "restricted: insufficient scope",
                        "restricted: insufficient scope",
                        &conn,
                        &state,
                    )
                    .await;
                    access.deny("insufficient_scope");
                    return;
                }

                (
                    conn.conn_id,
                    ctx.pubkey.to_bytes(),
                    ctx.channel_ids.clone(),
                    crate::api::relay_members::is_authority_only(&ctx.scopes),
                )
            }
            _ => {
                super::close::refuse_if_owner_with_notice(
                    &sub_id,
                    owner,
                    "auth-required: authenticate before subscribing",
                    "auth-required: not authenticated",
                    &conn,
                    &state,
                )
                .await;
                access.deny("auth_required");
                return;
            }
        }
    };
    // A key admitted only as a channel's named membership authority (NIP-MA)
    // reads that channel's metadata, member list, pending requests and its own
    // decisions, through the grants below, and nothing else: any other kind is
    // refused as to any non-member.
    if authority_only
        && !filters
            .iter()
            .all(super::membership_authority::authority_only_may_read_filter)
    {
        super::close::refuse_if_owner_with_notice(
            &sub_id,
            owner,
            super::membership_authority::AUTHORITY_READS_PLAIN_ONLY,
            super::membership_authority::AUTHORITY_READS_PLAIN_ONLY,
            &conn,
            &state,
        )
        .await;
        access.deny("not_relay_member");
        return;
    }

    // A listed-name lookup checks visibility and token scope in the point
    // read itself. Don't first enumerate every channel visible to the user.
    if filters.iter().any(buzz_core::channel_lookup::has_marker) {
        channel_name::handle(
            &sub_id,
            owner,
            &filters,
            token_channel_ids.as_deref(),
            &conn,
            &state,
            &mut access,
        )
        .await;
        return;
    }
    let pubkey_bytes = pubkey.to_vec();

    // A live mention subscription (see `crate::addressed`): validate it and
    // match on the filter without its opt-in marker, which events do not carry.
    let (filters, addressed) = if crate::addressed::any_marker(&filters) {
        let refusal = if state.config.live_mentions_enabled {
            crate::addressed::parse_req(&filters)
        } else {
            Err(crate::addressed::NOT_ENABLED.to_string())
        };
        match refusal {
            Ok(filter) => (
                vec![crate::addressed::clamp_history_limit(
                    filter,
                    state.config.send_buffer_size,
                )],
                true,
            ),
            Err(reason) => {
                super::close::close_if_owner(&sub_id, owner, Some(&reason), &conn, &state).await;
                access.deny("invalid_live_mentions");
                return;
            }
        }
    } else {
        (filters, false)
    };

    let channel_id = extract_channel_id_from_filters(&filters);
    let requested_channel_ids = match extract_channel_ids_from_filters_limited(&filters) {
        Ok(ids) => ids,
        Err(()) => {
            super::close::close_if_owner(
                &sub_id,
                owner,
                Some("restricted: too many explicit channels"),
                &conn,
                &state,
            )
            .await;
            access.deny("too_many_channels");
            return;
        }
    };

    // Every distinct channel a filter names, including group-state `#d`, is
    // confirmed below. `#h` is bounded above; past the same limit, `#d`
    // names are left out of confirmation and live routing rather than
    // refused, as before `#d` routed live.
    let (named_channels, live_names) =
        super::system_channels::channels_named_by_filters(&filters, MAX_EXPLICIT_CHANNEL_VALUES);

    let (mut accessible_channels, cached_access) = if filters_are_nip43_membership_only(&filters) {
        metrics::counter!("buzz_req_global_access_resolution_skips_total", "kind" => "13534")
            .increment(1);
        (Vec::new(), crate::state::ChannelAccess::default())
    } else {
        match state
            .get_channel_access_cached(conn.tenant.community(), &pubkey_bytes)
            .await
        {
            Ok(mut access) => (std::mem::take(&mut access.implicit), access),
            Err(e) => {
                warn!(conn_id = %conn_id, error_kind = %e.kind(), "Failed to get accessible channels");
                super::close::close_if_owner(
                    &sub_id,
                    owner,
                    Some(DATABASE_ERROR_CLOSED),
                    &conn,
                    &state,
                )
                .await;
                access.error("database_error");
                return;
            }
        }
    };
    if let Some(allowed) = token_channel_ids.as_deref() {
        accessible_channels.retain(|channel_id| allowed.contains(channel_id));
    }
    // Named-only channels (system, and types added later) are outside
    // `accessible_channels`. A filter that names one adds it to its own scope
    // only (see `system_channels`).
    let mut named_only = match super::system_channels::readable_named_only_channels_for_filters(
        &state,
        conn.tenant.community(),
        &pubkey_bytes,
        &filters,
        &accessible_channels,
        &cached_access,
        token_channel_ids.as_deref(),
    )
    .await
    {
        Ok(ids) => ids,
        Err(e) => {
            warn!(conn_id = %conn_id, error_kind = %e.kind(), "Failed to get readable named-only channels");
            super::close::close_if_owner(
                &sub_id,
                owner,
                Some(DATABASE_ERROR_CLOSED),
                &conn,
                &state,
            )
            .await;
            access.error("database_error");
            return;
        }
    };

    // Build the conformance `AbstractState` once at request entry. The
    // `Option` only goes `None` on malformed pubkey bytes (already a
    // separate failure path elsewhere); on the hot read path this is
    // always `Some` and shared by every emit below.
    let trace_state = buzz_core::PublicKey::from_slice(&pubkey_bytes)
        .ok()
        .map(|pk| crate::conformance::state_for_request(&conn.tenant, &pk));

    // Confirm channel access up front so the repaired `accessible_channels`
    // vector reaches every downstream consumer: the NIP-50 search branch
    // below, subscription registration, historical delivery, and COUNT. A
    // cache-negative may be a stale miss on a non-writer pod (member just added
    // on the pod that processed the write, before the 10s TTL expires or the
    // cross-pod invalidation lands), so on a miss we confirm uncached against
    // the DB; a verified positive repairs the vector request-locally (see
    // `confirm_requested_channel_access`). Running this ahead of the search branch
    // is what fixes the search false-miss: a `#h=<just-added>` search would
    // otherwise be scoped against the stale vector and return empty.
    //
    // Confirm every channel any filter names (`#h`, or `#d` on group-state
    // kinds), not only the all-`#h` set: each filter's history and live
    // scope come from its own names, and a live scope is fixed at
    // registration, so a stale miss would last until the client resubscribes.
    if !named_channels.is_empty() {
        let repaired_from = accessible_channels.len();
        let confirmed = match confirm_requested_channel_access(
            &state,
            conn.tenant.community(),
            &pubkey_bytes,
            &named_channels,
            token_channel_ids.as_deref(),
            &mut accessible_channels,
            named_only.ids(),
        )
        .await
        {
            Ok(confirmed) => confirmed,
            Err(e) => {
                warn!(
                    conn_id = %conn_id,
                    error_kind = %e.kind(),
                    "Channel membership confirmation failed"
                );
                super::close::close_if_owner(
                    &sub_id,
                    owner,
                    Some(DATABASE_ERROR_CLOSED),
                    &conn,
                    &state,
                )
                .await;
                access.error("database_error");
                return;
            }
        };
        if let Some(state_snap) = trace_state.as_ref() {
            for (ch_id, member) in confirmed {
                crate::conformance::record_req_authcheck(&state.tracer, state_snap, ch_id, member);
            }
        }
        if let Err(e) = super::system_channels::keep_repaired_named_only_channels_named(
            &state,
            conn.tenant.community(),
            &mut accessible_channels,
            repaired_from,
            &mut named_only,
        )
        .await
        {
            warn!(conn_id = %conn_id, error_kind = %e.kind(), "Failed to classify repaired channels");
            super::close::close_if_owner(
                &sub_id,
                owner,
                Some(DATABASE_ERROR_CLOSED),
                &conn,
                &state,
            )
            .await;
            access.error("database_error");
            return;
        }
    }

    // The metadata and lists this reader may read without the channel (NIP-MA),
    // looked up once, from the same access read, so that both are known before
    // an explicit channel is authorized: history reads them, and live routing
    // follows the metadata.
    let read_grants = match resolve_read_grants(
        &state,
        conn.tenant.community(),
        &pubkey_bytes,
        &filters,
        &cached_access,
        &mut accessible_channels,
        &mut named_only,
        authority_only,
    )
    .await
    {
        Ok(grants) => grants,
        Err(e) => {
            warn!(
                conn_id = %conn_id,
                sub_id = %sub_id,
                error_kind = %e.kind(),
                "Group metadata lookup failed"
            );
            super::close::close_if_owner(
                &sub_id,
                owner,
                Some(history_read_closed_reason(&e, addressed)),
                &conn,
                &state,
            )
            .await;
            access.error("database_error");
            return;
        }
    };
    let group_metadata_channels =
        within_token_scope(read_grants.metadata, token_channel_ids.as_deref());
    let member_list_grants =
        list_grants_within_token_scope(read_grants.lists, token_channel_ids.as_deref());
    // A channel a filter names for kind:39000 or kind:39002 that this reader
    // may read that kind of without reading the channel (NIP-MA) counts as
    // authorized below, `#h` and `#d` alike, so an explicit read is not
    // refused; the filter's own query then reads only that kind from it
    // ([`grant_group_metadata`], [`grant_member_lists`]). With no grant no name
    // is looked at; with some, each name is one lookup.
    let grants = Grants {
        metadata: &group_metadata_channels,
        lists: member_list_grants.channels(),
        ..Default::default()
    };
    let granted_read_channels: HashSet<uuid::Uuid> = if grants.is_empty() {
        HashSet::new()
    } else {
        filters
            .iter()
            .flat_map(|filter| {
                super::system_channels::named_channels(filter)
                    .filter(|channel| grants.covers(filter, channel))
                    .collect::<Vec<_>>()
            })
            .collect()
    };
    // The requests and decisions this reader may read without the channel
    // (NIP-MA), looked up once when any filter reads them. A channel a
    // request-reading filter names counts as authorized below, so the
    // subscription is not refused; the filter's own query then reads only the
    // rows [`grant_request_reads`] describes.
    let request_reads = match resolve_request_reads(
        &state,
        conn.tenant.community(),
        &pubkey_bytes,
        filters.iter(),
        authority_only,
    )
    .await
    {
        Ok(reads) => reads.within_token_scope(token_channel_ids.as_deref()),
        Err(e) => {
            warn!(conn_id = %conn_id, error_kind = %e.kind(), "Request read lookup failed");
            super::close::close_if_owner(
                &sub_id,
                owner,
                Some(DATABASE_ERROR_CLOSED),
                &conn,
                &state,
            )
            .await;
            access.error("database_error");
            return;
        }
    };
    // The channels the request reads are granted, as one set built once: a
    // name is one lookup, and with no grant no name is looked at.
    let request_grant_channels = buzz_db::GrantSet::from_ids(
        request_reads
            .authority_of
            .iter()
            .chain(&request_reads.involved_in)
            .copied(),
    );
    let request_read_channels: HashSet<uuid::Uuid> = if request_grant_channels.is_empty() {
        HashSet::new()
    } else {
        filters
            .iter()
            .filter(|filter| filter_reads_requests(filter))
            .flat_map(super::system_channels::named_channels)
            .filter(|channel| request_grant_channels.contains(channel))
            .collect()
    };
    let authorized_requested_channels = requested_channel_ids.as_ref().map(|requested| {
        // The requested names are the short side: they are indexed, and the
        // reader's channel lists are scanned once, not hashed whole.
        let covered = buzz_db::grant_set::names_found_in(
            requested,
            [accessible_channels.as_slice(), named_only.ids()],
        );
        requested
            .iter()
            .copied()
            .filter(|channel_id| {
                covered.contains(channel_id)
                    || granted_read_channels.contains(channel_id)
                    || request_read_channels.contains(channel_id)
            })
            .collect::<Vec<_>>()
    });
    // Partial authorization preserves NIP-01 OR semantics by omitting only
    // inaccessible branches. If no valid requested channel survives, retain the
    // established single-channel contract: reject instead of registering a
    // subscription that can never produce an event or a terminal notice.
    if authorized_requested_channels
        .as_ref()
        .is_some_and(|authorized| authorized.is_empty())
    {
        super::close::close_if_owner(
            &sub_id,
            owner,
            Some("restricted: not a channel member"),
            &conn,
            &state,
        )
        .await;
        access.deny("not_channel_member");
        return;
    }

    if filters_are_huddle_liveness_only(&filters) {
        // P1-a: acquire an effect permit before the liveness query + emission,
        // exactly as the search and normal REQ branches do. Without this, a
        // frame accepted just before expiry can complete DB reads and sign
        // EVENTs after the NIP-FI deadline. [FI-TRACE-LEASE-BOUND]
        //
        // Test hook: fires immediately before acquire_effect.
        // [nip_fi_test_hooks::liveness_req_hook]
        #[cfg(test)]
        crate::nip_fi_test_hooks::before_liveness_req(conn.tenant.community()).await;
        let _liveness_permit = match conn.nip_fi_gate.acquire_effect().await {
            Ok(permit) => permit,
            Err(crate::nip_fi_gate::SessionExpired) => {
                // Fix 4: [FI-TRACE-DENIAL-ORACLE] gate is off_mode when no assertion
                // exists, so SessionExpired here always implies an active FI session.
                super::close::close_if_owner(
                    &sub_id,
                    owner,
                    Some("restricted: authorization denied"),
                    &conn,
                    &state,
                )
                .await;
                access.deny("session_expired");
                return;
            }
        };
        // One-shot like search: accepting it replaces the ID's old holder.
        let Some(owner) = claim_admitted_one_shot(&sub_id, owner, &conn, &state).await else {
            return;
        };
        unless_cancelled(
            &conn,
            handle_huddle_liveness_req(
                &sub_id,
                owner,
                &filters,
                authorized_requested_channels.as_deref().unwrap_or_default(),
                &conn,
                &state,
                &mut access,
            ),
        )
        .await;
        super::close::close_if_owner(&sub_id, owner, None, &conn, &state).await;
        return;
    }

    // Applied BEFORE the NIP-50 search branch so that an authenticated member
    // cannot use `{"search":"...","kinds":[30174]}` (or similar for p-gated
    // kinds) to harvest indexed-but-globally-stored sensitive events. Search
    // hits are looked up by event id and returned without the per-filter
    // post-check the historical-delivery branch applies, so the gate must run
    // here, up front. Only applies to GLOBAL subscriptions (channel_id = None):
    // channel-scoped subs can never receive globally-stored events because of
    // the fan_out() invariant in subscription.rs.
    if channel_id.is_none() {
        let authed_pubkey_hex = hex::encode(&pubkey_bytes);
        let candidates = observer_control_candidates(&filters, &authed_pubkey_hex);
        let owned_agents = match owned_agents_cached(
            &state,
            conn.tenant.community(),
            &pubkey_bytes,
            candidates,
        )
        .await
        {
            Ok(owned) => owned,
            Err(e) => {
                warn!(conn_id = %conn_id, sub_id = %sub_id, "observer control owner lookup failed: {e}");
                super::close::close_if_owner(
                    &sub_id,
                    owner,
                    Some("error: agent ownership unavailable"),
                    &conn,
                    &state,
                )
                .await;
                access.db_failed(&e);
                return;
            }
        };
        if !p_gated_filters_authorized_for_owner(&filters, &authed_pubkey_hex, &owned_agents) {
            super::close::close_if_owner(
                &sub_id,
                owner,
                Some("restricted: p-gated events require #p matching your pubkey"),
                &conn,
                &state,
            )
            .await;
            access.deny("p_gated");
            return;
        }
        if !engram_filters_authorized(&filters, &authed_pubkey_hex) {
            super::close::close_if_owner(
                &sub_id,
                owner,
                Some("restricted: agent-engram reads require authors=[self] or #p=[self]"),
                &conn,
                &state,
            )
            .await;
            access.deny("engram_gated");
            return;
        }
        if !author_only_filters_authorized(&filters, &authed_pubkey_hex) {
            super::close::close_if_owner(
                &sub_id,
                owner,
                Some("restricted: author-only kinds require authors=[self]"),
                &conn,
                &state,
            )
            .await;
            access.deny("author_only");
            return;
        }
    }

    // Search filters hit Postgres FTS and return historical hits, then EOSE.
    // They are not registered for fan-out. The sensitive-kind gates above
    // already ran, so an authed member cannot use search to bypass author/#p
    // rules for kind:30174 or other globally-stored gated kinds.
    let has_search = filters.iter().any(|f| f.search.is_some());
    if has_search {
        if filters.iter().any(|f| f.search.is_none()) {
            super::close::close_if_owner(
                &sub_id,
                owner,
                Some("error: mixed search and non-search filters not supported"),
                &conn,
                &state,
            )
            .await;
            access.deny("mixed_search");
            return;
        }
        // IMPORTANT 6: acquire a REQ effect permit before the search query and
        // hold it through historical delivery/EOSE, just as the normal REQ branch
        // does around registration/history. Without this, an authenticated frame
        // can finish validation after the deadline and return history without an
        // authoritative seam check. [FI-TRACE-LEASE-BOUND, NIP-50 search seam]
        let _search_permit = match conn.nip_fi_gate.acquire_effect().await {
            Ok(permit) => permit,
            Err(crate::nip_fi_gate::SessionExpired) => {
                // Fix 4: [FI-TRACE-DENIAL-ORACLE]
                super::close::close_if_owner(
                    &sub_id,
                    owner,
                    Some("restricted: authorization denied"),
                    &conn,
                    &state,
                )
                .await;
                access.deny("session_expired");
                return;
            }
        };
        let Some(owner) = claim_admitted_one_shot(&sub_id, owner, &conn, &state).await else {
            return;
        };
        let search = async {
            #[cfg(test)]
            crate::nip_fi_test_hooks::before_search_query(conn.tenant.community()).await;
            handle_search_req(
                &sub_id,
                owner,
                &filters,
                &accessible_channels,
                &named_only,
                token_channel_ids.as_deref(),
                &conn.tenant,
                &pubkey,
                &conn,
                &state,
                trace_state.as_ref(),
                &mut access,
            )
            .await;
        };
        if unless_cancelled(&conn, search).await.is_none() {
            drop(_search_permit);
        }
        // One-shot: drop the claim unless a newer REQ already took the ID.
        super::close::close_if_owner(&sub_id, owner, None, &conn, &state).await;
        return;
    }

    // B2: acquire effect permit immediately before the first subscription-map
    // mutation. The permit is held through map insert, sub_registry registration,
    // topic retain, historical delivery, and EOSE. Off-mode: proceed
    // unconditionally. [FI-TRACE-LEASE-BOUND, B2 seam: REQ registration]
    //
    // Test hook: fires immediately before acquire_effect.
    // [nip_fi_test_hooks::req_registration_hook]
    #[cfg(test)]
    crate::nip_fi_test_hooks::before_req_registration(conn.tenant.community()).await;
    let _req_permit = match conn.nip_fi_gate.acquire_effect().await {
        Ok(permit) => permit,
        Err(crate::nip_fi_gate::SessionExpired) => {
            // Fix 4: [FI-TRACE-DENIAL-ORACLE]
            super::close::close_if_owner(
                &sub_id,
                owner,
                Some("restricted: authorization denied"),
                &conn,
                &state,
            )
            .await;
            access.deny("session_expired");
            return;
        }
    };

    // Each filter routes live events under its own scope, so a channel one
    // filter names never reaches a sibling filter (see `filter_live_scope`).
    // The link epoch live interest must be confirmed on (see
    // `confirm_addressed_live`), read before the claim as NIP-AR sync does. An
    // addressed holder records it, so a link-loss sweep retires only holders
    // promised delivery on an older epoch.
    let link_at_claim = *state.pubsub.link_state().borrow();
    let live_filters = filters
        .iter()
        .map(|filter| {
            let scope = if addressed {
                // Reads and live delivery both follow the reader's channel
                // access; only a token's channel limit is fixed here.
                SubscriptionScope::default().with_addressed(
                    crate::subscription::AddressedAccess::new(token_channel_ids.as_deref())
                        .on_link_epoch(link_at_claim.epoch),
                )
            } else {
                // A filter that reads requests or member lists also hears every
                // channel it names, not only those it may read in part now: a
                // key can become a channel's authority, be named by a decision
                // or be handed a list while the subscription is open. The
                // fan-out gate decides each event.
                // A token limited to some channels hears only those.
                let granted = (filter_reads_requests(filter) || filter_reads_member_lists(filter))
                    .then(|| {
                        super::system_channels::named_channels(filter).filter(|channel| {
                            token_channel_ids
                                .as_deref()
                                .is_none_or(|allowed| allowed.contains(channel))
                        })
                    });
                super::system_channels::filter_live_scope(
                    filter,
                    &accessible_channels,
                    &named_only,
                    live_names,
                    &group_metadata_channels,
                    member_list_grants.channels(),
                )
                .with_channels(granted.into_iter().flatten())
            };
            (filter.clone(), scope)
        })
        .collect();
    let Some(owner) = claim_admitted_live(&sub_id, owner, live_filters, &conn, &state).await else {
        return;
    };
    if addressed && !confirm_addressed_live(link_at_claim, &conn, &state).await {
        // Live delivery cannot be promised, so no history replay: the client
        // would otherwise take a replay that has a gap behind it as complete.
        super::close::close_if_owner(
            &sub_id,
            owner,
            Some(crate::addressed::LIVE_UNAVAILABLE),
            &conn,
            &state,
        )
        .await;
        access.error("live_delivery_unavailable");
        return;
    }
    // Every mention live delivery now misses was committed before this
    // instant, so the history read below must include all of them.
    let live_since = std::time::Instant::now();

    debug!(conn_id = %conn_id, sub_id = %sub_id, "Subscription registered");

    // Registration above is one uncancellable unit; the history read below is
    // read-only delivery and races gate cancellation, so expiry drops it and
    // releases the permit without sending another EVENT or EOSE. It returns
    // the CLOSED reason when a failed read ended it: retirement then runs
    // after the race, because a dropped retirement would leak its unreleased
    // topics.
    let access = &mut access;
    let history = async {
        #[cfg(test)]
        crate::nip_fi_test_hooks::before_req_history(conn.tenant.community()).await;

        // NIP-01 OR semantics: execute one DB query per filter and deduplicate results
        // by event ID. Collapsing all filters into a single query would merge their
        // time windows and limits, causing under-fetching when filters have different
        // per-filter limits or non-overlapping time windows.
        let mut seen_ids: HashSet<nostr::EventId> = HashSet::new();
        let mut total_sent: usize = 0;

        // Phase 1 — pure query construction, in filter order.
        let filter_queries: Vec<(usize, Option<uuid::Uuid>, EventQuery)> = filters
            .iter()
            .enumerate()
            .filter_map(|(idx, filter)| {
                // Use per-filter #h channel scope when available, falling back to the
                // subscription-level channel_id. This prevents unrelated accessible-channel
                // rows from consuming the LIMIT when filters target specific channels but
                // the subscription is global (multiple distinct #h values across filters).
                let per_filter_channel = {
                    let h = nostr::SingleLetterTag::lowercase(nostr::Alphabet::H);
                    filter
                        .generic_tags
                        .get(&h)
                        .and_then(|vs| {
                            if vs.len() == 1 {
                                vs.iter().next()?.parse::<uuid::Uuid>().ok()
                            } else {
                                None
                            }
                        })
                        .or(channel_id)
                };
                // A filter that names channels none of which this reader may
                // read, for what it asks, reads nothing: it never reaches the
                // database, as in COUNT. The request is admitted as a whole
                // when any filter's channel is readable, so a private channel
                // whose kind:39000 the reader may read must not admit a
                // separate filter for another kind of it.
                let filter_scope = super::system_channels::filter_channel_scope(
                    filter,
                    &accessible_channels,
                    &named_only,
                );
                let grants = Grants {
                    metadata: &group_metadata_channels,
                    lists: member_list_grants.channels(),
                    requests: &request_grant_channels,
                };
                if names_only_unreadable_channels(filter, &filter_scope, &grants) {
                    return None;
                }
                let mut params = filter_to_query_params(
                    filter,
                    per_filter_channel,
                    conn.tenant.community(),
                    &state.relay_keypair.public_key(),
                );
                // A mentions read cuts its page at the limit in SQL, so every
                // tag constraint must apply before it (see the helper).
                if addressed {
                    push_remaining_tag_values(&mut params, filter);
                }
                params.git_reader = git_metadata_reader(
                    params.kinds.as_deref(),
                    &pubkey,
                    token_channel_ids.as_deref(),
                );
                params.before_id = before_ids.get(idx).cloned().flatten();
                apply_channel_scope_to_query(
                    &mut params,
                    filter,
                    per_filter_channel,
                    &filter_scope,
                );
                super::system_channels::narrow_system_discovery(&mut params, filter, &named_only);
                // SQL visibility pushdown (author-only and shared-gated kinds) before ORDER/LIMIT.
                params.reader = Some(pubkey_bytes.clone());
                grant_group_metadata(&mut params, filter, &group_metadata_channels, &filter_scope);
                grant_member_lists(&mut params, filter, &member_list_grants, &filter_scope);
                grant_request_reads(
                    &mut params,
                    filter,
                    &request_reads,
                    &super::system_channels::filter_channel_scope(
                        filter,
                        &accessible_channels,
                        &named_only,
                    ),
                );
                Some((idx, per_filter_channel, params))
            })
            .collect();

        // By filter index: a filter that was skipped has no query, and reads
        // nothing outside its scope.
        let mut outside_scope = vec![buzz_db::OutsideScope::default(); filters.len()];
        for (idx, _, params) in &filter_queries {
            outside_scope[*idx] = params.outside_scope();
        }

        // Phase 2 — DB reads, bounded-concurrent. `buffered` (not `buffer_unordered`)
        // yields results in input order, so phase 3 observes filters in their
        // original order and NIP-01 dedupe / conformance-trace / error semantics are
        // byte-identical to the previous serial loop.
        use futures_util::stream::{self, StreamExt};
        let db = state.db.clone();
        let mut results = stream::iter(filter_queries.into_iter().map(
            |(idx, per_filter_channel, params)| {
                let db = db.clone();
                async move {
                    // A live mention REQ confirmed its live interest at
                    // `live_since`, so the read must see everything committed
                    // before it: a lagging replica would miss a mention that
                    // neither this page nor the live stream then delivers.
                    let filter_events = if addressed {
                        db.query_events_live_history(
                            params.scope(),
                            "req_historical",
                            &params,
                            live_since,
                        )
                        .await
                    } else {
                        db.query_events_routed(params.scope(), "req_historical", &params)
                            .await
                    };
                    (idx, per_filter_channel, filter_events)
                }
            },
        ))
        .buffered(FILTER_QUERY_CONCURRENCY);

        // Phase 3 — post-processing, strictly in filter order.
        while let Some((idx, per_filter_channel, filter_events)) = results.next().await {
            let filter = &filters[idx];
            let filter_scope = super::system_channels::filter_channel_scope(
                filter,
                &accessible_channels,
                &named_only,
            );
            let events = match filter_events {
                Ok(evs) => evs,
                Err(e) => {
                    warn!(
                        conn_id = %conn_id,
                        sub_id = %sub_id,
                        error_kind = %e.kind(),
                        "Historical query failed"
                    );
                    access.error(if e.is_live_history_unavailable() {
                        "live_history_unavailable"
                    } else if e.is_statement_cancelled() {
                        "query_timed_out"
                    } else {
                        "database_error"
                    });
                    // CLOSED, never EOSE: EOSE tells the client it has every
                    // stored event, so a resuming client would skip this history.
                    return Some(history_read_closed_reason(&e, addressed));
                }
            };

            // Conformance read-seam emit (non-search lane). Project each row's
            // true community label via a per-channel lookup independent of the
            // query's WHERE clause — see `record_read_message_rows` for the
            // (B) projection strategy and the missing-lookup ImplBug
            // guard-rail. Skipped silently if `trace_state` is `None` (only
            // happens on malformed pubkey, a separate failure path).
            // `tracer.enabled()` short-circuits the whole block on the production
            // `NoopTracer`: the `communities_of_channels` lookup below is a
            // `channels` read whose only consumer is `record_read_message_rows`,
            // and this emit runs once PER FILTER. Gating on `trace_state` alone was
            // not enough — that is `Some` for every well-formed request.
            if let Some(state_snap) = trace_state.as_ref().filter(|_| state.tracer.enabled()) {
                let row_channels: Vec<Option<uuid::Uuid>> =
                    events.iter().map(|e| e.channel_id).collect();
                let distinct: Vec<uuid::Uuid> = {
                    let mut s: std::collections::BTreeSet<uuid::Uuid> =
                        std::collections::BTreeSet::new();
                    for c in row_channels.iter().flatten() {
                        s.insert(*c);
                    }
                    s.into_iter().collect()
                };
                let channel_communities = match state
                    .db
                    .communities_of_channels(buzz_db::Scope::Fleet, &distinct)
                    .await
                {
                    Ok(m) => m,
                    Err(e) => {
                        warn!(
                            conn_id = %conn_id, sub_id = %sub_id,
                            error_kind = %e.kind(),
                            "conformance row-community lookup failed"
                        );
                        std::collections::HashMap::new()
                    }
                };
                crate::conformance::record_read_message_rows(
                    &state.tracer,
                    state_snap,
                    per_filter_channel,
                    &row_channels,
                    &channel_communities,
                );
            }

            for stored in &events {
                // Per-filter NIP-01 matching — use the current filter only, not the
                // full filter set. OR semantics across filters are handled by the outer
                // loop (each filter gets its own DB query).
                if !filters_match(std::slice::from_ref(filter), stored) {
                    continue;
                }

                if let Some(ch_id) = stored.channel_id {
                    // A member list, request or decision the reader may read
                    // without reading the channel (NIP-MA) was admitted by the
                    // query itself.
                    let admitted = outside_scope[idx].admits(u32::from(stored.event.kind.as_u16()));
                    if !filter_scope.contains(&ch_id) && !admitted {
                        continue;
                    }
                }

                // Result-level read auth: a viewer-private snapshot (kind:30622) is
                // delivered only to its owner, even if reached via a kindless
                // `ids:[…]` subscription that skips the filter-level `#p` gate.
                // Also enforces author-only kinds (30300/30350) and the persona
                // shared-gate (kind:30175 without ["shared","true"]). Single call
                // covers all three gated event classes.
                if !event_visible_to_reader(&stored.event, &pubkey_bytes) {
                    continue;
                }

                // Dedup AFTER acceptance — an event that fails filter A's constraints
                // must remain eligible for filter B (NIP-01 OR semantics).
                if !seen_ids.insert(stored.event.id) {
                    continue;
                }

                let msg = RelayMessage::event(&sub_id, &stored.event);
                let queued = if addressed {
                    super::close::send_if_owner_or_end_connection(
                        &sub_id,
                        owner,
                        msg,
                        &conn,
                        &state.sub_registry,
                    )
                    .await
                } else {
                    super::close::send_if_owner(&sub_id, owner, msg, &conn).await
                };
                if !queued {
                    return None;
                }
                access.queued_one();
                total_sent += 1;
                if total_sent.is_multiple_of(100) {
                    tokio::task::yield_now().await;
                }
            }
        }

        let eose = RelayMessage::eose(&sub_id);
        let queued = if addressed {
            super::close::send_if_owner_or_end_connection(
                &sub_id,
                owner,
                eose,
                &conn,
                &state.sub_registry,
            )
            .await
        } else {
            super::close::send_if_owner(&sub_id, owner, eose, &conn).await
        };
        if queued {
            access.served();
        }

        debug!(
            conn_id = %conn_id,
            sub_id = %sub_id,
            count = total_sent,
            "EOSE sent after historical delivery"
        );
        None
    };
    let outcome = unless_cancelled(&conn, history).await;
    drop(_req_permit);
    match outcome {
        Some(None) => {}
        Some(Some(reason)) => {
            super::close::close_if_owner(&sub_id, owner, Some(reason), &conn, &state).await;
        }
        None => {
            super::close::close_if_owner(&sub_id, owner, None, &conn, &state).await;
        }
    }
}

/// Run read-only work held under an effect permit, racing it against the
/// session gate's cancellation (NIP-FI expiry or external close). Returns
/// `None` when cancellation won: the work is dropped at its pending await, so
/// it sends nothing further, and the caller releases the permit.
async fn unless_cancelled<T>(
    conn: &ConnectionState,
    work: impl std::future::Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        biased;
        () = conn.nip_fi_gate.cancelled() => None,
        out = work => Some(out),
    }
}

/// FTS candidate hits fetched per page. Pages are always full regardless of
/// the requested limit — post-filtering discards an unpredictable share of
/// hits, so the scan fetches candidates in full pages rather than sizing
/// pages to the request.
const SEARCH_PAGE_SIZE: u32 = 100;

/// Maximum FTS pages to fetch per filter (prevents unbounded loops).
///
/// Derived from the advertised page ceiling rather than fixed: the scan
/// budget is a resource policy — at most one advertised page ceiling's worth
/// of candidates per filter — and deriving it keeps the budget tracking the
/// ceiling if the ceiling ever moves. This bounds candidates *scanned*, not
/// events *emitted*: post-filtering (NIP-01 match, channel access, reader
/// visibility, dedup) can discard any number of candidates, so a result
/// smaller than the requested limit remains possible and is not a NIP-11
/// violation — `max_limit` promises a clamp on the request, not a count in
/// the response.
const MAX_SEARCH_PAGES: u32 = (buzz_db::DEFAULT_MAX_PAGE_LIMIT as u32).div_ceil(SEARCH_PAGE_SIZE);

/// Requested channels whose access needs a DB membership check: not already
/// in the cached `accessible_channels` or `named_only` sets, and inside
/// the scoped-auth `token_channel_ids` bound when one is present. Deduplicated,
/// in request order.
///
/// The token bound is an upper bound on the repair: a channel outside it is
/// never checked, so a DB positive cannot push it back in. Otherwise a token
/// scoped to channel A could reach channel B merely because the user is a DB
/// member of B.
pub(crate) fn channels_needing_membership_check(
    requested: &[uuid::Uuid],
    accessible_channels: &[uuid::Uuid],
    named_only: &[uuid::Uuid],
    token_channel_ids: Option<&[uuid::Uuid]>,
) -> Vec<uuid::Uuid> {
    let mut known: HashSet<uuid::Uuid> = accessible_channels
        .iter()
        .chain(named_only)
        .copied()
        .collect();
    let token: Option<HashSet<uuid::Uuid>> =
        token_channel_ids.map(|allowed| allowed.iter().copied().collect());
    requested
        .iter()
        .copied()
        .filter(|channel_id| {
            token
                .as_ref()
                .is_none_or(|allowed| allowed.contains(channel_id))
        })
        .filter(|channel_id| known.insert(*channel_id))
        .collect()
}

/// Confirm requested channels against the DB, repairing stale cache-negatives
/// request-locally. Returns each checked channel with its membership answer.
///
/// `accessible_channels` is the per-request membership vector — built once from
/// the 10s cache (and already narrowed by any scoped-auth `token_channel_ids`
/// via `retain`) and reused for subscription registration, historical delivery,
/// search scope, and COUNT. On a multi-pod relay it can be stale on a non-writer
/// pod (a member just added on another pod, before the TTL expires or the
/// cross-pod invalidation lands), so every requested channel the cache does not
/// grant is confirmed uncached. All of them go to the DB in one statement, so a
/// request costs one round trip however many channels it names.
///
/// A confirmed member is pushed onto `accessible_channels`. The push is what
/// makes the confirmation request-local-authoritative: every downstream
/// consumer reads the same repaired vector, so a stale negative cannot stay
/// sticky for the rest of the request.
pub(crate) async fn confirm_requested_channel_access(
    state: &AppState,
    community: buzz_core::CommunityId,
    pubkey: &[u8],
    requested: &[uuid::Uuid],
    token_channel_ids: Option<&[uuid::Uuid]>,
    accessible_channels: &mut Vec<uuid::Uuid>,
    named_only: &[uuid::Uuid],
) -> buzz_db::Result<Vec<(uuid::Uuid, bool)>> {
    let unconfirmed = channels_needing_membership_check(
        requested,
        accessible_channels,
        named_only,
        token_channel_ids,
    );
    if unconfirmed.is_empty() {
        return Ok(Vec::new());
    }
    let members: HashSet<uuid::Uuid> = state
        .db
        .membership_pairs(
            buzz_db::Scope::Channels(community, unconfirmed.to_vec()),
            &[pubkey.to_vec()],
        )
        .await?
        .into_iter()
        .map(|(channel_id, _)| channel_id)
        .collect();
    Ok(unconfirmed
        .into_iter()
        .map(|channel_id| {
            let member = members.contains(&channel_id);
            if member {
                accessible_channels.push(channel_id);
            }
            (channel_id, member)
        })
        .collect())
}

/// Map the `(accessible_channels, include_global)` pair onto the
/// [`buzz_search::ChannelScope`] enum that the search layer takes.
///
/// `None` means "don't call search at all" — the empty-accessible &&
/// !include_global case, where the caller short-circuits to EOSE. The four
/// cases are 1-to-1 with the table in [`buzz_search::ChannelScope`]'s docs:
///
/// | accessible | include_global | `ChannelScope` |
/// |---|---|---|
/// | non-empty | true  | `ChannelsOrChannelLess(accessible)` |
/// | non-empty | false | `Channels(accessible)` |
/// | empty     | true  | `ChannelLessOnly` |
/// | empty     | false | `None` (caller EOSEs) |
pub(crate) fn build_search_channel_scope_filter(
    accessible_channels: &[uuid::Uuid],
    include_global: bool,
) -> Option<buzz_search::ChannelScope> {
    use buzz_search::ChannelScope;
    if accessible_channels.is_empty() {
        return if include_global {
            Some(ChannelScope::ChannelLessOnly)
        } else {
            None
        };
    }
    let ids = accessible_channels.to_vec();
    Some(if include_global {
        ChannelScope::ChannelsOrChannelLess(ids)
    } else {
        ChannelScope::Channels(ids)
    })
}

/// Handle a NIP-50 search REQ: query Postgres FTS, fetch full events, deliver results, EOSE.
/// Search subscriptions are one-shot — no persistent subscription is registered.
#[allow(clippy::too_many_arguments)]
async fn handle_search_req(
    sub_id: &str,
    owner: u64,
    filters: &[Filter],
    implicit_channels: &[uuid::Uuid],
    named_only: &super::system_channels::NamedOnlyChannels,
    token_channel_ids: Option<&[uuid::Uuid]>,
    tenant: &TenantContext,
    reader_pubkey_bytes: &[u8; 32],
    conn: &ConnectionState,
    state: &AppState,
    trace_state: Option<&crate::conformance::AbstractState>,
    access: &mut crate::access::ReadLog,
) {
    let include_global = token_channel_ids.is_none();
    // `None` means "no accessible channels and no global access" → EOSE,
    // exactly as the legacy string-filter helper short-circuited. A filter
    // that names a readable named-only channel can still match it.
    if build_search_channel_scope_filter(implicit_channels, include_global).is_none()
        && named_only.is_empty()
    {
        if super::close::send_if_owner(sub_id, owner, RelayMessage::eose(sub_id), conn).await {
            access.served();
        }
        return;
    }

    let mut seen_ids: HashSet<nostr::EventId> = HashSet::new();

    for filter in filters {
        let search_text = match &filter.search {
            Some(s) if !s.is_empty() => s.clone(),
            _ => continue,
        };
        // Implicit channels plus the readable named-only channels this filter
        // names; never another filter's.
        let accessible_channels =
            &*super::system_channels::filter_channel_scope(filter, implicit_channels, named_only);

        let limit = buzz_core::filter::clamp_limit(filter.limit, PAGE_LIMIT_MAX, PAGE_LIMIT_MAX);

        if limit == 0 {
            continue; // NIP-01: limit 0 means "no results from this filter"
        }

        // Push as many NIP-01 constraints into the FTS query as possible so
        // post-filtering is a correction step, not the primary filter.
        //
        // If the filter has a #h tag, scope to the specific channel(s) instead
        // of the full accessible set. This prevents cross-channel hits from
        // consuming pagination budget and causing under-fetch. Intersect the #h
        // values with accessible channels; if all are invalid/inaccessible,
        // skip the filter entirely (match nothing) rather than broadening.
        let h_tag = nostr::SingleLetterTag::lowercase(nostr::Alphabet::H);
        let channel_scope =
            if let Some(vs) = filter.generic_tags.get(&h_tag).filter(|vs| !vs.is_empty()) {
                let valid: Vec<uuid::Uuid> = vs
                    .iter()
                    .filter_map(|v| v.parse::<uuid::Uuid>().ok())
                    .filter(|id| accessible_channels.contains(id))
                    .collect();
                if valid.is_empty() {
                    continue; // all #h values invalid/inaccessible — skip filter
                }
                buzz_search::ChannelScope::Channels(valid)
            } else {
                // The community-wide scope (no #h tag on the filter).
                match build_search_channel_scope_filter(accessible_channels, include_global) {
                    Some(scope) => scope,
                    None => continue,
                }
            };

        let kinds = filter.kinds.as_ref().and_then(|ks| {
            if ks.is_empty() {
                None
            } else {
                Some(ks.iter().map(|k| k.as_u16() as i32).collect::<Vec<_>>())
            }
        });
        let authors = filter.authors.as_ref().and_then(|au| {
            if au.is_empty() {
                None
            } else {
                Some(au.iter().map(|a| a.to_bytes().to_vec()).collect::<Vec<_>>())
            }
        });
        let since = filter.since.map(|s| s.as_secs() as i64);
        let until = filter.until.map(|u| u.as_secs() as i64);

        let git_reader =
            git_metadata_reader(kinds.as_deref(), reader_pubkey_bytes, token_channel_ids);

        // Paginate: keep fetching pages until we've emitted `limit` results or
        // exhausted the search result set. Post-filtering discards an unpredictable
        // share of each page, so continuing past short yields gives the scan a
        // chance — not a guarantee — of filling the requested limit.
        let mut emitted: u32 = 0;

        for page in 1..=MAX_SEARCH_PAGES {
            if emitted >= limit {
                break;
            }

            let search_query = buzz_search::SearchQuery {
                community: tenant.community(),
                q: search_text.clone(),
                channel_scope: channel_scope.clone(),
                kinds: kinds.clone(),
                authors: authors.clone(),
                since,
                until,
                page,
                per_page: SEARCH_PAGE_SIZE,
                mode: buzz_search::SearchMode::FullText,
                sort: buzz_search::SearchSort::Relevance,
                from: None,
                has: Vec::new(),
            };

            let search_result = match state
                .search
                .search_with_git_reader(&search_query, git_reader.clone())
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    // CLOSED, not EOSE: an empty EOSE would read as "no
                    // matches". Stop the whole REQ so later filters do not
                    // each wait out the search pool's acquire timeout too.
                    // Fixed kind only: the error must never carry query text.
                    warn!(
                        sub_id = %sub_id,
                        error_kind = %e.kind(),
                        "NIP-50 search failed"
                    );
                    access.error("search_failed");
                    super::close::close_if_owner(
                        sub_id,
                        owner,
                        Some(search_closed_reason(&e)),
                        conn,
                        state,
                    )
                    .await;
                    return;
                }
            };

            // A short page is the last page: FTS returns up to a full page of
            // hits, so fewer than that means the result set is exhausted.
            let exhausted = search_result.hits.len() < SEARCH_PAGE_SIZE as usize;
            let page_empty = search_result.hits.is_empty();

            let hit_keys: Vec<_> = search_result
                .hits
                .iter()
                .map(|h| (h.event_id, h.created_at))
                .collect();

            if !hit_keys.is_empty() {
                let events = match state
                    .search
                    .hydrate_hits(
                        &state.db,
                        buzz_db::Scope::Community(tenant.community()),
                        "req_search_hydrate",
                        &hit_keys,
                        git_reader.clone(),
                        &search_result,
                    )
                    .await
                {
                    Ok(evs) => evs,
                    Err(e) if e.is_statement_cancelled() => {
                        // CLOSED (not EOSE) keeps partial results from reading as complete.
                        warn!(sub_id = %sub_id, "NIP-50 batch fetch timed out");
                        access.error("query_timed_out");
                        close_timed_out_subscription(sub_id, owner, conn, state).await;
                        return;
                    }
                    Err(e) => {
                        // CLOSED, not EOSE: an EOSE after a failed hydration
                        // would mark the hits never fetched as "no matches".
                        // That includes a history read shed while the reader
                        // is saturated, which the client should retry.
                        warn!(
                            sub_id = %sub_id,
                            error_kind = %e.kind(),
                            "NIP-50 batch fetch failed"
                        );
                        access.error("database_error");
                        super::close::close_if_owner(
                            sub_id,
                            owner,
                            Some(DATABASE_ERROR_CLOSED),
                            conn,
                            state,
                        )
                        .await;
                        return;
                    }
                };

                // Conformance read-seam emit (search lane). Same (B)
                // projection + missing-lookup guard-rail as the
                // non-search path — see `record_read_by_id_rows`. The
                // `filter_channel` is `None`: search at the abstract
                // level isn't bound to a single channel filter, the
                // per-row `channel_id` carries the channel identity
                // honestly.
                // Same `enabled()` gate as the non-search lane: skip the
                // trace-only `channels` lookup when nothing observes the emit.
                if let Some(state_snap) = trace_state.filter(|_| state.tracer.enabled()) {
                    let row_channels: Vec<Option<uuid::Uuid>> =
                        events.iter().map(|e| e.channel_id).collect();
                    let distinct: Vec<uuid::Uuid> = {
                        let mut s: std::collections::BTreeSet<uuid::Uuid> =
                            std::collections::BTreeSet::new();
                        for c in row_channels.iter().flatten() {
                            s.insert(*c);
                        }
                        s.into_iter().collect()
                    };
                    let channel_communities = match state
                        .db
                        .communities_of_channels(buzz_db::Scope::Fleet, &distinct)
                        .await
                    {
                        Ok(m) => m,
                        Err(e) => {
                            warn!(
                                sub_id = %sub_id,
                                error_kind = %e.kind(),
                                "conformance row-community lookup failed"
                            );
                            std::collections::HashMap::new()
                        }
                    };
                    crate::conformance::record_read_by_id_rows(
                        &state.tracer,
                        state_snap,
                        None,
                        &row_channels,
                        &channel_communities,
                    );
                }

                let event_map: std::collections::HashMap<[u8; 32], &buzz_core::StoredEvent> =
                    events
                        .iter()
                        .map(|ev| (ev.event.id.to_bytes(), ev))
                        .collect();

                for (id_array, _) in &hit_keys {
                    if emitted >= limit {
                        break;
                    }
                    let stored = match event_map.get(id_array) {
                        Some(ev) => ev,
                        None => continue,
                    };
                    // NIP-01 post-filtering against THIS filter only (not OR of all filters).
                    if !filters_match(std::slice::from_ref(filter), stored) {
                        continue;
                    }
                    if let Some(ch_id) = stored.channel_id {
                        if !accessible_channels.contains(&ch_id) {
                            continue;
                        }
                    }
                    // Result-level gate: covers author-only, persona shared-gate,
                    // and result-gated kinds in one call.
                    if !event_visible_to_reader(&stored.event, reader_pubkey_bytes) {
                        continue;
                    }
                    // Dedup AFTER acceptance — an event that fails filter A's constraints
                    // must remain eligible for filter B (NIP-01 OR semantics).
                    if !seen_ids.insert(stored.event.id) {
                        continue;
                    }
                    let frame = RelayMessage::event(sub_id, &stored.event);
                    if !super::close::send_if_owner(sub_id, owner, frame, conn).await {
                        return;
                    }
                    access.queued_one();
                    emitted += 1;
                }
            }

            if page_empty || exhausted {
                break;
            }
        }
    }

    if super::close::send_if_owner(sub_id, owner, RelayMessage::eose(sub_id), conn).await {
        access.served();
    }
}

/// Convert a single NIP-01 filter into an [`EventQuery`] for the database.
///
/// Public wrapper for use by the HTTP bridge and COUNT handler.
/// Resolves accessible channels for the given pubkey and builds the query.
pub async fn build_event_query_from_filter(
    filter: &Filter,
    pubkey_bytes: &[u8; 32],
    channel_ids: Option<&[uuid::Uuid]>,
    state: &AppState,
    community: buzz_core::CommunityId,
) -> EventQuery {
    let channel_id = extract_channel_id_from_filter(filter);
    let mut query = filter_to_query_params(
        filter,
        channel_id,
        community,
        &state.relay_keypair.public_key(),
    );
    query.git_reader = git_metadata_reader(query.kinds.as_deref(), pubkey_bytes, channel_ids);
    query
}

/// Supply the reader only when a filter can return NIP-34 rows.
pub(crate) fn git_metadata_reader(
    kinds: Option<&[i32]>,
    pubkey: &[u8; 32],
    channel_ids: Option<&[uuid::Uuid]>,
) -> Option<buzz_db::git_visibility::Reader> {
    if !buzz_db::git_visibility::can_match(kinds) {
        return None;
    }
    Some(buzz_db::git_visibility::Reader {
        pubkey: *pubkey,
        channel_ids: channel_ids.map(<[_]>::to_vec),
    })
}

/// Maximum SQL candidate rows a non-pushable COUNT filter may inspect before
/// the client must add narrower constraints.
///
/// COUNT needs an exact answer. For filters that require Rust post-filtering,
/// fetch one extra row so callers can reject over-budget scans rather than
/// returning a truncated count.
pub(crate) const COUNT_FALLBACK_CANDIDATE_LIMIT: i64 = 5_000;

/// Prepare a COUNT post-filter fallback query: the bounded candidate budget,
/// and exact NIP-01 matching so it counts what the SQL COUNT path would.
pub(crate) fn prepare_count_fallback(query: &mut EventQuery) {
    let fetch_limit = COUNT_FALLBACK_CANDIDATE_LIMIT + 1;
    query.limit = Some(fetch_limit);
    query.max_limit = Some(fetch_limit);
    query.exact_match = true;
}

/// Return whether a COUNT fallback query exceeded its exact-count budget.
pub(crate) fn count_fallback_exceeded(candidate_count: usize) -> bool {
    candidate_count > COUNT_FALLBACK_CANDIDATE_LIMIT as usize
}

/// Returns `true` if all constraints in this filter can be fully represented
/// in SQL by `filter_to_query_params` — meaning `count_events()` will produce
/// an exact count without post-filtering.
///
/// Pushed constraints: kinds, authors (single or multi), ids, since, until,
/// authorized channel scope (#h single or multi, injected by caller), #p (single),
/// #d (single, NIP-33-only kinds), #e (any), #a (any).
///
/// Anything else (multi-#p, #t, #k, search, #d on non-NIP-33) requires
/// post-filtering and cannot use the fast COUNT path.
pub fn filter_fully_pushable(filter: &Filter) -> bool {
    // Check if filter exclusively targets NIP-33 kinds (needed for #d pushability).
    let is_nip33_only = filter.kinds.as_ref().is_some_and(|ks| {
        !ks.is_empty()
            && ks
                .iter()
                .all(|k| buzz_core::kind::is_parameterized_replaceable(k.as_u16() as u32))
    });

    for (tag_key, tag_values) in filter.generic_tags.iter() {
        let key = tag_key.to_string();
        match key.as_str() {
            "h" => {
                // The caller pushes the complete authorized #h set through
                // EventQuery::channel_id/channel_ids before invoking COUNT.
            }
            "p" => {
                // Single #p is pushed via event_mentions join; multi is not.
                if tag_values.len() > 1 {
                    return false;
                }
            }
            "d" => {
                // #d is pushed (single or multi) ONLY for NIP-33-only kind filters.
                // Otherwise it's silently ignored by SQL → overcount.
                if !tag_values.is_empty() && !is_nip33_only {
                    return false;
                }
            }
            "e" | "a" => {
                // #e and #a are fully pushed (any count) as exact tag matches.
            }
            _ => {
                // Any other generic tag (#t, #k, etc.) is not pushed exactly.
                // #t/#P on group-state kinds and tags on kind:0 are matched
                // in SQL (`group_state_tag_values`, `profile_tag_values`), but
                // this fast path does not model them, so COUNT still
                // post-filters them.
                if !tag_values.is_empty() {
                    return false;
                }
            }
        }
    }
    // search field is not pushed by filter_to_query_params
    if filter.search.is_some() {
        return false;
    }
    true
}

/// Return whether every filter exclusively targets the globally stored NIP-43
/// membership snapshot. Such requests cannot return channel-scoped rows, so
/// resolving the caller's complete accessible-channel set is wasted I/O.
fn filters_are_nip43_membership_only(filters: &[Filter]) -> bool {
    !filters.is_empty()
        && filters.iter().all(|filter| {
            filter.kinds.as_ref().is_some_and(|kinds| {
                !kinds.is_empty()
                    && kinds.iter().all(|kind| {
                        kind.as_u16() as u32 == buzz_core::kind::KIND_NIP43_MEMBERSHIP_LIST
                    })
            })
        })
}

/// Extract the single channel UUID from a filter's `#h` tag.
///
/// A multi-value `#h` filter has NIP-01 OR semantics, so it cannot be reduced
/// to one `EventQuery::channel_id` without dropping matches from the other
/// channels. Return `None` in that case and let the caller apply the accessible
/// channel set in SQL before the full filter is evaluated in Rust.
fn extract_channel_id_from_filter(filter: &Filter) -> Option<uuid::Uuid> {
    let h_tag = nostr::SingleLetterTag::lowercase(nostr::Alphabet::H);
    let values = filter.generic_tags.get(&h_tag)?;
    if values.len() != 1 {
        return None;
    }

    values.iter().next()?.parse::<uuid::Uuid>().ok()
}

/// [`buzz_db::DEFAULT_MAX_PAGE_LIMIT`] as the `u32` that [`buzz_core::filter::clamp_limit`] takes.
const PAGE_LIMIT_MAX: u32 = buzz_db::DEFAULT_MAX_PAGE_LIMIT as u32;

/// Whether `filter` asks for kind:39000, a channel's metadata.
pub(crate) fn filter_reads_group_metadata(filter: &Filter) -> bool {
    filter.kinds.as_ref().is_some_and(|kinds| {
        kinds
            .iter()
            .any(|kind| u32::from(kind.as_u16()) == buzz_core::kind::KIND_NIP29_GROUP_METADATA)
    })
}

/// The channels whose kind:39000 the reader may read without reading the
/// channel (NIP-MA, see `Db::group_metadata_channels`), for a request when any
/// of its `filters` reads kind:39000; empty otherwise. Pass the result to
/// [`grant_group_metadata`] for each query built from those filters.
///
/// There is no read of its own. The grants of the channels the request names
/// outside its cached access come from the named access lookup that already
/// answered for them (`named_only`, see
/// [`super::system_channels::NamedGrants`]), so a stale cache cannot hide a
/// channel created on another pod, and a failure of that lookup is its own.
/// Every other grant is the reader's cached one, which comes with its
/// memberships (`access`, [`crate::state::ChannelAccess::metadata_grants`]), so
/// a reader with no authority channel costs nothing extra.
///
/// A key admitted only as a channel's named authority (NIP-MA) reads the
/// metadata of every channel it is the authority of, open or private (an open
/// channel's is readable by members, which it is not), and no other.
pub(crate) async fn resolve_group_metadata_channels<'a>(
    state: &AppState,
    community: buzz_core::CommunityId,
    reader: &[u8],
    mut filters: impl Iterator<Item = &'a Filter>,
    access: &crate::state::ChannelAccess,
    named_only: &super::system_channels::NamedOnlyChannels,
    authority_only: bool,
) -> Result<std::sync::Arc<buzz_db::GrantSet>, buzz_db::DbError> {
    if !filters.any(filter_reads_group_metadata) {
        return Ok(std::sync::Arc::default());
    }
    if authority_only {
        let Ok(reader) = nostr::PublicKey::from_slice(reader) else {
            return Ok(std::sync::Arc::default());
        };
        return Ok(std::sync::Arc::new(buzz_db::GrantSet::from_ids(
            state
                .db
                .authority_channels(buzz_db::Scope::User(community, reader))
                .await?,
        )));
    }
    Ok(std::sync::Arc::new(buzz_db::GrantSet::from_ids(
        named_only.grants().metadata_with(access.metadata_grants()),
    )))
}

/// What a reader may read past its channel scope (NIP-MA): the metadata and
/// the member lists of channels it has no access to, as the grants of
/// [`resolve_read_grants`].
pub(crate) struct ReadGrants {
    pub(crate) metadata: std::sync::Arc<buzz_db::GrantSet>,
    pub(crate) lists: buzz_db::grant_set::ListGrants,
}

/// Resolve the metadata and list grants of a request, and only then drop the
/// ordinary channel access of a key admitted only as a channel's named
/// authority. This is the one order every read path (WS REQ, WS COUNT, HTTP
/// query and count) takes: the grants come from the cached access and the
/// named access lookup (`named_only`), which answers for the channels the
/// request names, so clearing `named_only` first would drop a grant the fresh
/// lookup found and keep a cached one it revoked.
///
/// An authority-only key has no channel access of its own: whatever the
/// membership rows or the open-channel rules would have given it is dropped,
/// so only the grants reach anything. Token-scope narrowing is the caller's.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn resolve_read_grants(
    state: &AppState,
    community: buzz_core::CommunityId,
    reader: &[u8],
    filters: &[Filter],
    access: &crate::state::ChannelAccess,
    accessible_channels: &mut Vec<uuid::Uuid>,
    named_only: &mut super::system_channels::NamedOnlyChannels,
    authority_only: bool,
) -> Result<ReadGrants, buzz_db::DbError> {
    let metadata = resolve_group_metadata_channels(
        state,
        community,
        reader,
        filters.iter(),
        access,
        named_only,
        authority_only,
    )
    .await?;
    let lists = resolve_member_list_grants(filters.iter(), access, named_only, authority_only);
    if authority_only {
        accessible_channels.clear();
        *named_only = Default::default();
    }
    Ok(ReadGrants { metadata, lists })
}

/// The channels a reader may read of a filter's kind past its channel scope:
/// each grant opens its channel to the kinds it covers, and to no other.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Grants<'a> {
    /// Channels whose kind:39000 it may read ([`resolve_group_metadata_channels`]).
    pub(crate) metadata: &'a buzz_db::GrantSet,
    /// Channels whose kind:39002 it may read ([`resolve_member_list_grants`]).
    pub(crate) lists: &'a buzz_db::GrantSet,
    /// Channels whose requests and decisions it may read ([`resolve_request_reads`]).
    pub(crate) requests: &'a buzz_db::GrantSet,
}

/// No grant at all, for `Grants::default()`.
static NO_GRANTS: buzz_db::GrantSet = buzz_db::GrantSet::new();

impl Default for Grants<'_> {
    fn default() -> Self {
        Self {
            metadata: &NO_GRANTS,
            lists: &NO_GRANTS,
            requests: &NO_GRANTS,
        }
    }
}

impl Grants<'_> {
    /// No kind is granted for any channel.
    pub(crate) fn is_empty(&self) -> bool {
        self.metadata.is_empty() && self.lists.is_empty()
    }

    /// Whether a grant of `channel` covers what `filter` asks for.
    pub(crate) fn covers(&self, filter: &Filter, channel: &uuid::Uuid) -> bool {
        (filter_reads_group_metadata(filter) && self.metadata.contains(channel))
            || (filter_reads_member_lists(filter) && self.lists.contains(channel))
            || (filter_reads_requests(filter) && self.requests.contains(channel))
    }

    /// Whether a grant covers any of `names` for what `filter` asks: one
    /// lookup per name.
    pub(crate) fn any_covers(&self, filter: &Filter, names: &[uuid::Uuid]) -> bool {
        (filter_reads_group_metadata(filter) && self.metadata.any_of(names))
            || (filter_reads_member_lists(filter) && self.lists.any_of(names))
            || (filter_reads_requests(filter) && self.requests.any_of(names))
    }
}

/// Whether `filter` names channels (`#h`, or `#d` of a group-state filter) and
/// the reader may read none of them for what the filter asks, so it reads
/// nothing and is not queried. `readable` is the filter's own channel scope
/// ([`super::system_channels::filter_channel_scope`], computed once for the
/// filter); a channel one of the reader's [`Grants`] covers for the filter's
/// kinds (NIP-MA) is readable too.
///
/// A row has to match every tag the filter names, so `#h` and `#d` each need a
/// readable channel of their own: a readable `#h` channel does not admit a
/// `#d` lookup of a private one, and the reverse. Within one tag the names are
/// alternatives, so one readable name is enough.
pub(crate) fn names_only_unreadable_channels(
    filter: &Filter,
    readable: &[uuid::Uuid],
    grants: &Grants<'_>,
) -> bool {
    // The names a filter holds are tested against the grants by lookup and
    // against the readable channels by one scan with the names indexed: a
    // roster filter that names nothing allocates nothing, and a filter that
    // names thousands of channels costs names plus channels, not their product.
    let unreadable = |names: Vec<uuid::Uuid>| {
        !names.is_empty()
            && !grants.any_covers(filter, &names)
            && !buzz_db::grant_set::any_named_in(&names, readable)
    };
    unreadable(super::system_channels::h_named_channels(filter).collect())
        || unreadable(super::system_channels::d_named_channels(filter).collect())
}

/// `channels` narrowed to what a channel-scoped token may touch. The channels
/// a reader may read without being a member (NIP-MA: the authority's, the
/// creator's, a removed key's) are extra grants on top of its channel access,
/// so a token limited to some channels must not reach another one through
/// them. `None` is an unscoped credential.
pub(crate) fn within_token_scope(
    mut channels: std::sync::Arc<buzz_db::GrantSet>,
    token_channel_ids: Option<&[uuid::Uuid]>,
) -> std::sync::Arc<buzz_db::GrantSet> {
    if let Some(allowed) = token_channel_ids {
        if !channels.is_empty() {
            std::sync::Arc::make_mut(&mut channels).retain_in(allowed);
        }
    }
    channels
}

/// Let `query` read the kind:39000 of `channels` (see
/// [`resolve_group_metadata_channels`]) past its channel scope. Only a query
/// that reads kind:39000 uses them, and only for that kind.
pub(crate) fn grant_group_metadata(
    query: &mut EventQuery,
    filter: &Filter,
    channels: &std::sync::Arc<buzz_db::GrantSet>,
    scope: &[uuid::Uuid],
) {
    // Nothing is copied, narrowed or looked at for a query that reads no
    // kind:39000 or a reader with no grant.
    if channels.is_empty() {
        return;
    }
    let reads_metadata = query
        .kinds
        .as_ref()
        .is_some_and(|kinds| kinds.contains(&(buzz_core::kind::KIND_NIP29_GROUP_METADATA as i32)));
    if !reads_metadata {
        return;
    }
    // A filter that names channels with `#h`, or a group-state filter with
    // `#d`, reads the grant of those only, so a newer kind:39000 of a channel
    // it did not name cannot take a page slot and be dropped after the read. A
    // row has to match every tag the filter names, so each one narrows, by one
    // lookup per name from the borrowed grants. A filter that names none shares
    // the reader's set as it is (an `Arc`), and no table is copied.
    let by_h: Vec<uuid::Uuid> = super::system_channels::h_named_channels(filter).collect();
    let by_d: Vec<uuid::Uuid> = super::system_channels::d_named_channels(filter).collect();
    let granted: std::sync::Arc<buzz_db::GrantSet> = if by_h.is_empty() && by_d.is_empty() {
        std::sync::Arc::clone(channels)
    } else {
        let mut narrowed: Option<buzz_db::GrantSet> = None;
        if !by_h.is_empty() {
            narrowed = Some(channels.named_in(&by_h));
        }
        if !by_d.is_empty() {
            narrowed = Some(narrowed.as_ref().unwrap_or(channels).named_in(&by_d));
        }
        std::sync::Arc::new(narrowed.unwrap_or_default())
    };
    if granted.is_empty() {
        return;
    }
    // One `#h` channel the reader may read only the metadata of: its other
    // kinds stay unread (the channel scope is empty) and its kind:39000 comes
    // from the grant.
    if let Some(channel) = query.channel_id {
        if granted.contains(&channel) && !scope.contains(&channel) {
            query.channel_id = None;
            query.channel_ids = Some(Vec::new());
            query.channel_ids_include_global = false;
        }
    }
    query.group_metadata_channels = Some(granted);
}

/// Whether `filter` asks for kind:39002, a channel's member list.
pub(crate) fn filter_reads_member_lists(filter: &Filter) -> bool {
    filter.kinds.as_ref().is_some_and(|kinds| {
        kinds
            .iter()
            .any(|kind| u32::from(kind.as_u16()) == buzz_core::kind::KIND_NIP29_GROUP_MEMBERS)
    })
}

/// The member lists `reader` may read without reading the channel (NIP-MA, see
/// `Db::member_list_grants`) for a request when any of its `filters` reads
/// kind:39002; empty otherwise. Pass the result to [`grant_member_lists`] for
/// each query built from those filters.
///
/// Like the metadata grants they come with the reader's `access`, in the read
/// of its memberships, and share its cache entry and drops (a list that
/// removes the reader drops its membership entry), and the grants of the
/// channels the request names outside its cached access come from the named
/// access lookup (`named_only`), which answers for exactly those, so there is
/// no read of their own. A key admitted only as a channel's named authority reads the
/// lists of the channels it is the authority of, not those of a channel it was
/// removed from: the grants that cover the current list, not a removing one.
pub(crate) fn resolve_member_list_grants<'a>(
    mut filters: impl Iterator<Item = &'a Filter>,
    access: &crate::state::ChannelAccess,
    named_only: &super::system_channels::NamedOnlyChannels,
    authority_only: bool,
) -> buzz_db::grant_set::ListGrants {
    if !filters.any(filter_reads_member_lists) {
        return buzz_db::grant_set::ListGrants::new();
    }
    buzz_db::grant_set::ListGrants::from_grants(
        named_only
            .grants()
            .lists_with(access.list_grants())
            .into_iter()
            .filter(|grant| !authority_only || grant.as_authority)
            .collect(),
    )
}

/// `grants` narrowed to what a channel-scoped token may touch, as
/// [`within_token_scope`] does for channels.
pub(crate) fn list_grants_within_token_scope(
    mut grants: buzz_db::grant_set::ListGrants,
    allowed: Option<&[uuid::Uuid]>,
) -> buzz_db::grant_set::ListGrants {
    if let Some(allowed) = allowed {
        grants.retain_in(allowed);
    }
    grants
}

/// Let `query` read the kind:39002 `grants` cover (see
/// [`resolve_member_list_grants`]) past its channel scope. Only a query that
/// reads kind:39002 uses them, and only for that kind.
///
/// A filter that names channels with `#h` reads the grants of those only, as
/// [`grant_group_metadata`] does: otherwise the grants of the reader's other
/// channels would widen the filter's requested channel set again, counting in
/// its COUNT and taking its page slots.
pub(crate) fn grant_member_lists(
    query: &mut EventQuery,
    filter: &Filter,
    grants: &buzz_db::grant_set::ListGrants,
    scope: &[uuid::Uuid],
) {
    // Narrowed to the channels the filter names with `#h` and, for a
    // group-state filter, `#d`: a row has to match every tag it names.
    let mut granted = grants.clone();
    if !granted.is_empty() {
        let by_h: Vec<uuid::Uuid> = super::system_channels::h_named_channels(filter).collect();
        if !by_h.is_empty() {
            granted = granted.named_in(&by_h);
        }
        let by_d: Vec<uuid::Uuid> = super::system_channels::d_named_channels(filter).collect();
        if !by_d.is_empty() {
            granted = granted.named_in(&by_d);
        }
    }
    let reads_lists = query
        .kinds
        .as_ref()
        .is_some_and(|kinds| kinds.contains(&(buzz_core::kind::KIND_NIP29_GROUP_MEMBERS as i32)));
    if granted.is_empty() || !reads_lists {
        return;
    }
    // One `#h` channel the reader may read only the list of: its other kinds
    // stay unread (the channel scope is empty) and its list comes from the
    // grant, as for [`grant_group_metadata`].
    if let Some(channel) = query.channel_id {
        if granted.channels().contains(&channel) && !scope.contains(&channel) {
            query.channel_id = None;
            query.channel_ids = Some(Vec::new());
            query.channel_ids_include_global = false;
        }
    }
    query.member_list_grants = granted.as_slice().to_vec();
}

/// Whether `filter` asks for a membership request (kind:9000, 9001, 9021 or
/// 9022) or a decision on one (kind:9023). Only a filter that names its kinds
/// can: a kindless one reads no more than its scope gives it.
pub(crate) fn filter_reads_requests(filter: &Filter) -> bool {
    filter.kinds.as_ref().is_some_and(|kinds| {
        kinds
            .iter()
            .any(|kind| buzz_db::is_request_read_kind(u32::from(kind.as_u16())))
    })
}

/// The channels in which `reader` may read some membership requests and
/// decisions without reading the channel (NIP-MA, see
/// `Db::request_read_channels`), looked up once for a request when any of its
/// `filters` reads those kinds; empty otherwise, with no lookup. Pass the
/// result to [`grant_request_reads`] for each query built from those filters.
pub(crate) async fn resolve_request_reads<'a>(
    state: &AppState,
    community: buzz_core::CommunityId,
    reader: &[u8],
    mut filters: impl Iterator<Item = &'a Filter>,
    authority_only: bool,
) -> Result<buzz_db::membership_authority_requests::RequestReads, buzz_db::DbError> {
    if !filters.any(filter_reads_requests) {
        return Ok(Default::default());
    }
    let Ok(reader) = nostr::PublicKey::from_slice(reader) else {
        return Ok(Default::default());
    };
    let mut reads = state
        .db
        .request_read_channels(buzz_db::Scope::User(community, reader))
        .await?;
    // A key admitted only as a channel's named authority (NIP-MA) reads the
    // pending requests of the channels it is the authority of, not those it
    // sent or was named in.
    if authority_only {
        reads.involved_in.clear();
    }
    Ok(reads)
}

/// Let `query`, which reads requests or decisions, read the rows
/// [`buzz_db::membership_authority_requests::RequestReads`] describes past
/// its channel scope `scope`. A query that names one channel of those reads
/// only those rows from it: its `channel_id` would otherwise take every row
/// of the kinds it asks for, so it moves to an empty channel scope and the
/// arms alone read the channel. A query that doesn't read these kinds, or
/// names a channel the reader may read anyway, is left as it was.
///
/// A filter that names channels with `#h` reads the grants of those only, as
/// [`grant_group_metadata`] does: otherwise the grants of the reader's other
/// channels would count in the filter's COUNT and take its page slots (a newer
/// request of another channel would use up `limit: 1` before the post-filter
/// dropped it).
pub(crate) fn grant_request_reads(
    query: &mut EventQuery,
    filter: &Filter,
    reads: &buzz_db::membership_authority_requests::RequestReads,
    scope: &[uuid::Uuid],
) {
    let reads_requests = query.kinds.as_ref().is_some_and(|kinds| {
        kinds
            .iter()
            .any(|kind| u32::try_from(*kind).is_ok_and(buzz_db::is_request_read_kind))
    });
    if reads.is_empty() || !reads_requests {
        return;
    }
    let mut reads = reads.clone();
    let named: HashSet<uuid::Uuid> = super::system_channels::h_named_channels(filter).collect();
    if !named.is_empty() {
        reads.authority_of.retain(|channel| named.contains(channel));
        reads.involved_in.retain(|channel| named.contains(channel));
    }
    let reads = &reads;
    if reads.is_empty() {
        return;
    }
    query.request_reads = reads.clone();
    if let Some(channel) = query.channel_id {
        if !scope.contains(&channel) && reads_channel(reads, channel) {
            query.channel_id = None;
            query.channel_ids = Some(Vec::new());
            query.channel_ids_include_global = false;
        }
    }
}

/// Whether `reads` names `channel`.
pub(crate) fn reads_channel(
    reads: &buzz_db::membership_authority_requests::RequestReads,
    channel: uuid::Uuid,
) -> bool {
    reads.authority_of.contains(&channel) || reads.involved_in.contains(&channel)
}

/// Convert a single NIP-01 filter into an [`EventQuery`] for the database.
///
/// Each filter is queried independently so that per-filter `limit` and time
/// windows are respected. Results are deduplicated by event ID in the caller.
///
/// `relay` is the relay's signing key. A group-state filter (39000–39003)
/// without `authors` reads only rows that key signed, which are all of them
/// ([`buzz_core::kind::is_relay_only_kind`]). The key lets the group-state
/// index `(community_id, kind, pubkey, d_tag, ...)` seek each `#d` value
/// instead of reading every group-state row of the kind.
fn filter_to_query_params(
    filter: &Filter,
    channel_id: Option<uuid::Uuid>,
    community: buzz_core::CommunityId,
    relay: &nostr::PublicKey,
) -> EventQuery {
    let kinds: Option<Vec<i32>> = filter.kinds.as_ref().map(|ks| {
        if ks.is_empty() {
            // kinds:[] means "match no kinds" — skip this filter entirely by
            // returning a sentinel that the DB query will produce zero rows for.
            // We use Some(vec![]) which the DB layer treats as "no matching kinds".
            vec![]
        } else {
            // Cast to i32 for Postgres INT column; safe because all Buzz kinds fit in i32.
            ks.iter().map(|k| k.as_u16() as i32).collect()
        }
    });
    // An empty `authors`, `ids` or tag set also matches nothing (NIP-01), but
    // the conversions below drop or ignore it, so COUNT would count without
    // it. Use the same sentinel, so every read answers it without a query.
    let matches_nothing = filter.authors.as_ref().is_some_and(|a| a.is_empty())
        || filter.ids.as_ref().is_some_and(|i| i.is_empty())
        || filter.generic_tags.values().any(|values| values.is_empty());
    let kinds = if matches_nothing { Some(vec![]) } else { kinds };

    let since = filter
        .since
        .and_then(|s| chrono::DateTime::from_timestamp(s.as_secs() as i64, 0));
    let until = filter
        .until
        .and_then(|u| chrono::DateTime::from_timestamp(u.as_secs() as i64, 0));
    let limit = i64::from(buzz_core::filter::clamp_limit(
        filter.limit,
        PAGE_LIMIT_MAX,
        PAGE_LIMIT_MAX,
    ));

    // Push author filter into SQL. Single-author uses the indexed `pubkey` column;
    // multi-author uses the `authors` IN-list pushdown added in the pure-nostr PR.
    //
    // A group-state read without `authors` defaults to the relay's key, which
    // signed every such row but one: a channel with a membership authority has
    // that key's kind:39002 as its member list (NIP-MA), so a read that wants
    // kind:39002 matches it too.
    let reads_member_lists = filter_reads_member_lists(filter);
    let (pubkey, authors) = match filter.authors.as_ref() {
        Some(a) if a.len() == 1 => (a.iter().next().map(|pk| pk.to_bytes().to_vec()), None),
        Some(a) if !a.is_empty() => (
            None,
            Some(
                a.iter()
                    .map(|pk| pk.to_bytes().to_vec())
                    .collect::<Vec<_>>(),
            ),
        ),
        None if super::system_channels::filter_is_group_state_only(filter) => {
            (Some(relay.to_bytes().to_vec()), None)
        }
        _ => (None, None),
    };
    let pubkey_is_relay_default =
        filter.authors.is_none() && super::system_channels::filter_is_group_state_only(filter);

    // Push event IDs into SQL via the `ids` IN-list pushdown.
    let ids = filter.ids.as_ref().and_then(|id_set| {
        if id_set.is_empty() {
            None
        } else {
            Some(
                id_set
                    .iter()
                    .map(|id| id.to_bytes().to_vec())
                    .collect::<Vec<_>>(),
            )
        }
    });

    // Push #e tag filter into SQL as an exact positional tag match.
    let e_tag_key = nostr::SingleLetterTag::lowercase(nostr::Alphabet::E);
    let e_tags = filter.generic_tags.get(&e_tag_key).and_then(|values| {
        if values.is_empty() {
            None
        } else {
            Some(values.iter().map(|v| v.to_string()).collect::<Vec<_>>())
        }
    });

    // Push #a (NIP-01 address) into SQL the same way, so references to an
    // addressable event, such as reactions to it, are matched before LIMIT.
    // An empty `#a` matches nothing, as in the NIP-01 post-filter.
    let a_tag_key = nostr::SingleLetterTag::lowercase(nostr::Alphabet::A);
    let a_tags = filter
        .generic_tags
        .get(&a_tag_key)
        .map(|values| values.iter().map(|v| v.to_string()).collect::<Vec<_>>());

    // Push single-value #p tag into SQL via event_mentions join.
    // This is critical for gift-wrap (kind:1059) and membership notification
    // queries where >500 events for other recipients would otherwise push
    // the caller's events past the LIMIT before post-filtering.
    let p_tag = nostr::SingleLetterTag::lowercase(nostr::Alphabet::P);
    let p_tag_hex = filter.generic_tags.get(&p_tag).and_then(|values| {
        if values.len() == 1 {
            values.iter().next().map(|v| v.to_string())
        } else {
            None
        }
    });

    // Push single-value #d tag into SQL via the d_tag column (NIP-33).
    // Critical for parameterized replaceable lookups (authors + kinds + #d)
    // where many events from the same author would push the target past LIMIT.
    //
    // Only push when the filter exclusively targets NIP-33 kinds (30000–39999),
    // because `d_tag` is only populated for those kinds. Non-NIP-33 events have
    // `d_tag = NULL`, so pushing `AND d_tag = $N` for a mixed-kind or kindless
    // filter would silently exclude non-NIP-33 rows that match via their tags.
    let filter_is_nip33_only = kinds.as_ref().is_some_and(|ks| {
        !ks.is_empty()
            && ks
                .iter()
                .all(|&k| buzz_core::kind::is_parameterized_replaceable(k as u32))
    });
    let d_tag_key = nostr::SingleLetterTag::lowercase(nostr::Alphabet::D);
    let (d_tag, d_tags) = if filter_is_nip33_only {
        let values = filter.generic_tags.get(&d_tag_key);
        match values.map(|v| v.len()) {
            Some(1) => (
                values.and_then(|vs| vs.iter().next().map(|v| v.to_string())),
                None,
            ),
            Some(n) if n > 1 => (
                None,
                values.map(|vs| vs.iter().map(|v| v.to_string()).collect::<Vec<_>>()),
            ),
            _ => (None, None),
        }
    } else {
        (None, None)
    };
    // NIP-AR revisions and removals carry their stable identity in `d` but are
    // not NIP-33, so `d_tag` stays NULL; match the tag on artifact rows before
    // `LIMIT` whenever the filter can select them.
    let filter_can_match_artifacts = kinds.as_ref().is_none_or(|ks| {
        ks.iter()
            .any(|k| buzz_db::event::ARTIFACT_KINDS.contains(k))
    });
    let d_tag_values = filter_can_match_artifacts
        .then(|| filter.generic_tags.get(&d_tag_key))
        .flatten()
        .filter(|values| !values.is_empty())
        .map(|values| values.iter().map(|v| v.to_string()).collect());

    let mut tag_values = group_state_tag_values(filter);
    tag_values.extend(profile_tag_values(filter));
    // NIP-CL: a membership notice's `#t` is its channel type. SQL keeps only
    // the types this filter may see; a filter without `#t` sees legacy types.
    let notice_channel_types = buzz_core::filter::notice_channel_types(filter);
    // NIP-CW: a filter with `#p` is never a plain thread-reply read. Only a
    // single value reaches SQL as `p_tag_hex`, so mark every `#p` filter here.
    let exact_match = filter.generic_tags.contains_key(&p_tag);

    EventQuery {
        notice_channel_types,
        exact_match,
        channel_id,
        kinds,
        pubkey,
        authority_lists: pubkey_is_relay_default && reads_member_lists,
        since,
        until,
        limit: Some(limit),
        p_tag_hex,
        d_tag,
        d_tags,
        authors,
        ids,
        e_tags,
        a_tags,
        d_tag_values,
        tag_values,
        ..EventQuery::for_community(community)
    }
}

/// Push every tag constraint of `filter` that `filter_to_query_params` leaves
/// to the NIP-01 post-filter into `query`'s SQL, so it applies before `LIMIT`.
/// A mentions read (the `buzz:mentions` filter) cuts its page at the limit
/// in SQL, so a constraint evaluated only afterwards, such as an extra `#t`
/// value, would leave a page short while older matches exist, and a client
/// would stop paging.
///
/// Each tag is the exact NIP-01 match the post-filter makes (tag name, first
/// value in the set), through the same GIN-prefiltered containment as
/// `tag_values` elsewhere. Left out: `#h`, the channel scope; `#e`, `#a` and a
/// single `#p`, which `filter_to_query_params` already matches; a `#d` it
/// already pushed; and a multi-value `#p`, which the post-filter reads
/// without a workflow's owner attribution, so a plain tag match would not be
/// the same predicate.
pub(crate) fn push_remaining_tag_values(query: &mut EventQuery, filter: &Filter) {
    for (key, values) in &filter.generic_tags {
        let name = key.to_string();
        let pushed = match key.as_char() {
            'h' | 'e' | 'a' => true,
            'p' if key.is_lowercase() => true,
            'd' if key.is_lowercase() => {
                query.d_tag.is_some() || query.d_tags.is_some() || query.d_tag_values.is_some()
            }
            _ => false,
        };
        if pushed
            || values.is_empty()
            || query
                .tag_values
                .iter()
                .any(|(existing, _)| *existing == name)
        {
            continue;
        }
        query
            .tag_values
            .push((name, values.iter().map(|value| value.to_string()).collect()));
    }
}

/// `#t` (channel type and labels) and `#P` (creator) values to match in SQL
/// before `LIMIT`, when every filter kind is a relay-signed group-state kind
/// (39000–39003). Without this, a page of the newest group-state events is
/// read first and the tag match runs after it, so a selective
/// `{kinds:[39000], #t:[<label>], limit:n}` can return fewer than `n`
/// matches, or none, while older matches exist.
///
/// The SQL match is exact NIP-01 tag matching (see
/// [`EventQuery::tag_values`]), so no false candidate can take a place in
/// the page. The caller's NIP-01 post-filter still runs on each event.
fn group_state_tag_values(filter: &Filter) -> Vec<(String, Vec<String>)> {
    if !super::system_channels::filter_is_group_state_only(filter) {
        return Vec::new();
    }
    [
        nostr::SingleLetterTag::lowercase(nostr::Alphabet::T),
        nostr::SingleLetterTag::uppercase(nostr::Alphabet::P),
    ]
    .into_iter()
    .filter_map(|key| {
        let values = filter.generic_tags.get(&key)?;
        (!values.is_empty()).then(|| {
            (
                key.to_string(),
                values.iter().map(|value| value.to_string()).collect(),
            )
        })
    })
    .collect()
}

/// Tag values to match in SQL before `LIMIT` when every filter kind is
/// kind:0 (profile metadata). Without this, a page of the newest profiles is
/// read first and the tag match runs after it, so a selective
/// `{kinds:[0], #t:[<tag>], limit:n}` can return fewer than `n` matches, or
/// none, while older matches exist.
///
/// Returns every tag `filter_to_query_params` does not already match in SQL:
/// `#h` is the channel scope, `#e` and `#a` are exact tag matches, and a
/// single `#p` reads `event_mentions`. As in [`group_state_tag_values`], the
/// match is exact NIP-01 tag matching, and the caller's NIP-01 post-filter
/// still runs on each event.
fn profile_tag_values(filter: &Filter) -> Vec<(String, Vec<String>)> {
    let profile_only = filter.kinds.as_ref().is_some_and(|kinds| {
        !kinds.is_empty()
            && kinds
                .iter()
                .all(|kind| u32::from(kind.as_u16()) == buzz_core::kind::KIND_PROFILE)
    });
    if !profile_only {
        return Vec::new();
    }
    filter
        .generic_tags
        .iter()
        .filter(|(key, values)| {
            !values.is_empty()
                && match key.as_char() {
                    'h' | 'e' | 'a' => false,
                    'p' => values.len() > 1,
                    _ => true,
                }
        })
        .map(|(key, values)| {
            (
                key.to_string(),
                values.iter().map(|value| value.to_string()).collect(),
            )
        })
        .collect()
}

/// Push channel constraints into SQL before `LIMIT`.
///
/// A valid multi-value `#h` is narrowed to the requested channels the reader
/// may access. Invalid values are ignored, and an empty authorized result is an
/// explicit match-nothing scope rather than a global query. Filters without
/// `#h` retain the full accessible-channel scope plus global events.
pub(crate) fn apply_channel_scope_to_query(
    query: &mut EventQuery,
    filter: &Filter,
    channel_id: Option<uuid::Uuid>,
    accessible_channels: &[uuid::Uuid],
) {
    if channel_id.is_some() {
        return;
    }

    let h_tag = nostr::SingleLetterTag::lowercase(nostr::Alphabet::H);
    if let Some(values) = filter.generic_tags.get(&h_tag) {
        let accessible: HashSet<_> = accessible_channels.iter().collect();
        query.channel_ids = Some(
            values
                .iter()
                .filter_map(|value| value.parse::<uuid::Uuid>().ok())
                .filter(|requested| accessible.contains(requested))
                .collect(),
        );
        query.channel_ids_include_global = false;
    } else {
        query.channel_ids = Some(accessible_channels.to_vec());
    }
}

/// Extract the complete channel set when every filter is explicitly #h-scoped.
/// `None` means at least one filter is community-global.
///
/// The aggregate value count is checked before UUID parsing or membership I/O;
/// duplicate and malformed values still consume the request budget.
pub(crate) fn extract_channel_ids_from_filters_limited(
    filters: &[Filter],
) -> Result<Option<Vec<uuid::Uuid>>, ()> {
    let h_tag = nostr::SingleLetterTag::lowercase(nostr::Alphabet::H);
    let value_count = filters.iter().try_fold(0usize, |count, filter| {
        let additional = filter
            .generic_tags
            .get(&h_tag)
            .map_or(0, |values| values.len());
        count.checked_add(additional).ok_or(())
    })?;
    if value_count > MAX_EXPLICIT_CHANNEL_VALUES {
        return Err(());
    }

    Ok(extract_channel_ids_from_filters(filters))
}

/// Extract the complete channel set without applying the aggregate request budget.
/// Callers that can trigger I/O must validate first with
/// [`extract_channel_ids_from_filters_limited`].
pub(crate) fn extract_channel_ids_from_filters(filters: &[Filter]) -> Option<Vec<uuid::Uuid>> {
    let h_tag = nostr::SingleLetterTag::lowercase(nostr::Alphabet::H);
    let mut seen = HashSet::new();
    let mut channel_ids = Vec::new();
    for filter in filters {
        let values = filter.generic_tags.get(&h_tag)?;
        for value in values {
            if let Ok(channel_id) = value.parse::<uuid::Uuid>() {
                if seen.insert(channel_id) {
                    channel_ids.push(channel_id);
                }
            }
        }
    }
    Some(channel_ids)
}

fn filters_are_huddle_liveness_only(filters: &[Filter]) -> bool {
    !filters.is_empty()
        && filters.iter().all(|filter| {
            filter.kinds.as_ref().is_some_and(|kinds| {
                kinds.len() == 1
                    && kinds
                        .iter()
                        .all(|kind| kind.as_u16() as u32 == KIND_HUDDLE_LIVENESS)
            })
        })
}

fn huddle_liveness_session_ids(filters: &[Filter]) -> Vec<uuid::Uuid> {
    let d_tag = nostr::SingleLetterTag::lowercase(nostr::Alphabet::D);
    let mut session_ids = Vec::new();
    for filter in filters {
        if let Some(values) = filter.generic_tags.get(&d_tag) {
            for value in values {
                if let Ok(session_id) = value.parse::<uuid::Uuid>() {
                    if !session_ids.contains(&session_id) {
                        session_ids.push(session_id);
                    }
                }
            }
        }
    }
    session_ids.truncate(MAX_HUDDLE_LIVENESS_SESSIONS);
    session_ids
}

async fn handle_huddle_liveness_req(
    sub_id: &str,
    owner: u64,
    filters: &[Filter],
    parent_channel_ids: &[uuid::Uuid],
    conn: &ConnectionState,
    state: &AppState,
    access: &mut crate::access::ReadLog,
) {
    if parent_channel_ids.is_empty() {
        super::close::close_if_owner(
            sub_id,
            owner,
            Some("restricted: huddle liveness requires an authorized #h channel"),
            conn,
            state,
        )
        .await;
        access.deny("not_channel_member");
        return;
    }

    let session_ids = huddle_liveness_session_ids(filters);
    // P1-a instrumentation: increments before the DB boundary so the witness
    // can confirm the query was (or was not) attempted. [nip_fi_test_hooks::liveness_query_counter]
    #[cfg(test)]
    crate::nip_fi_test_hooks::before_liveness_query(conn.tenant.community());
    let linked_sessions = match state
        .db
        .huddle_started_links(
            buzz_db::Scope::Channels(conn.tenant.community(), parent_channel_ids.to_vec()),
            &session_ids,
        )
        .await
    {
        Ok(links) => links,
        Err(error) => {
            warn!(
                error_kind = %error.kind(),
                "Huddle liveness linkage batch failed"
            );
            super::close::close_if_owner(sub_id, owner, Some(DATABASE_ERROR_CLOSED), conn, state)
                .await;
            access.error("database_error");
            return;
        }
    };

    for (session_id, parent_channel_id, _creator) in linked_sessions {
        let generation = if let Some(mesh) = state.mesh() {
            match mesh
                .directory
                .lookup(conn.tenant.community(), session_id)
                .await
            {
                Ok(Some(lease)) if lease.profile == buzz_relay_mesh::Profile::HuddleControl => {
                    lease.generation.to_string()
                }
                Ok(_) => continue,
                Err(error) => {
                    warn!(session_id = %session_id, "Huddle liveness lease lookup failed: {error}");
                    super::close::close_if_owner(
                        sub_id,
                        owner,
                        Some("error: liveness unavailable"),
                        conn,
                        state,
                    )
                    .await;
                    access.error("liveness_unavailable");
                    return;
                }
            }
        } else if state
            .audio_rooms
            .get(conn.tenant.community(), session_id)
            .is_some_and(|room| !room.is_empty())
        {
            state.huddle_liveness_generation.to_string()
        } else {
            continue;
        };

        let session = session_id.to_string();
        let parent = parent_channel_id.to_string();
        let tags = match (
            nostr::Tag::parse(["d", session.as_str()]),
            nostr::Tag::parse(["h", parent.as_str()]),
        ) {
            (Ok(d), Ok(h)) => vec![d, h],
            _ => continue,
        };
        let content = serde_json::json!({
            "ephemeral_channel_id": session,
            "generation": generation,
        })
        .to_string();
        let event = match nostr::EventBuilder::new(
            nostr::Kind::Custom(KIND_HUDDLE_LIVENESS as u16),
            content,
        )
        .tags(tags)
        .sign_with_keys(&state.relay_keypair)
        {
            Ok(event) => event,
            Err(error) => {
                warn!(session_id = %session_id, "Huddle liveness signing failed: {error}");
                super::close::close_if_owner(
                    sub_id,
                    owner,
                    Some("error: signing failed"),
                    conn,
                    state,
                )
                .await;
                access.error("signing_failed");
                return;
            }
        };
        let frame = RelayMessage::event(sub_id, &event);
        if !super::close::send_if_owner(sub_id, owner, frame, conn).await {
            return;
        }
        access.queued_one();
    }

    if super::close::send_if_owner(sub_id, owner, RelayMessage::eose(sub_id), conn).await {
        access.served();
    }
}

/// Admit and claim `sub_id` for a live REQ in one step, as a handler run in
/// place would. `None` if the connection is closing or a newer request took
/// the ID between the two steps.
#[cfg(test)]
pub(crate) async fn claim_live_subscription(
    sub_id: &str,
    filters: Vec<(Filter, SubscriptionScope)>,
    conn: &ConnectionState,
    state: &AppState,
) -> Option<u64> {
    let owner = super::close::admit(sub_id, conn).await.ok()?;
    claim_admitted_live(sub_id, owner, filters, conn, state).await
}

/// Claim `sub_id` for the live REQ admitted with `owner`, under the lifecycle
/// lock: register for fan-out (replacing any same-ID entry), retain its
/// topics, and release the replaced scope's. Each filter carries its own
/// server-resolved live scope; the subscription retains each topic in their
/// union once. Returns `owner`, or `None` once the connection is closing or a
/// newer same-ID REQ or a `CLOSE` superseded this request — the caller then
/// exits silently.
pub(crate) async fn claim_admitted_live(
    sub_id: &str,
    owner: u64,
    filters: Vec<(Filter, SubscriptionScope)>,
    conn: &ConnectionState,
    state: &AppState,
) -> Option<u64> {
    let mut subs = conn.subscriptions.lock().await;
    if !super::close::claim_locked(&mut subs, sub_id, owner, conn) {
        return None;
    }
    let topics = SubscriptionScope::union(filters.iter().map(|(_, scope)| scope));
    // The per-connection limit is checked here, under the lifecycle lock that
    // serializes every claim on this connection, so concurrent REQs cannot
    // each pass a check made before the claim. The ID being replaced does not
    // count against it.
    if topics.is_addressed()
        && state
            .sub_registry
            .addressed_subscription_count(conn.conn_id, sub_id)
            >= crate::addressed::MAX_ADDRESSED_SUBSCRIPTIONS_PER_CONN
    {
        super::close::retire_locked(&mut subs, sub_id, conn, state).await;
        if !conn.send(RelayMessage::closed(
            sub_id,
            crate::addressed::TOO_MANY_SUBSCRIPTIONS,
        )) {
            conn.cancel.cancel();
        }
        return None;
    }
    // A sync that held the ID stops; the registry entry and topics below are
    // replaced in place.
    state.artifact_syncs.remove(conn.conn_id, sub_id);
    if let AuthState::Authenticated(auth) = conn.auth_state_snapshot() {
        state
            .conn_manager
            .set_subscription_channel_scope(conn.conn_id, auth.channel_ids);
    }
    let replaced = state.sub_registry.register_filters_scoped(
        conn.tenant.community(),
        conn.conn_id,
        sub_id.to_string(),
        filters,
    );
    if topics.is_global() {
        state
            .pubsub
            .retain_topic(&conn.tenant, EventTopic::Global)
            .await;
    }
    for &channel_id in topics.channel_ids() {
        state
            .pubsub
            .retain_topic(&conn.tenant, EventTopic::Channel(channel_id))
            .await;
    }
    if topics.is_addressed() {
        super::close::retain_addressed_topics(state, conn.tenant.community()).await;
    }
    if let Some(replaced) = replaced {
        super::close::release_scope_topics(state, &conn.tenant, &replaced.scope).await;
    }
    Some(owner)
}

/// How long Redis may take to confirm the addressed and global topics.
const ADDRESSED_CONFIRM_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Wait until Redis confirms the addressed topic, and the global topic
/// that channel-less mentions arrive on, for this connection's community, on
/// the link epoch `at_claim` was read on and never a later one. A later change
/// of the epoch closes the subscription (see `artifact_sync::watch_link`), so
/// a subscription that passes here is live on an unbroken link from before its
/// history is read.
pub(super) async fn confirm_addressed_live(
    at_claim: buzz_pubsub::LinkState,
    conn: &ConnectionState,
    state: &AppState,
) -> bool {
    if !at_claim.up {
        return false;
    }
    let topics = [EventTopic::Addressed, EventTopic::Global];
    let confirm_all = futures_util::future::join_all(
        topics.map(|topic| state.pubsub.confirm_topic(&conn.tenant, topic)),
    );
    let Ok(confirmed) = tokio::time::timeout(ADDRESSED_CONFIRM_TIMEOUT, confirm_all).await else {
        return false;
    };
    confirmed
        .into_iter()
        .all(|epoch| epoch.is_ok_and(|epoch| epoch == at_claim.epoch))
}

/// Admit and claim `sub_id` for a one-shot REQ in one step, as a handler run
/// in place would.
#[cfg(test)]
async fn claim_search_subscription(
    sub_id: &str,
    conn: &ConnectionState,
    state: &AppState,
) -> Option<u64> {
    let owner = super::close::admit(sub_id, conn).await.ok()?;
    claim_admitted_one_shot(sub_id, owner, conn, state).await
}

/// Claim `sub_id` for a one-shot REQ admitted with
/// `owner`, under the lifecycle lock. Accepting it retires whatever holds the
/// ID (NIP-01 replacement), even though it never registers for fan-out. `None`
/// once the connection is closing or this request was superseded.
async fn claim_admitted_one_shot(
    sub_id: &str,
    owner: u64,
    conn: &ConnectionState,
    state: &AppState,
) -> Option<u64> {
    let mut subs = conn.subscriptions.lock().await;
    if !super::close::claim_locked(&mut subs, sub_id, owner, conn) {
        return None;
    }
    super::close::retire_holder_locked(sub_id, conn, state).await;
    Some(owner)
}

/// A read hit the server statement deadline. Sends `CLOSED` rather than `EOSE`
/// so clients don't treat the empty result as complete. CLOSED means the relay
/// dropped the sub (NIP-01) and clients won't `CLOSE` it, so it is retired in
/// the same lifecycle-lock critical section. A request a newer same-ID REQ
/// superseded owns nothing and says nothing.
async fn close_timed_out_subscription(
    sub_id: &str,
    owner: u64,
    conn: &ConnectionState,
    state: &AppState,
) {
    super::close::close_if_owner(sub_id, owner, Some(QUERY_TIMED_OUT_CLOSED), conn, state).await;
}

/// Stable CLOSED reason for a read cancelled by its server statement deadline.
/// Clients match it to skip retrying the same expensive query.
pub(crate) const QUERY_TIMED_OUT_CLOSED: &str = "error: query timed out";

/// CLOSED reason for any other failed DB read. Generic on purpose: the raw
/// error stays in the relay log, and clients treat it as retryable.
pub(crate) const DATABASE_ERROR_CLOSED: &str = "error: database error";

/// CLOSED reason for a failed REQ history read. A live mention REQ whose
/// history could not be read completely, for any reason, gets the retryable
/// live-unavailable reason NIP-LM tells clients to back off and resubscribe on.
fn history_read_closed_reason(e: &buzz_db::DbError, addressed: bool) -> &'static str {
    if addressed || e.is_live_history_unavailable() {
        crate::addressed::LIVE_UNAVAILABLE
    } else if e.is_statement_cancelled() {
        QUERY_TIMED_OUT_CLOSED
    } else {
        DATABASE_ERROR_CLOSED
    }
}

/// CLOSED reason for a NIP-50 search the search service could not answer
/// (e.g. the read replica it queries is down).
pub(crate) const SEARCH_FAILED_CLOSED: &str = "error: search failed";

/// CLOSED reason for a failed NIP-50 search: a search that ran out of time
/// (the Postgres statement timeout or an OpenSearch timeout) gets the stable
/// timeout reason, like any other cancelled read; anything else is the
/// retryable [`SEARCH_FAILED_CLOSED`].
fn search_closed_reason(e: &buzz_search::SearchError) -> &'static str {
    if e.is_timeout() {
        QUERY_TIMED_OUT_CLOSED
    } else {
        SEARCH_FAILED_CLOSED
    }
}

/// CLOSED reason for a failed one-shot DB read (COUNT): a statement cancel gets
/// the stable timeout reason; anything else keeps the raw error.
pub(crate) fn db_read_closed_reason(e: &buzz_db::DbError) -> String {
    if e.is_statement_cancelled() {
        QUERY_TIMED_OUT_CLOSED.to_string()
    } else {
        format!("error: {e}")
    }
}

fn extract_channel_id_from_filters(filters: &[Filter]) -> Option<uuid::Uuid> {
    let mut found_id: Option<uuid::Uuid> = None;
    for f in filters {
        let mut filter_has_channel = false;
        for (tag_key, tag_values) in f.generic_tags.iter() {
            let key = tag_key.to_string();
            if key == "h" {
                for val in tag_values {
                    if let Ok(id) = val.parse::<uuid::Uuid>() {
                        filter_has_channel = true;
                        match found_id {
                            Some(existing) if existing != id => {
                                // Multiple distinct channel IDs — fall back to global.
                                return None;
                            }
                            _ => found_id = Some(id),
                        }
                    }
                }
            }
        }
        if !filter_has_channel {
            // This filter has no channel constraint — the subscription is global.
            return None;
        }
    }
    found_id
}

/// Most `#p` values one kind-24200 filter may name when it names agents the
/// reader owns. It bounds the ownership read a REQ can cause.
pub(crate) const MAX_OBSERVER_CONTROL_AGENTS: usize = 64;

/// Whether `filter` names kinds explicitly and its only P-gated kind is
/// `KIND_AGENT_OBSERVER_FRAME`. Only such a filter may name agents the reader
/// owns in `#p` (NIP-AO control frames); a kindless filter or one that also
/// names another P-gated kind keeps the reader-only rule.
fn is_observer_control_filter(filter: &Filter) -> bool {
    filter.kinds.as_ref().is_some_and(|kinds| {
        let kinds = || kinds.iter().map(|kind| kind.as_u16() as u32);
        kinds().any(|kind| kind == KIND_AGENT_OBSERVER_FRAME)
            && kinds()
                .all(|kind| kind == KIND_AGENT_OBSERVER_FRAME || !P_GATED_KINDS.contains(&kind))
    })
}

/// The `#p` pubkeys, other than the reader, that kind-24200 filters name and
/// that ownership could admit. Every other REQ yields none and so pays no
/// ownership read. Filters over [`MAX_OBSERVER_CONTROL_AGENTS`] are skipped:
/// the gate rejects them anyway.
pub(crate) fn observer_control_candidates(
    filters: &[Filter],
    authed_pubkey_hex: &str,
) -> Vec<nostr::PublicKey> {
    let p_tag = nostr::SingleLetterTag::lowercase(nostr::Alphabet::P);
    let mut candidates = Vec::new();
    for filter in filters {
        if !is_observer_control_filter(filter)
            || filter.ids.as_ref().is_some_and(|ids| !ids.is_empty())
        {
            continue;
        }
        let Some(values) = filter.generic_tags.get(&p_tag) else {
            continue;
        };
        if values.len() > MAX_OBSERVER_CONTROL_AGENTS {
            continue;
        }
        for value in values {
            if value == authed_pubkey_hex {
                continue;
            }
            if let Ok(pubkey) = nostr::PublicKey::from_hex(value) {
                if !candidates.contains(&pubkey) {
                    candidates.push(pubkey);
                }
            }
        }
    }
    candidates
}

/// Of `candidates`, the agents `owner` owns in `community`, as lowercase hex.
///
/// An owner link never changes once made, so a cached `true` in
/// `observer_owner_cache` is final. The rest are asked in one
/// `owned_agents_among` read, bounded by the caller's candidates; only `true`
/// is cached, since a missing link may just not be made yet. No candidates
/// means no read, which keeps a mass reconnect to at most one read per REQ
/// that names agents.
pub(crate) async fn owned_agents_cached(
    state: &AppState,
    community: buzz_core::CommunityId,
    owner: &[u8],
    candidates: Vec<nostr::PublicKey>,
) -> Result<HashSet<String>, buzz_db::DbError> {
    let key = |agent: &nostr::PublicKey| (community, agent.to_bytes().to_vec(), owner.to_vec());
    let (owned, unknown): (Vec<_>, Vec<_>) = candidates
        .into_iter()
        .partition(|agent| state.observer_owner_cache.get(&key(agent)) == Some(true));
    let mut owned: HashSet<String> = owned.iter().map(nostr::PublicKey::to_hex).collect();
    if !unknown.is_empty() {
        let bytes: Vec<Vec<u8>> = unknown.iter().map(|a| a.to_bytes().to_vec()).collect();
        let linked = state
            .db
            .owned_agents_among(buzz_db::Scope::Home(community), owner, &bytes)
            .await?;
        for agent in unknown {
            if linked.iter().any(|pubkey| pubkey[..] == agent.to_bytes()) {
                state.observer_owner_cache.insert(key(&agent), true);
                owned.insert(agent.to_hex());
            }
        }
    }
    Ok(owned)
}

/// The P-gate with the reader-only rule: every `#p` value must be the reader.
/// COUNT and the HTTP bridge use it; a live REQ uses
/// [`p_gated_filters_authorized_for_owner`].
pub(crate) fn p_gated_filters_authorized(filters: &[Filter], authed_pubkey_hex: &str) -> bool {
    p_gated_filters_authorized_for_owner(filters, authed_pubkey_hex, &HashSet::new())
}

/// Authorize filters that can match a P-gated kind. Each such filter's `#p`
/// values must all be the reader, except that a filter whose only P-gated kind
/// is `KIND_AGENT_OBSERVER_FRAME` may also name agents in `owned_agents`, at
/// most [`MAX_OBSERVER_CONTROL_AGENTS`] values (NIP-AO: an owner's connection
/// receives the control frames it sends to its agents). One failing filter
/// fails them all.
pub(crate) fn p_gated_filters_authorized_for_owner(
    filters: &[Filter],
    authed_pubkey_hex: &str,
    owned_agents: &HashSet<String>,
) -> bool {
    let p_tag = nostr::SingleLetterTag::lowercase(nostr::Alphabet::P);
    filters.iter().all(|filter| {
        let can_match_p_gated = filter.kinds.as_ref().is_none_or(|ks| {
            ks.iter()
                .any(|kind| P_GATED_KINDS.contains(&(kind.as_u16() as u32)))
        });
        if !can_match_p_gated {
            return true;
        }

        // The `ids` exemption ("knowing the id implies authorization") is only
        // safe for kinds whose id is author-bound or whose content is encrypted.
        // KIND_DM_VISIBILITY is relay-signed (id not author-bound) and exposes
        // plaintext private hide choices, so its `#p` owner check MUST hold even
        // when `ids` is present. KIND_AGENT_TURN_METRIC events are long-lived
        // and their cleartext envelope (pubkey, agent tag, created_at) leaks
        // turn-activity metadata — knowing an event id is NOT authorization
        // (NIP-AM §Relay Behavior). Membership notices are relay-signed and
        // name the target and channel. All of these are RESULT_GATED_KINDS.
        // Only filters that explicitly name the kind lose the exemption — a
        // kindless `ids` lookup is admitted and then gated per result by
        // `reader_authorized_for_event`.
        let explicitly_no_ids_exemption = filter.kinds.as_ref().is_some_and(|ks| {
            ks.iter()
                .any(|kind| RESULT_GATED_KINDS.contains(&(kind.as_u16() as u32)))
        });
        if !explicitly_no_ids_exemption && filter.ids.as_ref().is_some_and(|ids| !ids.is_empty()) {
            return true;
        }

        filter.generic_tags.get(&p_tag).is_some_and(|values| {
            if values.is_empty() {
                return false;
            }
            if values.iter().all(|value| value == authed_pubkey_hex) {
                return true;
            }
            is_observer_control_filter(filter)
                && values.len() <= MAX_OBSERVER_CONTROL_AGENTS
                && values
                    .iter()
                    .all(|value| value == authed_pubkey_hex || owned_agents.contains(value))
        })
    })
}

/// Authorize read access for filters that can match KIND_AGENT_ENGRAM events.
///
/// NIP-AE engrams are global (no channel scope) and have encrypted content,
/// but their public `#p` (owner) and timestamps still leak who-pairs-with-whom
/// plus write-activity patterns. Only the agent (the event's author) or the
/// owner (the `#p` value) should be able to enumerate them.
///
/// A filter is authorized when at least one of:
///   - `authors` is non-empty and every entry equals the authed pubkey
///     (the agent reading its own engrams), OR
///   - `#p` is non-empty and every entry equals the authed pubkey
///     (the owner reading engrams addressed to them).
///
/// Filters with explicit `ids` are exempt — knowing the event id already
/// implies authorization (the engram event id is itself derived from the
/// signed envelope, which only the agent could have produced).
///
/// Mixed-kind filters (e.g. `{kinds:[30174, 9]}`) are evaluated under this
/// gate when KIND_AGENT_ENGRAM is present; matching events of other kinds in
/// the same filter is also restricted, but that is the conservative choice
/// — clients should query engrams in a dedicated filter.
pub(crate) fn engram_filters_authorized(filters: &[Filter], authed_pubkey_hex: &str) -> bool {
    let p_tag = nostr::SingleLetterTag::lowercase(nostr::Alphabet::P);
    filters.iter().all(|filter| {
        // Specific-event lookups don't fish.
        if filter.ids.as_ref().is_some_and(|ids| !ids.is_empty()) {
            return true;
        }

        let can_match_engram = filter
            .kinds
            .as_ref()
            .is_none_or(|ks| ks.iter().any(|k| k.as_u16() as u32 == KIND_AGENT_ENGRAM));
        if !can_match_engram {
            return true;
        }

        let authors_ok = filter.authors.as_ref().is_some_and(|authors| {
            !authors.is_empty()
                && authors
                    .iter()
                    .all(|a| a.to_hex().eq_ignore_ascii_case(authed_pubkey_hex))
        });
        if authors_ok {
            return true;
        }

        filter.generic_tags.get(&p_tag).is_some_and(|values| {
            !values.is_empty() && values.iter().all(|v| v == authed_pubkey_hex)
        })
    })
}

/// Returns `true` if the filter CAN match any kind in [`SHARED_GATED_KINDS`] —
/// meaning it either has no `kinds` constraint (wildcard) or explicitly includes
/// one of them.
///
/// Used by the COUNT handler to force the per-event fallback path, which calls
/// `is_unshared_gated_event` on each row. The fast SQL `count_events()` path
/// has no per-event access check, so it would over-count foreign unshared
/// events — leaking the existence of private persona/team-catalog activity even
/// without returning content.
pub(crate) fn filter_can_match_shared_gated_kinds(filter: &Filter) -> bool {
    filter.kinds.as_ref().is_none_or(|ks| {
        ks.iter()
            .any(|k| SHARED_GATED_KINDS.contains(&(k.as_u16() as u32)))
    })
}

/// Returns `true` if the filter CAN match result-gated kinds — meaning it
/// either has no `kinds` constraint (wildcard) or includes at least one kind
/// that carries a per-event result-level read gate (`RESULT_GATED_KINDS`).
///
/// Used by the COUNT handler to force the per-event fallback path instead of
/// the fast SQL `count_events()`, which cannot enforce the owner-only result
/// gate. An existence count leaks private event activity even though no content
/// is returned, violating the NIP-AM / NIP-DM requirement that knowing an id
/// MUST NOT grant access.
pub(crate) fn filter_can_match_result_gated_kinds(filter: &Filter) -> bool {
    filter.kinds.as_ref().is_none_or(|ks| {
        ks.iter()
            .any(|k| RESULT_GATED_KINDS.contains(&(k.as_u16() as u32)))
    })
}

/// Returns `true` if a result-gated-kind COUNT filter can safely use the fast
/// SQL pushdown path — specifically, when the filter's `#p` tag is non-empty
/// and every entry equals the authenticated reader's pubkey.
///
/// In that case the SQL `WHERE #p = self` pushdown scopes the query to the
/// reader's own events, so the fast path cannot leak another owner's event
/// existence. This mirrors the owner's own subscription pattern from the NIP:
/// `{kinds:[44200], #p:[self]}`.
///
/// When this returns `false`, the COUNT handler MUST use the per-event fallback
/// and apply `reader_authorized_for_event` on each row.
pub(crate) fn result_gated_count_safe_for_pushdown(
    filter: &Filter,
    authed_pubkey_hex: &str,
) -> bool {
    let p_tag = nostr::SingleLetterTag::lowercase(nostr::Alphabet::P);
    filter
        .generic_tags
        .get(&p_tag)
        .is_some_and(|values| !values.is_empty() && values.iter().all(|v| v == authed_pubkey_hex))
}

/// Returns `true` if the event is author-only (see
/// [`buzz_core::kind::is_author_only_event_kind`]) and the requester is NOT the
/// author. Used as a per-event filter during historical delivery and fan-out
/// to silently omit unauthorized events from mixed-kind result sets.
pub(crate) fn is_author_only_event(event: &nostr::Event, requester_pubkey_bytes: &[u8]) -> bool {
    buzz_core::kind::is_author_only_event_kind(event)
        && event.pubkey.to_bytes() != requester_pubkey_bytes
}

/// Combined per-event result-visibility check for all gated event classes.
///
/// Returns `true` if the `event` should be delivered to / counted for the
/// reader identified by `requester_pubkey_bytes` (raw 32-byte public key).
/// Returns `false` and the event must be silently omitted if any of the
/// following hold:
///
/// 1. **Author-only kinds** (`AUTHOR_ONLY_KINDS`, e.g. kind 30300/30350): only
///    the author may read their own events.
/// 2. **Shared-gate** (`SHARED_GATED_KINDS`, e.g. kind 30175/30178 without
///    `["shared","true"]`): the event is only visible to the author unless
///    explicitly opted into sharing.
/// 3. **Result-gated kinds** (kind 44200/30622 etc.): `reader_authorized_for_event`
///    carries the per-event ownership check.
///
/// The hex representation required by `reader_authorized_for_event` is derived
/// internally so callers cannot supply inconsistent byte/hex identities.
///
/// Call this from every read surface — both WS (REQ/COUNT/fan-out) and HTTP
/// (NIP-98 `/query`, `/count`, FTS search) — instead of inlining the three
/// individual predicates at each site.
pub(crate) fn event_visible_to_reader(event: &nostr::Event, requester_pubkey_bytes: &[u8]) -> bool {
    if is_author_only_event(event, requester_pubkey_bytes) {
        return false;
    }
    if is_unshared_gated_event(event, requester_pubkey_bytes) {
        return false;
    }
    let requester_pubkey_hex = hex::encode(requester_pubkey_bytes);
    if !buzz_core::filter::reader_authorized_for_event(event, &requester_pubkey_hex) {
        return false;
    }
    true
}

/// Pre-filter authorization for filters that exclusively target author-only kinds.
///
/// If a filter targets ONLY author-only kinds (e.g. `{kinds:[30300]}`), the
/// `authors` field MUST contain only the requester's pubkey. Otherwise the relay
/// would execute a DB query guaranteed to return zero results after per-event
/// filtering — wasting resources and potentially leaking timing information.
///
/// For unauthenticated single-kind 30300 requests, the WS handler closes with
/// `auth-required:`. For authenticated requests targeting another author's
/// reminders, the WS handler closes with `restricted:`.
///
/// Mixed-kind filters (e.g. `{kinds:[30300, 9]}`) pass this gate — the per-event
/// filter in the delivery loop handles the author-only omission.
pub(crate) fn author_only_filters_authorized(filters: &[Filter], authed_pubkey_hex: &str) -> bool {
    filters.iter().all(|filter| {
        let targets_only_author_only = filter.kinds.as_ref().is_some_and(|ks| {
            !ks.is_empty()
                && ks
                    .iter()
                    .all(|k| AUTHOR_ONLY_KINDS.contains(&(k.as_u16() as u32)))
        });
        if !targets_only_author_only {
            return true;
        }
        // Filter exclusively targets author-only kinds — require authors=[self].
        filter.authors.as_ref().is_some_and(|authors| {
            !authors.is_empty()
                && authors
                    .iter()
                    .all(|a| a.to_hex().eq_ignore_ascii_case(authed_pubkey_hex))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{Alphabet, Filter, SingleLetterTag};

    /// A fixed relay signing key for query construction tests.
    fn test_relay() -> nostr::PublicKey {
        nostr::Keys::parse(&"01".repeat(32))
            .expect("relay key")
            .public_key()
    }

    /// [`filter_to_query_params`] with [`test_relay`].
    fn query_params(
        filter: &Filter,
        channel_id: Option<uuid::Uuid>,
        community: buzz_core::CommunityId,
    ) -> EventQuery {
        filter_to_query_params(filter, channel_id, community, &test_relay())
    }

    /// A filter that reads no kind:39000, or a reader with no grant, leaves the
    /// query as it was: nothing is copied or narrowed. A filter that names no
    /// channel shares the reader's set itself (the same `Arc`, no clone of its
    /// table), and one that names channels gets only a set of those.
    /// Mutation: clone the grants before checking the kinds, or narrow with no
    /// names → the sharing and the untouched query assertions are RED.
    #[test]
    fn a_grant_set_is_shared_and_never_copied_for_a_query_that_does_not_use_it() {
        let ids: Vec<uuid::Uuid> = (0..32).map(|_| uuid::Uuid::new_v4()).collect();
        let grants = std::sync::Arc::new(buzz_db::GrantSet::from_ids(ids.clone()));
        let relay = nostr::Keys::generate().public_key();
        let community = buzz_core::CommunityId::from_uuid(uuid::Uuid::new_v4());
        let query_of = |json: serde_json::Value| {
            let filter: Filter = serde_json::from_value(json).unwrap();
            let params = filter_to_query_params(&filter, None, community, &relay);
            (filter, params)
        };
        let granted = |json: serde_json::Value, grants: &std::sync::Arc<buzz_db::GrantSet>| {
            let (filter, mut params) = query_of(json);
            grant_group_metadata(&mut params, &filter, grants, &[]);
            params.group_metadata_channels
        };
        // Kinds that read no kind:39000: no set at all.
        assert!(granted(serde_json::json!({"kinds": [9]}), &grants).is_none());
        // No grant: none either, whatever the filter.
        let none = std::sync::Arc::new(buzz_db::GrantSet::new());
        assert!(granted(serde_json::json!({"kinds": [39000]}), &none).is_none());
        // No names: the reader's own set, shared.
        let shared = granted(serde_json::json!({"kinds": [39000]}), &grants).expect("granted");
        assert!(std::sync::Arc::ptr_eq(&shared, &grants));
        // Names: just those.
        let named = granted(
            serde_json::json!({"kinds": [39000], "#h": [ids[3].to_string()]}),
            &grants,
        )
        .expect("granted");
        assert_eq!(named.as_slice(), &[ids[3]]);
        assert!(!std::sync::Arc::ptr_eq(&named, &grants));
    }

    /// Naming thousands of channels against thousands of readable channels and
    /// grants is linear, not a scan of each list per name: 50,000 unreadable
    /// `#d` names among 50,000 grants (a full scan for every name) finish in a
    /// fraction of the time one quadratic pass of 2.5 billion comparisons
    /// would take, with a bound that leaves a slow machine an order of magnitude.
    /// Mutation: test `readable` and the grants with `contains` on the slices
    /// again → the bound is exceeded (RED).
    #[test]
    fn naming_many_channels_against_many_grants_is_not_quadratic() {
        let many = 50_000;
        let ids: Vec<uuid::Uuid> = (0..many).map(|_| uuid::Uuid::new_v4()).collect();
        let others: Vec<uuid::Uuid> = (0..many).map(|_| uuid::Uuid::new_v4()).collect();
        let named: Vec<String> = others.iter().map(|id| id.to_string()).collect();
        let by_d: Filter =
            serde_json::from_value(serde_json::json!({"kinds": [39000], "#d": named})).unwrap();
        let started = std::time::Instant::now();
        let grants = Grants {
            metadata: &buzz_db::GrantSet::from_ids(ids.clone()),
            lists: &buzz_db::GrantSet::new(),
            requests: &buzz_db::GrantSet::new(),
        };
        assert!(names_only_unreadable_channels(&by_d, &ids, &grants));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
    }

    /// A filter's grants narrow to the channels it names with `#h` and, for a
    /// group-state filter, with `#d`; a row has to match both, so each one
    /// narrows. A filter that names none keeps every grant.
    /// Mutation: skip the `#d` narrowing → the sibling channel stays granted
    /// (RED).
    #[test]
    fn a_metadata_grant_is_narrowed_to_the_channels_the_filter_names() {
        let (a, b) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let relay = nostr::Keys::generate().public_key();
        let community = buzz_core::CommunityId::from_uuid(uuid::Uuid::new_v4());
        let granted = |json: serde_json::Value| {
            let filter: Filter = serde_json::from_value(json).unwrap();
            let mut params = filter_to_query_params(&filter, None, community, &relay);
            grant_group_metadata(
                &mut params,
                &filter,
                &std::sync::Arc::new(buzz_db::GrantSet::from_ids([a, b])),
                &[],
            );
            params
                .group_metadata_channels
                .as_deref()
                .map(|granted| granted.as_slice().to_vec())
                .unwrap_or_default()
        };
        assert_eq!(
            granted(serde_json::json!({"kinds": [39000], "#d": [a.to_string()]})),
            vec![a]
        );
        assert_eq!(
            granted(serde_json::json!({"kinds": [39000], "#h": [b.to_string()]})),
            vec![b]
        );
        assert_eq!(
            granted(serde_json::json!({
                "kinds": [39000], "#h": [a.to_string(), b.to_string()], "#d": [b.to_string()]
            })),
            vec![b]
        );
        assert_eq!(granted(serde_json::json!({"kinds": [39000]})), vec![a, b]);
    }

    /// Each channel pin on a history query maps to the scope that names it.
    /// A filter naming a channel the reader has no read of for what it asks
    /// is skipped before its query. A private channel whose kind:39000 or
    /// kind:39002 the reader may read without the channel does not admit a
    /// filter for its other kinds; one that names no channel is never skipped. A
    /// filter that names channels with both `#h` and `#d` needs a readable
    /// channel under each: a readable `#h` channel does not admit a `#d` lookup
    /// of a private one, and the reverse.
    /// Mutation: ignore the kind in `Grants::covers` → the kind:39001 filter is
    /// queried (RED); drop the metadata or the list branch → its grant is lost
    /// (RED); take `#h` and `#d` names as one set again (`any` over both) → the
    /// sibling filter is queried (RED).
    #[test]
    fn a_filter_naming_only_unreadable_channels_is_not_queried() {
        let private = uuid::Uuid::new_v4();
        let readable = uuid::Uuid::new_v4();
        let filter = |json: serde_json::Value| -> Filter { serde_json::from_value(json).unwrap() };
        let by_h = |kinds: serde_json::Value, channel: uuid::Uuid| {
            filter(serde_json::json!({"kinds": kinds, "#h": [channel.to_string()]}))
        };
        let metadata = Grants {
            metadata: &buzz_db::GrantSet::from_ids([private]),
            ..Grants::default()
        };
        let lists = Grants {
            lists: &buzz_db::GrantSet::from_ids([private]),
            ..Grants::default()
        };
        let none = Grants::default();
        // The metadata grant admits the kind:39000 filter, the list grant the
        // kind:39002 one, and neither the other's, nor any other kind.
        for (grants, kind, skipped) in [
            (&metadata, 39000, false),
            (&metadata, 39001, true),
            (&metadata, 39002, true),
            (&lists, 39002, false),
            (&lists, 39000, true),
            (&lists, 9, true),
            (&none, 39000, true),
        ] {
            assert_eq!(
                names_only_unreadable_channels(
                    &by_h(serde_json::json!([kind]), private),
                    &[],
                    grants
                ),
                skipped,
                "kind {kind}"
            );
        }
        // A readable channel admits any kind; a mixed list is read for the readable one.
        assert!(!names_only_unreadable_channels(
            &by_h(serde_json::json!([9]), readable),
            &[readable],
            &none
        ));
        let both = filter(
            serde_json::json!({"kinds": [9], "#h": [private.to_string(), readable.to_string()]}),
        );
        assert!(!names_only_unreadable_channels(
            &both,
            &[readable],
            &metadata
        ));
        // Naming no channel is never skipped.
        assert!(!names_only_unreadable_channels(
            &filter(serde_json::json!({"kinds": [9]})),
            &[],
            &none
        ));
    }

    /// A filter with `#h` of a readable channel and `#d` of a private one is
    /// skipped, as is the reverse, though the union of its names holds a
    /// readable channel; with a readable channel under each tag it is read, and
    /// a metadata grant is readable under `#d`.
    /// Mutation: take `#h` and `#d` names as one set again → the first two
    /// cases are queried (RED).
    #[test]
    fn the_h_and_d_names_of_a_filter_are_each_checked() {
        let private = uuid::Uuid::new_v4();
        let readable = uuid::Uuid::new_v4();
        let filter = |json: serde_json::Value| -> Filter { serde_json::from_value(json).unwrap() };
        let mixed = |kinds: serde_json::Value, h: uuid::Uuid, d: uuid::Uuid| {
            filter(serde_json::json!({
                "kinds": kinds, "#h": [h.to_string()], "#d": [d.to_string()]
            }))
        };
        // A readable `#h` does not admit a private `#d`, and the reverse.
        assert!(names_only_unreadable_channels(
            &mixed(serde_json::json!([39000]), readable, private),
            &[readable],
            &Grants::default()
        ));
        assert!(names_only_unreadable_channels(
            &mixed(serde_json::json!([39000]), private, readable),
            &[readable],
            &Grants::default()
        ));
        // A readable channel under each tag is read.
        assert!(!names_only_unreadable_channels(
            &mixed(serde_json::json!([39000]), readable, readable),
            &[readable],
            &Grants::default()
        ));
        // The metadata grant is a read of the `#d` channel's kind:39000 only
        // while the `#h` side is readable too; for another kind it is not.
        assert!(!names_only_unreadable_channels(
            &mixed(serde_json::json!([39000]), readable, private),
            &[readable],
            &Grants {
                metadata: &buzz_db::GrantSet::from_ids([private]),
                ..Grants::default()
            }
        ));
        assert!(names_only_unreadable_channels(
            &mixed(serde_json::json!([39001]), readable, private),
            &[readable],
            &Grants {
                metadata: &buzz_db::GrantSet::from_ids([private]),
                ..Grants::default()
            }
        ));
        // `#d` of a filter that is not group-state only names no channel.
        assert!(!names_only_unreadable_channels(
            &mixed(serde_json::json!([39000, 9]), readable, private),
            &[readable],
            &Grants::default()
        ));
    }

    #[test]
    fn channel_scoped_query_names_every_key_it_reads() {
        let community = buzz_core::tenant::CommunityId::from_uuid(uuid::Uuid::new_v4());
        let readable = uuid::Uuid::new_v4();
        let unreadable = uuid::Uuid::new_v4();
        let h = SingleLetterTag::lowercase(Alphabet::H);
        let scoped = |filter: &Filter, accessible: &[uuid::Uuid]| {
            let mut query = EventQuery::for_community(community);
            apply_channel_scope_to_query(&mut query, filter, None, accessible);
            query.scope()
        };

        // No #h, readable channels: those channels plus channel-less rows.
        assert_eq!(
            scoped(&Filter::new(), &[readable]),
            buzz_db::Scope::Channels(community, vec![readable, buzz_db::HOME_CHANNEL_ID]),
        );
        // No #h, nothing readable: only channel-less rows.
        assert_eq!(
            scoped(&Filter::new(), &[]),
            buzz_db::Scope::Channels(community, vec![buzz_db::HOME_CHANNEL_ID]),
        );
        // Explicit #h narrowed to nothing readable: no keys at all.
        let only_unreadable = Filter::new().custom_tag(h, unreadable.to_string());
        assert_eq!(
            scoped(&only_unreadable, &[readable]),
            buzz_db::Scope::Channels(community, Vec::new()),
        );

        // One pinned channel.
        let mut query = EventQuery::for_community(community);
        query.channel_id = Some(readable);
        assert_eq!(query.scope(), buzz_db::Scope::Channel(community, readable));

        // No pin at all: every channel in the community.
        let query = EventQuery::for_community(community);
        assert_eq!(query.scope(), buzz_db::Scope::Community(community));
    }

    fn lifecycle_conn() -> (
        ConnectionState,
        tokio::sync::mpsc::Receiver<axum::extract::ws::Message>,
    ) {
        lifecycle_conn_with_buffer(8)
    }

    /// [`lifecycle_conn`] with an outbound buffer of `buffer` frames.
    fn lifecycle_conn_with_buffer(
        buffer: usize,
    ) -> (
        ConnectionState,
        tokio::sync::mpsc::Receiver<axum::extract::ws::Message>,
    ) {
        use std::sync::atomic::AtomicU8;
        let (send_tx, send_rx) = tokio::sync::mpsc::channel(buffer);
        let (ctrl_tx, _ctrl_rx) = tokio::sync::mpsc::channel(1);
        let community = buzz_core::tenant::CommunityId::from_uuid(uuid::Uuid::new_v4());
        let cancel = tokio_util::sync::CancellationToken::new();
        let conn = ConnectionState {
            refusal_budget: Default::default(),
            conn_id: uuid::Uuid::new_v4(),
            tenant: buzz_core::tenant::TenantContext::resolved(community, "t.local".to_string()),
            remote_addr: "127.0.0.1:1234".parse().expect("addr"),
            auth_state: std::sync::Mutex::new(AuthState::Failed),
            subscriptions: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            send_tx,
            ctrl_tx,
            terminal_ctrl_tx: tokio::sync::mpsc::channel(1).0,
            cancel: cancel.clone(),
            backpressure_count: Arc::new(AtomicU8::new(0)),
            grace_limit: 3,
            nip_fi_assertion: None,
            session_deadline: None,
            nip_fi_gate: crate::nip_fi_gate::SessionAdmissionGate::off_mode(cancel.clone()),
            community_control: crate::state::CommunityConnectionControl::new(cancel.clone()),
        };
        (conn, send_rx)
    }

    fn text_filters() -> Vec<Filter> {
        vec![Filter::new().kind(nostr::Kind::TextNote)]
    }

    /// Give every filter the same live scope: `channels`, or global.
    fn scoped(
        filters: &[Filter],
        channels: Option<&[uuid::Uuid]>,
    ) -> Vec<(Filter, SubscriptionScope)> {
        let scope = channels.map_or_else(SubscriptionScope::global, |channels| {
            SubscriptionScope::channels(channels.iter().copied())
        });
        filters
            .iter()
            .map(|filter| (filter.clone(), scope.clone()))
            .collect()
    }

    /// The owner token the lifecycle map holds for `sub_id`.
    async fn token(conn: &ConnectionState, sub_id: &str) -> Option<u64> {
        conn.subscriptions
            .lock()
            .await
            .get(sub_id)
            .map(|held| held.owner)
    }

    fn registered(state: &AppState, conn: &ConnectionState, sub_id: &str) -> bool {
        state
            .sub_registry
            .get_filters(conn.conn_id, sub_id)
            .is_some()
    }

    fn closed_frames(
        rx: &mut tokio::sync::mpsc::Receiver<axum::extract::ws::Message>,
    ) -> Vec<String> {
        std::iter::from_fn(|| rx.try_recv().ok())
            .map(|msg| match msg {
                axum::extract::ws::Message::Text(t) => t.to_string(),
                other => panic!("expected text frame, got {other:?}"),
            })
            .collect()
    }

    fn addressed_filters(recipients: usize) -> Vec<Filter> {
        let recipients: Vec<String> = (0..recipients)
            .map(|_| nostr::Keys::generate().public_key().to_hex())
            .collect();
        vec![Filter::new().kind(nostr::Kind::Custom(9)).custom_tags(
            nostr::SingleLetterTag::lowercase(nostr::Alphabet::P),
            recipients,
        )]
    }

    fn addressed_scope() -> Vec<SubscriptionScope> {
        vec![SubscriptionScope::default()
            .with_addressed(crate::subscription::AddressedAccess::default())]
    }

    async fn claim_addressed(
        sub_id: &str,
        conn: &ConnectionState,
        state: &AppState,
    ) -> Option<u64> {
        let filters = addressed_filters(1)
            .into_iter()
            .zip(addressed_scope())
            .collect();
        claim_live_subscription(sub_id, filters, conn, state).await
    }

    async fn addressed_refcount(state: &AppState, conn: &ConnectionState) -> usize {
        state
            .pubsub
            .topic_refcount(&conn.tenant, EventTopic::Addressed)
            .await
    }

    /// An addressed claim retains the addressed topic once, a same-ID
    /// replacement keeps them retained, and CLOSE releases them.
    ///
    /// Mutation: drop `retain_addressed_topics` from `claim_admitted_live` →
    /// the first count is 0. Drop the `is_addressed` branch from
    /// `release_scope_topics` → the last count stays 1.
    #[tokio::test]
    async fn addressed_claim_retains_the_topic_and_releases_it_on_close() {
        let state = crate::state::tests::test_state().await;
        let (conn, _rx) = lifecycle_conn();
        claim_addressed("m", &conn, &state).await.expect("claim");
        assert_eq!(addressed_refcount(&state, &conn).await, 1);
        claim_addressed("m", &conn, &state).await.expect("replace");
        assert_eq!(
            addressed_refcount(&state, &conn).await,
            1,
            "replacement is one holder"
        );
        // A second ID holds its own interest.
        claim_addressed("n", &conn, &state).await.expect("claim n");
        assert_eq!(addressed_refcount(&state, &conn).await, 2);

        // Replacing the ID with a plain subscription releases the topic.
        claim_live_subscription(
            "n",
            scoped(&text_filters(), Some(&[uuid::Uuid::new_v4()])),
            &conn,
            &state,
        )
        .await
        .expect("replace with a plain subscription");
        assert_eq!(addressed_refcount(&state, &conn).await, 1);

        let conn = Arc::new(conn);
        super::super::close::handle_close(
            "m".into(),
            Arc::clone(&conn),
            Arc::new((*state).clone()),
        )
        .await;
        assert_eq!(addressed_refcount(&state, &conn).await, 0);
    }

    /// A connection holds at most MAX_ADDRESSED_SUBSCRIPTIONS_PER_CONN
    /// addressed subscriptions: the next new ID is refused with CLOSED under
    /// the lifecycle lock and retains nothing, while replacing an ID at the
    /// limit is allowed.
    ///
    /// Mutation: drop the cap check from `claim_admitted_live` → the extra ID
    /// is claimed and no CLOSED is sent.
    #[tokio::test]
    async fn addressed_claims_are_capped_per_connection() {
        let state = crate::state::tests::test_state().await;
        let (conn, mut rx) = lifecycle_conn();
        let cap = crate::addressed::MAX_ADDRESSED_SUBSCRIPTIONS_PER_CONN;
        for n in 0..cap {
            claim_addressed(&format!("m{n}"), &conn, &state)
                .await
                .expect("within the cap");
        }
        let before = addressed_refcount(&state, &conn).await;
        assert!(claim_addressed("extra", &conn, &state).await.is_none());
        assert!(!registered(&state, &conn, "extra"));
        assert_eq!(token(&conn, "extra").await, None, "no lifecycle entry");
        assert_eq!(
            addressed_refcount(&state, &conn).await,
            before,
            "a refused claim retains nothing"
        );
        let frames = closed_frames(&mut rx);
        assert_eq!(frames.len(), 1, "{frames:?}");
        assert!(
            frames[0].contains("CLOSED") && frames[0].contains("too many live mention"),
            "{frames:?}"
        );
        claim_addressed("m0", &conn, &state)
            .await
            .expect("replacing an ID at the cap");
        assert_eq!(
            state
                .sub_registry
                .addressed_subscription_count(conn.conn_id, "-"),
            cap
        );
    }

    /// A conn authenticated for `handle_req`, on a state that serves live
    /// mentions when `enabled`.
    fn mentions_conn(
        state: &AppState,
        enabled: bool,
    ) -> (
        Arc<ConnectionState>,
        Arc<AppState>,
        tokio::sync::mpsc::Receiver<axum::extract::ws::Message>,
    ) {
        let (conn, rx) = lifecycle_conn();
        *conn.auth_state.lock().expect("auth state") =
            AuthState::Authenticated(buzz_auth::AuthContext {
                pubkey: nostr::Keys::generate().public_key(),
                scopes: Vec::new(),
                channel_ids: None,
                auth_method: buzz_auth::AuthMethod::Nip42,
                agent_owner_pubkey: None,
            });
        let mut state = state.clone();
        Arc::make_mut(&mut state.config).live_mentions_enabled = enabled;
        (Arc::new(conn), Arc::new(state), rx)
    }

    fn marked(filter: Filter) -> Filter {
        filter.custom_tag(
            nostr::SingleLetterTag::lowercase(nostr::Alphabet::T),
            crate::addressed::MARKER,
        )
    }

    /// Run `filters` as a REQ and return the one CLOSED reason it ends with.
    async fn refused_reason(
        state: &Arc<AppState>,
        conn: &Arc<ConnectionState>,
        rx: &mut tokio::sync::mpsc::Receiver<axum::extract::ws::Message>,
        filters: Vec<Filter>,
    ) -> String {
        let before = vec![None; filters.len()];
        handle_req(
            "m".into(),
            filters,
            before,
            Arc::clone(conn),
            Arc::clone(state),
        )
        .await;
        let frames = closed_frames(rx);
        assert_eq!(frames.len(), 1, "{frames:?}");
        let frame: serde_json::Value = serde_json::from_str(&frames[0]).expect("frame");
        assert_eq!(frame[0], "CLOSED", "{frame}");
        assert_eq!(frame[1], "m");
        assert!(
            state.sub_registry.get_filters(conn.conn_id, "m").is_none(),
            "a refused REQ registers nothing"
        );
        frame[2].as_str().expect("reason").to_owned()
    }

    /// A REQ that carries the marker is refused with a clear CLOSED when the
    /// relay does not serve live mentions, rather than opening a filter that
    /// can never match.
    ///
    /// Mutation: skip the `live_mentions_enabled` check in `handle_admitted_req`
    /// → the REQ passes validation and the reason is not "unsupported".
    #[tokio::test]
    async fn marked_req_is_refused_while_the_relay_does_not_serve_live_mentions() {
        let state = crate::state::tests::test_state().await;
        let (conn, state, mut rx) = mentions_conn(&state, false);
        let reason = refused_reason(
            &state,
            &conn,
            &mut rx,
            vec![marked(addressed_filters(1).remove(0))],
        )
        .await;
        assert_eq!(reason, crate::addressed::NOT_ENABLED);
    }

    /// An addressed filter beside any other filter in the REQ is refused; so is
    /// one over the `#p` budget.
    ///
    /// Mutation: let `parse_req` take the first marked filter and ignore the
    /// rest → the mixed REQ is accepted (no CLOSED), the test fails.
    #[tokio::test]
    async fn mixed_and_over_budget_addressed_reqs_are_refused_with_a_clear_closed() {
        let state = crate::state::tests::test_state().await;
        let (conn, state, mut rx) = mentions_conn(&state, true);
        let mentions = marked(addressed_filters(2).remove(0));
        let reason = refused_reason(
            &state,
            &conn,
            &mut rx,
            vec![mentions.clone(), Filter::new().kind(nostr::Kind::TextNote)],
        )
        .await;
        assert!(
            reason.starts_with("invalid:") && reason.contains("only filter"),
            "{reason}"
        );

        let over =
            marked(addressed_filters(crate::subscription::MAX_ADDRESSED_P_VALUES + 1).remove(0));
        let reason = refused_reason(&state, &conn, &mut rx, vec![over]).await;
        assert!(
            reason.starts_with("restricted:") && reason.contains("#p"),
            "{reason}"
        );
    }

    /// A live REQ that reuses a sync's ID retires the sync, so fan-out
    /// delivers to the new subscription instead of the stale sync inbox.
    /// Mutation: drop the `artifact_syncs.remove` in
    /// `claim_live_subscription` → the event is diverted → RED.
    #[tokio::test]
    async fn live_req_replacing_a_sync_retires_it() {
        let state = crate::state::tests::test_state().await;
        let (conn, _send_rx) = lifecycle_conn();
        state.artifact_syncs.insert_idle(conn.conn_id, "s");
        claim_live_subscription(
            "s",
            scoped(&text_filters(), Some(&[uuid::Uuid::new_v4()])),
            &conn,
            &state,
        )
        .await
        .expect("claim");
        assert!(!state.artifact_syncs.contains(conn.conn_id, "s"));
        let event = nostr::EventBuilder::text_note("x")
            .sign_with_keys(&nostr::Keys::generate())
            .expect("sign");
        let matches = vec![(conn.conn_id, "s".to_string())];
        let delivered = state
            .artifact_syncs
            .divert(&buzz_core::StoredEvent::new(event, None), matches.clone());
        assert_eq!(delivered, matches);
    }

    /// A refused sync REQ answers `CLOSED`, so whatever held its ID must stop
    /// first (NIP-01 replacement): no later frame may arrive under a closed
    /// ID. Covers a filter refusal and an auth refusal. Mutation: send the
    /// refusal without `retire_locked` → the old subscription stays → RED.
    #[tokio::test]
    async fn refused_sync_req_retires_the_old_holder() {
        let state = crate::state::tests::test_state().await;
        let (conn, mut send_rx) = lifecycle_conn();
        let conn = Arc::new(conn);
        let channel = uuid::Uuid::new_v4();
        let topic = EventTopic::Channel(channel);
        let valid = buzz_core::artifact_sync::parse_sync(
            &serde_json::json!({"artifact":"current","#h":[channel.to_string()]}),
        );
        for (filter, reason) in [
            (Err("sync requires #h"), "invalid: sync requires #h"),
            (valid, "auth-required: not authenticated"),
        ] {
            claim_live_subscription(
                "s",
                scoped(&text_filters(), Some(&[channel])),
                &conn,
                &state,
            )
            .await
            .expect("claim");
            let permit = Arc::new(tokio::sync::Semaphore::new(1))
                .acquire_owned()
                .await
                .expect("permit");
            let owner = super::super::close::admit("s", &conn).await.expect("admit");
            super::super::artifact_sync::handle_sync(
                "s".into(),
                owner,
                filter,
                Arc::clone(&conn),
                Arc::clone(&state),
                permit,
            )
            .await;
            assert!(conn.subscriptions.lock().await.is_empty(), "{reason}");
            assert!(!registered(&state, &conn, "s"), "{reason}");
            assert_eq!(state.pubsub.topic_refcount(&conn.tenant, topic).await, 0);
            assert_eq!(
                closed_frames(&mut send_rx),
                vec![serde_json::json!(["CLOSED", "s", reason]).to_string()]
            );
        }
    }

    #[tokio::test]
    async fn timed_out_historical_read_deregisters_before_closed() {
        let state = crate::state::tests::test_state().await;
        let (conn, mut send_rx) = lifecycle_conn();
        let channel = uuid::Uuid::new_v4();
        let topic = EventTopic::Channel(channel);
        let owner = claim_live_subscription(
            "thread",
            scoped(&text_filters(), Some(&[channel])),
            &conn,
            &state,
        )
        .await
        .expect("claim");
        assert_eq!(state.pubsub.topic_refcount(&conn.tenant, topic).await, 1);

        close_timed_out_subscription("thread", owner, &conn, &state).await;

        assert!(conn.subscriptions.lock().await.is_empty());
        assert!(
            !registered(&state, &conn, "thread"),
            "fan-out registration must be gone"
        );
        assert_eq!(
            state.pubsub.topic_refcount(&conn.tenant, topic).await,
            0,
            "retained topic must be released"
        );
        assert_eq!(
            closed_frames(&mut send_rx),
            vec![format!(r#"["CLOSED","thread","{QUERY_TIMED_OUT_CLOSED}"]"#)]
        );
    }

    /// A superseded REQ's late timeout must not tear down, or send a terminal
    /// CLOSED for, the same-ID replacement that now owns the ID.
    #[tokio::test]
    async fn superseded_timeout_leaves_replacement_intact() {
        let state = crate::state::tests::test_state().await;
        let (conn, mut send_rx) = lifecycle_conn();
        let (old_channel, new_channel) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let (old_topic, new_topic) = (
            EventTopic::Channel(old_channel),
            EventTopic::Channel(new_channel),
        );
        let old = claim_live_subscription(
            "x",
            scoped(&text_filters(), Some(&[old_channel])),
            &conn,
            &state,
        )
        .await
        .expect("claim");
        let new = claim_live_subscription(
            "x",
            scoped(&text_filters(), Some(&[new_channel])),
            &conn,
            &state,
        )
        .await
        .expect("claim");
        assert_eq!(
            state.pubsub.topic_refcount(&conn.tenant, old_topic).await,
            0
        );

        close_timed_out_subscription("x", old, &conn, &state).await;

        assert_eq!(token(&conn, "x").await, Some(new));
        assert!(
            registered(&state, &conn, "x"),
            "replacement must stay registered"
        );
        assert_eq!(
            state.pubsub.topic_refcount(&conn.tenant, new_topic).await,
            1,
            "replacement topic must stay retained"
        );
        assert!(
            closed_frames(&mut send_rx).is_empty(),
            "superseded request must say nothing"
        );
    }

    /// Accepting a search REQ retires the live subscription holding its ID, and
    /// a search that a newer live REQ supersedes cannot close that REQ.
    #[tokio::test]
    async fn search_claim_retires_live_and_yields_to_replacement() {
        let state = crate::state::tests::test_state().await;
        let (conn, mut send_rx) = lifecycle_conn();
        let channel = uuid::Uuid::new_v4();
        let topic = EventTopic::Channel(channel);
        claim_live_subscription(
            "x",
            scoped(&text_filters(), Some(&[channel])),
            &conn,
            &state,
        )
        .await
        .expect("claim");

        let search = claim_search_subscription("x", &conn, &state)
            .await
            .expect("claim");
        assert!(
            !registered(&state, &conn, "x"),
            "search must retire live fan-out"
        );
        assert_eq!(state.pubsub.topic_refcount(&conn.tenant, topic).await, 0);

        let live = claim_live_subscription(
            "x",
            scoped(&text_filters(), Some(&[channel])),
            &conn,
            &state,
        )
        .await
        .expect("claim");
        close_timed_out_subscription("x", search, &conn, &state).await;

        assert_eq!(token(&conn, "x").await, Some(live));
        assert!(registered(&state, &conn, "x"));
        assert_eq!(state.pubsub.topic_refcount(&conn.tenant, topic).await, 1);
        assert!(closed_frames(&mut send_rx).is_empty());
    }

    /// A NIP-50 search the search pool cannot serve (its reader is down) ends
    /// the REQ with a CLOSED error, never an EOSE that reads as "no matches",
    /// and the REQ's later search filters never wait on the pool.
    #[tokio::test]
    async fn failed_search_closes_without_eose_or_trying_later_filters() {
        const ACQUIRE: std::time::Duration = std::time::Duration::from_millis(500);
        let state = crate::state::tests::test_state_with_database_url_and_pool_options(
            "postgres://127.0.0.1:1/none",
            sqlx::postgres::PgPoolOptions::new().acquire_timeout(ACQUIRE),
        )
        .await;
        let (conn, mut send_rx) = lifecycle_conn();
        let owner = claim_search_subscription("s", &conn, &state)
            .await
            .expect("claim");
        let filters: Vec<Filter> = (0..4)
            .map(|i| {
                Filter::new()
                    .kind(nostr::Kind::TextNote)
                    .search(format!("needle{i}"))
            })
            .collect();

        let (_guard, out) = crate::access::tests::capture_scoped();
        let mut access = crate::access::ReadLog::req(&conn, "s", &filters);
        let started = std::time::Instant::now();
        handle_search_req(
            "s",
            owner,
            &filters,
            &[],
            &super::super::system_channels::NamedOnlyChannels::default(),
            None,
            &conn.tenant,
            &[0; 32],
            &conn,
            &state,
            None,
            &mut access,
        )
        .await;
        let elapsed = started.elapsed();
        drop(access);
        let lines = out.lines();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0]["level"], "WARN", "{}", lines[0]);
        assert_eq!(lines[0]["outcome"], "error", "{}", lines[0]);
        assert_eq!(lines[0]["reason"], "search_failed", "{}", lines[0]);
        assert_eq!(lines[0]["search"], true, "{}", lines[0]);

        assert_eq!(
            closed_frames(&mut send_rx),
            vec![format!(r#"["CLOSED","s","{SEARCH_FAILED_CLOSED}"]"#)],
            "exactly one CLOSED error and no EOSE"
        );
        assert!(
            conn.subscriptions.lock().await.is_empty(),
            "the failed search must release its ID"
        );
        // Each filter that reaches the pool waits out ACQUIRE on the dead port.
        assert!(
            elapsed < ACQUIRE * 3,
            "later filters must not try the pool: took {elapsed:?} for {} filters",
            filters.len()
        );
    }

    /// A REQ whose `EOSE` is not queued did not complete, so it must log
    /// `aborted`, not `served`: once when a same-ID replacement takes the ID
    /// while the empty search waits to send its `EOSE`, and once when the
    /// outbound queue rejects the frame. Mutation: ignore `send_if_owner`'s
    /// result before `access.served()` → `served` → RED.
    #[tokio::test]
    async fn unqueued_eose_logs_aborted_not_served() {
        use super::super::close::test_seam::{Pause, SEND_PAUSE};
        let state = crate::state::tests::test_state().await;
        let filters = vec![Filter::new().search("needle")];
        for case in ["replaced", "queue_rejected"] {
            let (conn, send_rx) = lifecycle_conn();
            let owner = claim_search_subscription("s", &conn, &state)
                .await
                .expect("claim");
            let (_guard, out) = crate::access::tests::capture_scoped();
            let mut access = crate::access::ReadLog::req(&conn, "s", &filters);
            let mut send_rx = Some(send_rx);
            if case == "queue_rejected" {
                drop(send_rx.take());
            }
            let pause = Arc::new(Pause::default());
            let named_only = super::super::system_channels::NamedOnlyChannels::default();
            {
                let search = SEND_PAUSE.scope(
                    Arc::clone(&pause),
                    handle_search_req(
                        "s",
                        owner,
                        &filters,
                        &[],
                        &named_only,
                        Some(&[]),
                        &conn.tenant,
                        &[0; 32],
                        &conn,
                        &state,
                        None,
                        &mut access,
                    ),
                );
                tokio::pin!(search);
                tokio::select! {
                    _ = &mut search => panic!("{case}: the search must pause before EOSE"),
                    _ = pause.reached.notified() => {}
                }
                if case == "replaced" {
                    conn.subscriptions.lock().await.insert(
                        "s".to_string(),
                        crate::handlers::close::SubOwner {
                            owner: owner + 1_000_000,
                            claimed: false,
                        },
                    );
                }
                pause.resume.notify_one();
                search.await;
            }
            drop(access);
            let lines = out.lines();
            assert_eq!(lines.len(), 1, "{case}: {lines:?}");
            assert_eq!(lines[0]["outcome"], "aborted", "{case}: {}", lines[0]);
            assert_eq!(lines[0]["level"], "INFO", "{case}: {}", lines[0]);
            if let Some(rx) = send_rx.as_mut() {
                assert!(closed_frames(rx).is_empty(), "{case}: no stale EOSE");
            }
        }
    }

    /// Concurrent same-ID claims and stale teardowns: whichever claim lands
    /// last owns the ID, and every stale teardown is a silent no-op.
    #[tokio::test]
    async fn concurrent_claims_and_stale_teardowns_keep_the_last_owner() {
        let state = crate::state::tests::test_state().await;
        let (conn, mut send_rx) = lifecycle_conn();
        let conn = Arc::new(conn);
        let channel = uuid::Uuid::new_v4();
        let topic = EventTopic::Channel(channel);
        let stale = claim_live_subscription(
            "x",
            scoped(&text_filters(), Some(&[channel])),
            &conn,
            &state,
        )
        .await
        .expect("claim");

        let tasks = (0..16).map(|i| {
            let (conn, state) = (Arc::clone(&conn), Arc::clone(&state));
            tokio::spawn(async move {
                if i % 2 == 0 {
                    claim_live_subscription(
                        "x",
                        scoped(&text_filters(), Some(&[channel])),
                        &conn,
                        &state,
                    )
                    .await
                    .expect("claim");
                } else {
                    close_timed_out_subscription("x", stale, &conn, &state).await;
                }
            })
        });
        for task in tasks.collect::<Vec<_>>() {
            task.await.expect("task");
        }

        let owner = conn
            .subscriptions
            .lock()
            .await
            .get("x")
            .expect("x owned")
            .owner;
        assert_ne!(owner, stale);
        assert!(registered(&state, &conn, "x"));
        assert_eq!(state.pubsub.topic_refcount(&conn.tenant, topic).await, 1);
        close_timed_out_subscription("x", owner, &conn, &state).await;
        assert_eq!(state.pubsub.topic_refcount(&conn.tenant, topic).await, 0);
        assert_eq!(
            closed_frames(&mut send_rx),
            vec![format!(r#"["CLOSED","x","{QUERY_TIMED_OUT_CLOSED}"]"#)],
            "only the final owner's teardown may close"
        );
    }

    fn subscribed(state: &AppState, conn: &ConnectionState, channel: uuid::Uuid) -> bool {
        state
            .sub_registry
            .channel_subscriber_conns_scoped(conn.tenant.community(), channel)
            .contains(&conn.conn_id)
    }

    /// Poll `fut` exactly once and require it to park. A contender for a held
    /// tokio mutex enqueues its waiter and returns `Pending` on that poll, so
    /// this proves it reached its lock attempt without relying on scheduling.
    async fn assert_parked<F: std::future::Future + Unpin>(fut: &mut F, what: &str) {
        let parked = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(std::pin::Pin::new(&mut *fut).poll(cx).is_pending())
        })
        .await;
        assert!(parked, "{what} must be waiting on the lifecycle lock");
    }

    /// The owner's teardown and its terminal CLOSED are one critical section:
    /// a replacement claiming meanwhile waits, so it can never be the target of
    /// the old request's CLOSED.
    #[tokio::test]
    async fn timeout_closed_is_emitted_before_a_replacement_can_claim() {
        use super::super::close::test_seam::{Pause, PAUSE};
        let state = crate::state::tests::test_state().await;
        let (conn, mut send_rx) = lifecycle_conn();
        let conn = Arc::new(conn);
        let (a, b) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let old = claim_live_subscription("x", scoped(&text_filters(), Some(&[a])), &conn, &state)
            .await
            .expect("claim");

        let pause = Arc::new(Pause::default());
        let teardown = tokio::spawn(PAUSE.scope(Arc::clone(&pause), {
            let (conn, state) = (Arc::clone(&conn), Arc::clone(&state));
            async move { close_timed_out_subscription("x", old, &conn, &state).await }
        }));
        pause.reached.notified().await;
        let (filters, b_scope) = (text_filters(), [b]);
        let mut replacement = Box::pin(claim_live_subscription(
            "x",
            scoped(&filters, Some(&b_scope)),
            &conn,
            &state,
        ));
        assert_parked(&mut replacement, "replacement").await;
        assert!(
            !subscribed(&state, &conn, b),
            "replacement must not claim between teardown and CLOSED"
        );
        assert!(closed_frames(&mut send_rx).is_empty());

        pause.resume.notify_one();
        teardown.await.expect("teardown");
        let new = replacement.await.expect("claim");

        assert_eq!(
            closed_frames(&mut send_rx),
            vec![format!(r#"["CLOSED","x","{QUERY_TIMED_OUT_CLOSED}"]"#)]
        );
        assert_eq!(token(&conn, "x").await, Some(new));
        assert!(subscribed(&state, &conn, b) && !subscribed(&state, &conn, a));
        let refcount = |c| {
            state
                .pubsub
                .topic_refcount(&conn.tenant, EventTopic::Channel(c))
        };
        assert_eq!((refcount(a).await, refcount(b).await), (0, 1));
    }

    /// Revoke selects and removes registry entries under the lifecycle lock, so
    /// a same-ID replacement queued behind it keeps its token, scope and topic.
    #[tokio::test]
    async fn revoke_then_replacement_keeps_replacement_whole() {
        let state = crate::state::tests::test_state().await;
        let (conn, mut send_rx) = lifecycle_conn();
        let conn = Arc::new(conn);
        state.conn_manager.register(
            conn.conn_id,
            conn.send_tx.clone(),
            conn.ctrl_tx.clone(),
            tokio::sync::mpsc::channel(1).0,
            None,
            conn.cancel.clone(),
            conn.tenant.community(),
            Arc::clone(&conn.backpressure_count),
            Arc::clone(&conn.subscriptions),
            3,
            crate::state::CommunityConnectionControl::new(conn.cancel.clone()),
        );
        let (a, b) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        claim_live_subscription("x", scoped(&text_filters(), Some(&[a])), &conn, &state)
            .await
            .expect("claim");

        let guard = conn.subscriptions.lock().await;
        let mut revoke = Box::pin(
            crate::handlers::side_effects::evict_conn_channel_subscriptions(
                &conn.tenant,
                &state,
                a,
                conn.conn_id,
            ),
        );
        assert_parked(&mut revoke, "revoke").await;
        let (filters, b_scope) = (text_filters(), [b]);
        let mut replacement = Box::pin(claim_live_subscription(
            "x",
            scoped(&filters, Some(&b_scope)),
            &conn,
            &state,
        ));
        assert_parked(&mut replacement, "replacement").await;
        assert!(
            subscribed(&state, &conn, a),
            "revoke must not touch the registry before taking the lifecycle lock"
        );
        drop(guard);
        // The tokio mutex is FIFO: revoke queued first, so it runs first.
        revoke.await;
        let new = replacement.await.expect("claim");

        assert_eq!(token(&conn, "x").await, Some(new));
        assert!(subscribed(&state, &conn, b) && !subscribed(&state, &conn, a));
        let refcount = |c| {
            state
                .pubsub
                .topic_refcount(&conn.tenant, EventTopic::Channel(c))
        };
        assert_eq!((refcount(a).await, refcount(b).await), (0, 1));
        assert_eq!(
            closed_frames(&mut send_rx),
            vec![r#"["CLOSED","x","restricted: channel access revoked"]"#.to_string()]
        );
        state.conn_manager.deregister(conn.conn_id);
    }

    /// A revoke that evicts a holder a newer same-ID REQ is already replacing
    /// retires the holder only: the client replaced it, so no `CLOSED` names
    /// the ID, and the pending replacement keeps its token and still claims.
    /// Mutation: drop the `replaced` check from the eviction → the
    /// replacement's token is removed, its claim fails, and a `CLOSED` is
    /// sent → RED.
    #[tokio::test]
    async fn revoke_of_a_replaced_holder_spares_the_pending_replacement() {
        let state = crate::state::tests::test_state().await;
        let (conn, mut send_rx) = lifecycle_conn();
        let conn = Arc::new(conn);
        state.conn_manager.register(
            conn.conn_id,
            conn.send_tx.clone(),
            conn.ctrl_tx.clone(),
            tokio::sync::mpsc::channel(1).0,
            None,
            conn.cancel.clone(),
            conn.tenant.community(),
            Arc::clone(&conn.backpressure_count),
            Arc::clone(&conn.subscriptions),
            3,
            crate::state::CommunityConnectionControl::new(conn.cancel.clone()),
        );
        let (a, b) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        claim_live_subscription("x", scoped(&text_filters(), Some(&[a])), &conn, &state)
            .await
            .expect("claim");
        // The replacement is admitted and still in its access checks.
        let pending = super::super::close::admit("x", &conn).await.expect("admit");

        crate::handlers::side_effects::evict_conn_channel_subscriptions(
            &conn.tenant,
            &state,
            a,
            conn.conn_id,
        )
        .await;

        let refcount = |c| {
            state
                .pubsub
                .topic_refcount(&conn.tenant, EventTopic::Channel(c))
        };
        assert!(
            !registered(&state, &conn, "x"),
            "the revoked holder retires"
        );
        assert_eq!(refcount(a).await, 0);
        assert_eq!(token(&conn, "x").await, Some(pending));
        assert!(closed_frames(&mut send_rx).is_empty());

        let claimed = claim_admitted_live(
            "x",
            pending,
            scoped(&text_filters(), Some(&[b])),
            &conn,
            &state,
        )
        .await;
        assert_eq!(claimed, Some(pending));
        assert!(subscribed(&state, &conn, b));
        assert_eq!(refcount(b).await, 1);
        state.conn_manager.deregister(conn.conn_id);
    }

    /// A request admitted before a newer same-ID request, or before a
    /// `CLOSE`, can no longer claim: an older REQ finishing its access checks
    /// late must not replace the newer one, and a closed ID must stay closed.
    /// Mutation: drop the owner check from `claim_admitted_live` → the stale
    /// claim registers → RED.
    #[tokio::test]
    async fn superseded_or_closed_requests_cannot_claim() {
        let state = crate::state::tests::test_state().await;
        let (conn, mut send_rx) = lifecycle_conn();
        let conn = Arc::new(conn);
        let (a, b) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let refcount = |c| {
            state
                .pubsub
                .topic_refcount(&conn.tenant, EventTopic::Channel(c))
        };

        let older = super::super::close::admit("x", &conn).await.expect("admit");
        let newer = super::super::close::admit("x", &conn).await.expect("admit");
        claim_admitted_live(
            "x",
            newer,
            scoped(&text_filters(), Some(&[b])),
            &conn,
            &state,
        )
        .await
        .expect("the newest request claims");
        let stale = claim_admitted_live(
            "x",
            older,
            scoped(&text_filters(), Some(&[a])),
            &conn,
            &state,
        )
        .await;
        assert_eq!(stale, None);
        assert_eq!(token(&conn, "x").await, Some(newer));
        assert!(subscribed(&state, &conn, b) && !subscribed(&state, &conn, a));
        assert_eq!((refcount(a).await, refcount(b).await), (0, 1));

        let pending = super::super::close::admit("y", &conn).await.expect("admit");
        super::super::close::handle_close("y".into(), Arc::clone(&conn), Arc::clone(&state)).await;
        let late = claim_admitted_live(
            "y",
            pending,
            scoped(&text_filters(), Some(&[a])),
            &conn,
            &state,
        )
        .await;
        let late_search = claim_admitted_one_shot("y", pending, &conn, &state).await;
        assert_eq!((late, late_search), (None, None));
        assert!(!registered(&state, &conn, "y"));
        assert_eq!(refcount(a).await, 0);
        assert!(
            !super::super::close::close_if_owner("y", pending, Some("late"), &conn, &state).await
        );
        assert_eq!(
            closed_frames(&mut send_rx),
            vec![r#"["CLOSED","y",""]"#.to_string()],
            "only the CLOSE acknowledgement"
        );
    }

    /// Connection cleanup fences later claims: a detached REQ task resuming
    /// after it gets `None` and leaves nothing behind.
    #[tokio::test]
    async fn claims_after_connection_cleanup_are_refused() {
        let state = crate::state::tests::test_state().await;
        let (conn, mut send_rx) = lifecycle_conn();
        let channel = uuid::Uuid::new_v4();
        let topic = EventTopic::Channel(channel);
        claim_live_subscription(
            "live",
            scoped(&text_filters(), Some(&[channel])),
            &conn,
            &state,
        )
        .await
        .expect("claim");

        conn.cancel.cancel();
        super::super::close::release_connection_subscriptions(&conn, &state).await;
        let late_live = claim_live_subscription(
            "late",
            scoped(&text_filters(), Some(&[channel])),
            &conn,
            &state,
        )
        .await;
        let late_search = claim_search_subscription("search", &conn, &state).await;

        assert_eq!((late_live, late_search), (None, None));
        assert!(conn.subscriptions.lock().await.is_empty());
        for sub in ["live", "late", "search"] {
            assert!(
                !registered(&state, &conn, sub),
                "{sub} must not be registered"
            );
        }
        assert_eq!(state.pubsub.topic_refcount(&conn.tenant, topic).await, 0);
        assert!(closed_frames(&mut send_rx).is_empty());
    }

    /// A terminal CLOSED that fails to enqueue after retirement cancels the
    /// connection, so the subscription is never silently orphaned on a
    /// congested connection.
    ///
    /// Regression for P2-2: before this fix, a `false` from `conn.send` was
    /// silently ignored after retirement, leaving the subscription retired but
    /// the connection alive without a CLOSED delivered to the client.
    #[tokio::test]
    async fn dropped_terminal_frame_cancels_connection() {
        use std::sync::atomic::AtomicU8;
        let state = crate::state::tests::test_state().await;
        // Capacity-1 channel: one dummy message fills it, so the CLOSED
        // `try_send` returns Full (below the grace_limit=3 auto-cancel) and
        // the fix's explicit cancel must fire.
        let (send_tx, mut send_rx) = tokio::sync::mpsc::channel(1);
        let (ctrl_tx, _ctrl_rx) = tokio::sync::mpsc::channel(1);
        let community = buzz_core::tenant::CommunityId::from_uuid(uuid::Uuid::new_v4());
        let cancel = tokio_util::sync::CancellationToken::new();
        let conn = Arc::new(ConnectionState {
            refusal_budget: Default::default(),
            conn_id: uuid::Uuid::new_v4(),
            tenant: buzz_core::tenant::TenantContext::resolved(community, "t.local".to_string()),
            remote_addr: "127.0.0.1:1234".parse().expect("addr"),
            auth_state: std::sync::Mutex::new(AuthState::Failed),
            subscriptions: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            send_tx,
            ctrl_tx,
            terminal_ctrl_tx: tokio::sync::mpsc::channel(1).0,
            cancel: cancel.clone(),
            backpressure_count: Arc::new(AtomicU8::new(0)),
            grace_limit: 3,
            nip_fi_assertion: None,
            session_deadline: None,
            nip_fi_gate: crate::nip_fi_gate::SessionAdmissionGate::off_mode(cancel.clone()),
            community_control: crate::state::CommunityConnectionControl::new(cancel.clone()),
        });

        // Claim, then fill the send buffer so the next `send` returns false.
        let owner = claim_live_subscription("x", scoped(&text_filters(), None), &conn, &state)
            .await
            .expect("claim");
        // Occupy the one slot so try_send returns Full on the CLOSED.
        send_rx.try_recv().ok(); // drain any prior messages
        let _ = conn.send_tx.try_send(axum::extract::ws::Message::Text(
            "filler".to_string().into(),
        ));
        assert!(!conn.cancel.is_cancelled(), "must not be cancelled yet");

        // `close_timed_out_subscription` retires the sub and tries to send CLOSED.
        // With the buffer full the frame is dropped and the fix must cancel.
        close_timed_out_subscription("x", owner, &conn, &state).await;

        assert!(
            conn.cancel.is_cancelled(),
            "connection must be cancelled when the terminal frame is dropped"
        );
        // The subscription is still retired — the map is empty.
        assert!(conn.subscriptions.lock().await.is_empty());
        assert!(!registered(&state, &conn, "x"));
    }

    /// A revoke `CLOSED restricted` that fails to enqueue after the map remove
    /// cancels the connection, same as the timeout path.
    ///
    /// Regression for P2-2 (revoke branch): before this fix, a `false` from
    /// `send_to` in `evict_conn_channel_subscriptions` was silently ignored
    /// after retirement, leaving the subscription orphaned on a congested
    /// connection.
    #[tokio::test]
    async fn revoke_dropped_terminal_frame_cancels_connection() {
        use std::sync::atomic::AtomicU8;
        let state = crate::state::tests::test_state().await;
        // Capacity-1 channel: one dummy message fills it so the CLOSED
        // restricted `try_send` returns Full (below grace_limit=3) and the
        // fix's explicit cancel_conn must fire.
        let (send_tx, mut send_rx) = tokio::sync::mpsc::channel(1);
        let (ctrl_tx, _ctrl_rx) = tokio::sync::mpsc::channel(1);
        let community = buzz_core::tenant::CommunityId::from_uuid(uuid::Uuid::new_v4());
        let cancel = tokio_util::sync::CancellationToken::new();
        let conn = Arc::new(ConnectionState {
            refusal_budget: Default::default(),
            conn_id: uuid::Uuid::new_v4(),
            tenant: buzz_core::tenant::TenantContext::resolved(community, "t.local".to_string()),
            remote_addr: "127.0.0.1:1234".parse().expect("addr"),
            auth_state: std::sync::Mutex::new(AuthState::Failed),
            subscriptions: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            send_tx: send_tx.clone(),
            ctrl_tx,
            terminal_ctrl_tx: tokio::sync::mpsc::channel(1).0,
            cancel: cancel.clone(),
            backpressure_count: Arc::new(AtomicU8::new(0)),
            grace_limit: 3,
            nip_fi_assertion: None,
            session_deadline: None,
            nip_fi_gate: crate::nip_fi_gate::SessionAdmissionGate::off_mode(cancel.clone()),
            community_control: crate::state::CommunityConnectionControl::new(cancel.clone()),
        });
        // Register in conn_manager so evict_conn_channel_subscriptions can
        // find the connection for cancel_conn.
        state.conn_manager.register(
            conn.conn_id,
            send_tx,
            conn.ctrl_tx.clone(),
            tokio::sync::mpsc::channel(1).0,
            None,
            conn.cancel.clone(),
            conn.tenant.community(),
            Arc::clone(&conn.backpressure_count),
            Arc::clone(&conn.subscriptions),
            3,
            crate::state::CommunityConnectionControl::new(conn.cancel.clone()),
        );

        let channel = uuid::Uuid::new_v4();
        claim_live_subscription(
            "x",
            scoped(&text_filters(), Some(&[channel])),
            &conn,
            &state,
        )
        .await
        .expect("claim");

        // Fill the one send slot so the CLOSED restricted try_send returns Full.
        send_rx.try_recv().ok(); // drain any earlier messages
        let _ = conn.send_tx.try_send(axum::extract::ws::Message::Text(
            "filler".to_string().into(),
        ));
        assert!(!conn.cancel.is_cancelled(), "must not be cancelled yet");

        crate::handlers::side_effects::evict_conn_channel_subscriptions(
            &conn.tenant,
            &state,
            channel,
            conn.conn_id,
        )
        .await;

        assert!(
            conn.cancel.is_cancelled(),
            "connection must be cancelled when the revoke terminal frame is dropped"
        );
        assert!(conn.subscriptions.lock().await.is_empty());
        assert!(!subscribed(&state, &conn, channel));

        state.conn_manager.deregister(conn.conn_id);
    }

    #[test]
    fn huddle_liveness_filters_require_only_the_snapshot_kind() {
        let liveness = Filter::new().kind(nostr::Kind::Custom(KIND_HUDDLE_LIVENESS as u16));
        let mixed = liveness.clone().kind(nostr::Kind::Custom(
            buzz_core::kind::KIND_HUDDLE_STARTED as u16,
        ));

        assert!(filters_are_huddle_liveness_only(&[liveness]));
        assert!(!filters_are_huddle_liveness_only(&[mixed]));
        assert!(!filters_are_huddle_liveness_only(&[]));
    }

    #[test]
    fn huddle_liveness_session_ids_are_deduplicated_and_bounded() {
        let d_tag = SingleLetterTag::lowercase(Alphabet::D);
        let input = (0..MAX_HUDDLE_LIVENESS_SESSIONS + 16)
            .map(|_| uuid::Uuid::new_v4())
            .collect::<Vec<_>>();
        let first = input.iter().fold(Filter::new(), |filter, session_id| {
            filter.custom_tag(d_tag, session_id.to_string())
        });
        let second = Filter::new()
            .custom_tag(d_tag, input[0].to_string())
            .custom_tag(d_tag, input[1].to_string());

        let extracted = huddle_liveness_session_ids(&[first, second]);
        let extracted_set = extracted.iter().copied().collect::<HashSet<_>>();
        let input_set = input.iter().copied().collect::<HashSet<_>>();

        assert_eq!(extracted.len(), MAX_HUDDLE_LIVENESS_SESSIONS);
        assert_eq!(extracted_set.len(), extracted.len());
        assert!(extracted_set.is_subset(&input_set));
    }

    #[test]
    fn global_queries_push_access_scope_before_limit() {
        let accessible = vec![uuid::Uuid::new_v4(), uuid::Uuid::new_v4()];
        let mut query = EventQuery::for_community(buzz_core::tenant::CommunityId::from_uuid(
            uuid::Uuid::new_v4(),
        ));

        apply_channel_scope_to_query(&mut query, &Filter::new(), None, &accessible);

        assert_eq!(query.channel_ids.as_deref(), Some(accessible.as_slice()));
    }

    #[test]
    fn channel_scoped_queries_keep_exact_channel_predicate() {
        let channel = uuid::Uuid::new_v4();
        let accessible = vec![channel, uuid::Uuid::new_v4()];
        let mut query = EventQuery::for_community(buzz_core::tenant::CommunityId::from_uuid(
            uuid::Uuid::new_v4(),
        ));
        query.channel_id = Some(channel);

        apply_channel_scope_to_query(&mut query, &Filter::new(), Some(channel), &accessible);

        assert!(query.channel_ids.is_none());
        assert_eq!(query.channel_id, Some(channel));
    }

    /// S2 invariant: the bounded-concurrency pipeline (phase 2) must yield
    /// per-filter results in original filter order even when an earlier
    /// filter's DB query completes *after* a later one. `buffered` guarantees
    /// this; `buffer_unordered` would not. If this test fails, NIP-01 dedupe
    /// order (`seen_ids` insertion order = filter order), conformance-trace
    /// row order, and first-error-wins semantics are all broken.
    #[tokio::test]
    async fn filter_query_pipeline_preserves_filter_order() {
        use futures_util::stream::{self, StreamExt};

        // Simulated per-filter DB latencies: the FIRST filter is the SLOWEST.
        let latencies_ms: Vec<u64> = vec![50, 5, 20, 1, 10, 2];
        let n = latencies_ms.len();

        let mut results = stream::iter(latencies_ms.into_iter().enumerate().map(
            |(idx, delay_ms)| async move {
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                idx
            },
        ))
        .buffered(FILTER_QUERY_CONCURRENCY);

        let mut order = Vec::with_capacity(n);
        while let Some(idx) = results.next().await {
            order.push(idx);
        }

        assert_eq!(
            order,
            (0..n).collect::<Vec<_>>(),
            "buffered pipeline must preserve input (filter) order regardless of completion order"
        );
    }

    #[test]
    fn membership_check_skips_cached_and_readable_system_channels() {
        let cached = uuid::Uuid::new_v4();
        let system = uuid::Uuid::new_v4();
        let missed = uuid::Uuid::new_v4();
        assert_eq!(
            channels_needing_membership_check(
                &[cached, system, missed],
                &[cached],
                &[system],
                None
            ),
            vec![missed],
            "only the cache-miss needs the DB"
        );
    }

    #[test]
    fn membership_check_asks_once_per_channel_in_request_order() {
        let a = uuid::Uuid::new_v4();
        let b = uuid::Uuid::new_v4();
        assert_eq!(
            channels_needing_membership_check(&[b, a, b, a], &[], &[], None),
            vec![b, a]
        );
    }

    #[test]
    fn membership_check_never_asks_past_the_token_bound() {
        let in_scope = uuid::Uuid::new_v4();
        let out_of_scope = uuid::Uuid::new_v4();
        // A scoped token is an upper bound on the repair: a channel outside it
        // is never checked, so a DB positive cannot push it back in.
        assert_eq!(
            channels_needing_membership_check(
                &[in_scope, out_of_scope],
                &[],
                &[],
                Some(&[in_scope]),
            ),
            vec![in_scope]
        );
    }

    fn filter_with_channel(channel_id: uuid::Uuid) -> Filter {
        Filter::new().custom_tag(
            SingleLetterTag::lowercase(Alphabet::H),
            channel_id.to_string(),
        )
    }

    /// NIP-11 `limitation.max_limit` as this relay actually advertises it.
    fn advertised_max_limit() -> i64 {
        crate::nip11::RelayInfo::build(
            None,
            None,
            crate::nip11::RelayCapabilityFlags::default(),
            crate::config::DEFAULT_MAX_FRAME_BYTES,
            None,
            None,
            None,
        )
        .limitation
        .expect("limitation")
        .max_limit
        .expect("max_limit") as i64
    }

    #[test]
    fn huge_filter_limit_is_clamped_to_page_max() {
        let community = buzz_core::tenant::CommunityId::from_uuid(uuid::Uuid::new_v4());
        let q = query_params(&Filter::new().limit(usize::MAX), None, community);
        assert_eq!(q.limit, Some(buzz_db::DEFAULT_MAX_PAGE_LIMIT));
        let q = query_params(&Filter::new().limit(0), None, community);
        assert_eq!(q.limit, Some(0));
    }

    #[test]
    fn artifact_d_filter_is_pushed_before_limit() {
        let community = buzz_core::tenant::CommunityId::from_uuid(uuid::Uuid::new_v4());
        let d = nostr::SingleLetterTag::lowercase(nostr::Alphabet::D);
        let artifact = Filter::new()
            .kind(nostr::Kind::Custom(45010))
            .custom_tag(d, "a")
            .limit(1);
        let q = query_params(&artifact, None, community);
        assert_eq!(q.d_tag_values, Some(vec!["a".to_string()]));
        assert_eq!(q.d_tag, None);

        // Mixed and kindless filters that can select artifact rows push it too.
        let mixed = artifact.clone().kind(nostr::Kind::Custom(45011));
        let q = query_params(&mixed, None, community);
        assert_eq!(q.d_tag_values, Some(vec!["a".to_string()]));
        let kindless = Filter::new().custom_tag(d, "a").limit(1);
        let q = query_params(&kindless, None, community);
        assert_eq!(q.d_tag_values, Some(vec!["a".to_string()]));

        // Filters that cannot select artifacts keep the generic post-filter path.
        let other = Filter::new()
            .kind(nostr::Kind::Custom(9))
            .custom_tag(d, "a")
            .limit(1);
        let q = query_params(&other, None, community);
        assert_eq!(q.d_tag_values, None);
    }

    #[test]
    fn req_filter_limit_clamps_to_advertised_nip11_max_limit() {
        let advertised = advertised_max_limit();

        let community = buzz_core::tenant::CommunityId::from_uuid(uuid::Uuid::new_v4());

        // A filter asking for more than the relay advertises is clamped down to
        // exactly the advertised ceiling — the NIP-11 document is the promise,
        // this is the enforcement.
        let greedy = query_params(
            &Filter::new().limit(advertised as usize * 10),
            None,
            community,
        );
        assert_eq!(greedy.limit, Some(advertised));

        // A filter with no `limit` gets the same ceiling, not something larger.
        let unbounded = query_params(&Filter::new(), None, community);
        assert_eq!(unbounded.limit, Some(advertised));

        // Neither sets `max_limit`, so `query_events` applies its own default
        // clamp. That default must equal the advertised value too, or the
        // clamp above would be undone one layer down.
        assert_eq!(greedy.max_limit, None);
        assert_eq!(unbounded.max_limit, None);
        assert_eq!(buzz_db::DEFAULT_MAX_PAGE_LIMIT, advertised);

        // Under-ceiling requests are honored verbatim.
        let modest = query_params(&Filter::new().limit(10), None, community);
        assert_eq!(modest.limit, Some(10));
    }

    /// The NIP-50 search path clamps its emission target to the advertised
    /// ceiling like every other REQ, but the number of candidates it will scan
    /// is bounded a second time by the page budget. This pins the resource
    /// policy: the budget covers exactly one advertised page ceiling's worth of
    /// candidates — no less (a ceiling raise must not silently shrink the scan
    /// relative to what clients may request) and no hand-tuned spare (the budget
    /// must stay derived, not drift back into a magic number). It deliberately
    /// does NOT claim search fills the emitted limit — post-filtering can
    /// discard any number of candidates.
    #[test]
    fn search_scan_capacity_covers_advertised_nip11_max_limit() {
        let advertised = advertised_max_limit();
        let capacity = i64::from(MAX_SEARCH_PAGES) * i64::from(SEARCH_PAGE_SIZE);

        assert!(
            capacity >= advertised,
            "NIP-50 scans at most {capacity} candidates ({MAX_SEARCH_PAGES} pages of \
             {SEARCH_PAGE_SIZE}) but NIP-11 advertises {advertised} — the scan budget \
             no longer covers the advertised ceiling"
        );

        // The budget is derived, not hand-tuned: one page under the derived
        // count must be insufficient, or the ceiling could rise without the
        // page count following it.
        assert!(
            capacity - i64::from(SEARCH_PAGE_SIZE) < advertised,
            "scan budget has a spare page of slack — derive it from the ceiling"
        );
    }

    #[test]
    fn count_fallback_fetches_one_extra_candidate() {
        let mut query =
            EventQuery::for_community(buzz_core::tenant::CommunityId::from_uuid(uuid::Uuid::nil()));
        prepare_count_fallback(&mut query);
        assert!(
            query.exact_match,
            "COUNT fallbacks never take the thread route"
        );
        assert_eq!(query.limit, Some(COUNT_FALLBACK_CANDIDATE_LIMIT + 1));
        assert_eq!(query.max_limit, Some(COUNT_FALLBACK_CANDIDATE_LIMIT + 1));
        assert!(!count_fallback_exceeded(
            COUNT_FALLBACK_CANDIDATE_LIMIT as usize
        ));
        assert!(count_fallback_exceeded(
            COUNT_FALLBACK_CANDIDATE_LIMIT as usize + 1
        ));
    }

    #[test]
    fn nip43_only_filters_skip_channel_access_resolution() {
        let membership = Filter::new().kind(nostr::Kind::Custom(13_534));
        assert!(filters_are_nip43_membership_only(&[
            membership.clone(),
            membership,
        ]));
        assert!(!filters_are_nip43_membership_only(&[]));
        assert!(!filters_are_nip43_membership_only(&[Filter::new()]));
        assert!(!filters_are_nip43_membership_only(&[
            Filter::new().kinds([nostr::Kind::Custom(13_534), nostr::Kind::TextNote]),
        ]));
    }

    #[test]
    fn group_state_t_and_creator_tags_reach_sql_only_for_group_state_kinds() {
        let community = buzz_core::tenant::CommunityId::from_uuid(uuid::Uuid::nil());
        let creator = "ab".repeat(32);
        let filter = |kinds: serde_json::Value| -> Filter {
            serde_json::from_value(serde_json::json!({
                "kinds": kinds,
                "#t": ["workspace", "team:core"],
                "#P": [creator],
            }))
            .unwrap()
        };
        assert_eq!(
            query_params(&filter(serde_json::json!([39000, 39002])), None, community).tag_values,
            vec![
                (
                    "t".to_string(),
                    // Filter tag values are a set, so they arrive sorted.
                    vec!["team:core".to_string(), "workspace".to_string()]
                ),
                ("P".to_string(), vec![creator.clone()]),
            ]
        );
        for kinds in [serde_json::json!([39000, 1]), serde_json::json!([30023])] {
            assert!(
                query_params(&filter(kinds.clone()), None, community)
                    .tag_values
                    .is_empty(),
                "kinds {kinds} must keep #t/#P as a post-filter"
            );
        }
        let kindless: Filter = serde_json::from_value(serde_json::json!({"#t": ["x"]})).unwrap();
        assert!(query_params(&kindless, None, community)
            .tag_values
            .is_empty());
        assert!(
            !filter_fully_pushable(&filter(serde_json::json!([39000]))),
            "containment can over-match, so COUNT must still post-filter"
        );
    }

    /// Mutation: drop `profile_tag_values` from `filter_to_query_params` → RED.
    #[test]
    fn profile_tags_reach_sql_only_for_profile_kinds() {
        let community = buzz_core::tenant::CommunityId::from_uuid(uuid::Uuid::nil());
        let key = "ab".repeat(32);
        let other = "cd".repeat(32);
        let filter = |kinds: serde_json::Value, p: serde_json::Value| -> Filter {
            serde_json::from_value(serde_json::json!({
                "kinds": kinds,
                "#t": ["integration", "bot"],
                "#k": ["github"],
                "#p": p,
                "#h": [uuid::Uuid::nil().to_string()],
                "#e": ["ef".repeat(32)],
                "#a": [format!("30175:{key}:persona")],
            }))
            .unwrap()
        };
        assert_eq!(
            query_params(
                &filter(serde_json::json!([0]), serde_json::json!([key, other])),
                None,
                community
            )
            .tag_values,
            vec![
                ("k".to_string(), vec!["github".to_string()]),
                ("p".to_string(), vec![key.clone(), other.clone()]),
                (
                    "t".to_string(),
                    // Filter tag values are a set, so they arrive sorted.
                    vec!["bot".to_string(), "integration".to_string()]
                ),
            ],
            "#h, #e and #a already reach SQL"
        );
        let single_p = query_params(
            &filter(serde_json::json!([0]), serde_json::json!([key])),
            None,
            community,
        );
        assert_eq!(single_p.p_tag_hex, Some(key.clone()));
        assert!(
            single_p.tag_values.iter().all(|(name, _)| name != "p"),
            "a single #p already reads event_mentions"
        );
        for kinds in [serde_json::json!([0, 1]), serde_json::json!([1])] {
            assert!(
                query_params(
                    &filter(kinds.clone(), serde_json::json!([key])),
                    None,
                    community
                )
                .tag_values
                .is_empty(),
                "kinds {kinds} must keep tags as a post-filter"
            );
        }
        for filter in [
            serde_json::json!({"#t": ["x"]}),
            serde_json::json!({"kinds": [], "#t": ["x"]}),
        ] {
            let filter: Filter = serde_json::from_value(filter).unwrap();
            assert!(
                query_params(&filter, None, community).tag_values.is_empty(),
                "kindless and empty kinds must keep tags as a post-filter"
            );
        }
        // The skip list is lowercase: `#H` and `#P` are ordinary tags.
        let uppercase: Filter = serde_json::from_value(serde_json::json!({
            "kinds": [0],
            "#H": ["x"],
            "#P": [key],
        }))
        .unwrap();
        let tag_values = query_params(&uppercase, None, community).tag_values;
        assert!(tag_values.contains(&("H".to_string(), vec!["x".to_string()])));
        assert!(tag_values.contains(&("P".to_string(), vec![key.clone()])));
        assert!(
            !filter_fully_pushable(&filter(serde_json::json!([0]), serde_json::json!([key]))),
            "COUNT does not model profile tags, so it must still post-filter"
        );
    }

    /// A group-state filter without `authors` reads by the relay's key, so the
    /// `(community_id, kind, pubkey, d_tag)` index seeks each `#d` value. A
    /// filter that names authors, or asks for any other kind, keeps its own.
    /// Mutation: drop the group-state arm of the authors match → RED.
    #[test]
    fn group_state_reads_without_authors_use_the_relay_key() {
        let community = buzz_core::tenant::CommunityId::from_uuid(uuid::Uuid::nil());
        let relay = test_relay().to_bytes().to_vec();
        let author = "ab".repeat(32);
        let parse = |v: serde_json::Value| -> Filter { serde_json::from_value(v).unwrap() };

        for kinds in [
            serde_json::json!([39000]),
            serde_json::json!([39001, 39002]),
            serde_json::json!([39003]),
        ] {
            let q = query_params(
                &parse(serde_json::json!({"kinds": kinds, "#d": ["a", "b"]})),
                None,
                community,
            );
            assert_eq!(q.pubkey.as_ref(), Some(&relay), "kinds {kinds}");
            assert_eq!(q.authors, None, "kinds {kinds}");
            // Only a read that wants kind:39002 also matches an authority
            // channel's list (NIP-MA).
            assert_eq!(
                q.authority_lists,
                kinds.as_array().is_some_and(|k| k.contains(&39002.into())),
                "kinds {kinds}"
            );
        }

        let named = query_params(
            &parse(serde_json::json!({"kinds": [39000], "authors": [author]})),
            None,
            community,
        );
        assert_ne!(named.pubkey.as_ref(), Some(&relay), "named author wins");
        assert!(named.pubkey.is_some());
        assert!(!named.authority_lists, "a named author reads only its own");
        let named_lists = query_params(
            &parse(serde_json::json!({"kinds": [39002], "authors": [author]})),
            None,
            community,
        );
        assert!(!named_lists.authority_lists);

        for other in [
            serde_json::json!({"kinds": [39000, 1], "#d": ["a"]}),
            serde_json::json!({"kinds": [30023], "#d": ["a"]}),
            serde_json::json!({"#d": ["a"]}),
        ] {
            let q = query_params(&parse(other.clone()), None, community);
            assert_eq!(q.pubkey, None, "{other}");
            assert_eq!(q.authors, None, "{other}");
            assert!(!q.authority_lists, "{other}");
        }
    }

    /// `#a` reaches SQL as an exact match for every filter shape, so reads
    /// of references to an address are not starved by `LIMIT` and COUNT takes
    /// the fast path. An empty `#a` matches nothing, as the post-filter does.
    #[test]
    fn a_tag_filters_reach_sql_and_are_fully_pushable() {
        let community = buzz_core::tenant::CommunityId::from_uuid(uuid::Uuid::nil());
        let owner = "ab".repeat(32);
        let addr = format!("30175:{owner}:persona");
        let other = format!("30175:{owner}:other");
        let parse = |v: serde_json::Value| -> Filter { serde_json::from_value(v).unwrap() };

        let reactions = parse(serde_json::json!({"kinds": [7], "#a": [addr]}));
        let q = query_params(&reactions, None, community);
        assert_eq!(q.a_tags, Some(vec![addr.clone()]));
        assert!(q.tag_values.is_empty());
        assert!(filter_fully_pushable(&reactions));

        let kindless = parse(serde_json::json!({"#a": [addr, other]}));
        assert_eq!(
            query_params(&kindless, None, community).a_tags,
            // Filter tag values are a set, so they arrive sorted.
            Some(vec![other.clone(), addr.clone()])
        );
        assert!(filter_fully_pushable(&kindless));

        let empty = parse(serde_json::json!({"kinds": [7], "#a": []}));
        assert_eq!(query_params(&empty, None, community).a_tags, Some(vec![]));
        let absent = parse(serde_json::json!({"kinds": [7]}));
        assert_eq!(query_params(&absent, None, community).a_tags, None);

        let with_k = parse(serde_json::json!({"kinds": [7], "#a": [addr], "#k": ["30175"]}));
        assert!(
            !filter_fully_pushable(&with_k),
            "#k is still a post-filter, so COUNT must not take the fast path"
        );
    }

    #[test]
    fn empty_filter_sets_match_nothing_in_sql() {
        let community = buzz_core::tenant::CommunityId::from_uuid(uuid::Uuid::nil());
        let addr = format!("30175:{}:persona", "ab".repeat(32));
        for key in ["authors", "ids", "#e", "#p", "#d", "#h", "#k", "#t"] {
            for with_a in [false, true] {
                let mut json = serde_json::json!({"kinds": [7], key: []});
                if with_a {
                    json["#a"] = serde_json::json!([addr]);
                }
                let filter: Filter = serde_json::from_value(json).unwrap();
                assert_eq!(
                    query_params(&filter, None, community).kinds,
                    Some(vec![]),
                    "empty {key} (with #a: {with_a}) must match nothing"
                );
            }
        }

        let empty_d_value: Filter =
            serde_json::from_value(serde_json::json!({"kinds": [30175], "#d": [""]})).unwrap();
        assert_eq!(
            query_params(&empty_d_value, None, community).kinds,
            Some(vec![30175]),
            "an empty string is a real #d value, not an empty set"
        );
    }

    #[test]
    fn test_extract_channel_id_single_channel() {
        let channel_id = uuid::Uuid::new_v4();
        let filters = vec![filter_with_channel(channel_id)];
        assert_eq!(extract_channel_id_from_filters(&filters), Some(channel_id));
    }

    #[test]
    fn extract_channel_id_from_multi_value_filter_returns_none() {
        let channel_a = uuid::Uuid::new_v4();
        let channel_b = uuid::Uuid::new_v4();
        let filter: Filter = serde_json::from_value(serde_json::json!({
            "#h": [channel_a.to_string(), channel_b.to_string()],
        }))
        .unwrap();

        assert_eq!(extract_channel_id_from_filter(&filter), None);
        assert_eq!(
            query_params(
                &filter,
                extract_channel_id_from_filter(&filter),
                buzz_core::tenant::CommunityId::from_uuid(uuid::Uuid::nil()),
            )
            .channel_id,
            None,
            "multi-channel OR filters must not be narrowed to their first channel",
        );
    }

    #[test]
    fn valid_channel_union_survives_malformed_or_empty_explicit_siblings() {
        let valid = uuid::Uuid::new_v4();
        for sibling in [
            serde_json::json!({"#h": ["not-a-uuid"]}),
            serde_json::json!({"#h": []}),
        ] {
            let filters = [
                filter_with_channel(valid),
                serde_json::from_value(sibling).expect("parse sibling filter"),
            ];
            assert_eq!(
                extract_channel_ids_from_filters(&filters),
                Some(vec![valid]),
            );
        }

        let malformed_only: Filter =
            serde_json::from_value(serde_json::json!({"#h": ["not-a-uuid"]}))
                .expect("parse malformed filter");
        assert_eq!(
            extract_channel_ids_from_filters(&[malformed_only]),
            Some(Vec::new()),
            "malformed-only explicit scope must remain match-nothing, never global",
        );
    }

    #[test]
    fn explicit_channel_limit_is_aggregate_and_counts_every_value() {
        let channel_values = |count: usize| {
            (0..count)
                .map(|_| uuid::Uuid::new_v4().to_string())
                .collect::<Vec<_>>()
        };
        let at_limit: Filter = serde_json::from_value(serde_json::json!({
            "#h": channel_values(MAX_EXPLICIT_CHANNEL_VALUES),
        }))
        .unwrap();
        assert!(extract_channel_ids_from_filters_limited(&[at_limit]).is_ok());

        let first: Filter = serde_json::from_value(serde_json::json!({
            "#h": channel_values(MAX_EXPLICIT_CHANNEL_VALUES),
        }))
        .unwrap();
        let duplicate_over_limit: Filter = serde_json::from_value(serde_json::json!({
            "#h": [uuid::Uuid::nil().to_string()],
        }))
        .unwrap();
        assert_eq!(
            extract_channel_ids_from_filters_limited(&[first, duplicate_over_limit]),
            Err(()),
        );

        let global_then_over_limit = [
            Filter::new(),
            serde_json::from_value(serde_json::json!({
                "#h": channel_values(MAX_EXPLICIT_CHANNEL_VALUES + 1),
            }))
            .unwrap(),
        ];
        assert_eq!(
            extract_channel_ids_from_filters_limited(&global_then_over_limit),
            Err(()),
            "a global filter must not hide an over-limit explicit filter",
        );
    }

    #[test]
    fn multi_value_h_scope_intersects_access_before_limit() {
        let channel_a = uuid::Uuid::new_v4();
        let channel_b = uuid::Uuid::new_v4();
        let unrelated_c = uuid::Uuid::new_v4();
        let unauthorized = uuid::Uuid::new_v4();
        let filter: Filter = serde_json::from_value(serde_json::json!({
            "#h": [
                channel_a.to_string(),
                channel_b.to_string(),
                unauthorized.to_string(),
                "not-a-uuid"
            ],
            "limit": 1
        }))
        .unwrap();
        let mut query = query_params(
            &filter,
            extract_channel_id_from_filter(&filter),
            buzz_core::tenant::CommunityId::from_uuid(uuid::Uuid::nil()),
        );

        apply_channel_scope_to_query(
            &mut query,
            &filter,
            None,
            &[channel_a, channel_b, unrelated_c],
        );

        let scoped_channels = query.channel_ids.expect("explicit channel scope");
        assert_eq!(scoped_channels.len(), 2);
        assert!(scoped_channels.contains(&channel_a));
        assert!(scoped_channels.contains(&channel_b));
        assert!(!query.channel_ids_include_global);
        assert_eq!(query.limit, Some(1));
    }

    #[test]
    fn multi_value_h_scope_remains_explicit_when_only_one_channel_is_authorized() {
        let authorized = uuid::Uuid::new_v4();
        let unauthorized = uuid::Uuid::new_v4();
        let filter: Filter = serde_json::from_value(serde_json::json!({
            "#h": [authorized.to_string(), unauthorized.to_string()],
        }))
        .unwrap();
        let mut query = query_params(
            &filter,
            extract_channel_id_from_filter(&filter),
            buzz_core::tenant::CommunityId::from_uuid(uuid::Uuid::nil()),
        );

        apply_channel_scope_to_query(&mut query, &filter, None, &[authorized]);

        assert_eq!(query.channel_id, None);
        assert_eq!(query.channel_ids, Some(vec![authorized]));
        assert!(!query.channel_ids_include_global);
    }

    #[test]
    fn empty_or_unauthorized_h_scope_matches_nothing() {
        for values in [serde_json::json!([]), serde_json::json!(["not-a-uuid"])] {
            let filter: Filter =
                serde_json::from_value(serde_json::json!({ "#h": values })).unwrap();
            let mut query = query_params(
                &filter,
                None,
                buzz_core::tenant::CommunityId::from_uuid(uuid::Uuid::nil()),
            );

            apply_channel_scope_to_query(&mut query, &filter, None, &[uuid::Uuid::new_v4()]);

            assert_eq!(query.channel_ids, Some(Vec::new()));
            assert!(!query.channel_ids_include_global);
        }
    }

    #[test]
    fn test_extract_channel_id_mixed_channels_returns_none() {
        let channel_a = uuid::Uuid::new_v4();
        let channel_b = uuid::Uuid::new_v4();
        let filters = vec![
            filter_with_channel(channel_a),
            filter_with_channel(channel_b),
        ];
        assert_eq!(extract_channel_id_from_filters(&filters), None);
    }

    #[test]
    fn test_extract_channel_id_no_channel_tag_returns_none() {
        let filters = vec![Filter::new()];
        assert_eq!(extract_channel_id_from_filters(&filters), None);
    }

    #[test]
    fn test_extract_channel_id_one_filter_missing_channel_returns_none() {
        // Even if one filter has a channel, a second filter without one makes it global.
        let channel_id = uuid::Uuid::new_v4();
        let filters = vec![filter_with_channel(channel_id), Filter::new()];
        assert_eq!(extract_channel_id_from_filters(&filters), None);
    }

    #[test]
    fn test_extract_channel_id_same_channel_multiple_filters() {
        let channel_id = uuid::Uuid::new_v4();
        let filters = vec![
            filter_with_channel(channel_id),
            filter_with_channel(channel_id),
        ];
        assert_eq!(extract_channel_id_from_filters(&filters), Some(channel_id));
    }

    #[test]
    fn test_search_filter_detection() {
        let search_filter = Filter::new().search("hello world");
        let filters = [search_filter];
        assert!(filters.iter().any(|f| f.search.is_some()));
    }

    #[test]
    fn dm_visibility_requires_p_tag_even_with_ids() {
        let p_tag = SingleLetterTag::lowercase(Alphabet::P);
        let authed = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let other = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let snapshot_id = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
        let dm_vis = nostr::Kind::Custom(buzz_core::kind::KIND_DM_VISIBILITY as u16);

        // Knowing another viewer's snapshot id must NOT authorize reading it:
        // ids alone, or ids + someone else's #p, are both rejected.
        let ids_only = Filter::new()
            .kind(dm_vis)
            .id(nostr::EventId::from_hex(snapshot_id).unwrap());
        assert!(!p_gated_filters_authorized(&[ids_only], authed));

        let ids_wrong_p = Filter::new()
            .kind(dm_vis)
            .id(nostr::EventId::from_hex(snapshot_id).unwrap())
            .custom_tags(p_tag, [other]);
        assert!(!p_gated_filters_authorized(&[ids_wrong_p], authed));

        // The owner querying their own snapshot (by #p) is allowed, ids or not.
        let owner = Filter::new().kind(dm_vis).custom_tags(p_tag, [authed]);
        assert!(p_gated_filters_authorized(&[owner], authed));

        // Membership notices are relay-signed too: knowing one's id is not
        // authorization (a system channel's notice names a hidden channel).
        for kind in [
            buzz_core::kind::KIND_MEMBER_ADDED_NOTIFICATION,
            buzz_core::kind::KIND_MEMBER_REMOVED_NOTIFICATION,
        ] {
            let ids_only = Filter::new()
                .kind(nostr::Kind::Custom(kind as u16))
                .id(nostr::EventId::from_hex(snapshot_id).unwrap());
            assert!(!p_gated_filters_authorized(&[ids_only], authed));
            let own = Filter::new()
                .kind(nostr::Kind::Custom(kind as u16))
                .id(nostr::EventId::from_hex(snapshot_id).unwrap())
                .custom_tags(p_tag, [authed]);
            assert!(p_gated_filters_authorized(&[own], authed));
        }
    }

    /// NIP-AM: kind 44200 must deny `{kinds:[44200], ids:[...]}` by non-owner.
    /// Thufir's implementation note: the helper treats explicit-kind+ids and
    /// kindless ids differently. Explicit `{kinds:[44200], ids:[...]}` is denied;
    #[test]
    fn agent_turn_metric_requires_p_tag_even_with_ids() {
        let p_tag = SingleLetterTag::lowercase(Alphabet::P);
        let authed = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let other = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let event_id = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
        let metric_kind = nostr::Kind::Custom(buzz_core::kind::KIND_AGENT_TURN_METRIC as u16);

        // Case 1: {kinds:[44200], ids:[...]} — explicit kind, should require #p owner.
        let explicit_kind_ids_only = Filter::new()
            .kind(metric_kind)
            .id(nostr::EventId::from_hex(event_id).unwrap());
        assert!(
            !p_gated_filters_authorized(&[explicit_kind_ids_only], authed),
            "kind:44200 + ids without matching #p must be denied"
        );

        let explicit_kind_wrong_p = Filter::new()
            .kind(metric_kind)
            .id(nostr::EventId::from_hex(event_id).unwrap())
            .custom_tags(p_tag, [other]);
        assert!(
            !p_gated_filters_authorized(&[explicit_kind_wrong_p], authed),
            "kind:44200 + ids + wrong #p must be denied"
        );

        // Case 2: kindless {ids:[...]} — the existing ids exemption applies
        // at this filter-authorization gate (consistent with other p-gated kinds).
        // The kindless path is closed at the result level by
        // `reader_authorized_for_event` (buzz-core/src/filter.rs), which gates
        // kind:44200 delivery to the #p owner across all pull paths (WS historical,
        // HTTP bridge) and live fan-out. Pass-through here is correct; the
        // result-level gate is the enforcement point for this path.
        let kindless_ids = Filter::new().id(nostr::EventId::from_hex(event_id).unwrap());
        assert!(
            p_gated_filters_authorized(&[kindless_ids], authed),
            "kindless ids filter passes this filter gate — result-level gate closes the path"
        );

        // Case 3: owner querying by #p is allowed.
        let owner_by_p = Filter::new().kind(metric_kind).custom_tags(p_tag, [authed]);
        assert!(
            p_gated_filters_authorized(&[owner_by_p], authed),
            "kind:44200 with matching #p must be allowed"
        );

        // Case 4: owner querying by #p + ids is allowed.
        let owner_p_and_ids = Filter::new()
            .kind(metric_kind)
            .id(nostr::EventId::from_hex(event_id).unwrap())
            .custom_tags(p_tag, [authed]);
        assert!(
            p_gated_filters_authorized(&[owner_p_and_ids], authed),
            "kind:44200 with matching #p and ids must be allowed"
        );
    }

    #[test]
    fn test_mixed_search_and_non_search_detection() {
        let search_filter = Filter::new().search("hello");
        let plain_filter = Filter::new();
        let filters = [search_filter, plain_filter];
        let has_search = filters.iter().any(|f| f.search.is_some());
        let has_non_search = filters.iter().any(|f| f.search.is_none());
        assert!(has_search && has_non_search, "should detect mixed filters");
    }

    #[test]
    fn test_all_search_filters_not_mixed() {
        let f1 = Filter::new().search("hello");
        let f2 = Filter::new().search("world");
        let filters = [f1, f2];
        let has_search = filters.iter().any(|f| f.search.is_some());
        let has_non_search = filters.iter().any(|f| f.search.is_none());
        assert!(has_search);
        assert!(!has_non_search, "all-search filters should not be mixed");
    }

    #[test]
    fn agent_observer_subscription_requires_matching_p_tag() {
        let p_tag = SingleLetterTag::lowercase(Alphabet::P);
        let authed = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let other = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

        let missing_p = Filter::new().kind(nostr::Kind::Custom(
            buzz_core::kind::KIND_AGENT_OBSERVER_FRAME as u16,
        ));
        assert!(!p_gated_filters_authorized(&[missing_p], authed));

        let wrong_p = Filter::new()
            .kind(nostr::Kind::Custom(
                buzz_core::kind::KIND_AGENT_OBSERVER_FRAME as u16,
            ))
            .custom_tags(p_tag, [other]);
        assert!(!p_gated_filters_authorized(&[wrong_p], authed));

        let matching_p = Filter::new()
            .kind(nostr::Kind::Custom(
                buzz_core::kind::KIND_AGENT_OBSERVER_FRAME as u16,
            ))
            .custom_tags(p_tag, [authed]);
        assert!(p_gated_filters_authorized(&[matching_p], authed));
    }

    #[test]
    fn d_tag_pushdown_only_for_nip33_kinds() {
        let d_tag = SingleLetterTag::lowercase(Alphabet::D);

        // NIP-33 kind with #d → pushdown active
        let nip33_filter = Filter::new()
            .kind(nostr::Kind::Custom(30023))
            .custom_tags(d_tag, ["my-slug"]);
        let q = query_params(
            &nip33_filter,
            None,
            buzz_core::tenant::CommunityId::from_uuid(uuid::Uuid::nil()),
        );
        assert_eq!(q.d_tag, Some("my-slug".to_string()));

        // Non-NIP-33 kind with #d → pushdown NOT active (would miss rows with d_tag=NULL)
        let non_nip33_filter = Filter::new()
            .kind(nostr::Kind::Custom(1))
            .custom_tags(d_tag, ["some-value"]);
        let q2 = query_params(
            &non_nip33_filter,
            None,
            buzz_core::tenant::CommunityId::from_uuid(uuid::Uuid::nil()),
        );
        assert_eq!(q2.d_tag, None);

        // Mixed kinds (one NIP-33, one not) → pushdown NOT active
        let mixed_filter = Filter::new()
            .kinds([nostr::Kind::Custom(30023), nostr::Kind::Custom(1)])
            .custom_tags(d_tag, ["slug"]);
        let q3 = query_params(
            &mixed_filter,
            None,
            buzz_core::tenant::CommunityId::from_uuid(uuid::Uuid::nil()),
        );
        assert_eq!(q3.d_tag, None);

        // No kinds specified → pushdown NOT active
        let no_kinds_filter = Filter::new().custom_tags(d_tag, ["slug"]);
        let q4 = query_params(
            &no_kinds_filter,
            None,
            buzz_core::tenant::CommunityId::from_uuid(uuid::Uuid::nil()),
        );
        assert_eq!(q4.d_tag, None);

        // Multi-value #d → pushdown NOT active (can't push OR into single column match)
        let multi_d_filter = Filter::new()
            .kind(nostr::Kind::Custom(30023))
            .custom_tags(d_tag, ["slug-a", "slug-b"]);
        let q5 = query_params(
            &multi_d_filter,
            None,
            buzz_core::tenant::CommunityId::from_uuid(uuid::Uuid::nil()),
        );
        assert_eq!(q5.d_tag, None);
    }

    #[test]
    fn restricted_search_scope_excludes_global_results() {
        let channel_id = uuid::Uuid::new_v4();

        let scope = build_search_channel_scope_filter(&[channel_id], false)
            .expect("restricted tokens with channel access should still search that channel");

        // A scoped token with channel access but include_global=false must scope
        // to exactly that channel — never broaden to channel-less/global events.
        match scope {
            buzz_search::ChannelScope::Channels(ids) => assert_eq!(ids, vec![channel_id]),
            other => panic!("expected Channels([channel_id]), got {other:?}"),
        }
    }

    #[test]
    fn restricted_search_scope_without_accessible_channels_matches_nothing() {
        assert!(
            build_search_channel_scope_filter(&[], false).is_none(),
            "restricted tokens must not fall back to global search results"
        );
    }

    /// Three real x-only pubkeys (valid for `PublicKey::from_hex`). Distinct,
    /// so we can label them clearly in tests.
    fn three_pubkeys() -> (String, String, String) {
        let agent = nostr::Keys::generate().public_key().to_hex();
        let owner = nostr::Keys::generate().public_key().to_hex();
        let attacker = nostr::Keys::generate().public_key().to_hex();
        (agent, owner, attacker)
    }

    #[test]
    fn push_lease_requires_self_author_filter() {
        let (owner, other, _) = three_pubkeys();
        let owner_key = nostr::PublicKey::from_hex(&owner).unwrap();
        let other_key = nostr::PublicKey::from_hex(&other).unwrap();
        let own = Filter::new()
            .kind(nostr::Kind::Custom(buzz_core::kind::KIND_PUSH_LEASE as u16))
            .author(owner_key);
        let foreign = Filter::new()
            .kind(nostr::Kind::Custom(buzz_core::kind::KIND_PUSH_LEASE as u16))
            .author(other_key);
        let bare = Filter::new().kind(nostr::Kind::Custom(buzz_core::kind::KIND_PUSH_LEASE as u16));

        assert!(author_only_filters_authorized(
            std::slice::from_ref(&own),
            &owner
        ));
        assert!(!author_only_filters_authorized(&[foreign], &owner));
        assert!(!author_only_filters_authorized(&[bare], &owner));
    }

    #[test]
    fn mixed_filter_omits_another_authors_push_lease() {
        let owner_keys = nostr::Keys::generate();
        let reader_keys = nostr::Keys::generate();
        let lease = nostr::EventBuilder::new(
            nostr::Kind::Custom(buzz_core::kind::KIND_PUSH_LEASE as u16),
            "ciphertext",
        )
        .sign_with_keys(&owner_keys)
        .unwrap();
        let public = nostr::EventBuilder::new(nostr::Kind::TextNote, "public")
            .sign_with_keys(&owner_keys)
            .unwrap();

        assert!(is_author_only_event(
            &lease,
            &reader_keys.public_key().to_bytes()
        ));
        assert!(!is_author_only_event(
            &lease,
            &owner_keys.public_key().to_bytes()
        ));
        assert!(!is_author_only_event(
            &public,
            &reader_keys.public_key().to_bytes()
        ));
    }

    #[test]
    fn engram_gate_allows_agent_querying_own() {
        let (agent, owner, _) = three_pubkeys();
        let p_tag = SingleLetterTag::lowercase(Alphabet::P);
        let f = Filter::new()
            .kind(nostr::Kind::Custom(KIND_AGENT_ENGRAM as u16))
            .author(nostr::PublicKey::from_hex(&agent).unwrap())
            .custom_tags(p_tag, [&owner]);
        assert!(engram_filters_authorized(&[f], &agent));
    }

    #[test]
    fn engram_gate_allows_owner_querying() {
        let (agent, owner, _) = three_pubkeys();
        let p_tag = SingleLetterTag::lowercase(Alphabet::P);
        // Owner-side read: knows the agent's pubkey, queries with #p=self.
        let f = Filter::new()
            .kind(nostr::Kind::Custom(KIND_AGENT_ENGRAM as u16))
            .author(nostr::PublicKey::from_hex(&agent).unwrap())
            .custom_tags(p_tag, [&owner]);
        assert!(engram_filters_authorized(&[f], &owner));
    }

    #[test]
    fn engram_gate_allows_owner_with_no_authors_filter() {
        // Owner doesn't necessarily know the agent's pubkey ahead of time.
        let (_, owner, _) = three_pubkeys();
        let p_tag = SingleLetterTag::lowercase(Alphabet::P);
        let f = Filter::new()
            .kind(nostr::Kind::Custom(KIND_AGENT_ENGRAM as u16))
            .custom_tags(p_tag, [&owner]);
        assert!(engram_filters_authorized(&[f], &owner));
    }

    #[test]
    fn engram_gate_rejects_unrelated_reader() {
        let (agent, owner, attacker) = three_pubkeys();
        let p_tag = SingleLetterTag::lowercase(Alphabet::P);
        // Attacker tries to fish for engrams between agent and owner.
        let f = Filter::new()
            .kind(nostr::Kind::Custom(KIND_AGENT_ENGRAM as u16))
            .author(nostr::PublicKey::from_hex(&agent).unwrap())
            .custom_tags(p_tag, [&owner]);
        assert!(!engram_filters_authorized(&[f], &attacker));
    }

    #[test]
    fn engram_gate_rejects_bare_kind_filter() {
        // {kinds:[30174]} with no authors and no #p — open fishing.
        let (agent, _, _) = three_pubkeys();
        let f = Filter::new().kind(nostr::Kind::Custom(KIND_AGENT_ENGRAM as u16));
        assert!(!engram_filters_authorized(&[f], &agent));
    }

    #[test]
    fn engram_gate_rejects_wildcard_kind_filter() {
        // Filter with no kinds field at all — matches everything including
        // engrams; must still be gated.
        let (agent, _, _) = three_pubkeys();
        let f = Filter::new();
        assert!(!engram_filters_authorized(&[f], &agent));
    }

    #[test]
    fn engram_gate_skips_non_engram_kinds() {
        // Filter not targeting engrams — pass through; this gate is silent.
        let (agent, _, _) = three_pubkeys();
        let f = Filter::new().kind(nostr::Kind::Custom(9));
        assert!(engram_filters_authorized(&[f], &agent));
    }

    #[test]
    fn engram_gate_allows_ids_lookup() {
        // Specific event ids — knowing the id implies prior authorization.
        let (agent, _, _) = three_pubkeys();
        let id = nostr::EventId::from_hex(
            "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789",
        )
        .unwrap();
        let f = Filter::new()
            .kind(nostr::Kind::Custom(KIND_AGENT_ENGRAM as u16))
            .id(id);
        assert!(engram_filters_authorized(&[f], &agent));
    }

    #[test]
    fn engram_gate_rejects_mixed_authors_with_unauthed() {
        // {authors:[self, attacker]} — must reject; an author-list with any
        // non-self entry could let an attacker piggy-back on the agent's
        // legitimate query path.
        let (agent, other, _) = three_pubkeys();
        let f = Filter::new()
            .kind(nostr::Kind::Custom(KIND_AGENT_ENGRAM as u16))
            .authors([
                nostr::PublicKey::from_hex(&agent).unwrap(),
                nostr::PublicKey::from_hex(&other).unwrap(),
            ]);
        assert!(!engram_filters_authorized(&[f], &agent));
    }

    // These filters are the shape an authenticated relay member would send
    // to try to harvest indexed engram envelopes via the search path. The
    // gate must reject them regardless of the presence of `search`.

    #[test]
    fn engram_gate_rejects_bare_kind_search_filter() {
        // {"search":"*", "kinds":[30174]} — exactly the bypass codex found.
        let (agent, _, _) = three_pubkeys();
        let f = Filter::new()
            .kind(nostr::Kind::Custom(KIND_AGENT_ENGRAM as u16))
            .search("*");
        assert!(!engram_filters_authorized(&[f], &agent));
    }

    #[test]
    fn engram_gate_rejects_wildcard_kind_search_filter() {
        // {"search":"foo"} — no `kinds` field at all matches engrams too.
        let (agent, _, _) = three_pubkeys();
        let f = Filter::new().search("foo");
        assert!(!engram_filters_authorized(&[f], &agent));
    }

    #[test]
    fn engram_gate_allows_authored_engram_search() {
        // Agent searching their own engrams by content keyword is legitimate.
        let (agent, _, _) = three_pubkeys();
        let f = Filter::new()
            .kind(nostr::Kind::Custom(KIND_AGENT_ENGRAM as u16))
            .author(nostr::PublicKey::from_hex(&agent).unwrap())
            .search("foo");
        assert!(engram_filters_authorized(&[f], &agent));
    }

    #[test]
    fn p_gate_rejects_bare_kind_search_filter_for_gift_wrap() {
        // P-gated kinds (observer frames, member notifications) are indexed
        // too. Same bypass shape: {"search":"x","kinds":[<p-gated kind>]}.
        // Use KIND_AGENT_OBSERVER_FRAME — globally stored, p-gated, indexed.
        let (agent, _, _) = three_pubkeys();
        let f = Filter::new()
            .kind(nostr::Kind::Custom(
                buzz_core::kind::KIND_AGENT_OBSERVER_FRAME as u16,
            ))
            .search("x");
        assert!(!p_gated_filters_authorized(&[f], &agent));
    }

    // ── NIP-AO: an owner's connection may subscribe to its agents' control frames ──

    fn observer_filter(p_values: &[&str]) -> Filter {
        Filter::new()
            .kind(nostr::Kind::Custom(KIND_AGENT_OBSERVER_FRAME as u16))
            .custom_tags(
                SingleLetterTag::lowercase(Alphabet::P),
                p_values.iter().copied(),
            )
    }

    #[test]
    fn observer_control_gate_admits_owned_agents_only() {
        let (agent, owner, stranger) = three_pubkeys();
        let owned = HashSet::from([agent.clone()]);
        let gate =
            |filters: &[Filter]| p_gated_filters_authorized_for_owner(filters, &owner, &owned);

        assert!(gate(&[observer_filter(&[&agent])]), "owned agent");
        assert!(
            gate(&[observer_filter(&[&owner, &agent])]),
            "self plus owned agent"
        );
        assert!(!gate(&[observer_filter(&[&stranger])]), "unowned agent");
        assert!(
            !gate(&[observer_filter(&[&agent, &stranger])]),
            "one unowned value rejects the filter"
        );
        assert!(
            !gate(&[observer_filter(&[&owner]), observer_filter(&[&stranger])]),
            "one failing filter rejects the REQ"
        );
        // Without the owned set (COUNT, HTTP bridge), the reader-only rule holds.
        assert!(!p_gated_filters_authorized(
            &[observer_filter(&[&agent])],
            &owner
        ));
    }

    #[test]
    fn observer_control_gate_keeps_reader_only_rule_for_other_p_gated_kinds() {
        let (agent, owner, _) = three_pubkeys();
        let owned = HashSet::from([agent.clone()]);
        let p_tag = SingleLetterTag::lowercase(Alphabet::P);
        let gate = |filter: Filter| p_gated_filters_authorized_for_owner(&[filter], &owner, &owned);

        let gift_wrap = nostr::Kind::Custom(buzz_core::kind::KIND_GIFT_WRAP as u16);
        assert!(!gate(
            Filter::new().kind(gift_wrap).custom_tags(p_tag, [&agent])
        ));
        assert!(
            !gate(observer_filter(&[&agent]).kind(gift_wrap)),
            "24200 beside another P-gated kind"
        );
        assert!(
            !gate(Filter::new().custom_tags(p_tag, [&agent])),
            "a kindless filter can match every P-gated kind"
        );
        assert!(
            gate(observer_filter(&[&agent]).kind(nostr::Kind::TextNote)),
            "an ungated kind beside 24200 does not widen what the filter can read"
        );
    }

    #[test]
    fn observer_control_gate_caps_p_values() {
        let owner = nostr::Keys::generate().public_key().to_hex();
        let agents: Vec<String> = (0..=MAX_OBSERVER_CONTROL_AGENTS)
            .map(|_| nostr::Keys::generate().public_key().to_hex())
            .collect();
        let owned: HashSet<String> = agents.iter().cloned().collect();
        let refs: Vec<&str> = agents.iter().map(String::as_str).collect();

        let at_cap = observer_filter(&refs[..MAX_OBSERVER_CONTROL_AGENTS]);
        assert!(p_gated_filters_authorized_for_owner(
            std::slice::from_ref(&at_cap),
            &owner,
            &owned
        ));
        assert_eq!(
            observer_control_candidates(&[at_cap], &owner).len(),
            MAX_OBSERVER_CONTROL_AGENTS
        );

        let over_cap = observer_filter(&refs);
        assert!(!p_gated_filters_authorized_for_owner(
            std::slice::from_ref(&over_cap),
            &owner,
            &owned
        ));
        assert!(
            observer_control_candidates(&[over_cap], &owner).is_empty(),
            "an over-cap filter causes no ownership read"
        );
    }

    #[test]
    fn observer_control_candidates_name_only_foreign_agents_in_24200_filters() {
        let (agent, owner, other) = three_pubkeys();
        let p_tag = SingleLetterTag::lowercase(Alphabet::P);
        // The usual REQs (own telemetry, other kinds) cause no ownership read.
        assert!(observer_control_candidates(&[observer_filter(&[&owner])], &owner).is_empty());
        assert!(observer_control_candidates(
            &[Filter::new()
                .kind(nostr::Kind::TextNote)
                .custom_tags(p_tag, [&agent])],
            &owner
        )
        .is_empty());
        assert!(
            observer_control_candidates(&[Filter::new().custom_tags(p_tag, [&agent])], &owner)
                .is_empty()
        );

        let candidates = observer_control_candidates(
            &[
                observer_filter(&[&owner, &agent, "not-a-pubkey"]),
                observer_filter(&[&agent, &other]),
            ],
            &owner,
        );
        let hex: Vec<String> = candidates.iter().map(nostr::PublicKey::to_hex).collect();
        assert_eq!(hex, vec![agent, other], "deduplicated, reader left out");
    }

    // ── filter_can_match_result_gated_kinds + result_gated_count_safe_for_pushdown ──

    #[test]
    fn result_gated_wildcard_filter_can_match() {
        // No kinds constraint — could match anything, including 44200 / 30622.
        let f = Filter::new();
        assert!(filter_can_match_result_gated_kinds(&f));
    }

    #[test]
    fn result_gated_explicit_44200_can_match() {
        let f = Filter::new().kind(nostr::Kind::Custom(
            buzz_core::kind::KIND_AGENT_TURN_METRIC as u16,
        ));
        assert!(filter_can_match_result_gated_kinds(&f));
    }

    #[test]
    fn result_gated_explicit_30622_can_match() {
        let f = Filter::new().kind(nostr::Kind::Custom(
            buzz_core::kind::KIND_DM_VISIBILITY as u16,
        ));
        assert!(filter_can_match_result_gated_kinds(&f));
    }

    #[test]
    fn result_gated_kind_9_only_cannot_match() {
        let f = Filter::new().kind(nostr::Kind::TextNote);
        assert!(!filter_can_match_result_gated_kinds(&f));
    }

    #[test]
    fn result_gated_safe_pushdown_requires_p_self() {
        let (owner, _agent, _other) = three_pubkeys();
        let p_tag = nostr::SingleLetterTag::lowercase(nostr::Alphabet::P);
        let f = nostr::Filter::new()
            .kind(nostr::Kind::Custom(
                buzz_core::kind::KIND_AGENT_TURN_METRIC as u16,
            ))
            .custom_tags(p_tag, [owner.clone()]);
        // Owner querying their own metrics — safe to push down.
        assert!(result_gated_count_safe_for_pushdown(&f, &owner));
    }

    #[test]
    fn result_gated_safe_pushdown_rejects_when_p_is_other() {
        let (owner, _agent, other) = three_pubkeys();
        let p_tag = nostr::SingleLetterTag::lowercase(nostr::Alphabet::P);
        let f = nostr::Filter::new()
            .kind(nostr::Kind::Custom(
                buzz_core::kind::KIND_AGENT_TURN_METRIC as u16,
            ))
            .custom_tags(p_tag, [other.clone()]);
        // Authenticated as owner but #p is someone else — NOT safe.
        assert!(!result_gated_count_safe_for_pushdown(&f, &owner));
    }

    #[test]
    fn result_gated_safe_pushdown_rejects_when_no_p_tag() {
        let (owner, _agent, _other) = three_pubkeys();
        let f = nostr::Filter::new().kind(nostr::Kind::Custom(
            buzz_core::kind::KIND_AGENT_TURN_METRIC as u16,
        ));
        // No #p tag — fallback required.
        assert!(!result_gated_count_safe_for_pushdown(&f, &owner));
    }

    // ── W3: B2 REQ gate — barrier expiry mid-flight blocks subscription registration
    //
    // Arms `before_req_registration` — the hook immediately before `acquire_effect()`
    // in the REQ registration path. Dispatches `handle_req` with a live (not-yet-
    // cancelled) gate, waits for the hook to signal the handler reached the permit
    // boundary, fires expiry (cancel), then releases the hook. The handler tries
    // `acquire_effect()` and gets `SessionExpired`, sends CLOSED without inserting
    // the subscription.
    //
    // Hook location: `handlers/req.rs`, immediately before `acquire_effect()`.
    //
    // Mutation evidence:
    //   A) Delete `#[cfg(test)] before_req_registration(...)` from req.rs →
    //      hook never fires → `arrived_rx` times out → test panics.
    //   B) Remove `acquire_effect()` from req.rs → handler inserts the subscription
    //      despite the cancelled gate → `subs.is_empty()` assertion panics.
    //   C) Change gate to `off_mode` → `acquire_effect()` succeeds after cancel
    //      → subscription IS inserted → `subs.is_empty()` assertion panics.

    async fn w3_b2_req_barrier_expiry_mid_flight_blocks_subscription_registration_body() {
        use nostr::{Filter, Keys};
        use std::collections::HashMap;
        use std::sync::Arc;
        use tokio::sync::mpsc;
        use tokio_util::sync::CancellationToken;
        use uuid::Uuid;

        let keys = Keys::generate();
        let deadline = chrono::Utc::now() + chrono::Duration::hours(1);

        // Live gate — NOT pre-cancelled. acquire_effect succeeds unless we fire expiry.
        let cancel = CancellationToken::new();
        let gate = crate::nip_fi_gate::SessionAdmissionGate::new(deadline, cancel.clone());

        let community = buzz_core::tenant::CommunityId::from_uuid(Uuid::nil());

        let (send_tx, mut send_rx) = mpsc::channel::<axum::extract::ws::Message>(8);
        let (ctrl_tx, _ctrl_rx) = mpsc::channel::<axum::extract::ws::Message>(8);
        let (terminal_ctrl_tx, _terminal_ctrl_rx) = mpsc::channel::<axum::extract::ws::Message>(1);
        let subscriptions = Arc::new(tokio::sync::Mutex::new(HashMap::new()));

        let conn = Arc::new(crate::connection::ConnectionState {
            refusal_budget: Default::default(),
            conn_id: Uuid::new_v4(),
            tenant: buzz_core::tenant::TenantContext::resolved(community, "test.local".to_string()),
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
            subscriptions: Arc::clone(&subscriptions),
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

        let state = crate::state::tests::test_state().await;
        let sub_id = "w3-barrier-test".to_string();
        // Kind:1 (TextNote) — not p-gated — so the filter clears all pre-gate
        // authorization checks and reaches the `before_req_registration` hook.
        let filters = vec![Filter::new().kind(nostr::Kind::TextNote).limit(1)];

        // Arm the barrier: fires when handle_req reaches before_req_registration.
        let (arrived_rx, release) = crate::nip_fi_test_hooks::req_registration_hook::arm(community);

        let conn2 = Arc::clone(&conn);
        let state2 = Arc::clone(&state);
        let handle =
            tokio::spawn(async move { handle_req(sub_id, filters, vec![], conn2, state2).await });

        // Wait for the handler to reach the permit boundary.
        tokio::time::timeout(std::time::Duration::from_secs(5), arrived_rx)
            .await
            .expect("W3: handler must reach before_req_registration within 5s")
            .expect("arrived channel closed");

        // Fire expiry: cancel so acquire_effect returns SessionExpired.
        cancel.cancel();

        // Release — handler resumes, calls acquire_effect(), gets SessionExpired.
        release.notify_one();

        tokio::time::timeout(std::time::Duration::from_secs(5), handle)
            .await
            .expect("W3: handle_req must return within 5s after hook release")
            .expect("handle_req task must not panic");

        // The subscription map must be empty — the gate blocked the handler
        // before any map insertion.
        let subs = subscriptions.lock().await;
        assert!(
            subs.is_empty(),
            "W3: expired gate must prevent subscription registration; subs = {subs:?}"
        );

        // A CLOSED frame must have been sent with the authorization denied message.
        let frame = send_rx
            .try_recv()
            .expect("W3: handler must send CLOSED on expired gate");
        match frame {
            axum::extract::ws::Message::Text(t) => {
                assert!(
                    t.contains("authorization denied"),
                    "W3: CLOSED message must contain 'authorization denied'; got: {t}"
                );
            }
            other => panic!("W3: expected Text CLOSED frame, got {other:?}"),
        }
    }

    // ── P1-a: huddle-liveness REQ gate — barrier expiry blocks query + emission ──────
    //
    // Arms `before_liveness_req` — the hook immediately before `acquire_effect()`
    // in the `filters_are_huddle_liveness_only` branch of `handle_req`. Dispatches
    // `handle_req` with a KIND_HUDDLE_LIVENESS filter with an authorized `#h` channel
    // (seeded into the accessible-channel caches so no DB call is needed) and a live
    // gate. Waits for the hook, fires expiry, then releases. The handler must return
    // CLOSED "authorization denied" and the `liveness_query_counter` must remain 0 —
    // proving the permit gate stopped execution before the `huddle_started_links` DB
    // call boundary, not merely at the denial-text seam.
    //
    // Hook location: `handlers/req.rs`, immediately before `acquire_effect()`
    // in the liveness branch.
    //
    // Mutation evidence:
    //   A) Delete `#[cfg(test)] before_liveness_req(...)` from req.rs →
    //      hook never fires → `arrived_rx` times out → test panics.
    //   B) Remove `acquire_effect()` from the liveness branch →
    //      handler proceeds past the gate into `handle_huddle_liveness_req` →
    //      `before_liveness_query` fires → `liveness_query_counter` = 1 →
    //      `assert_eq!(query_count, 0)` panics.
    //   C) Change gate to `off_mode` → `acquire_effect()` always succeeds →
    //      same as (B).
    #[tokio::test]
    async fn p1a_huddle_liveness_req_barrier_expiry_blocks_query_and_emission() {
        use nostr::{Filter, Keys};
        use std::collections::HashMap;
        use std::sync::Arc;
        use tokio::sync::mpsc;
        use tokio_util::sync::CancellationToken;
        use uuid::Uuid;

        let keys = Keys::generate();
        let deadline = chrono::Utc::now() + chrono::Duration::hours(1);

        let cancel = CancellationToken::new();
        let gate = crate::nip_fi_gate::SessionAdmissionGate::new(deadline, cancel.clone());

        // Use a distinct community UUID for this test to avoid interference with
        // other tests that also use Uuid::nil(). The liveness_query_counter and
        // liveness_req_hook are keyed per community.
        let community =
            buzz_core::tenant::CommunityId::from_uuid(Uuid::from_u128(0x0000_0001_1500_0000));

        let (send_tx, mut send_rx) = mpsc::channel::<axum::extract::ws::Message>(8);
        let (ctrl_tx, _ctrl_rx) = mpsc::channel::<axum::extract::ws::Message>(8);
        let (terminal_ctrl_tx, _terminal_ctrl_rx) = mpsc::channel::<axum::extract::ws::Message>(1);
        let subscriptions = Arc::new(tokio::sync::Mutex::new(HashMap::new()));

        let conn = Arc::new(crate::connection::ConnectionState {
            refusal_budget: Default::default(),
            conn_id: Uuid::new_v4(),
            tenant: buzz_core::tenant::TenantContext::resolved(community, "test.local".to_string()),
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
            subscriptions: Arc::clone(&subscriptions),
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

        let state = crate::state::tests::test_state().await;

        // Seed the accessible-channel caches so the handle_req
        // membership check succeeds without a real DB connection.
        let channel_uuid = Uuid::from_u128(0xDEAD_BEEF_CAFE_1500);
        let pubkey_bytes = keys.public_key().to_bytes().to_vec();
        state.seed_accessible_channels(community, pubkey_bytes, vec![channel_uuid]);

        // Register the liveness query counter — proves the DB call boundary.
        let query_count = crate::nip_fi_test_hooks::liveness_query_counter::register(community);

        let sub_id = "p1a-liveness-barrier-test".to_string();

        // KIND_HUDDLE_LIVENESS with #h = channel_uuid:
        //   - `filters_are_huddle_liveness_only` → true (kind-only check)
        //   - `extract_channel_ids_from_filters_limited` → Some([channel_uuid])
        //   - accessible-channel cache hit → channel is authorized
        //   - `authorized_requested_channels` = Some([channel_uuid]) → non-empty
        //   - handler enters the liveness branch, reaches before_liveness_req hook
        let h_tag = nostr::SingleLetterTag::lowercase(nostr::Alphabet::H);
        let mut filter = Filter::new().kind(nostr::Kind::Custom(
            buzz_core::kind::KIND_HUDDLE_LIVENESS as u16,
        ));
        filter
            .generic_tags
            .entry(h_tag)
            .or_default()
            .insert(channel_uuid.to_string());
        let filters = vec![filter];

        // Arm the barrier: fires when handle_req reaches before_liveness_req.
        let (arrived_rx, release) = crate::nip_fi_test_hooks::liveness_req_hook::arm(community);

        let conn2 = Arc::clone(&conn);
        let state2 = Arc::clone(&state);
        let handle =
            tokio::spawn(async move { handle_req(sub_id, filters, vec![], conn2, state2).await });

        // Wait for the handler to reach the permit boundary.
        tokio::time::timeout(std::time::Duration::from_secs(5), arrived_rx)
            .await
            .expect("P1-a: handler must reach before_liveness_req within 5s")
            .expect("arrived channel closed");

        // Fire expiry.
        cancel.cancel();

        // Release — handler tries acquire_effect(), gets SessionExpired.
        release.notify_one();

        tokio::time::timeout(std::time::Duration::from_secs(5), handle)
            .await
            .expect("P1-a: handle_req must return within 5s after hook release")
            .expect("handle_req task must not panic");

        // The liveness_query_counter must be 0 — the permit gate must have
        // blocked the handler before the `huddle_started_links` DB call.
        let count = query_count.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            count, 0,
            "P1-a: `huddle_started_links` must NOT be called when gate is expired; count = {count}"
        );
        crate::nip_fi_test_hooks::liveness_query_counter::deregister(community);

        // A CLOSED frame must have been sent with the authorization denied message.
        let frame = send_rx
            .try_recv()
            .expect("P1-a: handler must send CLOSED on expired gate");
        match frame {
            axum::extract::ws::Message::Text(t) => {
                assert!(
                    t.contains("authorization denied"),
                    "P1-a: CLOSED message must contain 'authorization denied'; got: {t}"
                );
            }
            other => panic!("P1-a: expected Text CLOSED frame, got {other:?}"),
        }
    }

    // ── Expiry during a stalled read under a REQ/search permit ────────────────
    //
    // Drives the production `handle_req` path to a hook inside the read-only
    // delivery (after the permit and, for REQ, after registration), stalls there
    // as a hung DB read would, then fires `gate.expire`. `expire` returns only
    // once every effect permit is dropped, so a bounded return proves the
    // permit was released. The subscription must be gone and no EOSE sent.
    //
    // Mutation evidence: replace `unless_cancelled(&conn, history|search)` with
    // a plain `.await` → the handler stays parked at the hook holding the
    // permit → `expire` does not return within the bound → test panics.
    async fn expiry_during_stalled_read_releases_permit(community_bits: u128, search: bool) {
        use nostr::{Filter, Keys};
        use std::collections::HashMap;
        use std::sync::Arc;
        use std::time::Duration;
        use tokio::sync::mpsc;
        use tokio_util::sync::CancellationToken;
        use uuid::Uuid;

        let keys = Keys::generate();
        let deadline = chrono::Utc::now() + chrono::Duration::hours(1);
        let cancel = CancellationToken::new();
        let gate = crate::nip_fi_gate::SessionAdmissionGate::new(deadline, cancel.clone());
        let community = buzz_core::tenant::CommunityId::from_uuid(Uuid::from_u128(community_bits));

        let (send_tx, mut send_rx) = mpsc::channel::<axum::extract::ws::Message>(8);
        let (ctrl_tx, _ctrl_rx) = mpsc::channel::<axum::extract::ws::Message>(8);
        let (terminal_ctrl_tx, _terminal_ctrl_rx) = mpsc::channel::<axum::extract::ws::Message>(1);
        let subscriptions = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
        let conn = Arc::new(crate::connection::ConnectionState {
            refusal_budget: Default::default(),
            conn_id: Uuid::new_v4(),
            tenant: buzz_core::tenant::TenantContext::resolved(community, "test.local".to_string()),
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
            subscriptions: Arc::clone(&subscriptions),
            send_tx,
            ctrl_tx,
            terminal_ctrl_tx,
            cancel: cancel.clone(),
            backpressure_count: Arc::new(std::sync::atomic::AtomicU8::new(0)),
            grace_limit: 3,
            nip_fi_assertion: None,
            session_deadline: Some(deadline),
            nip_fi_gate: Arc::clone(&gate),
            community_control: crate::state::CommunityConnectionControl::new(cancel.clone()),
        });
        let state = crate::state::tests::test_state().await;
        state.seed_accessible_channels(community, keys.public_key().to_bytes().to_vec(), vec![]);

        let mut filter = Filter::new().kind(nostr::Kind::TextNote).limit(1);
        let (arrived_rx, _release) = if search {
            filter = filter.search("stall");
            crate::nip_fi_test_hooks::search_query_hook::arm(community)
        } else {
            crate::nip_fi_test_hooks::req_history_hook::arm(community)
        };

        let handle = tokio::spawn(handle_req(
            "stalled-read".to_string(),
            vec![filter],
            vec![],
            Arc::clone(&conn),
            state,
        ));
        tokio::time::timeout(Duration::from_secs(5), arrived_rx)
            .await
            .expect("handler must reach the stalled read")
            .expect("arrived channel closed");
        assert!(
            subscriptions.lock().await.contains_key("stalled-read"),
            "the read under test must run after the claim"
        );

        // Never release the hook: the read stays stalled. Expiry must still
        // reach quiescence, which requires the permit to be dropped.
        tokio::time::timeout(Duration::from_secs(2), gate.expire(|| {}))
            .await
            .expect("expiry must quiesce within 2s: the stalled read still holds its permit");
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("handle_req must return after cancellation wins")
            .expect("handle_req task must not panic");

        assert!(
            subscriptions.lock().await.is_empty(),
            "cancellation after registration must clean the claim up"
        );
        while let Ok(frame) = send_rx.try_recv() {
            if let axum::extract::ws::Message::Text(t) = frame {
                assert!(
                    !t.contains("EOSE"),
                    "no EOSE after cancellation won; got {t}"
                );
                assert!(
                    !t.contains("\"EVENT\""),
                    "no EVENT after cancellation won; got {t}"
                );
            }
        }
    }

    #[tokio::test]
    async fn expiry_during_stalled_history_read_releases_permit_and_claim() {
        expiry_during_stalled_read_releases_permit(0x0000_0001_7224_0001, false).await;
    }

    #[tokio::test]
    async fn expiry_during_stalled_search_read_releases_permit_and_claim() {
        expiry_during_stalled_read_releases_permit(0x0000_0001_7224_0002, true).await;
    }

    // ── History statement timeout racing expiry ───────────────────────────────
    //
    // Drives the production history read into a real statement timeout (a lock
    // on `events` outlasts the session `statement_timeout`), pauses retirement
    // after the map/registry removal but before the topic release (as a
    // contended `desired_topics` lock would), then expires the gate. Retirement
    // must still finish: every retained topic returns to zero.
    //
    // Mutation evidence: move `close_timed_out_subscription` back inside the
    // `history` future raced by `unless_cancelled` → expiry drops the paused
    // retirement → both channel topics stay retained at 1 → test panics.
    async fn history_timeout_retirement_survives_expiry_body() {
        use super::super::close::test_seam::{Pause, RELEASE_PAUSE};
        use nostr::{Filter, Keys};
        use std::collections::HashMap;
        use std::sync::Arc;
        use std::time::Duration;
        use tokio::sync::mpsc;
        use tokio_util::sync::CancellationToken;
        use uuid::Uuid;

        let url = crate::test_support::database_url();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .after_connect(|c, _| {
                Box::pin(async move {
                    sqlx::query("SET statement_timeout = '200ms'")
                        .execute(c)
                        .await
                        .map(|_| ())
                })
            })
            .connect(&url)
            .await
            .expect("connect to test DB");
        let state = crate::state::tests::test_state_with_database_pool(pool).await;
        let blocker = sqlx::PgPool::connect(&url).await.expect("connect blocker");
        let mut lock = blocker.begin().await.expect("begin blocker");
        sqlx::query("LOCK TABLE events IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *lock)
            .await
            .expect("lock events");

        let keys = Keys::generate();
        let deadline = chrono::Utc::now() + chrono::Duration::hours(1);
        let cancel = CancellationToken::new();
        let gate = crate::nip_fi_gate::SessionAdmissionGate::new(deadline, cancel.clone());
        let community = buzz_core::tenant::CommunityId::from_uuid(Uuid::new_v4());
        let (send_tx, _send_rx) = mpsc::channel::<axum::extract::ws::Message>(8);
        let (ctrl_tx, _ctrl_rx) = mpsc::channel::<axum::extract::ws::Message>(8);
        let (terminal_ctrl_tx, _terminal_ctrl_rx) = mpsc::channel::<axum::extract::ws::Message>(1);
        let subscriptions = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
        let conn = Arc::new(crate::connection::ConnectionState {
            refusal_budget: Default::default(),
            conn_id: Uuid::new_v4(),
            tenant: buzz_core::tenant::TenantContext::resolved(community, "test.local".to_string()),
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
            subscriptions: Arc::clone(&subscriptions),
            send_tx,
            ctrl_tx,
            terminal_ctrl_tx,
            cancel: cancel.clone(),
            backpressure_count: Arc::new(std::sync::atomic::AtomicU8::new(0)),
            grace_limit: 3,
            nip_fi_assertion: None,
            session_deadline: Some(deadline),
            nip_fi_gate: Arc::clone(&gate),
            community_control: crate::state::CommunityConnectionControl::new(cancel.clone()),
        });
        let channels = [Uuid::new_v4(), Uuid::new_v4()];
        state.seed_accessible_channels(
            community,
            keys.public_key().to_bytes().to_vec(),
            channels.to_vec(),
        );
        let filters: Vec<Filter> = channels
            .iter()
            .map(|ch| {
                Filter::new()
                    .kind(nostr::Kind::TextNote)
                    .custom_tag(
                        nostr::SingleLetterTag::lowercase(nostr::Alphabet::H),
                        ch.to_string(),
                    )
                    .limit(1)
            })
            .collect();
        let topics = channels.map(buzz_pubsub::EventTopic::Channel);

        let pause = Arc::new(Pause::default());
        let handle = tokio::spawn(RELEASE_PAUSE.scope(
            Arc::clone(&pause),
            handle_req(
                "timed-out".to_string(),
                filters,
                vec![],
                Arc::clone(&conn),
                Arc::clone(&state),
            ),
        ));
        tokio::time::timeout(Duration::from_secs(5), pause.reached.notified())
            .await
            .expect("history timeout must reach retirement");
        // Retirement holds the lifecycle lock here, so only the index is read.
        assert!(!registered(&state, &conn, "timed-out"));
        for topic in topics {
            assert_eq!(
                state.pubsub.topic_refcount(&conn.tenant, topic).await,
                1,
                "topic release must still be pending at the pause"
            );
        }

        tokio::time::timeout(Duration::from_secs(2), gate.expire(|| {}))
            .await
            .expect("expiry must quiesce while retirement is paused");
        pause.resume.notify_one();
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("handle_req must return once retirement resumes")
            .expect("handle_req task must not panic");
        lock.rollback().await.expect("release events lock");

        assert!(subscriptions.lock().await.is_empty());
        assert!(!registered(&state, &conn, "timed-out"));
        for topic in topics {
            assert_eq!(
                state.pubsub.topic_refcount(&conn.tenant, topic).await,
                0,
                "retirement must release every retained topic despite expiry"
            );
        }
    }

    mod postgres_tests {
        use super::*;

        #[tokio::test]
        #[ignore = "requires Postgres"]
        async fn w3_b2_req_barrier_expiry_mid_flight_blocks_subscription_registration() {
            super::w3_b2_req_barrier_expiry_mid_flight_blocks_subscription_registration_body()
                .await;
        }

        #[tokio::test]
        #[ignore = "requires Postgres"]
        async fn history_timeout_retirement_survives_expiry() {
            super::history_timeout_retirement_survives_expiry_body().await;
        }

        /// NIP-CW keeps any `#p` filter off the narrowed thread route. Two
        /// `#p` values never reach SQL as `p_tag_hex`, so without the adapter's
        /// mark this read took the route and lost a bare reference to the root.
        #[tokio::test]
        #[ignore = "requires Postgres"]
        async fn multi_p_thread_filter_keeps_nip01_results() {
            use nostr::{EventBuilder, Keys, Kind, Tag};
            let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
                .await
                .expect("connect");
            let db = buzz_db::Db::from_pool(pool.clone());
            let community_uuid = uuid::Uuid::new_v4();
            sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
                .bind(community_uuid)
                .bind(format!("multi-p-{}.example", community_uuid.simple()))
                .execute(&pool)
                .await
                .expect("insert community");
            let channel = uuid::Uuid::new_v4();
            sqlx::query(
                "INSERT INTO channels (id, community_id, name, created_by) VALUES ($1, $2, $3, $4)",
            )
            .bind(channel)
            .bind(community_uuid)
            .bind(format!("multi-p-{}", channel.simple()))
            .bind(vec![7_u8; 32])
            .execute(&pool)
            .await
            .expect("insert channel");
            let community = buzz_core::tenant::CommunityId::from_uuid(community_uuid);
            let h = Tag::parse(["h", &channel.to_string()]).expect("h tag");
            let (author, alice, bob) = (Keys::generate(), Keys::generate(), Keys::generate());
            let root = EventBuilder::new(Kind::Custom(9), "root")
                .tags([h.clone()])
                .sign_with_keys(&author)
                .expect("sign root");
            let root_hex = root.id.to_hex();
            // Names the root only in a bare `e` tag, so it has no thread row.
            let bare = EventBuilder::new(Kind::Custom(9), "bare reference")
                .tags([
                    h,
                    Tag::parse(["e", &root_hex]).expect("e tag"),
                    Tag::public_key(alice.public_key()),
                ])
                .sign_with_keys(&author)
                .expect("sign bare");
            for event in [&root, &bare] {
                db.insert_event(buzz_db::Scope::Channel(community, channel), event)
                    .await
                    .expect("insert event");
            }

            let filter = Filter::new()
                .kinds([Kind::Custom(9), Kind::Custom(40002)])
                .custom_tag(SingleLetterTag::lowercase(Alphabet::H), channel.to_string())
                .custom_tag(SingleLetterTag::lowercase(Alphabet::E), root_hex)
                .pubkeys([alice.public_key(), bob.public_key()]);
            let params = query_params(&filter, Some(channel), community);
            let ids: Vec<_> = db
                .query_events_routed(params.scope(), "req_historical", &params)
                .await
                .expect("query")
                .into_iter()
                .filter(|stored| filters_match(std::slice::from_ref(&filter), stored))
                .map(|stored| stored.event.id)
                .collect();
            assert_eq!(ids, vec![bare.id], "two-value #p reads match NIP-01");
        }
    }

    /// How many addressed buffer disconnects `recorder` has counted.
    fn addressed_disconnects(snapshotter: &metrics_util::debugging::Snapshotter) -> u64 {
        snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(key, ..)| key.key().name() == "buzz_addressed_buffer_disconnects_total")
            .map(|(.., value)| match value {
                metrics_util::debugging::DebugValue::Counter(n) => n,
                other => panic!("expected a counter, got {other:?}"),
            })
            .sum()
    }

    async fn claim_owner(conn: &ConnectionState, owner: u64) {
        conn.subscriptions.lock().await.insert(
            "m".to_string(),
            crate::handlers::close::SubOwner {
                owner,
                claimed: true,
            },
        );
    }

    const WAIT: std::time::Duration = std::time::Duration::from_secs(2);

    /// A registry with no silenced holders, for replay sends exercised without one.
    static REGISTRY: std::sync::LazyLock<crate::subscription::SubscriptionRegistry> =
        std::sync::LazyLock::new(crate::subscription::SubscriptionRegistry::new);

    /// An addressed replay frame that finds no room within the bound ends the
    /// connection while the request still owns the ID, and is counted. The
    /// same failure on an ordinary REQ's replay leaves the connection up.
    ///
    /// Mutation: drop the `cancel` after the failed reserve in
    /// `send_replay_frame` → the connection stays up with no EOSE (RED).
    #[tokio::test(start_paused = true)]
    async fn an_addressed_replay_frame_that_never_finds_room_ends_the_connection() {
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let (conn, _rx) = lifecycle_conn_with_buffer(1);
        claim_owner(&conn, 7).await;

        assert!(
            super::super::close::send_if_owner_or_end_connection(
                "m",
                7,
                "one".into(),
                &conn,
                &REGISTRY
            )
            .await,
            "the first frame fits the one-slot buffer"
        );
        assert!(!conn.cancel.is_cancelled());
        assert_eq!(addressed_disconnects(&snapshotter), 0);

        // Control: an ordinary REQ's replay keeps the existing behavior.
        assert!(!super::super::close::send_if_owner("m", 7, "two".into(), &conn).await);
        assert!(
            !conn.cancel.is_cancelled(),
            "an ordinary replay never ends it"
        );

        let started = tokio::time::Instant::now();
        assert!(
            !super::super::close::send_if_owner_or_end_connection(
                "m",
                7,
                "three".into(),
                &conn,
                &REGISTRY
            )
            .await
        );
        assert!(started.elapsed() >= WAIT, "it waited the whole bound");
        assert!(conn.cancel.is_cancelled(), "the connection ends");
        assert_eq!(addressed_disconnects(&snapshotter), 1);
    }

    /// A buffer that other frames keep full but that drains inside the bound
    /// takes the replay frame: no cancel, nothing counted.
    ///
    /// Mutation: try to send without waiting (`conn.send`) in
    /// `send_replay_frame` → the frame is refused and the connection
    /// cancelled (RED).
    #[tokio::test(start_paused = true)]
    async fn an_addressed_replay_frame_waits_for_room_that_comes_in_time() {
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let (conn, mut rx) = lifecycle_conn_with_buffer(1);
        claim_owner(&conn, 7).await;
        assert!(conn.send("another backfill's frame".to_string()));

        let (sent, ()) = tokio::join!(
            super::super::close::send_if_owner_or_end_connection(
                "m",
                7,
                "replay".into(),
                &conn,
                &REGISTRY
            ),
            async {
                tokio::time::sleep(WAIT / 2).await;
                assert!(rx.recv().await.is_some(), "the client drains a frame");
            }
        );

        assert!(sent, "the frame was queued once room came");
        assert!(!conn.cancel.is_cancelled());
        assert_eq!(addressed_disconnects(&snapshotter), 0);
        assert!(matches!(
            rx.recv().await,
            Some(axum::extract::ws::Message::Text(text)) if &*text == "replay"
        ));
    }

    /// A request that a same-ID REQ superseded while it waited for room only
    /// stops, whether room came or the wait ran out: the connection belongs to
    /// its replacement, and nothing is counted.
    ///
    /// Mutation: cancel on a failed reserve before the ownership check in
    /// `send_replay_frame` → the timed-out case cancels the connection (RED).
    #[tokio::test(start_paused = true)]
    async fn a_replay_superseded_while_it_waits_for_room_does_not_end_the_connection() {
        for room_comes in [true, false] {
            let recorder = metrics_util::debugging::DebuggingRecorder::new();
            let snapshotter = recorder.snapshotter();
            let _guard = metrics::set_default_local_recorder(&recorder);
            let (conn, mut rx) = lifecycle_conn_with_buffer(1);
            claim_owner(&conn, 7).await;
            assert!(conn.send("fills the buffer".to_string()));

            let (sent, ()) = tokio::join!(
                super::super::close::send_if_owner_or_end_connection(
                    "m",
                    7,
                    "late".into(),
                    &conn,
                    &REGISTRY
                ),
                async {
                    tokio::time::sleep(WAIT / 4).await;
                    claim_owner(&conn, 8).await;
                    if room_comes {
                        tokio::time::sleep(WAIT / 4).await;
                        assert!(rx.recv().await.is_some());
                    }
                }
            );

            assert!(!sent, "room_comes={room_comes}");
            assert!(
                !conn.cancel.is_cancelled(),
                "room_comes={room_comes}: the replacement keeps the connection"
            );
            assert_eq!(addressed_disconnects(&snapshotter), 0);
            if room_comes {
                assert!(rx.try_recv().is_err(), "the late frame was not queued");
            }
        }
    }

    /// The tags a mentions read pushes into SQL are the ones the post-filter
    /// would otherwise run after `LIMIT`: an extra `#t` or any other letter,
    /// not the channel scope, `#e`, `#a`, a `#p` (single or multi-value,
    /// which keeps the owner-attribution rule) or an already pushed `#d`.
    /// Mutation: push `#p`, `#e` or `#h`, or drop the existing-key check → RED.
    #[test]
    fn remaining_tag_values_are_the_ones_left_to_the_post_filter() {
        let community = buzz_core::CommunityId::from_uuid(uuid::Uuid::nil());
        let relay = nostr::Keys::generate().public_key();
        let filter: Filter = serde_json::from_value(serde_json::json!({
            "kinds": [9],
            "#p": ["a", "b"], "#h": [uuid::Uuid::nil().to_string()],
            "#e": ["e"], "#a": ["a"], "#t": ["topic", "other"], "#x": ["y"], "#T": ["Z"],
        }))
        .unwrap();
        let mut query = filter_to_query_params(&filter, None, community, &relay);
        let before = query.tag_values.clone();
        push_remaining_tag_values(&mut query, &filter);
        let mut pushed: Vec<_> = query.tag_values[before.len()..].to_vec();
        pushed.sort();
        assert_eq!(
            pushed,
            vec![
                ("T".to_owned(), vec!["Z".to_owned()]),
                ("t".to_owned(), vec!["other".to_owned(), "topic".to_owned()]),
                ("x".to_owned(), vec!["y".to_owned()]),
            ]
        );
        // Pushing twice adds nothing.
        let count = query.tag_values.len();
        push_remaining_tag_values(&mut query, &filter);
        assert_eq!(query.tag_values.len(), count);
    }
}
