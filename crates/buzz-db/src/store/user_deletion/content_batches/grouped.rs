//! Session worklist and set-based validation/mutations. No caller-supplied SQL.
use super::*;
use crate::CommunityTx;
use execute::{items, selection};

/// Tags an erased imported message keeps: its source message ID and source
/// channel, by which a later import finds that it was here and skips it.
pub(super) const IMPORT_TAGS: [&str; 2] = [
    crate::channel_import::IMPORT_ID_TAG,
    crate::channel_import::IMPORT_CHANNEL_TAG,
];

fn tables(batch: &Value) -> Result<Vec<&str>> {
    let mut tables = Vec::new();
    for item in items(batch)? {
        let (table, _) = selection(item)?;
        if !tables.contains(&table) {
            tables.push(table);
        }
    }
    // A batch can straddle selection pages, with an event from the previous
    // page preceding the next page's side rows. Always remove dependants first.
    tables.sort_by_key(|table| match *table {
        "push_leases" | "workflows" => 1,
        "events" => 2,
        _ => 0,
    });
    Ok(tables)
}

fn predicate(table: &str) -> Result<String> {
    Ok(selection(&json!({"table":table}))?
        .1
        .replace("$2", "w.row_key"))
}

fn active(table: &str) -> &'static str {
    match table {
        "push_match_queue" => "COALESCE(t.lease_until>clock_timestamp(),false)",
        "push_wake_outbox" | "operator_listener_outbox" => {
            "t.state='sending' OR COALESCE(t.lease_until>clock_timestamp(),false)"
        }
        _ => "false",
    }
}

pub(super) async fn prepare(conn: &mut PgConnection, community: Uuid, plan: &Plan) -> Result<()> {
    // scope-lint: manual: {table} from fixed selection() list; WHERE t.community_id=$1
    sqlx::query(
        "CREATE TEMP TABLE content_batch_work (
        table_name text NOT NULL, row_key jsonb NOT NULL, batch bigint NOT NULL,
        action text NOT NULL, fingerprint text, PRIMARY KEY(table_name,row_key))",
    )
    .execute(&mut *conn)
    .await?;
    sqlx::query("CREATE INDEX ON content_batch_work(batch,table_name)")
        .execute(&mut *conn)
        .await?;
    let mut all_tables = HashSet::new();
    for batch in &plan.batches {
        sqlx::query(
            "INSERT INTO content_batch_work(table_name,row_key,batch,action)
            SELECT i->>'table',i->'key',$1,i->>'action' FROM jsonb_array_elements($2) i",
        )
        .bind(batch["number"].as_i64())
        .bind(&batch["items"])
        .execute(&mut *conn)
        .await?;
        all_tables.extend(tables(batch)?);
    }
    for table in all_tables {
        let pred = predicate(table)?;
        let active = active(table);
        let query = format!(
            "UPDATE content_batch_work w SET fingerprint=md5(to_jsonb(t)::text)
            FROM {table} t WHERE w.table_name=$2 AND t.community_id=$1 AND {pred}
              AND NOT({active})"
        );
        sqlx::query(sqlx::AssertSqlSafe(query))
            .bind(community)
            .bind(table)
            .execute(&mut *conn)
            .await?;
    }
    let missing: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM content_batch_work WHERE fingerprint IS NULL)",
    )
    .fetch_one(&mut *conn)
    .await?;
    if missing {
        return Err(invalid(
            "selected rows changed or have active work; nothing deleted",
        ));
    }
    Ok(())
}

