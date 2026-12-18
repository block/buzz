//! B-tree candidate discovery. Membership, edits, exact legacy eligibility
//! and the final Rust verification still run on the event in the same snapshot.

use sqlx::{PgConnection, Postgres, QueryBuilder};

use super::{
    media_reference_needles, push_profile_match, push_readable_channel_and_edits, push_tag_match,
    push_visibility, scan_probe, CandidateKey, MediaLookup, ProbeCursor, Reference,
};
use crate::Result;

#[cfg(test)]
mod postgres_tests;

pub(super) async fn completed(conn: &mut PgConnection) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM backfills WHERE id=$1 AND state='completed')",
    )
    .bind(crate::backfill::MEDIA_REFERENCES_BACKFILL_ID)
    .fetch_one(conn)
    .await?)
}

#[derive(Clone, Copy)]
enum Pass {
    Readable,
    RetainedPreview,
    AnyReference,
}

enum Page<'a> {
    First,
    Remaining(&'a CandidateKey),
    Full,
}

pub(super) async fn probe(
    conn: &mut PgConnection,
    lookup: &MediaLookup<'_>,
    tenant: &str,
) -> Result<Reference> {
    let needles = media_reference_needles(lookup.sha256, lookup.ext, lookup.base);
    let mut bytes = 0;
    for pass in [Pass::Readable, Pass::RetainedPreview] {
        let mut cursor = ProbeCursor {
            capture_first: true,
            ..Default::default()
        };
        let stmt = query(lookup, tenant, &needles, pass, Page::First);
        if scan_probe(conn, lookup, stmt, true, &mut bytes, &mut cursor).await?
            == Reference::Readable
        {
            return Ok(Reference::Readable);
        }
        // A SQL LIMIT 1 stops the server as well as the client when the
        // first event grants access. Only a rejected candidate needs paging.
        if let Some(key) = &cursor.first {
            let stmt = query(lookup, tenant, &needles, pass, Page::Remaining(key));
            if scan_probe(conn, lookup, stmt, true, &mut bytes, &mut cursor).await?
                == Reference::Readable
            {
                return Ok(Reference::Readable);
            }
        }
    }
    let stmt = query(lookup, tenant, &needles, Pass::AnyReference, Page::Full);
    scan_probe(
        conn,
        lookup,
        stmt,
        false,
        &mut bytes,
        &mut ProbeCursor::default(),
    )
    .await
}

fn query(
    lookup: &MediaLookup<'_>,
    tenant: &str,
    needles: &[serde_json::Value],
    pass: Pass,
    page: Page<'_>,
) -> QueryBuilder<Postgres> {
    let preview = matches!(pass, Pass::RetainedPreview);
    let readable_only = !matches!(pass, Pass::AnyReference);
    // OFFSET 0 is a non-materializing lateral fence. It keeps each event PK
    // lookup parameterized by the candidate, prevents reordering into a
    // partition scan, and does not drain the B-tree before LIMIT can stop it.
    // scope-lint: manual: mr.community_id and the event PK lookup bind the same community; every correlated row is tenant-scoped
    let mut q = QueryBuilder::new("SELECT e.id,e.pubkey,e.created_at,e.kind,");
    q.push(if preview {
        "jsonb_path_query_array(e.tags, 'strict $[*] ? (@[0] == \"link-preview\")') AS tags,"
    } else {
        "e.tags,"
    });
    q.push("e.content,e.sig,e.received_at,e.channel_id,")
        .push(if readable_only { "true" } else { "false" })
        .push(" AS readable FROM media_references mr CROSS JOIN LATERAL (
            SELECT source.community_id,source.id,source.pubkey,source.created_at,source.kind,source.tags,
                   source.content,source.sig,source.received_at,source.channel_id,source.deleted_at
            FROM events source WHERE source.community_id=")
        .push_bind(*lookup.community.as_uuid())
        .push(" AND source.created_at=mr.event_created_at AND source.id=mr.event_id AND source.deleted_at IS NULL OFFSET 0
              ) e WHERE mr.community_id=")
        .push_bind(*lookup.community.as_uuid())
        .push(" AND mr.sha256=").push_bind(lookup.sha256)
        .push(" AND mr.url_base=ANY(").push_bind(if tenant.is_empty() { vec![""] } else { vec!["", tenant] }).push("::text[])");
    if preview {
        q.push(" AND (mr.source_mask & 2) <> 0");
    }
    if !tenant.is_empty() {
        // Both root-relative and tenant URLs can name the same blob in the
        // same event. Count that event only once, before applying LIMIT.
        q.push(
            " AND (mr.url_base='' OR NOT COALESCE((SELECT true FROM media_references root
             WHERE root.community_id=mr.community_id AND root.sha256=mr.sha256 AND root.url_base=''
               AND root.event_created_at=mr.event_created_at AND root.event_id=mr.event_id",
        );
        if preview {
            q.push(" AND (root.source_mask & 2) <> 0");
        }
        q.push(" LIMIT 1), false))");
    }
    if readable_only {
        push_readable_channel_and_edits(&mut q, lookup.pubkey, preview);
        push_visibility(&mut q, lookup.pubkey);
    }
    // The index deliberately does not key on extension. Reuse legacy
    // eligibility on the *point-joined* row, never as a partition-discovery
    // predicate, so swapping candidate sources cannot grant extension aliases
    // the old probes would not find. Profile matching retains its own rules.
    q.push(" AND (");
    push_tag_match(&mut q, lookup.sha256, needles, if preview { 3 } else { 1 });
    if !preview {
        q.push(" OR ");
        push_profile_match(&mut q, lookup.sha256);
    }
    q.push(")");
    match page {
        Page::First => q.push(" LIMIT 1"),
        Page::Remaining((created_at, id)) => q
            .push(" AND (mr.event_created_at,mr.event_id)<>(")
            .push_bind(*created_at)
            .push(",")
            .push_bind(id.as_slice())
            .push(") LIMIT 1024"),
        Page::Full => q.push(" LIMIT 1025"),
    };
    q
}
