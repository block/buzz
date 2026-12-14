//! NIP-IA identity archive request handler (kinds 9035–9036).
//!
//! These events are processed before storage: the request mutates the
//! `archived_identities` table and may emit relay-signed NIP-IA deltas and a
//! snapshot, then the ingest pipeline stores the request itself for audit.

use std::sync::Arc;

use nostr::{Event, PublicKey};
use tracing::{info, warn};

use buzz_core::kind::{KIND_IA_ARCHIVE_REQUEST, KIND_IA_UNARCHIVE_REQUEST, KIND_PROFILE};
use buzz_core::tenant::TenantContext;
use buzz_core::CommunityId;
use buzz_db::{EventQuery, Scope};

use crate::handlers::side_effects::{
    publish_nipia_archival_list, publish_nipia_archived, publish_nipia_unarchived,
    repair_nipia_archival_list,
};
use crate::state::AppState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConsentPath {
    SelfSigned,
    Owner,
    Admin,
}

impl ConsentPath {
    fn as_str(self) -> &'static str {
        match self {
            Self::SelfSigned => "self",
            Self::Owner => "owner",
            Self::Admin => "admin",
        }
    }
}

/// Validate and execute a NIP-IA archive/unarchive request.
pub async fn handle_identity_archive_event(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    event: &Event,
) -> Result<(), String> {
    let kind = event.kind.as_u16() as u32;
    let actor_hex = event.pubkey.to_hex();

    if kind != KIND_IA_ARCHIVE_REQUEST && kind != KIND_IA_UNARCHIVE_REQUEST {
        return Err(format!("unexpected identity archive kind: {kind}"));
    }

    enforce_freshness(event)?;
    require_single_protected_tag(event)?;

    let target_hex = extract_single_p_tag_hex(event)
        .ok_or_else(|| "missing or invalid p tag".to_string())?
        .to_ascii_lowercase();

    let replaced_by = extract_optional_replaced_by(event, &target_hex)?;
    if kind == KIND_IA_UNARCHIVE_REQUEST && replaced_by.is_some() {
        return Err("replaced-by is not valid on unarchive requests".to_string());
    }

    let reason = extract_tag_value(event, "reason");
    let consent_path =
        determine_consent_path(tenant.community(), state, event, &target_hex, &actor_hex).await?;
    let request_event_id = event.id.to_hex();

    let changed = if kind == KIND_IA_ARCHIVE_REQUEST {
        state
            .db
            .archive(
                Scope::Home(tenant.community()),
                &target_hex,
                consent_path.as_str(),
                &actor_hex,
                reason.as_deref(),
                replaced_by.as_deref(),
                &request_event_id,
            )
            .await
            .map_err(|e| format!("database error: {e}"))?
    } else {
        state
            .db
            .unarchive(Scope::Home(tenant.community()), &target_hex)
            .await
            .map_err(|e| format!("database error: {e}"))?
    };

    info!(
        actor = %actor_hex,
        target_pubkey = %target_hex,
        consent = consent_path.as_str(),
        changed,
        kind,
        "identity archive request processed"
    );

    if !changed {
        // A repeat request repairs a list that an earlier failed publish left
        // behind; it publishes nothing when the list is current.
        if let Err(e) = repair_nipia_archival_list(tenant, state).await {
            warn!(error = %e, "failed to repair NIP-IA archival list");
        }
        return Ok(());
    }

    let publish_delta = if kind == KIND_IA_ARCHIVE_REQUEST {
        publish_nipia_archived(
            tenant,
            state,
            &target_hex,
            consent_path.as_str(),
            &actor_hex,
            &request_event_id,
            &event.content,
            reason.as_deref(),
            replaced_by.as_deref(),
        )
        .await
    } else {
        publish_nipia_unarchived(
            tenant,
            state,
            &target_hex,
            consent_path.as_str(),
            &actor_hex,
            &request_event_id,
            &event.content,
            reason.as_deref(),
        )
        .await
    };

    if let Err(e) = publish_delta {
        warn!(error = %e, "failed to publish NIP-IA delta");
    }
    if let Err(e) = publish_nipia_archival_list(tenant, state).await {
        warn!(error = %e, "failed to publish NIP-IA archival list");
    }

    Ok(())
}

fn enforce_freshness(event: &Event) -> Result<(), String> {
    let event_ts = event.created_at.as_secs() as i64;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    if (event_ts - now).abs() > 120 {
        return Err(format!(
            "event timestamp out of range: created_at={event_ts}, now={now}, delta={}s (max ±120s)",
            event_ts - now
        ));
    }
    Ok(())
}

fn require_single_protected_tag(event: &Event) -> Result<(), String> {
    let count = event
        .tags
        .iter()
        .filter(|tag| tag.as_slice().first().map(|s| s.as_str()) == Some("-"))
        .count();
    if count != 1 {
        return Err(format!(
            "request must include exactly one NIP-70 protected event tag [\"-\"] (got {count})"
        ));
    }
    Ok(())
}

