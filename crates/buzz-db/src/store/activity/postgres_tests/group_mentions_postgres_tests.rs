//! PostgreSQL contract for the group source of the mention reads: a message
//! that tags (`g`) a group the person is in now is a mention of them, as a
//! `p` tag is, in the feed, the unread total and the read marker.
use super::*;
use crate::channel::{ChannelType, ChannelVisibility};
use buzz_core::channel::MemberRole;
use sqlx::Row as _;

impl Fixture {
    /// A live group of `members`.
    async fn group(&self, members: &[&Keys]) -> Uuid {
        let id = Uuid::new_v4();
        crate::channel::create_channel_with_id(
            &self.pool,
            self.community,
            id,
            &format!("g-{}", id.simple()),
            ChannelType::Group,
            ChannelVisibility::Private,
            None,
            &self.other.public_key().to_bytes(),
            None,
            &[],
        )
        .await
        .expect("create group");
        for member in members {
            self.join(id, member).await;
        }
        id
    }

    async fn join(&self, channel: Uuid, member: &Keys) {
        // The creator is the group's owner already.
        if member.public_key() == self.other.public_key() {
            return;
        }
        crate::channel_members::add_member(
            &self.pool,
            self.community,
            channel,
            &member.public_key().to_bytes(),
            MemberRole::Member,
            Some(&self.other.public_key().to_bytes()),
        )
        .await
        .expect("join");
    }

    async fn leave_group(&self, channel: Uuid, member: &Keys) {
        sqlx::query(
            "UPDATE channel_members SET removed_at = now() \
             WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3",
        )
        .bind(self.community.as_uuid())
        .bind(channel)
        .bind(member.public_key().to_bytes().as_slice())
        .execute(&self.pool)
        .await
        .expect("leave");
    }

    /// A message of `author` in the fixture's channel that tags `groups`.
    fn g_event(&self, author: &Keys, text: &str, offset: u64, groups: &[Uuid]) -> Event {
        let tags = groups
            .iter()
            .map(|group| Tag::parse(["g", &group.to_string()]).expect("tag"))
            .collect();
        self.event(author, 9, text, offset, tags)
    }

    async fn post_g(&self, text: &str, offset: u64, groups: &[Uuid]) -> Event {
        let event = self.g_event(&self.other, text, offset, groups);
        self.store(&event, self.channel, None).await;
        event
    }

    /// A read with the group source on, as a relay with the switch on. The
    /// unread mentions a `since` read names are those the feed shows unread.
    async fn read_g(&self, query: &Query) -> Page {
        let read = async |query: &Query| {
            self.db
                .activity_with_groups(
                    self.community,
                    &self.me.public_key(),
                    DEFAULT_RETENTION_SECONDS,
                    query,
                    true,
                )
                .await
                .expect("read activity with groups")
        };
        let page = read(query).await;
        if let Some(unread) = &page.unread_mentions {
            let feed = Query {
                select: Select::Mentions {
                    before: None,
                    limit: DEFAULT_LIMIT,
                    unread: true,
                },
                ..all()
            };
            let feed: Vec<String> = read(&feed).await.rows.into_iter().map(|r| r.id).collect();
            assert_eq!(unread.ids, feed, "as the feed shows them");
        }
        page
    }

    async fn total_g(&self) -> u32 {
        self.read_g(&all()).await.totals.expect("totals").mention
    }

    /// `(id, unread)` of my mention feed with the group source on.
    async fn feed_g(&self, unread: bool) -> Vec<(String, bool)> {
        self.read_g(&Query {
            select: Select::Mentions {
                before: None,
                limit: DEFAULT_LIMIT,
                unread,
            },
            ..all()
        })
        .await
        .rows
        .into_iter()
        .map(|row| (row.id, row.unread))
        .collect()
    }

    async fn intent_g(&self, intent: ReadIntent, switch: bool) -> IntentResult {
        self.db
            .apply_personal_read_intent_with_groups(
                crate::Scope::User(self.community, self.me.public_key()),
                &intent,
                switch,
            )
            .await
            .expect("apply intent")
    }

    fn read_one(&self, message: &Event) -> ReadIntent {
        ReadIntent::MarkRead {
            target: self.target(None),
            message_id: message.id.to_hex(),
        }
    }

    async fn markers(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM group_mention_reads WHERE community_id = $1")
            .bind(self.community.as_uuid())
            .fetch_one(&self.pool)
            .await
            .expect("count markers")
    }
}

/// A current member sees the mention in the feed and the count, as for `p`.
/// Mutation: drop the group branch from `Source::union` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_group_member_has_the_group_mention() {
    let f = fixture().await;
    f.list().await;
    let group = f.group(&[&f.me, &f.other]).await;
    let shout = f.post_g("hello group", 20, &[group]).await;
    assert_eq!(f.feed_g(false).await, [(shout.id.to_hex(), true)]);
    assert_eq!(f.feed_g(true).await, [(shout.id.to_hex(), true)]);
    assert_eq!(f.total_g().await, 1);
    let row = &f.read_g(&f.mentions_query()).await.rows[0];
    assert_eq!(row.channel_id, f.channel);
    assert_eq!(row.preview.as_ref().expect("preview").text, "hello group");
}

