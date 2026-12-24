//! NIP-KR. A receipt requires every configured slot to drain the target key.
use super::ingest::{HttpAuthMethod, IngestAuth, IngestError, IngestResult};
use crate::{config::ConfigError, state::AppState};
use buzz_audit::{AuditAction, AuditService, NewAuditEntry};
use buzz_core::TenantContext;
use buzz_db::{
    agent_key_revocation::{self as store, Decision},
    relay_members::MembershipWrite,
    DbError, Scope, WriteScope,
};
use nostr::{Event, PublicKey};
use std::{sync::Arc, time::Duration};

/// A fixed fleet. Operators must fence the previous occupant of a slot
/// before starting its replacement. A timeout never removes a slot.
#[derive(Debug, Clone)]
pub struct Fleet {
    slot: String,
    roster: Vec<String>,
    pub(crate) accept: bool,
}

impl Fleet {
    pub(crate) fn parse(slot: &str, list: &str, accept: bool) -> Result<Option<Self>, ConfigError> {
        if !accept && slot.is_empty() && list.is_empty() {
            return Ok(None);
        }
        let mut roster: Vec<_> = list.split(',').map(str::to_owned).collect();
        roster.sort();
        if roster.len() > 256
            || !roster.iter().any(|id| id == slot)
            || roster.windows(2).any(|pair| pair[0] == pair[1])
            || roster.iter().any(|id| {
                id.is_empty()
                    || id.len() > 64
                    || !id
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
            })
        {
            return Err(ConfigError::InvalidValue(
                "key revocation requires a unique local slot in a complete roster".into(),
            ));
        }
        Ok(Some(Self {
            slot: slot.into(),
            roster,
            accept,
        }))
    }
}

fn parse<'a>(
    event: &'a Event,
    tenant: &TenantContext,
) -> Result<(PublicKey, &'a str), IngestError> {
    let invalid = || IngestError::Rejected("invalid: malformed agent key revocation".into());
    let mut target = None;
    let mut audience = None;
    let mut reason = None;
    if !event.content.is_empty() || !(2..=3).contains(&event.tags.len()) {
        return Err(invalid());
    }
    for tag in event.tags.iter() {
        let [name, value] = tag.as_slice() else {
            return Err(invalid());
        };
        match name.as_str() {
            "p" if target.is_none() => {
                let key = PublicKey::from_hex(value).map_err(|_| invalid())?;
                if key == event.pubkey || key.to_hex() != *value || key.xonly().is_err() {
                    return Err(invalid());
                }
                target = Some(key);
            }
            "aud" if audience.is_none() => audience = Some(value.as_str()),
            "reason" if reason.is_none() && matches!(value.as_str(), "retired" | "compromised") => {
                reason = Some(value.as_str())
            }
            _ => return Err(invalid()),
        }
    }
    if audience != Some(tenant.host()) || tenant.host().is_empty() {
        return Err(IngestError::Rejected(
            "invalid: community audience mismatch".into(),
        ));
    }
    Ok((target.ok_or_else(invalid)?, reason.unwrap_or("compromised")))
}

fn failure(error: DbError) -> IngestError {
    match error {
        DbError::AccessDenied(reason) => IngestError::AuthFailed(reason),
        DbError::InvalidData(reason) => IngestError::Rejected(reason),
        other => {
            tracing::error!(%other, "agent revocation storage failure");
            IngestError::Internal("error: revocation unavailable".into())
        }
    }
}

async fn commit(
    state: &AppState,
    tenant: &TenantContext,
    event: &Event,
    fleet: &Fleet,
) -> Result<MembershipWrite<Decision>, IngestError> {
    let (key, reason) = parse(event, tenant)?;
    let community = tenant.community();
    let mut tx = state
        .db
        .begin_event_write_transaction(WriteScope::Community(community))
        .await
        .map_err(failure)?;
    let (decision, inserted) = store::record(
        &mut tx,
        event,
        key.as_bytes(),
        reason,
        &fleet.roster,
        &state.relay_keypair,
    )
    .await
    .map_err(failure)?;
    if inserted {
        AuditService::log_in_transaction(
            &mut tx,
            NewAuditEntry {
                community_id: community,
                action: AuditAction::AgentKeyRevoked,
                actor_pubkey: Some(event.pubkey.to_bytes().to_vec()),
                object_id: Some(event.id.to_hex()),
                detail: serde_json::json!({"agent":key.to_hex(),"reason":reason}),
            },
        )
        .await
        .map_err(|error| {
            tracing::error!(%error, "agent revocation audit failed");
            IngestError::Internal("error: revocation unavailable".into())
        })?;
    }
    tx.commit().await.map_err(failure)?;
    Ok(decision)
}

