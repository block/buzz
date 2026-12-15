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
/// Mutation: drop `NOT lists.handoff` from the prune, or `demote_handoff`'s
/// update → RED.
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
    crate::store::membership_authority_lists::demote_handoff(
        &mut tx,
        sealed.channel,
        handoff.id.as_bytes(),
    )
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

// ── Upgrade and handoff ───────────────────────────────────────────────────────

use crate::membership_authority::{AuthorityChange, AuthorityListPolicy, ChangeRefusal};

/// The live relay-signed state events of a channel: kind, signer and tags.
type Live = Option<(Vec<u8>, Vec<Vec<String>>, u64)>;

impl Fixture {
    /// The membership authority column, in hex.
    pub(super) async fn column(&self, channel: Uuid) -> Option<String> {
        let key: Option<Vec<u8>> = sqlx::query_scalar(
            "SELECT membership_authority FROM channels WHERE community_id = $1 AND id = $2",
        )
        .bind(self.community.as_uuid())
        .bind(channel)
        .fetch_one(&self.pool)
        .await
        .expect("column");
        key.map(hex::encode)
    }

    /// The live event of `kind` that `signer` signed for the channel: its
    /// signer, tags and `created_at`.
    pub(super) async fn live_of(&self, channel: Uuid, kind: i32) -> Live {
        let row: Option<(Vec<u8>, serde_json::Value, chrono::DateTime<chrono::Utc>)> =
            sqlx::query_as(
                "SELECT pubkey, tags, created_at FROM events WHERE community_id = $1 \
                 AND channel_id = $2 AND kind = $3 AND deleted_at IS NULL \
                 ORDER BY created_at DESC, id ASC LIMIT 1",
            )
            .bind(self.community.as_uuid())
            .bind(channel)
            .bind(kind)
            .fetch_optional(&self.pool)
            .await
            .expect("live event");
        row.map(|(pubkey, tags, created_at)| {
            let tags: Vec<Vec<String>> = serde_json::from_value(tags).expect("tags");
            (pubkey, tags, created_at.timestamp() as u64)
        })
    }

    /// Active members as (hex key, role), in key order.
    pub(super) async fn roster(&self, channel: Uuid) -> Vec<(String, String)> {
        sqlx::query_as::<_, (Vec<u8>, String)>(
            "SELECT pubkey, role::text FROM channel_members WHERE community_id = $1 \
             AND channel_id = $2 AND removed_at IS NULL ORDER BY pubkey",
        )
        .bind(self.community.as_uuid())
        .bind(channel)
        .fetch_all(&self.pool)
        .await
        .expect("roster")
        .into_iter()
        .map(|(pubkey, role)| (hex::encode(pubkey), role))
        .collect()
    }

    /// Everything a refused list must leave as it was.
    pub(super) async fn snapshot(&self, channel: Uuid) -> serde_json::Value {
        let events: Vec<(i32, Vec<u8>, bool)> = sqlx::query_as(
            "SELECT kind, id, deleted_at IS NOT NULL FROM events WHERE community_id = $1 \
             AND channel_id = $2 AND kind IN (39000, 39001, 39002, 9021) ORDER BY kind, id",
        )
        .bind(self.community.as_uuid())
        .bind(channel)
        .fetch_all(&self.pool)
        .await
        .expect("events");
        let requests: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM membership_authority_requests \
             WHERE community_id = $1 AND channel_id = $2",
        )
        .bind(self.community.as_uuid())
        .bind(channel)
        .fetch_one(&self.pool)
        .await
        .expect("requests");
        serde_json::json!({
            "column": self.column(channel).await,
            "roster": self.roster(channel).await,
            "events": events.iter().map(|(k, id, d)| (k, hex::encode(id), d)).collect::<Vec<_>>(),
            "kept": self.kept(channel).await,
            "requests": requests,
        })
    }

    pub(super) async fn set_role(&self, channel: Uuid, key: &str, role: &str) {
        sqlx::query(
            "INSERT INTO channel_members (community_id, channel_id, pubkey, role) \
             VALUES ($1, $2, decode($3, 'hex'), $4::member_role) \
             ON CONFLICT (community_id, channel_id, pubkey) DO UPDATE \
             SET role = EXCLUDED.role, removed_at = NULL",
        )
        .bind(self.community.as_uuid())
        .bind(channel)
        .bind(key)
        .bind(role)
        .execute(&self.pool)
        .await
        .expect("set role");
    }

    /// A kind:9021 request by `author`, stored with its row as the relay
    /// stores one; `decided` gives it a decision id.
    pub(super) async fn plant_request_event(
        &self,
        channel: Uuid,
        author: &Keys,
        after_seq: i64,
        decided: bool,
    ) -> Event {
        let event = EventBuilder::new(Kind::Custom(9021), "")
            .tags([Tag::parse(["h", &channel.to_string()]).expect("h tag")])
            .sign_with_keys(author)
            .expect("sign request");
        sqlx::query(
            "INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig, \
             received_at, channel_id) VALUES ($1, $2, $3, now(), 9021, $4, '', $5, now(), $6)",
        )
        .bind(self.community.as_uuid())
        .bind(event.id.as_bytes().as_slice())
        .bind(author.public_key().to_bytes().as_slice())
        .bind(serde_json::to_value(&event.tags).expect("tags"))
        .bind(event.sig.serialize().as_slice())
        .bind(channel)
        .execute(&self.pool)
        .await
        .expect("plant request event");
        sqlx::query(
            "INSERT INTO membership_authority_requests \
             (community_id, channel_id, request_id, pubkey, after_seq, decision_id) \
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(self.community.as_uuid())
        .bind(channel)
        .bind(event.id.as_bytes().as_slice())
        .bind(author.public_key().to_bytes().as_slice())
        .bind(after_seq)
        .bind(decided.then(key_bytes))
        .execute(&self.pool)
        .await
        .expect("plant request row");
        event
    }

    /// Whether the event is live.
    pub(super) async fn is_live(&self, id: &[u8]) -> bool {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM events WHERE community_id = $1 AND id = $2 \
             AND deleted_at IS NULL)",
        )
        .bind(self.community.as_uuid())
        .bind(id)
        .fetch_one(&self.pool)
        .await
        .expect("is live")
    }

    pub(super) async fn request_rows(&self, channel: Uuid) -> Vec<(Vec<u8>, bool)> {
        sqlx::query_as(
            "SELECT request_id, decision_id IS NOT NULL FROM membership_authority_requests \
             WHERE community_id = $1 AND channel_id = $2 ORDER BY request_id",
        )
        .bind(self.community.as_uuid())
        .bind(channel)
        .fetch_all(&self.pool)
        .await
        .expect("request rows")
    }

    pub(super) fn creator_hex(sealed: &Sealed) -> String {
        sealed.creator_keys.public_key().to_hex()
    }
}

fn key_bytes() -> Vec<u8> {
    Keys::generate().public_key().to_bytes().to_vec()
}

fn tag_value<'a>(tags: &'a [Vec<String>], name: &str) -> Option<&'a str> {
    tags.iter()
        .find(|tag| tag.first().map(String::as_str) == Some(name))
        .and_then(|tag| tag.get(1))
        .map(String::as_str)
}

fn policy(allow_upgrade: bool) -> AuthorityListPolicy<'static> {
    AuthorityListPolicy {
        allow_upgrade,
        ..test_policy()
    }
}