/// Someone who was never in the group is not mentioned by it.
/// Mutation: match any `g` tag, whatever group it names → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_non_member_has_no_group_mention() {
    let f = fixture().await;
    f.list().await;
    let group = f.group(&[&f.other]).await;
    f.post_g("not for me", 20, &[group]).await;
    assert!(f.feed_g(false).await.is_empty());
    assert_eq!(f.total_g().await, 0);
}

/// Membership is read now: a person who left the group is not mentioned, and
/// rejoining does not bring its mentions back: the start moves to the rejoin,
/// so only what the relay receives from then on counts.
/// Mutation: drop `removed_at IS NULL` from `of_reader`, or read the first
/// join instead of the current start → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_former_member_has_no_group_mention() {
    let f = fixture().await;
    f.list().await;
    let group = f.group(&[&f.me, &f.other]).await;
    f.post_g("while a member", 20, &[group]).await;
    assert_eq!(f.total_g().await, 1);
    f.leave_group(group, &f.me).await;
    assert!(f.feed_g(false).await.is_empty());
    assert_eq!(f.total_g().await, 0);
    f.join(group, &f.me).await;
    assert!(
        f.feed_g(false).await.is_empty(),
        "a rejoin moves the start past what was received before it"
    );
    assert_eq!(f.total_g().await, 0);
    let after = f.post_g("after the rejoin", 21, &[group]).await;
    assert_eq!(f.feed_g(false).await, [(after.id.to_hex(), true)]);
    assert_eq!(f.total_g().await, 1);
}

/// Joining a group never brings in its earlier mentions: the list, the unread
/// total and the unread-only list count a mention only if the relay received
/// it during the reader's current membership. Leave, a mention while away,
/// rejoin: the away mention is out, and the one after the rejoin is in.
/// Mutation: drop the start test from the group branch (`Source::branch`) →
/// RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_group_mention_from_before_the_join_does_not_count() {
    let f = fixture().await;
    f.list().await;
    let group = f.group(&[&f.other]).await;
    f.post_g("before I joined", 20, &[group]).await;
    assert_eq!(f.total_g().await, 0);
    f.join(group, &f.me).await;
    assert!(f.feed_g(false).await.is_empty(), "the earlier mention");
    assert_eq!(f.total_g().await, 0);
    let after = f.post_g("after I joined", 21, &[group]).await;
    assert_eq!(f.feed_g(false).await, [(after.id.to_hex(), true)]);
    assert_eq!(f.feed_g(true).await, [(after.id.to_hex(), true)]);
    assert_eq!(f.total_g().await, 1);

    // Leave, a mention while away, rejoin.
    f.leave_group(group, &f.me).await;
    f.post_g("while I was away", 22, &[group]).await;
    f.join(group, &f.me).await;
    assert!(
        f.feed_g(false).await.is_empty(),
        "nothing before the rejoin counts, not even what came while a member"
    );
    assert_eq!(f.total_g().await, 0);
    let back = f.post_g("after the rejoin", 23, &[group]).await;
    assert_eq!(f.feed_g(false).await, [(back.id.to_hex(), true)]);
    assert_eq!(f.total_g().await, 1);
}

/// A message of mine is not a mention of me, though it tags my group.
/// Mutation: drop `e.pubkey <> actor` from the group branch → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_author_is_not_mentioned_by_their_own_message() {
    let f = fixture().await;
    f.list().await;
    let group = f.group(&[&f.me, &f.other]).await;
    let mine = f.g_event(&f.me, "my own", 20, &[group]);
    f.store(&mine, f.channel, None).await;
    assert!(f.feed_g(false).await.is_empty());
    assert_eq!(f.total_g().await, 0);
}

/// A message that tags me and my group is one mention, in the feed and the
/// count, and reads on its `p` row.
/// Mutation: drop the `NOT EXISTS (event_mentions ...)` from the branch → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_message_tagging_me_and_my_group_counts_once() {
    let f = fixture().await;
    f.list().await;
    let group = f.group(&[&f.me, &f.other]).await;
    let both = f.event(
        &f.other,
        9,
        "me and my group",
        20,
        vec![
            f.tag_me(),
            Tag::parse(["g", &group.to_string()]).expect("tag"),
        ],
    );
    f.store(&both, f.channel, None).await;
    assert_eq!(f.feed_g(false).await, [(both.id.to_hex(), true)]);
    assert_eq!(f.total_g().await, 1);
    // Reading it reads the `p` mention: no group marker, one mention, read.
    let result = f.intent_g(f.read_one(&both), true).await;
    assert!(result.changed);
    assert_eq!(f.markers().await, 0);
    assert_eq!(f.feed_g(false).await, [(both.id.to_hex(), false)]);
    assert_eq!(f.total_g().await, 0);
}

