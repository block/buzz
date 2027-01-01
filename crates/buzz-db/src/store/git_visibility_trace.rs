//! Opt-in projections of repository audience decisions for conformance replay.

use std::sync::atomic::{AtomicBool, Ordering};

use buzz_conformance::{
    discussion::{DeliveryPath, DiscussionAction, DiscussionStep, DISCUSSION_SCHEMA_VERSION},
    OpaqueId,
};
use serde_json::{json, Value};
use sqlx::{postgres::PgRow, Postgres, QueryBuilder, Row};
use uuid::Uuid;

use super::{is_parent_link, push_bindings, push_effective_coordinate, scope_kinds, Reader};
use crate::{CommunityId, CommunityTx, Result};

const TRACE_TARGET: &str = "buzz_discussion_audience";
const PAGE_DENIAL_LIMIT: usize = 1024;

static ENABLED: AtomicBool = AtomicBool::new(false);

/// Configure process-wide audience tracing at startup, before serving reads.
pub fn set_enabled(enabled: bool) {
    ENABLED.store(enabled, Ordering::Relaxed);
}

pub(crate) fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
        && tracing::enabled!(target: TRACE_TARGET, tracing::Level::TRACE)
}

pub(crate) fn emit(record: &Value) {
    let step =
        json!({"schema_version": DISCUSSION_SCHEMA_VERSION, "origin": "relay", "action": record});
    tracing::trace!(target: TRACE_TARGET, record = %step);
}

