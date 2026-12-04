//! Postgres-backed journey for community moderators: a member holding the
//! moderator grant removes messages and times members out in their own
//! community, every action is audited, and nobody else gains or loses power.

use std::sync::Arc;

use buzz_core::community::CommunityGrant;
use buzz_core::kind::{KIND_CHANNEL_PINS, KIND_PIN_MESSAGE};
use buzz_core::TenantContext;
use buzz_db::relay_members::GrantResult;
use nostr::{Event, EventBuilder, Keys, Kind, Tag};
use uuid::Uuid;

use crate::handlers::group_state_postgres_tests::{
    community, create_channel, edit_channel, http_auth, state,
};
use crate::handlers::ingest::ingest_event;
use crate::state::AppState;

struct Community {
    tenant: TenantContext,
    channel: Uuid,
    owner: String,
}

impl Community {
    async fn new(
        state: &Arc<AppState>,
        label: &str,
        owner: &Keys,
        members: &[(&Keys, &str)],
    ) -> Self {
        let tenant = community(state, label).await;
        let owner_hex = owner.public_key().to_hex();
        let _ = state
            .db
            .add_relay_member(
                buzz_db::Scope::Home(tenant.community()),
                &owner_hex,
                "owner",
                None,
                &state.relay_keypair,
            )
            .await
            .expect("add owner");
        let mut channel_tags = Vec::new();
        for (keys, role) in members {
            let hex = keys.public_key().to_hex();
            let _ = state
                .db
                .add_relay_member(
                    buzz_db::Scope::Home(tenant.community()),
                    &hex,
                    role,
                    Some(&owner_hex),
                    &state.relay_keypair,
                )
                .await
                .expect("add member");
            channel_tags.push(["p".to_string(), hex]);
        }
        let tag_refs: Vec<[&str; 2]> = channel_tags
            .iter()
            .map(|[k, v]| [k.as_str(), v.as_str()])
            .collect();
        let extra: Vec<&[&str]> = tag_refs.iter().map(|t| t.as_slice()).collect();
        let channel = create_channel(state, &tenant, owner, &extra).await;
        Self {
            tenant,
            channel,
            owner: owner_hex,
        }
    }

    async fn appoint_moderator(&self, state: &AppState, keys: &Keys) {
        let write = state
            .db
            .set_relay_member_grant(
                self.tenant.community(),
                &self.owner,
                &keys.public_key().to_hex(),
                CommunityGrant::Moderator,
                true,
                &state.relay_keypair,
            )
            .await
            .expect("appoint moderator");
        assert_eq!(write.outcome, GrantResult::Changed);
    }

    async fn send(&self, state: &Arc<AppState>, keys: &Keys, event: Event) -> Result<(), String> {
        match ingest_event(state, &self.tenant, event, http_auth(keys)).await {
            Ok(result) if result.accepted => Ok(()),
            Ok(result) => Err(result.message),
            Err(error) => Err(format!("{error:?}")),
        }
    }

    async fn post(&self, state: &Arc<AppState>, keys: &Keys) -> Result<Event, String> {
        let event = EventBuilder::new(Kind::Custom(9), "hello")
            .tags([Tag::parse(["h", &self.channel.to_string()]).unwrap()])
            .sign_with_keys(keys)
            .expect("sign message");
        self.send(state, keys, event.clone()).await.map(|()| event)
    }

    async fn pin(&self, state: &Arc<AppState>, keys: &Keys, target: &Event) {
        let pin = EventBuilder::new(Kind::Custom(KIND_PIN_MESSAGE as u16), "")
            .tags([
                Tag::parse(["h", &self.channel.to_string()]).unwrap(),
                Tag::parse(["e", &target.id.to_hex()]).unwrap(),
                Tag::parse(["client-id", &Uuid::new_v4().to_string()]).unwrap(),
            ])
            .sign_with_keys(keys)
            .expect("sign pin");
        self.send(state, keys, pin).await.expect("pin message");
    }

    async fn remove(
        &self,
        state: &Arc<AppState>,
        keys: &Keys,
        target: &Event,
    ) -> Result<(), String> {
        self.remove_id(state, keys, &target.id.to_hex()).await
    }