/// Reading the one group mention marks it read on every device, leaves the
/// rest of its channel unread, and is a no-op the second time.
/// Mutation: make `read_mention` skip `read_group_mention` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn reading_one_group_mention_marks_it_read() {
    let f = fixture().await;
    f.list().await;
    let group = f.group(&[&f.me, &f.other]).await;
    let shout = f.post_g("hello group", 20, &[group]).await;
    let later = f.post(&f.other, "later", 30).await;
    assert_eq!(f.total_g().await, 1);
    f.quiet().await;
    let marker = f.read_g(&all()).await.marker.expect("marker");

    let result = f.intent_g(f.read_one(&shout), true).await;
    assert_eq!(result.outcome, IntentOutcome::Applied);
    assert!(result.changed);
    assert_eq!(f.markers().await, 1);
    assert!(f.feed_g(true).await.is_empty());
    assert_eq!(f.feed_g(false).await, [(shout.id.to_hex(), false)]);
    assert_eq!(f.total_g().await, 0);
    // The channel itself is still unread: only the mention was read.
    assert!(f.conversation().await.unread);
    // Another device learns of it from `since`, with fresh totals.
    let changed = f
        .read_g(&Query {
            select: Select::Since(marker),
            ..all()
        })
        .await;
    assert!(changed.unread_mentions.expect("list").ids.is_empty());
    assert_eq!(changed.totals.expect("totals").mention, 0);
    // Read again: applied, nothing changed, one marker.
    let again = f.intent_g(f.read_one(&shout), true).await;
    assert_eq!(again.outcome, IntentOutcome::Applied);
    assert!(!again.changed);
    assert_eq!(f.markers().await, 1);
    // A message that mentions no group of mine has nothing of its own.
    let plain = f.intent_g(f.read_one(&later), true).await;
    assert!(!plain.changed);
    assert_eq!(f.markers().await, 1);
}

/// Marking read a group mention that was received before the reader's current
/// membership began writes no marker and reports nothing unread: a marker
/// exists only for a mention that counts. The one received during the
/// membership is marked, and a rejoin moves the start past what was read.
/// Mutation: drop the start test from `read_group_mention`'s `INSERT ...
/// SELECT` → the early mention is marked and reported unread → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn reading_a_group_mention_from_before_the_join_writes_no_marker() {
    let f = fixture().await;
    f.list().await;
    let group = f.group(&[&f.other]).await;
    let early = f.post_g("before I joined", 20, &[group]).await;
    f.join(group, &f.me).await;
    assert_eq!(f.total_g().await, 0, "it never counted");

    let result = f.intent_g(f.read_one(&early), true).await;
    assert_eq!(result.outcome, IntentOutcome::Applied);
    assert!(!result.changed, "not reported as unread");
    assert_eq!(f.markers().await, 0, "no marker for what never counted");

    // A mention received during the membership is marked, so the check above
    // is not a read that cannot write at all.
    let counted = f.post_g("after I joined", 21, &[group]).await;
    assert_eq!(f.total_g().await, 1);
    let result = f.intent_g(f.read_one(&counted), true).await;
    assert!(result.changed);
    assert_eq!(f.markers().await, 1);

    // A rejoin moves the start past it: reading it again, or one received
    // while away, writes nothing more.
    f.leave_group(group, &f.me).await;
    let away = f.post_g("while I was away", 22, &[group]).await;
    f.join(group, &f.me).await;
    for message in [&counted, &away] {
        let result = f.intent_g(f.read_one(message), true).await;
        assert!(!result.changed);
    }
    assert_eq!(
        f.markers().await,
        1,
        "only the marker written during the first membership"
    );
}

/// The channel's read position clears a group mention, as it clears a `p`
/// one, and no marker is written.
/// Mutation: join the group source's `received_at` to a constant → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_read_position_clears_a_group_mention() {
    let f = fixture().await;
    f.list().await;
    let group = f.group(&[&f.me, &f.other]).await;
    let shout = f.post_g("hello group", 20, &[group]).await;
    let later = f.post(&f.other, "later", 30).await;
    assert_eq!(f.total_g().await, 1);
    assert_eq!(f.mark_through(None, &later).await, IntentOutcome::Applied);
    assert_eq!(f.total_g().await, 0);
    assert!(f.feed_g(true).await.is_empty());
    assert_eq!(f.feed_g(false).await, [(shout.id.to_hex(), false)]);
    assert_eq!(f.markers().await, 0);
}

/// A thread's group mention is cleared by its thread, not by the channel.
/// Mutation: derive `root_id` as NULL in the branch → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_thread_group_mention_follows_its_thread() {
    let f = fixture().await;
    f.list().await;
    let group = f.group(&[&f.me, &f.other]).await;
    let root = f.post(&f.me, "my root", 10).await;
    let reply = f.g_event(&f.other, "in the thread", 20, &[group]);
    f.store(&reply, f.channel, Some((&root, false))).await;
    let top = f.post(&f.other, "top level", 30).await;
    assert_eq!(f.total_g().await, 1);
    let row = &f.read_g(&f.mentions_query()).await.rows[0];
    assert_eq!(row.root_id.as_deref(), Some(root.id.to_hex().as_str()));
    // The channel's position does not reach into the thread.
    assert_eq!(f.mark_through(None, &top).await, IntentOutcome::Applied);
    assert_eq!(f.total_g().await, 1);
    assert_eq!(
        f.mark_through(Some(&root), &reply).await,
        IntentOutcome::Applied
    );
    assert_eq!(f.total_g().await, 0);
}

