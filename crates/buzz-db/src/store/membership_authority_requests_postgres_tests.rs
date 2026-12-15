//! Postgres-backed tests for taking a pending membership request back
//! (NIP-MA): the request's row goes with its event, in one transaction, under
//! the channel's membership lock, and a decided request is never deleted.

use std::time::Duration;

use super::membership_authority_lists_postgres_tests::{key, now, Fixture, Sealed};
use crate::event::DeletionTarget;
use crate::membership_authority_requests::{DecisionWrite, RequestVerdict, RequestWrite};
use crate::Scope;
use buzz_core::membership_authority::decision::parse_decision;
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

/// A kind:9023 by `authority` for `request`, citing `list` when it is given,
/// with one verdict per (hex key, verdict).
fn decision_event(
    authority: &Keys,
    channel: Uuid,
    request: &Event,
    list: Option<&[u8]>,
    verdicts: &[(&str, &str)],
) -> Event {
    let mut tags = vec![
        vec!["h".to_owned(), channel.to_string()],
        vec![
            "e".into(),
            request.id.to_hex(),
            String::new(),
            "request".into(),
        ],
    ];
    if let Some(list) = list {
        tags.push(vec![
            "e".into(),
            hex::encode(list),
            String::new(),
            "list".into(),
        ]);
    }
    for (key, verdict) in verdicts {
        tags.push(vec![
            "p".into(),
            (*key).into(),
            String::new(),
            (*verdict).into(),
        ]);
    }
    EventBuilder::new(Kind::Custom(9023), Uuid::new_v4().to_string())
        .tags(tags.into_iter().map(|tag| Tag::parse(tag).expect("tag")))
        .sign_with_keys(authority)
        .expect("sign decision")
}

impl Fixture {
    async fn decide(&self, sealed: &Sealed, event: &Event) -> crate::Result<DecisionWrite> {
        let decision = parse_decision(event).expect("a well-formed decision");
        self.db
            .decide_membership_request(
                Scope::Channel(self.community, sealed.channel),
                event,
                &decision,
            )
            .await
    }

    async fn decision_of(&self, request: &Event) -> Option<Vec<u8>> {
        sqlx::query_scalar(
            "SELECT decision_id FROM membership_authority_requests \
             WHERE community_id = $1 AND request_id = $2",
        )
        .bind(self.community.as_uuid())
        .bind(request.id.as_bytes().as_slice())
        .fetch_one(&self.pool)
        .await
        .expect("row")
    }

    async fn stored(&self, event: &Event) -> bool {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM events WHERE community_id = $1 AND id = $2",
        )
        .bind(self.community.as_uuid())
        .bind(event.id.as_bytes().as_slice())
        .fetch_one(&self.pool)
        .await
        .expect("count")
            == 1
    }
}

