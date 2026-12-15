use super::*;
use buzz_core::CommunityId;
use nostr::JsonUtil;

async fn saved_lists(pool: &PgPool) -> Value {
    sqlx::query_scalar("SELECT COALESCE(jsonb_agg(to_jsonb(e) ORDER BY community_id,kind,channel_id,created_at,id),'[]') FROM events e WHERE kind IN (39000,39001,39002)")
        .fetch_one(pool).await.unwrap()
}

async fn seed_lists(f: &Fixture) {
    // Include a DM (its metadata contains members), an admin removal, an empty
    // active roster, and the relay itself in a roster (self-tagging).
    sqlx::query("UPDATE channels SET channel_type='dm' WHERE name='fixture-1'")
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE channel_members SET role='owner' WHERE pubkey=decode($1,'hex')")
        .bind(TARGET)
        .execute(&f.pool)
        .await
        .unwrap();
    let signer = nostr::Keys::parse(&format!("{:064x}", 1)).unwrap();
    let channels: Vec<(Uuid, Uuid)> =
        sqlx::query_as("SELECT community_id,id FROM channels ORDER BY community_id,id")
            .fetch_all(&f.pool)
            .await
            .unwrap();
    for (community, channel) in channels {
        let mut tx = crate::begin_community_event_write_transaction(
            &f.pool,
            crate::WriteScope::Community(CommunityId::from_uuid(community)),
            crate::observability::WriterOperation::EventWrite,
        )
        .await
        .unwrap();
        for kind in [39000, 39001, 39002] {
            crate::replaceable::take_replacement_lock(
                &mut tx,
                kind,
                &signer.public_key().to_bytes(),
                Some(channel),
            )
            .await
            .unwrap();
        }
        crate::channel_members::acquire_channel_membership_lock(
            tx.conn(),
            CommunityId::from_uuid(community),
            channel,
        )
        .await
        .unwrap();
        memberships::rebuild(&mut tx, channel, &signer)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
}

async fn assert_current_lists(f: &Fixture) {
    let rows: Vec<Value> = sqlx::query_scalar("SELECT jsonb_build_object('id',encode(id,'hex'),'pubkey',encode(pubkey,'hex'),'created_at',extract(epoch FROM created_at)::bigint,'kind',kind,'tags',tags,'content',content,'sig',encode(sig,'hex')) FROM events WHERE community_id=$1 AND kind IN (39000,39001,39002) AND deleted_at IS NULL ORDER BY channel_id,kind")
        .bind(f.options.community).fetch_all(&f.pool).await.unwrap();
    assert_eq!(rows.len(), 9);
    for row in rows {
        let event = nostr::Event::from_json(row.to_string()).unwrap();
        event.verify().unwrap();
        let channel = Uuid::parse_str(event.tags.identifier().unwrap()).unwrap();
        let roster: Vec<(String,String)> = sqlx::query_as("SELECT encode(pubkey,'hex'),role::text FROM channel_members WHERE community_id=$1 AND channel_id=$2 AND removed_at IS NULL ORDER BY pubkey")
            .bind(f.options.community).bind(channel).fetch_all(&f.pool).await.unwrap();
        let kind = row["kind"].as_i64().unwrap();
        let expected: BTreeSet<_> = roster
            .into_iter()
            .filter(|(_, role)| kind != 39001 || matches!(role.as_str(), "owner" | "admin"))
            .map(|(key, role)| {
                if kind == 39002 {
                    json!(["p", key, "", role]).to_string()
                } else if kind == 39001 {
                    json!(["p", key, role]).to_string()
                } else {
                    json!(["p", key]).to_string()
                }
            })
            .collect();
        let actual: BTreeSet<_> = row["tags"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| t[0] == "p")
            .map(Value::to_string)
            .collect();
        if kind != 39000
            || row["tags"]
                .as_array()
                .unwrap()
                .contains(&json!(["t", "dm"]))
        {
            assert_eq!(actual, expected);
        } else {
            assert!(actual.is_empty());
        }
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn signed_lists_rollback_on_write_failure_then_resume_without_changing_other_community() {
    journey().await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn migration_schema_signed_lists_rollback_and_resume() {
    let pool = PgPool::connect(&crate::test_support::database_url())
        .await
        .unwrap();
    Db::from_pool(pool.clone()).migrate().await.unwrap();
    pool.close().await;
    journey().await;
}

async fn journey() {
    let mut f = Fixture::new().await;
    seed_lists(&f).await;
    let before = f.snapshot().await;
    let lists = saved_lists(&f.pool).await;
    f.run(ExecutionMode::ReadOnly, &mut Vec::new())
        .await
        .unwrap();
    assert_eq!(f.snapshot().await, before);
    assert_eq!(saved_lists(&f.pool).await, lists);
    // Neither missing nor wrong key may delete even an earlier token batch.
    for signer in [
        None,
        Some(nostr::Keys::parse(&format!("{:064x}", 2)).unwrap()),
    ] {
        let mut store = Db::from_pool(f.pool.clone()).user_deletion_store();
        if let Some(signer) = signer {
            store = store.with_account_snapshot_signer(signer);
        }
        assert!(store
            .run_account_batches(&f.options, ExecutionMode::Delete, &mut Vec::new(), None)
            .await
            .is_err());
        assert_eq!(f.snapshot().await, before);
    }
    // Fail the LAST list insert after membership removal and two successful
    // list writes on that transaction. No test-only branch in production.
    sqlx::query("ALTER TABLE events ADD CONSTRAINT account_test_reject_members CHECK (kind<>39002) NOT VALID")
        .execute(&f.pool).await.unwrap();
    assert!(f
        .run(ExecutionMode::Delete, &mut Vec::new())
        .await
        .unwrap_err()
        .to_string()
        .contains("account_test_reject_members"));
    assert_eq!(
        f.snapshot().await["channel_members"],
        before["channel_members"]
    );
    assert_eq!(saved_lists(&f.pool).await, lists);
    sqlx::query("ALTER TABLE events DROP CONSTRAINT account_test_reject_members")
        .execute(&f.pool)
        .await
        .unwrap();
    // Interrupt the process while its last list is blocked, after the other
    // list replacements and membership DELETE ran but before COMMIT.
    let mut blocker = f.pool.begin().await.unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await
        .unwrap();
    sqlx::query("SELECT id FROM events WHERE community_id=$1 AND kind=39002 AND deleted_at IS NULL FOR UPDATE")
        .bind(f.options.community).fetch_all(&mut *blocker).await.unwrap();
    let store = f.store();
    let options = AccountBatchOptions {
        community: f.options.community,
        pubkey: TARGET.into(),
        batch_size: 2,
        max_items: 1000,
    };
    let task = tokio::spawn(async move {
        store
            .run_account_batches(&options, ExecutionMode::Delete, &mut Vec::new(), None)
            .await
    });
    let reached = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let blocked: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname=current_database() AND $1=ANY(pg_blocking_pids(pid)))")
                .bind(pid).fetch_one(&f.pool).await.unwrap();
            if blocked { break; }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }).await;
    task.abort();
    let stopped = task.await;
    blocker.rollback().await.unwrap();
    reached.unwrap();
    assert!(stopped.unwrap_err().is_cancelled());
    assert_eq!(
        f.snapshot().await["channel_members"],
        before["channel_members"]
    );
    assert_eq!(saved_lists(&f.pool).await, lists);
    // One channel commits, then the command stops. Its lists must already agree
    // with its table; channels not yet processed still agree with theirs.
    f.options.max_items = 1;
    let partial = f.run(ExecutionMode::Delete, &mut Vec::new()).await.unwrap();
    assert_eq!(partial.items, 1);
    assert!(!partial.supported_scope_exhausted);
    assert_current_lists(&f).await;
    f.options.max_items = 1000;
    f.run(ExecutionMode::Delete, &mut Vec::new()).await.unwrap();
    assert_current_lists(&f).await;
    let after = saved_lists(&f.pool).await;
    let other = |v: &Value| {
        v.as_array()
            .unwrap()
            .iter()
            .filter(|r| r["community_id"] == f.other.to_string())
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(other(&after), other(&lists));
    assert!(after
        .as_array()
        .unwrap()
        .iter()
        .filter(
            |r| r["community_id"] == f.options.community.to_string() && r["deleted_at"].is_null()
        )
        .all(|r| !r["tags"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t[0] == "p" && t[1] == TARGET)));
    assert_eq!(
        f.run(ExecutionMode::Delete, &mut Vec::new())
            .await
            .unwrap()
            .items,
        0
    );
    assert_eq!(saved_lists(&f.pool).await, after);
    // Old channel deletion leaves member rows. Account cleanup must finish
    // without bringing that channel's discovery lists back to life.
    let deleted: Uuid=sqlx::query_scalar("UPDATE channels SET deleted_at=now() WHERE community_id=$1 AND name='fixture-3' RETURNING id")
        .bind(f.other).fetch_one(&f.pool).await.unwrap();
    f.options.community = f.other;
    f.run(ExecutionMode::Delete, &mut Vec::new()).await.unwrap();
    let heads: i64=sqlx::query_scalar("SELECT count(*) FROM events WHERE community_id=$1 AND channel_id=$2 AND kind IN (39000,39001,39002) AND deleted_at IS NULL")
        .bind(f.other).bind(deleted).fetch_one(&f.pool).await.unwrap();
    assert_eq!(heads, 0);
}

/// Account deletion removes the account's memberships everywhere except in a
/// channel with a membership authority, where only the authority's list
/// changes who is in it: the row stays, the run finishes, and every ordinary
/// channel is cleaned as before.
/// Mutation: drop `account_memberships!` from the `channel_members` operation
/// → RED (the sealed row is deleted).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn account_deletion_keeps_the_membership_rows_of_an_authority_channel() {
    let f = Fixture::new().await;
    let sealed: Uuid = sqlx::query_scalar("SELECT md5('1')::uuid")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE channels SET membership_authority = decode(repeat('ab', 32), 'hex') WHERE community_id = $1 AND id = $2")
        .bind(f.options.community)
        .bind(sealed)
        .execute(&f.pool)
        .await
        .unwrap();
    let rows = |channel_filter: &'static str| {
        let sql = format!(
            "SELECT count(*) FROM channel_members WHERE community_id = $1 AND pubkey = decode($2, 'hex') AND channel_id {channel_filter} $3"
        );
        let pool = f.pool.clone();
        let (community, sealed) = (f.options.community, sealed);
        async move {
            sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(sql))
                .bind(community)
                .bind(TARGET)
                .bind(sealed)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    assert_eq!(rows("=").await, 1);
    assert_eq!(rows("<>").await, 2);

    f.run(ExecutionMode::Delete, &mut Vec::new()).await.unwrap();

    assert_eq!(rows("=").await, 1, "the authority channel keeps the row");
    assert_eq!(rows("<>").await, 0, "ordinary channels are cleaned");
    let again = f.run(ExecutionMode::Delete, &mut Vec::new()).await.unwrap();
    assert_eq!(
        again.items, 0,
        "the rows left behind do not make the run resume forever"
    );
}

/// The preflight that guards relay-signed lists ignores a channel with a
/// membership authority: its list is signed by the authority, not the relay,
/// so it is neither a key mismatch nor a reason to demand the relay key when
/// that channel holds the only membership rows.
/// Mutation: drop the narrowing from the `has_members` query or the
/// authority exclusion from the `mismatch` query → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_preflight_ignores_lists_the_authority_signs() {
    let f = Fixture::new().await;
    let sealed: Uuid = sqlx::query_scalar("SELECT md5('1')::uuid")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    let authority = nostr::Keys::generate();
    sqlx::query(
        "UPDATE channels SET membership_authority = $3 WHERE community_id = $1 AND id = $2",
    )
    .bind(f.options.community)
    .bind(sealed)
    .bind(authority.public_key().to_bytes().as_slice())
    .execute(&f.pool)
    .await
    .unwrap();
    let list = nostr::EventBuilder::new(nostr::Kind::Custom(39002), "")
        .tags([nostr::Tag::identifier(sealed.to_string())])
        .sign_with_keys(&authority)
        .unwrap();
    sqlx::query("INSERT INTO events(community_id,id,pubkey,created_at,kind,tags,content,sig,channel_id) VALUES($1,$2,$3,now(),39002,$4,'',$5,$6)")
        .bind(f.options.community)
        .bind(list.id.to_bytes().as_slice())
        .bind(list.pubkey.to_bytes().as_slice())
        .bind(serde_json::to_value(&list.tags).unwrap())
        .bind(list.sig.serialize().as_slice())
        .bind(sealed)
        .execute(&f.pool)
        .await
        .unwrap();

    // Ordinary rows remain too, so the relay-signed checks run: the
    // authority's list in the other channel must not trip the key mismatch.
    f.run(ExecutionMode::Delete, &mut Vec::new()).await.unwrap();

    // With nothing but the sealed channel's rows left, no relay key is needed.
    let keyless = Db::from_pool(f.pool.clone()).user_deletion_store();
    keyless
        .run_account_batches(&f.options, ExecutionMode::Delete, &mut Vec::new(), None)
        .await
        .unwrap();
}