/// "Mark unread from here" takes the marker back, as for a `p` mention.
/// Mutation: drop the `DELETE FROM group_mention_reads` in `before` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn unread_from_here_unreads_a_group_mention() {
    let f = fixture().await;
    f.list().await;
    let group = f.group(&[&f.me, &f.other]).await;
    let shout = f.post_g("hello group", 20, &[group]).await;
    assert!(f.intent_g(f.read_one(&shout), true).await.changed);
    assert_eq!(f.total_g().await, 0);
    let unread = ReadIntent::MarkUnread {
        target: f.target(None),
        message_id: Some(shout.id.to_hex()),
    };
    let result = f.intent_g(unread, true).await;
    assert!(result.changed);
    assert_eq!(f.markers().await, 0);
    assert_eq!(f.feed_g(true).await, [(shout.id.to_hex(), true)]);
    assert_eq!(f.total_g().await, 1);
}

/// With the switch off nothing changes: reads list no group mention, count
/// none, and reading one writes nothing.
/// Mutation: ignore `group_mentions` in `read_mention` → RED; load the
/// groups whatever the flag says → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn with_the_switch_off_a_group_mention_is_nothing() {
    let f = fixture().await;
    f.list().await;
    let group = f.group(&[&f.me, &f.other]).await;
    let shout = f.post_g("hello group", 20, &[group]).await;
    assert_eq!(f.total_g().await, 1);
    // The relay's switch is off: the plain reads.
    assert!(f.mention_ids(false).await.is_empty());
    assert_eq!(f.list().await.totals.expect("totals").mention, 0);
    assert!(f
        .db
        .activity_with_groups(
            f.community,
            &f.me.public_key(),
            DEFAULT_RETENTION_SECONDS,
            &f.mentions_query(),
            false
        )
        .await
        .expect("read")
        .rows
        .is_empty());
    // Reading it, switch off: applied, unchanged, no marker.
    let result = f.intent_g(f.read_one(&shout), false).await;
    assert_eq!(result.outcome, IntentOutcome::Applied);
    assert!(!result.changed);
    assert_eq!(f.markers().await, 0);
    assert_eq!(f.total_g().await, 1);
    // And through the call that has no switch at all.
    assert!(!f.changed(f.read_one(&shout)).await);
    assert_eq!(f.markers().await, 0);
}

/// Only a message that mentions groups counts: a `g` tag that is not a
/// group's tag by position, a deleted message, and a message in a channel the
/// person is not in are not mentions (the last, as for `p`).
/// Mutation: drop the positional `EXISTS` → RED; drop `deleted_at IS NULL`
/// → RED; drop the channel membership test → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn only_real_group_mentions_of_channels_i_am_in_count() {
    let f = fixture().await;
    f.list().await;
    let group = f.group(&[&f.me, &f.other]).await;
    let id = group.to_string();
    // Contains `["g", id]` as a sub-array, but is not a `g` tag.
    let sneaky = f.event(
        &f.other,
        9,
        "not a g tag",
        20,
        vec![Tag::parse(["x", "g", &id]).expect("tag")],
    );
    f.store(&sneaky, f.channel, None).await;
    // Deleted.
    let gone = f.post_g("deleted", 30, &[group]).await;
    sqlx::query("UPDATE events SET deleted_at = now() WHERE community_id = $1 AND id = $2")
        .bind(f.community.as_uuid())
        .bind(gone.id.as_bytes().as_slice())
        .execute(&f.pool)
        .await
        .expect("delete");
    // A channel I am not in.
    let elsewhere = f.channel().await;
    sqlx::query(
        "UPDATE channel_members SET removed_at = now() \
         WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3",
    )
    .bind(f.community.as_uuid())
    .bind(elsewhere)
    .bind(f.me.public_key().to_bytes().as_slice())
    .execute(&f.pool)
    .await
    .expect("leave");
    let outside = f.g_event(&f.other, "outside", 40, &[group]);
    f.store(&outside, elsewhere, None).await;
    assert!(f.feed_g(false).await.is_empty());
    assert_eq!(f.total_g().await, 0);
    // One that counts, to show the setup reads.
    let counted = f.post_g("counted", 50, &[group]).await;
    assert_eq!(f.feed_g(false).await, [(counted.id.to_hex(), true)]);
}

/// A person in more groups than one branch holds still sees a mention of any
/// of them, and a mention that tags several of their groups is one.
/// Mutation: take only the first branch's groups → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn groups_past_one_branch_are_read() {
    let f = fixture().await;
    f.list().await;
    let mut groups = Vec::new();
    for _ in 0..40 {
        groups.push(f.group(&[&f.me, &f.other]).await);
    }
    // The oldest and the newest membership land in different branches.
    let (first, last) = (groups[0], groups[39]);
    let both = f.post_g("two groups", 20, &[first, last]).await;
    let one = f.post_g("the oldest", 30, &[first]).await;
    let ids = f.feed_g(false).await;
    assert_eq!(
        ids,
        [(one.id.to_hex(), true), (both.id.to_hex(), true)],
        "each mention once, newest first"
    );
    assert_eq!(f.total_g().await, 2);
}