fn extract_single_p_tag_hex(event: &Event) -> Option<String> {
    let mut found = None;
    for tag in event.tags.iter() {
        let parts = tag.as_slice();
        if parts.first().map(|s| s.as_str()) != Some("p") {
            continue;
        }
        let val = parts.get(1)?.as_str();
        if val.len() != 64 || !val.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        if found.is_some() {
            return None;
        }
        found = Some(val.to_string());
    }
    found
}

fn extract_tag_value(event: &Event, name: &str) -> Option<String> {
    event.tags.iter().find_map(|tag| {
        let parts = tag.as_slice();
        if parts.first().map(|s| s.as_str()) == Some(name) {
            parts.get(1).map(|s| s.to_string())
        } else {
            None
        }
    })
}

fn extract_optional_replaced_by(event: &Event, target_hex: &str) -> Result<Option<String>, String> {
    let mut found = None;
    for tag in event.tags.iter() {
        let parts = tag.as_slice();
        if parts.first().map(|s| s.as_str()) != Some("replaced-by") {
            continue;
        }
        let val = parts
            .get(1)
            .ok_or_else(|| "invalid replaced-by tag".to_string())?
            .to_string();
        if val.len() != 64
            || !val.chars().all(|c| c.is_ascii_hexdigit())
            || val.to_ascii_lowercase() != val
        {
            return Err("invalid replaced-by pubkey".to_string());
        }
        if val == target_hex {
            return Err("replaced-by must differ from target".to_string());
        }
        if found.is_some() {
            return Err("multiple replaced-by tags".to_string());
        }
        found = Some(val);
    }
    Ok(found)
}

async fn determine_consent_path(
    community_id: CommunityId,
    state: &Arc<AppState>,
    event: &Event,
    target_hex: &str,
    actor_hex: &str,
) -> Result<ConsentPath, String> {
    if actor_hex == target_hex {
        return Ok(ConsentPath::SelfSigned);
    }

    let actor_member = state
        .db
        .get_relay_member(Scope::Home(community_id), actor_hex)
        .await
        .map_err(|e| format!("database error: {e}"))?;
    let actor_role = actor_member.as_ref().map(|m| m.role.as_str()).unwrap_or("");
    if actor_role == "owner" || actor_role == "admin" {
        return Ok(ConsentPath::Admin);
    }

    verify_owner_consent(community_id, state, event, target_hex, actor_hex).await?;
    Ok(ConsentPath::Owner)
}

async fn verify_owner_consent(
    community_id: CommunityId,
    state: &Arc<AppState>,
    event: &Event,
    target_hex: &str,
    actor_hex: &str,
) -> Result<(), String> {
    let request_auth = extract_single_auth_tag_json(event)?;
    let request_owner = verify_auth_tag_owner(&request_auth, target_hex)
        .map_err(|e| format!("invalid request auth tag: {e}"))?;
    if request_owner != actor_hex {
        return Err("request auth owner must equal request signer".to_string());
    }
    enforce_request_auth_time_bounds(&request_auth, event.created_at.as_secs())?;

    let target_pubkey =
        PublicKey::from_hex(target_hex).map_err(|e| format!("invalid target pubkey: {e}"))?;
    let target_author = target_pubkey.to_bytes().to_vec();
    let profile = state
        .db
        .query_events(
            Scope::Home(community_id),
            &EventQuery {
                kinds: Some(vec![KIND_PROFILE as i32]),
                authors: Some(vec![target_author]),
                limit: Some(1),
                global_only: true,
                ..EventQuery::for_community(community_id)
            },
        )
        .await
        .map_err(|e| format!("database error: {e}"))?
        .into_iter()
        .next()
        .ok_or_else(|| "target has no live kind:0 profile".to_string())?;

    if profile.event.pubkey.to_hex() != target_hex {
        return Err("live kind:0 author did not match target".to_string());
    }

    let live_auth = extract_single_auth_tag_json(&profile.event)?;
    let live_owner = verify_auth_tag_owner(&live_auth, target_hex)
        .map_err(|e| format!("invalid live kind:0 auth tag: {e}"))?;
    if live_owner != actor_hex {
        return Err("live kind:0 no longer attests to request signer".to_string());
    }

    Ok(())
}

fn extract_single_auth_tag_json(event: &Event) -> Result<String, String> {
    let mut found: Option<Vec<String>> = None;
    for tag in event.tags.iter() {
        let parts = tag.as_slice();
        if parts.first().map(|s| s.as_str()) != Some("auth") {
            continue;
        }
        if parts.len() != 4 {
            return Err("auth tag must have exactly four elements".to_string());
        }
        if found.is_some() {
            return Err("multiple auth tags".to_string());
        }
        found = Some(parts.iter().map(|s| s.to_string()).collect());
    }

    let parts = found.ok_or_else(|| "missing auth tag".to_string())?;
    serde_json::to_string(&parts).map_err(|e| format!("failed to encode auth tag: {e}"))
}

