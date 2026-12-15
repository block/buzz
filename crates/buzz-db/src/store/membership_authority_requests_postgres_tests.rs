//! Postgres-backed tests for taking a pending membership request back
//! (NIP-MA): the request's row goes with its event, in one transaction, under
//! the channel's membership lock, and a decided request is never deleted.

use std::time::Duration;

use super::membership_authority_lists_postgres_tests::{key, now, Fixture, Sealed};
use crate::event::DeletionTarget;
use crate::membership_authority_requests::{RequestVerdict, RequestWrite};
use crate::Scope;
use chrono::DateTime;
use nostr::{Event, EventBuilder, Keys, Kind, Tag};
use uuid::Uuid;

impl Fixture {
    /// A kind:`kind` request by `requester` in the channel, stored with its
    /// row as the current list's `after_seq`.
    async fn store_request(&self, sealed: &Sealed, requester: &Keys, kind: u16) -> Event {
        let event = EventBuilder::new(Kind::Custom(kind), "")
            .tags([Tag::parse(["h", &sealed.channel.to_string()]).expect("h tag")])
            .sign_with_keys(requester)
            .expect("sign request");
        self.db
            .insert_event(Scope::Channel(self.community, sealed.channel), &event)
            .await
            .expect("store the request event");
        sqlx::query(
            "INSERT INTO membership_authority_requests \
             (community_id, channel_id, request_id, pubkey, after_seq) VALUES ($1, $2, $3, $4, 1)",
        )
        .bind(self.community.as_uuid())
        .bind(sealed.channel)
        .bind(event.id.as_bytes().as_slice())
        .bind(requester.public_key().to_bytes().as_slice())
        .execute(&self.pool)
        .await
        .expect("store the request row");
        event
    }

    /// A kind:5 by `requester` for `target`, written as the relay writes it.
    async fn delete(&self, sealed: &Sealed, requester: &Keys, target: &Event) -> crate::Result<()> {
        let deletion = EventBuilder::new(Kind::Custom(5), "")
            .tags([Tag::event(target.id)])
            .sign_with_keys(requester)
            .expect("sign deletion");
        let targets = [DeletionTarget {
            event_id: target.id.as_bytes(),
            created_at: DateTime::from_timestamp(target.created_at.as_secs() as i64, 0)
                .expect("timestamp"),
            parent_event_id: None,
            root_event_id: None,
        }];
        self.db
            .insert_deletion_event(
                Scope::Channel(self.community, sealed.channel),
                &deletion,
                None,
                &targets,
                &Keys::generate(),
            )
            .await
            .map(|_| ())
    }

    async fn rows(&self, sealed: &Sealed) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM membership_authority_requests \
             WHERE community_id = $1 AND channel_id = $2",
        )
        .bind(self.community.as_uuid())
        .bind(sealed.channel)
        .fetch_one(&self.pool)
        .await
        .expect("count rows")
    }

    async fn live(&self, event: &Event) -> bool {
        sqlx::query_scalar(
            "SELECT deleted_at IS NULL FROM events WHERE community_id = $1 AND id = $2",
        )
        .bind(self.community.as_uuid())
        .bind(event.id.as_bytes().as_slice())
        .fetch_one(&self.pool)
        .await
        .expect("event liveness")
    }
}