/// The feed pages across the union: every `p` and `g` mention once, whatever
/// the page size, with the cursor of the last mention scanned.
/// Mutation: order the union by anything but arrival → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_feed_pages_across_both_sources() {
    let f = fixture().await;
    f.list().await;
    let group = f.group(&[&f.me, &f.other]).await;
    let mut expected = Vec::new();
    for (index, by_group) in [true, false, true, true, false].into_iter().enumerate() {
        let offset = 20 + index as u64;
        let event = if by_group {
            f.g_event(&f.other, "m", offset, &[group])
        } else {
            f.event(&f.other, 9, "m", offset, vec![f.tag_me()])
        };
        f.store(&event, f.channel, None).await;
        expected.push(event.id.to_hex());
    }
    expected.reverse();
    let mut seen = Vec::new();
    let mut before = None;
    loop {
        let page = f
            .read_g(&Query {
                select: Select::Mentions {
                    before: before.clone(),
                    limit: 2,
                    unread: false,
                },
                ..all()
            })
            .await;
        seen.extend(page.rows.iter().map(|row| row.id.clone()));
        match page.next {
            Some(next) => before = Some(next),
            None => break,
        }
    }
    assert_eq!(seen, expected);
}

/// A `since` read asks whether a mention arrived: a new group mention, with
/// no other change, brings fresh totals.
/// Mutation: drop `arrived_since` from `mentioned_since_sql` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn since_reports_a_new_group_mention() {
    let f = fixture().await;
    f.list().await;
    let group = f.group(&[&f.me, &f.other]).await;
    f.quiet().await;
    let marker = f.read_g(&all()).await.marker.expect("marker");
    let since = |marker: Marker| Query {
        select: Select::Since(marker),
        ..all()
    };
    f.age().await;
    assert!(f.read_g(&since(marker)).await.totals.is_none());
    // A message to the group arrives in a channel I am in.
    let shout = f.post_g("hello group", 20, &[group]).await;
    f.quiet().await;
    let page = f.read_g(&since(marker)).await;
    assert_eq!(page.totals.expect("totals").mention, 1);
    let unread = page.unread_mentions.expect("list");
    assert_eq!(unread.ids, [shout.id.to_hex()]);
    assert_eq!(unread.channels, [f.channel].into());
}

/// Group mentions fill the scan as `p` ones do, so a `since` read says its
/// list reaches only to the last one scanned: a client would otherwise take
/// an older unread mention it did not name for read.
/// Mutation: ask `mentions_scanned` for no groups in `unread_mentions` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn since_reaches_only_as_far_back_as_the_group_scan() {
    let f = fixture().await;
    f.list().await;
    let group = f.group(&[&f.me, &f.other]).await;
    let model = f.post_g("model", 20, &[group]).await;
    f.quiet().await;
    let marker = f.read_g(&all()).await.marker.expect("marker");
    // A full scan of newer group mentions, each already read. They arrive a
    // minute on, so their oldest is not in the second the account started,
    // which is where `after` is when nothing bounds the scan.
    let oldest: DateTime<chrono::Utc> = sqlx::query_scalar(
        "WITH added AS ( \
            INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig, \
                received_at, channel_id) \
            SELECT e.community_id, sha256(n::text::bytea), e.pubkey, now(), e.kind, e.tags, \
                e.content, e.sig, now() + interval '1 minute' + n * interval '1 millisecond', \
                e.channel_id \
            FROM events e, generate_series(1, $4) AS n WHERE e.community_id = $1 AND e.id = $2 \
            RETURNING id, created_at, received_at, channel_id), \
         marked AS ( \
            INSERT INTO group_mention_reads (community_id, actor, event_id, event_created_at, \
                channel_id, received_at, read_at) \
            SELECT $1, $3, id, created_at, channel_id, received_at, now() FROM added) \
         SELECT min(received_at) FROM added",
    )
    .bind(f.community.as_uuid())
    .bind(model.id.as_bytes().as_slice())
    .bind(f.me.public_key().to_bytes().as_slice())
    .bind(MENTION_SCAN)
    .fetch_one(&f.pool)
    .await
    .expect("add read mentions");
    let page = f
        .read_g(&Query {
            select: Select::Since(marker),
            ..all()
        })
        .await;
    let unread = page.unread_mentions.expect("list");
    assert!(unread.ids.is_empty(), "the unread one is past the scan");
    assert_eq!(unread.after, oldest.timestamp());
}

impl Fixture {
    fn mentions_query(&self) -> Query {
        Query {
            select: Select::Mentions {
                before: None,
                limit: DEFAULT_LIMIT,
                unread: false,
            },
            ..all()
        }
    }
}