/// Account cleanup rebuilds a group's kind:39000 without reading the relay's
/// mentionable-groups switch, so it keeps whatever the live snapshot says: it
/// never turns `mentionable` on, keeps it where the relay advertised it, and
/// drops it for an archived group.
/// Mutation: build from the stored flag alone, or drop the archive check from
/// `group_metadata_tags` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn rebuild_never_advertises_a_group_the_relay_did_not() {
    let f = Fixture::new().await;
    let signer = nostr::Keys::parse(&format!("{:064x}", 1)).unwrap();
    let (community, channel): (Uuid, Uuid) =
        sqlx::query_as("SELECT community_id,id FROM channels ORDER BY community_id,id LIMIT 1")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    sqlx::query(
        "UPDATE channels SET channel_type='group', mentionable=true, handle='crew' \
         WHERE community_id=$1 AND id=$2",
    )
    .bind(community)
    .bind(channel)
    .execute(&f.pool)
    .await
    .unwrap();
    let rebuild = || async {
        let mut tx = crate::begin_community_event_write_transaction(
            &f.pool,
            crate::WriteScope::Community(CommunityId::from_uuid(community)),
            crate::observability::WriterOperation::EventWrite,
        )
        .await
        .unwrap();
        for kind in [39000, 39001, 39002] {
            crate::replaceable::take_replacement_lock(
                &mut tx,
                kind,
                &signer.public_key().to_bytes(),
                Some(channel),
            )
            .await
            .unwrap();
        }
        crate::channel_members::acquire_channel_membership_lock(
            tx.conn(),
            CommunityId::from_uuid(community),
            channel,
        )
        .await
        .unwrap();
        memberships::rebuild(&mut tx, channel, &signer)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    };
    let flagged = || async {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM events e, jsonb_array_elements(e.tags) AS tag \
             WHERE e.community_id=$1 AND e.channel_id=$2 AND e.kind=39000 \
               AND e.deleted_at IS NULL AND tag='[\"mentionable\"]'::jsonb)",
        )
        .bind(community)
        .bind(channel)
        .fetch_one(&f.pool)
        .await
        .unwrap()
    };

    rebuild().await;
    assert!(!flagged().await, "never turned on");

    // The relay advertised it: cleanup keeps it.
    sqlx::query(
        "UPDATE events SET tags = tags || '[[\"mentionable\"]]'::jsonb \
         WHERE community_id=$1 AND channel_id=$2 AND kind=39000 AND deleted_at IS NULL",
    )
    .bind(community)
    .bind(channel)
    .execute(&f.pool)
    .await
    .unwrap();
    rebuild().await;
    assert!(flagged().await, "kept where advertised");

    sqlx::query("UPDATE channels SET archived_at=NOW() WHERE community_id=$1 AND id=$2")
        .bind(community)
        .bind(channel)
        .execute(&f.pool)
        .await
        .unwrap();
    rebuild().await;
    assert!(!flagged().await, "an archived group is not advertised");
}