fn applied(write: AuthorityListWrite) -> Box<crate::membership_authority::AppliedAuthorityList> {
    match write {
        AuthorityListWrite::Applied(applied) => applied,
        other => panic!("expected an accepted list: {other:?}"),
    }
}

/// An owner of a channel the relay runs gives it a membership authority by
/// signing a list that names one. In one transaction: the membership is the
/// list, the column names the key, the relay's own list is no longer served,
/// kind:39000 and kind:39001 are re-signed (kind:39000 names the authority),
/// and the history keeps the list. The owner's later lists are refused, and the
/// new authority's must be newer than the upgrade.
/// Mutations: skip `set_authority`, skip `retire_relay_member_list`, or skip the
/// `resign_group_state` call for an upgrade → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_owner_upgrades_a_channel_in_one_step() {
    let f = Fixture::new().await;
    let t = now() - 100;
    let relay_key = test_policy().relay_keys.public_key().to_bytes().to_vec();
    let channel = f.ordinary().await;
    let owner = channel.creator_keys.clone();
    let service = Keys::generate();
    let (service_hex, member) = (service.public_key().to_hex(), key());
    let relay_list = f
        .plant_list(&channel, test_policy().relay_keys, t - 20, false)
        .await;
    assert_eq!(f.column(channel.channel).await, None);

    let upgrade = f.list_as(
        &channel,
        &owner,
        t,
        &[
            (&Fixture::creator_hex(&channel), "owner"),
            (&member, "admin"),
        ],
        Some(&service_hex),
    );
    let done = applied(
        f.apply_with(&channel, &upgrade, policy(true))
            .await
            .expect("apply"),
    );
    assert_eq!(done.change, AuthorityChange::Upgraded);
    assert_eq!(
        done.authority,
        Some(service.public_key().to_bytes().to_vec())
    );
    assert_eq!(f.column(channel.channel).await, Some(service_hex.clone()));
    let mut expected = vec![
        (Fixture::creator_hex(&channel), "owner".to_string()),
        (member.clone(), "admin".to_string()),
    ];
    expected.sort();
    assert_eq!(f.roster(channel.channel).await, expected);

    // The relay's own list is no longer served; the owner's is the channel's.
    assert!(!f.is_live(relay_list.id.as_bytes()).await);
    assert_eq!(
        f.live_lists(channel.channel).await,
        vec![upgrade.id.as_bytes().to_vec()]
    );
    // Re-signed in the same transaction, from the new row and roster.
    assert_eq!(done.resigned.len(), 2);
    let (signer, tags, _) = f.live_of(channel.channel, 39000).await.expect("39000");
    assert_eq!(signer, relay_key);
    assert_eq!(
        tag_value(&tags, "membership_authority"),
        Some(service_hex.as_str())
    );
    // The re-signed metadata carries the community like any kind:39000.
    let community = f.community.as_uuid().to_string();
    assert_eq!(tag_value(&tags, "community"), Some(community.as_str()));
    let (signer, tags, _) = f.live_of(channel.channel, 39001).await.expect("39001");
    assert_eq!(signer, relay_key);
    assert!(tags
        .iter()
        .any(|tag| tag.get(1).map(String::as_str) == Some(member.as_str())));
    // The history keeps the list, and keeps it as it keeps a handoff list: the
    // owner is not the authority, so nothing replaces its list but its own.
    let kept = f.kept(channel.channel).await;
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].1, upgrade.id.as_bytes().to_vec());

    // The owner is not the authority: its next list is refused. The service's
    // must be newer than the upgrade.
    let again = f.list_as(
        &channel,
        &owner,
        t + 5,
        &[(&Fixture::creator_hex(&channel), "owner")],
        None,
    );
    let write = f
        .apply_with(&channel, &again, policy(true))
        .await
        .expect("apply");
    assert!(
        matches!(write, AuthorityListWrite::NotAuthorityChannel),
        "{write:?}"
    );
    let older = f.list_as(&channel, &service, t - 5, &[(&member, "owner")], None);
    let write = f
        .apply_with(&channel, &older, policy(true))
        .await
        .expect("apply");
    assert!(
        matches!(write, AuthorityListWrite::Refused(ListRejection::NotNewer)),
        "{write:?}"
    );
    let first = f.list_as(&channel, &service, t + 10, &[(&member, "owner")], None);
    applied(
        f.apply_with(&channel, &first, policy(true))
            .await
            .expect("apply"),
    );
}

/// An owner can name its own key: it becomes the authority, and its next list
/// is the authority's.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_owner_may_upgrade_a_channel_to_itself() {
    let f = Fixture::new().await;
    let t = now() - 100;
    let channel = f.ordinary().await;
    let owner = channel.creator_keys.clone();
    let owner_hex = Fixture::creator_hex(&channel);
    let upgrade = f.list_as(
        &channel,
        &owner,
        t,
        &[(&owner_hex, "owner")],
        Some(&owner_hex),
    );
    let done = applied(
        f.apply_with(&channel, &upgrade, policy(true))
            .await
            .expect("apply"),
    );
    assert_eq!(done.change, AuthorityChange::Upgraded);
    assert_eq!(f.column(channel.channel).await, Some(owner_hex.clone()));
    // The creator as the authority should name its own key in every list, but
    // the relay does not enforce that: an untagged list is accepted.
    let next = f.list_as(
        &channel,
        &owner,
        t + 5,
        &[(&owner_hex, "owner"), (&key(), "member")],
        None,
    );
    applied(
        f.apply_with(&channel, &next, policy(true))
            .await
            .expect("apply"),
    );
}

/// Who signs an upgrade list in a case.
#[derive(Clone, Copy)]
enum Signer {
    Owner,
    Admin,
    Writer,
    Outsider,
    /// The owner, with a list that names no owner.
    OwnerNamingNone,
}

