//! What earns attention: the activity list follows `earns_attention`, a
//! thread's unread follows its attention pointer, and the pointer is kept by
//! the writer, the rebuild and the repair of deleted replies.
use super::*;

/// A message for agents only earns no attention: it moves its thread's row
/// and shows as its preview, but the thread's unread follows the newest reply
/// that earns attention, and a tag in it is no mention. Mutations: drop the
/// attention lookup from the thread's unread → RED (a quiet reply after the
/// read position makes the thread unread); drop the attention check from the
/// mention reads → RED (the quiet tag is listed and counted).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_agents_only_replies_earn_no_attention() {
    let f = fixture().await;
    f.list().await;
    let agents = || Tag::parse(["audience", "agents"]).expect("tag");
    let root = f.post(&f.me, "my question", 10).await;
    let answer = f.reply(&f.other, &root, "an answer", 20).await;
    let thread = f.row(&root.id.to_hex()).await;
    assert!(thread.unread);

    // A quiet reply that tags me moves the row and is its preview, and
    // leaves the thread unread because of the answer, not because of it.
    let status = f.event(&f.other, 9, "agent status", 30, vec![f.tag_me(), agents()]);
    f.store(&status, f.channel, Some((&root, false))).await;
    let page = f.list().await;
    let moved = page
        .rows
        .iter()
        .find(|row| row.id == root.id.to_hex())
        .expect("thread row");
    assert!(moved.unread && moved.sort_at > thread.sort_at);
    assert_eq!(preview_text(moved), Some("agent status"));
    // The tag is no mention: neither counted nor in the feed.
    let totals = page.totals.expect("totals");
    assert_eq!((totals.thread, totals.mention), (1, 0));
    assert_eq!(f.mention_ids(false).await, []);

    // Reading through the answer reads the thread, though the quiet reply
    // arrived after it.
    assert_eq!(
        f.mark_through(Some(&root), &answer).await,
        IntentOutcome::Applied
    );
    let read = f.row(&root.id.to_hex()).await;
    assert!(!read.unread);
    assert_eq!(preview_text(&read), Some("agent status"));
    let more = f.event(&f.other, 9, "more status", 40, vec![agents()]);
    f.store(&more, f.channel, Some((&root, false))).await;
    assert!(!f.row(&root.id.to_hex()).await.unread);
    assert_eq!(f.list().await.totals.expect("totals").thread, 0);

    // A reply for everyone, under a quiet one, makes it unread again.
    let second = f.reply(&f.other, &root, "a second answer", 50).await;
    let last = f.event(&f.other, 9, "last status", 60, vec![agents()]);
    f.store(&last, f.channel, Some((&root, false))).await;
    let row = f.row(&root.id.to_hex()).await;
    assert!(row.unread);
    assert_eq!(preview_text(&row), Some("last status"));
    // Deleted, it no longer counts: the newest reply that earns attention
    // is the answer I read.
    f.delete(&second).await;
    assert!(!f.row(&root.id.to_hex()).await.unread);

    // A quiet reply that answers me, or tags me, puts no thread on my
    // list: not my own note, and not someone else's thread, though it has
    // a reply I have not read.
    let note = f.post(&f.me, "my note", 70).await;
    let quiet = f.event(&f.other, 9, "noted", 80, vec![agents()]);
    f.store(&quiet, f.channel, Some((&note, false))).await;
    let other_topic = f.post(&f.other, "another topic", 100).await;
    f.reply(&f.other, &other_topic, "thinking aloud", 110).await;
    let quiet = f.event(&f.other, 9, "fyi", 120, vec![f.tag_me(), agents()]);
    f.store(&quiet, f.channel, Some((&other_topic, false)))
        .await;
    let listed: Vec<String> = f.list().await.rows.into_iter().map(|row| row.id).collect();
    assert!(!listed.contains(&note.id.to_hex()), "answered quietly");
    assert!(!listed.contains(&other_topic.id.to_hex()), "tagged quietly");
}