fn verify_auth_tag_owner(auth_tag_json: &str, target_hex: &str) -> Result<String, String> {
    let target_pubkey =
        PublicKey::from_hex(target_hex).map_err(|e| format!("invalid target pubkey: {e}"))?;
    buzz_sdk::nip_oa::verify_auth_tag(auth_tag_json, &target_pubkey)
        .map(|owner| owner.to_hex())
        .map_err(|e| e.to_string())
}

fn enforce_request_auth_time_bounds(auth_tag_json: &str, created_at: u64) -> Result<(), String> {
    let parts: Vec<String> =
        serde_json::from_str(auth_tag_json).map_err(|e| format!("invalid auth tag json: {e}"))?;
    let conditions = parts
        .get(2)
        .ok_or_else(|| "auth tag missing conditions".to_string())?;

    for clause in conditions.split('&').filter(|clause| !clause.is_empty()) {
        if let Some(bound) = clause.strip_prefix("created_at<") {
            let bound = bound
                .parse::<u64>()
                .map_err(|_| format!("invalid created_at< bound: {bound}"))?;
            if created_at >= bound {
                return Err(format!(
                    "request auth time bound not satisfied: created_at {created_at} >= {bound}"
                ));
            }
        } else if let Some(bound) = clause.strip_prefix("created_at>") {
            let bound = bound
                .parse::<u64>()
                .map_err(|_| format!("invalid created_at> bound: {bound}"))?;
            if created_at <= bound {
                return Err(format!(
                    "request auth time bound not satisfied: created_at {created_at} <= {bound}"
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Kind, Tag};

    fn make_test_event(kind: u16, tags: Vec<Vec<&'static str>>) -> Event {
        let keys = Keys::generate();
        let nostr_tags: Vec<Tag> = tags
            .into_iter()
            .map(|parts| Tag::parse(parts).expect("valid tag"))
            .collect();
        EventBuilder::new(Kind::Custom(kind), "")
            .tags(nostr_tags)
            .sign_with_keys(&keys)
            .expect("signing failed")
    }

    #[test]
    fn extract_single_p_tag_accepts_one_valid_tag() {
        let hex = "a".repeat(64);
        let event = make_test_event(
            9035,
            vec![vec!["p", Box::leak(hex.clone().into_boxed_str())]],
        );
        assert_eq!(extract_single_p_tag_hex(&event), Some(hex));
    }

    #[test]
    fn extract_single_p_tag_rejects_multiple_tags() {
        let event = make_test_event(
            9035,
            vec![
                vec![
                    "p",
                    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                ],
                vec![
                    "p",
                    "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                ],
            ],
        );
        assert_eq!(extract_single_p_tag_hex(&event), None);
    }

    #[test]
    fn require_single_protected_tag_rejects_missing_or_multiple() {
        let missing = make_test_event(9035, vec![]);
        assert!(require_single_protected_tag(&missing).is_err());

        let multiple = make_test_event(9035, vec![vec!["-"], vec!["-"]]);
        assert!(require_single_protected_tag(&multiple).is_err());
    }

    #[test]
    fn replaced_by_must_be_lowercase_hex_and_not_target() {
        let target = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let same = make_test_event(9035, vec![vec!["replaced-by", target]]);
        assert!(extract_optional_replaced_by(&same, target).is_err());

        let upper = make_test_event(
            9035,
            vec![vec![
                "replaced-by",
                "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB",
            ]],
        );
        assert!(extract_optional_replaced_by(&upper, target).is_err());
    }

    #[test]
    fn request_time_bounds_ignore_kind_clause() {
        let conditions = "kind=1&created_at>100&created_at<200";
        let auth = serde_json::json!(["auth", "a".repeat(64), conditions, "b".repeat(128)]);
        assert!(enforce_request_auth_time_bounds(&auth.to_string(), 150).is_ok());
        assert!(enforce_request_auth_time_bounds(&auth.to_string(), 100).is_err());
        assert!(enforce_request_auth_time_bounds(&auth.to_string(), 200).is_err());
    }

    async fn test_pool() -> Option<sqlx::PgPool> {
        let url = std::env::var("DATABASE_URL")
            .unwrap_or_else(|_| "postgres://buzz:buzz_dev@localhost:5432/buzz".into()); // sadscan:disable np.postgres.1 -- local test fixture
        sqlx::PgPool::connect(&url).await.ok()
    }

    async fn test_state(pool: sqlx::PgPool) -> Option<Arc<AppState>> {
        let db = buzz_db::Db::from_pool(pool.clone());
        let config = crate::config::Config::for_test(); // [FI-TRACE-ENV-RACE]
        let redis_pool = buzz_pubsub::redis_connection(&config.redis_url).ok()?;
        let pubsub = Arc::new(
            buzz_pubsub::PubSubManager::new(&config.redis_url, redis_pool.clone())
                .await
                .ok()?,
        );
        let audit = buzz_audit::AuditService::new(buzz_db::AuditLog::from_pool(pool.clone()));
        let auth = buzz_auth::AuthService::new(config.auth.clone());
        let search = buzz_search::SearchService::new(buzz_db::SearchStore::from_pool(pool.clone()));
        let workflow_engine = Arc::new(buzz_workflow::WorkflowEngine::new(
            db.clone(),
            buzz_workflow::WorkflowConfig::default(),
        ));
        let media_storage = buzz_media::MediaStorage::new(&config.media).ok()?;
        let (state, _audit_shutdown) = crate::state::AppState::new(
            config,
            db,
            redis_pool,
            audit,
            pubsub,
            auth,
            search,
            workflow_engine,
            Keys::generate(),
            media_storage,
        );
        Some(Arc::new(state))
    }

    fn auth_tag(owner_keys: &Keys, target_pubkey: &nostr::PublicKey) -> Tag {
        let tag_json = buzz_sdk::nip_oa::compute_auth_tag(owner_keys, target_pubkey, "")
            .expect("compute auth tag");
        buzz_sdk::nip_oa::parse_auth_tag(&tag_json).expect("parse auth tag")
    }

    fn profile_event(target_keys: &Keys, auth_tag: Tag, created_at: u64) -> Event {
        EventBuilder::new(Kind::Metadata, "{}")
            .tags([auth_tag])
            .custom_created_at(nostr::Timestamp::from(created_at))
            .sign_with_keys(target_keys)
            .expect("sign profile")
    }

    fn owner_archive_request(owner_keys: &Keys, target_hex: &str, auth_tag: Tag) -> Event {
        EventBuilder::new(Kind::Custom(KIND_IA_ARCHIVE_REQUEST as u16), "")
            .tags([
                Tag::parse(["-"]).expect("protected tag"),
                Tag::parse(["p", target_hex]).expect("p tag"),
                auth_tag,
            ])
            .sign_with_keys(owner_keys)
            .expect("sign archive request")
    }

    async fn seed_test_community(pool: &sqlx::PgPool) -> buzz_core::tenant::TenantContext {
        let id = uuid::Uuid::new_v4();
        let host = format!("ident-test-{}.example", id.simple());
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(id)
            .bind(&host)
            .execute(pool)
            .await
            .expect("insert test community");
        TenantContext::resolved(CommunityId::from_uuid(id), host)
    }

    mod postgres_tests {
        use super::*;

        #[tokio::test]
        #[ignore = "requires Postgres and Redis"]
        async fn archival_snapshot_advances_timestamp_for_rapid_state_replacement() {
            let Some(pool) = test_pool().await else {
                return;
            };
            if sqlx::query("SELECT 1 FROM archived_identities LIMIT 1")
                .execute(&pool)
                .await
                .is_err()
            {
                return;
            }
            let Some(state) = test_state(pool.clone()).await else {
                return;
            };
            let tenant = seed_test_community(&pool).await;
            let target_hex = Keys::generate().public_key().to_hex();
            let request_id = "a".repeat(64);

            state
                .db
                .archive(
                    Scope::Home(tenant.community()),
                    &target_hex,
                    "self",
                    &target_hex,
                    None,
                    None,
                    &request_id,
                )
                .await
                .expect("archive identity");
            publish_nipia_archival_list(&tenant, &state)
                .await
                .expect("publish archived snapshot");
            let archived_snapshot = state
                .db
                .query_events(
                    Scope::Home(tenant.community()),
                    &EventQuery {
                        kinds: Some(vec![buzz_core::kind::KIND_IA_ARCHIVED_LIST as i32]),
                        pubkey: Some(state.relay_keypair.public_key().to_bytes().to_vec()),
                        global_only: true,
                        limit: Some(1),
                        ..EventQuery::for_community(tenant.community())
                    },
                )
                .await
                .expect("query archived snapshot")
                .into_iter()
                .next()
                .expect("archived snapshot exists");

            state
                .db
                .unarchive(Scope::Home(tenant.community()), &target_hex)
                .await
                .expect("unarchive identity");
            publish_nipia_archival_list(&tenant, &state)
                .await
                .expect("publish unarchived snapshot");
            let final_snapshot = state
                .db
                .query_events(
                    Scope::Home(tenant.community()),
                    &EventQuery {
                        kinds: Some(vec![buzz_core::kind::KIND_IA_ARCHIVED_LIST as i32]),
                        pubkey: Some(state.relay_keypair.public_key().to_bytes().to_vec()),
                        global_only: true,
                        limit: Some(1),
                        ..EventQuery::for_community(tenant.community())
                    },
                )
                .await
                .expect("query final snapshot")
                .into_iter()
                .next()
                .expect("final snapshot exists");

            assert!(
                final_snapshot.event.created_at > archived_snapshot.event.created_at,
                "replacement snapshots must not rely on random same-second event-id ordering"
            );
            assert!(
                !final_snapshot.event.tags.iter().any(|tag| {
                    let fields = tag.as_slice();
                    fields.first().map(String::as_str) == Some("p")
                        && fields.get(1).map(String::as_str) == Some(target_hex.as_str())
                }),
                "final snapshot must reflect the canonical empty archive set"
            );
        }

        /// Carl review 4954871389 test (b): a stale (pre-unarchive) publisher whose
        /// canonical read predates the unarchive must not strand `target` in the
        /// authoritative 13535. Deterministic via the `publish_test_hooks` barrier:
        /// the stale publisher is held right after it reads `{target}`; the
        /// unarchive and the compliant `{}` publish then run; only then is the stale
        /// publisher released to attempt its write. Its post-insert
        /// `snapshot_is_current` drift check sees canonical `{}` ≠ its `{target}`
        /// snapshot, so it rebuilds and converges. RED-on-revert: replace that guard
        /// with `let snapshot_is_current = true;` and the released stale publisher
        /// commits `{target}` last, stranding the unarchived identity.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        #[ignore = "requires Postgres and Redis"]
        async fn concurrent_archival_publishers_converge_on_canonical_state() {
            let Some(pool) = test_pool().await else {
                return;
            };
            if sqlx::query("SELECT 1 FROM archived_identities LIMIT 1")
                .execute(&pool)
                .await
                .is_err()
            {
                return;
            }
            let Some(state) = test_state(pool.clone()).await else {
                return;
            };
            let tenant = seed_test_community(&pool).await;
            let target_hex = Keys::generate().public_key().to_hex();
            let request_id = "b".repeat(64);

            // canonical -> {target}
            state
                .db
                .archive(
                    Scope::Home(tenant.community()),
                    &target_hex,
                    "self",
                    &target_hex,
                    None,
                    None,
                    &request_id,
                )
                .await
                .expect("archive identity");

            // Arm the barrier, then spawn the stale publisher. It reads the
            // `{target}` view, reaches the hook, and blocks until released.
            let (reached_hook, release) =
                crate::handlers::side_effects::publish_test_hooks::arm(tenant.community());
            let stale_tenant = tenant.clone();
            let stale_state = state.clone();
            let stale_publisher = tokio::spawn(async move {
                publish_nipia_archival_list(&stale_tenant, &stale_state).await
            });
            // Deterministically wait until the stale publisher has read `{target}`.
            reached_hook
                .await
                .expect("stale publisher reached the post-list_archived hook");

            // canonical -> {} while the stale publisher holds its `{target}` view.
            state
                .db
                .unarchive(Scope::Home(tenant.community()), &target_hex)
                .await
                .expect("unarchive identity");
            // Production publishes after every archive-state mutation; do the same.
            publish_nipia_archival_list(&tenant, &state)
                .await
                .expect("publish after unarchive");

            // Release the stale publisher: it must detect drift and converge on `{}`.
            release.notify_one();
            stale_publisher
                .await
                .expect("join stale publisher")
                .expect("stale publisher converges without error");

            let final_snapshot = state
                .db
                .query_events(
                    Scope::Home(tenant.community()),
                    &EventQuery {
                        kinds: Some(vec![buzz_core::kind::KIND_IA_ARCHIVED_LIST as i32]),
                        pubkey: Some(state.relay_keypair.public_key().to_bytes().to_vec()),
                        global_only: true,
                        limit: Some(1),
                        ..EventQuery::for_community(tenant.community())
                    },
                )
                .await
                .expect("query final snapshot")
                .into_iter()
                .next()
                .expect("final snapshot exists");

            assert!(
                !final_snapshot.event.tags.iter().any(|tag| {
                    let fields = tag.as_slice();
                    fields.first().map(String::as_str) == Some("p")
                        && fields.get(1).map(String::as_str) == Some(target_hex.as_str())
                }),
                "a stale publisher must converge on the canonical empty set, never \
                 strand the unarchived identity in the authoritative 13535"
            );
        }

        /// The snapshot carries each replacement, so a publisher that read the
        /// archive before a replacement was added must not leave its older list as
        /// the newest one. Same barrier as the test above. RED-on-revert: compare
        /// only the archived pubkeys in `snapshot_is_current`, and the released
        /// publisher's list without the replacement stays newest.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        #[ignore = "requires Postgres and Redis"]
        async fn concurrent_archival_publishers_converge_on_an_added_replacement() {
            // Ignored, so it runs only where Postgres and Redis are provided: a
            // missing one is a failure, never a silent pass.
            let pool = test_pool().await.expect("Postgres for an ignored test");
            let state = test_state(pool.clone())
                .await
                .expect("Redis for an ignored test");
            let tenant = seed_test_community(&pool).await;
            let target_hex = Keys::generate().public_key().to_hex();
            let successor_hex = Keys::generate().public_key().to_hex();
            let archive = |replaced_by: Option<String>, request: &'static str| {
                let state = state.clone();
                let community = tenant.community();
                let target_hex = target_hex.clone();
                async move {
                    state
                        .db
                        .archive(
                            Scope::Home(community),
                            &target_hex,
                            "self",
                            &target_hex,
                            None,
                            replaced_by.as_deref(),
                            &request.repeat(64),
                        )
                        .await
                        .expect("archive identity")
                }
            };
            assert!(archive(None, "b").await);

            let (reached_hook, release) =
                crate::handlers::side_effects::publish_test_hooks::arm(tenant.community());
            let stale_tenant = tenant.clone();
            let stale_state = state.clone();
            let stale_publisher = tokio::spawn(async move {
                publish_nipia_archival_list(&stale_tenant, &stale_state).await
            });
            reached_hook
                .await
                .expect("stale publisher reached the post-list_archived hook");

            assert!(archive(Some(successor_hex.clone()), "c").await);
            publish_nipia_archival_list(&tenant, &state)
                .await
                .expect("publish after the added replacement");

            release.notify_one();
            stale_publisher
                .await
                .expect("join stale publisher")
                .expect("stale publisher converges without error");

            let final_snapshot = state
                .db
                .query_events(
                    Scope::Home(tenant.community()),
                    &EventQuery {
                        kinds: Some(vec![buzz_core::kind::KIND_IA_ARCHIVED_LIST as i32]),
                        pubkey: Some(state.relay_keypair.public_key().to_bytes().to_vec()),
                        global_only: true,
                        limit: Some(1),
                        ..EventQuery::for_community(tenant.community())
                    },
                )
                .await
                .expect("query final snapshot")
                .into_iter()
                .next()
                .expect("final snapshot exists");
            let listed: Vec<Vec<String>> = final_snapshot
                .event
                .tags
                .iter()
                .map(|tag| tag.as_slice().to_vec())
                .filter(|fields| fields.first().map(String::as_str) == Some("p"))
                .collect();
            assert_eq!(
                listed,
                vec![vec![
                    "p".to_string(),
                    target_hex.clone(),
                    successor_hex.clone()
                ]],
                "the newest snapshot must carry the replacement added during the race"
            );
        }

        /// A replacement can commit while its list publish fails. A repeat
        /// request then changes nothing, so it must repair the list itself.
        /// RED-on-revert: drop the repair call in the unchanged branch, and the
        /// newest list never names the replacement.
        #[tokio::test]
        #[ignore = "requires Postgres and Redis"]
        async fn repeat_request_repairs_a_list_left_behind_by_a_failed_publish() {
            let pool = test_pool().await.expect("Postgres for an ignored test");
            let state = test_state(pool.clone())
                .await
                .expect("Redis for an ignored test");
            let tenant = seed_test_community(&pool).await;
            let old_keys = Keys::generate();
            let old_hex = old_keys.public_key().to_hex();
            let successor_hex = Keys::generate().public_key().to_hex();
            let request = |replaced_by: Option<&str>| {
                let mut tags = vec![
                    Tag::parse(["-"]).expect("protected tag"),
                    Tag::parse(["p", old_hex.as_str()]).expect("p tag"),
                ];
                if let Some(successor) = replaced_by {
                    tags.push(Tag::parse(["replaced-by", successor]).expect("replaced-by tag"));
                }
                EventBuilder::new(Kind::Custom(KIND_IA_ARCHIVE_REQUEST as u16), "")
                    .tags(tags)
                    .allow_self_tagging()
                    .sign_with_keys(&old_keys)
                    .expect("sign archive request")
            };
            let snapshot = || async {
                state
                    .db
                    .query_events(
                        Scope::Home(tenant.community()),
                        &EventQuery {
                            kinds: Some(vec![buzz_core::kind::KIND_IA_ARCHIVED_LIST as i32]),
                            pubkey: Some(state.relay_keypair.public_key().to_bytes().to_vec()),
                            global_only: true,
                            limit: Some(1),
                            ..EventQuery::for_community(tenant.community())
                        },
                    )
                    .await
                    .expect("query snapshot")
                    .into_iter()
                    .next()
                    .expect("snapshot exists")
                    .event
            };
            let deltas = || async {
                state
                    .db
                    .query_events(
                        Scope::Home(tenant.community()),
                        &EventQuery {
                            kinds: Some(vec![buzz_core::kind::KIND_IA_ARCHIVED as i32]),
                            pubkey: Some(state.relay_keypair.public_key().to_bytes().to_vec()),
                            global_only: true,
                            ..EventQuery::for_community(tenant.community())
                        },
                    )
                    .await
                    .expect("query archive deltas")
                    .len()
            };
            let with_replacement = ["p".to_string(), old_hex.clone(), successor_hex.clone()];

            handle_identity_archive_event(&tenant, &state, &request(None))
                .await
                .expect("self archive accepted");
            assert_eq!(deltas().await, 1);
            // The replacement commits, and its publish never happens.
            assert!(state
                .db
                .archive(
                    Scope::Home(tenant.community()),
                    &old_hex,
                    "self",
                    &old_hex,
                    None,
                    Some(successor_hex.as_str()),
                    &"b".repeat(64),
                )
                .await
                .expect("commit replacement"));
            assert!(!snapshot()
                .await
                .tags
                .iter()
                .any(|tag| tag.as_slice() == with_replacement));

            handle_identity_archive_event(&tenant, &state, &request(Some(successor_hex.as_str())))
                .await
                .expect("repeat request accepted");
            let repaired = snapshot().await;
            assert!(
                repaired
                    .tags
                    .iter()
                    .any(|tag| tag.as_slice() == with_replacement),
                "the repeat request repairs the list"
            );

            // A current list is left alone, and repairs publish no delta.
            handle_identity_archive_event(&tenant, &state, &request(Some(successor_hex.as_str())))
                .await
                .expect("second repeat accepted");
            assert_eq!(snapshot().await.id, repaired.id);
            assert_eq!(deltas().await, 1);
        }

        #[tokio::test]
        #[ignore = "requires Postgres and Redis"]
        async fn rotated_archive_publishes_replacement_once_successor_exists() {
            // Ignored, so it runs only where Postgres and Redis are provided: a
            // missing one is a failure, never a silent pass.
            let pool = test_pool().await.expect("Postgres for an ignored test");
            let state = test_state(pool.clone())
                .await
                .expect("Redis for an ignored test");
            let tenant = seed_test_community(&pool).await;
            let old_keys = Keys::generate();
            let old_hex = old_keys.public_key().to_hex();
            let successor_hex = Keys::generate().public_key().to_hex();
            let request = |replaced_by: Option<&str>| {
                let mut tags = vec![
                    Tag::parse(["-"]).expect("protected tag"),
                    Tag::parse(["p", old_hex.as_str()]).expect("p tag"),
                    Tag::parse(["reason", "rotated"]).expect("reason tag"),
                ];
                if let Some(successor) = replaced_by {
                    tags.push(Tag::parse(["replaced-by", successor]).expect("replaced-by tag"));
                }
                EventBuilder::new(Kind::Custom(KIND_IA_ARCHIVE_REQUEST as u16), "")
                    .tags(tags)
                    .allow_self_tagging()
                    .sign_with_keys(&old_keys)
                    .expect("sign archive request")
            };
            let deltas = || async {
                state
                    .db
                    .query_events(
                        Scope::Home(tenant.community()),
                        &EventQuery {
                            kinds: Some(vec![buzz_core::kind::KIND_IA_ARCHIVED as i32]),
                            pubkey: Some(state.relay_keypair.public_key().to_bytes().to_vec()),
                            global_only: true,
                            ..EventQuery::for_community(tenant.community())
                        },
                    )
                    .await
                    .expect("query archive deltas")
            };
            let replacement = |event: &Event| {
                event.tags.iter().find_map(|tag| {
                    let fields = tag.as_slice();
                    (fields.first().map(String::as_str) == Some("replaced-by"))
                        .then(|| fields.get(1).cloned())
                        .flatten()
                })
            };

            for replaced_by in [
                None,
                None,
                Some(successor_hex.as_str()),
                Some(successor_hex.as_str()),
            ] {
                handle_identity_archive_event(&tenant, &state, &request(replaced_by))
                    .await
                    .expect("self archive accepted");
            }

            let published = deltas().await;
            assert_eq!(
                published.len(),
                2,
                "one delta for the archive and one for the added replacement; repeats publish nothing"
            );
            let mut replacements: Vec<_> =
                published.iter().map(|e| replacement(&e.event)).collect();
            replacements.sort();
            assert_eq!(replacements, vec![None, Some(successor_hex.clone())]);
            let row = state
                .db
                .list_archived(Scope::Home(tenant.community()))
                .await
                .expect("list archived")
                .into_iter()
                .find(|row| row.pubkey == old_hex)
                .expect("archived row");
            assert_eq!(row.replaced_by.as_deref(), Some(successor_hex.as_str()));

            // The snapshot carries the replacement next to the archived key.
            let snapshot = state
                .db
                .query_events(
                    Scope::Home(tenant.community()),
                    &EventQuery {
                        kinds: Some(vec![buzz_core::kind::KIND_IA_ARCHIVED_LIST as i32]),
                        pubkey: Some(state.relay_keypair.public_key().to_bytes().to_vec()),
                        global_only: true,
                        limit: Some(1),
                        ..EventQuery::for_community(tenant.community())
                    },
                )
                .await
                .expect("query snapshot")
                .into_iter()
                .next()
                .expect("snapshot exists");
            assert!(
                snapshot.event.tags.iter().any(|tag| tag.as_slice()
                    == ["p".to_string(), old_hex.clone(), successor_hex.clone()]),
                "snapshot lists the archived key with its replacement"
            );
        }

        /// NIP-IA: every snapshot's `created_at` is strictly past the previous
        /// one's, even when publishers race on one head. Concurrent publishers
        /// each read the head behind the replacement lock. The head is first
        /// pinned an hour ahead, so each snapshot is stamped exactly one second
        /// past the one it replaces. A superseded kind:13535 is deleted, so the
        /// coordinate stores one row, 16 seconds past the pinned one only if
        /// each of the 16 publishers stored exactly one snapshot one second
        /// later. RED-on-revert: with the head read before the lock, publishers
        /// keep tying on head + 1, so a same-second replacement leaves the row
        /// short of + 16 s, or a publisher exhausts its replacement attempts.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        #[ignore = "requires Postgres and Redis"]
        async fn concurrent_archival_publishers_stamp_strictly_increasing_snapshots() {
            // Ignored, so it runs only where Postgres and Redis are provided: a
            // missing one is a failure, never a silent pass.
            let pool = test_pool().await.expect("Postgres for an ignored test");
            let state = test_state(pool.clone())
                .await
                .expect("Redis for an ignored test");
            let tenant = seed_test_community(&pool).await;
            let pinned = EventBuilder::new(
                Kind::Custom(buzz_core::kind::KIND_IA_ARCHIVED_LIST as u16),
                "",
            )
            .tags([Tag::parse(["-"]).expect("'-' tag")])
            .custom_created_at(nostr::Timestamp::from(
                nostr::Timestamp::now().as_secs() + 3600,
            ))
            .sign_with_keys(&state.relay_keypair)
            .expect("sign pinned kind:13535");
            assert!(
                state
                    .db
                    .replace_addressable_event(Scope::Home(tenant.community()), &pinned)
                    .await
                    .expect("store pinned kind:13535")
                    .1
            );
            let pinned_at = chrono::DateTime::from_timestamp(pinned.created_at.as_secs() as i64, 0)
                .expect("pinned created_at");

            let publishers: Vec<_> = (0..16)
                .map(|_| {
                    let tenant = tenant.clone();
                    let state = state.clone();
                    tokio::spawn(async move { publish_nipia_archival_list(&tenant, &state).await })
                })
                .collect();
            for publisher in publishers {
                publisher
                    .await
                    .expect("join publisher")
                    .expect("publisher succeeds");
            }

            // Every stored row of the coordinate, retired rows included.
            let stamps: Vec<chrono::DateTime<chrono::Utc>> = sqlx::query_scalar(
                "SELECT created_at FROM events WHERE community_id = $1 AND kind = $2 \
                 AND pubkey = $3 ORDER BY created_at",
            )
            .bind(tenant.community().as_uuid())
            .bind(buzz_core::kind::KIND_IA_ARCHIVED_LIST as i32)
            .bind(state.relay_keypair.public_key().to_bytes().as_slice())
            .fetch_all(&pool)
            .await
            .expect("read stored snapshots");
            assert_eq!(
                stamps,
                [pinned_at + chrono::Duration::seconds(16)],
                "each publisher stores one snapshot one second past the head it \
                 replaces, and deletes that head"
            );
        }

        #[tokio::test]
        #[ignore = "requires Postgres and Redis"]
        async fn owner_archive_rejects_stale_request_after_live_kind0_owner_flip() {
            let Some(pool) = test_pool().await else {
                return;
            };
            if sqlx::query("SELECT 1 FROM archived_identities LIMIT 1")
                .execute(&pool)
                .await
                .is_err()
            {
                return;
            }
            let Some(state) = test_state(pool.clone()).await else {
                return;
            };
            let tenant = seed_test_community(&pool).await;

            let owner_keys = Keys::generate();
            let other_owner_keys = Keys::generate();
            let target_keys = Keys::generate();
            let target_pubkey = target_keys.public_key();
            let target_hex = target_pubkey.to_hex();
            let now = nostr::Timestamp::now().as_secs();

            let live_profile =
                profile_event(&target_keys, auth_tag(&owner_keys, &target_pubkey), now);
            state
                .db
                .replace_addressable_event(Scope::Home(tenant.community()), &live_profile)
                .await
                .expect("insert initial target kind:0");

            let request_auth = auth_tag(&owner_keys, &target_pubkey);
            let archive_request =
                owner_archive_request(&owner_keys, &target_hex, request_auth.clone());
            handle_identity_archive_event(&tenant, &state, &archive_request)
                .await
                .expect("owner archive accepted while live kind:0 attests owner");
            assert!(
                state
                    .db
                    .is_archived(Scope::Home(tenant.community()), &target_hex)
                    .await
                    .expect("is_archived"),
                "first owner archive should mutate archive state"
            );

            let revoked_profile = profile_event(
                &target_keys,
                auth_tag(&other_owner_keys, &target_pubkey),
                now + 1,
            );
            state
                .db
                .replace_addressable_event(Scope::Home(tenant.community()), &revoked_profile)
                .await
                .expect("replace target kind:0");

            let stale_request = owner_archive_request(&owner_keys, &target_hex, request_auth);
            let err = handle_identity_archive_event(&tenant, &state, &stale_request)
                .await
                .expect_err("stale owner request must be rejected after live kind:0 owner flip");
            assert!(
                err.contains("live kind:0 no longer attests"),
                "unexpected error: {err}"
            );
        }
    }
}
