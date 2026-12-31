use super::*;

/// Moves every head out of the incremental overlap, so a later delta carries
/// only what a channel change replays or removes.
async fn age_heads(f: &Fixture) {
    sqlx::query(
        "UPDATE artifact_heads SET modified_at=modified_at-interval '1 hour' WHERE community_id=$1",
    )
    .bind(f.community.as_uuid())
    .execute(&f.pool)
    .await
    .unwrap();
}

/// A deleted channel is removed, with no reset, for each reader who could
/// read it, and named to nobody else. The peer reads the open channel and is
/// a write-only member of the private one.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn incremental_channel_delete_removes_it_for_prior_readers_only() {
    let _guard = SERIAL.lock().await;
    let f = fixture().await;
    // Dated before the overlap: a writer row in the window is itself a removal.
    sqlx::query("INSERT INTO channel_members(community_id,channel_id,pubkey,role,sync_modified_at) VALUES($1,$2,$3,'writer',now()-interval '1 hour')")
        .bind(f.community.as_uuid()).bind(f.private).bind(f.peer.public_key().as_bytes().as_slice())
        .execute(&f.pool).await.unwrap();
    for channel in [f.home, f.private] {
        accept(
            &f,
            &f.revision_as(&f.owner, channel, Uuid::new_v4(), "create", None),
        )
        .await;
    }
    age_heads(&f).await;
    let owner = incremental(&f, &f.owner, query(), None).await;
    let peer = incremental(&f, &f.peer, query(), None).await;
    assert_eq!(owner["changes"].as_array().unwrap().len(), 2);
    assert_eq!(peer["changes"].as_array().unwrap().len(), 1);
    for channel in [f.home, f.private] {
        assert!(
            buzz_db::channel::soft_delete_channel(&f.pool, f.community, channel)
                .await
                .unwrap()
        );
    }
    let removed = |channels: &[Uuid]| -> Value {
        channels
            .iter()
            .map(|id| json!({"type":"removeChannel","channelId":id}))
            .collect()
    };
    let owner = incremental(&f, &f.owner, query(), Some(&owner["checkpoint"])).await;
    assert_eq!(owner["changes"], removed(&[f.home, f.private]));
    let peer = incremental(&f, &f.peer, query(), Some(&peer["checkpoint"])).await;
    assert_eq!(peer["changes"], removed(&[f.home]));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn incremental_unlisted_open_delete_requires_prior_query_access() {
    let _guard = SERIAL.lock().await;
    let f = fixture().await;
    update(
        &f,
        f.private,
        buzz_db::channel::ChannelUpdate {
            visibility: Some("open".into()),
            unlisted: Some(true),
            ..Default::default()
        },
    )
    .await;
    let event = f.revision_as(&f.owner, f.private, Uuid::new_v4(), "create", None);
    accept(&f, &event).await;
    age_heads(&f).await;

    let named = json!({"artifact":"current","#h":[f.private]});
    let known = incremental(&f, &f.peer, named.clone(), None).await;
    assert_eq!(known["changes"][0]["event"]["id"], event.id.to_hex());
    let broad = incremental(&f, &f.peer, query(), None).await;
    assert_eq!(broad["changes"], json!([]));

    assert!(
        buzz_db::channel::soft_delete_channel(&f.pool, f.community, f.private)
            .await
            .unwrap()
    );

    let known = incremental(&f, &f.peer, named, Some(&known["checkpoint"])).await;
    assert_eq!(
        known["changes"],
        json!([{"type":"removeChannel","channelId":f.private}])
    );
    let broad = incremental(&f, &f.peer, query(), Some(&broad["checkpoint"])).await;
    assert_eq!(broad["changes"], json!([]));
}