    async fn remove_id(
        &self,
        state: &Arc<AppState>,
        keys: &Keys,
        target: &str,
    ) -> Result<(), String> {
        let event = EventBuilder::new(Kind::Custom(9005), "")
            .tags([
                Tag::parse(["e", target]).unwrap(),
                Tag::parse(["h", &self.channel.to_string()]).unwrap(),
                Tag::parse(["public_reason", "spam"]).unwrap(),
            ])
            .sign_with_keys(keys)
            .expect("sign removal");
        self.send(state, keys, event).await
    }

    async fn command(
        &self,
        state: &Arc<AppState>,
        keys: &Keys,
        kind: u16,
        target: &Keys,
        extra: &[[&str; 2]],
    ) -> Result<(), String> {
        let mut tags = vec![Tag::parse(["p", &target.public_key().to_hex()]).unwrap()];
        tags.extend(extra.iter().map(|tag| Tag::parse(*tag).unwrap()));
        let event = EventBuilder::new(Kind::Custom(kind), "")
            .tags(tags)
            .sign_with_keys(keys)
            .expect("sign command");
        self.send(state, keys, event).await
    }

    async fn time_out(
        &self,
        state: &Arc<AppState>,
        keys: &Keys,
        target: &Keys,
    ) -> Result<(), String> {
        let until = (chrono::Utc::now() + chrono::Duration::hours(1))
            .timestamp()
            .to_string();
        self.command(
            state,
            keys,
            9042,
            target,
            &[["expiration", &until], ["reason", "cool off"]],
        )
        .await
    }

    async fn audit(
        &self,
        state: &AppState,
    ) -> Vec<(String, Vec<u8>, Option<Vec<u8>>, Option<String>)> {
        sqlx::query_as(
            "SELECT action, actor_pubkey, target_pubkey, public_reason FROM moderation_actions \
             WHERE community_id = $1 ORDER BY created_at",
        )
        .bind(self.tenant.community().as_uuid())
        .fetch_all(state.db.pool())
        .await
        .expect("read audit rows")
    }
}