/// Delete or erase one planned batch. `relay` is the plan's trusted relay
/// public key, the only signer whose [`IMPORT_TAGS`] survive erasing.
pub(super) async fn execute(
    tx: &mut CommunityTx,
    batch: &Value,
    relay: Option<&str>,
) -> Result<()> {
    // scope-lint: manual: {table} from fixed selection() list; all have t.community_id=$1
    let community = *tx.community().as_uuid();
    let number = batch["number"]
        .as_i64()
        .ok_or_else(|| invalid("missing batch number"))?;
    for table in tables(batch)? {
        let pred = predicate(table)?;
        let active = active(table);
        // `FOR UPDATE`, never a weaker lock: it must conflict with the
        // `FOR KEY SHARE` that reply and reaction writers take on the event
        // they name (`reference_check::lock_event`), so a writer in flight
        // finishes before this batch rechecks for references, and a later one
        // finds the event gone. The lock order matches theirs: side rows,
        // reactions among them, sort before events (`tables`).
        let query = format!(
            "SELECT w.fingerprint=md5(to_jsonb(t)::text) AND NOT({active})
            FROM {table} t JOIN content_batch_work w ON w.table_name=$2 AND {pred}
            WHERE t.community_id=$1 AND w.batch=$3 FOR UPDATE OF t"
        );
        let matches: Vec<bool> = sqlx::query_scalar(sqlx::AssertSqlSafe(query))
            .bind(community)
            .bind(table)
            .bind(number)
            .fetch_all(tx.conn())
            .await?;
        let expected = items(batch)?.iter().filter(|i| i["table"] == table).count();
        if matches.len() != expected || matches.iter().any(|m| !m) {
            return Err(invalid(format!(
                "{table} rows changed or have active work; current batch rolled back"
            )));
        }
        children(tx.conn(), community, number, table).await?;
        if table == "events" {
            erase_events(tx, number, relay).await?;
        } else if matches!(table, "workflow_runs" | "workflow_approvals") {
            workflows::scrub(tx, number, table, expected).await?;
        } else {
            let mentions = table == "event_mentions";
            let returning = if mentions {
                " RETURNING t.event_id, t.event_created_at, t.channel_id, t.pubkey_hex"
            } else {
                ""
            };
            let query = format!(
                "DELETE FROM {table} t USING content_batch_work w
                WHERE t.community_id=$1 AND w.table_name=$2 AND w.batch=$3 AND {pred}
                  AND w.action='would_delete'{returning}"
            );
            let affected = if mentions {
                // The mentioned users' index rows are not deleted here: that
                // is another key. Queue the cleanup, carrying who each event
                // mentioned, in this transaction.
                // scope-lint: manual: deletes from event_mentions WHERE t.community_id=$1; content_batch_work is not a tenant table
                let rows: Vec<crate::user_mentions::MentionRow> =
                    sqlx::query_as(sqlx::AssertSqlSafe(query))
                        .bind(community)
                        .bind(table)
                        .bind(number)
                        .fetch_all(tx.conn())
                        .await?;
                let affected = rows.len() as u64;
                crate::user_mentions::stage_removed(
                    tx,
                    &crate::user_mentions::removed_from_rows(rows),
                )
                .await?;
                affected
            } else {
                // scope-lint: manual: deletes from {table} WHERE t.community_id=$1; content_batch_work is not a tenant table
                sqlx::query(sqlx::AssertSqlSafe(query))
                    .bind(community)
                    .bind(table)
                    .bind(number)
                    .execute(tx.conn())
                    .await?
                    .rows_affected()
            };
            if affected as usize != expected {
                return Err(invalid(
                    "planned rows missing or unsupported action; current batch rolled back",
                ));
            }
        }
    }
    Ok(())
}

