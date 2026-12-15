//! A channel that changes authorities (NIP-MA, "Changing authorities") holds
//! one live kind:39002 per key that has signed for it, in one order: how the
//! lists are stored, ordered across signers, retired and kept.

use crate::membership_authority::{test_policy, AuthorityListWrite};
use crate::store::membership_authority_lists_postgres_tests::{key, now, Fixture, Sealed};
use crate::Scope;
use buzz_core::membership_authority::ListRejection;
use nostr::{Event, EventBuilder, Keys, Kind, Tag, Timestamp};
use uuid::Uuid;

impl Fixture {
    /// A live kind:39002 of the channel that `signer` signed at `at`, planted
    /// as an earlier authority's handoff list is: stored as it would be
    /// (replaceable per signer, so it stays when another signer publishes),
    /// and, with `handoff`, kept as a handoff list in the history. The roster
    /// of such a list is not applied: only its place in the channel's order
    /// matters here.
    pub(super) async fn plant_list(
        &self,
        sealed: &Sealed,
        signer: &Keys,
        at: u64,
        handoff: bool,
    ) -> Event {
        let event = EventBuilder::new(Kind::Custom(39002), "")
            .tags([
                Tag::parse(["d", &sealed.channel.to_string()]).expect("d tag"),
                Tag::parse(["p", &key(), "", "owner"]).expect("p tag"),
            ])
            .custom_created_at(Timestamp::from(at))
            .sign_with_keys(signer)
            .expect("sign planted list");
        sqlx::query(
            "INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig, \
             received_at, channel_id, d_tag) \
             VALUES ($1, $2, $3, to_timestamp($4), 39002, $5, '', $6, now(), $7, $8)",
        )
        .bind(self.community.as_uuid())
        .bind(event.id.as_bytes().as_slice())
        .bind(signer.public_key().to_bytes().as_slice())
        .bind(at as f64)
        .bind(serde_json::to_value(&event.tags).expect("tags"))
        .bind(event.sig.serialize().as_slice())
        .bind(sealed.channel)
        .bind(sealed.channel.to_string())
        .execute(&self.pool)
        .await
        .expect("plant list event");
        if handoff {
            sqlx::query(
                "INSERT INTO membership_authority_lists \
                 (community_id, channel_id, list_id, seq, created_at, members, handoff) \
                 SELECT $1, $2, $3, COALESCE(MAX(seq), 0) + 1, to_timestamp($4), '{}', TRUE \
                 FROM membership_authority_lists WHERE community_id = $1 AND channel_id = $2",
            )
            .bind(self.community.as_uuid())
            .bind(sealed.channel)
            .bind(event.id.as_bytes().as_slice())
            .bind(at as f64)
            .execute(&self.pool)
            .await
            .expect("plant handoff row");
        }
        event
    }

    /// The live kind:39002 ids of the channel.
    pub(super) async fn live_lists(&self, channel: Uuid) -> Vec<Vec<u8>> {
        sqlx::query_scalar(
            "SELECT id FROM events WHERE community_id = $1 AND channel_id = $2 \
             AND kind = 39002 AND deleted_at IS NULL ORDER BY created_at, id",
        )
        .bind(self.community.as_uuid())
        .bind(channel)
        .fetch_all(&self.pool)
        .await
        .expect("live lists")
    }
}

/// A list must be newer than every live list the channel has, whoever signed
/// it: the current authority's earlier lists, the handoff list of a key that
/// handed the channel on, and the relay's own list. A list that is newer than
/// its own signer's last but older than another signer's is refused.
/// Mutation: read the head per signer again (not with `newest_member_list`, for
/// the accept rule) → the first refusal in each half goes RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_list_is_ordered_against_every_signers_live_list() {
    let f = Fixture::new().await;
    let t = now() - 100;
    let a = key();

    // A handoff list of an earlier authority, newer than this one's own.
    let sealed = f.sealed().await;
    f.accept(&sealed, t, &[(&a, "owner")]).await;
    let outgoing = Keys::generate();
    f.plant_list(&sealed, &outgoing, t + 50, true).await;
    for (at, accepted) in [(t + 40, false), (t + 60, true)] {
        let write = f
            .apply(&sealed, &f.list(&sealed, at, &[(&a, "owner")]))
            .await
            .expect("apply");
        match (accepted, &write) {
            (true, AuthorityListWrite::Applied(_)) => {}
            (false, AuthorityListWrite::Refused(ListRejection::NotNewer)) => {}
            _ => panic!(
                "a list at +{} should be accepted={accepted}: {write:?}",
                at - t
            ),
        }
    }

    // The relay's own list, in a channel that still has one on its books.
    let sealed = f.sealed().await;
    f.accept(&sealed, t, &[(&a, "owner")]).await;
    f.plant_list(&sealed, test_policy().relay_keys, t + 50, false)
        .await;
    for (at, accepted) in [(t + 40, false), (t + 60, true)] {
        let write = f
            .apply(&sealed, &f.list(&sealed, at, &[(&a, "owner")]))
            .await
            .expect("apply");
        match (accepted, &write) {
            (true, AuthorityListWrite::Applied(_)) => {}
            (false, AuthorityListWrite::Refused(ListRejection::NotNewer)) => {}
            _ => panic!(
                "a list at +{} should be accepted={accepted}: {write:?}",
                at - t
            ),
        }
    }
}

