//! Postgres-backed tests for the authority's decisions (NIP-MA, kind:9023)
//! through the real ingest path: a decision settles its request and changes
//! no membership (the list it cites did), the rules refuse what they must and
//! leave the request pending, and a decision racing a new list is judged
//! against whichever list is current when it lands.

use std::sync::Arc;

use buzz_core::TenantContext;
use nostr::{Event, Keys};
use uuid::Uuid;

use super::group_state_postgres_tests::{community, state};
use super::membership_authority_list_postgres_tests::{
    list_signed, now, publish, publish_message, roster, Sealed,
};
use super::membership_authority_postgres_tests::{
    added_notices, count_events, refused_with, with_flag,
};
use super::membership_request_postgres_tests::signed;
use super::membership_request_store_postgres_tests::{authority_channel, hex, pending};
use crate::state::AppState;

/// A pending request: the event as the requester signed it.
async fn request(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    channel: Uuid,
    by: &Keys,
    kind: u16,
    extra: &[&[&str]],
) -> Event {
    let event = signed(by, kind, channel, extra);
    pending(publish_message(state, tenant, by, event.clone()).await);
    event
}

/// The authority's decision on `request`, citing `list`, with a verdict per
/// (key, verdict). Returns the relay's answer.
async fn decide(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    sealed: &Sealed,
    signer: &Keys,
    request: &Event,
    list: Option<&Event>,
    verdicts: &[(&Keys, &str)],
) -> Result<String, String> {
    let request_id = request.id.to_hex();
    let list_id = list.map(|list| list.id.to_hex());
    let keys: Vec<String> = verdicts.iter().map(|(keys, _)| hex(keys)).collect();
    let mut tags: Vec<Vec<&str>> = vec![vec!["e", &request_id, "", "request"]];
    if let Some(list_id) = &list_id {
        tags.push(vec!["e", list_id, "", "list"]);
    }
    for (key, (_, verdict)) in keys.iter().zip(verdicts) {
        tags.push(vec!["p", key, "", verdict]);
    }
    let tags: Vec<&[&str]> = tags.iter().map(Vec::as_slice).collect();
    // A reason makes each decision its own event.
    let event = nostr::EventBuilder::new(nostr::Kind::Custom(9023), Uuid::new_v4().to_string())
        .tags(
            std::iter::once(nostr::Tag::parse(["h", &sealed.channel.to_string()]).expect("h"))
                .chain(
                    tags.iter()
                        .map(|tag| nostr::Tag::parse(tag.iter().copied()).expect("tag")),
                ),
        )
        .sign_with_keys(signer)
        .expect("sign decision");
    publish_message(state, tenant, signer, event).await
}

/// The list the authority publishes at `at`, naming `members`.
async fn list_at(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    sealed: &Sealed,
    at: u64,
    members: &[(&Keys, &str)],
) -> Event {
    let hexes: Vec<(String, &str)> = members
        .iter()
        .map(|(keys, role)| (hex(keys), *role))
        .collect();
    let pairs: Vec<(&str, &str)> = hexes.iter().map(|(k, r)| (k.as_str(), *r)).collect();
    let channel_type = "stream";
    let event = list_signed(tenant, sealed, &sealed.authority, at, &pairs, |tags| {
        tags.retain(|tag| tag[0] != "t");
        tags.push(vec!["t".into(), channel_type.into()]);
    });
    publish(state, tenant, &sealed.authority, event.clone())
        .await
        .expect("publish the list");
    event
}

async fn decided(state: &AppState, tenant: &TenantContext, request: &Event) -> bool {
    sqlx::query_scalar(
        "SELECT decision_id IS NOT NULL FROM membership_authority_requests \
         WHERE community_id = $1 AND request_id = $2",
    )
    .bind(tenant.community().as_uuid())
    .bind(request.id.as_bytes().as_slice())
    .fetch_one(state.db.pool())
    .await
    .expect("row")
}