/// A channel handed back to the relay keeps the old authority's handoff list
/// live next to the relay's own lists. It is a list the relay served on the
/// authority's behalf, not a sign the relay's key changed, so neither the
/// preflight nor the per-channel check stops the account's cleanup.
/// Mutation: drop the `membership_authority_lists` exclusion from either
/// `mismatch` query → RED (the run fails with "relay signing key changed").
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_handoff_list_does_not_look_like_a_changed_relay_key() {
    let f = Fixture::new().await;
    seed_lists(&f).await;
    let sealed: Uuid = sqlx::query_scalar("SELECT md5('1')::uuid")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    let authority = nostr::Keys::generate();
    let handoff = nostr::EventBuilder::new(nostr::Kind::Custom(39002), "")
        .tags([nostr::Tag::identifier(sealed.to_string())])
        .sign_with_keys(&authority)
        .unwrap();
    sqlx::query("INSERT INTO events(community_id,id,pubkey,created_at,kind,tags,content,sig,channel_id) VALUES($1,$2,$3,now(),39002,$4,'',$5,$6)")
        .bind(f.options.community)
        .bind(handoff.id.to_bytes().as_slice())
        .bind(handoff.pubkey.to_bytes().as_slice())
        .bind(serde_json::to_value(&handoff.tags).unwrap())
        .bind(handoff.sig.serialize().as_slice())
        .bind(sealed)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO membership_authority_lists(community_id,channel_id,list_id,seq,created_at,members,handoff) VALUES($1,$2,$3,1,now(),'{}',TRUE)")
        .bind(f.options.community)
        .bind(sealed)
        .bind(handoff.id.to_bytes().as_slice())
        .execute(&f.pool)
        .await
        .unwrap();

    f.run(ExecutionMode::Delete, &mut Vec::new()).await.unwrap();

    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM channel_members WHERE community_id = $1 AND pubkey = decode($2, 'hex')")
        .bind(f.options.community)
        .bind(TARGET)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(left, 0);
    let live: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM events WHERE id = $1 AND deleted_at IS NULL)",
    )
    .bind(handoff.id.to_bytes().as_slice())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(live, "the authority's list stays served");
}

