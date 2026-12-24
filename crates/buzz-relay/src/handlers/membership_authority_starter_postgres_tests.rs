//! Postgres-backed tests for the starter channel and a channel with a
//! membership authority (NIP-MA).

use nostr::Keys;
use uuid::Uuid;

use super::group_state_postgres_tests::{community, state};
use super::membership_authority_postgres_tests::{refused_with, try_edit, try_publish, with_flag};

/// Released apps join every invitee into the stream named `general` or
/// `welcome-everyone` by kind:9021 and retry a refusal for ever. A kind:9021 in
/// a channel with an authority is only ever a request, so such a stream, open
/// and unarchived, is refused on create and on any edit that would leave it so:
/// an operator's rename (the only edit a channel with no owner takes, trimmed,
/// any case). A private one, a forum
/// or a group of that name, and any other name, are fine.
/// Mutation: drop the create check, or the edit check (which an operator's
/// rename goes through too), from `channel.rs` → the matching rows go RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_channel_with_an_authority_cannot_be_a_starter_channel() {
    let on = with_flag(&state().await, true);
    let tenant = community(&on, "authority-starter").await;
    let creator = Keys::generate();
    let authority = Keys::generate().public_key().to_hex();
    let make = |name: &'static str, extra: Vec<(&'static str, &'static str)>| {
        let (on, tenant, creator, authority) = (
            on.clone(),
            tenant.clone(),
            creator.clone(),
            authority.clone(),
        );
        async move {
            let id = Uuid::new_v4();
            let h = id.to_string();
            let mut tags: Vec<Vec<String>> = vec![
                vec!["h".into(), h],
                vec!["name".into(), name.into()],
                vec!["membership_authority".into(), authority],
            ];
            for (key, value) in extra {
                tags.push(vec![key.into(), value.into()]);
            }
            let refs: Vec<Vec<&str>> = tags
                .iter()
                .map(|tag| tag.iter().map(String::as_str).collect())
                .collect();
            let slices: Vec<&[&str]> = refs.iter().map(Vec::as_slice).collect();
            let result = try_publish(&on, &tenant, &creator, 9007, &slices).await;
            (id, result)
        }
    };

    for name in [
        "general",
        "welcome-everyone",
        "  General ",
        "WELCOME-EVERYONE",
    ] {
        let (_, result) = make(name, vec![("visibility", "open")]).await;
        refused_with(result, "general or welcome-everyone");
    }
    // Private, other types and other names are fine.
    let (_, ok) = make("general", vec![("visibility", "private")]).await;
    ok.expect("a private stream may be named general");
    let (_, ok) = make("welcome-everyone", vec![("channel_type", "forum")]).await;
    ok.expect("a forum may");
    let (_, ok) = make("general", vec![("channel_type", "group")]).await;
    ok.expect("a group may");
    let (open, ok) = make("random-open", vec![("visibility", "open")]).await;
    ok.expect("an open stream with another name");

    // Edits that would leave it a starter.
    let edit = |channel: Uuid, tags: Vec<(&'static str, &'static str)>| {
        let (on, tenant, creator) = (on.clone(), tenant.clone(), creator.clone());
        async move {
            // A channel with no owner takes only a relay operator's rename.
            let admin = Keys::generate();
            on.db
                .control_plane()
                .upsert_relay_operator(
                    &admin.public_key().to_bytes(),
                    "operator",
                    &creator.public_key().to_bytes(),
                    true,
                )
                .await
                .expect("grant the operator role");
            let refs: Vec<Vec<&str>> = tags.iter().map(|(k, v)| vec![*k, *v]).collect();
            let slices: Vec<&[&str]> = refs.iter().map(Vec::as_slice).collect();
            try_edit(&on, &tenant, &admin, channel, &slices).await
        }
    };
    refused_with(
        edit(open, vec![("name", "general")]).await,
        "general or welcome-everyone",
    );
    edit(open, vec![("name", "another-name")])
        .await
        .expect("a rename to an ordinary name");
}