/// A decision is stored and settles its request in one transaction; a
/// decision the rules refuse, for an unknown or decided request or the wrong
/// signer, leaves no event and the request pending. An archived channel
/// still takes the authority's decisions. A resend is a duplicate. Settling a request prunes the lists nothing can
/// cite any more.
/// Mutation: commit on the refused arms, drop the `decision_id` update, or
/// drop the prune → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_decision_settles_its_request_or_leaves_nothing() {
    let f = Fixture::new().await;
    let sealed = f.sealed().await;
    let (a, t) = (key(), now() - 100);
    f.accept(&sealed, t, &[(&a, "owner")]).await;
    let (joiner, decliner) = (Keys::generate(), Keys::generate());
    let (joiner_hex, decliner_hex) = (joiner.public_key().to_hex(), decliner.public_key().to_hex());
    let approved = f.store_request(&sealed, &joiner, 9021).await;
    let declined = f.store_request(&sealed, &decliner, 9021).await;
    let list = f
        .accept(&sealed, t + 1, &[(&a, "owner"), (&joiner_hex, "member")])
        .await;
    // A renewal replaces it as the current list; the one the decision will
    // cite is kept for the pending requests.
    f.accept(&sealed, t + 2, &[(&a, "owner"), (&joiner_hex, "member")])
        .await;
    assert_eq!(f.kept(sealed.channel).await.len(), 2);

    // Not the authority, then not a pending request.
    let stranger = Keys::generate();
    let by_stranger = decision_event(
        &stranger,
        sealed.channel,
        &approved,
        Some(&list),
        &[(&joiner_hex, "approved")],
    );
    let write = f.decide(&sealed, &by_stranger).await;
    assert!(
        matches!(write, Ok(DecisionWrite::NotAuthorityChannel)),
        "{write:?}"
    );
    let unknown = f.store_request(&sealed, &Keys::generate(), 9021).await;
    sqlx::query("DELETE FROM membership_authority_requests WHERE request_id = $1")
        .bind(unknown.id.as_bytes().as_slice())
        .execute(&f.pool)
        .await
        .expect("withdraw");
    let withdrawn = decision_event(
        &sealed.authority,
        sealed.channel,
        &unknown,
        None,
        &[(&unknown.pubkey.to_hex(), "declined")],
    );
    let write = f.decide(&sealed, &withdrawn).await;
    assert!(matches!(&write, Ok(DecisionWrite::Refused(_))), "{write:?}");
    assert!(!f.stored(&by_stranger).await && !f.stored(&withdrawn).await);

    // The approval lands, with its list, and the lists the request held go.
    let approval = decision_event(
        &sealed.authority,
        sealed.channel,
        &approved,
        Some(&list),
        &[(&joiner_hex, "approved")],
    );
    let write = f.decide(&sealed, &approval).await;
    assert!(matches!(write, Ok(DecisionWrite::Decided(_))), "{write:?}");
    assert_eq!(
        f.decision_of(&approved).await,
        Some(approval.id.as_bytes().to_vec())
    );
    assert!(f.stored(&approval).await);
    // The other request is still pending and still holds the first list.
    assert_eq!(f.decision_of(&declined).await, None);
    assert_eq!(f.kept(sealed.channel).await.len(), 2);

    let again = f.decide(&sealed, &approval).await;
    assert!(
        matches!(again, Ok(DecisionWrite::Duplicate(_))),
        "{again:?}"
    );
    let second = decision_event(
        &sealed.authority,
        sealed.channel,
        &approved,
        Some(&list),
        &[(&joiner_hex, "approved")],
    );
    let write = f.decide(&sealed, &second).await;
    assert!(
        matches!(&write, Ok(DecisionWrite::Refused(_))),
        "a decided request: {write:?}"
    );
    assert!(!f.stored(&second).await);

    // An archived channel still takes the authority's decision: declining
    // settles it, and with nothing pending only the current list is kept.
    sqlx::query("UPDATE channels SET archived_at = now() WHERE community_id = $1 AND id = $2")
        .bind(f.community.as_uuid())
        .bind(sealed.channel)
        .execute(&f.pool)
        .await
        .expect("archive");
    let refusal = decision_event(
        &sealed.authority,
        sealed.channel,
        &declined,
        None,
        &[(&decliner_hex, "declined")],
    );
    let write = f.decide(&sealed, &refusal).await;
    assert!(matches!(write, Ok(DecisionWrite::Decided(_))), "{write:?}");
    assert!(f.stored(&refusal).await);
    assert!(f.decision_of(&declined).await.is_some());
    let write = f.decide(&sealed, &refusal).await;
    assert!(
        matches!(write, Ok(DecisionWrite::Duplicate(_))),
        "{write:?}"
    );
    assert_eq!(f.kept(sealed.channel).await.len(), 1);
}

/// A decision waits for a list the authority is publishing and judges the
/// request against the list that results: a list accepted in between can't
/// slip past the check. The decision takes the locks a list takes, in the
/// same order, so the two never deadlock either.
/// Mutation: drop the membership lock from `decide_request` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_decision_waits_for_a_list_in_flight_and_sees_it() {
    let f = Fixture::new().await;
    let sealed = f.sealed().await;
    let (a, t) = (key(), now() - 100);
    f.accept(&sealed, t, &[(&a, "owner")]).await;
    let joiner = Keys::generate();
    let joiner_hex = joiner.public_key().to_hex();
    let request = f.store_request(&sealed, &joiner, 9021).await;
    let list = f
        .accept(&sealed, t + 1, &[(&a, "owner"), (&joiner_hex, "member")])
        .await;

    // A list that drops the joiner is being applied: its transaction holds
    // the locks and has recorded the list, and has not committed.
    let mut holder = crate::begin_community_event_write_transaction(
        &f.pool,
        crate::WriteScope::Channel(f.community, sealed.channel),
        crate::observability::WriterOperation::EventWrite,
    )
    .await
    .expect("begin");
    crate::replaceable::take_replacement_lock(
        &mut holder,
        buzz_core::kind::KIND_NIP29_GROUP_MEMBERS as i32,
        &sealed.authority.public_key().to_bytes(),
        Some(sealed.channel),
    )
    .await
    .expect("replacement lock");
    crate::channel_members::acquire_channel_membership_lock(
        holder.conn(),
        f.community,
        sealed.channel,
    )
    .await
    .expect("membership lock");
    let dropping =
        std::collections::BTreeMap::from([(a.clone(), buzz_core::channel::MemberRole::Owner)]);
    crate::store::membership_authority_lists::record_list(
        &mut holder,
        sealed.channel,
        Keys::generate().public_key().to_bytes().as_slice(),
        chrono::Utc::now(),
        &dropping,
        &crate::store::membership_authority_lists::ListRecord {
            removed: &[],
            blocked: &[],
            handoff: false,
        },
    )
    .await
    .expect("record the list");

    let approval = decision_event(
        &sealed.authority,
        sealed.channel,
        &request,
        Some(&list),
        &[(&joiner_hex, "approved")],
    );
    let decision = {
        let (f, sealed, approval) = (f.clone(), sealed.clone(), approval.clone());
        tokio::spawn(async move { f.decide(&sealed, &approval).await })
    };
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!decision.is_finished(), "the decision waits for the list");
    holder.commit().await.expect("the list lands");
    let write = decision.await.expect("join").expect("decided or refused");
    assert!(
        matches!(&write, DecisionWrite::Refused(reason) if reason.contains("current list")),
        "{write:?}"
    );
    assert_eq!(f.decision_of(&request).await, None);
    assert!(!f.stored(&approval).await);
}

