//! `buzz-admin reconcile-mentionable-groups`: bring each group's kind:39000 in
//! line with the relay's `BUZZ_MENTIONABLE_GROUPS` switch.
//!
//! The relay writes the `mentionable` flag into kind:39000 when it writes the
//! event, so turning the switch on or off leaves the flag in earlier snapshots
//! stale until the group's next edit. An operator runs this once, after the
//! old pods of a rollout have drained, when the switch is turned on or back
//! off. It is not part of relay startup: it would run on every pod at every
//! deploy, and a pod still running the previous setting would publish the old
//! flag again after a sweep.
//!
//! It reads only groups that are stored as mentionable or whose live kind:39000
//! publishes the flag, rewrites kind:39000 and nothing else (the roster events
//! carry no flag), and writes only the groups whose snapshot disagrees. Each
//! write takes the group's replacement lock, so it is safe beside a relay that
//! is editing the group, and re-running it repairs only what a failed or
//! interrupted run left. Connected clients see the new snapshot on their next
//! read; the command does not push it.

use anyhow::Result;
use buzz_core::CommunityId;
use buzz_db::{Db, Scope};
use nostr::{EventBuilder, Keys, Kind, Tag};
use tracing::warn;
use uuid::Uuid;

/// Groups read per page of the sweep.
const PAGE: i64 = 200;

/// What a run did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Summary {
    /// Groups whose kind:39000 was rewritten.
    pub repaired: usize,
    /// Groups whose rewrite failed; run the command again to retry them.
    pub failed: usize,
}

/// Rewrite the kind:39000 of every group that disagrees with
/// `mentionable_groups`, the value the relay runs with now: a group is
/// published as mentionable only while it is stored as mentionable, is not
/// archived and the switch is on.
pub async fn run(db: &Db, relay_keys: &Keys, mentionable_groups: bool) -> Result<Summary> {
    let relay_pubkey = relay_keys.public_key().to_bytes();
    let mut after = None;
    let mut summary = Summary::default();
    loop {
        let page = db
            .list_mentionable_group_publication(Scope::Fleet, &relay_pubkey, after, PAGE)
            .await?;
        for group in &page {
            let expected = group.mentionable && mentionable_groups && !group.archived;
            if group.published == expected {
                continue;
            }
            match republish(
                db,
                group.community_id,
                group.channel_id,
                relay_keys,
                mentionable_groups,
            )
            .await
            {
                Ok(()) => summary.repaired += 1,
                Err(error) => {
                    summary.failed += 1;
                    warn!(
                        community_id = %group.community_id,
                        channel_id = %group.channel_id,
                        %error,
                        "mentionable group kind:39000 rewrite failed"
                    );
                }
            }
        }
        match page.last() {
            Some(last) if page.len() as i64 == PAGE => {
                after = Some((last.community_id, last.channel_id));
            }
            _ => break,
        }
    }
    Ok(summary)
}

/// Publish only the group's kind:39000 again, from its current state and the
/// relay's switch, past the live event so the replacement wins.
async fn republish(
    db: &Db,
    community: CommunityId,
    channel_id: Uuid,
    relay_keys: &Keys,
    mentionable_groups: bool,
) -> Result<()> {
    let snapshot = db
        .lock_group_state_snapshot(
            Scope::Channel(community, channel_id),
            39000,
            &relay_keys.public_key().to_bytes(),
        )
        .await?;
    let channel = snapshot
        .channel
        .clone()
        .publishing_mentionable(mentionable_groups);
    let tags = buzz_db::channel::group_metadata_tags(&channel, &snapshot.members)
        .into_iter()
        .map(Tag::parse)
        .collect::<Result<Vec<_>, _>>()?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    // One second past the live event, so the replacement never loses a
    // same-second tiebreak (NIP-16: lower event ID wins, which is random).
    let created_at = snapshot
        .latest_created_at
        .map_or(now, |latest| latest + 1)
        .max(now);
    let event = EventBuilder::new(Kind::Custom(39000), "")
        .tags(tags)
        .custom_created_at(nostr::Timestamp::from(created_at))
        .sign_with_keys(relay_keys)
        .map_err(|e| anyhow::anyhow!("sign kind:39000: {e}"))?;
    snapshot.replace(&event).await?;
    Ok(())
}

#[cfg(test)]
mod postgres_tests {
    use super::*;
    use buzz_db::event::EventQuery;
    use buzz_db::DbConfig;

    async fn pool() -> sqlx::PgPool {
        let url = std::env::var("BUZZ_TEST_DATABASE_URL")
            .unwrap_or_else(|_| DbConfig::default().database_url);
        sqlx::PgPool::connect(&url).await.expect("connect")
    }

    async fn db() -> Db {
        let database_url = std::env::var("BUZZ_TEST_DATABASE_URL")
            .unwrap_or_else(|_| DbConfig::default().database_url);
        Db::new(&DbConfig {
            database_url,
            min_connections: 0,
            acquire_timeout_secs: 30,
            ..DbConfig::default()
        })
        .await
        .expect("connect to test DB")
    }