/// A list an operator took down still counts in the order: it changed no
/// membership, and the next list must be newer than it, whoever signed it.
/// Mutation: read only live rows in `newest_member_list` (either arm) → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_taken_down_list_still_counts_in_the_order() {
    let f = Fixture::new().await;
    let t = now() - 100;
    let a = key();
    for relay in [false, true] {
        let sealed = f.sealed().await;
        f.accept(&sealed, t, &[(&a, "owner")]).await;
        let signer = if relay {
            test_policy().relay_keys.clone()
        } else {
            Keys::generate()
        };
        let taken = f.plant_list(&sealed, &signer, t + 50, !relay).await;
        sqlx::query("UPDATE events SET deleted_at = now() WHERE community_id = $1 AND id = $2")
            .bind(f.community.as_uuid())
            .bind(taken.id.as_bytes().as_slice())
            .execute(&f.pool)
            .await
            .expect("take down");
        let write = f
            .apply(&sealed, &f.list(&sealed, t + 40, &[(&a, "owner")]))
            .await
            .expect("apply");
        assert!(
            matches!(write, AuthorityListWrite::Refused(ListRejection::NotNewer)),
            "relay={relay}: {write:?}"
        );
        let write = f
            .apply(&sealed, &f.list(&sealed, t + 60, &[(&a, "owner")]))
            .await
            .expect("apply");
        assert!(matches!(write, AuthorityListWrite::Applied(_)), "{write:?}");
    }
}

/// A resend of the signer's stored list is a duplicate, however many lists of
/// other signers the channel holds.
/// Mutation: test the duplicate against the channel's newest list instead of
/// the signer's → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_resend_of_the_signers_head_is_a_duplicate_whoever_else_has_lists() {
    let f = Fixture::new().await;
    let t = now() - 100;
    let a = key();
    let sealed = f.sealed().await;
    let event = f.list(&sealed, t, &[(&a, "owner")]);
    f.apply(&sealed, &event).await.expect("apply");
    // The key's list is no longer the channel's newest.
    f.plant_list(&sealed, &Keys::generate(), t + 50, true).await;
    let write = f.apply(&sealed, &event).await.expect("apply");
    assert!(matches!(write, AuthorityListWrite::Duplicate), "{write:?}");
}

/// The channel's lists are kept per signer: a new list replaces only its own
/// signer's, so a handoff list outlives the lists that follow it.
/// Mutation: let `replace_member_list_on` retire the channel's lists of every
/// signer → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_list_replaces_only_its_own_signers_list() {
    let f = Fixture::new().await;
    let t = now() - 100;
    let a = key();
    let sealed = f.sealed().await;
    let outgoing = f.plant_list(&sealed, &Keys::generate(), t, true).await;
    let first = f.accept(&sealed, t + 10, &[(&a, "owner")]).await;
    let second = f.accept(&sealed, t + 20, &[(&a, "owner")]).await;
    assert_eq!(
        f.live_lists(sealed.channel).await,
        vec![outgoing.id.as_bytes().to_vec(), second.clone()],
    );
    assert_ne!(first, second);
}

/// What an accepted list leaves in the history: the keys it dropped, other
/// than a key that was a `writer` when it went.
/// Mutation: record writers as removed, or record nothing → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_list_records_the_keys_it_dropped_except_writers() {
    let f = Fixture::new().await;
    let t = now() - 100;
    let (owner, member, admin, writer, stays) = (key(), key(), key(), key(), key());
    let sealed = f.sealed().await;
    f.accept(
        &sealed,
        t,
        &[
            (&owner, "owner"),
            (&member, "member"),
            (&admin, "admin"),
            (&writer, "writer"),
            (&stays, "member"),
        ],
    )
    .await;
    let second = f
        .accept(&sealed, t + 10, &[(&owner, "owner"), (&stays, "member")])
        .await;
    let rows: Vec<(Vec<u8>, Vec<Vec<u8>>)> = sqlx::query_as(
        "SELECT list_id, removed FROM membership_authority_lists \
         WHERE community_id = $1 AND channel_id = $2 ORDER BY seq",
    )
    .bind(f.community.as_uuid())
    .bind(sealed.channel)
    .fetch_all(&f.pool)
    .await
    .expect("rows");
    assert_eq!(rows.len(), 1, "only the current list is kept");
    assert_eq!(rows[0].0, second);
    let mut dropped: Vec<String> = rows[0].1.iter().map(hex::encode).collect();
    dropped.sort();
    let mut expected = vec![member, admin];
    expected.sort();
    assert_eq!(dropped, expected);
}