/// A pending join and the lists around it, and the decision that approves it.
async fn approvable(f: &Fixture, sealed: &Sealed) -> (Event, Event) {
    let (a, t) = (key(), now() - 100);
    f.accept(sealed, t, &[(&a, "owner")]).await;
    let joiner = Keys::generate();
    let joiner_hex = joiner.public_key().to_hex();
    let request = f.store_request(sealed, &joiner, 9021).await;
    let list = f
        .accept(sealed, t + 1, &[(&a, "owner"), (&joiner_hex, "member")])
        .await;
    let approval = decision_event(
        &sealed.authority,
        sealed.channel,
        &request,
        Some(&list),
        &[(&joiner_hex, "approved")],
    );
    (request, approval)
}

/// Start `approval`'s decision on its own task, so the caller can hold a lock
/// and see whether the decision waits for it.
async fn started(
    f: &Fixture,
    sealed: &Sealed,
    approval: &Event,
) -> tokio::task::JoinHandle<crate::Result<DecisionWrite>> {
    let (f, sealed, approval) = (f.clone(), sealed.clone(), approval.clone());
    tokio::spawn(async move { f.decide(&sealed, &approval).await })
}

/// A decision takes the channel's membership lock, so it is ordered against
/// a request being stored and a request being withdrawn (both take it): held
/// by another transaction, it stops the decision until it is released.
/// Mutation: drop `acquire_channel_membership_lock` from `decide_request`
/// → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_decision_waits_for_the_membership_lock() {
    let f = Fixture::new().await;
    let sealed = f.sealed().await;
    let (request, approval) = approvable(&f, &sealed).await;
    let mut holder = f.pool.begin().await.expect("begin");
    crate::channel_members::acquire_channel_membership_lock(
        &mut holder,
        f.community,
        sealed.channel,
    )
    .await
    .expect("hold the lock");
    let decision = started(&f, &sealed, &approval).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!decision.is_finished(), "the decision waits for the lock");
    holder.commit().await.expect("release the lock");
    let write = decision.await.expect("join").expect("decided");
    assert!(matches!(write, DecisionWrite::Decided(_)), "{write:?}");
    assert!(f.decision_of(&request).await.is_some());
}

/// A decision takes the replacement lock of the authority's list before the
/// membership lock, the order a list takes them in, so the two can't
/// deadlock. With the replacement lock held elsewhere the decision waits on
/// it without holding the membership lock, which another transaction can
/// still take.
/// Mutation: take the membership lock before the replacement lock in
/// `decide_request` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_decision_takes_the_replacement_lock_before_the_membership_lock() {
    let f = Fixture::new().await;
    let sealed = f.sealed().await;
    let (request, approval) = approvable(&f, &sealed).await;
    let mut holder = crate::begin_community_event_write_transaction(
        &f.pool,
        crate::WriteScope::Channel(f.community, sealed.channel),
        crate::observability::WriterOperation::EventWrite,
    )
    .await
    .expect("begin");
    crate::replaceable::take_replacement_lock(
        &mut holder,
        buzz_core::kind::KIND_NIP29_GROUP_MEMBERS as i32,
        &sealed.authority.public_key().to_bytes(),
        Some(sealed.channel),
    )
    .await
    .expect("replacement lock");
    let decision = started(&f, &sealed, &approval).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!decision.is_finished(), "the decision waits for the list");

    let mut probe = f.pool.begin().await.expect("begin");
    sqlx::query("SET LOCAL lock_timeout = '200ms'")
        .execute(&mut *probe)
        .await
        .expect("timeout");
    crate::channel_members::acquire_channel_membership_lock(
        &mut probe,
        f.community,
        sealed.channel,
    )
    .await
    .expect("the waiting decision does not hold the membership lock");
    probe.rollback().await.expect("probe");

    holder.commit().await.expect("release the lock");
    let write = decision.await.expect("join").expect("decided");
    assert!(matches!(write, DecisionWrite::Decided(_)), "{write:?}");
    assert!(f.decision_of(&request).await.is_some());
}