async fn children(
    conn: &mut PgConnection,
    community: Uuid,
    number: i64,
    table: &str,
) -> Result<()> {
    // scope-lint: manual: outer query reads temp table; every dependent EXISTS has community_id=$1
    let dependent = match table {
        "push_leases" => "EXISTS(SELECT 1 FROM push_wake_outbox WHERE community_id=$1 AND author=decode(w.row_key->>'author','hex') AND installation_id=w.row_key->>'installation_id')",
        "events" => "EXISTS(SELECT 1 FROM event_mentions WHERE community_id=$1 AND event_id=decode(w.row_key->>'id','hex'))
            OR EXISTS(SELECT 1 FROM push_match_queue WHERE community_id=$1 AND event_id=decode(w.row_key->>'id','hex'))
            OR EXISTS(SELECT 1 FROM push_wake_outbox WHERE community_id=$1 AND event_id=decode(w.row_key->>'id','hex'))
            OR EXISTS(SELECT 1 FROM operator_listener_outbox WHERE community_id=$1 AND event_id=decode(w.row_key->>'id','hex'))",
        "workflows" => workflows::DEFINITION_CHILDREN,
        "scheduled_workflow_fires" => workflows::FIRE_HISTORY,
        _ => return Ok(()),
    };
    let query = format!(
        "SELECT EXISTS(SELECT 1 FROM content_batch_work w
        WHERE w.table_name=$2 AND w.batch=$3 AND ({dependent}))"
    );
    let remains: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(query))
        .bind(community)
        .bind(table)
        .bind(number)
        .fetch_one(&mut *conn)
        .await?;
    if remains {
        return Err(invalid(
            "new dependent records appeared; current batch rolled back; rerun to plan them",
        ));
    }
    Ok(())
}