fn key(keys: &Keys) -> Vec<u8> {
    keys.public_key().to_bytes().to_vec()
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn moderator_removes_messages_and_times_out_members_within_their_community() {
    let state = state().await;
    let (owner, admin, moderator, peer, member) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    let members = [
        (&admin, "admin"),
        (&moderator, "member"),
        (&peer, "member"),
        (&member, "member"),
    ];
    let home = Community::new(&state, "moderator-home", &owner, &members).await;
    let other = Community::new(&state, "moderator-other", &owner, &members).await;
    home.appoint_moderator(&state, &moderator).await;
    home.appoint_moderator(&state, &peer).await;

    // Removal: another member's message goes, with an audited, attributed row.
    let abuse = home.post(&state, &member).await.expect("member posts");
    home.remove(&state, &moderator, &abuse)
        .await
        .expect("moderator removes a member's message");
    let deleted: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("SELECT deleted_at FROM events WHERE community_id = $1 AND id = $2")
            .bind(home.tenant.community().as_uuid())
            .bind(abuse.id.as_bytes().as_slice())
            .fetch_one(state.db.pool())
            .await
            .expect("read target");
    assert!(deleted.is_some(), "the removed message is soft-deleted");

    // A moderator cannot remove an owner's, admin's or fellow moderator's message.
    for author in [&owner, &admin, &peer] {
        let message = home
            .post(&state, author)
            .await
            .expect("privileged member posts");
        assert!(home.remove(&state, &moderator, &message).await.is_err());
    }
    // Community authority removes messages, not the channel's own state.
    let metadata: Vec<u8> = sqlx::query_scalar(
        "SELECT id FROM events WHERE community_id = $1 AND channel_id = $2 \
         AND kind = 39000 AND deleted_at IS NULL",
    )
    .bind(home.tenant.community().as_uuid())
    .bind(home.channel)
    .fetch_one(state.db.pool())
    .await
    .expect("channel metadata");
    assert!(home
        .remove_id(&state, &moderator, &hex::encode(&metadata))
        .await
        .is_err());
    // A reaction is not a message: a moderator may not remove it, but the
    // channel's owner keeps that channel-local right alongside community
    // authority.
    let liked = home.post(&state, &peer).await.expect("peer posts");
    let reaction = EventBuilder::new(Kind::Custom(7), "+")
        .tags([
            Tag::parse(["e", &liked.id.to_hex()]).unwrap(),
            Tag::parse(["p", &peer.public_key().to_hex()]).unwrap(),
            Tag::parse(["h", &home.channel.to_string()]).unwrap(),
        ])
        .sign_with_keys(&member)
        .expect("sign reaction");
    home.send(&state, &member, reaction.clone())
        .await
        .expect("member reacts");
    assert!(home.remove(&state, &moderator, &reaction).await.is_err());
    home.remove(&state, &owner, &reaction)
        .await
        .expect("the channel owner removes a reaction");

    // An ordinary member still cannot remove someone else's message.
    let moderator_message = home
        .post(&state, &moderator)
        .await
        .expect("moderator posts");
    assert!(home
        .remove(&state, &member, &moderator_message)
        .await
        .is_err());

    // Timeout: blocks the member's writes here only.
    home.time_out(&state, &moderator, &member)
        .await
        .expect("moderator times out a member");
    assert!(
        home.post(&state, &member).await.is_err(),
        "timed-out member cannot post"
    );
    other
        .post(&state, &member)
        .await
        .expect("the timeout stays in its community");

    // Guard rails and capability limits.
    for target in [&owner, &admin, &peer] {
        assert!(home.time_out(&state, &moderator, target).await.is_err());
    }
    assert!(home
        .time_out(&state, &moderator, &Keys::generate())
        .await
        .is_err());
    assert!(
        home.command(&state, &moderator, 9040, &member, &[])
            .await
            .is_err(),
        "no ban"
    );
    assert!(home.time_out(&state, &peer, &moderator).await.is_err());
    assert!(
        home.time_out(&state, &member, &peer).await.is_err(),
        "members gain nothing"
    );

    // The grant is community-scoped: the same key has no power next door.
    let next_door = other
        .post(&state, &peer)
        .await
        .expect("peer posts next door");
    assert!(other.remove(&state, &moderator, &next_door).await.is_err());
    assert!(other.time_out(&state, &moderator, &peer).await.is_err());

    home.command(&state, &moderator, 9043, &member, &[])
        .await
        .expect("moderator lifts the timeout");
    home.post(&state, &member)
        .await
        .expect("member posts again");

    assert_eq!(
        home.audit(&state).await,
        vec![
            (
                "delete_message".into(),
                key(&moderator),
                Some(key(&member)),
                Some("spam".into()),
            ),
            (
                "delete_message".into(),
                key(&owner),
                Some(key(&member)),
                Some("spam".into()),
            ),
            (
                "timeout".into(),
                key(&moderator),
                Some(key(&member)),
                Some("cool off".into()),
            ),
            (
                "untimeout".into(),
                key(&moderator),
                Some(key(&member)),
                None
            ),
        ],
        "every moderator action is attributed with its reason, and refusals write nothing"
    );
    assert!(other.audit(&state).await.is_empty());
}

/// A moderator whose grant is revoked while their timeout waits for the
/// membership-list lock is refused at commit, not on the standing read before
/// the write.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn revoking_a_moderator_mid_action_refuses_the_pending_timeout() {
    let state = state().await;
    let (owner, moderator, member) = (Keys::generate(), Keys::generate(), Keys::generate());
    let home = Community::new(
        &state,
        "moderator-revoke-race",
        &owner,
        &[(&moderator, "member"), (&member, "member")],
    )
    .await;
    home.appoint_moderator(&state, &moderator).await;

    let mut revoke = state.db.pool().begin().await.expect("begin revoke");
    let revoker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *revoke)
        .await
        .expect("revoke backend");
    sqlx::query(
        "UPDATE relay_members SET grants = array_remove(grants, 'moderator') \
         WHERE community_id = $1 AND pubkey = $2",
    )
    .bind(home.tenant.community().as_uuid())
    .bind(moderator.public_key().to_hex())
    .execute(&mut *revoke)
    .await
    .expect("revoke the grant");
    // Like every roster writer, the revoke holds the membership-list lock
    // until it commits.
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(buzz_db::relay_members::membership_list_lock_key(
            home.tenant.community(),
            &state.relay_keypair.public_key().to_bytes(),
        ))
        .execute(&mut *revoke)
        .await
        .expect("hold the membership list");

    let pending = {
        let (state, home, moderator, member) =
            (state.clone(), &home, moderator.clone(), member.clone());
        async move { home.time_out(&state, &moderator, &member).await }
    };
    // The revoke commits only once this timeout waits on the revoke's own
    // membership-list lock, after its initial authorization passed.
    let waiting = async {
        let blocked = async {
            loop {
                let waits: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM pg_stat_activity \
                     WHERE $1 = ANY(pg_blocking_pids(pid)) \
                     AND query LIKE '%pg_advisory_xact_lock%'",
                )
                .bind(revoker)
                .fetch_one(state.db.pool())
                .await
                .expect("read lock waits");
                if waits > 0 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), blocked)
            .await
            .expect("the timeout waits on the revoke's membership-list lock");
        revoke.commit().await.expect("commit revoke");
    };
    let (outcome, ()) = tokio::join!(pending, waiting);

    assert!(
        outcome.is_err(),
        "the revoked moderator's timeout is refused"
    );
    home.post(&state, &member)
        .await
        .expect("the member was never timed out");
    assert!(home.audit(&state).await.is_empty());
}

