use super::*;
use chrono::{DateTime, Utc};
use nostr::{Event, EventBuilder, Kind, Tag, Timestamp};
use sqlx::Row;
use std::collections::HashMap;
use std::sync::Arc;

pub(super) struct Snapshot {
    signer: String,
    time: u64,
    /// Each surviving archived pubkey and its replacement, if any.
    survivors: Arc<Vec<(String, Option<String>)>>,
}
pub(super) struct Selected {
    pub id: Vec<u8>,
    pub key: Value,
    pub fingerprint: String,
    pub snapshot: Option<Snapshot>,
    /// Selected only because its agent has no user row here.
    pub conditional: bool,
}

fn subject(tags: &Value, name: &str) -> Result<String> {
    let all = tags
        .as_array()
        .ok_or_else(|| invalid("profile tags are not an array"))?;
    let tagged: Vec<_> = all
        .iter()
        .filter(|t| t.get(0).and_then(Value::as_str) == Some(name))
        .collect();
    if tagged.len() != 1 {
        return Err(invalid(format!(
            "profile requires exactly one {name} subject"
        )));
    }
    let value = tagged[0]
        .get(1)
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("missing profile subject"))?;
    if value.len() != 64 || !value.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(invalid("malformed profile subject"));
    }
    normalize_user_deletion_pubkey(value)
}

/// Agent definitions reported in detail; any beyond this set `truncated`.
pub(super) const SKIPPED_DETAILS: usize = 100;

/// An agent definition left in place because this community cannot confirm it
/// is the target's to delete.
#[derive(Clone, Debug, PartialEq, Serialize, serde::Deserialize)]
pub struct SkippedDefinition {
    /// Event id, hex.
    pub event: String,
    /// Event kind, 30177 or 30179.
    pub kind: i32,
    /// Signer, hex.
    pub signer: String,
    /// Agent named in the `d` tag, hex.
    pub agent: String,
    /// Why it was left in place.
    pub reason: String,
}

/// Skipped definitions, deduplicated by event id across plans and retries.
#[derive(Clone, Debug, Default, PartialEq, Serialize, serde::Deserialize)]
pub struct Skipped {
    /// Up to [`SKIPPED_DETAILS`] skipped definitions.
    pub definitions: Vec<SkippedDefinition>,
    /// More definitions were skipped than are listed.
    pub truncated: bool,
}

impl Skipped {
    pub(super) fn is_empty(&self) -> bool {
        self.definitions.is_empty() && !self.truncated
    }
    /// Adds one definition, keeping the first report of each event.
    pub(super) fn add(&mut self, definition: SkippedDefinition) {
        if self.definitions.iter().any(|d| d.event == definition.event) {
            return;
        }
        if self.definitions.len() < SKIPPED_DETAILS {
            self.definitions.push(definition);
        } else {
            self.truncated = true;
        }
    }
    pub(super) fn merge(&mut self, other: Skipped) {
        self.truncated |= other.truncated;
        for definition in other.definitions {
            self.add(definition);
        }
    }
}