pub(super) async fn ingest(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    event: &Event,
    auth: &IngestAuth,
) -> Result<IngestResult, IngestError> {
    let Some(fleet) = state
        .config
        .key_revocation
        .as_ref()
        .filter(|fleet| fleet.accept)
    else {
        return Err(IngestError::Rejected(
            "restricted: key revocation disabled".into(),
        ));
    };
    if auth.channel_ids().is_some()
        || matches!(
            auth,
            IngestAuth::Scheduled { .. }
                | IngestAuth::Http {
                    auth_method: HttpAuthMethod::DevPubkey,
                    ..
                }
        )
        || matches!(
            auth.issuer(),
            Some(buzz_auth::ActorClass::Agent | buzz_auth::ActorClass::Client)
        )
    {
        return Err(IngestError::AuthFailed(
            "restricted: authenticated owner required".into(),
        ));
    }
    let MembershipWrite {
        outcome: decision,
        snapshot,
    } = commit(state, tenant, event, fleet).await?;
    let id = hex::encode(&decision.id);
    // Redis is a wake-up optimization. It supplies no evidence for the receipt.
    state.invalidate_restrictions(tenant);
    state.disconnect_pubkey_clusterwide(tenant, &decision.agent, &id, "blocked: agent key revoked");
    // The signed list is durable. A slow subscriber must never delay
    // enforcement, and a receipt timeout must not cancel live delivery.
    if snapshot.is_some() {
        let (state, tenant) = (state.clone(), tenant.clone());
        tokio::spawn(async move {
            super::side_effects::fan_out_nip43_membership_list(&tenant, &state, snapshot).await;
        });
    }
    let barrier = async {
        apply(state, fleet, &decision).await?;
        while !state.db.key_revocation_confirmed(&decision).await? {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Ok::<(), DbError>(())
    };
    tokio::time::timeout(Duration::from_secs(4), barrier)
        .await
        .map_err(|_| IngestError::Rejected("error: replica enforcement incomplete, retry".into()))?
        .map_err(failure)?;
    Ok(IngestResult {
        event_id: event.id.to_hex(),
        accepted: true,
        message: format!("revoked:{id}"),
    })
}

async fn apply(state: &AppState, fleet: &Fleet, decision: &Decision) -> Result<(), DbError> {
    let community = decision.community;
    // Socket admission registers first, then rechecks the primary. Both
    // registries keep the entry until the writer has stopped. Retry a busy
    // socket on the next sweep without blocking other decisions.
    let remaining = state.disconnect_pubkey_local(
        community,
        &decision.agent,
        &hex::encode(&decision.id),
        "blocked: agent key revoked",
        false,
    );
    // Even a misconfigured slot must end live access. It cannot vote.
    // Skip cache churn and an impossible write on each polling pass.
    if !decision.roster_matches {
        return Ok(());
    }
    state.invalidate_restrictions_local(community);
    state.notify_scheduled_send_wake();
    if remaining != 0 {
        return Ok(());
    }
    let mut tx = state
        .db
        .begin_event_write_transaction(WriteScope::Community(community))
        .await?;
    store::acknowledge(&mut tx, decision, &fleet.slot, &fleet.roster).await?;
    tx.commit().await
}

async fn sweep(
    state: &AppState,
    fleet: &Fleet,
    cursor: &mut Option<(uuid::Uuid, i64)>,
) -> Result<(), DbError> {
    let page = state
        .db
        .pending_key_revocations(Scope::Fleet, &fleet.slot, &fleet.roster, *cursor)
        .await?;
    // A busy socket must not starve the next page. Wrap to retry any gaps.
    *cursor = page
        .last()
        .map(|last| (*last.community.as_uuid(), last.epoch));
    let mut result = Ok(());
    for decision in page {
        if let Err(error) = apply(state, fleet, &decision).await {
            result = Err(error);
        }
    }
    result
}

const POLL_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Default)]
struct Poll {
    cursor: Option<(uuid::Uuid, i64)>,
    delay: Duration,
    failed_in_pass: bool,
}