    /// A community of its own with one group.
    async fn group(pool: &sqlx::PgPool, mentionable: bool, archived: bool) -> (CommunityId, Uuid) {
        group_with_handle(pool, mentionable, archived, None).await
    }

    async fn group_with_handle(
        pool: &sqlx::PgPool,
        mentionable: bool,
        archived: bool,
        handle: Option<&str>,
    ) -> (CommunityId, Uuid) {
        let community = Uuid::new_v4();
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(community)
            .bind(format!("reconcile-{}.example", community.simple()))
            .execute(pool)
            .await
            .expect("community");
        let channel = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO channels (community_id, id, name, channel_type, created_by, \
                                   mentionable, handle, archived_at) \
             VALUES ($1, $2, $3, 'group', decode($4, 'hex'), $5, $6, \
                     CASE WHEN $7 THEN NOW() END)",
        )
        .bind(community)
        .bind(channel)
        .bind(format!("team-{}", channel.simple()))
        .bind("ab".repeat(32))
        .bind(mentionable)
        .bind(handle.map_or_else(
            || format!("team-{}", &channel.simple().to_string()[..12]),
            str::to_owned,
        ))
        .bind(archived)
        .execute(pool)
        .await
        .expect("group");
        (CommunityId::from_uuid(community), channel)
    }

    /// The ids of the group's live relay-signed events of `kind`, and whether
    /// kind:39000 carries `["mentionable"]`.
    async fn live(db: &Db, community: CommunityId, channel: Uuid, kind: i32) -> Vec<nostr::Event> {
        db.query_events(
            Scope::Community(community),
            &EventQuery {
                kinds: Some(vec![kind]),
                d_tag: Some(channel.to_string()),
                ..EventQuery::for_community(community)
            },
        )
        .await
        .expect("query")
        .into_iter()
        .map(|stored| stored.event)
        .collect()
    }

    fn mentionable(event: &nostr::Event) -> bool {
        event
            .tags
            .iter()
            .any(|tag| tag.as_slice().first().map(String::as_str) == Some("mentionable"))
    }

    /// The reconcile brings kind:39000 in line with the switch, both ways,
    /// writes only groups that disagree, and rewrites kind:39000 only.
    /// Mutation: drop the `published == expected` skip, publish regardless of
    /// the switch, write the roster kind too, or match the flag by
    /// containment in the listing SQL → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn the_reconcile_follows_the_switch_and_rewrites_only_kind_39000() {
        let (pool, db, keys) = (pool().await, db().await, Keys::generate());
        let (community, on) = group(&pool, true, false).await;
        let (_, archived) = {
            // Same community is not needed; a second group in its own one.
            group(&pool, true, true).await
        };
        let (other, off) = group(&pool, false, false).await;
        // Not mentionable, but its handle is the word, and its live kind:39000
        // already says so: the handle is not the flag, so it is left alone.
        let (word_community, word) =
            group_with_handle(&pool, false, false, Some("mentionable")).await;
        republish(&db, word_community, word, &keys, false)
            .await
            .expect("publish the word group");
        let word_before = live(&db, word_community, word, 39000).await[0].id;
        // The roster event the reconcile must leave alone.
        let roster = EventBuilder::new(Kind::Custom(39002), "")
            .tags([Tag::parse(["d", &on.to_string()]).unwrap()])
            .sign_with_keys(&keys)
            .unwrap();
        db.replace_addressable_event(Scope::Channel(community, on), &roster)
            .await
            .expect("roster");

        // Switch on: the stored-mentionable group gains the flag. The group
        // that is neither stored nor published as mentionable, and the
        // archived one (never published as mentionable), are not touched.
        let summary = run(&db, &keys, true).await.expect("run");
        assert!(summary.repaired >= 1 && summary.failed == 0, "{summary:?}");
        assert!(mentionable(&live(&db, community, on, 39000).await[0]));
        assert!(live(&db, other, off, 39000).await.is_empty());
        assert!(live(&db, community, archived, 39000).await.is_empty());
        assert_eq!(
            live(&db, word_community, word, 39000).await[0].id,
            word_before,
            "a handle spelled mentionable is not the flag"
        );
        // Already in line: nothing to write for this group again.
        let before = live(&db, community, on, 39000).await[0].id;
        run(&db, &keys, true).await.expect("second run");
        assert_eq!(live(&db, community, on, 39000).await[0].id, before);

        // Switch back off: the flag goes, the roster stays.
        let summary = run(&db, &keys, false).await.expect("run off");
        assert!(summary.repaired >= 1 && summary.failed == 0, "{summary:?}");
        assert!(!mentionable(&live(&db, community, on, 39000).await[0]));
        let roster_now = live(&db, community, on, 39002).await;
        assert_eq!(roster_now.len(), 1);
        assert_eq!(roster_now[0].id, roster.id, "kind:39002 is not rewritten");
    }
}
