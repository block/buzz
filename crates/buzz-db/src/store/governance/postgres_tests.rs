//! Both Git authorization routes at the database policy boundary.
use super::*;

#[path = "authority_lock_tests.rs"]
mod authority_lock_postgres_tests;

struct Fixture {
    db: Db,
    community: CommunityId,
    channel: Uuid,
    next: Uuid,
    repo: RepoCoordinate,
    owner: Keys,
    agent: Keys,
}

impl Fixture {
    async fn new() -> Self {
        let db = Db::new(&crate::DbConfig {
            database_url: crate::test_support::database_url(),
            max_connections: 3,
            min_connections: 1,
            ..Default::default()
        })
        .await
        .expect("connect");
        let community = CommunityId::from_uuid(Uuid::new_v4());
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1,$2)")
            .bind(community.as_uuid())
            .bind(format!("git-authority-{}.example", community.as_uuid()))
            .execute(db.pool())
            .await
            .expect("community");
        let owner = Keys::generate();
        let agent = Keys::generate();
        sqlx::query("INSERT INTO users (community_id,pubkey,agent_owner_pubkey) VALUES ($1,$2,$3)")
            .bind(community.as_uuid())
            .bind(agent.public_key().as_bytes())
            .bind(owner.public_key().as_bytes())
            .execute(db.pool())
            .await
            .expect("agent");
        let channel = Uuid::new_v4();
        let next = Uuid::new_v4();
        for ch in [channel, next] {
            sqlx::query("INSERT INTO channels (community_id,id,name,channel_type,visibility,created_by) VALUES ($1,$2,$3,'stream','private',$4)")
                .bind(community.as_uuid()).bind(ch).bind(ch.to_string())
                .bind(owner.public_key().as_bytes()).execute(db.pool()).await.expect("channel");
        }
        let repo = RepoCoordinate {
            owner: owner.public_key().to_hex(),
            name: "authority".into(),
        };
        crate::git_repo::reserve_repo_name(db.pool(), community, &repo.name, &repo.owner)
            .await
            .expect("repo");
        let announcement = EventBuilder::new(Kind::Custom(30617), "")
            .tags([
                Tag::parse(["d", &repo.name]).expect("d tag"),
                Tag::parse(["buzz-channel", &channel.to_string()]).expect("channel tag"),
            ])
            .sign_with_keys(&owner)
            .expect("announcement");
        db.insert_event(crate::Scope::Channel(community, channel), &announcement)
            .await
            .expect("insert announcement");
        Self {
            db,
            community,
            channel,
            next,
            repo,
            owner,
            agent,
        }
    }

    async fn role(&self, channel: Uuid, key: &Keys, role: Option<&str>) {
        sqlx::query(
            "DELETE FROM channel_members WHERE community_id=$1 AND channel_id=$2 AND pubkey=$3",
        )
        .bind(self.community.as_uuid())
        .bind(channel)
        .bind(key.public_key().as_bytes())
        .execute(self.db.pool())
        .await
        .expect("remove membership");
        if let Some(role) = role {
            sqlx::query("INSERT INTO channel_members (community_id,channel_id,pubkey,role) VALUES ($1,$2,$3,$4::member_role)")
                .bind(self.community.as_uuid()).bind(channel).bind(key.public_key().as_bytes())
                .bind(role).execute(self.db.pool()).await.expect("membership");
        }
    }

    /// Record a grant from `issuer` to the agent, as an accepted command
    /// would, lapsing `expires_in` seconds from now (negative: already
    /// lapsed; `None`: never). Returns when it lapses.
    async fn give(
        &self,
        issuer: &Keys,
        level: &str,
        repo: Option<&RepoCoordinate>,
        expires_in: Option<i64>,
    ) -> Option<i64> {
        sqlx::query_scalar(
            "INSERT INTO git_grants (community_id, grant_event_id, owner_pubkey, agent_pubkey, \
             repo_owner, repo_id, level, created_at, expires_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, clock_timestamp() - interval '20 seconds', \
             clock_timestamp() + make_interval(secs => $8::bigint)) \
             RETURNING floor(extract(epoch from expires_at))::bigint",
        )
        .bind(self.community.as_uuid())
        .bind(hex::encode(Keys::generate().public_key().to_bytes()))
        .bind(issuer.public_key().as_bytes())
        .bind(self.agent.public_key().as_bytes())
        .bind(repo.map(|r| &r.owner))
        .bind(repo.map(|r| &r.name))
        .bind(level)
        .bind(expires_in)
        .fetch_one(self.db.pool())
        .await
        .expect("grant")
    }

    /// Give the agent exactly this one grant from its owner.
    async fn only(&self, level: &str, repo: Option<&RepoCoordinate>, expires_in: i64) -> i64 {
        self.clear().await;
        self.give(&self.owner, level, repo, Some(expires_in))
            .await
            .expect("bounded")
    }

    async fn clear(&self) {
        sqlx::query("DELETE FROM git_grants WHERE community_id = $1")
            .bind(self.community.as_uuid())
            .execute(self.db.pool())
            .await
            .expect("clear grants");
    }

    async fn check(&self, read: bool, manage: bool, why: &str) {
        let mut tx = self
            .db
            .begin_event_write_transaction(crate::WriteScope::Community(self.community))
            .await
            .expect("tx");
        let id = DocumentId::Rules(self.repo.clone());
        assert_eq!(
            authorize_read(&mut tx, &id, self.agent.public_key().as_bytes(), true)
                .await
                .is_ok(),
            read,
            "read: {why}"
        );
        assert_eq!(
            repo_admin(
                &mut tx,
                &self.repo,
                self.agent.public_key().as_bytes(),
                self.channel,
                true,
                true,
            )
            .await
            .expect("admin"),
            manage,
            "manage: {why}"
        );
        tx.rollback().await.expect("rollback");
    }

    async fn admission_outcomes(&self, open: bool) -> [bool; 4] {
        let read = self
            .db
            .governance_head(
                self.community,
                &DocumentId::Rules(self.repo.clone()),
                self.agent.public_key().as_bytes(),
                open,
            )
            .await
            .is_ok();
        let receipts = self
            .db
            .git_receipts(
                self.community,
                &self.repo,
                self.agent.public_key().as_bytes(),
                None,
                10,
                open,
            )
            .await
            .is_ok();
        let mut writes = Vec::new();
        for (id, body) in [
            (
                DocumentId::Rules(self.repo.clone()),
                r#"{"version":1,"body":{"type":"rules","rules":[]}}"#.to_owned(),
            ),
            (
                DocumentId::Bind(self.repo.clone()),
                serde_json::json!({"version":1,"body":{"type":"bind","channel":self.next}})
                    .to_string(),
            ),
        ] {
            let event = buzz_core::governance::command_builder(
                *self.community.as_uuid(),
                &id,
                &ExpectedHead::Absent,
                &body,
            )
            .expect("command")
            .sign_with_keys(&self.agent)
            .expect("sign");
            let mut tx = self
                .db
                .begin_event_write_transaction(crate::WriteScope::Community(self.community))
                .await
                .expect("tx");
            fence_authority_write(&mut tx, &id).await.expect("fence");
            writes.push(
                self.db
                    .prepare_governance_command(&mut tx, &event, &self.owner, open, None)
                    .await
                    .is_ok(),
            );
            tx.rollback().await.expect("rollback");
        }
        [read, receipts, writes[0], writes[1]]
    }

    async fn prepare(&self, bind: bool) -> Result<Prepared> {
        let (id, body) = if bind {
            (
                DocumentId::Bind(self.repo.clone()),
                serde_json::json!({"version":1,"body":{"type":"bind","channel":self.next}})
                    .to_string(),
            )
        } else {
            (
                DocumentId::Rules(self.repo.clone()),
                r#"{"version":1,"body":{"type":"rules","rules":[]}}"#.into(),
            )
        };
        let event = buzz_core::governance::command_builder(
            *self.community.as_uuid(),
            &id,
            &ExpectedHead::Absent,
            &body,
        )
        .expect("command")
        .sign_with_keys(&self.agent)
        .expect("sign");
        let mut tx = self
            .db
            .begin_event_write_transaction(crate::WriteScope::Community(self.community))
            .await
            .expect("tx");
        fence_authority_write(&mut tx, &id).await.expect("fence");
        let prepared = self
            .db
            .prepare_governance_command(&mut tx, &event, &self.owner, true, None)
            .await;
        tx.rollback().await.expect("rollback");
        prepared
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn membership_and_delegation_independently_authorize_repo_documents() {
    let f = Fixture::new().await;
    // An agent's own role works without its owner being in the channel.
    for (role, read, manage) in [
        (None, false, false),
        (Some("guest"), true, false),
        (Some("bot"), true, false),
        (Some("admin"), true, true),
    ] {
        f.role(f.channel, &f.agent, role).await;
        f.check(read, manage, &format!("own {role:?}")).await;
    }
    let repo = f.repo.clone();
    let elsewhere = RepoCoordinate {
        name: "elsewhere".into(),
        ..repo.clone()
    };
    // A narrower, lapsed or unrelated grant cannot revoke independent admin.
    for (level, scope, expires_in) in [
        ("read", Some(&repo), 600),
        ("manage", Some(&repo), -1),
        ("manage", Some(&elsewhere), 600),
    ] {
        f.only(level, scope, expires_in).await;
        f.check(true, true, level).await;
        assert_eq!(f.prepare(false).await.expect("rules").valid_until, None);
    }
    // Removing membership leaves only delegation, capped by the owner.
    f.role(f.channel, &f.agent, None).await;
    f.only("manage", Some(&repo), 600).await;
    f.check(false, false, "owner absent").await;
    f.role(f.channel, &f.owner, Some("guest")).await;
    f.check(true, false, "owner guest").await;
    f.role(f.channel, &f.owner, Some("admin")).await;
    f.only("read", Some(&repo), 600).await;
    f.check(true, false, "read grant").await;
    f.only("push", Some(&repo), 600).await;
    f.check(true, false, "push grant").await;
    // The cap is this grant's own expiry: an earlier grant's can differ by a
    // second when the clock crosses a boundary between the two inserts.
    let manage = f.only("manage", Some(&repo), 600).await;
    f.check(true, true, "manage grant").await;
    assert_eq!(
        f.prepare(false).await.expect("delegated rules").valid_until,
        Some(manage)
    );
    for (scope, expires_in) in [(Some(&repo), -1), (Some(&elsewhere), 600)] {
        f.only("manage", scope, expires_in).await;
        f.check(false, false, "lapsed or elsewhere").await;
    }
    // Only the recorded owner's grants count.
    f.clear().await;
    f.give(&Keys::generate(), "manage", Some(&repo), Some(600))
        .await;
    f.check(false, false, "another issuer").await;
    // An unbounded grant counts while the community sets no lifetime cap.
    f.clear().await;
    f.give(&f.owner, "manage", Some(&repo), None).await;
    f.check(true, true, "unbounded").await;
    assert_eq!(f.prepare(false).await.expect("unbounded").valid_until, None);
    // A wildcard still needs the recorded owner's channel role.
    f.only("manage", None, 600).await;
    f.check(true, true, "wildcard").await;
    f.role(f.channel, &f.owner, None).await;
    f.check(false, false, "wildcard, owner absent").await;

    // Owner bans override both routes, including the agent's independent role.
    f.role(f.channel, &f.owner, Some("admin")).await;
    f.role(f.channel, &f.agent, Some("admin")).await;
    sqlx::query("INSERT INTO community_bans (community_id,pubkey,banned,actor_pubkey) VALUES ($1,$2,true,$2)")
        .bind(f.community.as_uuid()).bind(f.owner.public_key().as_bytes())
        .execute(f.db.pool()).await.expect("ban");
    f.check(false, false, "owner banned").await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn reannouncement_uses_stored_channel_for_unpinned_repo() {
    let f = Fixture::new().await;
    // The fixture stores a legacy announcement without setting the pin.
    assert_eq!(
        f.db.git_repo_channel(f.community, &f.repo, None)
            .await
            .unwrap(),
        None,
    );
    for (offset, channel) in [(1, Some(f.next)), (2, None), (3, Some(f.channel))] {
        let mut builder = EventBuilder::new(Kind::Custom(30617), "updated")
            .tag(Tag::parse(["d", &f.repo.name]).expect("d tag"))
            .custom_created_at(Timestamp::from(Timestamp::now().as_secs() + offset));
        if let Some(channel) = channel {
            builder = builder
                .tag(Tag::parse(["buzz-channel", &channel.to_string()]).expect("channel tag"));
        }
        let event = builder.sign_with_keys(&f.owner).expect("announcement");
        let result = f
            .db
            .store_git_repo_announcement(f.community, &event, &f.repo.name, channel, 10, |_| {
                panic!("an existing repository does not create initial state")
            })
            .await;
        if channel == Some(f.channel) {
            assert!(result.expect("same-channel update").inserted);
        } else {
            assert!(
                matches!(result, Err(DbError::GitAnnouncementRejected(ref reason))
                    if reason.contains(&f.channel.to_string())),
                "legacy binding must be preserved when announcing {channel:?}"
            );
        }
    }
    assert_eq!(
        f.db.git_repo_channel(f.community, &f.repo, None)
            .await
            .unwrap(),
        Some(f.channel),
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn bind_refuses_an_archived_destination_and_allows_leaving_one() {
    let f = Fixture::new().await;
    f.role(f.channel, &f.agent, Some("admin")).await;
    f.role(f.next, &f.agent, Some("admin")).await;
    f.prepare(true).await.expect("open destination");

    let source = crate::Scope::Channel(f.community, f.channel);
    let destination = crate::Scope::Channel(f.community, f.next);
    f.db.archive_channel(destination.clone())
        .await
        .expect("archive destination");
    assert!(
        matches!(f.prepare(true).await, Err(DbError::AccessDenied(ref reason))
            if reason.contains("closed channel")),
        "an admin cannot bind into an archived channel"
    );

    f.db.unarchive_channel(destination)
        .await
        .expect("reopen destination");
    f.db.archive_channel(source).await.expect("archive source");
    f.prepare(true).await.expect("leaving an archived channel");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn bind_state_names_the_destination_channel() {
    let f = Fixture::new().await;
    f.role(f.channel, &f.agent, Some("admin")).await;
    f.role(f.next, &f.agent, Some("admin")).await;

    let prepared = f.prepare(true).await.expect("bind command");
    assert_eq!(
        prepared
            .state
            .tags
            .iter()
            .find(|tag| tag.as_slice().first().is_some_and(|name| name == "h"))
            .map(|tag| tag.as_slice()),
        Some(Tag::parse(["h", &f.next.to_string()]).unwrap().as_slice()),
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn rebind_requires_direct_destination_admin_and_allows_delegated_source_admin() {
    let f = Fixture::new().await;
    f.role(f.channel, &f.agent, Some("admin")).await;
    f.role(f.next, &f.owner, Some("admin")).await;
    let repo = f.repo.clone();
    for scope in [Some(&repo), None] {
        f.only("manage", scope, 600).await;
        assert!(
            matches!(f.prepare(true).await, Err(DbError::AccessDenied(_))),
            "destination admin must be held directly with {scope:?}"
        );
    }

    f.clear().await;
    f.role(f.channel, &f.agent, None).await;
    f.role(f.channel, &f.owner, Some("admin")).await;
    f.role(f.next, &f.agent, Some("admin")).await;
    assert!(matches!(
        f.prepare(true).await,
        Err(DbError::AccessDenied(_))
    ));
    let manage = f.only("manage", Some(&repo), 600).await;
    assert_eq!(
        f.prepare(true)
            .await
            .expect("delegated source with direct destination")
            .valid_until,
        Some(manage)
    );

    f.role(f.channel, &f.agent, Some("admin")).await;
    f.only("manage", Some(&repo), -1).await;
    assert_eq!(
        f.prepare(true)
            .await
            .expect("direct admin of both channels")
            .valid_until,
        None
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn closed_git_governance_requires_the_recorded_owners_admission() {
    let f = Fixture::new().await;
    // The agent is admitted itself and independently administers both channels.
    // Its unbanned owner is intentionally absent from relay_members.
    sqlx::query("INSERT INTO relay_members (community_id,pubkey,role) VALUES ($1,$2,'member')")
        .bind(f.community.as_uuid())
        .bind(f.agent.public_key().to_hex())
        .execute(f.db.pool())
        .await
        .expect("admit agent");
    for ch in [f.channel, f.next] {
        f.role(ch, &f.agent, Some("admin")).await;
    }
    assert_eq!(
        f.admission_outcomes(false).await,
        [false; 4],
        "closed: owner not admitted (read, receipts, rules, bind)"
    );
    assert_eq!(
        f.admission_outcomes(true).await,
        [true; 4],
        "open community admits the unbanned owner"
    );
    sqlx::query("INSERT INTO relay_members (community_id,pubkey,role) VALUES ($1,$2,'member')")
        .bind(f.community.as_uuid())
        .bind(f.owner.public_key().to_hex())
        .execute(f.db.pool())
        .await
        .expect("admit owner");
    assert_eq!(
        f.admission_outcomes(false).await,
        [true; 4],
        "closed community now admits the owner"
    );
    sqlx::query("DELETE FROM relay_members WHERE community_id=$1 AND pubkey=$2")
        .bind(f.community.as_uuid())
        .bind(f.owner.public_key().to_hex())
        .execute(f.db.pool())
        .await
        .expect("remove owner");
    assert_eq!(
        f.admission_outcomes(false).await,
        [false; 4],
        "removing owner admission revokes all Git policy routes"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn governance_routes_require_the_whole_owner_chain() {
    let f = Fixture::new().await;
    // The agent's owner is itself an agent, owned by `top`.
    let top = Keys::generate();
    sqlx::query("INSERT INTO users (community_id,pubkey,agent_owner_pubkey) VALUES ($1,$2,$3)")
        .bind(f.community.as_uuid())
        .bind(f.owner.public_key().as_bytes())
        .bind(top.public_key().as_bytes())
        .execute(f.db.pool())
        .await
        .expect("owner's owner");
    for ch in [f.channel, f.next] {
        f.role(ch, &f.agent, Some("admin")).await;
    }
    let floor = || async {
        let mut tx =
            f.db.begin_event_write_transaction(crate::WriteScope::Community(f.community))
                .await
                .expect("tx");
        let read = authorize_read(
            &mut tx,
            &DocumentId::Floor,
            f.agent.public_key().as_bytes(),
            true,
        )
        .await
        .is_ok();
        tx.rollback().await.expect("rollback");
        read
    };
    assert_eq!(
        f.admission_outcomes(true).await,
        [true; 4],
        "chain admitted"
    );
    assert!(floor().await, "chain admitted: floor read");
    for key in [&f.owner, &f.agent] {
        sqlx::query("INSERT INTO relay_members (community_id,pubkey,role) VALUES ($1,$2,'admin')")
            .bind(f.community.as_uuid())
            .bind(key.public_key().to_hex())
            .execute(f.db.pool())
            .await
            .expect("community admin");
    }
    let community_writes = || async {
        let mut allowed = Vec::new();
        for (id, body) in [
            (
                DocumentId::Floor,
                r#"{"version":1,"body":{"type":"floor","rules":[],"labels":{},"max_grant_seconds":3600}}"#,
            ),
            (
                DocumentId::Trusted,
                r#"{"version":1,"body":{"type":"trusted","checks":{}}}"#,
            ),
            (
                DocumentId::Labels(f.repo.clone()),
                r#"{"version":1,"body":{"type":"labels","values":{}}}"#,
            ),
        ] {
            let event = buzz_core::governance::command_builder(
                *f.community.as_uuid(),
                &id,
                &ExpectedHead::Absent,
                body,
            )
            .expect("command")
            .sign_with_keys(&f.agent)
            .expect("sign");
            let mut tx =
                f.db.begin_event_write_transaction(crate::WriteScope::Community(f.community))
                    .await
                    .expect("tx");
            fence_authority_write(&mut tx, &id).await.expect("fence");
            let command = Command::parse(&event).expect("parse");
            allowed.push(
                authorize(&mut tx, &command, f.agent.public_key().as_bytes(), true)
                    .await
                    .is_ok(),
            );
            tx.rollback().await.expect("rollback");
        }
        allowed
    };
    assert_eq!(
        community_writes().await,
        [true; 3],
        "chain admitted: floor, trusted and labels writes"
    );
    sqlx::query("INSERT INTO community_bans (community_id,pubkey,banned,actor_pubkey) VALUES ($1,$2,true,$2)")
        .bind(f.community.as_uuid()).bind(top.public_key().as_bytes())
        .execute(f.db.pool()).await.expect("ban top");
    assert_eq!(
        f.admission_outcomes(true).await,
        [false; 4],
        "top owner banned (read, receipts, rules, bind)"
    );
    assert!(!floor().await, "top owner banned: floor read");
    assert_eq!(
        community_writes().await,
        [false; 3],
        "top owner banned: floor, trusted and labels writes"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_writer_reads_and_manages_no_governance_even_with_its_owners_grant() {
    let f = Fixture::new().await;
    f.role(f.channel, &f.owner, Some("admin")).await;
    f.only("manage", Some(&f.repo), 600).await;
    f.role(f.channel, &f.agent, None).await;
    f.check(true, true, "delegated manage, no own role").await;
    // The channel made the agent write-only: the grant no longer lifts it.
    f.role(f.channel, &f.agent, Some("writer")).await;
    f.check(false, false, "writer with a manage grant").await;

    // A writer role is no place in the community for community documents.
    let key = Keys::generate();
    let read = |key: Keys| {
        let f = &f;
        async move {
            let mut tx =
                f.db.begin_event_write_transaction(crate::WriteScope::Community(f.community))
                    .await
                    .expect("tx");
            let ok = authorize_read(
                &mut tx,
                &DocumentId::Floor,
                key.public_key().as_bytes(),
                true,
            )
            .await
            .is_ok();
            tx.rollback().await.expect("rollback");
            ok
        }
    };
    f.role(f.channel, &key, Some("writer")).await;
    assert!(!read(key.clone()).await, "a writer is no community member");
    f.role(f.channel, &key, Some("guest")).await;
    assert!(read(key).await, "a guest is");
}