/// [`earns_attention_sql`](super::attention::earns_attention_sql) gives the
/// answer of [`buzz_core::attention::earns_attention`] for every tag shape.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_attention_sql_matches_the_rule() {
    let f = fixture().await;
    let shapes: [&[&[&str]]; 9] = [
        &[],
        &[&["audience", "details"]],
        &[&["audience"]],
        &[&["audience", "Agents"]],
        &[&["Audience", "agents"]],
        &[&["p", "agents"]],
        &[&["audience", "agents"]],
        &[&["t", "x"], &["audience", "agents", "extra"]],
        &[&["audience", "details"], &["audience", "agents"]],
    ];
    for (offset, shape) in shapes.into_iter().enumerate() {
        let tags = shape
            .iter()
            .map(|parts| Tag::parse(parts.iter().copied()).expect("tag"))
            .collect();
        let event = f.event(&f.other, 9, "shape", offset as u64, tags);
        f.store(&event, f.channel, None).await;
        let sql = format!(
            "SELECT {} FROM events WHERE community_id = $1 AND id = $2",
            super::attention::earns_attention_sql("tags")
        );
        let earns: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(f.community.as_uuid())
            .bind(event.id.as_bytes().as_slice())
            .fetch_one(&f.pool)
            .await
            .expect("attention");
        assert_eq!(
            earns,
            buzz_core::attention::earns_attention(&event),
            "{shape:?}"
        );
    }
}

/// A thread's unread follows its newest reply that earns attention however
/// many replies for agents only come after it. Mutation: look the reply up
/// among the thread's newest [`FILL_SCAN`] replies, as before the row kept
/// it → RED (the answer falls out of the window and the thread reads as read).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_thread_unread_survives_a_long_run_of_agents_only_replies() {
    let f = fixture().await;
    f.list().await;
    let root = f.post(&f.other, "a question", 10).await;
    f.reply(&f.me, &root, "my take", 20).await;
    f.reply(&f.other, &root, "an answer", 30).await;
    let quiet = || Tag::parse(["audience", "agents"]).expect("tag");
    for n in 0..(FILL_SCAN as u64 + 8) {
        let status = f.event(&f.other, 9, &format!("status {n}"), 40 + n, vec![quiet()]);
        f.insert(&status, f.channel, Some((&root, false))).await;
    }
    flush().await;
    let row = f.row(&root.id.to_hex()).await;
    assert!(row.unread, "the answer is still unread");
    assert_eq!(f.list().await.totals.expect("totals").thread, 1);
    assert_eq!(preview_text(&row), Some("status 519"));
}

/// Deleting the reply that made a thread unread, under a newer reply for
/// agents only, reaches a client that reads `since` an old marker: it gets
/// the same preview, now read, and the corrected total. Mutation: leave the
/// thread's attention pointer out of the repair probe → RED (the thread is
/// not reported and the client keeps its dot).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_since_reports_a_thread_whose_last_unread_answer_was_deleted() {
    let f = fixture().await;
    f.list().await;
    let root = f.post(&f.me, "my question", 10).await;
    let answer = f.reply(&f.other, &root, "an answer", 20).await;
    let status = f.event(
        &f.other,
        9,
        "agent status",
        30,
        vec![Tag::parse(["audience", "agents"]).expect("tag")],
    );
    f.store(&status, f.channel, Some((&root, false))).await;
    let page = f.list().await;
    assert!(f.row(&root.id.to_hex()).await.unread);
    let marker = page.marker.expect("marker");
    // Both replies are older than the marker's replay window.
    f.age().await;
    f.delete(&answer).await;

    let page = f
        .read(&Query {
            select: Select::Since(marker),
            ..all()
        })
        .await;
    let row = page
        .rows
        .iter()
        .find(|row| row.id == root.id.to_hex())
        .expect("the thread is reported");
    assert!(!row.unread);
    assert_eq!(preview_text(row), Some("agent status"));
    assert_eq!(page.totals.expect("totals").thread, 0);
    // The repair cleared the pointer, so no later read finds it wanting again.
    let pointer: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT attention_id FROM thread_heads WHERE community_id = $1 AND root_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(root.id.as_bytes().as_slice())
    .fetch_one(&f.pool)
    .await
    .expect("read the pointer");
    assert_eq!(pointer, None);
}