/// A decision checks the lists the relay kept, not the kind:39002 events, so
/// an operator taking the cited (and current) list down changes nothing: the
/// decision still settles its request, the kept lists are pruned as usual, and
/// the list after it still has to be newer.
/// Mutation: read the current or cited list from the events table in
/// `kept_list` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_decision_still_settles_after_its_list_is_taken_down() {
    let f = Fixture::new().await;
    let sealed = f.sealed().await;
    let (request, approval) = approvable(&f, &sealed).await;
    let cited = approval
        .tags
        .iter()
        .find(|tag| tag.as_slice().get(3).map(String::as_str) == Some("list"))
        .and_then(|tag| tag.content().map(str::to_owned))
        .expect("the cited list");
    assert!(f
        .db
        .soft_delete_event_and_update_thread(
            Scope::Channel(f.community, sealed.channel),
            &hex::decode(&cited).expect("hex"),
            None,
            None,
        )
        .await
        .expect("take the cited list down"));

    let write = f.decide(&sealed, &approval).await.expect("decide");
    assert!(matches!(write, DecisionWrite::Decided(_)), "{write:?}");
    assert_eq!(
        f.decision_of(&request).await,
        Some(approval.id.as_bytes().to_vec())
    );
    // Only the current list is kept, as for any decision.
    assert_eq!(f.kept(sealed.channel).await.len(), 1);
    // An older list is still refused as not newer.
    let older = f.list(&sealed, now() - 200, &[(&key(), "owner")]);
    assert!(matches!(
        f.apply(&sealed, &older).await.expect("apply"),
        crate::membership_authority::AuthorityListWrite::Refused(
            buzz_core::membership_authority::ListRejection::NotNewer
        )
    ));
}

/// The request-read grant asks whether a request is still pending of the
/// request table; the subquery's own `community_id` and `channel_id` must not
/// stand for the outer event's. The same signed request in the same channel id
/// of two communities, pending in one and decided in the other, is pending
/// only where it is: the authority reading the decided one sees no request.
/// Mutation: write the bare column for the outer event again (no `outer`
/// qualifier) in the pending arm → the decided community's request appears
/// (RED).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_request_pending_in_another_community_is_not_pending_here() {
    use crate::event::EventQuery;
    use crate::membership_authority_requests::RequestReads;
    let pending = Fixture::new().await;
    let decided = pending.another_community().await;
    let authority = Keys::generate();
    let channel = Uuid::new_v4();
    let in_pending = pending.sealed_as(channel, authority.clone()).await;
    let in_decided = decided.sealed_as(channel, authority.clone()).await;
    let requester = Keys::generate();
    // One signed request, stored in both communities.
    let request = EventBuilder::new(Kind::Custom(9021), "")
        .tags([Tag::parse(["h", &channel.to_string()]).expect("h tag")])
        .sign_with_keys(&requester)
        .expect("sign request");
    for (f, decision) in [(&pending, None), (&decided, Some(()))] {
        f.db.insert_event(Scope::Channel(f.community, channel), &request)
            .await
            .expect("store the request");
        sqlx::query(
            "INSERT INTO membership_authority_requests \
             (community_id, channel_id, request_id, pubkey, after_seq, decision_id) \
             VALUES ($1, $2, $3, $4, 1, $5)",
        )
        .bind(f.community.as_uuid())
        .bind(channel)
        .bind(request.id.as_bytes().as_slice())
        .bind(requester.public_key().to_bytes().as_slice())
        .bind(decision.map(|_| vec![7u8; 32]))
        .execute(&f.pool)
        .await
        .expect("store the request row");
    }
    let _ = (&in_pending, &in_decided);
    let read = |f: &Fixture| {
        let mut query = EventQuery::for_community(f.community);
        query.kinds = Some(vec![9021]);
        query.reader = Some(authority.public_key().to_bytes().to_vec());
        query.channel_ids = Some(Vec::new());
        query.request_reads = RequestReads {
            authority_of: vec![channel],
            involved_in: Vec::new(),
        };
        let db = f.db.clone();
        async move {
            db.query_events(query.scope(), &query)
                .await
                .expect("read")
                .len()
        }
    };
    assert_eq!(read(&pending).await, 1, "pending where it is pending");
    assert_eq!(read(&decided).await, 0, "decided where it is decided");
}