/// Selects the target's profile events. Agent definitions whose ownership this
/// community cannot confirm are left in place and added to `skipped` instead
/// of stopping the cleanup. The account's own definitions selected only
/// because their agent has no user row here add that agent to `absent`.
pub(super) async fn select(
    conn: &mut PgConnection,
    scope: &Scope,
    max: u32,
    skipped: &mut Skipped,
    absent: &mut Vec<String>,
) -> Result<Vec<Selected>> {
    // Scope before payload inspection. Case-insensitive subject comparison covers historical hex.
    // Historical replacement references survive unarchive removing the canonical row.
    // A snapshot can name a target only as a survivor's replacement (`p[2]`); it
    // still needs a rebuild once the account phase clears that replacement.
    // The statement budget bounds the fallback tag scan; no new schema is required.
    // scope-lint: manual: filters events by community_id = $1; profile_kinds! is a literal list
    let candidate_sql=concat!("SELECT id,created_at,kind,encode(pubkey,'hex') AS author,channel_id,
        CASE WHEN pg_column_size(tags)<=65536 THEN tags END AS tags,
        jsonb_build_object('id',id,'created_at',created_at) AS key,encode(sha256(convert_to(to_jsonb(e)::text,'UTF8')),'hex') AS fingerprint
        FROM events e WHERE community_id=$1 AND kind IN (", profile_kinds!(), ")
        AND (pubkey=ANY($2::bytea[]) OR EXISTS(SELECT 1 FROM jsonb_array_elements(CASE WHEN jsonb_typeof(tags)='array' THEN tags ELSE '[]'::jsonb END) tag
          WHERE (tag->>0 IN ('p','d') AND lower(tag->>1)=ANY($3::text[])) OR (tag->>0='consent' AND lower(tag->>2)=ANY($3::text[]))
          OR (kind IN (9035,9036,8002,8003) AND tag->>0='replaced-by' AND lower(tag->>1)=ANY($3::text[]))
          OR (kind=13535 AND tag->>0='p' AND lower(tag->>2)=ANY($3::text[]))))
        ORDER BY created_at,id LIMIT $4");
    // Bound payload memory before materializing candidate tags. The query remains read-only.
    // scope-lint: manual: budget wraps candidate_sql, which filters events by community_id = $1
    let budget_sql = format!("SELECT count(*) AS count, COALESCE(sum(pg_column_size(tags)),0)::bigint AS bytes FROM ({candidate_sql}) candidates");
    let budget = sqlx::query(sqlx::AssertSqlSafe(budget_sql))
        .bind(scope.community)
        .bind(&scope.bytes)
        .bind(&scope.targets)
        .bind((i64::from(max) + 1).min(65_537))
        .fetch_one(&mut *conn)
        .await?;
    if budget.try_get::<i64, _>("count")? > i64::from(max).min(65_536)
        || budget.try_get::<i64, _>("bytes")? > 32 * 1024 * 1024
    {
        return Err(invalid(
            "profile candidates exceed item or 32 MiB payload budget",
        ));
    }
    // scope-lint: manual: candidate_sql filters events by community_id = $1
    let candidates = sqlx::query(candidate_sql)
        .bind(scope.community)
        .bind(&scope.bytes)
        .bind(&scope.targets)
        .bind((i64::from(max) + 1).min(65_537))
        .fetch_all(&mut *conn)
        .await?;
    if candidates.len() > max as usize {
        return Err(invalid(
            "profile candidates exceed max-items; no deletion performed",
        ));
    }
    let survivors:Vec<(String,Option<String>)>=sqlx::query_as("SELECT pubkey,replaced_by FROM archived_identities WHERE community_id=$1 AND NOT(pubkey=ANY($2::text[])) ORDER BY pubkey LIMIT 10001")
        .bind(scope.community).bind(&scope.targets).fetch_all(&mut *conn).await?;
    // The rebuilt snapshot lists each survivor's replacement, so it must not
    // name a deleted identity.
    if survivors.iter().any(|(_, replacement)| {
        replacement.as_deref().is_some_and(|replacement| {
            scope
                .targets
                .iter()
                .any(|t| t.eq_ignore_ascii_case(replacement))
        })
    }) {
        return Err(invalid("archive replacement on a surviving identity names a target; shared-history disposition required"));
    }
    let survivors = Arc::new(survivors);
    let mut out: Vec<Selected> = Vec::new();
    // Every replacement is strictly newer than every current snapshot from that signer.
    let mut next_time: HashMap<String, u64> = HashMap::new();
    let mut snapshot_index: HashMap<String, usize> = HashMap::new();
    let mut has_local_row: HashMap<String, bool> = HashMap::new();
    for row in candidates {
        let kind: i32 = row.try_get("kind")?;
        let author: String = row.try_get("author")?;
        let tags: Value = row
            .try_get::<Option<Value>, _>("tags")?
            .ok_or_else(|| invalid("profile tags exceed 64 KiB"))?;
        let authored = scope.targets.contains(&author);
        let mut snapshot = None;
        let mut conditional = false;
        let selected = match kind {
            0 | 10100 => authored,
            30177 | 30179 => {
                let agent = subject(&tags, "d")?;
                // The d tag is only the signer's claim: it removes the
                // signer's own definition, never adds the agent to the targets.
                let reason = if scope.targets.contains(&agent) {
                    (author != scope.human).then_some("is signed by another key")
                } else if !authored {
                    None
                } else if author != scope.human {
                    Some("is signed by a target agent and names an agent this account does not own here")
                } else {
                    let exists = match has_local_row.get(&agent) {
                        Some(exists) => *exists,
                        None => {
                            let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users WHERE community_id=$1 AND pubkey=decode($2,'hex'))")
                                .bind(scope.community).bind(&agent).fetch_one(&mut *conn).await?;
                            has_local_row.insert(agent.clone(), exists);
                            exists
                        }
                    };
                    // With no local row the agent has nothing here to protect;
                    // each write rechecks that no row has appeared since.
                    if !exists {
                        conditional = true;
                        if !absent.contains(&agent) {
                            absent.push(agent.clone());
                        }
                    }
                    exists.then_some(
                        "names an agent whose user row here is not owned by this account",
                    )
                };
                if let Some(reason) = reason {
                    let id: Vec<u8> = row.try_get("id")?;
                    skipped.add(SkippedDefinition {
                        event: hex::encode(id),
                        kind,
                        signer: author.clone(),
                        agent,
                        reason: reason.into(),
                    });
                }
                reason.is_none() && authored
            }
            30382 => {
                let target = subject(&tags, "p")?;
                if target != subject(&tags, "d")? {
                    return Err(invalid("verified profile d/p subjects disagree"));
                }
                if scope.targets.contains(&target) {
                    trusted(scope, &author)?;
                    true
                } else {
                    false
                }
            }
            9035 | 9036 => {
                let target = subject(&tags, "p")?;
                if !scope.targets.contains(&target) {
                    return Err(invalid("archive request concerns a surviving identity; shared-history disposition required"));
                }
                scope.targets.contains(&target)
            }
            8002 | 8003 => {
                let target = subject(&tags, "p")?;
                if scope.targets.contains(&target) {
                    trusted(scope, &author)?;
                    true
                } else {
                    return Err(invalid("archive delta references a target actor or replacement on a surviving identity; shared-history disposition required"));
                }
            }
            13535 => {
                trusted(scope, &author)?;
                if survivors.len() > 10_000 {
                    return Err(invalid(
                        "archive snapshot exceeds 10000 retained identities",
                    ));
                }
                let previous = if let Some(previous) = next_time.get(&author) {
                    *previous
                } else {
                    let max_time:Option<DateTime<Utc>>=sqlx::query_scalar("SELECT max(created_at) FROM events WHERE community_id=$1 AND kind=13535 AND pubkey=decode($2,'hex')")
                        .bind(scope.community).bind(&author).fetch_one(&mut *conn).await?;
                    max_time
                        .map_or(0, |t| t.timestamp().max(0) as u64)
                        .max(Timestamp::now().as_secs())
                };
                let time = previous
                    .checked_add(1)
                    .ok_or_else(|| invalid("archive snapshot timestamp overflow"))?;
                next_time.insert(author.clone(), time);
                snapshot = Some(Snapshot {
                    signer: author.clone(),
                    time,
                    survivors: survivors.clone(),
                });
                true
            }
            _ => false,
        };
        if selected {
            if crate::channel_from_db(row.try_get("channel_id")?).is_some() {
                return Err(invalid("channel-bearing profile requires content cleanup"));
            }
            if let Some(new_snapshot) = &snapshot {
                if let Some(previous) =
                    snapshot_index.insert(new_snapshot.signer.clone(), out.len())
                {
                    out[previous].snapshot = None;
                }
            }
            out.push(Selected {
                id: row.try_get("id")?,
                key: row.try_get("key")?,
                fingerprint: row.try_get("fingerprint")?,
                snapshot,
                conditional,
            });
        }
    }
    Ok(out)
}
/// Definitions signed by anyone but the account that name `agent` or are
/// signed by it. Selection always leaves these in place; this finds them
/// before the agent's row goes and later plans can no longer see them.
pub(super) async fn definitions_of(
    conn: &mut PgConnection,
    scope: &Scope,
    agent: &str,
) -> Result<Skipped> {
    let rows = sqlx::query("SELECT encode(id,'hex') AS id, kind, encode(pubkey,'hex') AS author,
          CASE WHEN pg_column_size(tags)<=65536 THEN tags END AS tags
        FROM events e
        WHERE community_id=$1 AND kind IN (30177,30179) AND pubkey<>decode($2,'hex')
        AND (pubkey=decode($3,'hex') OR EXISTS(SELECT 1 FROM jsonb_array_elements(CASE WHEN jsonb_typeof(tags)='array' THEN tags ELSE '[]'::jsonb END) tag
          WHERE tag->>0='d' AND lower(tag->>1)=$3))
        ORDER BY created_at,id LIMIT $4")
        .bind(scope.community)
        .bind(&scope.human)
        .bind(agent)
        .bind(SKIPPED_DETAILS as i64 + 1)
        .fetch_all(&mut *conn)
        .await?;
    let mut skipped = Skipped::default();
    for row in rows {
        let signer: String = row.try_get("author")?;
        let tags: Value = row
            .try_get::<Option<Value>, _>("tags")?
            .ok_or_else(|| invalid("profile tags exceed 64 KiB"))?;
        // The same rule as planning: a definition must name exactly one
        // well-formed agent. Failing rolls back the agent's removal, and the
        // retry's plan reports the same malformed definition.
        let named = subject(&tags, "d")?;
        let reason = if signer == agent {
            "is signed by a target agent"
        } else {
            "is signed by another key"
        };
        skipped.add(SkippedDefinition {
            event: row.try_get("id")?,
            kind: row.try_get("kind")?,
            signer,
            agent: named,
            reason: reason.into(),
        });
    }
    Ok(skipped)
}

fn trusted(scope: &Scope, author: &str) -> Result<()> {
    if !scope.relays.iter().any(|r| r == author) {
        return Err(invalid("subject profile/archive event has an untrusted relay signer; supply verified --relay-pubkey"));
    }
    Ok(())
}

pub(super) fn sign_snapshots(
    plan: &Plan,
    signer: Option<&nostr::Keys>,
) -> Result<HashMap<String, Event>> {
    let mut out = HashMap::new();
    let Some(signer) = signer else {
        return Ok(out);
    };
    for op in &plan.ops {
        let Some(snapshot) = &op.snapshot else {
            continue;
        };
        if signer.public_key().to_hex() != snapshot.signer {
            return Err(invalid(
                "relay signing key does not match archive snapshot signer",
            ));
        }
        let mut tags = vec![Tag::parse(["-"]).map_err(|_| invalid("invalid archive marker"))?];
        for (p, replacement) in snapshot.survivors.iter() {
            let tag = match replacement {
                Some(replacement) => Tag::parse(["p", p.as_str(), replacement.as_str()]),
                None => Tag::parse(["p", p.as_str()]),
            };
            tags.push(tag.map_err(|_| invalid("invalid archive subject"))?);
        }
        let event = EventBuilder::new(Kind::Custom(13535), "")
            .tags(tags)
            .custom_created_at(Timestamp::from(snapshot.time))
            .sign_with_keys(signer)
            .map_err(|_| invalid("could not sign archive snapshot"))?;
        out.insert(op.key.to_string(), event);
        if out.len() > 64 {
            return Err(invalid("too many archive signers"));
        }
    }
    Ok(out)
}

pub(super) async fn replace_snapshot(
    tx: &mut crate::CommunityTx,
    scope: &Scope,
    op: &rows::Operation,
    replacements: &HashMap<String, Event>,
) -> Result<u64> {
    let event = replacements
        .get(&op.key.to_string())
        .ok_or_else(|| invalid("missing signed archive replacement"))?;
    let current: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT pubkey,replaced_by FROM archived_identities WHERE community_id=$1 ORDER BY pubkey LIMIT 10001",
    )
    .bind(scope.community)
    .fetch_all(tx.conn())
    .await?;
    // A replacement added since the preview changes the snapshot too.
    let expected: Vec<(String, Option<String>)> = event
        .tags
        .iter()
        .filter_map(|t| {
            let t = t.as_slice();
            (t.first().map(String::as_str) == Some("p"))
                .then(|| t.get(1).map(|p| (p.clone(), t.get(2).cloned())))
                .flatten()
        })
        .collect();
    if current != expected {
        return Err(invalid(
            "archive membership changed; re-preview before snapshot replacement",
        ));
    }
    // A shared event writer preserves the normal insert hooks and replica rules.
    let removed = delete_profile_event(tx, scope, op).await?;
    if removed != 1 {
        return Ok(removed);
    }
    let (_, inserted) = crate::event::insert_event_in_transaction(tx, event, None).await?;
    if !inserted {
        return Err(invalid("archive replacement already exists; re-preview"));
    }
    Ok(removed)
}