/// A decision settles its request and changes nothing about membership:
/// the list it cites already did. It works for each request kind, a decline
/// needs no list, and a resend is a duplicate. The authority is no member.
/// Mutation: make `accept_decision` apply nothing → no row is settled (RED);
/// or have it write membership (a roster that moves on a decision) → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_decision_settles_its_request_and_changes_no_membership() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "decision-settles").await;
    let sealed = authority_channel(&state, &tenant, &[&["visibility", "open"]]).await;
    let channel = sealed.channel;
    let (owner, joiner, leaver, added, removed, decliner) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    let t = now();
    list_at(
        &state,
        &tenant,
        &sealed,
        t,
        &[(&owner, "owner"), (&leaver, "member"), (&removed, "member")],
    )
    .await;
    let join = request(&state, &tenant, channel, &joiner, 9021, &[]).await;
    let leave = request(&state, &tenant, channel, &leaver, 9022, &[]).await;
    let put = request(
        &state,
        &tenant,
        channel,
        &owner,
        9000,
        &[&["p", &hex(&added)]],
    )
    .await;
    let remove = request(
        &state,
        &tenant,
        channel,
        &owner,
        9001,
        &[&["p", &hex(&removed)]],
    )
    .await;
    let declined = request(&state, &tenant, channel, &decliner, 9021, &[]).await;

    // The authority answers by publishing the list it wants, then deciding.
    let list = list_at(
        &state,
        &tenant,
        &sealed,
        t + 1,
        &[(&owner, "owner"), (&joiner, "member"), (&added, "member")],
    )
    .await;
    let roster_after_list = roster(&state, &tenant, channel).await;
    let notices = added_notices(&state, &tenant, channel).await;

    for (request, who) in [
        (&join, vec![(&joiner, "approved")]),
        (&leave, vec![(&leaver, "approved")]),
        (&put, vec![(&added, "approved")]),
        (&remove, vec![(&removed, "approved")]),
    ] {
        let answer = decide(
            &state,
            &tenant,
            &sealed,
            &sealed.authority,
            request,
            Some(&list),
            &who,
        )
        .await;
        assert_eq!(answer.as_deref(), Ok(""), "kind {}", request.kind.as_u16());
        assert!(decided(&state, &tenant, request).await);
    }
    let answer = decide(
        &state,
        &tenant,
        &sealed,
        &sealed.authority,
        &declined,
        None,
        &[(&decliner, "declined")],
    )
    .await;
    assert_eq!(answer.as_deref(), Ok(""));
    assert!(decided(&state, &tenant, &declined).await);

    assert_eq!(count_events(&state, &tenant, channel, 9023).await, 5);
    assert_eq!(roster(&state, &tenant, channel).await, roster_after_list);
    assert_eq!(added_notices(&state, &tenant, channel).await, notices);

    // A decision that is already stored is a duplicate, and a second one for a
    // decided request is refused.
    let again = decide(
        &state,
        &tenant,
        &sealed,
        &sealed.authority,
        &declined,
        None,
        &[(&decliner, "declined")],
    )
    .await;
    refused_with(again.map(drop), "not a pending request");
    assert_eq!(count_events(&state, &tenant, channel, 9023).await, 5);
}

