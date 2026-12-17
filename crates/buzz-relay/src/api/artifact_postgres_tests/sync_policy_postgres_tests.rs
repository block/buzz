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
    let f = fixture().await;
    let channel = f.private;
    let gain = buzz_db::channel::ChannelUpdate {
        visibility: Some("open".into()),
        ..Default::default()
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

/// Each pass keeps the checkpoint through changes to visibility and listing,
/// and through channel deletion.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn incremental_checkpoint_survives_successive_channel_changes() {
    let _guard = SERIAL.lock().await;
    let mut f = fixture().await;
    f.set_ttl_sync(true);
    update(
        &f,
        f.private,
        buzz_db::channel::ChannelUpdate {
            ttl_seconds: Some(Some(3600)),
            ..Default::default()
        },
    )
    .await;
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
async fn incremental_ttl_edits_replay_only_in_permanent_mode() {
    let _guard = SERIAL.lock().await;
    for enabled in [false, true] {
        let mut f = fixture().await;
        f.set_ttl_sync(enabled);
        let event = f.revision(Uuid::new_v4(), "create", None);
        accept(&f, &event).await;
        age_heads(&f).await;
        // A non-member reads via open visibility without membership replay.
        let first = incremental(&f, &f.peer, query(), None).await;
        let change = first["changes"][0].clone();
        assert_eq!(change["event"]["id"], event.id.to_hex());
        let mut checkpoint = first["checkpoint"].clone();
        for ttl in [Some(3600), None] {
            let channel = f
                .state
                .db
                .update_channel(
                    Scope::Channel(f.community, f.home),
                    buzz_db::channel::ChannelUpdate {
                        ttl_seconds: Some(ttl),
                        ..Default::default()
                    },
                    &f.owner.public_key().to_bytes(),
                )
                .await
                .unwrap();
            assert_eq!(channel.ttl_seconds, ttl);
            let delta = incremental(&f, &f.peer, query(), Some(&checkpoint)).await;
            let expected = if enabled {
                json!([])
            } else if ttl.is_some() {
                json!([{"type":"removeChannel","channelId":f.home}])
            } else {
                json!([change])
            };
            assert_eq!(delta["changes"], expected);
            assert!(delta["checkpoint"].is_string());
            checkpoint = delta["checkpoint"].clone();
        }
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn incremental_mode_cutover_does_not_replay_old_settings_losses() {
    let _guard = SERIAL.lock().await;
    let mut f = fixture().await;
    f.set_ttl_sync(true);
    update(
        &f,
        f.home,
        buzz_db::channel::ChannelUpdate {
            ttl_seconds: Some(Some(3600)),
            ..Default::default()
        },
    )
    .await;
    let before = incremental(&f, &f.peer, query(), None).await;
    update(
        &f,
        f.home,
        buzz_db::channel::ChannelUpdate {
            visibility: Some("private".into()),
            ..Default::default()
        },
    )
    .await;
    let after = incremental(&f, &f.peer, query(), Some(&before["checkpoint"])).await;
    assert_eq!(
        after["changes"],
        json!([{"type":"removeChannel","channelId":f.home}])
    );

    sqlx::query("UPDATE communities SET artifact_policy_modified_at=clock_timestamp() WHERE id=$1")
        .bind(f.community.as_uuid())
        .execute(&f.pool)
        .await
        .unwrap();
    f.set_ttl_sync(false);
    let first = incremental(&f, &f.peer, query(), None).await;
    let delta = incremental(&f, &f.peer, query(), Some(&first["checkpoint"])).await;
    assert_eq!(delta["changes"], json!([]));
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