/// Every precondition of an upgrade, each refused with nothing written: the
/// relay may not allow it, the signer holds no standing (it is told what a
/// missing channel is told), or is a member but no owner, the list names
/// `none` or a key that is no point on the curve, the channel is archived or a
/// default channel, the list is older than a list the relay signed, or the
/// list is malformed.
/// Mutations: drop each check in `apply_authority_list` (`allow_upgrade`, the
/// role lookup's two arms, `UpgradeToNone`, `InvalidKey`, the archived and
/// default checks) → that row goes RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn every_upgrade_precondition_is_enforced_and_a_refusal_writes_nothing() {
    let f = Fixture::new().await;
    let t = now() - 100;
    let service = key();
    #[allow(clippy::type_complexity)]
    let cases: Vec<(
        &str,
        &str,
        Signer,
        &str,
        u64,
        bool,
        fn(&AuthorityListWrite) -> bool,
    )> = vec![
        (
            "the relay does not allow it",
            "",
            Signer::Owner,
            "service",
            t,
            false,
            |w| matches!(w, AuthorityListWrite::NotAuthorityChannel),
        ),
        (
            "no standing",
            "",
            Signer::Outsider,
            "service",
            t,
            true,
            |w| matches!(w, AuthorityListWrite::NotAuthorityChannel),
        ),
        ("a writer", "", Signer::Writer, "service", t, true, |w| {
            matches!(w, AuthorityListWrite::NotAuthorityChannel)
        }),
        (
            "a member, no owner",
            "",
            Signer::Admin,
            "service",
            t,
            true,
            |w| matches!(w, AuthorityListWrite::Declined(ChangeRefusal::NotAnOwner)),
        ),
        ("none", "", Signer::Owner, "none", t, true, |w| {
            matches!(
                w,
                AuthorityListWrite::Declined(ChangeRefusal::UpgradeToNone)
            )
        }),
        (
            "not on the curve",
            "",
            Signer::Owner,
            "offcurve",
            t,
            true,
            |w| matches!(w, AuthorityListWrite::Declined(ChangeRefusal::InvalidKey)),
        ),
        (
            "archived",
            "archived",
            Signer::Owner,
            "service",
            t,
            true,
            |w| matches!(w, AuthorityListWrite::Declined(ChangeRefusal::Archived)),
        ),
        (
            "a default channel",
            "default",
            Signer::Owner,
            "service",
            t,
            true,
            |w| {
                matches!(
                    w,
                    AuthorityListWrite::Declined(ChangeRefusal::DefaultChannel)
                )
            },
        ),
        (
            "older than the relay's list",
            "",
            Signer::Owner,
            "service",
            t - 50,
            true,
            |w| matches!(w, AuthorityListWrite::Refused(ListRejection::NotNewer)),
        ),
        (
            "malformed: no owner",
            "",
            Signer::OwnerNamingNone,
            "service",
            t,
            true,
            |w| matches!(w, AuthorityListWrite::Refused(ListRejection::Malformed(_))),
        ),
    ];
    for (label, set, signer, tag, at, allow_upgrade, refused) in cases {
        let channel = f.ordinary().await;
        let owner = channel.creator_keys.clone();
        f.plant_list(&channel, test_policy().relay_keys, t - 20, false)
            .await;
        let prepare = match set {
            "archived" => {
                Some("UPDATE channels SET archived_at = now() WHERE community_id = $1 AND id = $2")
            }
            "default" => {
                Some("UPDATE channels SET auto_join = TRUE WHERE community_id = $1 AND id = $2")
            }
            _ => None,
        };
        if let Some(statement) = prepare {
            sqlx::query(statement)
                .bind(f.community.as_uuid())
                .bind(channel.channel)
                .execute(&f.pool)
                .await
                .expect("prepare");
        }
        let signing = match signer {
            Signer::Owner | Signer::OwnerNamingNone => owner,
            Signer::Outsider => Keys::generate(),
            Signer::Admin | Signer::Writer => {
                let keys = Keys::generate();
                let role = if matches!(signer, Signer::Admin) {
                    "admin"
                } else {
                    "writer"
                };
                f.set_role(channel.channel, &keys.public_key().to_hex(), role)
                    .await;
                keys
            }
        };
        let listed = signing.public_key().to_hex();
        let named = match tag {
            "service" => service.clone(),
            "offcurve" => "0".repeat(64),
            other => other.to_string(),
        };
        let role = if matches!(signer, Signer::OwnerNamingNone) {
            "member"
        } else {
            "owner"
        };
        let event = f.list_as(&channel, &signing, at, &[(&listed, role)], Some(&named));
        let before = f.snapshot(channel.channel).await;
        let write = f
            .apply_with(&channel, &event, policy(allow_upgrade))
            .await
            .expect("apply");
        assert!(refused(&write), "{label}: {write:?}");
        assert_eq!(f.snapshot(channel.channel).await, before, "{label}");
    }
}

/// The authority hands the channel to another key. In one step: the
/// membership is the list, the column names the next key, kind:39000 is
/// re-signed, and the list is kept as a handoff list. Pending requests stay
/// pending for the new authority. The outgoing key's later lists are refused,
/// the new key's must be newer than the handoff list, and the handoff list is
/// still live after the new key publishes.
/// Mutations: skip `set_authority` on a handoff, skip the re-sign, mark the
/// list `handoff: false`, or drop pending requests on a handoff to a key → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_authority_hands_the_channel_to_another_key() {
    let f = Fixture::new().await;
    let t = now() - 100;
    let sealed = f.sealed().await;
    let outgoing = sealed.authority.clone();
    let next = Keys::generate();
    let (next_hex, owner, member) = (next.public_key().to_hex(), key(), key());
    f.accept(&sealed, t, &[(&owner, "owner")]).await;
    let pending = f
        .plant_request_event(sealed.channel, &Keys::generate(), 1, false)
        .await;

    let handoff = f.list_naming(
        &sealed,
        t + 10,
        &[(&owner, "owner"), (&member, "member")],
        Some(&next_hex),
    );
    let done = applied(f.apply(&sealed, &handoff).await.expect("apply"));
    assert_eq!(
        done.change,
        AuthorityChange::HandedOff {
            to: Some(next.public_key().to_bytes().to_vec())
        }
    );
    assert_eq!(done.authority, Some(next.public_key().to_bytes().to_vec()));
    assert_eq!(f.column(sealed.channel).await, Some(next_hex.clone()));
    let mut expected = vec![
        (owner.clone(), "owner".to_string()),
        (member.clone(), "member".to_string()),
    ];
    expected.sort();
    assert_eq!(f.roster(sealed.channel).await, expected);
    let (_, tags, _) = f.live_of(sealed.channel, 39000).await.expect("39000");
    assert_eq!(
        tag_value(&tags, "membership_authority"),
        Some(next_hex.as_str())
    );
    assert_eq!(done.resigned.len(), 2);

    // The handoff list is kept, flagged, and still live; the request waits.
    let kept = f.kept(sealed.channel).await;
    assert_eq!(
        kept.last().map(|row| row.1.clone()),
        Some(handoff.id.as_bytes().to_vec())
    );
    let flagged: bool = sqlx::query_scalar(
        "SELECT handoff FROM membership_authority_lists \
         WHERE community_id = $1 AND channel_id = $2 AND list_id = $3",
    )
    .bind(f.community.as_uuid())
    .bind(sealed.channel)
    .bind(handoff.id.as_bytes().as_slice())
    .fetch_one(&f.pool)
    .await
    .expect("flag");
    assert!(flagged);
    assert!(f.is_live(handoff.id.as_bytes()).await);
    assert!(f.is_live(pending.id.as_bytes()).await);
    assert_eq!(f.request_rows(sealed.channel).await.len(), 1);

    // The outgoing key is out: even its resend of the handoff list is a duplicate
    // and any other list is not one this channel takes.
    let write = f.apply(&sealed, &handoff).await.expect("apply");
    assert!(matches!(write, AuthorityListWrite::Duplicate), "{write:?}");
    let late = f.list_naming(&sealed, t + 20, &[(&owner, "owner")], None);
    let write = f.apply(&sealed, &late).await.expect("apply");
    assert!(
        matches!(write, AuthorityListWrite::NotAuthorityChannel),
        "{write:?}"
    );

    // The next key's first list must be newer than the handoff list.
    let at = |keys: &Keys, when: u64| f.list_as(&sealed, keys, when, &[(&owner, "owner")], None);
    let write = f.apply(&sealed, &at(&next, t + 5)).await.expect("apply");
    assert!(
        matches!(write, AuthorityListWrite::Refused(ListRejection::NotNewer)),
        "{write:?}"
    );
    let first = at(&next, t + 30);
    applied(f.apply(&sealed, &first).await.expect("apply"));
    assert_eq!(
        f.live_lists(sealed.channel).await.len(),
        2,
        "the handoff list stays after the new authority publishes"
    );
    assert!(f.is_live(handoff.id.as_bytes()).await);
    let _ = outgoing;
}