/// A moderator whose grant is revoked while their removal waits for the
/// membership-list lock gets the deletion denial, not a server error, and the
/// message stays.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn revoking_a_moderator_mid_removal_denies_the_pending_removal() {
    let state = state().await;
    let (owner, moderator, member) = (Keys::generate(), Keys::generate(), Keys::generate());
    let home = Community::new(
        &state,
        "moderator-revoke-removal",
        &owner,
        &[(&moderator, "member"), (&member, "member")],
    )
    .await;
    home.appoint_moderator(&state, &moderator).await;
    // The target is a pinned reply to a reply, so a removal that committed
    // would change its parent's reply count, its root's descendant count and
    // the channel's pin list as well.
    let root = home
        .post(&state, &member)
        .await
        .expect("member posts a root");
    let reply_to = |parent: &Event, content: &str| {
        EventBuilder::new(Kind::Custom(9), content)
            .tags([
                Tag::parse(["h", &home.channel.to_string()]).unwrap(),
                Tag::parse(["e", &root.id.to_hex(), "", "root"]).unwrap(),
                Tag::parse(["e", &parent.id.to_hex(), "", "reply"]).unwrap(),
            ])
            .sign_with_keys(&member)
            .expect("sign reply")
    };
    let parent = reply_to(&root, "a reply");
    home.send(&state, &member, parent.clone())
        .await
        .expect("member replies to the root");
    let message = reply_to(&parent, "a nested reply");
    home.send(&state, &member, message.clone())
        .await
        .expect("member replies to the reply");
    home.pin(&state, &owner, &message).await;
    let snapshot = || async {
        let mut counters = Vec::new();
        for id in [root.id, parent.id] {
            let row: (i32, i32) = sqlx::query_as(
                "SELECT reply_count, descendant_count FROM thread_metadata \
                 WHERE community_id = $1 AND event_id = $2",
            )
            .bind(home.tenant.community().as_uuid())
            .bind(id.as_bytes().as_slice())
            .fetch_one(state.db.pool())
            .await
            .expect("read thread counters");
            counters.push(row);
        }
        let pins: (Vec<u8>, serde_json::Value) = sqlx::query_as(
            "SELECT id, tags FROM events WHERE community_id = $1 AND kind = $2 \
             AND channel_id = $3 AND deleted_at IS NULL",
        )
        .bind(home.tenant.community().as_uuid())
        .bind(KIND_CHANNEL_PINS as i32)
        .bind(home.channel)
        .fetch_one(state.db.pool())
        .await
        .expect("read the pin list head");
        let removals: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM events WHERE community_id = $1 AND kind = 9005",
        )
        .bind(home.tenant.community().as_uuid())
        .fetch_one(state.db.pool())
        .await
        .expect("count removals");
        (counters, pins, removals)
    };
    let before = snapshot().await;
    assert_eq!(
        before.0,
        [(1, 2), (1, 0)],
        "the root counts one reply and two descendants; the parent counts one reply"
    );
    assert!(
        before.1 .1.to_string().contains(&message.id.to_hex()),
        "the nested reply is pinned"
    );

    let mut revoke = state.db.pool().begin().await.expect("begin revoke");
    let revoker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *revoke)
        .await
        .expect("revoke backend");
    sqlx::query(
        "UPDATE relay_members SET grants = array_remove(grants, 'moderator') \
         WHERE community_id = $1 AND pubkey = $2",
    )
    .bind(home.tenant.community().as_uuid())
    .bind(moderator.public_key().to_hex())
    .execute(&mut *revoke)
    .await
    .expect("revoke the grant");
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(buzz_db::relay_members::membership_list_lock_key(
            home.tenant.community(),
            &state.relay_keypair.public_key().to_bytes(),
        ))
        .execute(&mut *revoke)
        .await
        .expect("hold the membership list");

    let pending = {
        let (state, home, moderator, message) =
            (state.clone(), &home, moderator.clone(), message.clone());
        async move { home.remove(&state, &moderator, &message).await }
    };
    let waiting = async {
        let blocked = async {
            loop {
                let waits: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM pg_stat_activity \
                     WHERE $1 = ANY(pg_blocking_pids(pid)) \
                     AND query LIKE '%pg_advisory_xact_lock%'",
                )
                .bind(revoker)
                .fetch_one(state.db.pool())
                .await
                .expect("read lock waits");
                if waits > 0 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), blocked)
            .await
            .expect("the removal waits on the revoke's membership-list lock");
        revoke.commit().await.expect("commit revoke");
    };
    let (outcome, ()) = tokio::join!(pending, waiting);

    let refusal = outcome.expect_err("the revoked moderator's removal is refused");
    assert!(
        refusal.contains(crate::handlers::side_effects::DELETION_TARGET_DENIED)
            && !refusal.contains("Internal"),
        "the client gets the deletion denial, not a server error: {refusal}"
    );
    let deleted: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("SELECT deleted_at FROM events WHERE community_id = $1 AND id = $2")
            .bind(home.tenant.community().as_uuid())
            .bind(message.id.as_bytes().as_slice())
            .fetch_one(state.db.pool())
            .await
            .expect("read target");
    assert!(deleted.is_none(), "the nested reply stays");
    assert_eq!(
        snapshot().await,
        before,
        "the parent's and root's counters, the pin list head and the stored removals are unchanged"
    );
    assert!(home.audit(&state).await.is_empty());
}