/// A thread's attention pointer counts only while its reply is live, even
/// when the freshness check that would clear it cannot run. Mutation: drop
/// the liveness probe from the thread read's unread → RED (the deleted answer
/// still makes the thread unread).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_thread_unread_ignores_a_deleted_reply_when_the_check_stalls() {
    let f = fixture().await;
    f.list().await;
    let root = f.post(&f.me, "my question", 10).await;
    let answer = f.reply(&f.other, &root, "an answer", 20).await;
    let status = f.event(
        &f.other,
        9,
        "agent status",
        30,
        vec![Tag::parse(["audience", "agents"]).expect("tag")],
    );
    f.store(&status, f.channel, Some((&root, false))).await;
    assert!(f.row(&root.id.to_hex()).await.unread);
    // Deleted behind the row's back, as when the deletion's upkeep has not
    // reached it yet.
    sqlx::query("UPDATE events SET deleted_at = now() WHERE community_id = $1 AND id = $2")
        .bind(f.community.as_uuid())
        .bind(answer.id.as_bytes().as_slice())
        .execute(&f.pool)
        .await
        .expect("delete the answer");

    use super::test_hooks::{set_freshness, Freshness, Query};
    set_freshness(f.community, Some(Freshness::Stalls(Query::Threads)));
    let row = f.row(&root.id.to_hex()).await;
    assert!(!row.unread, "a deleted answer still made the thread unread");
    assert_eq!(preview_text(&row), Some("agent status"));
    set_freshness(f.community, None);
}

/// A late write of the newest reply that earns attention, which arrived
/// before the row's newest reply, still moves the row's pointer. Mutation:
/// leave the pointer out of the upsert's change condition → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_late_write_moves_the_attention_pointer_behind_the_newest_reply() {
    let f = fixture().await;
    f.list().await;
    let root = f.post(&f.me, "my question", 10).await;
    // The answer arrives first, but its write is still on its way.
    set_writer_enabled(false);
    let answer = f.event(&f.other, 9, "an answer", 20, vec![]);
    f.insert(&answer, f.channel, Some((&root, false))).await;
    set_writer_enabled(true);
    let status = f.event(
        &f.other,
        9,
        "agent status",
        30,
        vec![Tag::parse(["audience", "agents"]).expect("tag")],
    );
    f.store(&status, f.channel, Some((&root, false))).await;
    let late = super::writer::LateWrite {
        reply: Some((*root.id.as_bytes(), &answer, f.received(&answer).await)),
        ..Default::default()
    };
    super::writer::write_late_for_test(&f.pool, f.community, f.channel, late).await;
    let pointer: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT attention_id FROM thread_heads WHERE community_id = $1 AND root_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(root.id.as_bytes().as_slice())
    .fetch_one(&f.pool)
    .await
    .expect("read the pointer");
    assert_eq!(pointer.as_deref(), Some(answer.id.as_bytes().as_slice()));
}

/// A rebuilt thread row points at the newest reply that earns attention, not
/// at the newest reply. Mutation: drop the attention check from the thread
/// fill → RED (the pointer names the reply for agents only, which arrived
/// after the read position, so the thread is unread again).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_rebuild_points_a_thread_at_the_reply_that_earns_attention() {
    let f = fixture().await;
    f.list().await;
    let root = f.post(&f.me, "my question", 10).await;
    let answer = f.reply(&f.other, &root, "an answer", 20).await;
    let status = f.event(
        &f.other,
        9,
        "agent status",
        30,
        vec![Tag::parse(["audience", "agents"]).expect("tag")],
    );
    f.store(&status, f.channel, Some((&root, false))).await;
    assert_eq!(
        f.mark_through(Some(&root), &answer).await,
        IntentOutcome::Applied
    );
    f.forget().await;
    let row = f.row(&root.id.to_hex()).await;
    assert!(!row.unread, "the rebuilt row follows the answer I read");
    assert_eq!(preview_text(&row), Some("agent status"));
}