impl Poll {
    async fn tick(&mut self, state: &AppState, fleet: &Fleet) -> Duration {
        if let Err(error) = sweep(state, fleet, &mut self.cursor).await {
            tracing::warn!(%error, "key revocation poll or acknowledgement failed");
            self.failed_in_pass = true;
            self.delay = (self.delay.max(POLL_INTERVAL) * 2).min(Duration::from_secs(8));
        }
        // A wrap alone says nothing about a failed write on an earlier page.
        // Reset the interval only after a complete pass without an error.
        if self.cursor.is_none() && !std::mem::take(&mut self.failed_in_pass) {
            self.delay = POLL_INTERVAL;
        }
        self.delay.max(POLL_INTERVAL)
    }
}

/// Resume pending decisions on startup and recover lost notifications.
/// Keep this worker running when intake is disabled.
pub async fn run(state: Arc<AppState>) {
    let Some(fleet) = state.config.key_revocation.as_ref() else {
        return;
    };
    let mut poll = Poll::default();
    let mut delay = POLL_INTERVAL.mul_f64(rand::random::<f64>());
    loop {
        tokio::select! {
            _ = state.community_revalidator_cancel.cancelled() => return,
            _ = tokio::time::sleep(delay) => {}
        }
        delay = poll.tick(&state, fleet).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Kind, Tag};

    #[test]
    fn roster_requires_explicit_exclusive_slots() {
        assert!(Fleet::parse("", "", false).unwrap().is_none());
        for (slot, list) in [
            ("", ""),
            ("a", "b"),
            ("a", "a,a"),
            ("a", "a,"),
            ("a", "a, b"),
        ] {
            assert!(Fleet::parse(slot, list, true).is_err());
        }
        let fleet = Fleet::parse("b", "b,a", false).unwrap().unwrap();
        assert!(!fleet.accept);
        assert_eq!(fleet.roster, ["a", "b"]);
    }

    #[test]
    fn signed_shape_is_unambiguous() {
        let tenant = TenantContext::resolved(
            buzz_core::CommunityId::from_uuid(uuid::Uuid::new_v4()),
            "chat.example",
        );
        let owner = Keys::generate();
        let agent = Keys::generate().public_key().to_hex();
        let sign = |tags: Vec<Vec<&str>>, content: &str| {
            EventBuilder::new(Kind::Custom(4612), content)
                .tags(tags.into_iter().map(|t| Tag::parse(t).unwrap()))
                .sign_with_keys(&owner)
                .unwrap()
        };
        let valid = vec![vec!["p", agent.as_str()], vec!["aud", tenant.host()]];
        assert_eq!(
            parse(&sign(valid.clone(), ""), &tenant).unwrap().1,
            "compromised"
        );
        assert!(parse(&sign(valid.clone(), "x"), &tenant).is_err());
        for tag in [
            vec!["expiration", "1"],
            vec!["p", &agent],
            vec!["aud", tenant.host()],
            vec!["reason", "unknown"],
            vec!["reason", "retired", "extra"],
        ] {
            let mut tags = valid.clone();
            tags.push(tag);
            assert!(parse(&sign(tags, ""), &tenant).is_err());
        }
        for key in [
            agent.to_uppercase(),
            owner.public_key().to_hex(),
            "00".repeat(32),
        ] {
            assert!(parse(&sign(vec![vec!["p", &key], valid[1].clone()], ""), &tenant).is_err());
        }
        assert!(parse(&sign(vec![valid[0].clone()], ""), &tenant).is_err());
    }
}

#[cfg(test)]
mod postgres_tests {
    use super::*;
    use crate::handlers::{
        group_state_postgres_tests::{community, http_auth, req_event_ids, state},
        ingest::ingest_event,
    };
    use nostr::{EventBuilder, Keys, Kind, Tag};
    use serde_json::json;