/// `list` with its `t` tag naming a group, signed again by `signer`.
fn as_group(list: &Event, signer: &Keys) -> Event {
    let tags = list.tags.iter().map(|tag| {
        let mut parts = tag.as_slice().to_vec();
        if parts == ["t", "stream"] {
            parts[1] = "group".into();
        }
        Tag::parse(parts).expect("tag")
    });
    nostr::UnsignedEvent::new(
        signer.public_key(),
        list.created_at,
        list.kind,
        tags,
        list.content.clone(),
    )
    .sign_with_keys(signer)
    .expect("sign list")
}

/// An upgrade and a handoff re-sign kind:39000 under the relay's
/// `mentionable_groups` switch, like the emitter does: with it off, a group
/// whose row still says `mentionable` is re-signed without the flag, and with
/// it on the flag stays. (A handoff that changes no membership queues no
/// discovery refresh, so nothing else would correct a flag re-advertised
/// here.)
/// Mutation: build the re-signed metadata with the policy `true` whatever the
/// switch (in `resign_group_state`) → the switch-off rows are RED; ignore the
/// switch when it is on (always `false`) → the switch-on rows are RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_re_sign_follows_the_mentionable_switch() {
    for switch in [false, true] {
        let f = Fixture::new().await;
        let t = now() - 100;
        let policy = AuthorityListPolicy {
            mentionable_groups: switch,
            ..policy(true)
        };
        let mentioned = |tags: &[Vec<String>]| tags.iter().any(|tag| tag == &["mentionable"]);
        let leftover = |f: &Fixture, channel: Uuid| {
            let (pool, community) = (f.pool.clone(), f.community);
            async move {
                sqlx::query(
                    "UPDATE channels SET channel_type = 'group', mentionable = true, \
                     handle = $3 WHERE community_id = $1 AND id = $2",
                )
                .bind(community.as_uuid())
                .bind(channel)
                .bind(format!("crew-{}", channel.simple()))
                .execute(&pool)
                .await
                .expect("a group that still says mentionable");
            }
        };

        // A handoff, with membership unchanged.
        let sealed = f.sealed().await;
        let owner = key();
        f.accept(&sealed, t, &[(&owner, "owner")]).await;
        leftover(&f, sealed.channel).await;
        let next = Keys::generate().public_key().to_hex();
        let handoff = as_group(
            &f.list_naming(&sealed, t + 10, &[(&owner, "owner")], Some(&next)),
            &sealed.authority,
        );
        applied(
            f.apply_with(&sealed, &handoff, policy)
                .await
                .expect("handoff"),
        );
        let (_, tags, _) = f.live_of(sealed.channel, 39000).await.expect("39000");
        assert_eq!(
            tag_value(&tags, "membership_authority"),
            Some(next.as_str())
        );
        assert_eq!(mentioned(&tags), switch, "handoff, switch {switch}");

        // An upgrade of a channel that had no authority.
        let channel = f.ordinary().await;
        let creator = channel.creator_keys.clone();
        let creator_hex = Fixture::creator_hex(&channel);
        leftover(&f, channel.channel).await;
        let service = Keys::generate().public_key().to_hex();
        let upgrade = as_group(
            &f.list_as(
                &channel,
                &creator,
                t,
                &[(creator_hex.as_str(), "owner")],
                Some(&service),
            ),
            &creator,
        );
        applied(
            f.apply_with(&channel, &upgrade, policy)
                .await
                .expect("upgrade"),
        );
        let (_, tags, _) = f.live_of(channel.channel, 39000).await.expect("39000");
        assert_eq!(
            tag_value(&tags, "membership_authority"),
            Some(service.as_str())
        );
        assert_eq!(mentioned(&tags), switch, "upgrade, switch {switch}");
    }
}

/// A list in which the authority names itself, as every list in a channel that
/// already has one may, hands nothing on: no handoff row, no re-sign, the
/// column and the pending requests as they were.
/// Mutation: treat the signer's own key as a change → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_list_naming_the_authority_itself_changes_nothing() {
    let f = Fixture::new().await;
    let t = now() - 100;
    let sealed = f.sealed().await;
    let owner = key();
    let me = sealed.authority.public_key().to_hex();
    f.accept(&sealed, t, &[(&owner, "owner")]).await;
    let pending = f
        .plant_request_event(sealed.channel, &Keys::generate(), 1, false)
        .await;

    let list = f.list_naming(&sealed, t + 10, &[(&owner, "owner")], Some(&me));
    let done = applied(f.apply(&sealed, &list).await.expect("apply"));
    assert_eq!(done.change, AuthorityChange::None);
    assert!(done.resigned.is_empty());
    assert_eq!(f.column(sealed.channel).await, Some(me));
    let flagged: bool = sqlx::query_scalar(
        "SELECT handoff FROM membership_authority_lists \
         WHERE community_id = $1 AND channel_id = $2 AND list_id = $3",
    )
    .bind(f.community.as_uuid())
    .bind(sealed.channel)
    .bind(list.id.as_bytes().as_slice())
    .fetch_one(&f.pool)
    .await
    .expect("flag");
    assert!(!flagged);
    assert!(f.is_live(pending.id.as_bytes()).await);
}

/// A handoff whose next key is no point on the curve would leave the channel
/// with an authority nobody can be: refused, nothing written.
/// Mutation: drop the key check for a handoff → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_handoff_to_a_key_that_cannot_sign_is_refused() {
    let f = Fixture::new().await;
    let t = now() - 100;
    let sealed = f.sealed().await;
    let owner = key();
    f.accept(&sealed, t, &[(&owner, "owner")]).await;
    let before = f.snapshot(sealed.channel).await;
    let handoff = f.list_naming(&sealed, t + 10, &[(&owner, "owner")], Some(&"0".repeat(64)));
    let write = f.apply(&sealed, &handoff).await.expect("apply");
    assert!(
        matches!(
            write,
            AuthorityListWrite::Declined(ChangeRefusal::InvalidKey)
        ),
        "{write:?}"
    );
    assert_eq!(f.snapshot(sealed.channel).await, before);
}

/// A key that gets the channel back publishes a list that replaces its own
/// handoff list, so the relay stops serving it, and its row stops being kept.
/// The other key's handoff list stays.
/// Mutation: skip `demote_handoff` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_key_that_becomes_the_authority_again_replaces_its_handoff_list() {
    let f = Fixture::new().await;
    let t = now() - 100;
    let sealed = f.sealed().await;
    let a = sealed.authority.clone();
    let b = Keys::generate();
    let owner = key();
    let ab = f.list_naming(
        &sealed,
        t,
        &[(&owner, "owner")],
        Some(&b.public_key().to_hex()),
    );
    applied(f.apply(&sealed, &ab).await.expect("A to B"));
    let ba = f.list_as(
        &sealed,
        &b,
        t + 10,
        &[(&owner, "owner")],
        Some(&a.public_key().to_hex()),
    );
    applied(f.apply(&sealed, &ba).await.expect("B to A"));
    assert_eq!(
        f.column(sealed.channel).await,
        Some(a.public_key().to_hex())
    );
    // A's old handoff list is still the live one until A publishes again.
    assert!(f.is_live(ab.id.as_bytes()).await);
    let again = f.list_as(&sealed, &a, t + 20, &[(&owner, "owner")], None);
    applied(f.apply(&sealed, &again).await.expect("A again"));
    assert!(
        !f.is_live(ab.id.as_bytes()).await,
        "A's handoff list is replaced"
    );
    assert!(f.is_live(ba.id.as_bytes()).await, "B's handoff list stays");
    let kept: Vec<Vec<u8>> = f
        .kept(sealed.channel)
        .await
        .into_iter()
        .map(|row| row.1)
        .collect();
    assert_eq!(
        kept,
        vec![ba.id.as_bytes().to_vec(), again.id.as_bytes().to_vec()]
    );
}

