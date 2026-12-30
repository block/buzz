//! Fresh media reads use primary-database event and channel state.
use crate::Scope;
use crate::{Db, DbError, Result};
use buzz_core::{
    kind,
    media::{reference_hashes, tenant_url_base},
    CommunityId,
};
use buzz_datastore_tracing::datastore_span;
use futures_util::TryStreamExt;
use sqlx::{PgConnection, Postgres, QueryBuilder, Row};

mod reference_index;

// Unqualified tags lets this exact expression serve indexes and aliased probes.
// Keep DDL/catalog and Rust target parity covered by the PostgreSQL tests.
pub(crate) const MEDIA_EDIT_TARGET_SQL: &str = r#"decode(lower(jsonb_path_query_first(tags, 'strict $[*] ? (@[0] == "e" && @[1] like_regex "^[0-9A-Fa-f]{64}$")[1]', '{}'::jsonb, true) #>> '{}'), 'hex')"#;

// Short indexed authorization probes cannot amortize LLVM compilation.
// Partitioned permission plans can compile for seconds before reading any row.
// Ordinary database work retains its configured JIT policy.
pub(super) const MEDIA_LOOKUP_SETTINGS_SQL: &str =
    "SET LOCAL statement_timeout = '2s'; SET LOCAL jit = off";

fn edit_governed_kinds_sql() -> String {
    buzz_core::media::EDIT_GOVERNED_KINDS
        .iter()
        .map(u16::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

/// The id the message edit aliased `alias` targets, in the exact spelling
/// `idx_events_media_edit_target` indexes.
pub(crate) fn edit_target(alias: &str) -> String {
    MEDIA_EDIT_TARGET_SQL.replacen("(tags,", &format!("({alias}.tags,"), 1)
}

pub(super) fn latest_message_edit_sql() -> String {
    // scope-lint: manual: events WHERE e.community_id=$1; only edit_target() is formatted
    format!("SELECT e.* FROM events e WHERE e.community_id=$1 AND e.channel_id=$2 AND e.kind=40003 AND e.deleted_at IS NULL AND {}=$3 ORDER BY e.created_at DESC,e.id DESC LIMIT 1", edit_target("e"))
}

/// Result of a complete live-reference lookup, for bounded denial metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaAccess {
    /// A current readable reference.
    Allowed,
    /// Uploaded bytes with no past publication boundary or current reference.
    UploaderPreview,
    /// No published reference or upload proof exists.
    NoReference,
    /// References exist but none is currently readable.
    Restricted,
}

/// Candidate source for private-media authorization. Visibility is unchanged.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum MediaReferenceSource {
    /// Existing event probes (default and instant rollback).
    #[default]
    Legacy,
    /// Legacy authority plus a best-effort, bounded comparison.
    ShadowCompare,
    /// Use the reference projection only after durable validation.
    Index,
}

impl std::str::FromStr for MediaReferenceSource {
    type Err = &'static str;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        match value {
            "legacy" => Ok(Self::Legacy),
            "shadow_compare" => Ok(Self::ShadowCompare),
            "index" => Ok(Self::Index),
            _ => Err("BUZZ_MEDIA_REFERENCE_SOURCE must be legacy, shadow_compare, or index"),
        }
    }
}

impl MediaAccess {
    fn comparison_label(self) -> &'static str {
        match self {
            Self::Allowed => "allowed",
            Self::UploaderPreview => "uploader_preview",
            Self::NoReference => "no_reference",
            Self::Restricted => "restricted",
        }
    }
}

/// Original message and its latest live edit in one primary-database snapshot.
#[derive(Debug)]
pub struct MessageEditState {
    /// Live original, authorized for the reader's explicitly named channel.
    pub original: nostr::Event,
    /// Complete replacement, if a live edit exists.
    pub edit: Option<nostr::Event>,
}