/// A moderated removal on an ephemeral channel takes the channel row before
/// the membership-list lock, so while it waits behind a settings edit holding
/// that row, a roster writer can still take the list lock and commit. Taking
/// the list lock first would hold it into the commit-time TTL refresh, which
/// waits on the same row: the cycle with a settings edit that rechecks
/// authority under the list lock at its own commit.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_removal_waiting_on_a_settings_edit_does_not_hold_the_membership_list() {
    assert_removal_orders_channel_row_before_membership_list(false).await;
    assert_removal_orders_channel_row_before_membership_list(true).await;
}

async fn assert_removal_orders_channel_row_before_membership_list(archived: bool) {
    let state = state().await;
    let (owner, moderator, member) = (Keys::generate(), Keys::generate(), Keys::generate());
    let home = Community::new(
        &state,
        "moderator-ephemeral-order",
        &owner,
        &[(&moderator, "member"), (&member, "member")],
    )
    .await;
    home.appoint_moderator(&state, &moderator).await;
    let message = home.post(&state, &member).await.expect("member posts");
    edit_channel(
        &state,
        &home.tenant,
        &owner,
        home.channel,
        &[&["ttl", "3600"]],
    )
    .await
    .expect("set a one-hour expiry");
    let mut target = state.db.pool().begin().await.expect("begin target write");
    let writer: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *target)
        .await
        .expect("target writer backend");
    sqlx::query("SELECT 1 FROM events WHERE community_id = $1 AND id = $2 FOR UPDATE")
        .bind(home.tenant.community().as_uuid())
        .bind(message.id.as_bytes().as_slice())
        .execute(&mut *target)
        .await
        .expect("hold the target until the removal passes admission");

    let removal = tokio::spawn({
        let (state, home, moderator, message) = (
            state.clone(),
            (home.tenant.clone(), home.channel),
            moderator.clone(),
            message.clone(),
        );
        async move {
            let home = Community {
                tenant: home.0,
                channel: home.1,
                owner: String::new(),
            };
            home.remove(&state, &moderator, &message).await
        }
    });
    let pool = state.db.pool();
    let blocked = |blocker| async move {
        loop {
            let waits: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))",
            )
            .bind(blocker)
            .fetch_one(pool)
            .await
            .expect("read lock waits");
            if waits > 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), blocked(writer))
        .await
        .expect("the admitted removal waits on its target");
    if archived {
        state
            .db
            .archive_channel(buzz_db::Scope::Channel(
                home.tenant.community(),
                home.channel,
            ))
            .await
            .expect("archive the expiring channel after admission");
    }

    let mut settings = state.db.pool().begin().await.expect("begin settings edit");
    let editor: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *settings)
        .await
        .expect("settings backend");
    sqlx::query("SELECT 1 FROM channels WHERE community_id = $1 AND id = $2 FOR NO KEY UPDATE")
        .bind(home.tenant.community().as_uuid())
        .bind(home.channel)
        .execute(&mut *settings)
        .await
        .expect("hold the channel row");
    target.commit().await.expect("release the target");
    tokio::time::timeout(std::time::Duration::from_secs(10), blocked(editor))
        .await
        .expect("the removal waits on the settings edit's channel row");

    let mut roster = state.db.pool().begin().await.expect("begin roster write");
    sqlx::query("SET LOCAL lock_timeout = '2s'")
        .execute(&mut *roster)
        .await
        .expect("bound the wait");
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(buzz_db::relay_members::membership_list_lock_key(
            home.tenant.community(),
            &state.relay_keypair.public_key().to_bytes(),
        ))
        .execute(&mut *roster)
        .await
        .expect("a roster writer takes the membership list while the removal waits");
    roster.commit().await.expect("commit roster write");

    settings.commit().await.expect("commit settings edit");
    removal
        .await
        .expect("removal task")
        .expect("the removal completes after the edit");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn moderator_removal_updates_pins_and_expiry_in_an_expiring_channel() {
    let state = state().await;
    let (owner, moderator, member) = (Keys::generate(), Keys::generate(), Keys::generate());
    let home = Community::new(
        &state,
        "moderator-expiring-pins",
        &owner,
        &[(&moderator, "member"), (&member, "member")],
    )
    .await;
    home.appoint_moderator(&state, &moderator).await;
    edit_channel(
        &state,
        &home.tenant,
        &owner,
        home.channel,
        &[&["ttl", "3600"]],
    )
    .await
    .expect("set a one-hour expiry");
    let removed = home.post(&state, &member).await.expect("member posts");
    let kept = home.post(&state, &owner).await.expect("owner posts");
    home.pin(&state, &owner, &kept).await;
    home.pin(&state, &owner, &removed).await;

    let community_id = home.tenant.community();
    let pins = || async {
        let tags: sqlx::types::Json<Vec<Vec<String>>> = sqlx::query_scalar(
            "SELECT tags FROM events WHERE community_id = $1 AND kind = $2 \
             AND channel_id = $3 AND deleted_at IS NULL",
        )
        .bind(community_id.as_uuid())
        .bind(KIND_CHANNEL_PINS as i32)
        .bind(home.channel)
        .fetch_one(state.db.pool())
        .await
        .expect("read pin list");
        tags.0
            .into_iter()
            .filter_map(|tag| match tag.as_slice() {
                [name, id, ..] if name == "e" => Some(id.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(pins().await, [removed.id.to_hex(), kept.id.to_hex()]);
    let previous_deadline: chrono::DateTime<chrono::Utc> = sqlx::query_scalar(
        "UPDATE channels SET ttl_deadline = clock_timestamp() + interval '5 minutes' \
         WHERE community_id = $1 AND id = $2 RETURNING ttl_deadline",
    )
    .bind(community_id.as_uuid())
    .bind(home.channel)
    .fetch_one(state.db.pool())
    .await
    .expect("set a deadline five minutes ahead");

    home.remove(&state, &moderator, &removed)
        .await
        .expect("moderator removes the pinned message");

    assert_eq!(pins().await, [kept.id.to_hex()]);
    let deadline = state
        .db
        .get_channel_for_event_write(buzz_db::Scope::Channel(community_id, home.channel))
        .await
        .expect("read expiring channel")
        .ttl_deadline
        .expect("channel still has an expiry deadline");
    assert!(
        deadline >= previous_deadline + chrono::Duration::minutes(55),
        "removal refreshes the channel's one-hour TTL"
    );
}

/// A moderated removal takes the channel's pin list before its channel row,
/// as a pin command does before its commit-time TTL refresh, so while it waits
/// behind a pin command it holds no channel row that the pin's refresh needs.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_removal_waiting_on_a_pin_command_does_not_hold_the_channel_row() {
    let state = state().await;
    let (owner, moderator, member) = (Keys::generate(), Keys::generate(), Keys::generate());
    let home = Community::new(
        &state,
        "moderator-pin-order",
        &owner,
        &[(&moderator, "member"), (&member, "member")],
    )
    .await;
    home.appoint_moderator(&state, &moderator).await;
    edit_channel(
        &state,
        &home.tenant,
        &owner,
        home.channel,
        &[&["ttl", "3600"]],
    )
    .await
    .expect("set a one-hour expiry");
    let message = home.post(&state, &member).await.expect("member posts");

    let mut pin = state.db.pool().begin().await.expect("begin pin command");
    let pinner: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *pin)
        .await
        .expect("pin backend");
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(buzz_db::pins::pin_list_lock_key(
            home.tenant.community(),
            home.channel,
            &state.relay_keypair.public_key().to_bytes(),
        ))
        .execute(&mut *pin)
        .await
        .expect("hold the pin list");

    let removal = tokio::spawn({
        let (state, home, moderator, message) = (
            state.clone(),
            (home.tenant.clone(), home.channel),
            moderator.clone(),
            message.clone(),
        );
        async move {
            let home = Community {
                tenant: home.0,
                channel: home.1,
                owner: String::new(),
            };
            home.remove(&state, &moderator, &message).await
        }
    });
    let blocked = async {
        loop {
            let waits: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))",
            )
            .bind(pinner)
            .fetch_one(state.db.pool())
            .await
            .expect("read lock waits");
            if waits > 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), blocked)
        .await
        .expect("the removal waits on the pin command's pin list");

    sqlx::query("SET LOCAL lock_timeout = '2s'")
        .execute(&mut *pin)
        .await
        .expect("bound the wait");
    sqlx::query("SELECT 1 FROM channels WHERE community_id = $1 AND id = $2 FOR NO KEY UPDATE")
        .bind(home.tenant.community().as_uuid())
        .bind(home.channel)
        .execute(&mut *pin)
        .await
        .expect("the pin command reaches the channel row while the removal waits");
    pin.commit().await.expect("commit pin command");
    removal
        .await
        .expect("removal task")
        .expect("the removal completes after the pin command");
}