/// The group branch is served by the `tags` GIN index, not a scan of the
/// events: the statement a read runs, planned with the reader's groups.
/// Mutation: replace `tags @> ANY(...)` in the branch with a test the index
/// cannot serve → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_group_branch_uses_the_tags_index() {
    let f = fixture().await;
    f.list().await;
    let group = f.group(&[&f.me, &f.other]).await;
    f.post_g("hello group", 20, &[group]).await;
    // Enough events that an index on the tag beats the others.
    sqlx::query(
        "INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig, \
            received_at, channel_id) \
         SELECT $1, sha256(n::text::bytea), sha256('author'::bytea), \
            now() - interval '10 minutes' - n * interval '1 millisecond', 9, '[]'::jsonb, 'x', \
            decode(repeat('00', 64), 'hex'), now() - interval '10 minutes', $2 \
         FROM generate_series(1, 20000) n",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel)
    .execute(&f.pool)
    .await
    .expect("fill events");
    sqlx::query("ANALYZE events")
        .execute(&f.pool)
        .await
        .expect("analyze");
    let groups =
        super::super::groups::Groups::new(&[(group, chrono::DateTime::<chrono::Utc>::UNIX_EPOCH)]);
    let mut tx = f.pool.begin().await.expect("begin");
    // The tables are tiny, so the planner would not pick an index at all.
    // Leave it bitmap scans only: it still picks among the indexes the
    // predicates can use, and a predicate no index serves has no bitmap scan.
    sqlx::raw_sql(
        "SET LOCAL enable_seqscan = off; SET LOCAL enable_indexscan = off; \
         SET LOCAL enable_indexonlyscan = off",
    )
    .execute(&mut *tx)
    .await
    .expect("settings");
    let started: Option<DateTime<chrono::Utc>> = None;
    let none_ts: Option<DateTime<chrono::Utc>> = None;
    let none_id: Option<&[u8]> = None;
    let sql = format!("EXPLAIN {}", super::super::read::mentions_sql(&groups));
    let plan: Vec<String> = groups
        .bind(
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(f.community.as_uuid())
                .bind(f.me.public_key().to_bytes().as_slice())
                .bind(f.me.public_key().to_hex())
                .bind(started)
                .bind(chrono::Utc::now() - chrono::Duration::hours(1))
                .bind(crate::personal_read::ELIGIBLE_KINDS.to_vec())
                .bind(none_ts)
                .bind(none_id)
                .bind(256_i32)
                .bind(MENTION_SCAN)
                .bind(false)
                .bind(101_i64),
        )
        .fetch_all(&mut *tx)
        .await
        .expect("explain")
        .iter()
        .map(|row| row.try_get(0).expect("plan line"))
        .collect();
    let plan = plan.join("\n");
    assert!(
        plan.contains("Bitmap Index Scan on events_p") && plan.contains("_tags_idx"),
        "the group branch must use the tags index:\n{plan}"
    );
}

impl Fixture {
    /// The ids of my mentions feed (`feed_types: ["mentions"]`), newest first.
    /// `groups` is the relay's switch: `true` reads the group source back to
    /// a month ago.
    async fn mentions_feed(&self, groups: bool, accessible: &[Uuid], limit: i64) -> Vec<String> {
        crate::feed::query_mentions_with_groups(
            &self.pool,
            self.community,
            &self.me.public_key().to_bytes(),
            accessible,
            None,
            limit,
            groups.then(|| chrono::Utc::now() - chrono::Duration::days(30)),
        )
        .await
        .expect("feed mentions")
        .into_iter()
        .map(|stored| stored.event.id.to_hex())
        .collect()
    }
}

/// The mentions feed lists a message that tags a group I am in, newest first
/// beside the `p` mentions, once when it tags me too; with the switch off it
/// is the `p` feed it was.
/// Mutation: drop the group branches from `build_mentions_query` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_mentions_feed_lists_group_mentions_when_the_switch_is_on() {
    let f = fixture().await;
    f.list().await;
    let group = f.group(&[&f.me, &f.other]).await;
    let by_p = f.event(&f.other, 9, "for me", 20, vec![f.tag_me()]);
    f.store(&by_p, f.channel, None).await;
    let by_g = f.post_g("for the group", 30, &[group]).await;
    let both = f.event(
        &f.other,
        9,
        "both",
        40,
        vec![
            f.tag_me(),
            Tag::parse(["g", &group.to_string()]).expect("tag"),
        ],
    );
    f.store(&both, f.channel, None).await;
    assert_eq!(
        f.mentions_feed(true, &[f.channel], 10).await,
        [both.id.to_hex(), by_g.id.to_hex(), by_p.id.to_hex()]
    );
    assert_eq!(
        f.mentions_feed(false, &[f.channel], 10).await,
        [both.id.to_hex(), by_p.id.to_hex()],
        "the switch off lists only the p mentions"
    );
    // The limit cuts the merged list, not each source.
    assert_eq!(
        f.mentions_feed(true, &[f.channel], 2).await,
        [both.id.to_hex(), by_g.id.to_hex()]
    );
}