/// Record sticky publication boundaries inside an existing admitted transaction.
/// Used by atomic scheduled-send release so uploader previews are only consumed
/// when the message actually commits.
pub async fn record_media_publications_in_transaction(
    tx: &mut crate::CommunityTx,
    hashes: &[String],
) -> Result<()> {
    if hashes.is_empty() {
        return Ok(());
    }
    sqlx::query("INSERT INTO media_publications (community_id,sha256) SELECT $1, hash FROM unnest($2::text[]) AS hashes(hash) ON CONFLICT DO NOTHING")
        .bind(tx.community().as_uuid())
        .bind(hashes)
        .execute(tx.conn())
        .await?;
    Ok(())
}

impl Db {
    /// Read effective edit metadata using the normalized-target
    /// index. Channel membership, source liveness and edit selection share a
    /// repeatable-read primary snapshot; no replica or membership cache is used.
    ///
    /// Scope: [`Scope::Channel`].
    pub async fn message_edit_state(
        &self,
        scope: Scope,
        target: &[u8],
        reader: &[u8],
    ) -> Result<Option<MessageEditState>> {
        let (community, channel) = scope.channel_key()?;
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *tx)
            .await?;
        sqlx::raw_sql(MEDIA_LOOKUP_SETTINGS_SQL)
            .execute(&mut *tx)
            .await?;
        // Mirrors channel_members::{get_accessible_channel_ids,
        // get_readable_named_only_channels}.
        // The channel is explicitly named by this read, so open unlisted and
        // named-only channels follow the normal explicit-channel read policy.
        let governed_kinds: Vec<i32> = buzz_core::media::EDIT_GOVERNED_KINDS
            .iter()
            .map(|kind| i32::from(*kind))
            .collect();
        let original = sqlx::query(
            "SELECT e.* FROM events e JOIN channels c ON c.community_id=e.community_id AND c.id=e.channel_id WHERE e.community_id=$1 AND e.channel_id=$2 AND e.id=$3 AND e.kind = ANY($5) AND e.deleted_at IS NULL AND c.deleted_at IS NULL AND (c.visibility='open' OR EXISTS (SELECT 1 FROM channel_members cm WHERE cm.community_id=c.community_id AND cm.channel_id=c.id AND cm.pubkey=$4 AND cm.removed_at IS NULL AND cm.role::text<>'writer'))",
        )
        .bind(community.as_uuid())
        .bind(channel)
        .bind(target)
        .bind(reader)
        .bind(governed_kinds)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(original) = original else {
            tx.commit().await?;
            return Ok(None);
        };
        let original = super::event::row_to_stored_event(original)?
            .ok_or_else(|| DbError::InvalidData("unreadable original message row".into()))?
            .event;
        let sql = latest_message_edit_sql();
        // scope-lint: manual: latest_message_edit_sql reads events WHERE e.community_id=$1
        let edit = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(community.as_uuid())
            .bind(channel)
            .bind(target)
            .fetch_optional(&mut *tx)
            .await?
            .map(|row| {
                super::event::row_to_stored_event(row)?
                    .map(|stored| stored.event)
                    .ok_or_else(|| DbError::InvalidData("unreadable latest edit row".into()))
            })
            .transpose()?;
        tx.commit().await?;
        Ok(Some(MessageEditState { original, edit }))
    }

    /// Record possession after the upload pipeline verified the actual bytes.
    /// Independent of optional audit and moderation records; admission fences deletion.
    ///
    /// Scope: [`Scope::Home`].
    #[datastore_span(name = "record_media_upload", system = "postgresql")]
    pub async fn record_media_upload(
        &self,
        scope: Scope,
        sha256: &str,
        pubkey: &[u8],
    ) -> Result<()> {
        let community = scope.home_key()?;
        let mut tx = crate::begin_community_write_transaction(
            &self.pool,
            community,
            crate::observability::WriterOperation::EventWrite,
        )
        .await?;
        sqlx::query("INSERT INTO media_uploaders (community_id, sha256, pubkey) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING")
            .bind(community.as_uuid()).bind(sha256).bind(pubkey).execute(tx.conn()).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Record a sticky publication boundary before dispatch, even if the later
    /// command fails. This grants no read access and survives source purging.
    ///
    /// Scope: [`Scope::Home`].
    pub async fn record_media_publications(&self, scope: Scope, hashes: Vec<String>) -> Result<()> {
        let community = scope.home_key()?;
        let mut tx = crate::begin_community_write_transaction(
            &self.pool,
            community,
            crate::observability::WriterOperation::EventWrite,
        )
        .await?;
        record_media_publications_in_transaction(&mut tx, &hashes).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Resolve an attachment through live references, never a membership cache
    /// or read replica. A repeatable-read snapshot covers both indexed references
    /// and profile fallback, including the absence check for uploader previews.
    /// `visible` is the ordinary relay REQ visibility predicate.
    ///
    /// Scope: [`Scope::Community`] (lookup by media hash). It scans the
    /// messages that reference the hash in every channel and checks the
    /// reader's membership in those channels.
    #[allow(clippy::too_many_arguments)] // Complete tenant/media/reader authority stays explicit.
    pub async fn media_access(
        &self,
        scope: Scope,
        sha256: &str,
        ext: &str,
        base: &str,
        pubkey: &[u8],
        for_publication: bool,
        visible: fn(&nostr::Event, &[u8]) -> bool,
    ) -> Result<MediaAccess> {
        self.media_access_with_source(
            MediaReferenceSource::Legacy,
            scope,
            sha256,
            ext,
            base,
            pubkey,
            for_publication,
            visible,
        )
        .await
    }

    /// Resolve access with the configured reference source. An incomplete
    /// backfill or a noncanonical tenant base retains legacy authorization.
    /// A comparison runs at most one independent, best-effort lookup per
    /// process and never waits on or changes the legacy result.
    #[allow(clippy::too_many_arguments)] // The complete authority remains explicit.
    #[datastore_span(name = "media_access", system = "postgresql")]
    pub async fn media_access_with_source(
        &self,
        source: MediaReferenceSource,
        scope: Scope,
        sha256: &str,
        ext: &str,
        base: &str,
        pubkey: &[u8],
        for_publication: bool,
        visible: fn(&nostr::Event, &[u8]) -> bool,
    ) -> Result<MediaAccess> {
        let lookup = MediaLookup {
            community: scope.whole_community_key()?,
            sha256,
            ext,
            base,
            pubkey,
            for_publication,
            visible,
        };
        // A pod configured not to maintain the index must not enforce it.
        // Continuous writer coverage across the fleet is a rollout invariant.
        let source = if super::event_follow_up::media_reference_writer_enabled() {
            source
        } else {
            MediaReferenceSource::Legacy
        };
        let canonical = if source == MediaReferenceSource::Legacy {
            None
        } else {
            tenant_url_base(base)
        };
        let requested_index = if source == MediaReferenceSource::Index {
            canonical
        } else {
            None
        };
        let comparing = source == MediaReferenceSource::ShadowCompare && canonical.is_some();
        let permit = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            self.media_authorization_slots.acquire(),
        )
        .await
        .map_err(|_| DbError::MediaAuthorizationCapacity)?
        .map_err(|_| DbError::MediaAuthorizationCapacity)?;
        let connection = crate::observability::acquire_writer(
            &self.pool,
            crate::observability::WriterOperation::Authorization,
        )
        .await?;
        let legacy_start = comparing.then(std::time::Instant::now);
        let result = media_lookup(connection, &lookup, requested_index, false).await?;
        let access = result
            .ok_or_else(|| DbError::InvalidData("media lookup did not return a decision".into()))?;
        drop(permit);
        if let Some(start) = legacy_start {
            self.schedule_media_comparison(&lookup, access, start.elapsed());
        }
        Ok(access)
    }

    fn schedule_media_comparison(
        &self,
        lookup: &MediaLookup<'_>,
        authoritative: MediaAccess,
        legacy_elapsed: std::time::Duration,
    ) {
        static SHADOW: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
        let Ok(shadow) = SHADOW.try_acquire() else {
            return;
        };
        let Ok(authorization) = self.media_authorization_slots.clone().try_acquire_owned() else {
            return;
        };
        let Some(connection) = self.pool.try_acquire() else {
            return;
        };
        let (sha256, ext, base, pubkey) = (
            lookup.sha256.to_owned(),
            lookup.ext.to_owned(),
            lookup.base.to_owned(),
            lookup.pubkey.to_vec(),
        );
        let (community, for_publication, visible) =
            (lookup.community, lookup.for_publication, lookup.visible);
        tokio::spawn(async move {
            let (_shadow, _authorization) = (shadow, authorization);
            let start = std::time::Instant::now();
            let lookup = MediaLookup {
                community,
                sha256: &sha256,
                ext: &ext,
                base: &base,
                pubkey: &pubkey,
                for_publication,
                visible,
            };
            let result = media_lookup(connection, &lookup, tenant_url_base(&base), true).await;
            let outcome = match result {
                Ok(Some(indexed)) => {
                    if indexed != authoritative {
                        tracing::debug!(
                            legacy = authoritative.comparison_label(),
                            index = indexed.comparison_label(),
                            "media reference comparison differs"
                        );
                        metrics::counter!("buzz_media_reference_shadow_mismatches_total", "legacy" => authoritative.comparison_label(), "index" => indexed.comparison_label()).increment(1);
                        "mismatch"
                    } else {
                        "match"
                    }
                }
                Ok(None) => "incomplete",
                Err(_) => "error",
            };
            metrics::histogram!("buzz_media_reference_shadow_seconds", "outcome" => outcome)
                .record(start.elapsed().as_secs_f64());
            metrics::histogram!("buzz_media_reference_shadow_legacy_seconds", "outcome" => outcome)
                .record(legacy_elapsed.as_secs_f64());
        });
    }
}