/// A channel that gains readers replays its existing artifacts to them in
/// the next delta, with no reset. Other edits replay nothing.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn incremental_access_gain_replays_existing_heads() {
    let _guard = SERIAL.lock().await;
    for opened in [true, false] {
        let f = fixture().await;
        let channel = if opened { f.private } else { f.home };
        let gain = if opened {
            buzz_db::channel::ChannelUpdate {
                visibility: Some("open".into()),
                ..Default::default()
            }
        } else {
            // Start with a temporary channel so this case has no earlier loss to replay.
            sqlx::query("UPDATE channels SET ttl_seconds=3600, ttl_deadline=now()+interval '1 hour' WHERE community_id=$1 AND id=$2")
                .bind(f.community.as_uuid()).bind(channel).execute(&f.pool).await.unwrap();
            buzz_db::channel::ChannelUpdate {
                ttl_seconds: Some(None),
                ..Default::default()
            }
        };
        let event = f.revision_as(&f.owner, channel, Uuid::new_v4(), "create", None);
        accept(&f, &event).await;
        age_heads(&f).await;
        let first = incremental(&f, &f.peer, query(), None).await;
        assert_eq!(first["changes"], json!([]));
        let rename = buzz_db::channel::ChannelUpdate {
            name: Some("renamed".into()),
            ..Default::default()
        };
        update(&f, channel, rename).await;
        let renamed = incremental(&f, &f.peer, query(), Some(&first["checkpoint"])).await;
        assert_eq!(renamed["changes"], json!([]), "a rename replays nothing");
        update(&f, channel, gain).await;
        let gained = incremental(&f, &f.peer, query(), Some(&renamed["checkpoint"])).await;
        assert_eq!(gained["changes"].as_array().unwrap().len(), 1, "{gained}");
        assert_eq!(gained["changes"][0]["event"]["id"], event.id.to_hex());
    }
}