/// An admin removing their own message from a private channel they left
/// relies on community authority, not the self-delete path, so the removal is
/// audited and rechecked like any other moderated removal.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_admin_removing_their_own_message_after_leaving_is_moderated() {
    let state = state().await;
    let (owner, admin) = (Keys::generate(), Keys::generate());
    let home = Community::new(&state, "moderator-own-left", &owner, &[(&admin, "admin")]).await;
    let message = home.post(&state, &admin).await.expect("admin posts");
    sqlx::query("UPDATE channels SET visibility = 'private' WHERE community_id = $1 AND id = $2")
        .bind(home.tenant.community().as_uuid())
        .bind(home.channel)
        .execute(state.db.pool())
        .await
        .expect("make the channel private");
    sqlx::query(
        "UPDATE channel_members SET removed_at = now() \
         WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3",
    )
    .bind(home.tenant.community().as_uuid())
    .bind(home.channel)
    .bind(admin.public_key().as_bytes().as_slice())
    .execute(state.db.pool())
    .await
    .expect("the admin leaves");
    state.invalidate_membership(&home.tenant, home.channel, &admin.public_key().to_bytes());

    let removal = EventBuilder::new(Kind::Custom(9005), "")
        .tags([
            Tag::parse(["e", &message.id.to_hex()]).unwrap(),
            Tag::parse(["h", &home.channel.to_string()]).unwrap(),
        ])
        .sign_with_keys(&admin)
        .expect("sign removal");
    home.send(&state, &admin, removal)
        .await
        .expect("community authority removes the admin's own message");
    assert_eq!(
        home.audit(&state).await,
        vec![(
            "delete_message".into(),
            key(&admin),
            Some(key(&admin)),
            None
        )],
        "the removal used community authority, so it is audited"
    );
}