/// The authority hands the channel back to the relay. In one step: the
/// membership is the list, the column is null, pending requests are withdrawn
/// (rows and stored events), decided ones and their events stay, the relay
/// signs its own kind:39002 again dated past the handoff list (which is dated
/// ahead of the clock here), kind:39000 no longer names an authority, and the
/// handoff list is still served. A later upgrade must be newer than the relay's
/// list.
/// Mutations: keep pending requests, drop the relay's re-signed list, date it
/// at the clock instead of past the handoff list, date it at the handoff list
/// instead of one second past it, or skip `set_authority` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_handoff_to_none_returns_the_channel_to_the_relay() {
    let f = Fixture::new().await;
    let t = now() - 100;
    let relay_key = test_policy().relay_keys.public_key().to_bytes().to_vec();
    let sealed = f.sealed().await;
    let (owner, member) = (sealed.creator_keys.public_key().to_hex(), key());
    f.accept(&sealed, t, &[(&owner, "owner")]).await;
    let pending_a = f
        .plant_request_event(sealed.channel, &Keys::generate(), 1, false)
        .await;
    let pending_b = f
        .plant_request_event(sealed.channel, &Keys::generate(), 1, false)
        .await;
    let decided = f
        .plant_request_event(sealed.channel, &Keys::generate(), 1, true)
        .await;

    let ahead = now() + 300;
    let handoff = f.list_naming(
        &sealed,
        ahead,
        &[(&owner, "owner"), (&member, "member")],
        Some("none"),
    );
    let done = applied(f.apply(&sealed, &handoff).await.expect("apply"));
    assert_eq!(done.change, AuthorityChange::HandedOff { to: None });
    assert_eq!(done.authority, None);
    assert_eq!(f.column(sealed.channel).await, None);
    let mut expected = vec![
        (owner.clone(), "owner".to_string()),
        (member.clone(), "member".to_string()),
    ];
    expected.sort();
    assert_eq!(f.roster(sealed.channel).await, expected);

    // Pending requests: gone, rows and events. Decided: kept.
    assert!(!f.is_live(pending_a.id.as_bytes()).await);
    assert!(!f.is_live(pending_b.id.as_bytes()).await);
    assert!(f.is_live(decided.id.as_bytes()).await);
    assert_eq!(
        f.request_rows(sealed.channel).await,
        vec![(decided.id.as_bytes().to_vec(), true)]
    );

    // The relay's list is back, signed by the relay, matching the roster,
    // dated past the handoff list; the handoff list is still served.
    assert_eq!(done.resigned.len(), 3);
    let (signer, tags, created_at) = f.live_of(sealed.channel, 39002).await.expect("a list");
    assert_eq!(signer, relay_key);
    assert_eq!(created_at, ahead + 1);
    // Newer than the handoff list, and exactly its members with its roles
    // (NIP-MA: the relay signs its first list in the same step).
    assert!(created_at > handoff.created_at.as_secs());
    // Neither tag belongs on the relay's list: it has no authority, and the
    // list does not expire.
    for name in ["membership_authority", "valid_until"] {
        assert_eq!(tag_value(&tags, name), None, "no {name} tag");
    }
    let mut listed: Vec<(String, String)> = tags
        .iter()
        .filter(|tag| tag[0] == "p")
        .map(|tag| (tag[1].clone(), tag[3].clone()))
        .collect();
    listed.sort();
    assert_eq!(listed, expected);
    assert!(f.is_live(handoff.id.as_bytes()).await);
    assert_eq!(f.live_lists(sealed.channel).await.len(), 2);
    let (_, tags, _) = f.live_of(sealed.channel, 39000).await.expect("39000");
    assert_eq!(tag_value(&tags, "membership_authority"), None);
    let community = f.community.as_uuid().to_string();
    assert_eq!(tag_value(&tags, "community"), Some(community.as_str()));

    // The channel is an ordinary one: the outgoing key's lists are refused,
    // and an owner's upgrade must be newer than the relay's list.
    let late = f.list_naming(&sealed, ahead + 5, &[(&owner, "owner")], None);
    let write = f.apply(&sealed, &late).await.expect("apply");
    assert!(
        matches!(write, AuthorityListWrite::NotAuthorityChannel),
        "{write:?}"
    );
    let service = Keys::generate();
    let creator = sealed.creator_keys.clone();
    let service_hex = service.public_key().to_hex();
    let early = f.list_as(
        &sealed,
        &creator,
        ahead,
        &[(&owner, "owner")],
        Some(&service_hex),
    );
    let write = f.apply(&sealed, &early).await.expect("apply");
    assert!(
        matches!(write, AuthorityListWrite::Refused(ListRejection::NotNewer)),
        "{write:?}"
    );
    let upgrade = f.list_as(
        &sealed,
        &creator,
        ahead + 2,
        &[(&owner, "owner")],
        Some(&service_hex),
    );
    let done = applied(f.apply(&sealed, &upgrade).await.expect("apply"));
    assert_eq!(done.change, AuthorityChange::Upgraded);
    // The relay's list is retired again; both handoff-era lists are not.
    let (signer, _, _) = f.live_of(sealed.channel, 39002).await.expect("a list");
    assert_ne!(signer, relay_key);
    assert!(f.is_live(handoff.id.as_bytes()).await);

    // The relay's first list is dated max(now, handoff + 1): a handoff list
    // behind the clock, at it and ahead of it (above, where the +1 decides).
    for (label, offset) in [("behind", -50_i64), ("at the clock", 0)] {
        let before = now();
        let sealed = f.sealed().await;
        let owner = sealed.creator_keys.public_key().to_hex();
        f.accept(&sealed, before - 100, &[(&owner, "owner")]).await;
        let at = before.saturating_add_signed(offset);
        let handoff = f.list_naming(&sealed, at, &[(&owner, "owner")], Some("none"));
        applied(f.apply(&sealed, &handoff).await.expect("apply"));
        let after = now();
        let (signer, tags, created_at) = f.live_of(sealed.channel, 39002).await.expect("a list");
        assert_eq!(signer, relay_key, "{label}");
        assert!(
            created_at >= before.max(at + 1) && created_at <= after.max(at + 1),
            "{label}: dated max(now, handoff + 1): {created_at} not in [{}, {}]",
            before.max(at + 1),
            after.max(at + 1)
        );
        assert_eq!(tag_value(&tags, "membership_authority"), None, "{label}");
        assert_eq!(tag_value(&tags, "valid_until"), None, "{label}");
    }
}

fn key_hex() -> String {
    Keys::generate().public_key().to_hex()
}