struct MediaLookup<'a> {
    community: CommunityId,
    sha256: &'a str,
    ext: &'a str,
    base: &'a str,
    pubkey: &'a [u8],
    for_publication: bool,
    visible: fn(&nostr::Event, &[u8]) -> bool,
}

async fn media_lookup(
    connection: sqlx::pool::PoolConnection<Postgres>,
    lookup: &MediaLookup<'_>,
    index_base: Option<&str>,
    shadow: bool,
) -> Result<Option<MediaAccess>> {
    let &MediaLookup {
        community,
        sha256,
        base,
        pubkey,
        for_publication,
        ..
    } = lookup;
    let mut tx = sqlx::Transaction::begin(connection, None).await?;
    let result = async {
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *tx).await?;
        sqlx::raw_sql(MEDIA_LOOKUP_SETTINGS_SQL).execute(&mut *tx).await?;
        let index_base = if let Some(key) = index_base {
            if reference_index::completed(&mut tx).await? { Some(key) }
            else if shadow { return Ok(None); }
            else {
                metrics::counter!("buzz_media_reference_index_incomplete_total").increment(1);
                None
            }
        } else { None };
        let uploaded: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM media_uploaders WHERE community_id=$1 AND sha256=$2 AND pubkey=$3)")
            .bind(community.as_uuid()).bind(sha256).bind(pubkey).fetch_one(&mut *tx).await?;
        if uploaded && for_publication {
            return Ok(Some(MediaAccess::Allowed));
        }
        let reference = match index_base {
            Some(tenant) => reference_index::probe(&mut tx, lookup, tenant).await?,
            None => legacy_probes(&mut tx, lookup).await?,
        };
        if reference == Reference::Readable {
            return Ok(Some(MediaAccess::Allowed));
        }
        // Community icons are current community state; commands validate their
        // structured URLs before updating this row. They grant community access.
        let icon: Option<String> = sqlx::query_scalar("SELECT icon FROM communities WHERE id=$1")
            .bind(community.as_uuid())
            .fetch_one(&mut *tx)
            .await?;
        if icon
            .as_deref()
            .and_then(|value| buzz_core::media::local_hash(value, base))
            .as_deref()
            == Some(sha256)
        {
            return Ok(Some(MediaAccess::Allowed));
        }
        let published: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM media_publications WHERE community_id=$1 AND sha256=$2)",
        )
        .bind(community.as_uuid())
        .bind(sha256)
        .fetch_one(&mut *tx)
        .await?;
        Ok(Some(if reference == Reference::Restricted || published {
            MediaAccess::Restricted
        } else if uploaded {
            MediaAccess::UploaderPreview
        } else {
            MediaAccess::NoReference
        }))
    }.await;
    // Keep the permit until the writer finishes draining its transaction.
    tx.rollback().await?;
    result
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Reference {
    Readable,
    Restricted,
    None,
}

