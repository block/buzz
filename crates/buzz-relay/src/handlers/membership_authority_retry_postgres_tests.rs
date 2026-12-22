//! Postgres-backed tests for a retry of an accepted authority change whose
//! `OK` was lost (NIP-MA): the list is already accepted, so its resend is the
//! duplicate it is, though its signer is no longer the channel's authority.

use nostr::Keys;

use super::group_state_postgres_tests::{community, state};
use super::membership_authority_list_postgres_tests::{
    list, list_signed, naming, now, ordinary_of, publish_message, sealed,
};
use super::membership_authority_postgres_tests::{refused_with, with_flag};

/// A handoff whose `OK` was lost, and an upgrade naming another key whose `OK`
/// was lost, are answered `duplicate:` when their signer sends them again, and
/// change nothing, though the signer is no longer the channel's authority (and
/// the owner who upgraded never was). A different list by the outgoing
/// authority, or by the upgrading owner, is still refused as a stranger's.
/// Mutation: drop the kept-list arm of `list_channel` → the resend is refused
/// `restricted: relay-only kind` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_resent_handoff_or_upgrade_gets_the_duplicate_answer() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-retry-after-change").await;
    let t = now();

    // A handoff from the channel's authority to another key.
    let handed = sealed(&state, &tenant).await;
    let (owner, next) = (Keys::generate(), Keys::generate());
    let hex = |k: &Keys| k.public_key().to_hex();
    let first = list(&tenant, &handed, t - 100, &[(&hex(&owner), "owner")]);
    publish_message(&state, &tenant, &handed.authority, first)
        .await
        .expect("first list");
    let handoff = list_signed(
        &tenant,
        &handed,
        &handed.authority,
        t - 90,
        &[(&hex(&owner), "owner")],
        naming(&hex(&next)),
    );
    let answer = publish_message(&state, &tenant, &handed.authority, handoff.clone()).await;
    assert!(
        answer
            .as_deref()
            .is_ok_and(|message| message != "duplicate:"),
        "{answer:?}"
    );
    let again = publish_message(&state, &tenant, &handed.authority, handoff).await;
    assert_eq!(again.as_deref(), Ok("duplicate:"), "the resent handoff");
    // Another list from the key that handed off is a stranger's now.
    let later = list(&tenant, &handed, t - 80, &[(&hex(&owner), "owner")]);
    refused_with(
        publish_message(&state, &tenant, &handed.authority, later)
            .await
            .map(drop),
        "relay-only kind",
    );

    // An owner's upgrade of an ordinary channel naming a service key.
    let upgraded = ordinary_of(&state, &tenant).await;
    let service = Keys::generate();
    let upgrade = list_signed(
        &tenant,
        &upgraded,
        &upgraded.creator,
        now() + 100,
        &[(&hex(&upgraded.creator), "owner")],
        naming(&hex(&service)),
    );
    let answer = publish_message(&state, &tenant, &upgraded.creator, upgrade.clone()).await;
    assert!(
        answer
            .as_deref()
            .is_ok_and(|message| message != "duplicate:"),
        "{answer:?}"
    );
    let again = publish_message(&state, &tenant, &upgraded.creator, upgrade).await;
    assert_eq!(again.as_deref(), Ok("duplicate:"), "the resent upgrade");
    let other = list(
        &tenant,
        &upgraded,
        now() + 200,
        &[(&hex(&upgraded.creator), "owner")],
    );
    refused_with(
        publish_message(&state, &tenant, &upgraded.creator, other)
            .await
            .map(drop),
        "relay-only kind",
    );
}