/// An upgrade or handoff waits for the relay's group-state locks that the
/// re-sign needs, then re-signs after the holder: a re-sign that read the
/// channel before the change can't land after it (kind:39000 ends up naming the
/// new authority whichever came first).
/// Mutation: drop the relay lock loop for lists that name an authority → the
/// apply does not wait, RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_change_waits_for_a_group_state_snapshot_and_ends_newer() {
    let f = Fixture::new().await;
    let t = now() - 100;
    let channel = f.ordinary().await;
    let owner = channel.creator_keys.clone();
    let owner_hex = Fixture::creator_hex(&channel);
    let service = key_hex();
    let relay_key = test_policy().relay_keys.public_key().to_bytes().to_vec();

    // A snapshot of the channel's kind:39000 is open: its reader took the lock
    // and read the channel as an ordinary one.
    let held = crate::channel::lock_group_state_snapshot(
        &f.pool,
        f.community,
        channel.channel,
        39000,
        &relay_key,
    )
    .await
    .expect("snapshot");
    assert!(held.channel.membership_authority.is_none());

    let upgrade = f.list_as(
        &channel,
        &owner,
        t,
        &[(&owner_hex, "owner")],
        Some(&service),
    );
    let db = f.db.clone();
    let (community, channel_id) = (f.community, channel.channel);
    let mut task = tokio::spawn(async move {
        db.apply_authority_list(
            Scope::Channel(community, channel_id),
            &upgrade,
            now(),
            policy(true),
        )
        .await
    });
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(500), &mut task)
            .await
            .is_err(),
        "the change waits for the snapshot's lock"
    );
    // The snapshot's stale event lands first, then the change re-signs over it.
    let stale = held.channel.clone();
    let tags: Vec<nostr::Tag> = crate::channel::group_metadata_tags(&stale, &[], true)
        .into_iter()
        .map(|tag| Tag::parse(tag).expect("tag"))
        .collect();
    let stale_event = EventBuilder::new(Kind::Custom(39000), "")
        .tags(tags)
        .custom_created_at(Timestamp::from(
            held.latest_created_at.map_or(now(), |t| t + 1).max(now()),
        ))
        .sign_with_keys(test_policy().relay_keys)
        .expect("sign");
    held.replace(&stale_event).await.expect("stale write");
    applied(task.await.expect("join").expect("apply"));
    let (_, tags, _) = f.live_of(channel.channel, 39000).await.expect("39000");
    assert_eq!(
        tag_value(&tags, "membership_authority"),
        Some(service.as_str())
    );
}

/// Which of the channel's kept lists are handoff lists, as hex ids.
async fn handoff_rows(f: &Fixture, channel: Uuid) -> Vec<Vec<u8>> {
    sqlx::query_scalar(
        "SELECT list_id FROM membership_authority_lists \
         WHERE community_id = $1 AND channel_id = $2 AND handoff ORDER BY seq",
    )
    .bind(f.community.as_uuid())
    .bind(channel)
    .fetch_all(&f.pool)
    .await
    .expect("handoff rows")
}

/// An owner's upgrade naming another key stays live in the owner's own
/// coordinate, which nothing but the owner's next list replaces, so it is kept
/// like a handoff list: its row survives the new authority publishing and any
/// prune, until the owner's own newer list replaces it. An upgrade naming the
/// owner itself is the authority's current list and is no handoff list.
/// Mutation: record an upgrade as an ordinary row (`handoff: false` for
/// `AuthorityChange::Upgraded`) → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_upgrade_naming_another_key_is_kept_like_a_handoff_list() {
    let f = Fixture::new().await;
    let t = now() - 100;
    let channel = f.ordinary().await;
    let owner = channel.creator_keys.clone();
    let owner_hex = Fixture::creator_hex(&channel);
    let service = Keys::generate();
    let roster = [(owner_hex.as_str(), "owner")];

    let upgrade = f.list_as(
        &channel,
        &owner,
        t,
        &roster,
        Some(&service.public_key().to_hex()),
    );
    applied(
        f.apply_with(&channel, &upgrade, policy(true))
            .await
            .expect("upgrade"),
    );
    assert_eq!(
        handoff_rows(&f, channel.channel).await,
        vec![upgrade.id.as_bytes().to_vec()]
    );

    // The service publishes and prunes run; the upgrade's row stays, and so
    // does the event, which nothing replaces.
    let first = f.list_as(&channel, &service, t + 10, &roster, None);
    applied(
        f.apply_with(&channel, &first, policy(true))
            .await
            .expect("service"),
    );
    let kept: Vec<Vec<u8>> = f
        .kept(channel.channel)
        .await
        .into_iter()
        .map(|row| row.1)
        .collect();
    assert_eq!(
        kept,
        vec![upgrade.id.as_bytes().to_vec(), first.id.as_bytes().to_vec()]
    );
    assert!(f.is_live(upgrade.id.as_bytes()).await);

    // The channel comes back to the owner, whose next list replaces the
    // upgrade list: it stops being one and is pruned.
    let back = f.list_as(&channel, &service, t + 20, &roster, Some(&owner_hex));
    applied(
        f.apply_with(&channel, &back, policy(true))
            .await
            .expect("back"),
    );
    // The creator is the authority again, so the list names its own key.
    let again = f.list_as(&channel, &owner, t + 30, &roster, Some(&owner_hex));
    applied(
        f.apply_with(&channel, &again, policy(true))
            .await
            .expect("owner again"),
    );
    assert!(!f.is_live(upgrade.id.as_bytes()).await);
    assert_eq!(
        handoff_rows(&f, channel.channel).await,
        vec![back.id.as_bytes().to_vec()]
    );

    // An upgrade naming the owner itself is the authority's own list.
    let other = f.ordinary().await;
    let other_owner = other.creator_keys.clone();
    let other_hex = Fixture::creator_hex(&other);
    let own = f.list_as(
        &other,
        &other_owner,
        t,
        &[(other_hex.as_str(), "owner")],
        Some(&other_hex),
    );
    applied(
        f.apply_with(&other, &own, policy(true))
            .await
            .expect("self upgrade"),
    );
    assert!(handoff_rows(&f, other.channel).await.is_empty());
}

/// What a user reads of a channel's lists outside the channel, key by key
/// ([`crate::Db::member_list_grants`]), as sorted list ids.
async fn reads_of(f: &Fixture, user: &Keys) -> Vec<Vec<u8>> {
    let mut ids: Vec<Vec<u8>> =
        f.db.member_list_grants(Scope::User(f.community, user.public_key()))
            .await
            .expect("reads")
            .into_iter()
            .map(|grant| grant.list_id)
            .collect();
    ids.sort();
    ids
}

fn sorted(mut ids: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    ids.sort();
    ids
}

