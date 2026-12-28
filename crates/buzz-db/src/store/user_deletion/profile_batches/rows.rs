use super::*;
use sqlx::Row;
use std::collections::HashMap;

pub(super) struct Table {
    pub name: &'static str,
    key: &'static str,
    identity: &'static str,
    pub selector: &'static str,
}

pub(super) struct Operation {
    pub table: &'static Table,
    pub key: Value,
    pub fingerprint: String,
    pub snapshot: Option<events::Snapshot>,
}
impl Operation {
    pub fn cost(&self) -> usize {
        if self.snapshot.is_some() {
            2
        } else {
            1
        }
    }
    pub fn description(&self) -> Value {
        json!({"table":self.table.name,"key":self.key,
            "action":if self.snapshot.is_some() {"replace_archive_snapshot"} else {"delete"}})
    }
}

pub(super) const EVENTS: Table = Table {
    name: "events",
    key: "jsonb_build_object('id',t.id,'created_at',t.created_at)",
    identity: "id=($2->>'id')::bytea AND created_at=($2->>'created_at')::timestamptz",
    selector: "t.id=ANY($3::bytea[])",
};
pub(super) const HEADS: Table = Table {
    name: "nip_fi_profile_heads",
    key: "jsonb_build_object('pubkey',t.pubkey)",
    identity: "pubkey=$2->>'pubkey'",
    selector: "t.pubkey=ANY(SELECT encode(k,'hex') FROM unnest($2::bytea[]) k)",
};
pub(super) const ARCHIVES: Table = Table {
    name: "archived_identities",
    key: "jsonb_build_object('pubkey',t.pubkey)",
    identity: "pubkey=$2->>'pubkey'",
    selector: HEADS.selector,
};
pub(super) const USERS: Table = Table {
    name: "users",
    key: "jsonb_build_object('pubkey',t.pubkey)",
    identity: "pubkey=($2->>'pubkey')::bytea",
    selector: "t.pubkey=ANY($2::bytea[])",
};

pub(super) const CHILDREN: &[Table] = &[
    Table { name:"event_mentions", key:"jsonb_build_object('pubkey_hex',t.pubkey_hex,'event_id',t.event_id)",
        identity:"pubkey_hex=$2->>'pubkey_hex' AND event_id=($2->>'event_id')::bytea", selector:"t.event_id=ANY($3::bytea[])" },
    Table { name:"reactions", key:"jsonb_build_object('event_created_at',t.event_created_at,'event_id',t.event_id,'pubkey',t.pubkey,'emoji',t.emoji)",
        identity:"event_created_at=($2->>'event_created_at')::timestamptz AND event_id=($2->>'event_id')::bytea AND pubkey=($2->>'pubkey')::bytea AND emoji=$2->>'emoji'",
        selector:"t.event_id=ANY($3::bytea[]) OR t.reaction_event_id=ANY($3::bytea[])" },
    Table { name:"push_match_queue", key:"jsonb_build_object('event_id',t.event_id)", identity:"event_id=($2->>'event_id')::bytea", selector:"t.event_id=ANY($3::bytea[])" },
    Table { name:"push_wake_outbox", key:"jsonb_build_object('id',t.id)", identity:"id=($2->>'id')::uuid", selector:"t.event_id=ANY($3::bytea[])" },
    Table { name:"outbox", key:"jsonb_build_object('channel_id',t.channel_id,'id',t.id)",
        identity:"channel_id=($2->>'channel_id')::uuid AND id=($2->>'id')::uuid",
        selector:"t.kind='push.wake' AND t.payload->>'event_id'=ANY(SELECT encode(k,'hex') FROM unnest($3::bytea[]) k)" },
    Table { name:"operator_listener_outbox", key:"jsonb_build_object('id',t.id)", identity:"id=($2->>'id')::uuid", selector:"t.event_id=ANY($3::bytea[])" },
];

/// For each `CHILDREN` table, the event ids a row depends on.
pub(super) const CHILD_SOURCES: &[&str] = &[
    "ARRAY[t.event_id]",
    "array_remove(ARRAY[t.event_id, t.reaction_event_id], NULL)",
    "ARRAY[t.event_id]",
    "ARRAY[t.event_id]",
    "ARRAY[decode(t.payload->>'event_id','hex')]",
    "ARRAY[t.event_id]",
];