async fn legacy_probes(conn: &mut PgConnection, lookup: &MediaLookup<'_>) -> Result<Reference> {
    let needles = media_reference_needles(lookup.sha256, lookup.ext, lookup.base);
    let mut scanned_bytes = 0;
    let mut referenced = false;
    for readable_only in [true, false] {
        for probe in 0..4 {
            let query = media_reference_query(
                lookup.community,
                lookup.sha256,
                lookup.pubkey,
                &needles,
                probe,
                readable_only,
            );
            match scan_probe(
                conn,
                lookup,
                query,
                readable_only,
                &mut scanned_bytes,
                &mut ProbeCursor::default(),
            )
            .await?
            {
                Reference::Readable => return Ok(Reference::Readable),
                Reference::Restricted => referenced = true,
                Reference::None => {}
            }
            if referenced && !readable_only {
                return Ok(Reference::Restricted);
            }
        }
    }
    Ok(Reference::None)
}

type CandidateKey = (chrono::DateTime<chrono::Utc>, Vec<u8>);

#[derive(Default)]
struct ProbeCursor {
    count: usize,
    capture_first: bool,
    first: Option<CandidateKey>,
}

// scope-lint: manual: the callers build tenant-scoped legacy or index probes and this function executes them unmodified
async fn scan_probe(
    conn: &mut PgConnection,
    lookup: &MediaLookup<'_>,
    mut query: QueryBuilder<Postgres>,
    readable_only: bool,
    scanned_bytes: &mut usize,
    cursor: &mut ProbeCursor,
) -> Result<Reference> {
    let statement = query.build();
    let mut rows = statement.fetch(conn);
    let reader = hex::encode(lookup.pubkey);
    let mut referenced = false;
    // Stream candidates under the legacy row and aggregate payload budgets.
    while let Some(row) = rows.try_next().await? {
        cursor.count += 1;
        if cursor.capture_first && cursor.count == 1 {
            cursor.first = Some((row.try_get("created_at")?, row.try_get("id")?));
        }
        let content: &str = row.try_get("content")?;
        let tags: serde_json::Value = row.try_get("tags")?;
        *scanned_bytes = scanned_bytes
            .saturating_add(content.len())
            .saturating_add(tags.to_string().len());
        if cursor.count > 1024 || *scanned_bytes > 16 * 1024 * 1024 {
            return Err(DbError::InvalidData(
                "media reference work budget exceeded".into(),
            ));
        }
        let readable: bool = row.try_get("readable")?;
        let stored = crate::event::row_to_stored_event(row)?
            .ok_or_else(|| DbError::InvalidData("malformed media reference event".into()))?;
        let event = &stored.event;
        if !reference_hashes(event, lookup.base).contains(lookup.sha256) {
            continue;
        }
        referenced = true;
        if !readable_only {
            return Ok(Reference::Restricted);
        }
        let kind = event.kind.as_u16() as u32;
        let tagged = event.tags.iter().any(
            |tag| matches!(tag.as_slice(), [name, value, ..] if name == "p" && value == &reader),
        );
        let private_ok = (!kind::P_GATED_KINDS.contains(&kind) || tagged)
            && (kind != kind::KIND_AGENT_ENGRAM
                || event.pubkey.as_bytes() == lookup.pubkey
                || tagged);
        if readable && private_ok && (lookup.visible)(event, lookup.pubkey) {
            return Ok(Reference::Readable);
        }
    }
    Ok(if referenced {
        Reference::Restricted
    } else {
        Reference::None
    })
}