/// A handoff list stays served after the channel moved on, and who may read it
/// is the list's own rule (NIP-MA, "Who can read the list", with the handoff
/// list in place of the current one): the channel's authority as it is now, a
/// key the list names, and a key it removed, never a key it names a `writer`
/// or removed while one. A key that is not named or removed by a list reads
/// none of it, the outgoing authority included. Two lists of a channel are two
/// rules: a key the newer list removed and the older one named reads both.
/// An operator's takedown of a list ends its readers.
/// Mutation: drop the `blocked` exclusion from either read, drop the authority
/// arm, the `removed` arm or the `members` arm of `MEMBER_LIST_GRANTS_SQL`,
/// or the `deleted_at` test → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_handoff_list_is_read_by_its_own_readers() {
    let f = Fixture::new().await;
    let t = now() - 100;
    let sealed = f.sealed().await;
    let a = sealed.authority.clone();
    let b = Keys::generate();
    let (owner, kept, dropped, dropped_writer, named_writer, stranger) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    let hex = |k: &Keys| k.public_key().to_hex();
    f.accept(
        &sealed,
        t,
        &[
            (&hex(&owner), "owner"),
            (&hex(&kept), "member"),
            (&hex(&dropped), "member"),
            (&hex(&dropped_writer), "writer"),
        ],
    )
    .await;

    // A hands the channel to B, naming a writer and dropping two keys.
    let handoff = f.list_naming(
        &sealed,
        t + 10,
        &[
            (&hex(&owner), "owner"),
            (&hex(&kept), "member"),
            (&hex(&named_writer), "writer"),
        ],
        Some(&hex(&b)),
    );
    applied(f.apply(&sealed, &handoff).await.expect("handoff"));
    let h = handoff.id.as_bytes().to_vec();
    assert_eq!(reads_of(&f, &b).await, vec![h.clone()], "the new authority");
    assert_eq!(reads_of(&f, &dropped).await, vec![h.clone()], "removed");
    assert!(
        reads_of(&f, &dropped_writer).await.is_empty(),
        "removed writer"
    );
    assert!(reads_of(&f, &named_writer).await.is_empty(), "named writer");
    assert!(reads_of(&f, &a).await.is_empty(), "the outgoing authority");
    assert!(reads_of(&f, &stranger).await.is_empty(), "a stranger");
    assert!(
        reads_of(&f, &kept).await.is_empty(),
        "a member reads it through the channel"
    );

    // B publishes a list that drops `kept`: two lists, two rules.
    let current = f.list_as(&sealed, &b, t + 20, &[(&hex(&owner), "owner")], None);
    applied(f.apply(&sealed, &current).await.expect("current list"));
    let c = current.id.as_bytes().to_vec();
    assert_eq!(
        reads_of(&f, &b).await,
        sorted(vec![h.clone(), c.clone()]),
        "the authority reads every list"
    );
    assert_eq!(
        reads_of(&f, &kept).await,
        sorted(vec![h.clone(), c.clone()]),
        "removed by the current list, and named by the handoff list"
    );
    assert_eq!(reads_of(&f, &dropped).await, vec![h.clone()]);
    assert!(reads_of(&f, &named_writer).await.is_empty());

    // The members of the reads: for the fan-out, the same rule per list.
    let readers = |list: Vec<u8>, who: Vec<&Keys>| {
        let (f, channel) = (&f, sealed.channel);
        let keys: Vec<Vec<u8>> = who
            .iter()
            .map(|k| k.public_key().to_bytes().to_vec())
            .collect();
        async move {
            let mut found =
                f.db.member_list_readers(Scope::Channel(f.community, channel), &list, &keys)
                    .await
                    .expect("readers");
            found.sort();
            found
        }
    };
    let everyone = vec![
        &a,
        &b,
        &kept,
        &dropped,
        &dropped_writer,
        &named_writer,
        &stranger,
    ];
    let expect = |who: &[&Keys]| {
        let mut keys: Vec<Vec<u8>> = who
            .iter()
            .map(|k| k.public_key().to_bytes().to_vec())
            .collect();
        keys.sort();
        keys
    };
    assert_eq!(
        readers(h.clone(), everyone.clone()).await,
        expect(&[&b, &kept, &dropped])
    );
    assert_eq!(readers(c.clone(), everyone).await, expect(&[&b, &kept]));

    // Taken down by the operator, the handoff list is served to no one: the
    // read of the list drops it. The grants are decided from the channel's own
    // rows and do not read `events` (a lock on it must not hold up a reader's
    // access lookup), so they still name it.
    sqlx::query("UPDATE events SET deleted_at = now() WHERE community_id = $1 AND id = $2")
        .bind(f.community.as_uuid())
        .bind(&h)
        .execute(&f.pool)
        .await
        .expect("take down");
    assert!(!f.is_live(&h).await);
    assert_eq!(reads_of(&f, &dropped).await, vec![h.clone()]);
}

/// A channel the relay holds again after a handoff to `none` still serves the
/// handoff list, and its readers keep their rule: the relay's own lists belong
/// to the channel's members.
/// Mutation: let the authority arm read a channel's lists whatever the column
/// says (no `deleted_at` test), or key the removed arm on the channel having an
/// authority → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_handoff_to_none_leaves_its_list_to_the_keys_it_dropped() {
    let f = Fixture::new().await;
    let t = now() - 100;
    let sealed = f.sealed().await;
    let (owner, dropped) = (Keys::generate(), Keys::generate());
    let hex = |k: &Keys| k.public_key().to_hex();
    f.accept(
        &sealed,
        t,
        &[(&hex(&owner), "owner"), (&hex(&dropped), "member")],
    )
    .await;
    let handoff = f.list_naming(&sealed, t + 10, &[(&hex(&owner), "owner")], Some("none"));
    let done = applied(f.apply(&sealed, &handoff).await.expect("handoff"));
    assert_eq!(f.column(sealed.channel).await, None);
    assert_eq!(done.authority, None);
    assert_eq!(
        reads_of(&f, &dropped).await,
        vec![handoff.id.as_bytes().to_vec()]
    );
    assert!(
        reads_of(&f, &sealed.authority).await.is_empty(),
        "the channel has no authority to read it any more"
    );
}

/// The refusal of a deletion keys on what the channel keeps, not on who the
/// authority is: an authority's current list and a handoff list are both kept,
/// the relay's own list is not.
/// Mutation: answer from the channel's column instead of the history → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_channel_keeps_every_list_a_key_besides_the_relay_signed() {
    let f = Fixture::new().await;
    let t = now() - 100;
    let sealed = f.sealed().await;
    let a = sealed.authority.clone();
    let b = Keys::generate();
    let owner = key();
    let scope = Scope::Channel(f.community, sealed.channel);
    let a_bytes = a.public_key().to_bytes().to_vec();
    let b_bytes = b.public_key().to_bytes().to_vec();

    let first = f.accept(&sealed, t, &[(&owner, "owner")]).await;
    assert!(f.db.is_authority_list(scope.clone(), &first).await.unwrap());
    assert!(f
        .db
        .has_authority_list(scope.clone(), &a_bytes)
        .await
        .unwrap());
    assert!(!f
        .db
        .has_authority_list(scope.clone(), &b_bytes)
        .await
        .unwrap());

    let handoff = f.list_naming(
        &sealed,
        t + 10,
        &[(&owner, "owner")],
        Some(&b.public_key().to_hex()),
    );
    applied(f.apply(&sealed, &handoff).await.expect("handoff"));
    assert!(f
        .db
        .is_authority_list(scope.clone(), handoff.id.as_bytes())
        .await
        .unwrap());
    assert!(
        f.db.has_authority_list(scope.clone(), &a_bytes)
            .await
            .unwrap(),
        "the outgoing key's handoff list is kept though it is no longer the authority"
    );
    let relay = f
        .plant_list(&sealed, test_policy().relay_keys, t - 20, false)
        .await;
    assert!(!f
        .db
        .is_authority_list(scope.clone(), relay.id.as_bytes())
        .await
        .unwrap());
    assert!(!f
        .db
        .has_authority_list(scope, &test_policy().relay_keys.public_key().to_bytes())
        .await
        .unwrap());
}

