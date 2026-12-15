//! NIP-45 COUNT handler — aggregate queries with channel access enforcement.

use std::sync::Arc;

use nostr::Filter;
use tracing::warn;

use crate::connection::{AuthState, ConnectionState};
use crate::handlers::req::{
    event_visible_to_reader, filter_can_match_result_gated_kinds,
    filter_can_match_shared_gated_kinds, result_gated_count_safe_for_pushdown,
    DATABASE_ERROR_CLOSED,
};
use crate::protocol::RelayMessage;
use crate::state::AppState;

/// Handle a COUNT message: require auth, enforce channel access, execute filters,
/// and return the aggregate count.
pub async fn handle_count(
    sub_id: String,
    filters: Vec<Filter>,
    conn: Arc<ConnectionState>,
    state: Arc<AppState>,
) {
    let mut access = crate::access::ReadLog::count(&conn, &sub_id, &filters);
    // Require auth
    let (pubkey, token_channel_ids, authority_only) = {
        match conn.auth_state_snapshot() {
            AuthState::Authenticated(ctx) => (
                ctx.pubkey.to_bytes(),
                ctx.channel_ids.clone(),
                crate::api::relay_members::is_authority_only(&ctx.scopes),
            ),
            _ => {
                conn.send(RelayMessage::closed(
                    &sub_id,
                    "auth-required: not authenticated",
                ));
                access.deny("auth_required");
                return;
            }
        }
    };

    // A key admitted only as a channel's named membership authority (NIP-MA)
    // counts that channel's metadata and member list, through the grants, and
    // nothing else.
    if authority_only
        && !filters
            .iter()
            .all(super::membership_authority::authority_only_may_read_filter)
    {
        conn.send(RelayMessage::closed(
            &sub_id,
            super::membership_authority::NOT_A_RELAY_MEMBER,
        ));
        access.deny("not_relay_member");
        return;
    }

    // P-gated kinds (gift wraps, member notifications, observer frames) require
    // the caller's own pubkey in the #p tag — same enforcement as WS REQ handler.
    let pubkey_bytes = pubkey.to_vec();
    let authed_pubkey_hex = hex::encode(&pubkey_bytes);
    if !super::req::p_gated_filters_authorized(&filters, &authed_pubkey_hex) {
        conn.send(RelayMessage::closed(
            &sub_id,
            "restricted: p-gated kinds require #p tag matching your pubkey",
        ));
        access.deny("p_gated");
        return;
    }
    if !super::req::engram_filters_authorized(&filters, &authed_pubkey_hex) {
        conn.send(RelayMessage::closed(
            &sub_id,
            "restricted: agent-engram reads require authors=[self] or #p=[self]",
        ));
        access.deny("engram_gated");
        return;
    }
    if !super::req::author_only_filters_authorized(&filters, &authed_pubkey_hex) {
        conn.send(RelayMessage::closed(
            &sub_id,
            "restricted: author-only kinds require authors=[self]",
        ));
        access.deny("author_only");
        return;
    }

    let requested_channel_sets =
        match super::req::extract_channel_ids_from_filters_limited(&filters) {
            Ok(_) => filters
                .iter()
                .map(|filter| {
                    super::req::extract_channel_ids_from_filters(std::slice::from_ref(filter))
                })
                .collect::<Vec<_>>(),
            Err(()) => {
                conn.send(RelayMessage::closed(
                    &sub_id,
                    "restricted: too many explicit channels",
                ));
                access.deny("too_many_channels");
                return;
            }
        };

    // Get channels this user can access — same enforcement as WS REQ handler.
    let (mut accessible_channels, cached_access) = match state
        .get_channel_access_cached(conn.tenant.community(), &pubkey_bytes)
        .await
    {
        Ok(mut access) => (std::mem::take(&mut access.implicit), access),
        Err(e) => {
            warn!(sub_id = %sub_id, error_kind = %e.kind(), "Failed to get accessible channels");
            conn.send(RelayMessage::closed(&sub_id, DATABASE_ERROR_CLOSED));
            access.error("database_error");
            return;
        }
    };
    // Narrow to the token's channel scope, mirroring the WS REQ handler. Without
    // this, a scoped token would COUNT events in channels outside its scope via
    // the no-channel-filter SQL pushdown below (which counts every accessible
    // channel). The per-filter targeted-channel repair is bounded by the same
    // scope through `confirm_requested_channel_access`'s `token_channel_ids` argument.
    if let Some(allowed) = token_channel_ids.as_deref() {
        accessible_channels.retain(|channel_id| allowed.contains(channel_id));
    }
    // Named-only channels (system, and types added later) are outside
    // `accessible_channels`; a filter that names one counts it in its own
    // scope only, as in the WS REQ handler.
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
            warn!(sub_id = %sub_id, error_kind = %e.kind(), "Failed to get readable named-only channels");
            conn.send(RelayMessage::closed(&sub_id, DATABASE_ERROR_CLOSED));
            access.error("database_error");
            return;
        }
    };

    // The metadata this reader may read without the channel (NIP-MA), looked
    // up once when any filter counts kind:39000.
    let group_metadata_channels = match super::req::resolve_group_metadata_channels(
        &state,
        conn.tenant.community(),
        &pubkey_bytes,
        filters.iter(),
        &cached_access,
        &named_only,
        authority_only,
    )
    .await
    {
        Ok(channels) => super::req::within_token_scope(channels, token_channel_ids.as_deref()),
        Err(e) => {
            warn!(sub_id = %sub_id, error_kind = %e.kind(), "Group metadata lookup failed");
            conn.send(RelayMessage::closed(&sub_id, DATABASE_ERROR_CLOSED));
            access.error("database_error");
            return;
        }
    };

    // The lists this reader may read without the channel (NIP-MA), from the
    // same access read as the metadata above.
    let member_list_grants = super::req::list_grants_within_token_scope(
        super::req::resolve_member_list_grants(
            filters.iter(),
            &cached_access,
            &named_only,
            authority_only,
        ),
        token_channel_ids.as_deref(),
    );
    let grants = super::req::Grants {
        metadata: &group_metadata_channels,
        lists: member_list_grants.channels(),
        ..Default::default()
    };

    // The requests and decisions this reader may read without the channel
    // (NIP-MA), looked up once when any filter counts them.
    let request_reads = match super::req::resolve_request_reads(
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
            warn!(sub_id = %sub_id, error_kind = %e.kind(), "Request read lookup failed");
            conn.send(RelayMessage::closed(&sub_id, DATABASE_ERROR_CLOSED));
            access.error("database_error");
            return;
        }
    };

    // B2: acquire effect permit immediately before the first DB count query.
    // The permit is held through all count queries and the COUNT response.
    // Off-mode: proceed unconditionally.
    // [FI-TRACE-LEASE-BOUND, B2 seam: COUNT query]
    //
    // Test hook: fires immediately before acquire_effect.
    // [nip_fi_test_hooks::count_query_hook]
    #[cfg(test)]
    crate::nip_fi_test_hooks::before_count_query(conn.tenant.community()).await;
    let _count_permit = match conn.nip_fi_gate.acquire_effect().await {
        Ok(permit) => permit,
        Err(crate::nip_fi_gate::SessionExpired) => {
            // Fix 4: [FI-TRACE-DENIAL-ORACLE] gate is off_mode when no assertion
            // exists, so SessionExpired here always implies an active FI session.
            conn.send(RelayMessage::closed(
                &sub_id,
                "restricted: authorization denied",
            ));
            access.deny("session_expired");
            return;
        }
    };

    // For each filter, count matching events with channel access enforcement.
    let mut total: u64 = 0;
    for (filter, requested_channels) in filters.iter().zip(requested_channel_sets) {
        // Determine if this filter can match a shared-gated kind (30175, 30178)
        // — if so, the fast path must be bypassed because it has no per-event
        // shared-tag check. A fast count over those kinds would include foreign
        // unshared events, leaking the existence of private agent activity.
        let needs_shared_gate_filtering = filter_can_match_shared_gated_kinds(filter);
        // Determine if this filter can match result-gated kinds (`RESULT_GATED_KINDS`)
        // that require a per-event owner check. When the fast SQL path would
        // count matching rows without calling reader_authorized_for_event, a
        // non-owner learns the existence of events they are not allowed to see.
        // The only safe pushdown is when #p is pinned to the authenticated
        // reader's own pubkey.
        let needs_result_gated_filtering = filter_can_match_result_gated_kinds(filter)
            && !result_gated_count_safe_for_pushdown(filter, &authed_pubkey_hex);

        if let Some(channel) =
            self_membership_channel(filter, &authed_pubkey_hex).filter(|channel| {
                token_channel_ids
                    .as_deref()
                    .is_none_or(|ids| ids.contains(channel))
            })
        {
            match self_membership_count(&state, conn.tenant.community(), channel, &pubkey_bytes)
                .await
            {
                Ok(0) => {}
                Ok(n) => {
                    total += n;
                    continue;
                }
                Err(e) => {
                    conn.send(RelayMessage::closed(
                        &sub_id,
                        &super::req::db_read_closed_reason(&e),
                    ));
                    access.db_failed(&e);
                    return;
                }
            }
        }

        if let Some(requested_channels) = requested_channels {
            let repaired_from = accessible_channels.len();
            if let Err(e) = super::req::confirm_requested_channel_access(
                &state,
                conn.tenant.community(),
                &pubkey_bytes,
                &requested_channels,
                token_channel_ids.as_deref(),
                &mut accessible_channels,
                named_only.ids(),
            )
            .await
            {
                warn!(sub_id = %sub_id, error_kind = %e.kind(), "Channel membership confirmation failed");
                conn.send(RelayMessage::closed(&sub_id, DATABASE_ERROR_CLOSED));
                access.error("database_error");
                return;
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
                warn!(sub_id = %sub_id, error_kind = %e.kind(), "Failed to classify repaired channels");
                conn.send(RelayMessage::closed(&sub_id, DATABASE_ERROR_CLOSED));
                access.error("database_error");
                return;
            }
            if authority_only {
                accessible_channels.clear();
                named_only = Default::default();
            }
            let filter_scope = super::system_channels::filter_channel_scope(
                filter,
                &accessible_channels,
                &named_only,
            );
            // A channel whose kind:39000 or kind:39002 this reader may read
            // without reading the channel (NIP-MA) is authorized for that kind
            // only. The requested names are indexed (the short side) and the
            // filter's scope scanned once, not hashed whole.
            let reads_requests = super::req::filter_reads_requests(filter);
            let in_scope =
                buzz_db::grant_set::names_found_in(&requested_channels, [filter_scope.as_ref()]);
            let authorized_requested: Vec<_> = requested_channels
                .iter()
                .copied()
                .filter(|channel_id| {
                    in_scope.contains(channel_id)
                        || grants.covers(filter, channel_id)
                        || (reads_requests
                            && super::req::reads_channel(&request_reads, *channel_id))
                })
                .collect();
            if authorized_requested.is_empty() {
                continue;
            }
            // Channel is accessible — count with pushability check.
            let mut query = super::req::build_event_query_from_filter(
                filter,
                &pubkey,
                token_channel_ids.as_deref(),
                &state,
                conn.tenant.community(),
            )
            .await;
            // Preserve the original explicit multi-channel shape even when
            // authorization narrows it to one channel. The helper must write
            // that intersection into `channel_ids`; synthesizing `Some(A)` here
            // would leave a query built from multi-#h completely unscoped. The
            // single-channel shortcut is the query's own: the builder names a
            // channel only for a filter with exactly one `#h` value. The
            // normalized request set is not that: `#h` values that parse to the
            // same channel, or one channel and a malformed value, are one
            // requested channel in a query the builder saw as several values,
            // and a shortcut taken from the set leaves such a query unscoped.
            let ch_id = query.channel_id;
            super::req::apply_channel_scope_to_query(&mut query, filter, ch_id, &filter_scope);
            // SQL visibility pushdown (author-only and shared-gated kinds) before ORDER/LIMIT.
            query.reader = Some(pubkey_bytes.clone());
            super::req::grant_group_metadata(
                &mut query,
                filter,
                &group_metadata_channels,
                &filter_scope,
            );
            super::req::grant_member_lists(&mut query, filter, &member_list_grants, &filter_scope);
            super::req::grant_request_reads(&mut query, filter, &request_reads, &filter_scope);
            if super::req::filter_fully_pushable(filter)
                && !needs_result_gated_filtering
                && !needs_shared_gate_filtering
            {
                match state
                    .db
                    .count_events_routed(query.scope(), "count_req", &query)
                    .await
                {
                    Ok(n) => total += n as u64,
                    Err(e) => {
                        conn.send(RelayMessage::closed(
                            &sub_id,
                            &super::req::db_read_closed_reason(&e),
                        ));
                        access.db_failed(&e);
                        return;
                    }
                }
            } else {
                // Fallback: query + post-filter for non-pushable constraints.
                let mut q = query;
                super::req::prepare_count_fallback(&mut q);
                match state
                    .db
                    .query_events_routed_bounded(q.scope(), "count_req_fallback", &q)
                    .await
                {
                    Ok(stored_events) => {
                        if super::req::count_fallback_exceeded(stored_events.len()) {
                            metrics::counter!("buzz_count_fallback_rejections_total").increment(1);
                            conn.send(RelayMessage::closed(
                                &sub_id,
                                "restricted: count filter requires narrower constraints",
                            ));
                            access.deny("count_too_broad");
                            return;
                        }
                        for se in stored_events {
                            if !buzz_core::filter::filters_match(std::slice::from_ref(filter), &se)
                            {
                                continue;
                            }
                            if !event_visible_to_reader(&se.event, &pubkey_bytes) {
                                continue;
                            }
                            total += 1;
                        }
                    }
                    Err(e) => {
                        conn.send(RelayMessage::closed(
                            &sub_id,
                            &super::req::db_read_closed_reason(&e),
                        ));
                        access.db_failed(&e);
                        return;
                    }
                }
            }
        } else {
            // No channel filter — use SQL-level channel_ids pushdown to count
            // only events in accessible channels (+ global events).
            //
            // If the filter has generic tags beyond what SQL can push down
            // (#h, #p single, #d single, #e), we must fall back to
            // query + post-filter to avoid overcounting.
            let mut query = super::req::build_event_query_from_filter(
                filter,
                &pubkey,
                token_channel_ids.as_deref(),
                &state,
                conn.tenant.community(),
            )
            .await;
            if authority_only {
                accessible_channels.clear();
                named_only = Default::default();
            }
            let filter_scope = super::system_channels::filter_channel_scope(
                filter,
                &accessible_channels,
                &named_only,
            );
            super::system_channels::narrow_system_discovery(&mut query, filter, &named_only);
            // SQL visibility pushdown (author-only and shared-gated kinds) before ORDER/LIMIT.
            query.reader = Some(pubkey_bytes.clone());
            super::req::grant_group_metadata(
                &mut query,
                filter,
                &group_metadata_channels,
                &filter_scope,
            );
            super::req::grant_member_lists(&mut query, filter, &member_list_grants, &filter_scope);
            super::req::grant_request_reads(&mut query, filter, &request_reads, &filter_scope);
            // The readable list is the query's own: moved in (a copy only when
            // the scope was borrowed, once), after the grants were narrowed
            // from it by reference.
            query.channel_ids = Some(filter_scope.into_owned());

            if super::req::filter_fully_pushable(filter)
                && !needs_result_gated_filtering
                && !needs_shared_gate_filtering
            {
                query.limit = None; // COUNT doesn't need a row limit
                match state
                    .db
                    .count_events_routed(query.scope(), "count_req", &query)
                    .await
                {
                    Ok(n) => total += n as u64,
                    Err(e) => {
                        conn.send(RelayMessage::closed(
                            &sub_id,
                            &super::req::db_read_closed_reason(&e),
                        ));
                        access.db_failed(&e);
                        return;
                    }
                }
            } else {
                // Fallback: query a bounded candidate set + post-filter.
                super::req::prepare_count_fallback(&mut query);
                match state
                    .db
                    .query_events_routed_bounded(query.scope(), "count_req_fallback", &query)
                    .await
                {
                    Ok(stored_events) => {
                        if super::req::count_fallback_exceeded(stored_events.len()) {
                            metrics::counter!("buzz_count_fallback_rejections_total").increment(1);
                            conn.send(RelayMessage::closed(
                                &sub_id,
                                "restricted: count filter requires narrower constraints",
                            ));
                            access.deny("count_too_broad");
                            return;
                        }
                        for se in stored_events {
                            if !buzz_core::filter::filters_match(std::slice::from_ref(filter), &se)
                            {
                                continue;
                            }
                            if !event_visible_to_reader(&se.event, &pubkey_bytes) {
                                continue;
                            }
                            total += 1;
                        }
                    }
                    Err(e) => {
                        conn.send(RelayMessage::closed(
                            &sub_id,
                            &super::req::db_read_closed_reason(&e),
                        ));
                        access.db_failed(&e);
                        return;
                    }
                }
            }
        }
    }
    conn.send(RelayMessage::count(&sub_id, total));
    access.counted(total);
}