// `inspect` zips `CHILDREN` with `CHILD_SOURCES`, so a missing entry would
// silently pair a table with the wrong source expression.
const _: () = assert!(CHILDREN.len() == CHILD_SOURCES.len());

/// Like [`collect`], but returns each row with the event ids it depends on
/// instead of adding it to the plan.
pub(super) async fn collect_sourced(
    conn: &mut PgConnection,
    plan: &Plan,
    table: &'static Table,
    sources: &'static str,
    ids: &[Vec<u8>],
    max: u32,
) -> Result<Vec<(Operation, Vec<Vec<u8>>)>> {
    // scope-lint: manual: table names and sources are fixed consts; template has WHERE community_id = $1
    let sql = format!("SELECT {} AS key, encode(sha256(convert_to(to_jsonb(t)::text,'UTF8')),'hex') AS fingerprint, {} AS sources FROM {} t \
        WHERE community_id=$1 AND ({}) AND cardinality($2::bytea[])>=0 AND cardinality($3::bytea[])>=0 \
        ORDER BY {} LIMIT $4", table.key, sources, table.name, table.selector, table.key);
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(plan.scope.community)
        .bind(&plan.scope.bytes)
        .bind(ids)
        .bind((i64::from(max).saturating_sub(plan.ops.len() as i64) + 1).min(65_537))
        .fetch_all(conn)
        .await?;
    rows.into_iter()
        .map(|row| {
            Ok((
                Operation {
                    table,
                    key: row.try_get("key")?,
                    fingerprint: row.try_get("fingerprint")?,
                    snapshot: None,
                },
                row.try_get("sources")?,
            ))
        })
        .collect()
}

pub(super) async fn collect(
    conn: &mut PgConnection,
    plan: &mut Plan,
    table: &'static Table,
    ids: &[Vec<u8>],
    max: u32,
) -> Result<()> {
    // scope-lint: manual: table names are fixed consts; template has WHERE community_id = $1
    let sql = format!("SELECT {} AS key, encode(sha256(convert_to(to_jsonb(t)::text,'UTF8')),'hex') AS fingerprint FROM {} t \
        WHERE community_id=$1 AND ({}) AND cardinality($2::bytea[])>=0 AND cardinality($3::bytea[])>=0 \
        ORDER BY {} LIMIT $4", table.key, table.name, table.selector, table.key);
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(plan.scope.community)
        .bind(&plan.scope.bytes)
        .bind(ids)
        .bind((i64::from(max).saturating_sub(plan.ops.len() as i64) + 1).min(65_537))
        .fetch_all(conn)
        .await?;
    for row in rows {
        push(
            plan,
            Operation {
                table,
                key: row.try_get("key")?,
                fingerprint: row.try_get("fingerprint")?,
                snapshot: None,
            },
            max,
        )?;
    }
    Ok(())
}

pub(super) fn push(plan: &mut Plan, op: Operation, max: u32) -> Result<()> {
    if plan.ops.len() >= 65_536 {
        return Err(invalid(
            "profile plan exceeds 65536-operation memory budget; no deletion performed",
        ));
    }
    if plan.ops.len() >= max as usize {
        return Err(invalid(
            "profile plan exceeds max-items; no deletion performed",
        ));
    }
    // Keys are bounded; the full source payload never enters the plan or output.
    if serde_json::to_vec(&op.key)?.len() > 1024 {
        return Err(invalid("oversized profile row key"));
    }
    plan.ops.push(op);
    Ok(())
}