async fn erase_events(tx: &mut CommunityTx, number: i64, relay: Option<&str>) -> Result<()> {
    let community = *tx.community().as_uuid();
    // Only a currently unreferenced row may be physically removed. Also check
    // selected rows in later batches; a concurrent reply must never lose a link.
    // The events are locked `FOR UPDATE` (see `execute`), and this is a later
    // statement under READ COMMITTED: it sees every reply or reaction that
    // committed while that lock waited for its writer.
    let referenced: bool = sqlx::query_scalar(include_str!("recheck.sql"))
        .bind(community)
        .bind(number)
        .fetch_one(tx.conn())
        .await?;
    let removed: Vec<(Vec<u8>, DateTime<Utc>)> = sqlx::query_as(
        "SELECT decode(row_key->>'id','hex'),(row_key->>'created_at')::timestamptz
         FROM content_batch_work WHERE table_name='events' AND batch=$1 AND action='would_delete'",
    )
    .bind(number)
    .fetch_all(tx.conn())
    .await?;
    let legacy =
        legacy_replies::needed(tx.conn(), community, &removed, legacy_replies::LOCKED).await?;
    if referenced || !legacy.is_empty() {
        return Err(invalid("new surviving references appeared; current batch rolled back; rerun to classify delete versus scrub"));
    }
    // Queue the index changes while every row and its edit target still exist.
    let (changed, changed_at): (Vec<Vec<u8>>, Vec<DateTime<Utc>>) =
        sqlx::query_as::<_, (Vec<u8>, DateTime<Utc>)>(
            "SELECT decode(row_key->>'id','hex'),(row_key->>'created_at')::timestamptz
         FROM content_batch_work WHERE table_name='events' AND batch=$1
           AND action IN ('would_delete','would_scrub')",
        )
        .bind(number)
        .fetch_all(tx.conn())
        .await?
        .into_iter()
        .unzip();
    crate::search_outbox::enqueue_events_in_transaction(tx, &changed, &changed_at).await?;
    forget_activity_previews(tx.conn(), community, number).await?;
    // Keep counters consistent in every committed prefix, including interruption.
    sqlx::query(include_str!("account.sql"))
        .bind(community)
        .bind(number)
        .execute(tx.conn())
        .await?;
    sqlx::query("UPDATE events e SET pubkey=''::bytea,content='',sig=''::bytea,
        tags=COALESCE((SELECT jsonb_agg(jsonb_build_array('e',lower(tag->>1),'',tag->>3))
            FROM jsonb_array_elements(e.tags) tag WHERE tag->>0='e'
              AND tag->>3 IN ('root','reply') AND tag->>1 ~ '^[0-9a-fA-F]{64}$'
              AND NOT(e.kind=ANY($3))),'[]'::jsonb)
          || COALESCE((SELECT jsonb_agg(jsonb_build_array(tag->>0,tag->>1))
            FROM jsonb_array_elements(e.tags) tag WHERE e.kind=9
              AND e.pubkey=decode($5,'hex') AND tag->>0=ANY($4)),'[]'::jsonb),
        d_tag=NULL,not_before=NULL,delivered_at=NULL,
        deleted_at=COALESCE(deleted_at,clock_timestamp())
        FROM content_batch_work w WHERE w.table_name='events' AND w.batch=$2
        AND w.action='would_scrub' AND e.community_id=$1
        AND e.id=decode(w.row_key->>'id','hex') AND e.created_at=(w.row_key->>'created_at')::timestamptz")
        // A pin command's `e` tag names its target, not an ancestor to keep.
        .bind(community).bind(number).bind(crate::pins::COMMAND_KINDS.as_slice())
        .bind(IMPORT_TAGS.as_slice()).bind(relay)
        .execute(tx.conn()).await?;
    erase_event_metadata(tx, number).await?;
    detach_imported_leaves(tx, number).await?;
    sqlx::query(
        "DELETE FROM events e USING content_batch_work w
        WHERE w.table_name='events' AND w.batch=$2 AND w.action='would_delete'
          AND e.community_id=$1 AND e.id=decode(w.row_key->>'id','hex')
          AND e.created_at=(w.row_key->>'created_at')::timestamptz",
    )
    .bind(community)
    .bind(number)
    .execute(tx.conn())
    .await?;
    Ok(())
}

/// Take erased imported messages that no reply needs out of their threads:
/// drop their thread metadata and reply links. They stay only so that a later
/// import skips them, which needs neither, and thread reads then never visit
/// them. Runs after the erasing update, which leaves [`IMPORT_TAGS`] only on
/// messages the trusted relay signed.
async fn detach_imported_leaves(tx: &mut CommunityTx, number: i64) -> Result<()> {
    let community = *tx.community().as_uuid();
    let erased: Vec<(Vec<u8>, DateTime<Utc>)> = sqlx::query_as(
        "SELECT e.id,e.created_at FROM content_batch_work w JOIN events e
           ON e.community_id=$1 AND e.id=decode(w.row_key->>'id','hex')
          AND e.created_at=(w.row_key->>'created_at')::timestamptz
         WHERE w.table_name='events' AND w.batch=$2 AND w.action='would_scrub'
           AND e.kind=9 AND e.tags @> jsonb_build_array(jsonb_build_array($3::text))",
    )
    .bind(community)
    .bind(number)
    .bind(crate::channel_import::IMPORT_ID_TAG)
    .fetch_all(tx.conn())
    .await?;
    if erased.is_empty() {
        return Ok(());
    }
    // Replies without thread metadata name their ancestors only in tags.
    let legacy =
        legacy_replies::needed(tx.conn(), community, &erased, legacy_replies::LOCKED).await?;
    let (ids, created): (Vec<Vec<u8>>, Vec<DateTime<Utc>>) = erased
        .into_iter()
        .filter(|(id, _)| !legacy.contains(&hex::encode(id)))
        .unzip();
    // A parent in the same batch becomes a leaf once its replies are detached.
    loop {
        let detached: Vec<(Vec<u8>, DateTime<Utc>)> = sqlx::query_as(
            "DELETE FROM thread_metadata tm
             USING UNNEST($2::bytea[],$3::timestamptz[]) AS leaf(id,created_at)
             WHERE tm.community_id=$1 AND tm.event_id=leaf.id
               AND tm.event_created_at=leaf.created_at
               AND NOT EXISTS(SELECT 1 FROM thread_metadata child
                 WHERE child.community_id=$1
                   AND (child.parent_event_id=leaf.id OR child.root_event_id=leaf.id))
             RETURNING tm.event_id,tm.event_created_at",
        )
        .bind(community)
        .bind(&ids)
        .bind(&created)
        .fetch_all(tx.conn())
        .await?;
        if detached.is_empty() {
            return Ok(());
        }
        let (ids, created): (Vec<Vec<u8>>, Vec<DateTime<Utc>>) = detached.into_iter().unzip();
        sqlx::query(
            "UPDATE events e SET tags=COALESCE((SELECT jsonb_agg(tag)
                FROM jsonb_array_elements(e.tags) tag WHERE tag->>0<>'e'),'[]'::jsonb)
             FROM UNNEST($2::bytea[],$3::timestamptz[]) AS leaf(id,created_at)
             WHERE e.community_id=$1 AND e.id=leaf.id AND e.created_at=leaf.created_at",
        )
        .bind(community)
        .bind(&ids)
        .bind(&created)
        .execute(tx.conn())
        .await?;
    }
}