/// A handoff list's row stays however many lists follow it and however
/// little a pending request could cite; once it stops being a handoff list it
/// is pruned like any other.
/// Mutation: drop `NOT lists.handoff` from the prune, or the update
/// that ends a handoff → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_handoff_lists_row_is_not_pruned() {
    let f = Fixture::new().await;
    let t = now() - 100;
    let a = key();
    let sealed = f.sealed().await;
    let handoff = f.plant_list(&sealed, &Keys::generate(), t, true).await;
    for n in 1..4 {
        f.accept(&sealed, t + n * 10, &[(&a, "owner")]).await;
    }
    let kept = f.kept(sealed.channel).await;
    assert_eq!(
        kept.iter()
            .map(|row| row.1.clone())
            .collect::<Vec<_>>()
            .len(),
        2,
        "the handoff list and the current list: {kept:?}"
    );
    assert_eq!(kept[0].1, handoff.id.as_bytes().to_vec());

    let mut tx = crate::begin_community_event_write_transaction(
        &f.pool,
        crate::WriteScope::Channel(f.community, sealed.channel),
        crate::observability::WriterOperation::EventWrite,
    )
    .await
    .expect("begin");
    sqlx::query(
        "UPDATE membership_authority_lists SET handoff = FALSE \
         WHERE community_id = $1 AND channel_id = $2 AND list_id = $3",
    )
    .bind(f.community.as_uuid())
    .bind(sealed.channel)
    .bind(handoff.id.as_bytes().as_slice())
    .execute(tx.conn())
    .await
    .expect("demote");
    crate::store::membership_authority_lists::prune_lists(&mut tx, sealed.channel)
        .await
        .expect("prune");
    tx.commit().await.expect("commit");
    assert_eq!(f.kept(sealed.channel).await.len(), 1);
}

/// Deleting a channel retires every member list it holds, whoever signed it:
/// the handoff lists of earlier authorities too.
/// Mutation: scope the retirement to the relay's key and the current
/// authority again → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn deleting_a_channel_retires_every_signers_list() {
    let f = Fixture::new().await;
    let t = now() - 100;
    let a = key();
    let sealed = f.sealed().await;
    f.plant_list(&sealed, &Keys::generate(), t, true).await;
    f.plant_list(&sealed, &Keys::generate(), t + 5, true).await;
    f.accept(&sealed, t + 10, &[(&a, "owner")]).await;
    assert_eq!(f.live_lists(sealed.channel).await.len(), 3);
    let other = f.sealed().await;
    f.accept(&other, t + 10, &[(&a, "owner")]).await;

    f.db.soft_delete_discovery_events(
        Scope::Channel(f.community, sealed.channel),
        &test_policy().relay_keys.public_key().to_bytes(),
    )
    .await
    .expect("retire");
    assert!(f.live_lists(sealed.channel).await.is_empty());
    assert_eq!(
        f.live_lists(other.channel).await.len(),
        1,
        "another channel"
    );
}

/// The relay's next list is dated past the channel's newest list of any
/// signer: after a handoff to `none` that is the handoff list, which may be
/// dated ahead of the relay's own clock.
/// Mutation: read the relay's own head only → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_relays_list_is_dated_past_every_signers_list() {
    let f = Fixture::new().await;
    let relay = test_policy().relay_keys;
    let relay_key = relay.public_key().to_bytes();
    let ahead = now() + 500;
    let channel = f.ordinary().await;
    f.plant_list(&channel, relay, now() - 100, false).await;
    f.plant_list(&channel, &Keys::generate(), ahead, true).await;

    let mut snapshot =
        f.db.lock_member_snapshot(Scope::Channel(f.community, channel.channel), &relay_key)
            .await
            .expect("lock snapshot");
    assert_eq!(
        snapshot
            .latest_member_event_timestamp()
            .await
            .expect("head"),
        Some(ahead)
    );
    snapshot.release().await.expect("release");

    // The signing writers behind the discovery repair paths agree.
    let mut tx = crate::begin_community_event_write_transaction(
        &f.pool,
        crate::WriteScope::Channel(f.community, channel.channel),
        crate::observability::WriterOperation::EventWrite,
    )
    .await
    .expect("begin");
    crate::replaceable::take_replacement_lock(&mut tx, 39002, &relay_key, Some(channel.channel))
        .await
        .expect("lock");
    crate::channel_members::acquire_channel_membership_lock(
        tx.conn(),
        f.community,
        channel.channel,
    )
    .await
    .expect("membership lock");
    let members =
        crate::channel_members::select_active_members(tx.conn(), f.community, channel.channel)
            .await
            .expect("members");
    let tags = crate::channel::group_members_tags(&channel.channel.to_string(), None, &members)
        .expect("tags");
    let (stored, inserted) = crate::channel::replace_signed_group_state_under_lock(
        &mut tx,
        channel.channel,
        39002,
        tags,
        relay,
    )
    .await
    .expect("sign");
    assert!(inserted);
    assert_eq!(stored.event.created_at.as_secs(), ahead + 1);
    tx.commit().await.expect("commit");
}
