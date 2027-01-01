//! A relay operator's channel owner grant: who may receive it, which
//! channels qualify, the stored receipt, and the queued notice.

use sqlx::PgPool;
use uuid::Uuid;

use crate::channel_owner_grant::{
    ChannelSelector, GrantRequest, OwnerGrant, OwnerGrantInput, OwnerGrantReceipt,
    OwnerGrantRefusal, GRANT_NOTICE_KIND,
};
use crate::moderation::ban_member;
use crate::relay_admin_actions::claim_stranded_action_batch;
use crate::user::{ensure_user, set_agent_owner};
use crate::{CommunityId, Db, Scope};

const OPERATOR: [u8; 32] = [0xa0; 32];

struct Fixture {
    db: Db,
    community: CommunityId,
}

async fn fixture() -> Fixture {
    let pool = PgPool::connect(&crate::test_support::database_url())
        .await
        .expect("connect test database");
    let db = Db::from_pool(pool);
    let community = db
        .ensure_configured_community(
            Scope::Fleet,
            &format!("owner-grant-{}.example", Uuid::new_v4()),
        )
        .await
        .expect("create community")
        .id;
    Fixture { db, community }
}

fn key() -> Vec<u8> {
    Uuid::new_v4()
        .as_bytes()
        .iter()
        .chain(Uuid::new_v4().as_bytes())
        .copied()
        .collect()
}

impl Fixture {
    async fn person(&self) -> Vec<u8> {
        let pubkey = key();
        ensure_user(&self.db.pool, self.community, &pubkey)
            .await
            .expect("ensure user");
        pubkey
    }

    async fn channel(&self, name: &str, channel_type: &str, labels: &[&str]) -> Uuid {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO channels (id, community_id, name, channel_type, visibility, created_by, labels) \
             VALUES ($1, $2, $3, $4::channel_type, 'private', $5, $6)",
        )
        .bind(id)
        .bind(self.community.as_uuid())
        .bind(name)
        .bind(channel_type)
        .bind([9u8; 32].as_slice())
        .bind(labels.iter().map(|l| l.to_string()).collect::<Vec<_>>())
        .execute(&self.db.pool)
        .await
        .expect("insert channel");
        id
    }

    async fn seat(&self, channel: Uuid, pubkey: &[u8], role: &str) {
        sqlx::query(
            "INSERT INTO channel_members (community_id, channel_id, pubkey, role) \
             VALUES ($1, $2, $3, $4::member_role)",
        )
        .bind(self.community.as_uuid())
        .bind(channel)
        .bind(pubkey)
        .bind(role)
        .execute(&self.db.pool)
        .await
        .expect("insert seat");
    }

    async fn role(&self, channel: Uuid, pubkey: &[u8]) -> Option<String> {
        sqlx::query_scalar(
            "SELECT role::text FROM channel_members \
             WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3 AND removed_at IS NULL",
        )
        .bind(self.community.as_uuid())
        .bind(channel)
        .bind(pubkey)
        .fetch_optional(&self.db.pool)
        .await
        .expect("read role")
    }

    fn request<'a>(
        &self,
        request_id: Uuid,
        receiver: &'a [u8],
        channel: ChannelSelector<'a>,
    ) -> GrantRequest<'a> {
        GrantRequest {
            community_id: self.community,
            request_id,
            actor_pubkey: &OPERATOR,
            receiver,
            reason: None,
            channel,
        }
    }

    async fn find(&self, request: GrantRequest<'_>) -> Option<OwnerGrant> {
        self.db
            .find_channel_owner_grant(Scope::Community(self.community), &request)
            .await
            .expect("find")
    }

    async fn grant(
        &self,
        request_id: Uuid,
        channel: Uuid,
        receiver: &[u8],
        reason: Option<&str>,
    ) -> OwnerGrant {
        self.db
            .grant_channel_owner(
                Scope::Channel(self.community, channel),
                &OwnerGrantInput {
                    request: GrantRequest {
                        community_id: self.community,
                        request_id,
                        actor_pubkey: &OPERATOR,
                        receiver,
                        reason,
                        channel: ChannelSelector::Id(channel),
                    },
                    channel_id: channel,
                },
            )
            .await
            .expect("grant")
    }

    async fn notices(&self, channel: Uuid) -> Vec<serde_json::Value> {
        sqlx::query_scalar(
            "SELECT payload FROM outbox WHERE community_id = $1 AND channel_id = $2 AND kind = $3",
        )
        .bind(self.community.as_uuid())
        .bind(channel)
        .bind(GRANT_NOTICE_KIND)
        .fetch_all(&self.db.pool)
        .await
        .expect("read outbox")
    }
}