fn opaque(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

pub(super) fn actor(bytes: &[u8]) -> String {
    hex::encode(&blake3::hash(bytes).as_bytes()[16..])
}

fn coordinate(value: Option<&str>) -> Value {
    match value {
        None => json!({"state": "unresolved"}),
        Some("") => json!({"state": "not_repo"}),
        Some(repo) => json!({"state": "resolved", "repo": opaque(repo.as_bytes())}),
    }
}

// The one link the checker follows, among those the SQL walk follows: an
// uppercase root first, then a marked root, then the first link. Events
// with several distinct parents are outside replay coverage.
fn parent(tags: &Value, kind: i32) -> Option<String> {
    let links: Vec<&Value> = tags
        .as_array()?
        .iter()
        .filter(|tag| is_parent_link(kind, tag))
        .collect();
    let tag = links
        .iter()
        .find(|tag| tag[0] == "E")
        .or_else(|| links.iter().find(|tag| tag[3] == "root"))
        .or_else(|| links.first())?;
    let id = hex::decode(tag[1].as_str()?).ok()?;
    (id.len() == 32).then(|| opaque(&id))
}

pub(crate) fn stamp(community: CommunityId, event: &[u8], kind: i32, row: &PgRow) -> Result<Value> {
    let tags: Value = row.try_get("tags")?;
    let repo: Option<String> = row.try_get("repo_coordinate")?;
    Ok(json!({
        "type": "stamp",
        "community": community.as_uuid(),
        "event": opaque(event),
        "root": parent(&tags, kind),
        "coord": coordinate(repo.as_deref()),
        "phase": "ingest",
    }))
}

pub(crate) fn stage_member(tx: &mut CommunityTx, reader: &[u8], channel: Uuid, present: bool) {
    if !enabled() {
        return;
    }
    let community = tx.community();
    let reader = actor(reader);
    tx.stage_repo_trace(json!({
        "type": "member", "community": community.as_uuid(),
        "reader": reader, "channel": channel, "present": present,
    }));
    if !present {
        tx.stage_repo_trace(json!({
            "type": "evict", "community": community.as_uuid(),
            "reader": reader, "channel": channel,
        }));
    }
}

pub(crate) fn stage_binding(tx: &mut CommunityTx, repo: &str, channel: Option<Uuid>) {
    let community = tx.community();
    tx.stage_repo_trace(json!({
        "type": "bind", "community": community.as_uuid(),
        "repo": opaque(repo.as_bytes()), "channel": channel,
    }));
}

/// Deleting a channel unbinds every repository the read gate binds to it, by
/// pin or by announcement tag, so replay must not hold it either. Runs before
/// the delete, while `push_bindings` still resolves the channel. A 30618-only
/// repository has no bind fact to clear.
// scope-lint: manual: candidates filter on community_id = $1, and push_bindings joins on scoped.community_id
pub(crate) async fn stage_channel_deleted(tx: &mut CommunityTx, channel: Uuid) -> Result<()> {
    if !enabled() {
        return Ok(());
    }
    let community = *tx.community().as_uuid();
    let mut q = QueryBuilder::<Postgres>::new("SELECT scope.coordinate FROM (SELECT ");
    q.push_bind(community).push(
        "::uuid AS community_id) scoped CROSS JOIN LATERAL (
           SELECT '30617:' || owner_pubkey || ':' || repo_id AS coordinate
           FROM git_repo_names WHERE community_id = scoped.community_id AND channel_id = ",
    );
    q.push_bind(channel).push(
        " UNION SELECT '30617:' || encode(pubkey, 'hex') || ':' || d_tag FROM events
           WHERE community_id = scoped.community_id AND kind = 30617
             AND d_tag <> '' AND d_tag NOT LIKE '%:%'
             AND EXISTS (SELECT 1 FROM jsonb_array_elements(tags) tag
               WHERE tag->>0 = 'buzz-channel'
                 AND CASE WHEN pg_input_is_valid(tag->>1, 'uuid') THEN (tag->>1)::uuid END = ",
    );
    q.push_bind(channel)
        .push(")) scope WHERE EXISTS (SELECT 1 FROM (");
    push_bindings(&mut q, "scoped");
    q.push(") binding WHERE binding.channel_id = ")
        .push_bind(channel)
        .push(")");
    let bound: Vec<String> = q.build_query_scalar().fetch_all(tx.conn()).await?;
    for repo in bound {
        stage_binding(tx, &repo, None);
    }
    Ok(())
}

pub(crate) fn stage_visibility(tx: &mut CommunityTx, channel: Uuid, private: bool) {
    if enabled() {
        let community = tx.community();
        tx.stage_repo_trace(json!({
            "type": "visibility", "community": community.as_uuid(),
            "channel": channel, "private": private,
        }));
    }
}

pub(crate) fn stage_ordinary_stamp(tx: &mut CommunityTx, event: &[u8]) {
    if enabled() {
        let community = tx.community();
        tx.stage_repo_trace(json!({
            "type": "stamp", "community": community.as_uuid(),
            "event": opaque(event), "root": null,
            "coord": coordinate(Some("")), "phase": "ingest",
        }));
    }
}

pub(crate) fn stage_grant(tx: &mut CommunityTx, reader: &[u8], repo: &str) {
    if enabled() {
        let community = tx.community();
        tx.stage_repo_trace(json!({
            "type": "grant", "community": community.as_uuid(),
            "reader": actor(reader), "repo": opaque(repo.as_bytes()),
        }));
    }
}

// A SELECT expression. Retain the original PostgreSQL snapshot and hash the
// coordinate before the record crosses the tracing boundary.
// scope-lint: manual: channel_members and binding probes join on {event}.community_id
pub(crate) fn push_observation(
    q: &mut QueryBuilder<Postgres>,
    event: &str,
    reader: Option<&Reader>,
) {
    q.push(format!(
        "(SELECT jsonb_build_object(
            'community', {event}.community_id, 'event', encode({event}.id, 'hex'),
            'reader', "
    ));
    match reader {
        Some(reader) => {
            q.push_bind(actor(&reader.pubkey)).push("::text");
        }
        None => {
            q.push("recipient.actor");
        }
    }
    q.push(format!(
        ", 'repo_coordinate', scope.coordinate,
         'required',
         COALESCE((SELECT jsonb_agg(jsonb_build_object(
              'channel', binding.channel_id, 'private', COALESCE(binding.visibility = 'private', true),
              'member', EXISTS (SELECT 1 FROM channel_members member
                WHERE member.community_id = {event}.community_id AND member.channel_id = binding.channel_id
                  AND member.removed_at IS NULL AND member.role::text <> 'writer' AND member.pubkey = "
    ));
    match reader {
        Some(reader) => {
            q.push_bind(reader.pubkey.to_vec());
        }
        None => {
            q.push("decode(recipient.pubkey, 'hex')");
        }
    }
    q.push("), 'in_scope', ");
    match reader {
        Some(reader) => {
            if let Some(channels) = &reader.channel_ids {
                q.push("COALESCE(binding.channel_id = ANY(")
                    .push_bind(channels.clone())
                    .push("), FALSE)");
            } else {
                q.push("TRUE");
            }
        }
        None => {
            q.push("recipient.channels IS NULL OR COALESCE(binding.channel_id = ANY(recipient.channels), FALSE)");
        }
    }
    q.push(")) FROM (");
    push_bindings(q, event);
    q.push(") binding WHERE binding.visibility IS NULL OR binding.visibility = 'private'), '[]'::jsonb)) FROM LATERAL (SELECT CASE WHEN ")
        .push(format!("{event}.kind = ANY("))
        .push_bind(scope_kinds())
        .push(") THEN ");
    push_effective_coordinate(q, event);
    q.push(" ELSE '' END AS coordinate OFFSET 0) scope)");
}

/// Runtime entry points for repository audience conformance traces.
#[derive(Clone, Copy, Debug)]
pub enum TraceSeam {
    /// Local or cross-node WebSocket fan-out.
    Fanout,
    /// Historical events returned by a WebSocket REQ.
    ReqHistory,
    /// Candidate ranking and pagination in PostgreSQL search.
    Search,
    /// Canonical event hydration after search ranking.
    SearchHydrate,
    /// WebSocket COUNT.
    Count,
    /// Signed HTTP query.
    HttpQuery,
    /// Signed HTTP mentions feed.
    FeedMentions,
    /// Signed HTTP count.
    HttpCount,
}

impl TraceSeam {
    fn labels(self) -> (DeliveryPath, &'static str) {
        match self {
            Self::Fanout => (DeliveryPath::Live, "fanout"),
            Self::ReqHistory => (DeliveryPath::History, "req_history"),
            Self::Search => (DeliveryPath::Search, "search"),
            Self::SearchHydrate => (DeliveryPath::Search, "search_hydrate"),
            Self::Count => (DeliveryPath::Count, "count"),
            Self::HttpQuery => (DeliveryPath::History, "http_query"),
            Self::FeedMentions => (DeliveryPath::History, "feed_mentions"),
            Self::HttpCount => (DeliveryPath::Count, "http_count"),
        }
    }
}

pub(crate) struct Pass {
    id: Uuid,
    community: CommunityId,
    seam: TraceSeam,
    finished: bool,
}

impl Pass {
    pub(crate) fn start(community: CommunityId, seam: TraceSeam) -> Self {
        Self {
            id: Uuid::new_v4(),
            community,
            seam,
            finished: false,
        }
    }

    pub(crate) fn observe(&self, mut record: Value, conn: Option<Uuid>, delivered: bool) {
        let event = record["event"]
            .as_str()
            .and_then(|id| hex::decode(id).ok())
            .map(|id| opaque(&id));
        let coord = coordinate(record["repo_coordinate"].as_str());
        emit(&json!({
            "type": "deliver", "pass": self.id, "event": event,
            "community": record["community"], "reader": record["reader"],
            "conn": opaque(conn.unwrap_or(self.id).as_bytes()), "coord": coord,
            "required": record["required"].take(),
            "verdict": if delivered { "delivered" } else { "withheld" },
        }));
    }

    pub(crate) fn filter_page(self, rows: Vec<PgRow>) -> Result<Vec<PgRow>> {
        let candidates = rows.len();
        let mut selected = Vec::with_capacity(candidates);
        let mut withheld = 0;
        for row in rows {
            if row.try_get("repo_allowed")? {
                self.observe(row.try_get("repo_observation")?, None, true);
                selected.push(row);
            } else if withheld < PAGE_DENIAL_LIMIT {
                self.observe(row.try_get("repo_observation")?, None, false);
                withheld += 1;
            }
        }
        // The extra denied row signals that the observational budget was
        // exceeded. Replay detects the missing observation as a coverage gap.
        self.finish(candidates);
        Ok(selected)
    }

    fn finish_step(&self, candidates: usize) -> DiscussionStep {
        let (path, seam) = self.seam.labels();
        DiscussionStep::new(DiscussionAction::Pass {
            pass: OpaqueId(self.id.to_string()),
            path,
            seam: seam.into(),
            candidates: u32::try_from(candidates).unwrap_or(u32::MAX),
        })
    }

    pub(crate) fn finish(mut self, candidates: usize) {
        emit_step(self.community, self.finish_step(candidates));
        self.finished = true;
    }
}

fn emit_step(community: CommunityId, step: DiscussionStep) {
    if let Ok(record) = step_record(community, step) {
        tracing::trace!(target: TRACE_TARGET, record = %record);
    }
}

fn step_record(community: CommunityId, step: DiscussionStep) -> serde_json::Result<Value> {
    let mut record = serde_json::to_value(step)?;
    record["action"]["community"] = json!(community.as_uuid());
    Ok(record)
}

impl Drop for Pass {
    fn drop(&mut self) {
        if !self.finished {
            emit_step(
                self.community,
                DiscussionStep::new(DiscussionAction::ImplBug {
                    seam: self.seam.labels().1.into(),
                }),
            );
        }
    }
}

// scope-lint: manual: both helpers correlate on the caller's scoped event row
pub(crate) fn push_projection(q: &mut QueryBuilder<Postgres>, event: &str, reader: &Reader) {
    q.push(", ");
    push_observation(q, event, Some(reader));
    q.push(" AS repo_observation, (TRUE");
    super::push_filter(q, event, reader);
    q.push(") AS repo_allowed");
}

// Preserve the original selection and pagination. The extra rows are
// diagnostics only, and never enter the result sent to the caller.
// scope-lint: manual: source is the caller's community-scoped CTE, with no table reads here
pub(crate) fn finish_page(
    q: &mut QueryBuilder<Postgres>,
    source: &str,
    order: &str,
    limit: i64,
    offset: i64,
) {
    q.push(format!(
        ") SELECT * FROM (
            SELECT * FROM {source} WHERE repo_allowed ORDER BY {order} LIMIT "
    ))
    .push_bind(limit)
    .push(" OFFSET ")
    .push_bind(offset)
    .push(format!(
        ") AS visible_rows UNION ALL SELECT * FROM (
            SELECT * FROM {source} WHERE NOT repo_allowed LIMIT {}
        ) AS withheld_rows ORDER BY {order}",
        PAGE_DENIAL_LIMIT + 1
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    // A deletion, reaction or comment stored before its parent records that
    // parent, so replay follows it once the parent resolves. These kinds
    // follow any `e` tag: position 3 of a NIP-25 tag is a pubkey, not a marker.
    #[test]
    fn a_late_parent_resolves_on_replay() {
        use buzz_conformance::discussion::{check_discussion_trace, Coverage};

        let (parent_id, child_id) = ([1; 32], [2; 32]);
        let repo = format!("30617:{}:example", "01".repeat(32));
        for kind in [5, 7, 1111] {
            let tags = json!([["e", hex::encode(parent_id), "", "02".repeat(32)]]);
            let steps: Vec<DiscussionStep> = [
                json!({"type": "stamp", "event": opaque(&child_id),
                       "root": parent(&tags, kind), "coord": coordinate(None), "phase": "ingest"}),
                json!({"type": "stamp", "event": opaque(&parent_id), "root": null,
                       "coord": coordinate(Some(&repo)), "phase": "ingest"}),
                json!({"type": "deliver", "pass": "p", "event": opaque(&child_id),
                       "reader": actor(&[3; 32]), "conn": "c", "coord": coordinate(Some(&repo)),
                       "required": [], "verdict": "delivered"}),
                json!({"type": "pass", "pass": "p", "path": "history",
                       "seam": "req_history", "candidates": 1}),
            ]
            .into_iter()
            .map(|action| {
                serde_json::from_value(json!({"schema_version": DISCUSSION_SCHEMA_VERSION,
                                              "origin": "relay", "action": action}))
                .unwrap()
            })
            .collect();
            let replay = check_discussion_trace(&steps, Coverage::default());
            assert!(replay.is_ok(), "kind {kind}: {replay:?}");
        }
    }

    #[test]
    fn every_pass_emitter_round_trips_through_the_checker_schema() {
        for (seam, path, name) in [
            (TraceSeam::Fanout, DeliveryPath::Live, "fanout"),
            (TraceSeam::ReqHistory, DeliveryPath::History, "req_history"),
            (TraceSeam::Search, DeliveryPath::Search, "search"),
            (
                TraceSeam::SearchHydrate,
                DeliveryPath::Search,
                "search_hydrate",
            ),
            (TraceSeam::Count, DeliveryPath::Count, "count"),
            (TraceSeam::HttpQuery, DeliveryPath::History, "http_query"),
            (
                TraceSeam::FeedMentions,
                DeliveryPath::History,
                "feed_mentions",
            ),
            (TraceSeam::HttpCount, DeliveryPath::Count, "http_count"),
        ] {
            let mut pass = Pass::start(CommunityId::from_uuid(Uuid::nil()), seam);
            let encoded = step_record(pass.community, pass.finish_step(2))
                .unwrap()
                .to_string();
            let decoded: DiscussionStep = serde_json::from_str(&encoded).unwrap();
            assert_eq!(
                decoded.action,
                DiscussionAction::Pass {
                    pass: OpaqueId(pass.id.to_string()),
                    path,
                    seam: name.into(),
                    candidates: 2,
                },
            );
            pass.finished = true;
        }
    }
}