pub(super) fn media_reference_query(
    community: CommunityId,
    sha256: &str,
    pubkey: &[u8],
    needles: &[serde_json::Value],
    probe: usize,
    readable_only: bool,
) -> QueryBuilder<Postgres> {
    // Keep candidate discovery behind a MATERIALIZED fence so PostgreSQL cannot
    // fold expensive readability SubPlans into the partition scan. A single tag
    // containment predicate (rather than OR branches with a SubPlan) preserves
    // GIN bitmap scans instead of scanning the community/deleted_at B-tree.
    // scope-lint: manual: matched filters events by bound community_id; subqueries join on community_id
    let mut query = QueryBuilder::<Postgres>::new(
        "WITH matched AS MATERIALIZED (SELECT e.community_id,e.id,e.pubkey,e.created_at,e.kind,e.tags,e.content,e.sig,e.received_at,e.channel_id,e.deleted_at FROM events e WHERE e.community_id=",
    );
    query
        .push_bind(*community.as_uuid())
        .push(" AND e.deleted_at IS NULL");
    if probe == 2 {
        query.push(" AND ");
        push_profile_match(&mut query, sha256);
    } else {
        let selected: Vec<serde_json::Value> = if probe == 0 {
            needles[..1].to_vec()
        } else {
            needles[1..]
                .iter()
                .filter(|needle| probe != 3 || needle[0][0].as_str() == Some("link-preview"))
                .cloned()
                .collect()
        };
        query
            .push(" AND e.tags @> ANY(")
            .push_bind(selected)
            .push("::jsonb[])");
    }
    query.push(") ");
    query.push("SELECT e.id,e.pubkey,e.created_at,e.kind,");
    query.push(if probe == 3 {
        "jsonb_path_query_array(e.tags, 'strict $[*] ? (@[0] == \"link-preview\")') AS tags,"
    } else {
        "e.tags,"
    });
    query.push("e.content,e.sig,e.received_at,e.channel_id,");
    query.push(if readable_only { "true" } else { "false" });
    query.push(" AS readable FROM matched e WHERE true");
    if readable_only {
        push_readable_channel_and_edits(&mut query, pubkey, probe == 3);
    }
    if probe != 2 {
        query.push(" AND ");
        push_tag_match(&mut query, sha256, needles, probe);
    }
    if readable_only {
        push_visibility(&mut query, pubkey);
    }
    if probe == 2 {
        query
            .push(" ORDER BY (strpos(content, ")
            .push_bind(sha256)
            .push(") > 0) DESC, created_at ASC, id ASC");
    }
    query.push(" LIMIT 1025");
    query
}