    fn sign(owner: &Keys, agent: &Keys, host: &str, reason: &str) -> Event {
        EventBuilder::new(Kind::Custom(4612), "")
            .tags([
                Tag::parse(["p", &agent.public_key().to_hex()]).unwrap(),
                Tag::parse(["aud", host]).unwrap(),
                Tag::parse(["reason", reason]).unwrap(),
            ])
            .sign_with_keys(owner)
            .unwrap()
    }

    fn auth(owner: &Keys) -> IngestAuth {
        let mut auth = http_auth(owner);
        if let IngestAuth::Http { scopes, .. } = &mut auth {
            scopes.push(buzz_auth::Scope::UsersWrite);
        }
        auth
    }

    async fn setup() -> (Arc<AppState>, TenantContext, Keys, Keys) {
        let mut relay = (*state().await).clone();
        Arc::make_mut(&mut relay.config).key_revocation = Fleet::parse("a", "a", true).unwrap();
        let state = Arc::new(relay);
        let tenant = community(&state, "key-test").await;
        let owner = Keys::generate();
        let agent = Keys::generate();
        for (key, role) in [(&owner, "owner"), (&agent, "member")] {
            let _ = state
                .db
                .add_relay_member(
                    Scope::Home(tenant.community()),
                    &key.public_key().to_hex(),
                    role,
                    None,
                    &state.relay_keypair,
                )
                .await
                .unwrap();
        }
        sqlx::query("INSERT INTO users(community_id,pubkey,agent_owner_pubkey) VALUES($1,$2,$3)")
            .bind(tenant.community().as_uuid())
            .bind(agent.public_key().to_bytes().as_slice())
            .bind(owner.public_key().to_bytes().as_slice())
            .execute(state.db.pool())
            .await
            .unwrap();
        (state, tenant, owner, agent)
    }