fn granted(outcome: OwnerGrant) -> OwnerGrantReceipt {
    match outcome {
        OwnerGrant::Granted(receipt) => receipt,
        other => panic!("expected a grant, got {other:?}"),
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_admin_or_member_is_promoted_and_others_are_untouched() {
    let f = fixture().await;
    let channel = f.channel("promote", "stream", &[]).await;
    let (admin, member, departed) = (f.person().await, f.person().await, f.person().await);
    f.seat(channel, &departed, "owner").await;
    f.seat(channel, &admin, "admin").await;
    f.seat(channel, &member, "member").await;

    let receipt = granted(f.grant(Uuid::new_v4(), channel, &admin, None).await);
    assert_eq!(receipt.prior_role.as_deref(), Some("admin"));
    let receipt = granted(f.grant(Uuid::new_v4(), channel, &member, None).await);
    assert_eq!(receipt.prior_role.as_deref(), Some("member"));
    for key in [&admin, &member, &departed] {
        assert_eq!(f.role(channel, key).await.as_deref(), Some("owner"));
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_person_outside_the_channel_is_added_as_owner_with_one_notice() {
    let f = fixture().await;
    let channel = f.channel("add", "forum", &[]).await;
    let (outsider, writer) = (f.person().await, f.person().await);
    f.seat(channel, &writer, "writer").await;

    let added = granted(
        f.grant(Uuid::new_v4(), channel, &outsider, Some("left"))
            .await,
    );
    assert_eq!(added.prior_role, None);
    let raised = granted(f.grant(Uuid::new_v4(), channel, &writer, None).await);
    assert_eq!(raised.prior_role.as_deref(), Some("writer"));
    assert_eq!(f.role(channel, &outsider).await.as_deref(), Some("owner"));

    let notices = f.notices(channel).await;
    assert_eq!(notices.len(), 2);
    let first = notices
        .iter()
        .find(|n| n["action_id"] == serde_json::json!(added.action_id))
        .expect("the added grant's notice");
    assert_eq!(first["receiver"], hex::encode(&outsider));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_retry_returns_the_stored_receipt_and_writes_nothing_again() {
    let f = fixture().await;
    let channel = f.channel("retry", "stream", &[]).await;
    let member = f.person().await;
    f.seat(channel, &member, "member").await;
    let request = Uuid::new_v4();

    let first = granted(f.grant(request, channel, &member, Some("r")).await);
    // After commit the receiver already owns the channel; the retry still
    // replays the original receipt rather than answering "already owner".
    assert_eq!(
        f.grant(request, channel, &member, Some("r")).await,
        OwnerGrant::Replayed(first.clone())
    );
    assert_eq!(f.notices(channel).await.len(), 1);
    assert_eq!(first.prior_role.as_deref(), Some("member"));
}

/// Two copies of one request racing past the early receipt lookup: the one
/// that waits on the channel lock replays the winner's receipt instead of
/// answering "already owner".
#[tokio::test]
#[ignore = "requires Postgres"]
async fn concurrent_copies_of_a_request_grant_once_and_replay() {
    let f = fixture().await;
    let channel = f.channel("race", "stream", &[]).await;
    let member = f.person().await;
    f.seat(channel, &member, "member").await;
    let request = Uuid::new_v4();
    let (a, b) = tokio::join!(
        f.grant(request, channel, &member, None),
        f.grant(request, channel, &member, None)
    );
    let mut outcomes = [a, b];
    outcomes.sort_by_key(|o| matches!(o, OwnerGrant::Replayed(_)));
    let [OwnerGrant::Granted(first), OwnerGrant::Replayed(second)] = outcomes else {
        panic!("one grant and one replay: {outcomes:?}");
    };
    assert_eq!(first, second);
    assert_eq!(f.notices(channel).await.len(), 1);
}

/// A receiver appointed to staff while the grant waits for the channel lock,
/// after any check the route made, is refused: the grant reads the roster
/// under the appointment lock in its own transaction.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_receiver_appointed_staff_while_the_grant_waits_is_refused() {
    let f = fixture().await;
    let channel = f.channel("appointed", "stream", &[]).await;
    let receiver = f.person().await;

    let mut holder = f.db.pool.begin().await.expect("begin holder");
    sqlx::query("SELECT 1 FROM channels WHERE id = $1 FOR UPDATE")
        .bind(channel)
        .execute(&mut *holder)
        .await
        .expect("hold the channel row");
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await
        .expect("holder pid");

    let grant = f.grant(Uuid::new_v4(), channel, &receiver, None);
    let appoint_then_release = async {
        // Wait until the grant is blocked behind the held channel row.
        while sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))",
        )
        .bind(holder_pid)
        .fetch_one(&f.db.pool)
        .await
        .expect("read blocked backends")
            == 0
        {
            tokio::task::yield_now().await;
        }
        f.db.control_plane()
            .upsert_relay_operator(&receiver, "moderator", &OPERATOR, true)
            .await
            .expect("appoint the receiver");
        holder.commit().await.expect("release the channel");
    };
    let (outcome, ()) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        tokio::join!(grant, appoint_then_release)
    })
    .await
    .expect("the grant should block on the held channel row lock, then finish once it is released");

    assert_eq!(outcome, OwnerGrant::Refused(OwnerGrantRefusal::Staff));
    assert_eq!(f.role(channel, &receiver).await, None);
    assert!(f.notices(channel).await.is_empty());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_request_id_reused_for_another_channel_receiver_or_reason_conflicts() {
    let f = fixture().await;
    let (one, two) = (
        f.channel("one", "stream", &[]).await,
        f.channel("two", "stream", &[]).await,
    );
    let (person, other) = (f.person().await, f.person().await);
    let request = Uuid::new_v4();
    granted(f.grant(request, one, &person, None).await);

    assert_eq!(
        f.grant(request, two, &person, None).await,
        OwnerGrant::RequestIdReused
    );
    assert_eq!(
        f.grant(request, one, &other, None).await,
        OwnerGrant::RequestIdReused
    );
    assert_eq!(
        f.grant(request, one, &person, Some("x")).await,
        OwnerGrant::RequestIdReused
    );
    assert_eq!(f.role(two, &person).await, None);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn only_a_person_with_a_user_record_who_is_not_banned_may_receive() {
    let f = fixture().await;
    let channel = f.channel("receivers", "stream", &[]).await;
    let owner = f.person().await;
    f.seat(channel, &owner, "owner").await;
    let unknown = key();
    let agent = f.person().await;
    set_agent_owner(&f.db.pool, f.community, &agent, &owner)
        .await
        .expect("set agent owner");
    let banned = f.person().await;
    ban_member(&f.db.pool, f.community, &banned, &OPERATOR, None, None)
        .await
        .expect("ban");
    let agent_of_banned = f.person().await;
    set_agent_owner(&f.db.pool, f.community, &agent_of_banned, &banned)
        .await
        .expect("set agent owner");

    let operator = OPERATOR.to_vec();
    ensure_user(&f.db.pool, f.community, &operator)
        .await
        .expect("operator user record");

    for (receiver, refusal) in [
        (&operator, OwnerGrantRefusal::Staff),
        (&unknown, OwnerGrantRefusal::NoUserRecord),
        (&agent, OwnerGrantRefusal::Agent),
        (&agent_of_banned, OwnerGrantRefusal::Agent),
        (&banned, OwnerGrantRefusal::Banned),
        (&owner, OwnerGrantRefusal::AlreadyOwner),
    ] {
        assert_eq!(
            f.grant(Uuid::new_v4(), channel, receiver, None).await,
            OwnerGrant::Refused(refusal)
        );
    }
    assert!(f.notices(channel).await.is_empty());
}

/// A by-name request replays by the name it gave, even after a rename;
/// a different selector under the same request id conflicts.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_by_name_request_replays_after_a_rename() {
    let f = fixture().await;
    let name = format!("rename-{}", Uuid::new_v4());
    let channel = f.channel(&name, "stream", &[]).await;
    let person = f.person().await;
    let request_id = Uuid::new_v4();
    let request = f.request(request_id, &person, ChannelSelector::Name(&name));
    let receipt = granted(
        f.db.grant_channel_owner(
            Scope::Channel(f.community, channel),
            &OwnerGrantInput {
                request,
                channel_id: channel,
            },
        )
        .await
        .expect("grant"),
    );
    assert_eq!(receipt.channel_id, channel);
    sqlx::query("UPDATE channels SET name = 'renamed' WHERE community_id = $1 AND id = $2")
        .bind(f.community.as_uuid())
        .bind(channel)
        .execute(&f.db.pool)
        .await
        .expect("rename");

    assert_eq!(f.find(request).await, Some(OwnerGrant::Replayed(receipt)));
    for other in [
        ChannelSelector::Name("renamed"),
        ChannelSelector::Id(channel),
    ] {
        assert_eq!(
            f.find(f.request(request_id, &person, other)).await,
            Some(OwnerGrant::RequestIdReused)
        );
    }
    assert_eq!(
        f.find(f.request(Uuid::new_v4(), &person, ChannelSelector::Name(&name)))
            .await,
        None
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn dms_groups_solo_workflow_system_and_archived_channels_are_refused() {
    let f = fixture().await;
    let person = f.person().await;
    let archived = f.channel("archived", "stream", &[]).await;
    sqlx::query("UPDATE channels SET archived_at = now() WHERE community_id = $1 AND id = $2")
        .bind(f.community.as_uuid())
        .bind(archived)
        .execute(&f.db.pool)
        .await
        .expect("archive");
    let excluded = [
        f.channel("dm", "dm", &[]).await,
        f.channel("group", "group", &[]).await,
        f.channel("workflow", "workflow", &[]).await,
        f.channel("config", "system", &[]).await,
        f.channel("solo", "stream", &["buzz.solo"]).await,
        archived,
        Uuid::new_v4(),
    ];
    for channel in excluded {
        assert_eq!(
            f.grant(Uuid::new_v4(), channel, &person, None).await,
            OwnerGrant::Refused(OwnerGrantRefusal::ChannelNotGrantable),
            "{channel}"
        );
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_grant_is_finished_at_commit_so_the_action_recovery_worker_never_claims_it() {
    let f = fixture().await;
    let channel = f.channel("recovery", "stream", &[]).await;
    let person = f.person().await;
    let receipt = granted(f.grant(Uuid::new_v4(), channel, &person, None).await);

    let (state, marker): (String, Option<String>) =
        sqlx::query_as("SELECT state, step_marker FROM relay_admin_actions WHERE id = $1")
            .bind(receipt.action_id)
            .fetch_one(&f.db.pool)
            .await
            .expect("read action");
    assert_eq!(
        (state.as_str(), marker.as_deref()),
        ("succeeded", Some("artifacts_done"))
    );
    let claimed = claim_stranded_action_batch(
        &f.db.pool,
        "test",
        chrono::Utc::now() + chrono::Duration::seconds(60),
        1000,
    )
    .await
    .expect("claim stranded");
    assert!(claimed.iter().all(|c| c.record.id != receipt.action_id));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_name_finds_grantable_channels_only() {
    let f = fixture().await;
    let name = format!("dup-{}", Uuid::new_v4().simple());
    let first = f.channel(&name, "stream", &[]).await;
    f.channel(&name, "stream", &["buzz.solo"]).await;
    f.channel(&name, "dm", &[]).await;
    let named = |name: String| {
        let db = &f.db;
        let community = f.community;
        async move {
            db.grantable_channels_named(Scope::Community(community), &name)
                .await
                .expect("find by name")
        }
    };

    let one = named(name.clone()).await;
    assert_eq!(one.iter().map(|c| c.id).collect::<Vec<_>>(), vec![first]);
    let second = f.channel(&name, "forum", &[]).await;
    let several = named(name.clone()).await;
    assert_eq!(
        several.iter().map(|c| c.id).collect::<Vec<_>>(),
        vec![first, second]
    );
    assert_eq!(several[0].created_by, vec![9u8; 32]);
    assert!(named(format!("none-{}", Uuid::new_v4().simple()))
        .await
        .is_empty());
}