/// Deleting a request's event removes its row in the same transaction, and
/// the lists only that request could still cite go with it. Another pending
/// request keeps its own bound. The row goes whichever kind of request the
/// event is.
/// Mutations: drop the `remove_request` call, the row delete, or the
/// prune → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn withdrawing_a_pending_request_removes_its_row_and_prunes() {
    let f = Fixture::new().await;
    let sealed = f.sealed().await;
    let (a, t) = (key(), now() - 100);
    f.accept(&sealed, t, &[(&a, "owner")]).await;
    let (first, second) = (Keys::generate(), Keys::generate());
    let old = f.store_request(&sealed, &first, 9021).await;
    let newer = f.store_request(&sealed, &second, 9000).await;
    // Raise the second request's bound past the first's.
    sqlx::query(
        "UPDATE membership_authority_requests SET after_seq = 3 \
         WHERE community_id = $1 AND request_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(newer.id.as_bytes().as_slice())
    .execute(&f.pool)
    .await
    .expect("move the bound");
    for n in 1..5 {
        f.accept(&sealed, t + n, &[(&a, "owner")]).await;
    }
    let seqs = |kept: Vec<(i64, Vec<u8>, Vec<String>)>| -> Vec<i64> {
        kept.into_iter().map(|k| k.0).collect()
    };
    // The oldest pending request (after_seq 1) holds lists 2 to 5.
    assert_eq!(seqs(f.kept(sealed.channel).await), vec![2_i64, 3, 4, 5]);

    f.delete(&sealed, &first, &old).await.expect("withdraw");
    assert!(!f.live(&old).await, "the event is deleted");
    assert_eq!(f.rows(&sealed).await, 1, "its row is gone, the other stays");
    // The other request cites a list after seq 3.
    assert_eq!(seqs(f.kept(sealed.channel).await), vec![4_i64, 5]);

    f.delete(&sealed, &second, &newer).await.expect("withdraw");
    assert_eq!(f.rows(&sealed).await, 0);
    assert_eq!(seqs(f.kept(sealed.channel).await), vec![5_i64]);
}

/// A request the authority has decided is never deleted, even by its author
/// and even if the relay's own check were skipped: the deletion fails and the
/// event stays live, the row and the lists as they were.
/// Mutation: drop the decided check under the lock → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_decided_request_is_not_deleted() {
    let f = Fixture::new().await;
    let sealed = f.sealed().await;
    let a = key();
    f.accept(&sealed, now() - 100, &[(&a, "owner")]).await;
    let requester = Keys::generate();
    let request = f.store_request(&sealed, &requester, 9021).await;
    sqlx::query(
        "UPDATE membership_authority_requests SET decision_id = request_id \
         WHERE community_id = $1 AND request_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(request.id.as_bytes().as_slice())
    .execute(&f.pool)
    .await
    .expect("decide");
    f.delete(&sealed, &requester, &request)
        .await
        .expect_err("a decided request stays");
    assert!(f.live(&request).await);
    assert_eq!(f.rows(&sealed).await, 1);
}

/// A withdrawal takes the channel's membership lock before it touches the
/// request, as a decision does, so the two of one request never interleave.
/// Held by another transaction, the lock stops the withdrawal until it is
/// released. (A decision that commits first is the decided case above: the
/// row lock the withdrawal then waits on ends with the decision.)
/// Mutation: drop `lock_channel_for_member_put` from `remove_request`
/// → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_withdrawal_waits_for_the_membership_lock() {
    let f = Fixture::new().await;
    let sealed = f.sealed().await;
    let a = key();
    f.accept(&sealed, now() - 100, &[(&a, "owner")]).await;
    let requester = Keys::generate();
    let request = f.store_request(&sealed, &requester, 9021).await;

    let mut holder = f.pool.begin().await.expect("begin");
    crate::channel_members::acquire_channel_membership_lock(
        &mut holder,
        f.community,
        sealed.channel,
    )
    .await
    .expect("hold the lock");
    let withdrawal = {
        let (f, sealed, requester, request) = (
            f.clone(),
            sealed.clone(),
            requester.clone(),
            request.clone(),
        );
        tokio::spawn(async move { f.delete(&sealed, &requester, &request).await })
    };
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !withdrawal.is_finished(),
        "the withdrawal waits for the lock"
    );
    holder.commit().await.expect("release the lock");
    withdrawal
        .await
        .expect("join")
        .expect("the withdrawal then goes through");
    assert!(!f.live(&request).await);
    assert_eq!(f.rows(&sealed).await, 0);
}