/// The feed's group source has the Activity source's rules: not a group I am
/// not in, not one I left, not my own message, not a deleted one, not a
/// channel I cannot access, and not past the floor.
/// Mutation: drop `e.pubkey <> actor`, the `deleted_at` test, the visible
/// channel filter, or the floor from the branch → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_feed_group_source_keeps_the_activity_rules() {
    let f = fixture().await;
    f.list().await;
    let mine = f.group(&[&f.me, &f.other]).await;
    let theirs = f.group(&[&f.other]).await;
    let left = f.group(&[&f.me, &f.other]).await;
    f.leave_group(left, &f.me).await;
    f.post_g("not my group", 20, &[theirs]).await;
    f.post_g("a group I left", 21, &[left]).await;
    let own = f.g_event(&f.me, "my own", 22, &[mine]);
    f.store(&own, f.channel, None).await;
    let gone = f.post_g("deleted", 23, &[mine]).await;
    sqlx::query("UPDATE events SET deleted_at = now() WHERE community_id = $1 AND id = $2")
        .bind(f.community.as_uuid())
        .bind(gone.id.as_bytes().as_slice())
        .execute(&f.pool)
        .await
        .expect("delete");
    assert!(f.mentions_feed(true, &[f.channel], 10).await.is_empty());
    let counted = f.post_g("counted", 24, &[mine]).await;
    assert_eq!(
        f.mentions_feed(true, &[f.channel], 10).await,
        [counted.id.to_hex()]
    );
    assert!(
        f.mentions_feed(true, &[Uuid::new_v4()], 10)
            .await
            .is_empty(),
        "a channel the reader cannot access is not listed"
    );
    // The floor bounds the read.
    let later = crate::feed::query_mentions_with_groups(
        &f.pool,
        f.community,
        &f.me.public_key().to_bytes(),
        &[f.channel],
        None,
        10,
        Some(chrono::Utc::now() + chrono::Duration::days(1)),
    )
    .await
    .expect("feed");
    assert!(later.is_empty());
}

/// The mentions feed leaves out a group mention the relay received before the
/// reader's current membership began, before its `LIMIT`: the newer-by-
/// `created_at` mentions received before the join do not take the page of one
/// that counts, and a rejoin moves the start.
/// Mutation: drop the start test from the feed's group branch → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_feed_lists_no_group_mention_from_before_the_join() {
    let f = fixture().await;
    f.list().await;
    let group = f.group(&[&f.other]).await;
    // Received first, but signed later than the one that counts.
    for offset in [50, 51, 52] {
        f.post_g("before I joined", offset, &[group]).await;
    }
    f.join(group, &f.me).await;
    let counted = f.post_g("after I joined", 20, &[group]).await;
    assert_eq!(
        f.mentions_feed(true, &[f.channel], 1).await,
        [counted.id.to_hex()],
        "the page of one is the mention that counts"
    );
    assert_eq!(
        f.mentions_feed(true, &[f.channel], 10).await,
        [counted.id.to_hex()]
    );
    // A rejoin moves the start past it.
    f.leave_group(group, &f.me).await;
    f.join(group, &f.me).await;
    assert!(f.mentions_feed(true, &[f.channel], 10).await.is_empty());
}

/// A reader in more groups than one branch holds still has the mention of a
/// group in the later branch, once.
/// Mutation: read only the first branch → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_feed_reads_every_group_branch() {
    let f = fixture().await;
    f.list().await;
    let mut groups = Vec::new();
    for _ in 0..40 {
        groups.push(f.group(&[&f.me, &f.other]).await);
    }
    let both = f.post_g("two branches", 20, &[groups[0], groups[39]]).await;
    let one = f.post_g("the oldest", 30, &[groups[0]]).await;
    assert_eq!(
        f.mentions_feed(true, &[f.channel], 10).await,
        [one.id.to_hex(), both.id.to_hex()]
    );
}

impl Fixture {
    /// A marker, taken with nothing recent in the shared rows or memberships.
    async fn calm_marker(&self) -> Marker {
        self.quiet().await;
        let marker = self.read_g(&all()).await.marker.expect("marker");
        self.age().await;
        marker
    }

    /// Everything stored so far arrived long ago, and the account is older
    /// still, so no `since` read finds a recent arrival: only a change to
    /// what counts can bring totals.
    async fn make_old(&self) {
        sqlx::query(
            "UPDATE events SET received_at = received_at - interval '1 hour' \
             WHERE community_id = $1",
        )
        .bind(self.community.as_uuid())
        .execute(&self.pool)
        .await
        .expect("age events");
        // Memberships too: a mention that was received while someone was a
        // member stays one however old it all is.
        sqlx::query(
            "UPDATE channel_members SET joined_at = joined_at - interval '1 hour', \
                member_since = member_since - interval '1 hour' \
             WHERE community_id = $1",
        )
        .bind(self.community.as_uuid())
        .execute(&self.pool)
        .await
        .expect("age memberships");
        sqlx::query(
            "UPDATE personal_read_accounts SET started_at = started_at - interval '3 hours' \
             WHERE community_id = $1",
        )
        .bind(self.community.as_uuid())
        .execute(&self.pool)
        .await
        .expect("age account");
    }

    fn since(marker: Marker) -> Query {
        Query {
            select: Select::Since(marker),
            ..all()
        }
    }
}