/// A list for `channel`, as the membership authority's lists are signed.
fn authority_list(
    community: Uuid,
    channel: Uuid,
    creator: &str,
    signer: &nostr::Keys,
    at: u64,
    members: &[(&str, &str)],
    next: Option<&str>,
) -> nostr::Event {
    let mut tags: Vec<Vec<String>> = vec![
        vec!["d".into(), channel.to_string()],
        vec!["t".into(), "stream".into()],
        vec!["P".into(), creator.into()],
        vec!["community".into(), community.to_string()],
    ];
    for (key, role) in members {
        tags.push(vec![
            "p".into(),
            (*key).into(),
            String::new(),
            (*role).into(),
        ]);
    }
    if let Some(next) = next {
        tags.push(vec!["membership_authority".into(), next.into()]);
    }
    nostr::UnsignedEvent::new(
        signer.public_key(),
        nostr::Timestamp::from(at),
        nostr::Kind::Custom(39002),
        tags.into_iter()
            .map(|tag| nostr::Tag::parse(tag).expect("tag")),
        "",
    )
    .sign_with_keys(signer)
    .expect("sign list")
}

/// An owner upgrades a channel naming another key, that key publishes, then
/// hands the channel back to the relay. The owner's upgrade list is still live
/// in the owner's own coordinate, as nothing but the owner's next list
/// replaces it, and the channel has no authority again. It is a list the relay
/// served on the authority's behalf, not a sign the relay's key changed, so the
/// account's cleanup goes ahead: the upgrade's history row must have been kept.
/// Mutation: record an upgrade as an ordinary row (not a handoff) in
/// `apply_authority_list` → RED (the run fails with "relay signing key differs").
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_upgrade_list_does_not_look_like_a_changed_relay_key() {
    let f = Fixture::new().await;
    seed_lists(&f).await;
    let (owner, service) = (nostr::Keys::generate(), nostr::Keys::generate());
    let owner_hex = owner.public_key().to_hex();
    let channel = Uuid::new_v4();
    sqlx::query("INSERT INTO channels(community_id,id,name,created_by) VALUES($1,$2,'upgraded',decode($3,'hex'))")
        .bind(f.options.community)
        .bind(channel)
        .bind(&owner_hex)
        .execute(&f.pool)
        .await
        .unwrap();
    for (key, role) in [(owner_hex.as_str(), "owner"), (TARGET, "member")] {
        sqlx::query("INSERT INTO channel_members(community_id,channel_id,pubkey,role) VALUES($1,$2,decode($3,'hex'),$4::member_role)")
            .bind(f.options.community)
            .bind(channel)
            .bind(key)
            .bind(role)
            .execute(&f.pool)
            .await
            .unwrap();
    }

    let relay = nostr::Keys::parse(&format!("{:064x}", 1)).unwrap();
    let policy = crate::membership_authority::AuthorityListPolicy {
        allow_upgrade: true,
        allow_handoff: true,
        mentionable_groups: true,
        relay_keys: &relay,
    };
    let db = Db::from_pool(f.pool.clone());
    let community_id = CommunityId::from_uuid(f.options.community);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let service_hex = service.public_key().to_hex();
    let roster = [(owner_hex.as_str(), "owner"), (TARGET, "member")];
    let upgrade = authority_list(
        f.options.community,
        channel,
        &owner_hex,
        &owner,
        now - 100,
        &roster,
        Some(&service_hex),
    );
    let first = authority_list(
        f.options.community,
        channel,
        &owner_hex,
        &service,
        now - 50,
        &roster,
        None,
    );
    let to_none = authority_list(
        f.options.community,
        channel,
        &owner_hex,
        &service,
        now - 10,
        &roster,
        Some("none"),
    );
    for list in [&upgrade, &first, &to_none] {
        let write = db
            .apply_authority_list(
                crate::Scope::Channel(community_id, channel),
                list,
                now,
                policy,
            )
            .await
            .unwrap();
        assert!(
            matches!(
                write,
                crate::membership_authority::AuthorityListWrite::Applied(_)
            ),
            "{write:?}"
        );
    }
    let authority: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT membership_authority FROM channels WHERE community_id = $1 AND id = $2",
    )
    .bind(f.options.community)
    .bind(channel)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(authority, None, "the channel is the relay's again");

    f.run(ExecutionMode::Delete, &mut Vec::new()).await.unwrap();

    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM channel_members WHERE community_id = $1 AND channel_id = $2 AND pubkey = decode($3, 'hex')")
        .bind(f.options.community)
        .bind(channel)
        .bind(TARGET)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(left, 0);
    let live: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM events WHERE id = $1 AND deleted_at IS NULL)",
    )
    .bind(upgrade.id.to_bytes().as_slice())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(live, "the owner's upgrade list stays served");
}