/// A decision is refused, and its request stays pending with nothing stored,
/// when: its signer is not the authority, the request is unknown, the `p`
/// tags are not the request's targets, a list is missing or cited when it
/// must not be, the cited list was not accepted after the request, lacks an
/// approved change, or the current list does.
/// Mutation: drop the `check_decision` call, or any one of its rules → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_decision_the_rules_refuse_leaves_its_request_pending() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "decision-refused").await;
    let (owner, joiner, other) = (Keys::generate(), Keys::generate(), Keys::generate());
    let t = now();

    // The channel and a pending join of `joiner`, as each case needs it.
    let scene = || {
        let (state, tenant, owner, joiner) =
            (state.clone(), tenant.clone(), owner.clone(), joiner.clone());
        async move {
            let sealed = authority_channel(&state, &tenant, &[&["visibility", "open"]]).await;
            list_at(&state, &tenant, &sealed, t, &[(&owner, "owner")]).await;
            let join = request(&state, &tenant, sealed.channel, &joiner, 9021, &[]).await;
            (sealed, join)
        }
    };
    let approve = [(&joiner, "approved")];

    // Not the authority; an unknown request; targets that do not match.
    let (sealed, join) = scene().await;
    let with_joiner = list_at(
        &state,
        &tenant,
        &sealed,
        t + 1,
        &[(&owner, "owner"), (&joiner, "member")],
    )
    .await;
    refused_with(
        decide(
            &state,
            &tenant,
            &sealed,
            &owner,
            &join,
            Some(&with_joiner),
            &approve,
        )
        .await
        .map(drop),
        "only a channel's membership authority",
    );
    let phantom = signed(&joiner, 9021, sealed.channel, &[&["x", "never stored"]]);
    refused_with(
        decide(
            &state,
            &tenant,
            &sealed,
            &sealed.authority,
            &phantom,
            Some(&with_joiner),
            &approve,
        )
        .await
        .map(drop),
        "not a pending request",
    );
    refused_with(
        decide(
            &state,
            &tenant,
            &sealed,
            &sealed.authority,
            &join,
            Some(&with_joiner),
            &[(&joiner, "approved"), (&other, "approved")],
        )
        .await
        .map(drop),
        "exactly the people",
    );
    // Approved without a list, and a decline that cites one.
    refused_with(
        decide(
            &state,
            &tenant,
            &sealed,
            &sealed.authority,
            &join,
            None,
            &approve,
        )
        .await
        .map(drop),
        "must cite the list",
    );
    refused_with(
        decide(
            &state,
            &tenant,
            &sealed,
            &sealed.authority,
            &join,
            Some(&with_joiner),
            &[(&joiner, "declined")],
        )
        .await
        .map(drop),
        "must not cite a list",
    );
    assert!(!decided(&state, &tenant, &join).await);

    // The cited list was accepted before the request was stored. The scene's
    // older pending request keeps that list; this one comes after the list
    // that named the person and the list that dropped them again.
    let (sealed, _older) = scene().await;
    let late = Keys::generate();
    let had = list_at(
        &state,
        &tenant,
        &sealed,
        t + 1,
        &[(&owner, "owner"), (&late, "member")],
    )
    .await;
    list_at(&state, &tenant, &sealed, t + 2, &[(&owner, "owner")]).await;
    let join = request(&state, &tenant, sealed.channel, &late, 9021, &[]).await;
    refused_with(
        decide(
            &state,
            &tenant,
            &sealed,
            &sealed.authority,
            &join,
            Some(&had),
            &[(&late, "approved")],
        )
        .await
        .map(drop),
        "accepted before the request",
    );
    assert!(!decided(&state, &tenant, &join).await);

    // The cited list lacks the approved change.
    let (sealed, join) = scene().await;
    let without = list_at(&state, &tenant, &sealed, t + 1, &[(&owner, "owner")]).await;
    list_at(
        &state,
        &tenant,
        &sealed,
        t + 2,
        &[(&owner, "owner"), (&joiner, "member")],
    )
    .await;
    refused_with(
        decide(
            &state,
            &tenant,
            &sealed,
            &sealed.authority,
            &join,
            Some(&without),
            &approve,
        )
        .await
        .map(drop),
        "cited list does not carry",
    );

    // The current list lacks it: the joiner was dropped again.
    let (sealed, join) = scene().await;
    let had = list_at(
        &state,
        &tenant,
        &sealed,
        t + 1,
        &[(&owner, "owner"), (&joiner, "member")],
    )
    .await;
    list_at(&state, &tenant, &sealed, t + 2, &[(&owner, "owner")]).await;
    refused_with(
        decide(
            &state,
            &tenant,
            &sealed,
            &sealed.authority,
            &join,
            Some(&had),
            &approve,
        )
        .await
        .map(drop),
        "current list does not carry",
    );
    assert!(!decided(&state, &tenant, &join).await);
    assert_eq!(count_events(&state, &tenant, sealed.channel, 9023).await, 0);
}

/// A decision racing a new list, in either order, ends consistent: the list
/// is accepted, and the decision either lands (and then the request is
/// settled and its event stored) or is refused because the list that dropped
/// the person landed first (and then nothing is stored and the request stays
/// pending). Neither deadlocks, since both take the replacement lock, the
/// membership lock, the TTL lock and the channel row in that order, and no
/// decision lands against a list that is no longer current.
/// Mutation: drop the `check_decision` call in `decide_request` → RED. (The
/// locks and their order are bound alone in `buzz-db`'s lock tests.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Postgres"]
async fn a_decision_racing_a_new_list_ends_consistent() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "decision-race").await;
    let (owner, joiner) = (Keys::generate(), Keys::generate());
    let (mut landed, mut refused) = (0, 0);
    for round in 0..12_u64 {
        let sealed = Arc::new(authority_channel(&state, &tenant, &[&["visibility", "open"]]).await);
        let t = now() + round * 10;
        list_at(&state, &tenant, &sealed, t, &[(&owner, "owner")]).await;
        let join = request(&state, &tenant, sealed.channel, &joiner, 9021, &[]).await;
        let with = list_at(
            &state,
            &tenant,
            &sealed,
            t + 1,
            &[(&owner, "owner"), (&joiner, "member")],
        )
        .await;
        let dropping = {
            let hexes = [hex(&owner)];
            let pairs: Vec<(&str, &str)> = hexes.iter().map(|k| (k.as_str(), "owner")).collect();
            list_signed(&tenant, &sealed, &sealed.authority, t + 2, &pairs, |tags| {
                tags.retain(|tag| tag[0] != "t");
                tags.push(vec!["t".into(), "stream".into()]);
            })
        };

        // Stagger the two so that, over the rounds, each gets there first.
        let (list_delay, decision_delay) = match round % 2 {
            0 => (round * 1500, 0),
            _ => (0, round * 1500),
        };
        let list = {
            let (state, tenant, sealed) = (state.clone(), tenant.clone(), sealed.clone());
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_micros(list_delay)).await;
                publish(&state, &tenant, &sealed.authority, dropping).await
            })
        };
        let decision = {
            let (state, tenant, sealed, join, with, joiner) = (
                state.clone(),
                tenant.clone(),
                sealed.clone(),
                join.clone(),
                with.clone(),
                joiner.clone(),
            );
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_micros(decision_delay)).await;
                decide(
                    &state,
                    &tenant,
                    &sealed,
                    &sealed.authority,
                    &join,
                    Some(&with),
                    &[(&joiner, "approved")],
                )
                .await
            })
        };
        list.await.expect("join").expect("the list is accepted");
        let decision = decision.await.expect("join");

        let settled = decided(&state, &tenant, &join).await;
        match &decision {
            Ok(message) => {
                assert_eq!(message, "");
                landed += 1;
            }
            Err(reason) => {
                assert!(reason.contains("current list does not carry"), "{reason}");
                refused += 1;
            }
        }
        assert_eq!(settled, decision.is_ok(), "round {round}");
        assert_eq!(
            count_events(&state, &tenant, sealed.channel, 9023).await,
            i64::from(decision.is_ok()),
            "round {round}"
        );
        // The list that dropped the joiner is the channel's membership.
        let members: Vec<String> = roster(&state, &tenant, sealed.channel)
            .await
            .into_iter()
            .map(|(key, _)| key)
            .collect();
        assert!(!members.contains(&hex(&joiner)), "round {round}");
    }
    eprintln!("decision landed first {landed} times, list first {refused} times");
}

