//! Relay-only directory projections. Separate provenance and ordering from verified names.

use crate::{CommunityTx, Db, DbError, Result, Scope};
use buzz_core::{kind::KIND_DIRECTORY_PROFILE, CommunityId};
use chrono::{DateTime, Utc};
use nostr::{Event, EventBuilder, JsonUtil, Keys, Kind, Tag, Timestamp};
use sqlx::Row;
use std::collections::BTreeMap;

/// Validated input from a successful human admission (or explicit test seed).
pub struct DirectoryAdmission<'a> {
    /// Assertion's authenticated issuer.
    pub issuer: &'a str,
    /// Assertion key, proven by NIP-42.
    pub pubkey: &'a str,
    /// Authenticated assertion issuance time.
    pub issued_at: DateTime<Utc>,
    /// Successful admission time, not background task execution time.
    pub admitted_at: DateTime<Utc>,
    /// Validated fields after explicit policy filtering; never contains `m`.
    pub fields: &'a BTreeMap<String, String>,
    /// Deployment membership requirement (community requirement always applies).
    pub membership_required: bool,
    /// Whether this community opted in. Off creates no new provenance rows.
    pub enabled: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DirectorySource {
    Claim,
    MissingClaim,
    Seed,
}

/// Bounded operator cleanup policy for an issuer within one community.
pub struct DirectoryCleanup<'a> {
    /// Only this issuer's directory heads may change.
    pub issuer: &'a str,
    /// Empty purges; removed fields are stripped immediately otherwise.
    pub fields: &'a [String],
    /// Exclusive subject cursor from the preceding batch.
    pub after: &'a str,
}

/// Result of a bounded cleanup batch; rerun with `after` until `scanned` is zero.
pub struct DirectoryCleanupResult {
    /// Subjects inspected (at most 100 per transaction).
    pub scanned: usize,
    /// Exclusive continuation cursor.
    pub after: String,
    /// Replacements to deliver to subscribers after commit.
    pub events: Vec<Event>,
    /// Directory records removed.
    pub deleted: u64,
}

fn invalid(what: &str) -> DbError {
    DbError::InvalidData(what.into())
}

async fn lock(tx: &mut CommunityTx, subject: &str) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 30624))")
        .bind(format!("directory:{}:{subject}", tx.community().as_uuid()))
        .execute(tx.conn())
        .await?;
    Ok(())
}

fn parse_event(value: serde_json::Value) -> Result<Event> {
    Event::from_json(value.to_string()).map_err(|_| invalid("directory event"))
}

#[cfg(test)]
fn tag<'a>(event: &'a Event, name: &str) -> Option<&'a str> {
    event.tags.iter().find_map(|tag| {
        let t = tag.as_slice();
        (t.first().map(String::as_str) == Some(name))
            .then(|| t.get(1).map(String::as_str))
            .flatten()
    })
}

/// Build a deterministic, empty-content, subject-addressed projection smaller than 4096 bytes.
/// Overflow drops only the field that does not fit (never an identity event).
pub fn directory_event(
    keys: &Keys,
    subject: &str,
    fields: &BTreeMap<String, String>,
    previous: Option<&Event>,
) -> Result<Option<Event>> {
    if subject.len() != 64
        || !subject
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    {
        return Err(invalid("directory subject must be lowercase hex"));
    }
    let at = Timestamp::now()
        .as_secs()
        .max(previous.map_or(0, |event| event.created_at.as_secs().saturating_add(1)));
    let d = Tag::parse(["d", subject]).map_err(|_| invalid("directory subject tag"))?;
    let build = |tags: Vec<Tag>| {
        EventBuilder::new(Kind::Custom(KIND_DIRECTORY_PROFILE as u16), "")
            .tags(tags)
            .custom_created_at(Timestamp::from(at))
            .sign_with_keys(keys)
            .map_err(|_| invalid("directory signing"))
    };
    let mut tags = vec![d];
    let mut bytes = serde_json::to_vec(&build(tags.clone())?)?.len();
    for (name, value) in fields {
        if matches!(name.as_str(), "d" | "p") {
            return Err(invalid("reserved directory field"));
        }
        let tag = Tag::parse([name, value]).map_err(|_| invalid("directory tag"))?;
        let added = serde_json::to_vec(tag.as_slice())?.len() + 1;
        if bytes + added >= 4096 {
            metrics::counter!("buzz_directory_validation_rejected_total", "field" => "event_size")
                .increment(1);
            continue;
        }
        bytes += added;
        tags.push(tag);
    }
    if tags.len() == 1 {
        return Ok(None);
    }
    // Never leave an m link when its accompanying manager field was dropped for size.
    if !tags
        .iter()
        .any(|t| t.as_slice().first().map(String::as_str) == Some("manager"))
    {
        tags.retain(|t| t.as_slice().first().map(String::as_str) != Some("m"));
    }
    if tags.len() == 1 {
        return Ok(None);
    }
    let event = build(tags)?;
    if serde_json::to_vec(&event)?.len() >= 4096 {
        return Err(invalid("directory size bound"));
    }
    Ok(Some(event))
}