/// A message to a group that arrived before the reader's membership began is
/// not a new mention to a `since` read: it asks for no recount. The start is
/// moved ahead here without a membership change, which only the start test of
/// the arrival check can tell from a counted arrival.
/// Mutation: drop the start test from `Source::arrived_since` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn since_ignores_a_group_mention_from_before_the_start() {
    let f = fixture().await;
    f.list().await;
    let group = f.group(&[&f.me, &f.other]).await;
    let marker = f.calm_marker().await;
    sqlx::query(
        "UPDATE channel_members SET joined_at = now() + interval '1 hour' \
         WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3",
    )
    .bind(f.community.as_uuid())
    .bind(group)
    .bind(f.me.public_key().to_bytes().as_slice())
    .execute(&f.pool)
    .await
    .expect("move the start");
    f.post_g("before the start", 20, &[group]).await;
    f.quiet().await;
    assert!(f.read_g(&Fixture::since(marker)).await.totals.is_none());
}

/// Joining, leaving or rejoining a group, and a group's deletion, change
/// which group mentions count for the reader, so a `since` read brings fresh
/// totals though no mention arrived and no row of the list changed. A join
/// brings in none of the group's earlier mentions (the total stays 0); a
/// leave takes the counted one out; a rejoin while a member moves the start
/// past it, though the reader is a member before and after.
/// Mutation: drop `group_membership_changed` from the `counted` test → RED;
/// drop any of its clauses (`sync_modified_at`, `member_since`, the deletion)
/// → the matching steps RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_group_membership_change_brings_fresh_totals() {
    let f = fixture().await;
    f.list().await;
    let me = f.me.public_key().to_bytes();
    let group = f.group(&[&f.other]).await;
    // A mention from before anyone could notice a change.
    f.post_g("old news", 20, &[group]).await;
    f.make_old().await;

    // Joining: totals are reported, and the old mention is not in them.
    let marker = f.calm_marker().await;
    assert!(f.read_g(&Fixture::since(marker)).await.totals.is_none());
    f.join(group, &f.me).await;
    let totals = f
        .read_g(&Fixture::since(marker))
        .await
        .totals
        .expect("a join brings totals");
    assert_eq!(totals.mention, 0, "joining brings in no earlier mention");

    // A mention received during the membership counts.
    f.post_g("while a member", 21, &[group]).await;
    f.make_old().await;
    assert_eq!(f.total_g().await, 1);

    // Rejoining while a member moves the start past it: the reader is in the
    // group before and after, and the total changes.
    let marker = f.calm_marker().await;
    assert!(f.read_g(&Fixture::since(marker)).await.totals.is_none());
    f.leave_group(group, &f.me).await;
    f.join(group, &f.me).await;
    let totals = f
        .read_g(&Fixture::since(marker))
        .await
        .totals
        .expect("a rejoin brings totals");
    assert_eq!(totals.mention, 0);

    // The start alone moving is a change too, whichever writer moved it.
    f.post_g("again", 22, &[group]).await;
    f.make_old().await;
    assert_eq!(f.total_g().await, 1);
    let marker = f.calm_marker().await;
    assert!(f.read_g(&Fixture::since(marker)).await.totals.is_none());
    sqlx::query(
        "UPDATE channel_members SET member_since = clock_timestamp() \
         WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3",
    )
    .bind(f.community.as_uuid())
    .bind(group)
    .bind(me.as_slice())
    .execute(&f.pool)
    .await
    .expect("move the start");
    let totals = f
        .read_g(&Fixture::since(marker))
        .await
        .totals
        .expect("a moved start brings totals");
    assert_eq!(totals.mention, 0);

    // Leaving.
    f.post_g("once more", 23, &[group]).await;
    f.make_old().await;
    assert_eq!(f.total_g().await, 1);
    let marker = f.calm_marker().await;
    assert!(f.read_g(&Fixture::since(marker)).await.totals.is_none());
    crate::channel_members::remove_member(&f.pool, f.community, group, &me, &me)
        .await
        .expect("leave");
    let totals = f
        .read_g(&Fixture::since(marker))
        .await
        .totals
        .expect("a leave brings totals");
    assert_eq!(totals.mention, 0);

    // Deleting a group the reader is in.
    f.join(group, &f.me).await;
    let marker = f.calm_marker().await;
    assert!(f.read_g(&Fixture::since(marker)).await.totals.is_none());
    sqlx::query(
        "UPDATE channels SET deleted_at = clock_timestamp() WHERE community_id = $1 AND id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(group)
    .execute(&f.pool)
    .await
    .expect("delete group");
    let totals = f
        .read_g(&Fixture::since(marker))
        .await
        .totals
        .expect("a deletion brings totals");
    assert_eq!(totals.mention, 0);
}

/// With the switch off a membership change of a group is nothing to a `since`
/// read, as it was.
/// Mutation: drop `group_mentions &&` from the `counted` test → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn with_the_switch_off_a_group_membership_change_is_nothing_to_since() {
    let f = fixture().await;
    f.list().await;
    let group = f.group(&[&f.other]).await;
    f.post_g("old news", 20, &[group]).await;
    f.make_old().await;
    let marker = f.calm_marker().await;
    f.join(group, &f.me).await;
    assert!(f.read(&Fixture::since(marker)).await.totals.is_none());
    // The same change is seen with the switch on.
    assert!(f.read_g(&Fixture::since(marker)).await.totals.is_some());
}