    async fn count(state: &AppState, tenant: &TenantContext) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM audit_log WHERE community_id=$1 AND action='agent_key_revoked'",
        )
        .bind(tenant.community().as_uuid())
        .fetch_one(state.db.pool())
        .await
        .unwrap()
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn failed_vote_backs_off_across_wrap_and_does_not_starve_next_vote() {
        let (state, tenant, _, _) = setup().await;
        let mut worker = (*state).clone();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&crate::test_support::database_url())
            .await
            .unwrap();
        worker.db = buzz_db::Db::from_pool(pool.clone());
        // A connection-local constraint rejects only the first UPDATE.
        sqlx::query(
            "CREATE TEMP TABLE agent_key_revocations (
              LIKE public.agent_key_revocations INCLUDING ALL,
              CONSTRAINT hold_first CHECK (epoch <> 1 OR enforced_at IS NULL))",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO agent_key_revocations
             (community_id,agent_pubkey,owner_pubkey,revocation_event_id,reason,required_replicas,epoch)
             SELECT $1, decode(lpad(to_hex(i),64,'0'),'hex'), decode(repeat('ff',32),'hex'),
                    decode(lpad(to_hex(i),64,'0'),'hex'), 'retired', ARRAY['a'], i
               FROM generate_series(1,2) i")
            .bind(tenant.community().as_uuid()).execute(&pool).await.unwrap();
        let fleet = worker.config.key_revocation.as_ref().unwrap();
        let mut poll = Poll::default();
        for seconds in [1, 2, 4, 8, 8] {
            let delay = Duration::from_secs(seconds);
            assert_eq!(poll.tick(&worker, fleet).await, delay);
            assert!(poll.cursor.is_some());
            let votes: Vec<i64> = sqlx::query_scalar(
                "SELECT epoch FROM agent_key_revocations WHERE community_id=$1 AND enforced_at IS NOT NULL ORDER BY epoch")
                .bind(tenant.community().as_uuid()).fetch_all(&pool).await.unwrap();
            assert_eq!(votes, [2]);
            assert_eq!(poll.tick(&worker, fleet).await, delay);
            assert!(poll.cursor.is_none());
        }
        sqlx::query("ALTER TABLE pg_temp.agent_key_revocations DROP CONSTRAINT hold_first")
            .execute(&pool)
            .await
            .unwrap();
        poll.tick(&worker, fleet).await;
        assert_eq!(poll.tick(&worker, fleet).await, POLL_INTERVAL);
        let confirmed: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM agent_key_revocations WHERE community_id=$1 AND enforced_at IS NOT NULL")
            .bind(tenant.community().as_uuid()).fetch_one(&pool).await.unwrap();
        assert_eq!(confirmed, 2);
        pool.close().await;
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn agent_key_revocation_sweep_skips_a_stalled_page() {
        let (state, tenant, _, _) = setup().await;
        let slot = uuid::Uuid::new_v4().simple().to_string();
        let fleet = Fleet::parse(&slot, &slot, false).unwrap().unwrap();
        // Simulate 128 pending decisions with a mismatched roster.
        sqlx::query(
            "INSERT INTO agent_key_revocations
             (community_id,agent_pubkey,owner_pubkey,revocation_event_id,reason,required_replicas,epoch)
             SELECT $1, decode(lpad(to_hex(i),64,'0'),'hex'), decode(repeat('ff',32),'hex'),
                    decode(lpad(to_hex(i),64,'0'),'hex'), 'retired',
                    CASE WHEN i <= 128 THEN ARRAY[$2::text,'missing'] ELSE ARRAY[$2::text] END, i
               FROM generate_series(1,129) i",
        )
        .bind(tenant.community().as_uuid()).bind(&slot).execute(state.db.pool()).await.unwrap();
        let mut cursor = None;
        use futures_util::FutureExt as _;
        sweep(&state, &fleet, &mut cursor).await.unwrap();
        assert!(state
            .scheduled_release_wake
            .notified()
            .now_or_never()
            .is_none());
        sweep(&state, &fleet, &mut cursor).await.unwrap();
        assert!(state
            .scheduled_release_wake
            .notified()
            .now_or_never()
            .is_some());
        sweep(&state, &fleet, &mut cursor).await.unwrap();
        assert!(cursor.is_none());
        let confirmed: Vec<i64> = sqlx::query_scalar(
            "SELECT epoch FROM agent_key_revocations WHERE community_id=$1 AND enforced_at IS NOT NULL"
        ).bind(tenant.community().as_uuid()).fetch_all(state.db.pool()).await.unwrap();
        assert_eq!(confirmed, vec![129]);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn agent_key_revocation_concurrent_retry_preserves_history() {
        let (state, tenant, owner, agent) = setup().await;
        let retired = sign(&owner, &agent, tenant.host(), "retired");
        let lost = sign(&owner, &agent, tenant.host(), "compromised");
        let mut disabled = (*state).clone();
        Arc::make_mut(&mut disabled.config).key_revocation = None;
        assert!(
            matches!(ingest_event(&Arc::new(disabled), &tenant, lost.clone(), auth(&owner)).await,
            Err(IngestError::Rejected(reason)) if reason.contains("disabled"))
        );
        assert_eq!(count(&state, &tenant).await, 0);

        let message = EventBuilder::new(Kind::TextNote, "previous note")
            .sign_with_keys(&agent)
            .unwrap();
        let mut tx = state
            .db
            .begin_event_write_transaction(WriteScope::Community(tenant.community()))
            .await
            .unwrap();
        assert!(
            buzz_db::event::insert_event_in_transaction(&mut tx, &message, None)
                .await
                .unwrap()
                .1
        );
        tx.commit().await.unwrap();
        let (left, right) = tokio::join!(
            ingest_event(&state, &tenant, retired.clone(), auth(&owner)),
            ingest_event(&state, &tenant, lost.clone(), auth(&owner))
        );
        let receipt = left.unwrap().message;
        assert_eq!(receipt, right.unwrap().message);
        assert!([retired.id, lost.id]
            .iter()
            .any(|id| receipt == format!("revoked:{id}")));
        assert_eq!(count(&state, &tenant).await, 1);
        let signature: Vec<u8> = sqlx::query_scalar(
            "SELECT sig FROM events WHERE community_id=$1 AND id=$2 AND deleted_at IS NULL",
        )
        .bind(tenant.community().as_uuid())
        .bind(message.id.as_bytes().as_slice())
        .fetch_one(state.db.pool())
        .await
        .unwrap();
        assert_eq!(hex::encode(signature), message.sig.to_string());
    }

    async fn roster(state: &AppState, tenant: &TenantContext) -> Event {
        let id: Vec<u8> = sqlx::query_scalar(
            "SELECT id FROM events WHERE community_id=$1 AND kind=13534
             AND pubkey=$2 AND deleted_at IS NULL",
        )
        .bind(tenant.community().as_uuid())
        .bind(state.relay_keypair.public_key().as_bytes().as_slice())
        .fetch_one(state.db.pool())
        .await
        .unwrap();
        let event = state
            .db
            .get_event_by_id(Scope::Community(tenant.community()), &id)
            .await
            .unwrap()
            .unwrap()
            .event;
        event.verify().unwrap();
        event
    }

    async fn evidence(
        state: &AppState,
        tenant: &TenantContext,
        key: &str,
    ) -> (serde_json::Value, serde_json::Value, Vec<u8>) {
        sqlx::query_as(
            "SELECT to_jsonb(m), to_jsonb(a), u.agent_owner_pubkey
             FROM relay_members m JOIN join_policy_acceptances a USING (community_id, pubkey)
             JOIN users u ON u.community_id=m.community_id AND u.pubkey=decode(m.pubkey,'hex')
             WHERE m.community_id=$1 AND m.pubkey=$2",
        )
        .bind(tenant.community().as_uuid())
        .bind(key)
        .fetch_one(state.db.pool())
        .await
        .unwrap()
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn agent_key_revocation_retains_direct_member_and_policy() {
        let (state, tenant, owner, agent) = setup().await;
        let key = agent.public_key().to_hex();
        let scope = || Scope::Home(tenant.community());
        sqlx::query(
            "INSERT INTO join_policy_acceptances (community_id, pubkey, policy_version)
                     VALUES ($1, $2, repeat('1',64))",
        )
        .bind(tenant.community().as_uuid())
        .bind(&key)
        .execute(state.db.pool())
        .await
        .unwrap();
        let before = evidence(&state, &tenant, &key).await;
        assert_eq!(before.0["role"], "member");
        assert_eq!(before.2, owner.public_key().to_bytes());
        let listed = |event: &Event, who: &str| {
            event.tags.iter().any(
                |tag| matches!(tag.as_slice(), [name, pk, ..] if name == "member" && pk == who),
            )
        };
        let original = roster(&state, &tenant).await;
        assert!(listed(&original, &key));
        let db = &state.db;
        assert!(db.is_relay_member_writer(scope(), &key).await.unwrap());
        assert_eq!(
            db.list_communities_joined_by(Scope::Fleet, &key)
                .await
                .unwrap()
                .len(),
            1
        );
        let event = sign(&owner, &agent, tenant.host(), "retired");
        assert!(
            ingest_event(&state, &tenant, event, auth(&owner))
                .await
                .unwrap()
                .accepted
        );
        assert_eq!(evidence(&state, &tenant, &key).await, before);
        let changed = roster(&state, &tenant).await;
        assert_ne!(changed.id, original.id);
        assert!(!listed(&changed, &key));
        assert!(listed(&changed, &owner.public_key().to_hex()));
        assert!(!db.is_relay_member_writer(scope(), &key).await.unwrap());
        assert!(db.get_relay_member(scope(), &key).await.unwrap().is_none());
        assert!(db
            .relay_members_among_writer(scope(), std::slice::from_ref(&key))
            .await
            .unwrap()
            .is_empty());
        assert!(db
            .list_communities_joined_by(Scope::Fleet, &key)
            .await
            .unwrap()
            .is_empty());
        for members in [
            db.list_relay_members(scope()).await.unwrap(),
            db.list_relay_members_page(scope(), None, 20).await.unwrap(),
        ] {
            assert_eq!(members.len(), 1);
            assert_eq!(members[0].pubkey, owner.public_key().to_hex());
        }
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn agent_key_revocation_audit_failure_rolls_back() {
        let (state, tenant, owner, agent) = setup().await;
        let key = agent.public_key();
        let event = sign(&owner, &agent, tenant.host(), "retired");
        let original = roster(&state, &tenant).await;
        sqlx::query("INSERT INTO scheduled_sends (community_id,author,schedule_id,generation,state,not_before,instruction_id,instruction_created_at,instruction_stored)
                     VALUES($1,$2,repeat('a',32),1,'pending',1,$3,1,false)")
            .bind(tenant.community().as_uuid()).bind(key.as_bytes().as_slice())
            .bind(event.id.as_bytes().as_slice()).execute(state.db.pool()).await.unwrap();

        let (conn, mut frames) =
            crate::handlers::group_state_postgres_tests::live_test_conn(&state, &tenant, &owner);
        let filter = serde_json::from_value(json!({"kinds":[13534]})).unwrap();
        crate::handlers::req::handle_req(
            "roster".into(),
            vec![filter],
            vec![None],
            conn.clone(),
            state.clone(),
        )
        .await;
        let read_frame = |message: axum::extract::ws::Message| {
            let axum::extract::ws::Message::Text(text) = message else {
                panic!("expected roster frame")
            };
            serde_json::from_str::<serde_json::Value>(&text).unwrap()
        };
        assert_eq!(
            read_frame(frames.try_recv().unwrap())[2]["id"],
            original.id.to_hex()
        );
        assert_eq!(read_frame(frames.try_recv().unwrap())[0], "EOSE");

        // Only this connection sees the failing table. Its sequence advances
        // even on rollback, proving the production audit INSERT was attempted.
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&crate::test_support::database_url())
            .await
            .unwrap();
        sqlx::query(
            "CREATE TEMP TABLE audit_log (LIKE public.audit_log INCLUDING DEFAULTS,
                     probe BIGSERIAL, CHECK (action <> 'agent_key_revoked'))",
        )
        .execute(&pool)
        .await
        .unwrap();
        let mut failing = (*state).clone();
        failing.db = buzz_db::Db::from_pool(pool.clone());
        assert!(matches!(
            ingest_event(&Arc::new(failing), &tenant, event.clone(), auth(&owner)).await,
            Err(IngestError::Internal(_))
        ));
        assert!(
            sqlx::query_scalar::<_, bool>("SELECT is_called FROM pg_temp.audit_log_probe_seq")
                .fetch_one(&pool)
                .await
                .unwrap()
        );
        pool.close().await;
        assert_eq!(count(&state, &tenant).await, 0);
        assert_eq!(original.id, roster(&state, &tenant).await.id);
        let scope = || Scope::Home(tenant.community());
        assert!(state
            .db
            .is_relay_member_writer(scope(), &key.to_hex())
            .await
            .unwrap());
        assert!(
            !state
                .db
                .moderation_restriction_state(scope(), key.as_bytes())
                .await
                .unwrap()
                .agent_key_revoked
        );
        assert!(state
            .db
            .get_event_by_id(Scope::Community(tenant.community()), event.id.as_bytes())
            .await
            .unwrap()
            .is_none());
        let status: String = sqlx::query_scalar(
            "SELECT state FROM scheduled_sends WHERE community_id=$1 AND author=$2",
        )
        .bind(tenant.community().as_uuid())
        .bind(key.as_bytes().as_slice())
        .fetch_one(state.db.pool())
        .await
        .unwrap();
        assert_eq!(status, "pending");
        assert!(
            tokio::time::timeout(Duration::from_millis(250), frames.recv())
                .await
                .is_err()
        );
        // The same subscription must see the next committed roster.
        ingest_event(&state, &tenant, event, auth(&owner))
            .await
            .unwrap();
        let update = tokio::time::timeout(Duration::from_secs(3), frames.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            read_frame(update)[2]["id"],
            roster(&state, &tenant).await.id.to_hex()
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn agent_key_revocation_retry_after_commit() {
        let (state, tenant, owner, agent) = setup().await;
        let scope = || Scope::Home(tenant.community());
        let key = agent.public_key();
        let other = Keys::generate();
        let _ = state
            .db
            .add_relay_member(
                scope(),
                &other.public_key().to_hex(),
                "member",
                None,
                &state.relay_keypair,
            )
            .await
            .unwrap();
        for (signer, target, host) in [
            (&other, &agent, tenant.host()),
            (&owner, &other, tenant.host()),
            (&owner, &agent, "other.example"),
        ] {
            assert!(ingest_event(
                &state,
                &tenant,
                sign(signer, target, host, "retired"),
                auth(signer)
            )
            .await
            .is_err());
        }
        assert_eq!(count(&state, &tenant).await, 0);
        let first = sign(&owner, &agent, tenant.host(), "compromised");
        let retry = sign(&owner, &agent, tenant.host(), "retired");
        let id = first.id.to_hex();
        sqlx::query("INSERT INTO scheduled_sends (community_id,author,schedule_id,generation,state,not_before,instruction_id,instruction_created_at,instruction_stored)
                     VALUES($1,$2,repeat('a',32),1,'pending',1,$3,1,false)")
            .bind(tenant.community().as_uuid()).bind(key.as_bytes().as_slice()).bind(first.id.as_bytes().as_slice()).execute(state.db.pool()).await.unwrap();
        // Stop at the durable commit. No notification or acknowledgement.
        let MembershipWrite {
            outcome: decision, ..
        } = commit(
            &state,
            &tenant,
            &first,
            state.config.key_revocation.as_ref().unwrap(),
        )
        .await
        .unwrap();
        assert!(!state.db.key_revocation_confirmed(&decision).await.unwrap());
        assert_eq!(count(&state, &tenant).await, 1);
        let status: String = sqlx::query_scalar(
            "SELECT state FROM scheduled_sends WHERE community_id=$1 AND author=$2",
        )
        .bind(tenant.community().as_uuid())
        .bind(key.as_bytes().as_slice())
        .fetch_one(state.db.pool())
        .await
        .unwrap();
        assert_eq!(status, "cancelled");
        let reply = ingest_event(&state, &tenant, retry.clone(), auth(&owner))
            .await
            .unwrap();
        assert_eq!(reply.event_id, retry.id.to_hex());
        assert_eq!(reply.message, format!("revoked:{id}"));
        assert_eq!(count(&state, &tenant).await, 1);
        assert!(state.db.key_revocation_confirmed(&decision).await.unwrap());
        let delete = EventBuilder::new(Kind::Custom(5), "")
            .tag(Tag::parse(["e", &id]).unwrap())
            .sign_with_keys(&owner)
            .unwrap();
        assert!(
            matches!(ingest_event(&state,&tenant,delete,auth(&owner)).await,Err(IngestError::Rejected(reason)) if reason.contains("not deletable"))
        );
        state
            .db
            .unban_community_member(scope(), key.as_bytes(), owner.public_key().as_bytes())
            .await
            .unwrap();
        assert!(
            state
                .db
                .moderation_restriction_state(scope(), key.as_bytes())
                .await
                .unwrap()
                .agent_key_revoked
        );
        assert!(!state
            .db
            .is_relay_member_writer(scope(), &key.to_hex())
            .await
            .unwrap());
        assert_eq!(
            req_event_ids(
                &state,
                &tenant,
                &owner,
                json!({"kinds":[4612],"#p":[key.to_hex()]})
            )
            .await,
            vec![id]
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn agent_key_revocation_and_owner_change_serialize() {
        let (state, tenant, owner, agent) = setup().await;
        let db = &state.db;
        let scope = || Scope::Home(tenant.community());
        let target = agent.public_key().to_hex();
        let current = owner.public_key().to_hex();
        let relay = &state.relay_keypair;
        let revoke = || {
            ingest_event(
                &state,
                &tenant,
                sign(&owner, &agent, tenant.host(), "retired"),
                auth(&owner),
            )
        };
        let _ = db
            .transfer_ownership(scope(), &target, &current, relay)
            .await
            .unwrap();
        assert!(revoke().await.unwrap().accepted);
        assert!(!db.is_relay_member_writer(scope(), &target).await.unwrap());
        assert!(db.bootstrap_owner(scope(), &target, relay).await.is_err());
        assert_eq!(count(&state, &tenant).await, 1);
        let _ = db
            .transfer_ownership(scope(), &current, &target, relay)
            .await
            .unwrap();
        assert!(revoke().await.unwrap().accepted);
        assert!(!db.is_relay_member_writer(scope(), &target).await.unwrap());
        assert!(db
            .transfer_ownership(scope(), &target, &current, relay)
            .await
            .is_err());
        assert!(db.bootstrap_owner(scope(), &target, relay).await.is_err());
        assert!(!db.is_relay_member_writer(scope(), &target).await.unwrap());
        assert_eq!(
            db.get_relay_member(scope(), &current)
                .await
                .unwrap()
                .unwrap()
                .role,
            "owner"
        );
        let other = community(&state, "other").await;
        let _ = db
            .bootstrap_owner(Scope::Home(other.community()), &target, relay)
            .await
            .unwrap();
    }
}