/// An archived channel takes no new request and no withdrawal, but it still
/// takes the authority's decisions, so the requests it holds don't stay
/// pending for good: the authority approves one (citing a list it published
/// after the channel was archived) and declines another, and each is settled
/// with its kind:9023 stored. Someone else's decision is refused as before.
/// Mutation: refuse a decision in an archived channel in `decide_request`
/// (read `archived_at` and return early) → RED. Drop the archived check of
/// `store_membership_request` or of the withdrawal → the refusal halves RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_archived_channel_takes_the_authoritys_decisions_and_nothing_else() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "decision-archived").await;
    let sealed = authority_channel(&state, &tenant, &[&["visibility", "open"]]).await;
    let channel = sealed.channel;
    let (owner, approved, declined, late, bystander) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    let t = now();
    list_at(&state, &tenant, &sealed, t, &[(&owner, "owner")]).await;
    let to_approve = request(&state, &tenant, channel, &approved, 9021, &[]).await;
    let to_decline = request(&state, &tenant, channel, &declined, 9021, &[]).await;
    let to_withdraw = request(&state, &tenant, channel, &late, 9021, &[]).await;

    sqlx::query("UPDATE channels SET archived_at = now() WHERE community_id = $1 AND id = $2")
        .bind(tenant.community().as_uuid())
        .bind(channel)
        .execute(state.db.pool())
        .await
        .expect("archive");

    // No new request, and no withdrawal.
    let fresh = signed(&bystander, 9021, channel, &[]);
    refused_with(
        publish_message(&state, &tenant, &bystander, fresh)
            .await
            .map(drop),
        "archived",
    );
    let withdrawal = nostr::EventBuilder::new(nostr::Kind::Custom(5), "")
        .tags([nostr::Tag::event(to_withdraw.id)])
        .sign_with_keys(&late)
        .expect("sign deletion");
    assert!(
        publish(&state, &tenant, &late, withdrawal).await.is_err(),
        "a withdrawal in an archived channel"
    );
    assert!(!decided(&state, &tenant, &to_withdraw).await);

    // Someone who is not the authority is refused.
    refused_with(
        decide(
            &state,
            &tenant,
            &sealed,
            &bystander,
            &to_decline,
            None,
            &[(&declined, "declined")],
        )
        .await
        .map(drop),
        "authority",
    );
    assert!(!decided(&state, &tenant, &to_decline).await);

    // The authority's decisions are taken: a decline, and an approval that
    // cites a list it published after the archive (lists are taken too).
    decide(
        &state,
        &tenant,
        &sealed,
        &sealed.authority,
        &to_decline,
        None,
        &[(&declined, "declined")],
    )
    .await
    .expect("a decline in an archived channel");
    let list = list_at(
        &state,
        &tenant,
        &sealed,
        t + 1,
        &[(&owner, "owner"), (&approved, "member")],
    )
    .await;
    decide(
        &state,
        &tenant,
        &sealed,
        &sealed.authority,
        &to_approve,
        Some(&list),
        &[(&approved, "approved")],
    )
    .await
    .expect("an approval in an archived channel");
    assert!(decided(&state, &tenant, &to_decline).await);
    assert!(decided(&state, &tenant, &to_approve).await);
    assert!(!decided(&state, &tenant, &to_withdraw).await);
    assert_eq!(count_events(&state, &tenant, channel, 9023).await, 2);
}