/// The channel a COUNT names when it asks only whether the caller is in that
/// channel's member list: kind:39002 for one channel (`#d`), filtered to the
/// caller's own pubkey (`#p`), with no other constraint but `limit`.
///
/// A writer cannot read the member list of a private channel, so the stored
/// kind:39002 never counts for it. It may still learn its own membership, which
/// its kind:44100 notice already tells it, so a client can check before it
/// posts. REQ and `/query` stay refused: only the count answers.
pub(crate) fn self_membership_channel(filter: &Filter, caller_hex: &str) -> Option<uuid::Uuid> {
    let kinds = filter.kinds.as_ref()?;
    let members_only = kinds.len() == 1
        && kinds
            .iter()
            .all(|kind| u32::from(kind.as_u16()) == buzz_core::kind::KIND_NIP29_GROUP_MEMBERS);
    if !members_only
        || filter.ids.is_some()
        || filter.authors.is_some()
        || filter.search.is_some()
        || filter.since.is_some()
        || filter.until.is_some()
        || filter.generic_tags.len() != 2
    {
        return None;
    }
    let only = |letter| {
        let values = filter
            .generic_tags
            .get(&nostr::SingleLetterTag::lowercase(letter))?;
        let mut values = values.iter();
        let value = values.next()?;
        values.next().is_none().then_some(value)
    };
    if !only(nostr::Alphabet::P)?.eq_ignore_ascii_case(caller_hex) {
        return None;
    }
    let d = only(nostr::Alphabet::D)?;
    // Only the hyphenated form a 39002 carries in its `d` tag: `parse` also
    // takes the braced, simple and urn forms, which name no stored entry.
    d.parse::<uuid::Uuid>()
        .ok()
        .filter(|channel| channel.to_string() == *d)
}