// scope-lint: manual: adds only predicates that correlate channels, members and edits to the scoped event
fn push_readable_channel_and_edits(
    query: &mut QueryBuilder<Postgres>,
    pubkey: &[u8],
    retained_preview: bool,
) {
    query.push(
                " AND (e.deleted_at IS NULL AND (e.channel_id IS NULL OR e.channel_id = '00000000-0000-0000-0000-000000000000'::uuid OR EXISTS ( \
                     SELECT 1 FROM channels c WHERE c.community_id=e.community_id AND c.id=e.channel_id \
                     AND c.deleted_at IS NULL AND (c.visibility='open' OR EXISTS ( \
                         SELECT 1 FROM channel_members m WHERE m.community_id=c.community_id AND m.channel_id=c.id \
                         AND m.removed_at IS NULL AND m.role::text <> 'writer' AND m.pubkey="
            );
    query
        .push_bind(pubkey)
        .push(format!(
            ")))) AND (e.kind <> 40003 OR EXISTS (SELECT 1 FROM events original \
                WHERE original.community_id=e.community_id AND original.channel_id=e.channel_id \
                AND original.deleted_at IS NULL AND original.kind IN ({}) \
                AND ",
            edit_governed_kinds_sql(),
        ))
        .push(edit_target("e"))
        .push(
            "=original.id AND NOT EXISTS (SELECT 1 FROM events newer \
                    WHERE newer.community_id=e.community_id AND newer.channel_id=e.channel_id \
                    AND newer.kind=40003 AND newer.deleted_at IS NULL \
                    AND (newer.created_at,newer.id) > (e.created_at,e.id) AND ",
        )
        .push(edit_target("newer"))
        .push("=original.id))) ");
    if retained_preview {
        // The renderer retains snapshots unless the original or any live
        // edit suppresses them; later body edits never undo suppression.
        query.push(format!("AND e.kind IN ({}) AND NOT EXISTS (SELECT 1 FROM jsonb_array_elements(e.tags) marker(value) WHERE marker.value='[\"link-preview\",\"none\"]'::jsonb) AND EXISTS (SELECT 1 FROM events edit WHERE edit.community_id=e.community_id AND edit.channel_id=e.channel_id AND edit.kind=40003 AND edit.deleted_at IS NULL AND ", edit_governed_kinds_sql()))
            .push(edit_target("edit")).push("=e.id) AND NOT EXISTS (SELECT 1 FROM events suppressed WHERE suppressed.community_id=e.community_id AND suppressed.channel_id=e.channel_id AND suppressed.kind=40003 AND suppressed.deleted_at IS NULL AND ")
            .push(edit_target("suppressed")).push("=e.id AND EXISTS (SELECT 1 FROM jsonb_array_elements(suppressed.tags) marker(value) WHERE marker.value='[\"link-preview\",\"none\"]'::jsonb))");
    } else {
        query.push(format!("AND (e.kind NOT IN ({}) OR NOT EXISTS (SELECT 1 FROM events edit WHERE edit.community_id=e.community_id AND edit.channel_id=e.channel_id AND edit.kind=40003 AND edit.deleted_at IS NULL AND ", edit_governed_kinds_sql()))
            .push(edit_target("edit")).push("=e.id))");
    }
    query.push(")");
}