/// A key a list removed while it was a `writer` does not read that list, even
/// when it is the channel's authority as the list hands the channel to it: the
/// authority arm obeys the same exclusion as the others.
/// Mutation: drop the removed writers from `blocked` in `apply_authority_list`
/// → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_incoming_authority_removed_as_a_writer_does_not_read_the_handoff_list() {
    let f = Fixture::new().await;
    let t = now() - 100;
    let sealed = f.sealed().await;
    let b = Keys::generate();
    let owner = key();
    let b_hex = b.public_key().to_hex();
    f.accept(&sealed, t, &[(&owner, "owner"), (&b_hex, "writer")])
        .await;
    let handoff = f.list_naming(&sealed, t + 10, &[(&owner, "owner")], Some(&b_hex));
    applied(f.apply(&sealed, &handoff).await.expect("handoff"));
    assert_eq!(f.column(sealed.channel).await, Some(b_hex));
    assert!(
        reads_of(&f, &b).await.is_empty(),
        "removed while a writer by the list that handed it the channel"
    );
}

/// An upgrade list that names another key is read, once the new authority has
/// published, by its own rule as a handoff list is: the authority as it is now,
/// the keys the upgrade names and the keys it removed, never a writer.
/// Mutation: record an upgrade as an ordinary row, so the history stops
/// holding it (`handoff: false` for `AuthorityChange::Upgraded`) → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_upgrade_list_is_read_by_its_own_readers() {
    let f = Fixture::new().await;
    let t = now() - 100;
    let channel = f.ordinary().await;
    let owner = channel.creator_keys.clone();
    let owner_hex = Fixture::creator_hex(&channel);
    let service = Keys::generate();
    let (kept, dropped, named_writer, stranger) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    let hex = |k: &Keys| k.public_key().to_hex();
    f.set_role(channel.channel, &hex(&kept), "member").await;
    f.set_role(channel.channel, &hex(&dropped), "member").await;

    let upgrade = f.list_as(
        &channel,
        &owner,
        t,
        &[
            (&owner_hex, "owner"),
            (&hex(&kept), "member"),
            (&hex(&named_writer), "writer"),
        ],
        Some(&hex(&service)),
    );
    applied(
        f.apply_with(&channel, &upgrade, policy(true))
            .await
            .expect("upgrade"),
    );
    let current = f.list_as(&channel, &service, t + 10, &[(&owner_hex, "owner")], None);
    applied(
        f.apply_with(&channel, &current, policy(true))
            .await
            .expect("the service's list"),
    );
    let (u, c) = (
        upgrade.id.as_bytes().to_vec(),
        current.id.as_bytes().to_vec(),
    );
    assert_eq!(
        reads_of(&f, &service).await,
        sorted(vec![u.clone(), c.clone()]),
        "the authority reads every list"
    );
    assert_eq!(
        reads_of(&f, &kept).await,
        sorted(vec![u.clone(), c.clone()]),
        "named by the upgrade, removed by the service's list"
    );
    assert_eq!(reads_of(&f, &dropped).await, vec![u.clone()], "removed");
    assert!(reads_of(&f, &named_writer).await.is_empty(), "named writer");
    assert!(reads_of(&f, &stranger).await.is_empty(), "a stranger");
}

/// Whether `user` may read the kind:39000 of `channel` without reading the
/// channel, by the list read and by the per-channel check the fan-out uses.
async fn reads_metadata(f: &Fixture, channel: Uuid, user: &Keys) -> bool {
    let listed =
        f.db.group_metadata_channels(Scope::User(f.community, user.public_key()))
            .await
            .expect("group_metadata_channels")
            .contains(&channel);
    let live = !f
        .db
        .group_metadata_readers(
            Scope::Channel(f.community, channel),
            &[user.public_key().to_bytes().to_vec()],
        )
        .await
        .expect("group_metadata_readers")
        .is_empty();
    assert_eq!(listed, live, "the two reads agree");
    listed
}

/// The creator of a private authority channel reads its kind:39000 until the
/// channel has accepted a list from its authority (NIP-MA), and not again: a
/// handoff to a key that has not published yet does not reopen the window. An
/// upgrade opens none: the owner's upgrade list is the channel's first list.
/// The authority reads it always.
/// Mutation: close the creator's branch by the current authority's lists only
/// (drop the `membership_authority_lists` test from either SQL) → the handoff
/// step goes RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_creator_does_not_read_the_metadata_again_after_a_handoff() {
    let f = Fixture::new().await;
    let t = now() - 100;
    let sealed = f.sealed().await;
    let (creator, k1, k2) = (
        sealed.creator_keys.clone(),
        sealed.authority.clone(),
        Keys::generate(),
    );
    let owner = key();
    assert!(
        reads_metadata(&f, sealed.channel, &creator).await,
        "the creator reads it before the first list"
    );

    // K1's first list closes the window.
    f.accept(&sealed, t, &[(&owner, "owner")]).await;
    assert!(!reads_metadata(&f, sealed.channel, &creator).await);
    assert!(reads_metadata(&f, sealed.channel, &k1).await);

    // K1 hands the channel to K2, which has not published: the creator still
    // does not read, and K2, the authority now, does.
    let handoff = f.list_naming(
        &sealed,
        t + 10,
        &[(&owner, "owner")],
        Some(&k2.public_key().to_hex()),
    );
    applied(f.apply(&sealed, &handoff).await.expect("handoff"));
    assert!(
        !reads_metadata(&f, sealed.channel, &creator).await,
        "a handoff does not reopen the creator's read"
    );
    assert!(reads_metadata(&f, sealed.channel, &k2).await);
    assert!(!reads_metadata(&f, sealed.channel, &k1).await);

    // K2 publishes: nothing changes for the creator.
    let first = f.list_as(&sealed, &k2, t + 20, &[(&owner, "owner")], None);
    applied(f.apply(&sealed, &first).await.expect("K2's list"));
    assert!(!reads_metadata(&f, sealed.channel, &creator).await);
    assert!(reads_metadata(&f, sealed.channel, &k2).await);
}

/// An upgrade gives the creator no window to read the kind:39000: the owner's
/// upgrade list is the channel's first list. A creator the upgrade dropped,
/// and that is not the new authority, reads nothing of the channel, though the
/// new authority has not published. The new authority reads it at once.
/// Mutation: close the creator's branch by the authority's own lists only
/// (drop the `membership_authority_lists` test from either SQL) → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_upgrade_leaves_the_dropped_creator_no_metadata_window() {
    let f = Fixture::new().await;
    let t = now() - 100;
    let channel = f.ordinary().await;
    let creator = channel.creator_keys.clone();
    let (owner, service) = (Keys::generate(), Keys::generate());
    f.set_role(channel.channel, &owner.public_key().to_hex(), "owner")
        .await;
    // An ordinary channel has no authority, so the creator reads no
    // metadata this way: it is a member.
    assert!(!reads_metadata(&f, channel.channel, &creator).await);

    let upgrade = f.list_as(
        &channel,
        &owner,
        t,
        &[(&owner.public_key().to_hex(), "owner")],
        Some(&service.public_key().to_hex()),
    );
    applied(
        f.apply_with(&channel, &upgrade, policy(true))
            .await
            .expect("upgrade"),
    );
    assert!(!f
        .roster(channel.channel)
        .await
        .iter()
        .any(|(key, _)| { *key == Fixture::creator_hex(&channel) }));
    assert!(
        !reads_metadata(&f, channel.channel, &creator).await,
        "the dropped creator has no window"
    );
    assert!(reads_metadata(&f, channel.channel, &service).await);
}