async fn replace(db: &Db, tx: &mut CommunityTx, event: &Event, subject: &str) -> Result<()> {
    let result = db
        .replace_parameterized_event_in_transaction(
            Scope::Home(tx.community()),
            tx,
            event,
            subject,
            crate::replaceable::ParameterizedReplacePrecondition::Unconditional,
        )
        .await?;
    if !matches!(
        result.status,
        crate::replaceable::ParameterizedReplaceStatus::Inserted
            | crate::replaceable::ParameterizedReplaceStatus::Duplicate
    ) {
        return Err(invalid("directory replacement did not win"));
    }
    // Do not retain superseded directory values in soft-deleted history.
    let community = tx.community();
    sqlx::query("DELETE FROM events WHERE community_id=$1 AND kind=$2 AND pubkey=$3 AND d_tag=$4 AND id<>$5")
        .bind(community.as_uuid()).bind(KIND_DIRECTORY_PROFILE as i32).bind(event.pubkey.to_bytes().as_slice())
        .bind(subject).bind(event.id.to_bytes().as_slice()).execute(tx.conn()).await?;
    Ok(())
}

async fn erase(tx: &mut CommunityTx, subject: &str, previous: Option<&Event>) -> Result<u64> {
    let Some(previous) = previous else {
        return Ok(0);
    };
    let community = tx.community();
    // Delete all stored versions at this address, not just the head.
    let count = sqlx::query(
        "DELETE FROM events WHERE community_id=$1 AND kind=$2 AND pubkey=$3 AND d_tag=$4",
    )
    .bind(community.as_uuid())
    .bind(KIND_DIRECTORY_PROFILE as i32)
    .bind(previous.pubkey.to_bytes().as_slice())
    .bind(subject)
    .execute(tx.conn())
    .await?
    .rows_affected();
    Ok(count)
}