// scope-lint: manual: tag predicates inspect only the already tenant-scoped event
fn push_tag_match(
    query: &mut QueryBuilder<Postgres>,
    sha256: &str,
    needles: &[serde_json::Value],
    probe: usize,
) {
    query.push("(");
    let selected = if probe == 0 {
        &needles[..1]
    } else {
        &needles[1..]
    };
    for (i, tag) in ["imeta", "picture", "emoji", "link-preview"]
        .into_iter()
        .enumerate()
    {
        let matching: Vec<serde_json::Value> = selected
            .iter()
            .filter(|needle| {
                needle[0][0].as_str() == Some(tag) && (probe != 3 || tag == "link-preview")
            })
            .cloned()
            .collect();
        if i > 0 {
            query.push(" OR ");
        }
        query.push("(");
        if tag == "picture" {
            query.push("e.kind=39000 AND ");
        }
        if tag == "emoji" {
            query.push("e.kind IN (10030,30030,30180) AND ");
        }
        let preview_urls = (tag == "link-preview").then(|| {
            matching
                .iter()
                .filter_map(|needle| needle[0][1].as_str().map(str::to_owned))
                .collect::<Vec<_>>()
        });
        query
            .push("e.tags @> ANY(")
            .push_bind(matching)
            .push("::jsonb[])");
        if tag == "imeta" && probe == 0 {
            // A bare x marker is not a reference. Require the matching URL
            // in that same tag before charging this row to the work budget.
            let urls: Vec<serde_json::Value> = needles
                .iter()
                .filter_map(|needle| needle[0][1].as_str())
                .filter(|value| value.starts_with("url "))
                .map(|value| serde_json::json!([value]))
                .collect();
            query.push(" AND EXISTS (SELECT 1 FROM jsonb_array_elements(e.tags) AS imeta(value) WHERE imeta.value @> ")
                    .push_bind(serde_json::json!(["imeta", format!("x {sha256}")]))
                    .push(" AND imeta.value @> ANY(").push_bind(urls).push("::jsonb[]))");
        }
        if let Some(urls) = preview_urls {
            // Containment ignores array positions. Recheck the actual
            // snapshot fields before non-counting rows consume the budget.
            query
                .push(
                    " AND EXISTS (SELECT 1 FROM jsonb_array_elements(e.tags) AS preview(value) \
                    WHERE preview.value->>0='link-preview' AND preview.value->>1='snapshot' \
                    AND preview.value->>2='1' AND CASE WHEN jsonb_typeof(preview.value)='array' \
                    THEN jsonb_array_length(preview.value)=11 ELSE false END \
                    AND (preview.value->>7 = ANY(",
                )
                .push_bind(urls.clone())
                .push("::text[]) OR preview.value->>9 = ANY(")
                .push_bind(urls)
                .push("::text[])))");
        }
        query.push(")");
    }
    query.push(")");
}