pub(super) async fn delete_profile_event(
    tx: &mut crate::CommunityTx,
    scope: &Scope,
    op: &rows::Operation,
) -> Result<u64> {
    let removed = sqlx::query_as(
        "DELETE FROM events e WHERE e.community_id=$1 AND e.id=($2->>'id')::bytea
         AND e.created_at=($2->>'created_at')::timestamptz
         AND encode(sha256(convert_to(to_jsonb(e)::text,'UTF8')),'hex')=$3
         AND e.kind=ANY($4) RETURNING e.created_at, e.id",
    )
    .bind(scope.community)
    .bind(&op.key)
    .bind(&op.fingerprint)
    .bind(super::super::event_kinds::PROFILE)
    .fetch_all(tx.conn())
    .await?;
    let count = removed.len() as u64;
    crate::store::event_follow_up::delete_media_references(tx, removed).await?;
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn definition(n: usize) -> SkippedDefinition {
        SkippedDefinition {
            event: format!("{n:064x}"),
            kind: 30177,
            signer: "a".repeat(64),
            agent: "b".repeat(64),
            reason: "test".into(),
        }
    }

    #[test]
    fn skipped_dedupes_before_capping_and_merge_keeps_truncation() {
        let mut skipped = Skipped::default();
        for n in 0..SKIPPED_DETAILS {
            skipped.add(definition(n));
        }
        skipped.add(definition(0));
        assert_eq!(skipped.definitions.len(), SKIPPED_DETAILS);
        assert!(
            !skipped.truncated,
            "a duplicate at the cap is not an overflow"
        );
        skipped.add(definition(SKIPPED_DETAILS));
        assert!(skipped.truncated);
        let mut fresh = Skipped::default();
        fresh.merge(skipped);
        assert!(fresh.truncated);
        assert_eq!(fresh.definitions.len(), SKIPPED_DETAILS);
    }
}