/// A request is stored with its row in one transaction, or not at all: a
/// refusal, a request that changes nothing, a capped key, an archived
/// channel and a channel with no authority each leave no event and no row,
/// and a resend of a pending request is answered pending, not stored again.
/// The row's bound is the current list's seq.
/// Mutation: commit instead of rolling back on the refused arm, drop the
/// `after_seq` read, or the archived check → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_request_is_stored_with_its_row_or_not_at_all() {
    let f = Fixture::new().await;
    let sealed = f.sealed().await;
    let a = key();
    f.accept(&sealed, now() - 100, &[(&a, "owner")]).await;
    f.accept(&sealed, now() - 99, &[(&a, "owner")]).await;
    let scope = || Scope::Channel(f.community, sealed.channel);
    let requester = Keys::generate();
    let request = |kind: u16, by: &Keys| {
        EventBuilder::new(Kind::Custom(kind), "")
            .tags([
                Tag::parse(["h", &sealed.channel.to_string()]).expect("h tag"),
                // Makes each request its own event within one second.
                Tag::parse(["x", &Uuid::new_v4().to_string()]).expect("x tag"),
            ])
            .sign_with_keys(by)
            .expect("sign request")
    };
    let stored = |event: &Event| {
        let pool = f.pool.clone();
        let (community, id) = (f.community.as_uuid(), event.id.as_bytes().to_vec());
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM events WHERE community_id = $1 AND id = $2",
            )
            .bind(community)
            .bind(id)
            .fetch_one(&pool)
            .await
            .expect("count")
                == 1
        }
    };
    let ok = |_: &crate::membership_authority_requests::LockedChannel| Ok(RequestVerdict::Store);

    let first = request(9021, &requester);
    let write = f.db.store_membership_request(scope(), &first, 2, ok).await;
    assert!(matches!(write, Ok(RequestWrite::Stored(_))), "{write:?}");
    let bound: i64 = sqlx::query_scalar(
        "SELECT after_seq FROM membership_authority_requests WHERE request_id = $1",
    )
    .bind(first.id.as_bytes().as_slice())
    .fetch_one(&f.pool)
    .await
    .expect("row");
    assert_eq!(bound, 2, "bounded by the list current when it was stored");
    let again = f.db.store_membership_request(scope(), &first, 2, ok).await;
    // A resend of a request that is still pending is told so.
    assert!(matches!(again, Ok(RequestWrite::Pending(_))), "{again:?}");
    assert_eq!(f.rows(&sealed).await, 1);

    let refused = request(9000, &requester);
    let write =
        f.db.store_membership_request(scope(), &refused, 2, |_| Err("no".into()))
            .await;
    assert!(
        matches!(&write, Ok(RequestWrite::Refused(r)) if r == "no"),
        "{write:?}"
    );
    let nothing = request(9022, &requester);
    let write =
        f.db.store_membership_request(scope(), &nothing, 2, |_| Ok(RequestVerdict::NoOp))
            .await;
    assert!(matches!(write, Ok(RequestWrite::NoOp)), "{write:?}");
    let second = request(9000, &requester);
    let write = f.db.store_membership_request(scope(), &second, 2, ok).await;
    assert!(matches!(write, Ok(RequestWrite::Stored(_))), "{write:?}");
    let capped = request(9001, &requester);
    let write = f.db.store_membership_request(scope(), &capped, 2, ok).await;
    assert!(matches!(write, Ok(RequestWrite::Capped)), "{write:?}");
    for (event, kept) in [
        (&first, true),
        (&second, true),
        (&refused, false),
        (&nothing, false),
        (&capped, false),
    ] {
        assert_eq!(stored(event).await, kept, "kind {}", event.kind.as_u16());
    }
    assert_eq!(f.rows(&sealed).await, 2);

    sqlx::query("UPDATE channels SET archived_at = now() WHERE community_id = $1 AND id = $2")
        .bind(f.community.as_uuid())
        .bind(sealed.channel)
        .execute(&f.pool)
        .await
        .expect("archive");
    let late = request(9021, &Keys::generate());
    let write = f.db.store_membership_request(scope(), &late, 2, ok).await;
    assert!(matches!(write, Ok(RequestWrite::Archived)), "{write:?}");
    assert!(!stored(&late).await);

    let elsewhere = Uuid::new_v4();
    let event = request(9021, &Keys::generate());
    let write =
        f.db.store_membership_request(Scope::Channel(f.community, elsewhere), &event, 2, ok)
            .await;
    assert!(
        matches!(write, Ok(RequestWrite::NotAuthorityChannel)),
        "{write:?}"
    );
    assert!(!stored(&event).await);
}