pub(super) async fn apply(
    tx: &mut crate::CommunityTx,
    scope: &Scope,
    op: &Operation,
    replacements: &HashMap<String, nostr::Event>,
) -> Result<()> {
    if op.table.name == "users" {
        // A writer locks a user row FOR KEY SHARE before adding a row that
        // refers to it. Lock the targets FOR UPDATE first, so such a writer
        // commits before the check below and a later one waits for this batch.
        sqlx::query(
            "SELECT 1 FROM users WHERE community_id=$1 AND pubkey=ANY($2::bytea[]) FOR UPDATE",
        )
        .bind(scope.community)
        .bind(&scope.bytes)
        .execute(tx.conn())
        .await?;
        let blockers = plan::dependencies(tx.conn(), scope).await?;
        if !blockers.is_empty() {
            return Err(invalid(format!(
                "identity removal blocked: {}",
                blockers.join(", ")
            )));
        }
    }
    let changed = if op.snapshot.is_some() {
        events::replace_snapshot(tx, scope, op, replacements).await?
    } else if op.table.name == "event_mentions" {
        // The mentioned user's index row is another key: queue its cleanup
        // in this transaction instead of deleting it.
        // scope-lint: manual: the fixed event_mentions identity; WHERE community_id=$1
        let sql = format!(
            "DELETE FROM {} t WHERE community_id=$1 AND ({}) AND encode(sha256(convert_to(to_jsonb(t)::text,'UTF8')),'hex')=$3 \
             RETURNING t.event_id, t.event_created_at, t.channel_id, t.pubkey_hex",
            op.table.name, op.table.identity
        );
        let rows: Vec<crate::user_mentions::MentionRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(scope.community)
            .bind(&op.key)
            .bind(&op.fingerprint)
            .fetch_all(tx.conn())
            .await?;
        let changed = rows.len() as u64;
        crate::user_mentions::stage_removed(tx, &crate::user_mentions::removed_from_rows(rows))
            .await?;
        changed
    } else {
        if op.table.name == EVENTS.name {
            new_children(tx.conn(), scope, op).await?;
        }
        // A claimed outbox item stays in the plan (its fingerprint includes the
        // claim) but is never deleted: the worker still holds its payload.
        let live = if op.table.name == "outbox" {
            concat!(" AND NOT(", live_outbox_claim!("t."), ")")
        } else {
            ""
        };
        // scope-lint: manual: table names are fixed consts; template has WHERE community_id = $1
        let sql = format!(
            "DELETE FROM {} t WHERE community_id=$1 AND ({}) AND encode(sha256(convert_to(to_jsonb(t)::text,'UTF8')),'hex')=$3{live}",
            op.table.name, op.table.identity
        );
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(scope.community)
            .bind(&op.key)
            .bind(&op.fingerprint)
            .execute(tx.conn())
            .await?
            .rows_affected()
    };
    if changed != 1 {
        return Err(invalid(if op.table.name == "outbox" {
            "selected profile row changed or is claimed by a worker; current batch rolled back; re-preview after its lease ends"
        } else {
            "selected profile row changed; current batch rolled back; re-preview"
        }));
    }
    Ok(())
}

/// Lock an event `FOR UPDATE` before deleting it, and fail if a row naming it
/// appeared after the plan. A writer adding such a row (a reaction, for
/// example) locks the event `FOR KEY SHARE`, so it commits before this check
/// sees its row, or waits and then finds the event gone. The planned children
/// are already deleted earlier in this batch.
async fn new_children(conn: &mut PgConnection, scope: &Scope, op: &Operation) -> Result<()> {
    // scope-lint: manual: the fixed events identity; WHERE community_id=$1
    let sql = format!(
        "SELECT t.id FROM events t WHERE community_id=$1 AND ({}) FOR UPDATE",
        EVENTS.identity
    );
    let ids: Vec<Vec<u8>> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(scope.community)
        .bind(&op.key)
        .fetch_all(&mut *conn)
        .await?;
    for table in CHILDREN {
        // scope-lint: manual: table names are fixed consts; template has WHERE community_id = $1
        let sql = format!(
            "SELECT EXISTS(SELECT 1 FROM {} t WHERE community_id=$1 AND ({}) \
             AND cardinality($2::bytea[])>=0 AND cardinality($3::bytea[])>=0)",
            table.name, table.selector
        );
        let exists: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(scope.community)
            .bind(&scope.bytes)
            .bind(&ids)
            .fetch_one(&mut *conn)
            .await?;
        if exists {
            return Err(invalid(format!(
                "new {} rows name a selected profile event; current batch rolled back; re-preview",
                table.name
            )));
        }
    }
    Ok(())
}