/// A moderated removal updates its target before it takes the pin list, as an
/// author's own deletion does, so while it waits on a target another deletion
/// holds, it holds no pin list that deletion needs next.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_removal_waiting_on_another_deletion_does_not_hold_the_pin_list() {
    let state = state().await;
    let (owner, moderator, member) = (Keys::generate(), Keys::generate(), Keys::generate());
    let home = Community::new(
        &state,
        "moderator-target-order",
        &owner,
        &[(&moderator, "member"), (&member, "member")],
    )
    .await;
    home.appoint_moderator(&state, &moderator).await;
    let message = home.post(&state, &member).await.expect("member posts");

    let mut author = state
        .db
        .pool()
        .begin()
        .await
        .expect("begin author deletion");
    let deleter: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *author)
        .await
        .expect("author backend");
    sqlx::query("SELECT 1 FROM events WHERE community_id = $1 AND id = $2 FOR UPDATE")
        .bind(home.tenant.community().as_uuid())
        .bind(message.id.as_bytes().as_slice())
        .execute(&mut *author)
        .await
        .expect("hold the target, as a deletion updating it does");

    let removal = tokio::spawn({
        let (state, home, moderator, message) = (
            state.clone(),
            (home.tenant.clone(), home.channel),
            moderator.clone(),
            message.clone(),
        );
        async move {
            let home = Community {
                tenant: home.0,
                channel: home.1,
                owner: String::new(),
            };
            home.remove(&state, &moderator, &message).await
        }
    });
    let blocked = async {
        loop {
            let waits: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))",
            )
            .bind(deleter)
            .fetch_one(state.db.pool())
            .await
            .expect("read lock waits");
            if waits > 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), blocked)
        .await
        .expect("the removal waits on the target the other deletion holds");

    sqlx::query("SET LOCAL lock_timeout = '2s'")
        .execute(&mut *author)
        .await
        .expect("bound the wait");
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(buzz_db::pins::pin_list_lock_key(
            home.tenant.community(),
            home.channel,
            &state.relay_keypair.public_key().to_bytes(),
        ))
        .execute(&mut *author)
        .await
        .expect("the other deletion takes the pin list while the removal waits");
    author.commit().await.expect("commit the other deletion");
    removal
        .await
        .expect("removal task")
        .expect("the removal completes after the other deletion");
}

/// In a permanent channel a moderated removal takes no channel row, as the
/// commit-time TTL refresh never updates one, so it neither waits on a writer
/// that holds the row (a metadata edit) nor holds the row against it.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_removal_in_a_permanent_channel_does_not_lock_the_channel_row() {
    let state = state().await;
    let (owner, moderator, member) = (Keys::generate(), Keys::generate(), Keys::generate());
    let home = Community::new(
        &state,
        "moderator-permanent-row",
        &owner,
        &[(&moderator, "member"), (&member, "member")],
    )
    .await;
    home.appoint_moderator(&state, &moderator).await;
    let message = home.post(&state, &member).await.expect("member posts");

    let mut edit = state.db.pool().begin().await.expect("begin metadata edit");
    sqlx::query("SELECT 1 FROM channels WHERE community_id = $1 AND id = $2 FOR NO KEY UPDATE")
        .bind(home.tenant.community().as_uuid())
        .bind(home.channel)
        .execute(&mut *edit)
        .await
        .expect("hold the permanent channel's row");
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        home.remove(&state, &moderator, &message),
    )
    .await
    .expect("the removal does not wait on the channel row")
    .expect("the removal commits");
    edit.commit().await.expect("commit metadata edit");
}