async fn erase_event_metadata(tx: &mut CommunityTx, number: i64) -> Result<()> {
    let community = *tx.community().as_uuid();
    sqlx::query(
        "DELETE FROM thread_metadata tm USING content_batch_work w
        WHERE w.table_name='events' AND w.batch=$2 AND w.action='would_delete'
          AND tm.community_id=$1 AND tm.event_id=decode(w.row_key->>'id','hex')
          AND tm.event_created_at=(w.row_key->>'created_at')::timestamptz",
    )
    .bind(community)
    .bind(number)
    .execute(tx.conn())
    .await?;
    sqlx::query(
        "DELETE FROM agent_grant_admissions a USING content_batch_work w
        WHERE w.table_name='events' AND w.batch=$2 AND w.action IN ('would_delete','would_scrub')
          AND a.community_id=$1 AND a.event_id=decode(w.row_key->>'id','hex')",
    )
    .bind(community)
    .bind(number)
    .execute(tx.conn())
    .await?;
    Ok(())
}

/// Clear the activity list's cached previews of the batch's erased and
/// scrubbed messages: a channel row whose head or head edit is one, and a
/// thread row whose newest reply is one. When only a row's `other` is one, the
/// row loses that and keeps its preview. Runs while the events and their
/// thread metadata still exist, and finds each row by its primary key. The
/// rows are left unverified, so the next read rebuilds them from what is
/// left.
async fn forget_activity_previews(
    conn: &mut PgConnection,
    community: Uuid,
    number: i64,
) -> Result<()> {
    sqlx::query(
        "UPDATE channel_heads h SET head_id = NULL, head_created_at = NULL,
            head_received_at = NULL, head_pubkey = NULL, head_text = NULL,
            head_edit_at = NULL, head_edit_id = NULL, other_id = NULL,
            other_created_at = NULL, other_received_at = NULL, seen_at = NULL,
            updated_at = clock_timestamp()
        FROM (SELECT DISTINCT e.channel_id, e.id FROM content_batch_work w
            JOIN events e ON e.community_id = $1 AND e.id = decode(w.row_key->>'id','hex')
                AND e.created_at = (w.row_key->>'created_at')::timestamptz
            WHERE w.table_name = 'events' AND w.batch = $2
                AND w.action IN ('would_delete','would_scrub')
                AND e.channel_id IS NOT NULL
                AND e.channel_id <> '00000000-0000-0000-0000-000000000000'::uuid) gone
        WHERE h.community_id = $1 AND h.channel_id = gone.channel_id
            AND (h.head_id = gone.id OR h.head_edit_id = gone.id)",
    )
    .bind(community)
    .bind(number)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "UPDATE channel_heads h SET other_id = NULL, other_created_at = NULL,
            other_received_at = NULL, seen_at = NULL, updated_at = clock_timestamp()
        FROM (SELECT DISTINCT e.channel_id, e.id FROM content_batch_work w
            JOIN events e ON e.community_id = $1 AND e.id = decode(w.row_key->>'id','hex')
                AND e.created_at = (w.row_key->>'created_at')::timestamptz
            WHERE w.table_name = 'events' AND w.batch = $2
                AND w.action IN ('would_delete','would_scrub')
                AND e.channel_id IS NOT NULL
                AND e.channel_id <> '00000000-0000-0000-0000-000000000000'::uuid) gone
        WHERE h.community_id = $1 AND h.channel_id = gone.channel_id
            AND h.other_id = gone.id",
    )
    .bind(community)
    .bind(number)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "UPDATE thread_heads h SET activity_at = NULL, activity_id = NULL,
            activity_created_at = NULL, activity_pubkey = NULL, activity_text = NULL,
            other_id = NULL, other_created_at = NULL, other_received_at = NULL,
            seen_at = NULL, updated_at = clock_timestamp()
        FROM (SELECT DISTINCT tm.root_event_id, tm.event_id FROM content_batch_work w
            JOIN thread_metadata tm ON tm.community_id = $1
                AND tm.event_id = decode(w.row_key->>'id','hex')
                AND tm.event_created_at = (w.row_key->>'created_at')::timestamptz
            WHERE w.table_name = 'events' AND w.batch = $2
                AND w.action IN ('would_delete','would_scrub')
                AND tm.root_event_id IS NOT NULL) gone
        WHERE h.community_id = $1 AND h.root_id = gone.root_event_id
            AND h.activity_id = gone.event_id",
    )
    .bind(community)
    .bind(number)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "UPDATE thread_heads h SET other_id = NULL, other_created_at = NULL,
            other_received_at = NULL, seen_at = NULL, updated_at = clock_timestamp()
        FROM (SELECT DISTINCT tm.root_event_id, tm.event_id FROM content_batch_work w
            JOIN thread_metadata tm ON tm.community_id = $1
                AND tm.event_id = decode(w.row_key->>'id','hex')
                AND tm.event_created_at = (w.row_key->>'created_at')::timestamptz
            WHERE w.table_name = 'events' AND w.batch = $2
                AND w.action IN ('would_delete','would_scrub')
                AND tm.root_event_id IS NOT NULL) gone
        WHERE h.community_id = $1 AND h.root_id = gone.root_event_id
            AND h.other_id = gone.event_id",
    )
    .bind(community)
    .bind(number)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// The plan's target pubkeys, decoded.