async fn eligible(tx: &mut CommunityTx, subject: &str, membership_required: bool) -> Result<bool> {
    let community = tx.community();
    let row = sqlx::query("SELECT EXISTS(SELECT 1 FROM relay_members WHERE community_id=$1 AND pubkey=$2) AS member,
        (SELECT require_relay_membership FROM communities WHERE id=$1) AS members_only,
        EXISTS(SELECT 1 FROM community_bans WHERE community_id=$1 AND pubkey=decode($2,'hex') AND banned AND (ban_expires_at IS NULL OR ban_expires_at>now())) AS banned")
        .bind(community.as_uuid()).bind(subject).fetch_one(tx.conn()).await?;
    // Deletion restrictions were already read under guard_directory_person's locks.
    Ok(!row.try_get::<bool, _>("banned")?
        && (!(membership_required || row.try_get::<bool, _>("members_only")?)
            || row.try_get::<bool, _>("member")?))
}

async fn manager(tx: &mut CommunityTx, issuer: &str, username: &str) -> Result<Option<String>> {
    let community = tx.community();
    let rows: Vec<String> = sqlx::query_scalar(r#"SELECT h.pubkey FROM nip_fi_profile_heads h
        WHERE h.community_id=$1 AND h.issuer=$2
          AND (jsonb_path_query_first(h.event, 'strict $.tags[*] ? (@[0] == "username")[1]', '{}', true) #>> '{}')=$3
          AND NOT EXISTS(SELECT 1 FROM user_deletion_fences f WHERE f.pubkey=h.pubkey AND (f.scope_community_id IS NULL OR f.scope_community_id=$1))
          AND NOT EXISTS(SELECT 1 FROM nip_fi_disconnects d WHERE d.mode='enforce' AND d.issuer=h.issuer AND d.target_pubkey=decode(h.pubkey,'hex') AND (d.revoke_through IS NULL OR h.issued_at<=d.revoke_through::numeric*1000000000))
        ORDER BY h.issued_at DESC, h.pubkey ASC LIMIT 2"#)
        .bind(community.as_uuid()).bind(issuer).bind(username).fetch_all(tx.conn()).await?;
    metrics::counter!("buzz_directory_manager_lookup_total", "outcome" => match rows.len() { 0 => "no_match", 1 => "matched", _ => "ambiguous" }).increment(1);
    for subject in rows {
        let key = nostr::PublicKey::from_hex(&subject).map_err(|_| invalid("manager head key"))?;
        if super::user_deletion_fences::guard_directory_person(tx.conn(), community, key).await? {
            return Ok(Some(subject));
        }
    }
    Ok(None)
}

impl Db {
    /// Whether a staging seed's subject already has verified evidence from this issuer.
    /// This is output-only provenance, never an authorization or admission check.
    pub async fn directory_seed_subject(
        &self,
        scope: Scope,
        pubkey: &str,
        issuer: &str,
    ) -> Result<bool> {
        let community = scope.home_key()?;
        Ok(sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM nip_fi_profile_heads WHERE community_id=$1 AND pubkey=$2 AND issuer=$3)")
            .bind(community.as_uuid()).bind(pubkey).bind(issuer).fetch_one(&self.pool).await?)
    }

    /// Publish independently of verified-name claims. Missing/empty allowed fields delete stale data.
    /// Scope: home of the admitting community. Assertion timestamps never move backward per issuer.
    pub async fn publish_directory_profile(
        &self,
        scope: Scope,
        input: DirectoryAdmission<'_>,
        keys: &Keys,
    ) -> Result<Option<Event>> {
        self.publish_directory_profile_source(scope, input, keys, DirectorySource::Claim)
            .await
    }

    /// Process a human reconnect, preserving seeded state only when the claim is absent.
    pub async fn admit_directory_profile(
        &self,
        scope: Scope,
        input: DirectoryAdmission<'_>,
        keys: &Keys,
        has_claim: bool,
    ) -> Result<Option<Event>> {
        self.publish_directory_profile_source(
            scope,
            input,
            keys,
            if has_claim {
                DirectorySource::Claim
            } else {
                DirectorySource::MissingClaim
            },
        )
        .await
    }

    /// Explicit operator synthetic input. Callers must enforce the test-only CLI gates.
    pub async fn seed_directory_profile(
        &self,
        scope: Scope,
        input: DirectoryAdmission<'_>,
        keys: &Keys,
    ) -> Result<Option<Event>> {
        self.publish_directory_profile_source(scope, input, keys, DirectorySource::Seed)
            .await
    }

    async fn publish_directory_profile_source(
        &self,
        scope: Scope,
        input: DirectoryAdmission<'_>,
        keys: &Keys,
        source: DirectorySource,
    ) -> Result<Option<Event>> {
        let community = scope.home_key()?;
        let subject =
            nostr::PublicKey::from_hex(input.pubkey).map_err(|_| invalid("directory subject"))?;
        let mut tx = crate::begin_community_write_transaction(
            &self.pool,
            community,
            crate::observability::WriterOperation::Authorization,
        )
        .await?;
        sqlx::query("SET LOCAL lock_timeout='5s'")
            .execute(tx.conn())
            .await?;
        // Serialize with disconnect acceptance. A durable deny is checked even if the task ran late.
        super::nip_fi_disconnect::lock_nip_fi_targets_shared(
            tx.conn(),
            &[crate::NipFiDisconnectMode::Enforce],
            input.issuer,
            &subject.to_bytes(),
            None,
        )
        .await?;
        lock(&mut tx, input.pubkey).await?;
        let row = sqlx::query("SELECT issuer, issued_at::text AS iat, admitted_at, revoked_through_admission::text AS revoked, seeded, event FROM nip_fi_directory_heads WHERE community_id=$1 AND pubkey=$2 FOR UPDATE")
            .bind(community.as_uuid()).bind(input.pubkey).fetch_optional(tx.conn()).await?;
        if row.is_none() && !input.enabled {
            return Ok(None);
        }
        let iat = i128::from(input.issued_at.timestamp()) * 1_000_000_000
            + i128::from(input.issued_at.timestamp_subsec_nanos());
        let mut previous = None;
        if let Some(row) = &row {
            let seeded = row.try_get::<bool, _>("seeded")?;
            if seeded && source == DirectorySource::MissingClaim {
                return Ok(None);
            }
            if input.admitted_at < row.try_get::<DateTime<Utc>, _>("admitted_at")? {
                return Ok(None);
            }
            let old_iat: i128 = row
                .try_get::<String, _>("iat")?
                .parse()
                .map_err(|_| invalid("directory assertion time"))?;
            if !seeded && row.try_get::<String, _>("issuer")? == input.issuer && iat <= old_iat {
                if let Some(revoked) = row.try_get::<Option<String>, _>("revoked")? {
                    let revoked: i128 = revoked
                        .parse()
                        .map_err(|_| invalid("directory revocation watermark"))?;
                    let admitted = i128::from(input.admitted_at.timestamp()) * 1_000_000_000
                        + i128::from(input.admitted_at.timestamp_subsec_nanos());
                    if admitted <= revoked {
                        return Ok(None);
                    }
                }
            }
            if !seeded && row.try_get::<String, _>("issuer")? == input.issuer && iat < old_iat {
                return Ok(None);
            }
            previous = row
                .try_get::<Option<serde_json::Value>, _>("event")?
                .map(parse_event)
                .transpose()?;
            if previous
                .as_ref()
                .is_some_and(|e| e.pubkey != keys.public_key())
            {
                return Err(invalid(
                    "directory signer changed; use established relay key",
                ));
            }
        }
        // Retained disconnects remain relevant after until. The database-clock deadline
        // is evaluated in this SAME statement snapshot: even a task with no prior head
        // cannot resurrect after disconnect retention has elapsed. The shared target
        // lock prevents a newly accepted disconnect racing a permitted publication.
        let denied: bool = sqlx::query_scalar("SELECT clock_timestamp() >= $4::timestamptz + interval '60 seconds' OR EXISTS(SELECT 1 FROM nip_fi_disconnects WHERE mode='enforce' AND issuer=$1 AND target_pubkey=$2
            AND (revoke_through IS NULL OR $3::numeric<=revoke_through::numeric*1000000000)
            AND (EXTRACT(EPOCH FROM $4::timestamptz)*1000000000 <= recorded_at_secs::numeric*1000000000+recorded_at_nanos
                OR EXTRACT(EPOCH FROM $4::timestamptz)*1000000000 < until_secs::numeric*1000000000+until_nanos))")
            .bind(input.issuer).bind(subject.to_bytes().as_slice()).bind(iat.to_string()).bind(input.admitted_at).fetch_one(tx.conn()).await?;
        if denied
            || !super::user_deletion_fences::guard_directory_person(tx.conn(), community, subject)
                .await?
            || !eligible(&mut tx, input.pubkey, input.membership_required).await?
        {
            return Ok(None);
        }
        let mut fields = if input.enabled {
            input.fields.clone()
        } else {
            BTreeMap::new()
        };
        fields.remove("m");
        if let Some(username) = fields.get("manager") {
            if let Some(key) = manager(&mut tx, input.issuer, username).await? {
                fields.insert("m".into(), key);
            }
        }
        let event = directory_event(keys, input.pubkey, &fields, previous.as_ref())?;
        let unchanged = match (&event, &previous) {
            (Some(a), Some(b)) => a.tags == b.tags,
            (None, None) => true,
            _ => false,
        };
        if !unchanged {
            if let Some(event) = &event {
                replace(self, &mut tx, event, input.pubkey).await?;
            } else {
                erase(&mut tx, input.pubkey, previous.as_ref()).await?;
            }
        }
        sqlx::query("INSERT INTO nip_fi_directory_heads (community_id,pubkey,issuer,issued_at,admitted_at,event,seeded) VALUES ($1,$2,$3,$4::numeric,$5,$6,$7)
            ON CONFLICT(community_id,pubkey) DO UPDATE SET
                revoked_through_admission=CASE WHEN nip_fi_directory_heads.issuer=EXCLUDED.issuer AND EXCLUDED.issued_at<=nip_fi_directory_heads.issued_at THEN nip_fi_directory_heads.revoked_through_admission ELSE NULL END,
                issuer=EXCLUDED.issuer,issued_at=EXCLUDED.issued_at,admitted_at=EXCLUDED.admitted_at,event=EXCLUDED.event,seeded=EXCLUDED.seeded")
            .bind(community.as_uuid()).bind(input.pubkey).bind(input.issuer).bind(iat.to_string()).bind(input.admitted_at)
            .bind(if unchanged { previous.as_ref() } else { event.as_ref() }.map(serde_json::to_value).transpose()?).bind(source==DirectorySource::Seed).execute(tx.conn()).await?;
        tx.commit().await?;
        if unchanged {
            return Ok(None);
        }
        if event.is_some() {
            metrics::counter!("buzz_directory_events_published_total").increment(1);
        } else if previous.is_some() {
            metrics::counter!("buzz_directory_events_deleted_total").increment(1);
        }
        Ok(event)
    }

    /// Strip removed fields or purge an issuer's directory events in one bounded admitted batch.
    /// Caller must stop old writers before running, and repeat batches to completion.
    pub async fn cleanup_directory_profiles(
        &self,
        scope: Scope,
        policy: DirectoryCleanup<'_>,
        keys: &Keys,
    ) -> Result<DirectoryCleanupResult> {
        let community = scope.home_key()?;
        let mut tx = crate::begin_community_write_transaction(
            &self.pool,
            community,
            crate::observability::WriterOperation::Maintenance,
        )
        .await?;
        sqlx::query("SET LOCAL lock_timeout='5s'")
            .execute(tx.conn())
            .await?;
        let subjects: Vec<String> = sqlx::query_scalar("SELECT pubkey FROM nip_fi_directory_heads WHERE community_id=$1 AND issuer=$2 AND pubkey>$3 AND event IS NOT NULL ORDER BY pubkey LIMIT 100")
            .bind(community.as_uuid()).bind(policy.issuer).bind(policy.after).fetch_all(tx.conn()).await?;
        let mut result = DirectoryCleanupResult {
            scanned: subjects.len(),
            after: subjects
                .last()
                .cloned()
                .unwrap_or_else(|| policy.after.to_owned()),
            events: vec![],
            deleted: 0,
        };
        for subject in subjects {
            lock(&mut tx, &subject).await?;
            let old: Option<serde_json::Value> = sqlx::query_scalar("SELECT event FROM nip_fi_directory_heads WHERE community_id=$1 AND pubkey=$2 AND issuer=$3")
                .bind(community.as_uuid()).bind(&subject).bind(policy.issuer).fetch_optional(tx.conn()).await?.flatten();
            let Some(old) = old else {
                continue;
            };
            let old = parse_event(old)?;
            if old.pubkey != keys.public_key() {
                return Err(invalid("cleanup key is not established directory signer"));
            }
            let fields: BTreeMap<String, String> = old
                .tags
                .iter()
                .filter_map(|t| {
                    let t = t.as_slice();
                    let (name, value) = (t.first()?, t.get(1)?);
                    (policy.fields.contains(name)
                        || (name == "m" && policy.fields.iter().any(|n| n == "manager")))
                    .then(|| (name.clone(), value.clone()))
                })
                .collect();
            let next = directory_event(keys, &subject, &fields, Some(&old))?;
            if next.as_ref().is_some_and(|e| e.tags == old.tags) {
                continue;
            }
            if let Some(event) = &next {
                replace(self, &mut tx, event, &subject).await?;
                result.events.push(event.clone());
            } else {
                erase(&mut tx, &subject, Some(&old)).await?;
                result.deleted += 1;
            }
            sqlx::query(
                "UPDATE nip_fi_directory_heads SET event=$3 WHERE community_id=$1 AND pubkey=$2",
            )
            .bind(community.as_uuid())
            .bind(&subject)
            .bind(next.map(serde_json::to_value).transpose()?)
            .execute(tx.conn())
            .await?;
        }
        tx.commit().await?;
        metrics::counter!("buzz_directory_events_published_total")
            .increment(result.events.len() as u64);
        metrics::counter!("buzz_directory_events_deleted_total").increment(result.deleted);
        Ok(result)
    }

    /// Retryable bounded revocation sweep, including retained disconnects after their expiry.
    /// Durable disconnect pruning must retain records until this dependent projection is gone.
    pub async fn sweep_revoked_directory_profiles(&self) -> Result<u64> {
        // scope-lint: fleet: enumerate affected active communities; each mutation is separately admitted below
        let rows: Vec<(uuid::Uuid,String)> = sqlx::query_as("SELECT h.community_id,h.pubkey FROM nip_fi_directory_heads h JOIN communities c ON c.id=h.community_id
            WHERE c.deletion_state='active' AND c.deleted_at IS NULL AND h.event IS NOT NULL AND EXISTS(
                SELECT 1 FROM nip_fi_disconnects d WHERE d.mode='enforce' AND d.issuer=h.issuer AND d.target_pubkey=decode(h.pubkey,'hex')
                  AND (d.revoke_through IS NULL OR h.issued_at<=d.revoke_through::numeric*1000000000)
                  AND (EXTRACT(EPOCH FROM h.admitted_at)*1000000000<=d.recorded_at_secs::numeric*1000000000+d.recorded_at_nanos
                    OR EXTRACT(EPOCH FROM h.admitted_at)*1000000000<d.until_secs::numeric*1000000000+d.until_nanos)) ORDER BY h.community_id,h.pubkey LIMIT 100")
            .fetch_all(&self.pool).await?;
        let mut count = 0;
        for (id, subject) in rows {
            let community = CommunityId::from_uuid(id);
            let result: Result<u64> = async {
            let mut tx = crate::begin_community_write_transaction(
                &self.pool,
                community,
                crate::observability::WriterOperation::Maintenance,
            ).await?;
            sqlx::query("SET LOCAL lock_timeout='5s'")
                .execute(tx.conn())
                .await?;
            lock(&mut tx, &subject).await?;
            // Recheck after the subject lock: a later, permitted admission must survive.
            let old:Option<serde_json::Value>=sqlx::query_scalar("SELECT h.event FROM nip_fi_directory_heads h WHERE h.community_id=$1 AND h.pubkey=$2 AND h.event IS NOT NULL AND EXISTS(
                SELECT 1 FROM nip_fi_disconnects d WHERE d.mode='enforce' AND d.issuer=h.issuer AND d.target_pubkey=decode(h.pubkey,'hex')
                  AND (d.revoke_through IS NULL OR h.issued_at<=d.revoke_through::numeric*1000000000)
                  AND (EXTRACT(EPOCH FROM h.admitted_at)*1000000000<=d.recorded_at_secs::numeric*1000000000+d.recorded_at_nanos
                    OR EXTRACT(EPOCH FROM h.admitted_at)*1000000000<d.until_secs::numeric*1000000000+d.until_nanos))")
                .bind(id).bind(&subject).fetch_optional(tx.conn()).await?.flatten();
            let removed=u64::from(old.is_some());
            if let Some(old) = old {
                erase(&mut tx, &subject, Some(&parse_event(old)?)).await?;
                sqlx::query("UPDATE nip_fi_directory_heads h SET event=NULL,
                    revoked_through_admission=GREATEST(h.revoked_through_admission,(SELECT max(GREATEST(d.recorded_at_secs::numeric*1000000000+d.recorded_at_nanos,d.until_secs::numeric*1000000000+d.until_nanos-1))
                      FROM nip_fi_disconnects d WHERE d.mode='enforce' AND d.issuer=h.issuer AND d.target_pubkey=decode(h.pubkey,'hex')
                        AND (d.revoke_through IS NULL OR h.issued_at<=d.revoke_through::numeric*1000000000)))
                    WHERE h.community_id=$1 AND h.pubkey=$2").bind(id).bind(&subject).execute(tx.conn()).await?;
            }
            tx.commit().await?;
            Ok(removed)
            }.await;
            match result {
                Ok(removed) => count += removed,
                Err(error) if error.is_connection_unavailable() => {
                    tracing::warn!(error_kind=%error.kind(),"Directory sweep database unavailable; retained rows retry next tick");
                    break;
                }
                Err(error) => {
                    tracing::warn!(community_id=%id,error_kind=%error.kind(),"Directory sweep row failed; retained evidence will retry")
                }
            }
        }
        metrics::counter!("buzz_directory_events_deleted_total").increment(count);
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn event_shape_size_and_manager_pair() {
        let keys = Keys::generate();
        let subject = Keys::generate().public_key().to_hex();
        let mut fields = BTreeMap::from([
            ("title".into(), "Engineer".into()),
            ("manager".into(), "alice".into()),
            ("m".into(), subject.clone()),
        ]);
        let first = directory_event(&keys, &subject, &fields, None)
            .unwrap()
            .unwrap();
        assert_eq!(tag(&first, "d"), Some(subject.as_str()));
        assert!(tag(&first, "p").is_none());
        assert_eq!(first.kind, Kind::Custom(KIND_DIRECTORY_PROFILE as u16));
        assert!(first.content.is_empty());
        first.verify().unwrap();
        for i in 0..100 {
            fields.insert(format!("x-example-f{i}"), "é".repeat(128));
        }
        let event = directory_event(&keys, &subject, &fields, Some(&first))
            .unwrap()
            .unwrap();
        assert!(serde_json::to_vec(&event).unwrap().len() < 4096);
        assert!(event.created_at > first.created_at);
        assert!(event.tags.len() < fields.len());
    }
}

#[cfg(test)]
mod postgres_tests;