/// Each pass keeps the checkpoint through changes to visibility, listing,
/// and TTL, and through channel deletion.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn incremental_checkpoint_survives_successive_channel_changes() {
    let _guard = SERIAL.lock().await;
    let f = fixture().await;
    let event = f.revision_as(&f.owner, f.private, Uuid::new_v4(), "create", None);
    accept(&f, &event).await;
    age_heads(&f).await;
    let owner = incremental(&f, &f.owner, query(), None).await;
    let peer = incremental(&f, &f.peer, query(), None).await;
    assert_eq!(peer["changes"], json!([]));
    let open = buzz_db::channel::ChannelUpdate {
        visibility: Some("open".into()),
        ..Default::default()
    };
    update(&f, f.private, open).await;
    let gained = incremental(&f, &f.peer, query(), Some(&peer["checkpoint"])).await;
    assert_eq!(gained["changes"].as_array().unwrap().len(), 1, "{gained}");
    assert_eq!(gained["changes"][0]["event"]["id"], event.id.to_hex());

    let removed = |id: Uuid| json!({"type":"removeChannel","channelId":id});
    let mut checkpoint = gained["checkpoint"].clone();
    for (change, expected) in [
        (
            buzz_db::channel::ChannelUpdate {
                unlisted: Some(true),
                ..Default::default()
            },
            "removeChannel",
        ),
        (
            buzz_db::channel::ChannelUpdate {
                unlisted: Some(false),
                ..Default::default()
            },
            "upsert",
        ),
        (
            buzz_db::channel::ChannelUpdate {
                ttl_seconds: Some(Some(3600)),
                ..Default::default()
            },
            "removeChannel",
        ),
        (
            buzz_db::channel::ChannelUpdate {
                ttl_seconds: Some(None),
                ..Default::default()
            },
            "upsert",
        ),
    ] {
        update(&f, f.private, change).await;
        let delta = incremental(&f, &f.peer, query(), Some(&checkpoint)).await;
        assert_eq!(delta["changes"].as_array().unwrap().len(), 1, "{delta}");
        assert_eq!(delta["changes"][0]["type"], expected);
        if expected == "upsert" {
            assert_eq!(delta["changes"][0]["event"]["id"], event.id.to_hex());
        } else {
            assert_eq!(delta["changes"][0], removed(f.private));
        }
        checkpoint = delta["checkpoint"].clone();
    }

    let private = buzz_db::channel::ChannelUpdate {
        visibility: Some("private".into()),
        ..Default::default()
    };
    update(&f, f.home, private).await;
    for channel in [f.private, f.home] {
        assert!(
            buzz_db::channel::soft_delete_channel(&f.pool, f.community, channel)
                .await
                .unwrap()
        );
    }
    let peer = incremental(&f, &f.peer, query(), Some(&checkpoint)).await;
    assert_eq!(
        peer["changes"],
        json!([removed(f.home), removed(f.private)])
    );
    let owner = incremental(&f, &f.owner, query(), Some(&owner["checkpoint"])).await;
    assert_eq!(
        owner["changes"],
        json!([removed(f.private), removed(f.home)])
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn incremental_ttl_removes_private_artifacts_only_for_readers() {
    let _guard = SERIAL.lock().await;
    let f = fixture().await;
    let id = Uuid::new_v4();
    let event = f.revision_as(&f.owner, f.private, id, "create", None);
    accept(&f, &event).await;
    age_heads(&f).await;
    let owner = incremental(&f, &f.owner, query(), None).await;
    assert_eq!(owner["changes"][0]["event"]["id"], event.id.to_hex());
    let named = json!({"artifact":"current","#h":[f.private]});
    let peer = incremental(&f, &f.peer, named.clone(), None).await;
    assert_eq!(peer["changes"], json!([]));

    update(
        &f,
        f.private,
        buzz_db::channel::ChannelUpdate {
            ttl_seconds: Some(Some(3600)),
            ..Default::default()
        },
    )
    .await;

    let removed = json!([{"type":"removeChannel","channelId":f.private}]);
    let first = incremental(&f, &f.owner, query(), Some(&owner["checkpoint"])).await;
    assert_eq!(first["changes"], removed);
    // An interrupted client can reuse its last saved checkpoint. The next
    // completed pass also covers the change until the overlap ends.
    for checkpoint in [&owner["checkpoint"], &first["checkpoint"]] {
        let replay = incremental(&f, &f.owner, query(), Some(checkpoint)).await;
        assert_eq!(replay["changes"], removed);
    }
    let private = incremental(&f, &f.peer, named, Some(&peer["checkpoint"])).await;
    assert_eq!(private["changes"], json!([]));

    // Simulate passing the overlap and the TTL deadline. Expiry archives
    // the already-excluded channel and adds no fresh artifact change.
    sqlx::query("UPDATE channels SET artifact_member_access_lost_at=artifact_member_access_lost_at-interval '1 hour', ttl_deadline=now()-interval '1 second' WHERE community_id=$1 AND id=$2")
        .bind(f.community.as_uuid()).bind(f.private).execute(&f.pool).await.unwrap();
    let reaped = buzz_db::channel::reap_expired_ephemeral_channels(&f.pool)
        .await
        .unwrap();
    assert!(reaped.iter().any(|channel| channel.channel_id == f.private));
    let expired = incremental(&f, &f.owner, query(), Some(&first["checkpoint"])).await;
    assert_eq!(expired["changes"], json!([]));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn incremental_named_open_loss_does_not_leak_to_broad_reads() {
    let _guard = SERIAL.lock().await;
    let f = fixture().await;
    update(
        &f,
        f.private,
        buzz_db::channel::ChannelUpdate {
            visibility: Some("open".into()),
            unlisted: Some(true),
            ..Default::default()
        },
    )
    .await;
    let event = f.revision_as(&f.owner, f.private, Uuid::new_v4(), "create", None);
    accept(&f, &event).await;
    let named = json!({"artifact":"current","#h":[f.private]});
    let before = incremental(&f, &f.peer, named.clone(), None).await;
    assert_eq!(before["changes"][0]["event"]["id"], event.id.to_hex());
    let broad = incremental(&f, &f.peer, query(), None).await;
    assert_eq!(broad["changes"], json!([]));

    update(
        &f,
        f.private,
        buzz_db::channel::ChannelUpdate {
            visibility: Some("private".into()),
            ..Default::default()
        },
    )
    .await;

    let after = incremental(&f, &f.peer, named, Some(&before["checkpoint"])).await;
    assert_eq!(
        after["changes"],
        json!([{"type":"removeChannel","channelId":f.private}])
    );
    let after = incremental(&f, &f.peer, query(), Some(&broad["checkpoint"])).await;
    assert_eq!(after["changes"], json!([]));
}

/// An older relay records a channel access change only by moving the
/// community stamp, so a checkpoint from before the move still resets.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn incremental_resets_when_an_older_relay_moves_the_access_stamp() {
    let _guard = SERIAL.lock().await;
    let f = fixture().await;
    accept(&f, &f.revision(Uuid::new_v4(), "create", None)).await;
    let first = incremental(&f, &f.peer, query(), None).await;
    sqlx::query("UPDATE communities SET artifact_policy_modified_at=clock_timestamp() WHERE id=$1")
        .bind(f.community.as_uuid())
        .execute(&f.pool)
        .await
        .unwrap();
    let (status, body) = f
        .request_as(
            &f.peer,
            "/query",
            json!([{"artifact":"incremental","query":query(),"checkpoint":first["checkpoint"]}]),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        body,
        json!({"code":"incremental_reset","error":"incremental_reset","reason":"policy_changed"})
    );
}
