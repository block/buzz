//! Opt-in projections of repository audience decisions for conformance replay.

use std::sync::OnceLock;

use serde_json::{json, Value};
use sqlx::{postgres::PgRow, Postgres, QueryBuilder, Row};
use uuid::Uuid;

use super::{push_bindings, push_effective_coordinate, scope_kinds, Reader};
use crate::{CommunityId, CommunityTx, Result};

const TRACE_TARGET: &str = "buzz_discussion_audience";
const PAGE_DENIAL_LIMIT: usize = 1024;

pub(crate) fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED
        .get_or_init(|| std::env::var("BUZZ_TRACE_DISCUSSION_AUDIENCE").as_deref() == Ok("true"))
        && tracing::enabled!(target: TRACE_TARGET, tracing::Level::TRACE)
}

pub(crate) fn emit(record: &Value) {
    let step = json!({"schema_version": 1, "origin": "relay", "action": record});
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

fn parent(tags: &Value, kind: i32) -> Option<String> {
    if !matches!(kind, 1 | 1111) {
        return None;
    }
    let tags = tags.as_array()?;
    let tag = tags
        .iter()
        .find(|tag| tag[0] == "E" && kind == 1111 || tag[0] == "e" && tag[3] == "root")
        .or_else(|| {
            tags.iter()
                .find(|tag| tag[0] == "e" && matches!(tag[3].as_str(), None | Some("" | "reply")))
        })?;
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
    tx.stage_repo_trace(
        json!({ "type": "bind", "repo": opaque(repo.as_bytes()), "channel": channel }),
    );
}

pub(crate) fn stage_visibility(tx: &mut CommunityTx, channel: Uuid, private: bool) {
    if enabled() {
        tx.stage_repo_trace(json!({"type": "visibility", "channel": channel, "private": private}));
    }
}

pub(crate) fn stage_ordinary_stamp(tx: &mut CommunityTx, event: &[u8]) {
    if enabled() {
        tx.stage_repo_trace(json!({
            "type": "stamp", "event": opaque(event), "root": null,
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
                  AND member.removed_at IS NULL AND member.pubkey = "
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

pub(crate) struct Pass {
    id: Uuid,
    path: &'static str,
    finished: bool,
}

impl Pass {
    pub(crate) fn start(path: &'static str) -> Self {
        Self {
            id: Uuid::new_v4(),
            path,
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
        for row in rows {
            let allowed = row.try_get("repo_allowed")?;
            self.observe(row.try_get("repo_observation")?, None, allowed);
            if allowed {
                selected.push(row);
            }
        }
        if candidates - selected.len() <= PAGE_DENIAL_LIMIT {
            self.finish(candidates);
        }
        Ok(selected)
    }

    pub(crate) fn finish(mut self, candidates: usize) {
        self.finished = true;
        emit(
            &json!({"type": "pass", "pass": self.id, "path": self.path, "candidates": candidates}),
        );
    }
}

impl Drop for Pass {
    fn drop(&mut self) {
        if !self.finished {
            emit(&json!({"type": "impl_bug", "pass": self.id, "seam": self.path}));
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