pub(super) fn targets(start: &Value) -> Result<Vec<Vec<u8>>> {
    start["target_pubkeys"]
        .as_array()
        .ok_or_else(|| invalid("missing internal targets"))?
        .iter()
        .map(|k| {
            hex::decode(k.as_str().unwrap_or_default())
                .map_err(|_| invalid("invalid internal target"))
        })
        .collect()
}

/// Most rows of each cache one run's last step clears, so its exclusive
/// section stays the size of a batch. More are left to the next run, and
/// this one's check refuses with "rerun".
const STALE_PREVIEWS: i64 = 1_000;

/// Cached rows whose preview still names a target, by primary key.
pub(super) struct StalePreviews {
    channels: Vec<Uuid>,
    roots: Vec<Vec<u8>>,
}

impl StalePreviews {
    pub(super) fn is_empty(&self) -> bool {
        self.channels.is_empty() && self.roots.is_empty()
    }
}

/// The cached rows whose preview still names a target, after every batch:
/// a row a writer upserted from a snapshot taken before a batch committed,
/// or one naming a message an earlier run erased. A rerun plans only what is
/// left, so [`forget_activity_previews`] never sees these. The same scan
/// [`verify_remaining`] does, run without the community write lock.
pub(super) async fn stale_previews(
    conn: &mut PgConnection,
    community: Uuid,
    targets: &[Vec<u8>],
) -> Result<StalePreviews> {
    let channels = sqlx::query_scalar(
        "SELECT channel_id FROM channel_heads
        WHERE community_id = $1 AND head_pubkey = ANY($2) LIMIT $3",
    )
    .bind(community)
    .bind(targets)
    .bind(STALE_PREVIEWS)
    .fetch_all(&mut *conn)
    .await?;
    let roots = sqlx::query_scalar(
        "SELECT root_id FROM thread_heads
        WHERE community_id = $1 AND activity_pubkey = ANY($2) LIMIT $3",
    )
    .bind(community)
    .bind(targets)
    .bind(STALE_PREVIEWS)
    .fetch_all(&mut *conn)
    .await?;
    Ok(StalePreviews { channels, roots })
}