// scope-lint: manual: visibility predicates inspect only the already tenant-scoped event
fn push_visibility(query: &mut QueryBuilder<Postgres>, pubkey: &[u8]) {
    // Match the ordinary visibility classes before budgeting candidates.
    // The relay predicate still performs its authoritative final check.
    let gated: Vec<i32> = kind::P_GATED_KINDS
        .iter()
        .chain(kind::RESULT_GATED_KINDS)
        .map(|kind| *kind as i32)
        .collect();
    let author_only: Vec<i32> = kind::AUTHOR_ONLY_KINDS
        .iter()
        .map(|kind| *kind as i32)
        .collect();
    let shared: Vec<i32> = kind::SHARED_GATED_KINDS
        .iter()
        .map(|kind| *kind as i32)
        .collect();
    query
        .push(" AND (kind <> ALL(")
        .push_bind(gated)
        .push(") OR tags @> ")
        .push_bind(serde_json::json!([["p", hex::encode(pubkey)]]))
        .push(")");
    query
        .push(" AND (kind <> ALL(")
        .push_bind(author_only)
        .push(") OR pubkey=")
        .push_bind(pubkey)
        .push(")");
    query
        .push(" AND (kind <> ")
        .push_bind(kind::KIND_AGENT_ENGRAM as i32)
        .push(" OR pubkey=")
        .push_bind(pubkey)
        .push(" OR tags @> ")
        .push_bind(serde_json::json!([["p", hex::encode(pubkey)]]))
        .push(")");
    query.push(" AND (kind <> ALL(").push_bind(shared).push(") OR pubkey=").push_bind(pubkey)
            .push(" OR jsonb_path_query_array(tags, 'strict $[*] ? (@[0] == \"shared\")') = '[[\"shared\",\"true\"]]'::jsonb)");
}

// scope-lint: manual: profile predicates inspect only the already tenant-scoped event
fn push_profile_match(query: &mut QueryBuilder<Postgres>, sha256: &str) {
    query
            .push("(e.kind IN (0,30175) AND (strpos(e.content, ")
            .push_bind(sha256)
            .push(") > 0) AND CASE WHEN e.content IS JSON OBJECT THEN ((e.kind=0 AND ((jsonb_typeof(COALESCE(e.content::jsonb->'picture', e.content::jsonb->'image'))='string' AND strpos(COALESCE(e.content::jsonb->'picture',e.content::jsonb->'image') #>> '{}', ")
            .push_bind(sha256)
            .push(") > 0) OR (jsonb_typeof(e.content::jsonb->'banner')='string' AND strpos(e.content::jsonb->>'banner', ")
            .push_bind(sha256)
            .push(") > 0))) OR (e.kind=30175 AND jsonb_typeof(e.content::jsonb->'avatar_url')='string' AND strpos(e.content::jsonb->>'avatar_url', ")
            .push_bind(sha256)
            .push(") > 0)) ELSE false END)");
}

pub(super) fn media_reference_needles(
    sha256: &str,
    ext: &str,
    base: &str,
) -> Vec<serde_json::Value> {
    let mut needles = vec![serde_json::json!([["imeta", format!("x {sha256}")]])];
    let mut bases = vec!["/media".to_owned(), base.trim_end_matches('/').to_owned()];
    // Both schemes have historically appeared in tenant descriptor URLs.
    if let Some(rest) = base.strip_prefix("https://") {
        bases.push(format!("http://{rest}"));
    }
    if let Some(rest) = base.strip_prefix("http://") {
        bases.push(format!("https://{rest}"));
    }
    for prefix in bases {
        for suffix in [
            String::new(),
            format!(".{ext}"),
            ".thumb.jpg".into(),
            ".thumb.webp".into(),
        ] {
            let url = format!("{prefix}/{sha256}{suffix}");
            for field in ["url", "image"] {
                needles.push(serde_json::json!([["imeta", format!("{field} {url}")]]));
            }
            needles.push(serde_json::json!([["link-preview", url]]));
            needles.push(serde_json::json!([["picture", url]]));
            needles.push(serde_json::json!([["emoji", url]]));
        }
    }
    needles
}