/// 1 when `pubkey` holds an active role in `channel`, a writer's included;
/// otherwise 0.
pub(crate) async fn self_membership_count(
    state: &AppState,
    community: buzz_core::CommunityId,
    channel: uuid::Uuid,
    pubkey: &[u8],
) -> buzz_db::Result<u64> {
    let role = state
        .db
        .get_member_role(buzz_db::Scope::Channel(community, channel), pubkey)
        .await?;
    Ok(u64::from(role.is_some()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_self_only_member_list_count_names_its_channel() {
        let me = nostr::Keys::generate().public_key();
        let other = nostr::Keys::generate().public_key();
        let channel = uuid::Uuid::new_v4();
        let p = nostr::SingleLetterTag::lowercase(nostr::Alphabet::P);
        let d = nostr::SingleLetterTag::lowercase(nostr::Alphabet::D);
        let members = nostr::Kind::Custom(buzz_core::kind::KIND_NIP29_GROUP_MEMBERS as u16);
        let probe = || {
            Filter::new()
                .kind(members)
                .custom_tag(d, channel.to_string())
                .custom_tag(p, me.to_hex())
        };
        let me_hex = me.to_hex();
        assert_eq!(self_membership_channel(&probe(), &me_hex), Some(channel));
        assert_eq!(
            self_membership_channel(&probe().limit(1), &me_hex),
            Some(channel),
            "limit does not widen a count"
        );
        assert_eq!(
            self_membership_channel(&probe(), &me_hex.to_uppercase()),
            Some(channel)
        );
        let refused = [
            ("someone else's pubkey", probe(), other.to_hex()),
            (
                "the whole list",
                Filter::new()
                    .kind(members)
                    .custom_tag(d, channel.to_string()),
                me_hex.clone(),
            ),
            (
                "two pubkeys",
                probe().custom_tag(p, other.to_hex()),
                me_hex.clone(),
            ),
            (
                "two channels",
                probe().custom_tag(d, uuid::Uuid::new_v4().to_string()),
                me_hex.clone(),
            ),
            (
                "another kind too",
                probe().kind(nostr::Kind::Custom(39000)),
                me_hex.clone(),
            ),
            (
                "another tag",
                probe().custom_tag(
                    nostr::SingleLetterTag::lowercase(nostr::Alphabet::H),
                    channel.to_string(),
                ),
                me_hex.clone(),
            ),
            (
                "an id",
                probe().id(nostr::EventId::all_zeros()),
                me_hex.clone(),
            ),
            ("an author", probe().author(other), me_hex.clone()),
            ("a search", probe().search("x"), me_hex.clone()),
            (
                "a time bound",
                probe().since(nostr::Timestamp::from(1)),
                me_hex.clone(),
            ),
            (
                "an upper time bound",
                probe().until(nostr::Timestamp::from(1)),
                me_hex.clone(),
            ),
            (
                "no kinds at all",
                Filter::new()
                    .kinds(Vec::<nostr::Kind>::new())
                    .custom_tag(d, channel.to_string())
                    .custom_tag(p, me.to_hex()),
                me_hex.clone(),
            ),
            (
                "a channel in another uuid form",
                Filter::new()
                    .kind(members)
                    .custom_tag(d, channel.simple().to_string())
                    .custom_tag(p, me.to_hex()),
                me_hex.clone(),
            ),
            (
                "a channel in braces",
                Filter::new()
                    .kind(members)
                    .custom_tag(d, channel.braced().to_string())
                    .custom_tag(p, me.to_hex()),
                me_hex.clone(),
            ),
            (
                "a channel that is not a uuid",
                Filter::new()
                    .kind(members)
                    .custom_tag(d, "general")
                    .custom_tag(p, me.to_hex()),
                me_hex.clone(),
            ),
        ];
        for (what, filter, caller) in refused {
            assert_eq!(self_membership_channel(&filter, &caller), None, "{what}");
        }
    }

    // ── W4: B2 COUNT gate — barrier expiry mid-flight blocks count query ────────
    //
    // Arms `before_count_query` — the hook immediately before `acquire_effect()`
    // in the COUNT query path. Dispatches `handle_count` with a live (not-yet-
    // cancelled) gate, waits for the hook to signal the handler reached the permit
    // boundary, fires expiry (cancel), then releases the hook. The handler tries
    // `acquire_effect()` and gets `SessionExpired`, sends CLOSED without issuing
    // any DB query or modifying any state.
    //
    // Hook location: `handlers/count.rs`, immediately before `acquire_effect()`.
    //
    // Mutation evidence:
    //   A) Delete `#[cfg(test)] before_count_query(...)` from count.rs →
    //      hook never fires → `arrived_rx` times out → test panics.
    //   B) Remove `acquire_effect()` from count.rs → handler falls through to the
    //      DB path. With a lazy pool the query errors out, but the gate boundary is
    //      gone — the CLOSED message changes from "authorization denied" → assertion panics.
    //   C) Change gate to `off_mode` → `acquire_effect()` succeeds after cancel
    //      → handler proceeds, no CLOSED sent at all → `try_recv()` returns `Err`
    //      → assertion panics.

    async fn w4_b2_count_barrier_expiry_mid_flight_blocks_count_query_body() {
        use nostr::Keys;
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

        let state = crate::state::tests::test_state().await;
        let sub_id = "w4-barrier-test".to_string();
        // Kind:1 (TextNote) — not p-gated — so the filter clears all pre-gate
        // authorization checks and reaches the `before_count_query` hook.
        let filters = vec![nostr::Filter::new().kind(nostr::Kind::TextNote).limit(1)];

        // Arm the barrier: fires when handle_count reaches before_count_query.
        let (arrived_rx, release) = crate::nip_fi_test_hooks::count_query_hook::arm(community);

        let conn2 = Arc::clone(&conn);
        let state2 = Arc::clone(&state);
        let handle =
            tokio::spawn(async move { handle_count(sub_id, filters, conn2, state2).await });

        // Wait for the handler to reach the permit boundary.
        tokio::time::timeout(std::time::Duration::from_secs(5), arrived_rx)
            .await
            .expect("W4: handler must reach before_count_query within 5s")
            .expect("arrived channel closed");

        // Fire expiry: cancel so acquire_effect returns SessionExpired.
        cancel.cancel();

        // Release — handler resumes, calls acquire_effect(), gets SessionExpired.
        release.notify_one();

        tokio::time::timeout(std::time::Duration::from_secs(5), handle)
            .await
            .expect("W4: handle_count must return within 5s after hook release")
            .expect("handle_count task must not panic");

        // A CLOSED frame must have been sent with the authorization denied message —
        // no DB query was issued.
        let frame = send_rx
            .try_recv()
            .expect("W4: handler must send CLOSED on expired gate");
        match frame {
            axum::extract::ws::Message::Text(t) => {
                assert!(
                    t.contains("authorization denied"),
                    "W4: CLOSED message must contain 'authorization denied'; got: {t}"
                );
            }
            other => panic!("W4: expected Text CLOSED frame, got {other:?}"),
        }
    }

    mod postgres_tests {
        #[tokio::test]
        #[ignore = "requires Postgres"]
        async fn w4_b2_count_barrier_expiry_mid_flight_blocks_count_query() {
            super::w4_b2_count_barrier_expiry_mid_flight_blocks_count_query_body().await;
        }
    }
}