/// Clear the previews [`stale_previews`] found, each row by its primary key
/// and only while it still names a target, the way
/// [`forget_activity_previews`] clears a batch's. The rows are left
/// unverified, so the next read rebuilds them.
pub(super) async fn forget_stale_previews(
    conn: &mut PgConnection,
    community: Uuid,
    targets: &[Vec<u8>],
    stale: &StalePreviews,
) -> Result<()> {
    sqlx::query(
        "UPDATE channel_heads SET head_id = NULL, head_created_at = NULL,
            head_received_at = NULL, head_pubkey = NULL, head_text = NULL,
            head_edit_at = NULL, head_edit_id = NULL, other_id = NULL,
            other_created_at = NULL, other_received_at = NULL, seen_at = NULL,
            updated_at = clock_timestamp()
        WHERE community_id = $1 AND channel_id = ANY($2) AND head_pubkey = ANY($3)",
    )
    .bind(community)
    .bind(&stale.channels)
    .bind(targets)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "UPDATE thread_heads SET activity_at = NULL, activity_id = NULL,
            activity_created_at = NULL, activity_pubkey = NULL, activity_text = NULL,
            other_id = NULL, other_created_at = NULL, other_received_at = NULL,
            seen_at = NULL, updated_at = clock_timestamp()
        WHERE community_id = $1 AND root_id = ANY($2) AND activity_pubkey = ANY($3)",
    )
    .bind(community)
    .bind(&stale.roots)
    .bind(targets)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub(super) async fn verify_remaining(
    conn: &mut PgConnection,
    options: &ContentBatchOptions,
    start: &Value,
) -> Result<()> {
    let targets = targets(start)?;
    let relay = start["trusted_relay_pubkey"].as_str();
    if remains(conn, options.community, &targets, relay).await? {
        return Err(invalid(
            "supported rows remain after execution; deletion incomplete; rerun",
        ));
    }
    Ok(())
}

/// Whether any row content cleanup deletes for `targets` remains. Content runs
/// this after execution, and profile cleanup runs it before removing a user.
pub(in crate::store::user_deletion) async fn remains(
    conn: &mut PgConnection,
    community: Uuid,
    targets: &[Vec<u8>],
    relay: Option<&str>,
) -> Result<bool> {
    // scope-lint: manual: authored.sql has e.community_id=$1; every EXISTS has community_id=$1
    let query = format!("WITH authored AS ({}) SELECT EXISTS(SELECT 1 FROM authored WHERE kind=ANY($4))
        OR EXISTS(SELECT 1 FROM reactions WHERE community_id=$1 AND pubkey=ANY($2))
        OR EXISTS(SELECT 1 FROM push_leases WHERE community_id=$1 AND author=ANY($2))
        OR EXISTS(SELECT 1 FROM push_wake_outbox WHERE community_id=$1 AND author=ANY($2))
        OR EXISTS(SELECT 1 FROM scheduled_sends WHERE community_id=$1 AND author=ANY($2))
        OR EXISTS(SELECT 1 FROM operator_listener_outbox WHERE community_id=$1 AND (target_pubkey=ANY($2) OR listener_pubkey=ANY($2)))
        OR EXISTS(SELECT 1 FROM channel_heads WHERE community_id=$1 AND head_pubkey=ANY($2))
        OR EXISTS(SELECT 1 FROM thread_heads WHERE community_id=$1 AND activity_pubkey=ANY($2))",include_str!("authored.sql"));
    let remains: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(query))
        .bind(community)
        .bind(targets)
        .bind(relay)
        .bind(KINDS)
        .fetch_one(&mut *conn)
        .await?;
    Ok(remains || workflows::remaining(conn, community, targets).await?)
}