/// A thread row written before rows kept an attention pointer (or by a relay
/// that does not yet) still reads unread when its newest reply earns
/// attention, whatever a stale pointer names. Mutation: read only the pointer
/// → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_thread_without_an_attention_pointer_follows_its_newest_reply() {
    let f = fixture().await;
    f.list().await;
    let root = f.post(&f.me, "my question", 10).await;
    f.reply(&f.other, &root, "an answer", 20).await;
    // A read verifies the row, so it is not rebuilt (and given a pointer) by
    // the read below.
    assert!(f.row(&root.id.to_hex()).await.unread);
    sqlx::query(
        "UPDATE thread_heads SET attention_at = NULL, attention_id = NULL, \
            attention_created_at = NULL, attention_pubkey = NULL WHERE community_id = $1",
    )
    .bind(f.community.as_uuid())
    .execute(&f.pool)
    .await
    .expect("clear the pointer");
    assert!(f.row(&root.id.to_hex()).await.unread);
    // A stale pointer (a relay of the previous release moved the newest reply
    // but not the pointer) is overruled by a newest reply that earns attention.
    sqlx::query(
        "UPDATE thread_heads SET attention_at = activity_at - interval '1 minute', \
            attention_id = $2, attention_created_at = $3, attention_pubkey = $4 \
         WHERE community_id = $1",
    )
    .bind(f.community.as_uuid())
    .bind(root.id.as_bytes().as_slice())
    .bind(DateTime::from_timestamp(root.created_at.as_secs() as i64, 0).expect("time"))
    .bind(f.me.public_key().to_bytes().as_slice())
    .execute(&f.pool)
    .await
    .expect("point at an older reply");
    assert!(f.row(&root.id.to_hex()).await.unread);
}

/// A thread row with no attention pointer whose newest reply is for agents
/// only (a row written before the pointer existed) is checked against its
/// replies, not read as read: an unread answer stays unread until it is read,
/// and a quiet reply alone leaves a read thread read. Mutation: drop the
/// no-pointer lookup from the thread read → RED (the unread answer shows as
/// read).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_thread_row_without_a_pointer_is_checked_when_its_newest_reply_is_quiet() {
    let f = fixture().await;
    f.list().await;
    let root = f.post(&f.me, "my question", 10).await;
    let answer = f.reply(&f.other, &root, "an answer", 20).await;
    let status = f.event(
        &f.other,
        9,
        "agent status",
        30,
        vec![Tag::parse(["audience", "agents"]).expect("tag")],
    );
    f.store(&status, f.channel, Some((&root, false))).await;
    // A read verifies the row, so it is not rebuilt (and given a pointer) by
    // the reads below.
    assert!(f.row(&root.id.to_hex()).await.unread);
    sqlx::query(
        "UPDATE thread_heads SET attention_at = NULL, attention_id = NULL, \
            attention_created_at = NULL, attention_pubkey = NULL WHERE community_id = $1",
    )
    .bind(f.community.as_uuid())
    .execute(&f.pool)
    .await
    .expect("clear the pointer");
    let row = f.row(&root.id.to_hex()).await;
    assert!(row.unread, "the answer after the read is still unread");
    assert_eq!(preview_text(&row), Some("agent status"));

    assert_eq!(
        f.mark_through(Some(&root), &answer).await,
        IntentOutcome::Applied
    );
    assert!(
        !f.row(&root.id.to_hex()).await.unread,
        "only the quiet reply follows the answer I read"
    );
}
