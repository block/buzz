//! Ingest: what a stored event contributes to the shared rows and to
//! people's own rows, staged on its transaction and written after commit.

use std::collections::{BTreeMap, BTreeSet};

use buzz_core::{kind::KIND_STREAM_MESSAGE_EDIT, CommunityId};
use chrono::{DateTime, Utc};
use nostr::Event;
use sqlx::{PgConnection, Row as _};
use uuid::Uuid;

use super::{
    attention::is_person_sql,
    model::{COMMIT_SKEW_SECONDS, LATE_ARRIVAL, PREVIEW_CHARS},
};
use crate::{
    observability,
    store::{event::ThreadMetadataParams, personal_read::ELIGIBLE_KINDS},
    CommunityTx, Result,
};

/// How long committed contributions coalesce before they are written.
const WRITE_INTERVAL: std::time::Duration = std::time::Duration::from_millis(25);
/// How long a background write waits for a row a reader is rebuilding.
const WRITE_LOCK_TIMEOUT: &str = "250ms";
/// Times a failed write is tried before shared rows are left to the next read.
const WRITE_ATTEMPTS: u8 = 8;
/// Bound on one background write transaction.
const WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
/// The server's bound on one statement of a write, inside [`WRITE_TIMEOUT`],
/// so a slow statement fails on its own and leaves no work behind.
const WRITE_STATEMENT_TIMEOUT: &str = "4s";
/// Channels written per transaction, so one slow channel or a held row
/// costs its own chunk, not the community's whole batch.
const WRITE_CHUNK: usize = 64;
/// Most time one community's round spends starting chunks. Chunks not
/// started by then wait for the next round without spending an attempt. A
/// second chunk that times out ends its community's round the same way, so
/// a community whose writes hang holds the writer for two [`WRITE_TIMEOUT`]s
/// a round rather than the whole round, plus marking its rows for rebuild
/// once their attempts run out.
const COMMUNITY_ROUND: std::time::Duration = std::time::Duration::from_secs(20);
/// Most channels held in memory between writes. Past it, contributions are
/// dropped and counted, and reads rebuild the shared rows.
const PENDING_CHANNELS: usize = 8192;
/// Most edits, threads, people and parents staged for one channel between
/// writes.
const MAX_STAGED_EDITS: usize = 32;
const MAX_STAGED_THREADS: usize = 256;
const MAX_STAGED_PEOPLE: usize = 1024;
/// Most distinct authors held per channel or thread between writes, so a burst
/// of agents after a person in one 25 ms window never drops the person
/// candidate before SQL checks `users.agent_owner_pubkey`. Past it, the row is
/// marked unverified (`seen_at = NULL`) so the next read rebuilds it.
const MAX_STAGED_AUTHORS: usize = 16;
/// Most people one message pulls into its thread by tagging them.
const MAX_TAGGED: usize = 64;
/// Most thread rows one community's round marks unverified. Past it, a
/// dropped reply's thread row waits for the thread's next reply.
const MAX_DISTRUSTED_ROOTS: usize = 65_536;

/// Shared-row contributions dropped: a bound was hit or every attempt failed.
/// The next read that checks the row rebuilds it.
const SHARED_DROPPED: &str = "buzz_db_activity_write_failures_total";
/// Writes of people's own rows dropped: an author's read position, or a
/// person's part in a thread. Nothing rebuilds these, so this is the count of
/// threads that may be missing from someone's list until their next reply.
const PEOPLE_DROPPED: &str = "buzz_db_activity_people_writes_dropped_total";
/// Channels whose contributions were still in memory when the shutdown flush
/// ran out of time.
const UNWRITTEN_AT_SHUTDOWN: &str = "buzz_db_activity_unwritten_at_shutdown_total";

type Id = [u8; 32];
/// `(person, thread root)`; no root is the conversation.
type PersonScope = (Id, Option<Id>);

/// One stored message, as a shared row keeps it.
#[derive(Debug, Clone)]
pub(super) struct Message {
    pub(super) id: Id,
    pub(super) created_at: DateTime<Utc>,
    pub(super) received_at: DateTime<Utc>,
    pub(super) pubkey: Id,
    pub(super) text: String,
}

impl Message {
    /// Later arrival wins; of two with the same arrival, the lower id.
    fn newer_than(&self, other: &Message) -> bool {
        self.received_at > other.received_at
            || (self.received_at == other.received_at && self.id < other.id)
    }
}

fn keep_newer(slot: &mut Option<Message>, message: Message) {
    if slot.as_ref().is_none_or(|mine| message.newer_than(mine)) {
        *slot = Some(message);
    }
}

/// Parallel arrays of distinct-author candidates for [`live_person_sql`].
struct CandidateBatch {
    ids: Vec<Vec<u8>>,
    created_ats: Vec<DateTime<Utc>>,
    received_ats: Vec<DateTime<Utc>>,
    pubkeys: Vec<Vec<u8>>,
}

/// A row's newest message, the newest by anyone other than its author, and
/// one newest candidate per distinct author in this batch (capped at
/// [`MAX_STAGED_AUTHORS`]) so SQL can pick the newest live person message.
/// Messages can be added in any order.
#[derive(Debug, Default)]
struct Newest {
    head: Option<Message>,
    other: Option<Message>,
    authors: BTreeMap<Id, Message>,
    overflowed: bool,
}

impl Newest {
    fn add(&mut self, message: Message) {
        if let Some(slot) = self.authors.get_mut(&message.pubkey) {
            if message.newer_than(slot) {
                *slot = message.clone();
            }
        } else if self.authors.len() < MAX_STAGED_AUTHORS {
            self.authors.insert(message.pubkey, message.clone());
        } else {
            metrics::counter!(SHARED_DROPPED).increment(1);
            self.overflowed = true;
        }
        let Some(head) = &self.head else {
            self.head = Some(message);
            return;
        };
        let same_author = message.pubkey == head.pubkey;
        if message.newer_than(head) {
            let head = self.head.replace(message);
            if !same_author {
                self.other = head;
            }
        } else if !same_author {
            keep_newer(&mut self.other, message);
        }
    }

    fn merge(&mut self, newer: Newest) {
        self.overflowed |= newer.overflowed;
        let other = newer
            .other
            .filter(|m| !newer.authors.contains_key(&m.pubkey));
        let head = newer
            .head
            .filter(|m| !newer.authors.contains_key(&m.pubkey));
        for message in newer.authors.into_values().chain(other).chain(head) {
            self.add(message);
        }
    }

    /// Parallel arrays of distinct-author candidates for [`live_person_sql`].
    fn candidates(&self) -> CandidateBatch {
        let len = self.authors.len();
        let mut ids = Vec::with_capacity(len);
        let mut created_ats = Vec::with_capacity(len);
        let mut received_ats = Vec::with_capacity(len);
        let mut pubkeys = Vec::with_capacity(len);
        for message in self.authors.values() {
            ids.push(message.id.to_vec());
            created_ats.push(message.created_at);
            received_ats.push(message.received_at);
            pubkeys.push(message.pubkey.to_vec());
        }
        CandidateBatch {
            ids,
            created_ats,
            received_ats,
            pubkeys,
        }
    }

    /// Bind the two candidates for LIVE_PAIR after the community and row key.
    fn bind_pair<'q>(
        &'q self,
        mut query: sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments>,
    ) -> sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments> {
        for message in [self.head.as_ref(), self.other.as_ref()] {
            query = query
                .bind(message.map(|m| m.id.as_slice()))
                .bind(message.map(|m| m.created_at))
                .bind(message.map(|m| m.received_at))
                .bind(message.map(|m| m.pubkey.as_slice()))
                .bind(message.map(|m| m.text.as_str()));
        }
        query
    }
}

fn keep_later(slot: &mut Option<DateTime<Utc>>, at: DateTime<Utc>) {
    if slot.is_none_or(|mine| at > mine) {
        *slot = Some(at);
    }
}

#[derive(Debug)]
struct StagedEdit {
    target: Id,
    id: Id,
    at: DateTime<Utc>,
    text: String,
}

#[derive(Debug, Default)]
struct StagedThread {
    /// Author time of the newest reply of any kind.
    seen: Option<DateTime<Utc>>,
    newest: Newest,
}

/// What one transaction contributes to one channel's rows.
#[derive(Debug, Default)]
pub(crate) struct Staged {
    /// Failed writes of this entry so far.
    attempts: u8,
    /// Author time of the newest channel event of any kind.
    seen: Option<DateTime<Utc>>,
    /// Newest top-level messages.
    head: Newest,
    /// Edits of a possible head.
    edits: Vec<StagedEdit>,
    /// Newest reply per thread root.
    threads: BTreeMap<Id, StagedThread>,
    /// People's own rows, by `(person, thread root)`; no root is the
    /// conversation. The value is the read position a post moves the author
    /// to; `None` only marks the person as part of the thread.
    people: BTreeMap<PersonScope, Option<(DateTime<Utc>, Id)>>,
    /// `(thread root, parent id, parent author time)`: the parent's author is
    /// part of the thread.
    parents: BTreeSet<(Id, Id, DateTime<Utc>)>,
    /// An edit was dropped at the bound. `seen` still covers it, and a read's
    /// probe looks only for new messages, so the write marks the channel's row
    /// unverified and the next read rebuilds it, edit included.
    distrust: bool,
}

fn preview_text(content: &str) -> String {
    content.chars().take(PREVIEW_CHARS).collect()
}

fn id32(bytes: &[u8]) -> Option<Id> {
    bytes.try_into().ok()
}

/// The first valid 64-hex `e` tag in signed order, as the edit lookup uses.
fn edit_target(event: &Event) -> Option<Id> {
    event.tags.iter().find_map(|tag| {
        let parts = tag.as_slice();
        if parts.first().map(String::as_str) != Some("e") {
            return None;
        }
        id32(&hex::decode(parts.get(1)?).ok()?)
    })
}

/// People the event tags, as the mention index reads them.
fn tagged(event: &Event) -> impl Iterator<Item = Id> + '_ {
    event.tags.iter().filter_map(move |tag| {
        let parts = tag.as_slice();
        if parts.first().map(String::as_str) != Some("p")
            || buzz_core::filter::is_workflow_owner_attribution(event, tag)
        {
            return None;
        }
        id32(&hex::decode(parts.get(1)?).ok()?)
    })
}

/// Record that a just-inserted event of any kind belongs to `channel`, so the
/// channel's row accounts for it. Every channel event insert calls this
/// through `after_admitted_insert`.
pub(crate) fn seen(tx: &mut CommunityTx, created_at: DateTime<Utc>, channel_id: Option<Uuid>) {
    let Some(channel) = channel_id.filter(|_| writer_enabled()) else {
        return;
    };
    keep_later(&mut tx.channel_activity(channel).seen, created_at);
}

/// Record a just-inserted event for its channel's rows. Call only when the
/// INSERT affected a row. `thread` is the event's thread metadata. A message
/// is top-level under the channel window's rule: no metadata, depth 0, or a
/// depth-1 reply broadcast to the channel.
pub(crate) fn stage(
    tx: &mut CommunityTx,
    event: &Event,
    created_at: DateTime<Utc>,
    received_at: DateTime<Utc>,
    channel_id: Option<Uuid>,
    thread: Option<&ThreadMetadataParams<'_>>,
) {
    let id = *event.id.as_bytes();
    let reply = thread.filter(|meta| meta.depth >= 1);
    let root = reply
        .and_then(|meta| meta.root_event_id)
        .and_then(id32)
        .filter(|root| *root != id);
    tx.record_arrival(crate::runtime::Arrival {
        event_id: id,
        received_at,
        root,
    });
    let Some(channel) = channel_id.filter(|_| writer_enabled()) else {
        return;
    };
    let kind = u32::from(event.kind.as_u16());
    let staged = tx.channel_activity(channel);
    if let Some(root) = root {
        staged.seen(root, created_at);
    }
    if kind == KIND_STREAM_MESSAGE_EDIT {
        if let Some(target) = edit_target(event) {
            staged.edit(StagedEdit {
                target,
                id,
                at: created_at,
                text: preview_text(&event.content),
            });
        }
        return;
    }
    if !ELIGIBLE_KINDS.contains(&(kind as i32)) {
        return;
    }
    let author = event.pubkey.to_bytes();
    let message = Message {
        id,
        created_at,
        received_at,
        pubkey: author,
        text: preview_text(&event.content),
    };
    let top_level =
        thread.is_none_or(|meta| meta.depth == 0 || (meta.depth == 1 && meta.broadcast));
    let earns = buzz_core::attention::earns_attention(event);
    // A message that earns no attention is never a conversation's or a
    // thread's preview.
    if top_level && earns {
        staged.head.add(message.clone());
    }
    if let Some(thread) = root
        .filter(|_| earns)
        .and_then(|root| staged.threads.get_mut(&root))
    {
        thread.newest.add(message);
    }

    // The author has read their own message, unless the relay sent it for
    // them ([`released`]). A broadcast reply sits in both the thread and the
    // channel timeline.
    let mut scopes = vec![root];
    if root.is_some() && top_level {
        scopes.push(None);
    }
    for scope in scopes {
        staged.engage((author, scope), Some((received_at, id)));
    }
    // Nor does it pull anyone else into its thread, by a tag or by answering
    // them: that would list the thread for them, unread for earlier replies.
    let Some(root) = root.filter(|_| earns) else {
        return;
    };
    for person in tagged(event).filter(|p| *p != author).take(MAX_TAGGED) {
        staged.engage((person, Some(root)), None);
    }
    if let Some((parent, at)) =
        reply.and_then(|meta| Some((id32(meta.parent_event_id?)?, meta.parent_event_created_at?)))
    {
        staged.parent((root, parent, at));
    }
}

/// The message stored on `tx` is one the relay sent for `author` at the time
/// they scheduled. They may be away and not have read what came before it, so
/// their read position stays where it is. They still become part of its thread,
/// as with any message of theirs.
pub(crate) fn released(tx: &mut CommunityTx, author: &[u8]) {
    for staged in tx.staged_activity() {
        staged.people.retain(|(person, root), read| {
            if person.as_slice() != author {
                return true;
            }
            *read = None;
            root.is_some()
        });
    }
}

impl Staged {
    /// A message of the thread arrived, created at `at`.
    fn seen(&mut self, root: Id, at: DateTime<Utc>) {
        if self.threads.len() < MAX_STAGED_THREADS || self.threads.contains_key(&root) {
            keep_later(&mut self.threads.entry(root).or_default().seen, at);
        } else {
            metrics::counter!(SHARED_DROPPED).increment(1);
        }
    }

    /// An edit to apply after the channel's messages. Past the bound, the
    /// channel's rows are left for the next read to rebuild.
    fn edit(&mut self, edit: StagedEdit) {
        if self.edits.len() < MAX_STAGED_EDITS {
            self.edits.push(edit);
        } else {
            metrics::counter!(SHARED_DROPPED).increment(1);
            self.distrust = true;
        }
    }

    fn engage(&mut self, key: (Id, Option<Id>), read: Option<(DateTime<Utc>, Id)>) {
        if self.people.len() >= MAX_STAGED_PEOPLE && !self.people.contains_key(&key) {
            metrics::counter!(PEOPLE_DROPPED).increment(1);
            return;
        }
        let slot = self.people.entry(key).or_default();
        if let Some(read) = read {
            if slot.is_none_or(|mine| read.0 > mine.0) {
                *slot = Some(read);
            }
        }
    }

    fn parent(&mut self, parent: (Id, Id, DateTime<Utc>)) {
        if self.parents.len() < MAX_STAGED_PEOPLE || self.parents.contains(&parent) {
            self.parents.insert(parent);
        } else {
            metrics::counter!(PEOPLE_DROPPED).increment(1);
        }
    }

    fn has_people(&self) -> bool {
        !self.people.is_empty() || !self.parents.is_empty()
    }

    /// Fold a later transaction's contribution into this one, newer wins.
    fn merge(&mut self, other: Staged) {
        self.head.merge(other.head);
        if let Some(at) = other.seen {
            keep_later(&mut self.seen, at);
        }
        self.attempts = self.attempts.max(other.attempts);
        self.distrust |= other.distrust;
        // Only the latest edit of a message matters, so a stream of edits to
        // one message stays one entry.
        for edit in other.edits {
            let same = self
                .edits
                .iter()
                .position(|mine| mine.target == edit.target);
            match same {
                Some(index) => {
                    let mine = &mut self.edits[index];
                    if (edit.at, &edit.id) > (mine.at, &mine.id) {
                        *mine = edit;
                    }
                }
                None if self.edits.len() < MAX_STAGED_EDITS => self.edits.push(edit),
                None => {
                    metrics::counter!(SHARED_DROPPED).increment(1);
                    self.distrust = true;
                }
            }
        }
        for (root, thread) in other.threads {
            if self.threads.len() >= MAX_STAGED_THREADS && !self.threads.contains_key(&root) {
                metrics::counter!(SHARED_DROPPED).increment(1);
                continue;
            }
            let mine = self.threads.entry(root).or_default();
            if let Some(at) = thread.seen {
                keep_later(&mut mine.seen, at);
            }
            mine.newest.merge(thread.newest);
        }
        for (key, read) in other.people {
            self.engage(key, read);
        }
        for parent in other.parents {
            self.parent(parent);
        }
    }
}

/// Rows whose contributions were dropped, to mark unverified: the channels'
/// rows, and the rows of the threads those contributions touched.
#[derive(Default)]
struct Distrust {
    channels: BTreeSet<Uuid>,
    roots: BTreeSet<Id>,
}

impl Distrust {
    fn add(&mut self, channel: Uuid, staged: &Staged) {
        self.channels.insert(channel);
        for root in staged.threads.keys() {
            if self.roots.len() >= MAX_DISTRUSTED_ROOTS {
                break;
            }
            self.roots.insert(*root);
        }
    }
}

/// Committed contributions not yet written, per community.
#[derive(Default)]
struct Pending {
    communities: BTreeMap<Uuid, (sqlx::PgPool, BTreeMap<Uuid, Staged>)>,
    /// Dropped contributions, per community: each round marks one
    /// community's rows in one statement per table, however many drops.
    distrust: BTreeMap<Uuid, (sqlx::PgPool, Distrust)>,
    channels: usize,
    /// Count of hand-offs accepted so far.
    submitted: u64,
    /// Whether a drain task is running.
    draining: bool,
}

struct Writer {
    pending: std::sync::Mutex<Pending>,
    /// The `submitted` count that has been written or given up on, with
    /// nothing of it left to retry.
    applied: tokio::sync::watch::Sender<u64>,
}

fn writer() -> &'static Writer {
    static WRITER: std::sync::OnceLock<Writer> = std::sync::OnceLock::new();
    WRITER.get_or_init(|| Writer {
        pending: std::sync::Mutex::new(Pending::default()),
        applied: tokio::sync::watch::channel(0).0,
    })
}

fn lock_pending(writer: &Writer) -> std::sync::MutexGuard<'_, Pending> {
    // The map is consistent at every unlock, so a poisoned lock is usable.
    writer
        .pending
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Clears `draining` even when the runtime drops the drain task mid-write.
struct Draining;

impl Drop for Draining {
    fn drop(&mut self) {
        lock_pending(writer()).draining = false;
    }
}

/// Whether ingest stages and hands work to the background writer. Off by
/// default, so a process that never turns it on (`buzz-admin`, a tool, a test)
/// writes no activity rows; the relay turns it on at startup while `/buzz/v1`
/// is on.
static WRITER_ENABLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn writer_enabled() -> bool {
    WRITER_ENABLED.load(std::sync::atomic::Ordering::Relaxed)
}

/// Turn the background activity writer on or off for this process.
///
/// Off, committed messages leave the shared and personal rows alone and the
/// writer takes no serving-pool connections. A read rebuilds the shared rows.
/// Nothing rebuilds the personal ones (authors' read positions, who is part of
/// a thread), so turning the API on later is the same as starting from tables
/// created empty: run the backfill, which restores 30 days of them, and
/// `warm_activity` first. Call it once, before serving.
pub fn set_writer_enabled(enabled: bool) {
    WRITER_ENABLED.store(enabled, std::sync::atomic::Ordering::Relaxed);
}

/// Hand a committed transaction's contributions to the background writer.
///
/// Never waits and never fails the caller: the message is already committed.
/// Contributions to one channel coalesce in memory, and a short-lived task
/// writes them a moment later in its own admitted transactions. So a busy
/// channel costs one write per interval per relay process, and no message
/// transaction ever holds or waits for a shared row. A shared row lost here
/// (a failure, the bound, a process exit) is rebuilt by the next read. With
/// the writer off ([`set_writer_enabled`]) the contributions are dropped.
pub(crate) fn submit(pool: &sqlx::PgPool, community: CommunityId, staged: BTreeMap<Uuid, Staged>) {
    if !writer_enabled() {
        return;
    }
    let writer = writer();
    let mut pending = lock_pending(writer);
    pending.submitted += 1;
    enqueue(&mut pending, pool, *community.as_uuid(), staged);
    if !pending.draining {
        // `commit` is async, so a runtime is always present here. The guard
        // is made now, so a task dropped before its first poll still clears
        // the flag.
        pending.draining = true;
        tokio::spawn(drain(Draining));
    }
}

fn enqueue(
    pending: &mut Pending,
    pool: &sqlx::PgPool,
    community: Uuid,
    staged: BTreeMap<Uuid, Staged>,
) {
    let (mut dropped, mut people_dropped) = (0u64, 0u64);
    for (channel, staged) in staged {
        let total = pending.channels;
        let (_, channels) = pending
            .communities
            .entry(community)
            .or_insert_with(|| (pool.clone(), BTreeMap::new()));
        match channels.entry(channel) {
            std::collections::btree_map::Entry::Occupied(mut row) => row.get_mut().merge(staged),
            std::collections::btree_map::Entry::Vacant(row) if total < PENDING_CHANNELS => {
                row.insert(staged);
                pending.channels += 1;
            }
            std::collections::btree_map::Entry::Vacant(_) => {
                // Its rows no longer follow the event log: the next read of
                // each rebuilds it.
                dropped += 1;
                people_dropped += u64::from(staged.has_people());
                pending
                    .distrust
                    .entry(community)
                    .or_insert_with(|| (pool.clone(), Distrust::default()))
                    .1
                    .add(channel, &staged);
            }
        }
    }
    if dropped > 0 {
        metrics::counter!(SHARED_DROPPED).increment(dropped);
    }
    if people_dropped > 0 {
        metrics::counter!(PEOPLE_DROPPED).increment(people_dropped);
    }
}

async fn drain(draining: Draining) {
    let writer = writer();
    loop {
        tokio::time::sleep(WRITE_INTERVAL).await;
        let (communities, mut distrusts, submitted) = {
            let mut pending = lock_pending(writer);
            if pending.communities.is_empty() && pending.distrust.is_empty() {
                // Checked under the lock `submit` takes: nothing is stranded,
                // and nothing is in flight, so every hand-off is done.
                writer.applied.send_replace(pending.submitted);
                pending.draining = false;
                std::mem::forget(draining);
                return;
            }
            pending.channels = 0;
            (
                std::mem::take(&mut pending.communities),
                std::mem::take(&mut pending.distrust),
                pending.submitted,
            )
        };
        // Whether any of this round's work went back on the queue.
        let mut requeued = false;
        for (community_id, (pool, mut channels)) in communities {
            let community = CommunityId::from_uuid(community_id);
            let again = write_round(&pool, community, &mut channels, &mut distrusts).await;
            requeued |= !again.is_empty();
            enqueue(&mut lock_pending(writer), &pool, community_id, again);
        }
        distrust_all(distrusts).await;
        // Hand-offs are done only once no part of them waits for a retry. A
        // later round that takes the retry off the queue reports them, after
        // its own write, so a flush never sees one in flight as finished.
        if !requeued {
            writer.applied.send_replace(submitted);
        }
    }
}

/// Writes one community's channels and returns those to try again next
/// interval, merged then with whatever arrived since, so a later write cannot
/// move `seen_at` past a missed message. After the last attempt a channel's
/// rows are marked for the next read to rebuild.
async fn write_round(
    pool: &sqlx::PgPool,
    community: CommunityId,
    channels: &mut BTreeMap<Uuid, Staged>,
    distrusts: &mut BTreeMap<Uuid, (sqlx::PgPool, Distrust)>,
) -> BTreeMap<Uuid, Staged> {
    let (failed, deferred) = write_community(pool, community, channels).await;
    let mut again: BTreeMap<Uuid, Staged> = deferred
        .into_iter()
        .filter_map(|channel| channels.remove(&channel).map(|staged| (channel, staged)))
        .collect();
    for (channel, people_unwritten) in failed {
        let Some(mut staged) = channels.remove(&channel) else {
            continue;
        };
        staged.attempts += 1;
        if !people_unwritten {
            // They landed. Writing them again could undo what the person did
            // since, such as "mark unread from here".
            staged.people.clear();
            staged.parents.clear();
        }
        if staged.attempts < WRITE_ATTEMPTS {
            again.insert(channel, staged);
            continue;
        }
        metrics::counter!(SHARED_DROPPED).increment(1);
        if people_unwritten && staged.has_people() {
            metrics::counter!(PEOPLE_DROPPED).increment(1);
        }
        distrusts
            .entry(*community.as_uuid())
            .or_insert_with(|| (pool.clone(), Distrust::default()))
            .1
            .add(channel, &staged);
    }
    again
}

/// Marks the rows of the given-up channels for the next read to rebuild.
async fn distrust_all(distrusts: BTreeMap<Uuid, (sqlx::PgPool, Distrust)>) {
    for (community_id, (pool, rows)) in distrusts {
        let community = CommunityId::from_uuid(community_id);
        if let Err(error) = distrust(pool, community, rows).await {
            tracing::warn!(error_kind = %error.kind(), %community, "activity rows not marked unverified");
        }
    }
}

/// Wait, for at most `timeout`, until every hand-off this process has accepted
/// is written or given up on. Returns whether it all was.
///
/// A relay calls this once it has stopped serving, so a restart does not lose
/// the contributions of its last moments. Those still unwritten at the timeout
/// are counted and left to the next read's rebuild.
pub async fn flush_pending(timeout: std::time::Duration) -> bool {
    let writer = writer();
    let target = lock_pending(writer).submitted;
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let (idle, waiting) = {
            let pending = lock_pending(writer);
            (
                pending.communities.is_empty() && pending.distrust.is_empty(),
                pending.channels,
            )
        };
        if idle && *writer.applied.borrow() >= target {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            // A write in flight has left the map; count it as one.
            metrics::counter!(UNWRITTEN_AT_SHUTDOWN).increment(waiting.max(1) as u64);
            return false;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

/// [`flush_pending`] for tests, so one observes the writer rather than a
/// read's repair.
#[cfg(test)]
pub(crate) async fn flush() {
    flush_pending(std::time::Duration::from_secs(10)).await;
}

/// A write the writer applies after the fact: another relay's head, an edit
/// of it, or a thread's newest reply, still queued or retrying after a later
/// write or an erasure. Each message comes with its arrival time.
#[cfg(test)]
#[derive(Default)]
pub(super) struct LateWrite<'a> {
    pub(super) head: Option<(&'a Event, DateTime<Utc>)>,
    /// Coalesced alternate for both the channel and thread.
    pub(super) other: Option<(&'a Event, DateTime<Utc>)>,
    /// The edit and the message it edits.
    pub(super) edit: Option<(&'a Event, Id)>,
    /// The thread root and its newest reply.
    pub(super) reply: Option<(Id, &'a Event, DateTime<Utc>)>,
}

/// Apply a [`LateWrite`] to one channel's rows as the writer does.
#[cfg(test)]
pub(super) async fn write_late_for_test(
    pool: &sqlx::PgPool,
    community: CommunityId,
    channel: Uuid,
    late: LateWrite<'_>,
) {
    let at = |event: &Event| {
        DateTime::from_timestamp(event.created_at.as_secs() as i64, 0).expect("timestamp")
    };
    let message = |event: &Event, received_at| Message {
        id: *event.id.as_bytes(),
        created_at: at(event),
        received_at,
        pubkey: event.pubkey.to_bytes(),
        text: preview_text(&event.content),
    };
    let pair = |head: Option<(&Event, DateTime<Utc>)>, other: Option<(&Event, DateTime<Utc>)>| {
        let mut newest = Newest::default();
        if let Some((event, received)) = other {
            newest.add(message(event, received));
        }
        if let Some((event, received)) = head {
            newest.add(message(event, received));
        }
        newest
    };
    let staged = Staged {
        head: pair(late.head, late.other),
        edits: late
            .edit
            .map(|(edit, target)| StagedEdit {
                target,
                id: *edit.id.as_bytes(),
                at: at(edit),
                text: preview_text(&edit.content),
            })
            .into_iter()
            .collect(),
        threads: late
            .reply
            .map(|(root, reply, received)| {
                let newest = pair(Some((reply, received)), late.other);
                (root, StagedThread { seen: None, newest })
            })
            .into_iter()
            .collect(),
        ..Staged::default()
    };
    let mut conn = pool.acquire().await.expect("acquire connection");
    apply_one(&mut conn, community, channel, &staged)
        .await
        .expect("write late");
}

/// Coalesce a slice of `(event, received_at)` channel contributions into one
/// `Staged` batch (via [`Newest::merge`]) and apply them in a single writer
/// call, without racing the background flush timer.
#[cfg(test)]
pub(super) async fn write_coalesced_for_test(
    pool: &sqlx::PgPool,
    community: CommunityId,
    channel: Uuid,
    messages: &[(&Event, DateTime<Utc>)],
) {
    let mut staged = Staged::default();
    for &(event, received_at) in messages {
        let created_at =
            DateTime::from_timestamp(event.created_at.as_secs() as i64, 0).expect("timestamp");
        let mut single = Newest::default();
        single.add(Message {
            id: *event.id.as_bytes(),
            created_at,
            received_at,
            pubkey: event.pubkey.to_bytes(),
            text: preview_text(&event.content),
        });
        staged.head.merge(single);
        keep_later(&mut staged.seen, created_at);
    }
    let mut conn = pool.acquire().await.expect("acquire connection");
    apply_one(&mut conn, community, channel, &staged)
        .await
        .expect("write coalesced");
}

/// Write a coalesced contribution whose last edit, `edit` of `target`, came
/// after the staged edits were full and was dropped, as the writer does: the
/// channel's `seen` still moves past it.
#[cfg(test)]
pub(super) async fn drop_an_edit_for_test(
    pool: &sqlx::PgPool,
    community: CommunityId,
    channel: Uuid,
    edit: &Event,
    target: Id,
) {
    let at = DateTime::from_timestamp(edit.created_at.as_secs() as i64, 0).expect("timestamp");
    let mut staged = Staged {
        edits: (0..MAX_STAGED_EDITS)
            .map(|i| StagedEdit {
                target: [i as u8 + 1; 32],
                id: [i as u8 + 1; 32],
                at,
                text: String::new(),
            })
            .collect(),
        ..Staged::default()
    };
    // The edit's own transaction recorded it as seen, so `seen_at` covers it.
    staged.merge(Staged {
        seen: Some(at),
        edits: vec![StagedEdit {
            target,
            id: *edit.id.as_bytes(),
            at,
            text: preview_text(&edit.content),
        }],
        ..Staged::default()
    });
    let mut conn = pool.acquire().await.expect("acquire connection");
    apply_one(&mut conn, community, channel, &staged)
        .await
        .expect("write the rest");
}

/// The writer's two transactions for one channel, a batch with a head and a
/// thread reply and then the distrust that follows a failed batch, for the
/// admission test. Returns each one's result.
#[cfg(test)]
pub(super) async fn admitted_writes_for_test(
    pool: &sqlx::PgPool,
    community: CommunityId,
    channel: Uuid,
    head: &nostr::Event,
    reply: &nostr::Event,
    root: Id,
) -> (Result<Vec<(Uuid, bool)>>, Result<()>) {
    let message = |event: &nostr::Event| Message {
        id: *event.id.as_bytes(),
        created_at: DateTime::from_timestamp(event.created_at.as_secs() as i64, 0)
            .expect("timestamp"),
        received_at: Utc::now(),
        pubkey: event.pubkey.to_bytes(),
        text: preview_text(&event.content),
    };
    let mut head_newest = Newest::default();
    head_newest.add(message(head));
    let mut reply_newest = Newest::default();
    reply_newest.add(message(reply));
    let staged = Staged {
        head: head_newest,
        threads: BTreeMap::from([(
            root,
            StagedThread {
                seen: None,
                newest: reply_newest,
            },
        )]),
        ..Staged::default()
    };
    let distrusted_rows = {
        let mut rows = Distrust::default();
        rows.add(channel, &staged);
        rows
    };
    let written = write(pool, community, &[(&channel, &staged)]).await;
    let distrusted = distrust(pool.clone(), community, distrusted_rows).await;
    (written, distrusted)
}

/// Write one community's batch, [`WRITE_CHUNK`] channels per transaction in
/// channel order. Returns the channels whose rows were not written, each
/// with whether its people's rows are among them, and the channels of chunks
/// not started: those past [`COMMUNITY_ROUND`], and every chunk after a
/// second one that timed out.
async fn write_community(
    pool: &sqlx::PgPool,
    community: CommunityId,
    channels: &BTreeMap<Uuid, Staged>,
) -> (Vec<(Uuid, bool)>, Vec<Uuid>) {
    let entries: Vec<(&Uuid, &Staged)> = channels.iter().collect();
    write_chunks(community, &entries, |chunk| write(pool, community, chunk)).await
}

/// [`write_community`]'s loop, with how a chunk is written passed in.
///
/// One chunk can time out on rows readers hold, each waiting out the lock
/// timeout, while the community's other chunks are fine. A second one that
/// times out means its transactions themselves are stuck, and its later
/// chunks would wait the same way.
async fn write_chunks<'a, W, F>(
    community: CommunityId,
    entries: &'a [(&'a Uuid, &'a Staged)],
    mut write_chunk: W,
) -> (Vec<(Uuid, bool)>, Vec<Uuid>)
where
    W: FnMut(&'a [(&'a Uuid, &'a Staged)]) -> F,
    F: std::future::Future<Output = Result<Vec<(Uuid, bool)>>>,
{
    let deadline = tokio::time::Instant::now() + COMMUNITY_ROUND;
    let (mut failed, mut deferred) = (Vec::new(), Vec::new());
    let mut timeouts = 0;
    for chunk in entries.chunks(WRITE_CHUNK) {
        if timeouts >= 2 || tokio::time::Instant::now() >= deadline {
            deferred.extend(chunk.iter().map(|(channel, _)| **channel));
            continue;
        }
        let all = || chunk.iter().map(|(channel, _)| (**channel, true));
        match tokio::time::timeout(WRITE_TIMEOUT, write_chunk(chunk)).await {
            Ok(Ok(chunk_failed)) => failed.extend(chunk_failed),
            Ok(Err(error)) => {
                tracing::warn!(error_kind = %error.kind(), %community, "activity rows not written");
                failed.extend(all());
            }
            Err(_) => {
                tracing::warn!(%community, "activity rows not written: timed out");
                failed.extend(all());
                timeouts += 1;
            }
        }
    }
    (failed, deferred)
}

/// Write one chunk of a community's batch in one transaction. Returns the
/// channels whose rows were not written, each with whether its people's rows
/// are among them.
async fn write(
    pool: &sqlx::PgPool,
    community: CommunityId,
    channels: &[(&Uuid, &Staged)],
) -> Result<Vec<(Uuid, bool)>> {
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community,
        observability::WriterOperation::EventWrite,
    )
    .await?;
    // A reader rebuilding a row holds it; do not queue the batch behind it.
    // scope-lint: manual: SET LOCAL timeouts from constants; touches no table
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "SET LOCAL lock_timeout = '{WRITE_LOCK_TIMEOUT}'; \
         SET LOCAL statement_timeout = '{WRITE_STATEMENT_TIMEOUT}'"
    )))
    .execute(tx.conn())
    .await?;
    let failed = apply_staged(tx.conn(), community, channels).await?;
    tx.commit().await?;
    Ok(failed)
}

/// Write every staged channel in sorted order, so two writers touching the
/// same channels cannot deadlock. Each runs in its own savepoint: a failure,
/// a cancelled statement included, is rolled back and returned, and the
/// others still land.
async fn apply_staged(
    conn: &mut PgConnection,
    community: CommunityId,
    staged: &[(&Uuid, &Staged)],
) -> Result<Vec<(Uuid, bool)>> {
    let mut failed = Vec::new();
    for &(&channel, staged) in staged {
        // People's own rows first and on their own: nothing rebuilds them,
        // so a shared row held by a reader's rebuild must not cost them.
        let (mut ok, mut people_unwritten) = (true, false);
        for people in [true, false] {
            sqlx::query("SAVEPOINT activity_rows")
                .execute(&mut *conn)
                .await?;
            let applied = if people {
                apply_people(conn, community, channel, staged).await
            } else {
                apply_one(conn, community, channel, staged).await
            };
            if let Err(error) = &applied {
                sqlx::query("ROLLBACK TO SAVEPOINT activity_rows")
                    .execute(&mut *conn)
                    .await?;
                tracing::warn!(error_kind = %error.kind(), channel_id = %channel, people, "activity row update failed");
                ok = false;
                people_unwritten |= people;
            }
            sqlx::query("RELEASE SAVEPOINT activity_rows")
                .execute(&mut *conn)
                .await?;
        }
        if !ok {
            failed.push((channel, people_unwritten));
        }
    }
    Ok(failed)
}

/// Mark rows this process gave up writing as unverified, so the next read
/// rebuilds them even after a later write lands. `updated_at` moves too, so a
/// `since` read that looks up only changed rows finds them. Every row is
/// found by its primary key. Waits longer for the rows than a write does; if
/// it also fails, the rows wait for the next message.
async fn distrust(pool: sqlx::PgPool, community: CommunityId, rows: Distrust) -> Result<()> {
    #[cfg(test)]
    DISTRUSTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let channels: Vec<Uuid> = rows.channels.into_iter().collect();
    let roots: Vec<Vec<u8>> = rows.roots.iter().map(|root| root.to_vec()).collect();
    let mut tx = crate::begin_community_write_transaction(
        &pool,
        community,
        observability::WriterOperation::EventWrite,
    )
    .await?;
    sqlx::raw_sql("SET LOCAL lock_timeout = '5000ms'; SET LOCAL statement_timeout = '10000ms'")
        .execute(tx.conn())
        .await?;
    sqlx::query(
        "UPDATE channel_heads SET seen_at = NULL, person_checked_at = NULL, \
            updated_at = clock_timestamp() \
         WHERE community_id = $1 AND channel_id = ANY($2) AND seen_at IS NOT NULL",
    )
    .bind(community.as_uuid())
    .bind(&channels)
    .execute(tx.conn())
    .await?;
    if !roots.is_empty() {
        sqlx::query(
            "UPDATE thread_heads SET seen_at = NULL, person_checked_at = NULL, \
                updated_at = clock_timestamp() \
             WHERE community_id = $1 AND root_id = ANY($2) AND seen_at IS NOT NULL",
        )
        .bind(community.as_uuid())
        .bind(&roots)
        .execute(tx.conn())
        .await?;
    }
    tx.commit().await
}

/// Distrust runs so far, for the test that one round runs one per community.
#[cfg(test)]
static DISTRUSTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Write one community's batch as the drain does, a contribution to each of
/// `channels`. Returns the channels not written.
#[cfg(test)]
pub(super) async fn write_community_for_test(
    pool: &sqlx::PgPool,
    community: CommunityId,
    channels: &[Uuid],
) -> Vec<Uuid> {
    let staged = channels
        .iter()
        .map(|channel| {
            let staged = Staged {
                seen: Some(Utc::now() - chrono::Duration::seconds(1)),
                ..Staged::default()
            };
            (*channel, staged)
        })
        .collect();
    let (failed, deferred) = write_community(pool, community, &staged).await;
    assert!(deferred.is_empty());
    failed.into_iter().map(|(channel, _)| channel).collect()
}

/// Distrust runs so far in this process.
#[cfg(test)]
pub(super) fn distrusts_for_test() -> usize {
    DISTRUSTS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Hand the writer one channel's contribution, touching thread `root`, while
/// its queue is full, as a burst past [`PENDING_CHANNELS`] does.
#[cfg(test)]
pub(super) fn overflow_for_test(
    pool: &sqlx::PgPool,
    community: CommunityId,
    channel: Uuid,
    root: Id,
) {
    let mut pending = lock_pending(writer());
    pending.submitted += 1;
    let queued = std::mem::replace(&mut pending.channels, PENDING_CHANNELS);
    let staged = Staged {
        threads: BTreeMap::from([(root, StagedThread::default())]),
        ..Staged::default()
    };
    enqueue(
        &mut pending,
        pool,
        *community.as_uuid(),
        BTreeMap::from([(channel, staged)]),
    );
    pending.channels = queued;
    if !pending.draining {
        pending.draining = true;
        tokio::spawn(drain(Draining));
    }
}

/// A signed time may be ahead of the clock. A row never claims to account
/// for the future, or one fast clock would hide every message stored until
/// then; the row instead reads as behind until that event is due.
pub(super) fn not_future(seen: &str) -> String {
    format!("(CASE WHEN {seen} > clock_timestamp() THEN clock_timestamp() ELSE {seen} END)")
}

/// How far the writer has read the log (`seen_new`), and what it may claim
/// for a row that has no `seen_at` yet (`seen_first`). Only the fill has read
/// the history, so only the fill sets the first value: a row made by ingest
/// stays unverified until a read fills it. Returns the `seen_at` value and
/// the condition under which it changes.
fn seen_sql(seen_new: &str, seen_first: &str) -> (String, String) {
    (
        format!(
            "CASE WHEN {seen_new} > h.seen_at THEN {seen_new} \
             WHEN h.seen_at IS NULL THEN {seen_first} ELSE h.seen_at END"
        ),
        format!("{seen_new} > h.seen_at OR (h.seen_at IS NULL AND {seen_first} IS NOT NULL)"),
    )
}

/// [`Newest::add`] in SQL: which message is `other` (the newest by anyone other
/// than the head's author) once `EXCLUDED` is merged into the row `h`. The value
/// is `0` for `h.other`, `1` for `h`'s head, `2` for the incoming head and `3`
/// for the incoming `other`. `newer` is the condition under which the incoming
/// head replaces `h`'s, and `at`, `id` and `pubkey` name the head's columns.
///
/// A relay from before these columns replaces a head without updating `other`,
/// which can then be out of date or name a message by the new head's author. A
/// read ignores the latter, and [`super::fill`] repairs the former.
fn other_sql(newer: &str, at: &str, id: &str, pubkey: &str) -> String {
    format!(
        "(CASE WHEN {newer} AND h.{pubkey} <> EXCLUDED.{pubkey} \
                THEN CASE WHEN (EXCLUDED.other_received_at, h.{id}) > (h.{at}, EXCLUDED.other_id) \
                    THEN 3 ELSE 1 END \
            WHEN NOT {newer} AND h.{pubkey} <> EXCLUDED.{pubkey} \
                AND (EXCLUDED.{at}, h.other_id) \
                    > (COALESCE(h.other_received_at, '-infinity'), EXCLUDED.{id}) THEN 2 \
            WHEN (EXCLUDED.other_received_at, h.other_id) \
                > (COALESCE(h.other_received_at, '-infinity'), EXCLUDED.other_id) THEN 3 \
            ELSE 0 END)"
    )
}

/// "Newer wins" for `person_*` (the newest attention-earning message by a
/// person). Later arrival wins and, within one arrival time, the lower id.
const PERSON: &str = "((EXCLUDED.person_received_at, h.person_id) \
    > (COALESCE(h.person_received_at, '-infinity'), EXCLUDED.person_id) \
    OR (EXCLUDED.person_id IS NOT NULL AND h.person_id IS NULL))";

/// How a fill updates `person_known_from`: full history clears the floor, a
/// rebuild with no gap past `seen_at` keeps the existing floor, and a rebuild
/// over an unverified or gapped row records the bounded scan floor.
fn person_known_from_sql() -> String {
    format!(
        "(CASE WHEN EXCLUDED.person_known_from IS NULL THEN NULL \
               WHEN EXCLUDED.person_known_from - {LATE_ARRIVAL} <= h.seen_at \
                   THEN h.person_known_from \
               ELSE EXCLUDED.person_known_from END)"
    )
}

/// "Newer wins" for every part of a channel row, shared by ingest and fill,
/// so their order never matters. Later arrival wins and, within one arrival
/// time, the lower id; of two edits the later, then the higher id, as in the
/// timeline. `updated_at` moves only when a returned field changes, so
/// `since` is not woken by reactions or by replies inside a thread.
///
/// Every assignment is spelled out, not generated, so the event-floor source
/// policy can read the `SET` list and see that it never touches `events`.
pub(super) fn channel_merge_sql(seen_new: &str, seen_first: &str, from_fill: bool) -> String {
    const HEAD: &str = "((EXCLUDED.head_received_at, h.head_id) \
        > (COALESCE(h.head_received_at, '-infinity'), EXCLUDED.head_id) \
        OR (EXCLUDED.head_id IS NOT NULL AND h.head_id IS NULL))";
    const EDIT: &str = "(EXCLUDED.head_id = h.head_id \
        AND (EXCLUDED.head_edit_at, EXCLUDED.head_edit_id) \
        > (COALESCE(h.head_edit_at, '-infinity'), COALESCE(h.head_edit_id, '\\x')))";
    let (seen, seen_changed) = seen_sql(seen_new, seen_first);
    let text = format!("({HEAD} OR {EDIT})");
    let other = other_sql(HEAD, "head_received_at", "head_id", "head_pubkey");
    let (known_set, updated_extra, where_extra) = if from_fill {
        let known = person_known_from_sql();
        let known_changed = format!("({known} IS DISTINCT FROM h.person_known_from)");
        // Advance `person_checked_at` using the surviving head (either the
        // newly scanned head or the existing row's head when reactions or
        // thread replies pushed it past `FILL_SCAN`), capped by the commit-skew
        // overlap so a slow-committing person message is never skipped.
        let surviving_head = format!(
            "(CASE WHEN {HEAD} THEN EXCLUDED.head_received_at ELSE h.head_received_at END)"
        );
        let checked_target = format!(
            "(CASE WHEN {surviving_head} IS NOT NULL \
                  THEN LEAST({surviving_head}, \
                      statement_timestamp() - interval '{COMMIT_SKEW_SECONDS} seconds') END)"
        );
        let checked_changed = format!(
            "({checked_target} IS NOT NULL \
             AND (h.person_checked_at IS NULL OR {checked_target} > h.person_checked_at))"
        );
        // Becoming verified (`seen_at` NULL -> non-NULL) can only change
        // `unread_from_person` when the head is ahead of the newest person
        // message (an agent-led row); when the head itself is a person's,
        // `unread_from_person` was already true for every unread viewer.
        // Advancing `person_checked_at` alone does not change visible row data,
        // so it must not bump `updated_at` and churn `since` readers.
        let verified_changed = format!(
            "(h.seen_at IS NULL AND {seen_first} IS NOT NULL \
             AND h.head_received_at IS NOT NULL \
             AND (h.person_received_at IS NULL OR h.person_received_at < h.head_received_at))"
        );
        (
            format!(
                "person_known_from = {known}, \
                 person_checked_at = GREATEST(h.person_checked_at, {checked_target}), "
            ),
            format!(" OR {known_changed} OR {verified_changed}"),
            format!(" OR {known_changed} OR {checked_changed}"),
        )
    } else {
        (String::new(), String::new(), String::new())
    };
    format!(
        "ON CONFLICT (community_id, channel_id) DO UPDATE SET \
            seen_at = {seen}, \
            head_id = CASE WHEN {HEAD} THEN EXCLUDED.head_id ELSE h.head_id END, \
            head_created_at = CASE WHEN {HEAD} \
                THEN EXCLUDED.head_created_at ELSE h.head_created_at END, \
            head_received_at = CASE WHEN {HEAD} \
                THEN EXCLUDED.head_received_at ELSE h.head_received_at END, \
            head_pubkey = CASE WHEN {HEAD} THEN EXCLUDED.head_pubkey ELSE h.head_pubkey END, \
            head_text = CASE WHEN {text} THEN EXCLUDED.head_text ELSE h.head_text END, \
            head_edit_at = CASE WHEN {text} THEN EXCLUDED.head_edit_at ELSE h.head_edit_at END, \
            head_edit_id = CASE WHEN {text} THEN EXCLUDED.head_edit_id ELSE h.head_edit_id END, \
            other_id = CASE {other} WHEN 1 THEN h.head_id WHEN 2 THEN EXCLUDED.head_id \
                WHEN 3 THEN EXCLUDED.other_id ELSE h.other_id END, \
            other_created_at = CASE {other} WHEN 1 THEN h.head_created_at \
                WHEN 2 THEN EXCLUDED.head_created_at WHEN 3 THEN EXCLUDED.other_created_at \
                ELSE h.other_created_at END, \
            other_received_at = CASE {other} WHEN 1 THEN h.head_received_at \
                WHEN 2 THEN EXCLUDED.head_received_at WHEN 3 THEN EXCLUDED.other_received_at \
                ELSE h.other_received_at END, \
            person_id = CASE WHEN {PERSON} THEN EXCLUDED.person_id ELSE h.person_id END, \
            person_created_at = CASE WHEN {PERSON} \
                THEN EXCLUDED.person_created_at ELSE h.person_created_at END, \
            person_received_at = CASE WHEN {PERSON} \
                THEN EXCLUDED.person_received_at ELSE h.person_received_at END, \
            {known_set}\
            updated_at = CASE WHEN {text} OR {other} > 0 OR {PERSON}{updated_extra} \
                THEN clock_timestamp() ELSE h.updated_at END \
         WHERE {seen_changed} OR {text} OR {other} > 0 OR {PERSON}{where_extra}"
    )
}

/// The same for a thread row.
pub(super) fn thread_merge_sql(seen_new: &str, seen_first: &str, from_fill: bool) -> String {
    const ACTIVITY: &str = "((EXCLUDED.activity_at, h.activity_id) \
        > (COALESCE(h.activity_at, '-infinity'), EXCLUDED.activity_id) \
        OR (EXCLUDED.activity_id IS NOT NULL AND h.activity_id IS NULL))";
    let (seen, seen_changed) = seen_sql(seen_new, seen_first);
    let other = other_sql(ACTIVITY, "activity_at", "activity_id", "activity_pubkey");
    let (known_set, updated_extra, where_extra) = if from_fill {
        let known = person_known_from_sql();
        let known_changed = format!("({known} IS DISTINCT FROM h.person_known_from)");
        let surviving_activity =
            format!("(CASE WHEN {ACTIVITY} THEN EXCLUDED.activity_at ELSE h.activity_at END)");
        let checked_target = format!(
            "(CASE WHEN {surviving_activity} IS NOT NULL \
                  THEN LEAST({surviving_activity}, \
                      statement_timestamp() - interval '{COMMIT_SKEW_SECONDS} seconds') END)"
        );
        let checked_changed = format!(
            "({checked_target} IS NOT NULL \
             AND (h.person_checked_at IS NULL OR {checked_target} > h.person_checked_at))"
        );
        let verified_changed = format!(
            "(h.seen_at IS NULL AND {seen_first} IS NOT NULL \
             AND h.activity_at IS NOT NULL \
             AND (h.person_received_at IS NULL OR h.person_received_at < h.activity_at))"
        );
        (
            format!(
                "person_known_from = {known}, \
                 person_checked_at = GREATEST(h.person_checked_at, {checked_target}), "
            ),
            format!(" OR {known_changed} OR {verified_changed}"),
            format!(" OR {known_changed} OR {checked_changed}"),
        )
    } else {
        (String::new(), String::new(), String::new())
    };
    format!(
        "ON CONFLICT (community_id, root_id) DO UPDATE SET \
            seen_at = {seen}, \
            activity_at = CASE WHEN {ACTIVITY} \
                THEN EXCLUDED.activity_at ELSE h.activity_at END, \
            activity_id = CASE WHEN {ACTIVITY} \
                THEN EXCLUDED.activity_id ELSE h.activity_id END, \
            activity_created_at = CASE WHEN {ACTIVITY} \
                THEN EXCLUDED.activity_created_at ELSE h.activity_created_at END, \
            activity_pubkey = CASE WHEN {ACTIVITY} \
                THEN EXCLUDED.activity_pubkey ELSE h.activity_pubkey END, \
            activity_text = CASE WHEN {ACTIVITY} \
                THEN EXCLUDED.activity_text ELSE h.activity_text END, \
            other_id = CASE {other} WHEN 1 THEN h.activity_id WHEN 2 THEN EXCLUDED.activity_id \
                WHEN 3 THEN EXCLUDED.other_id ELSE h.other_id END, \
            other_created_at = CASE {other} WHEN 1 THEN h.activity_created_at \
                WHEN 2 THEN EXCLUDED.activity_created_at WHEN 3 THEN EXCLUDED.other_created_at \
                ELSE h.other_created_at END, \
            other_received_at = CASE {other} WHEN 1 THEN h.activity_at \
                WHEN 2 THEN EXCLUDED.activity_at WHEN 3 THEN EXCLUDED.other_received_at \
                ELSE h.other_received_at END, \
            person_id = CASE WHEN {PERSON} THEN EXCLUDED.person_id ELSE h.person_id END, \
            person_created_at = CASE WHEN {PERSON} \
                THEN EXCLUDED.person_created_at ELSE h.person_created_at END, \
            person_received_at = CASE WHEN {PERSON} \
                THEN EXCLUDED.person_received_at ELSE h.person_received_at END, \
            {known_set}\
            updated_at = CASE WHEN {ACTIVITY} OR {other} > 0 OR {PERSON}{updated_extra} \
                THEN clock_timestamp() ELSE h.updated_at END \
         WHERE {seen_changed} OR {ACTIVITY} OR {other} > 0 OR {PERSON}{where_extra}"
    )
}

/// Validate each candidate independently. Keep a row even if neither
/// survives so seen_at can advance. Only a surviving pair has an alternate.
const LIVE_PAIR: &str = "
    FROM (SELECT) one
    LEFT JOIN (
        SELECT id, created_at, $5::timestamptz AS received_at, $6::bytea AS pubkey, $7::text AS text
        FROM events WHERE community_id = $1 AND id = $3 AND created_at = $4 AND deleted_at IS NULL
    ) p ON true
    LEFT JOIN (
        SELECT id, created_at, $10::timestamptz AS received_at, $11::bytea AS pubkey, $12::text AS text
        FROM events WHERE community_id = $1 AND id = $8 AND created_at = $9 AND deleted_at IS NULL
    ) a ON true
    CROSS JOIN LATERAL (
        SELECT COALESCE(p.id, a.id) AS id, COALESCE(p.created_at, a.created_at) AS created_at,
            COALESCE(p.received_at, a.received_at) AS received_at,
            COALESCE(p.pubkey, a.pubkey) AS pubkey, COALESCE(p.text, a.text) AS text,
            CASE WHEN p.id IS NOT NULL THEN a.id END AS other_id,
            CASE WHEN p.id IS NOT NULL THEN a.created_at END AS other_created_at,
            CASE WHEN p.id IS NOT NULL THEN a.received_at END AS other_received_at
    ) live";

/// The newest live person candidate among this batch's distinct authors
/// (`$15..$18`), using the shared [`is_person_sql`] predicate.
fn live_person_sql() -> String {
    format!(
        "LEFT JOIN LATERAL (
            SELECT e.id, e.created_at, cand.received_at
            FROM unnest($15::bytea[], $16::timestamptz[], $17::timestamptz[], $18::bytea[])
                AS cand(id, created_at, received_at, pubkey)
            JOIN events e ON e.community_id = $1 AND e.created_at = cand.created_at
                AND e.id = cand.id AND e.deleted_at IS NULL
            WHERE {is_person}
            ORDER BY cand.received_at DESC, e.id LIMIT 1
        ) person ON true",
        is_person = is_person_sql("$1", "cand.pubkey"),
    )
}
/// The staged edit (`$6` at `$5`) is a live message.
const EDIT_LIVE: &str = "WHERE community_id = $1 AND created_at = $5 AND id = $6 \
    AND deleted_at IS NULL";

async fn apply_one(
    conn: &mut PgConnection,
    community: CommunityId,
    channel: Uuid,
    staged: &Staged,
) -> Result<()> {
    let live_person = live_person_sql();
    if staged.head.head.is_some() || staged.seen.is_some() {
        // An edit may have reached another relay before the winning message
        // reached this row. Look it up once, after choosing the live winner.
        // scope-lint: manual: inserts community_id $1; LIVE_PAIR, live_person and edit bind community_id = $1; conflict on community_id, channel_id
        let sql = format!(
            "INSERT INTO channel_heads AS h (community_id, channel_id, head_id,
                head_created_at, head_received_at, head_pubkey, head_text, head_edit_at,
                head_edit_id, other_id, other_created_at, other_received_at,
                person_id, person_created_at, person_received_at, seen_at, updated_at)
             SELECT $1, $2, live.id, live.created_at, live.received_at, live.pubkey,
                COALESCE(left(edit.content, $14), live.text), edit.created_at, edit.id,
                live.other_id, live.other_created_at, live.other_received_at,
                person.id, person.created_at, person.received_at, NULL, clock_timestamp()
             {LIVE_PAIR}
             {live_person}
             LEFT JOIN LATERAL (
                SELECT content, created_at, id FROM events
                WHERE community_id = $1 AND channel_id = $2 AND kind = 40003
                    AND live.id IS NOT NULL AND deleted_at IS NULL AND {target} = live.id
                ORDER BY created_at DESC, id DESC LIMIT 1
             ) edit ON true {merge}",
            merge = channel_merge_sql(&not_future("$13::timestamptz"), "NULL::timestamptz", false),
            target = crate::store::media::MEDIA_EDIT_TARGET_SQL,
        );
        let candidates = staged.head.candidates();
        let query = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(community.as_uuid())
            .bind(channel);
        staged
            .head
            .bind_pair(query)
            .bind(staged.seen)
            .bind(PREVIEW_CHARS as i32)
            .bind(&candidates.ids)
            .bind(&candidates.created_ats)
            .bind(&candidates.received_ats)
            .bind(&candidates.pubkeys)
            .execute(&mut *conn)
            .await?;
    }
    for edit in &staged.edits {
        // An upsert, not an UPDATE: it waits for a fill that holds the row,
        // so an edit stored while a fill runs is never lost. Within one
        // second the higher edit id wins, as in the timeline. An edit that
        // was deleted or erased since is not applied.
        // scope-lint: manual: inserts community_id $1, upsert on (community_id, channel_id); EDIT_LIVE binds community_id = $1
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO channel_heads AS h (community_id, channel_id, updated_at) \
             VALUES ($1, $2, clock_timestamp()) \
             ON CONFLICT (community_id, channel_id) DO UPDATE SET \
                head_text = $4, head_edit_at = $5, head_edit_id = $6, \
                updated_at = clock_timestamp() \
             WHERE h.head_id = $3 AND ($5, $6::bytea) > \
                (COALESCE(h.head_edit_at, '-infinity'), COALESCE(h.head_edit_id, '\\x')) \
                AND EXISTS (SELECT 1 FROM events {EDIT_LIVE})"
        )))
        .bind(community.as_uuid())
        .bind(channel)
        .bind(edit.target.as_slice())
        .bind(&edit.text)
        .bind(edit.at)
        .bind(edit.id.as_slice())
        .execute(&mut *conn)
        .await?;
    }
    for (root, thread) in &staged.threads {
        if thread.newest.head.is_none() && thread.seen.is_none() {
            continue;
        }
        // scope-lint: manual: inserts community_id $1; LIVE_PAIR and live_person bind community_id = $1; conflict on community_id, root_id
        let sql = format!(
            "INSERT INTO thread_heads AS h (community_id, root_id, channel_id, activity_at,
                activity_id, activity_created_at, activity_pubkey, activity_text,
                other_id, other_created_at, other_received_at,
                person_id, person_created_at, person_received_at, seen_at, updated_at)
             SELECT $1, $2, $14, live.received_at, live.id, live.created_at, live.pubkey, live.text,
                live.other_id, live.other_created_at, live.other_received_at,
                person.id, person.created_at, person.received_at, NULL, clock_timestamp()
             {LIVE_PAIR}
             {live_person}
             {merge}",
            merge = thread_merge_sql(&not_future("$13::timestamptz"), "NULL::timestamptz", false),
        );
        let candidates = thread.newest.candidates();
        let query = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(community.as_uuid())
            .bind(root.as_slice());
        thread
            .newest
            .bind_pair(query)
            .bind(thread.seen)
            .bind(channel)
            .bind(&candidates.ids)
            .bind(&candidates.created_ats)
            .bind(&candidates.received_ats)
            .bind(&candidates.pubkeys)
            .execute(&mut *conn)
            .await?;
        if thread.newest.overflowed {
            sqlx::query(
                "UPDATE thread_heads SET seen_at = NULL, person_checked_at = NULL, \
                    updated_at = clock_timestamp() \
                 WHERE community_id = $1 AND root_id = $2 AND seen_at IS NOT NULL",
            )
            .bind(community.as_uuid())
            .bind(root.as_slice())
            .execute(&mut *conn)
            .await?;
        }
    }
    if staged.distrust || staged.head.overflowed {
        sqlx::query(
            "UPDATE channel_heads SET seen_at = NULL, person_checked_at = NULL, \
                updated_at = clock_timestamp() \
             WHERE community_id = $1 AND channel_id = $2 AND seen_at IS NOT NULL",
        )
        .bind(community.as_uuid())
        .bind(channel)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// Move authors' read positions and mark the people a reply pulls into its
/// thread. Rows are made only for a channel that exists and, for anyone but
/// the author, only for its current members.
async fn apply_people(
    conn: &mut PgConnection,
    community: CommunityId,
    channel: Uuid,
    staged: &Staged,
) -> Result<()> {
    if staged.people.is_empty() && staged.parents.is_empty() {
        return Ok(());
    }
    let mut actors: Vec<Option<Vec<u8>>> = Vec::new();
    let mut parents: Vec<Option<Vec<u8>>> = Vec::new();
    let mut parent_ats: Vec<Option<DateTime<Utc>>> = Vec::new();
    let mut roots: Vec<Vec<u8>> = Vec::new();
    let mut read_ats: Vec<Option<DateTime<Utc>>> = Vec::new();
    let mut read_ids: Vec<Option<Vec<u8>>> = Vec::new();
    for ((actor, root), read) in &staged.people {
        actors.push(Some(actor.to_vec()));
        parents.push(None);
        parent_ats.push(None);
        roots.push(root.map(|root| root.to_vec()).unwrap_or_default());
        read_ats.push(read.map(|(at, _)| at));
        read_ids.push(read.map(|(_, id)| id.to_vec()));
    }
    for (root, parent, at) in &staged.parents {
        actors.push(None);
        parents.push(Some(parent.to_vec()));
        parent_ats.push(Some(*at));
        roots.push(root.to_vec());
        read_ats.push(None);
        read_ids.push(None);
    }
    // One row per (person, scope), the latest read position first. The
    // parent's author is read from the stored parent.
    let rows = sqlx::query(
        "SELECT DISTINCT ON (r.actor, t.root) r.actor, t.root, t.read_at, t.read_id \
         FROM unnest($3::bytea[], $4::bytea[], $5::timestamptz[], $6::bytea[], \
                $7::timestamptz[], $8::bytea[]) \
            AS t(actor, parent, parent_at, root, read_at, read_id) \
         CROSS JOIN LATERAL (SELECT COALESCE(t.actor, (SELECT e.pubkey FROM events e \
            WHERE e.community_id = $1 AND e.created_at = t.parent_at AND e.id = t.parent \
                AND e.channel_id = $2)) AS actor) r \
         WHERE r.actor IS NOT NULL \
            AND EXISTS (SELECT 1 FROM channels c WHERE c.community_id = $1 AND c.id = $2) \
            AND (t.read_at IS NOT NULL OR EXISTS (SELECT 1 FROM channel_members m \
                WHERE m.community_id = $1 AND m.channel_id = $2 AND m.pubkey = r.actor \
                    AND m.removed_at IS NULL AND m.role::text <> 'writer')) \
         ORDER BY r.actor, t.root, t.read_at DESC NULLS LAST",
    )
    .bind(community.as_uuid())
    .bind(channel)
    .bind(&actors)
    .bind(&parents)
    .bind(&parent_ats)
    .bind(&roots)
    .bind(&read_ats)
    .bind(&read_ids)
    .fetch_all(&mut *conn)
    .await?;
    if rows.is_empty() {
        return Ok(());
    }
    let mut actors: Vec<Vec<u8>> = Vec::with_capacity(rows.len());
    let mut roots: Vec<Vec<u8>> = Vec::with_capacity(rows.len());
    let mut read_ats: Vec<Option<DateTime<Utc>>> = Vec::with_capacity(rows.len());
    let mut read_ids: Vec<Option<Vec<u8>>> = Vec::with_capacity(rows.len());
    for row in rows {
        actors.push(row.try_get("actor")?);
        roots.push(row.try_get("root")?);
        read_ats.push(row.try_get("read_at")?);
        read_ids.push(row.try_get("read_id")?);
    }
    // Accounts first, as a read intent takes them: account, then frontier.
    sqlx::query(
        "INSERT INTO personal_read_accounts (community_id, actor) \
         SELECT DISTINCT $1, a.actor FROM unnest($2::bytea[]) AS a(actor) ORDER BY a.actor \
         ON CONFLICT (community_id, actor) DO NOTHING",
    )
    .bind(community.as_uuid())
    .bind(&actors)
    .execute(&mut *conn)
    .await?;
    // `seq` is left alone: a `since` read finds these rows through the shared
    // row this same transaction updates. A manual unread is left alone, and so
    // is the position while it is set: this write runs after its message
    // committed and cannot tell whether the flag, or a rewind with it, came
    // before or after it. Only `mark_through` clears the flag and moves on.
    sqlx::query(
        "INSERT INTO personal_read_frontiers AS f (community_id, actor, channel_id, root_id, \
            through_timestamp, through_message_id, engaged_at) \
         SELECT $1, t.actor, $2, t.root, t.read_at, t.read_id, clock_timestamp() \
         FROM unnest($3::bytea[], $4::bytea[], $5::timestamptz[], $6::bytea[]) \
            AS t(actor, root, read_at, read_id) \
         ORDER BY t.actor, t.root \
         ON CONFLICT (community_id, actor, channel_id, root_id) DO UPDATE SET \
            through_message_id = CASE WHEN NOT f.marked_unread AND EXCLUDED.through_timestamp \
                    > COALESCE(f.through_timestamp, '-infinity') \
                THEN EXCLUDED.through_message_id ELSE f.through_message_id END, \
            through_timestamp = CASE WHEN f.marked_unread THEN f.through_timestamp \
                ELSE GREATEST(f.through_timestamp, EXCLUDED.through_timestamp) END, \
            engaged_at = EXCLUDED.engaged_at",
    )
    .bind(community.as_uuid())
    .bind(channel)
    .bind(&actors)
    .bind(&roots)
    .bind(&read_ats)
    .bind(&read_ids)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whatever order messages are added in, and however they are split into
    /// batches, the result is the newest and the newest by anyone other than
    /// its author.
    #[test]
    fn newest_keeps_two_authors_in_any_order() {
        let at = DateTime::from_timestamp(1_700_000_000, 0).expect("timestamp");
        // Newest last. Of two that arrived together, the lower id is newer.
        let messages: Vec<Message> = [(1, 1, 0), (3, 9, 1), (2, 5, 1), (1, 2, 2), (1, 7, 3)]
            .map(|(author, id, seconds)| Message {
                id: [id; 32],
                created_at: at,
                received_at: at + chrono::Duration::seconds(seconds),
                pubkey: [author; 32],
                text: String::new(),
            })
            .to_vec();
        let mut order: Vec<usize> = (0..messages.len()).collect();
        for round in 0..200 {
            order.rotate_left(1 + round % 4);
            order.swap(round % 5, (round / 5) % 5);
            let (mut first, mut rest) = (Newest::default(), Newest::default());
            for (n, &i) in order.iter().enumerate() {
                let half = if n < round % 6 { &mut first } else { &mut rest };
                half.add(messages[i].clone());
            }
            first.merge(rest);
            let ids = [&first.head, &first.other].map(|m| m.as_ref().map(|m| m.id[0]));
            assert_eq!(ids, [Some(7), Some(5)], "added {order:?}");
            assert_eq!(first.authors.len(), 3, "added {order:?}");
            assert!(!first.overflowed, "added {order:?}");
        }
    }

    #[test]
    fn newest_caps_distinct_authors_and_marks_overflow_across_merge() {
        let at = DateTime::from_timestamp(1_700_000_000, 0).expect("timestamp");
        let make = |author: u8, seconds: i64| Message {
            id: [author; 32],
            created_at: at,
            received_at: at + chrono::Duration::seconds(seconds),
            pubkey: [author; 32],
            text: String::new(),
        };
        let mut first = Newest::default();
        for author in 1..=(MAX_STAGED_AUTHORS as u8) {
            first.add(make(author, i64::from(author)));
        }
        assert_eq!(first.authors.len(), MAX_STAGED_AUTHORS);
        assert!(!first.overflowed);

        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);

        let mut second = Newest::default();
        second.add(make((MAX_STAGED_AUTHORS + 1) as u8, 100));
        first.merge(second);
        assert_eq!(first.authors.len(), MAX_STAGED_AUTHORS);
        assert!(first.overflowed);
        assert_eq!(
            first.head.as_ref().map(|m| m.id[0]),
            Some((MAX_STAGED_AUTHORS + 1) as u8)
        );
        let dropped: u64 = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter_map(|(key, _, _, value)| match value {
                metrics_util::debugging::DebugValue::Counter(count)
                    if key.key().name() == SHARED_DROPPED =>
                {
                    Some(count)
                }
                _ => None,
            })
            .sum();
        assert_eq!(
            dropped, 1,
            "an overflowed author present in both authors and head must be counted once"
        );
    }

    /// Three chunks' worth of channels, in channel order.
    fn three_chunks() -> BTreeMap<Uuid, Staged> {
        (0..WRITE_CHUNK * 3)
            .map(|_| (Uuid::new_v4(), Staged::default()))
            .collect()
    }

    /// Mutation: drop the timeout count from `write_chunks` → RED (three
    /// writes, the round takes three timeouts).
    #[tokio::test(start_paused = true)]
    async fn a_second_timed_out_chunk_ends_its_communitys_round() {
        let channels = three_chunks();
        let entries: Vec<(&Uuid, &Staged)> = channels.iter().collect();
        let community = CommunityId::from_uuid(Uuid::new_v4());
        let mut writes = 0;
        let started = tokio::time::Instant::now();
        let (failed, deferred) = write_chunks(community, &entries, |_| {
            writes += 1;
            async {
                tokio::time::sleep(WRITE_TIMEOUT * 2).await;
                Ok(Vec::new())
            }
        })
        .await;
        assert_eq!(
            writes, 2,
            "the chunks after a second timeout are not started"
        );
        assert_eq!(started.elapsed(), WRITE_TIMEOUT * 2);
        let split = WRITE_CHUNK * 2;
        let first: Vec<Uuid> = entries[..split].iter().map(|(c, _)| **c).collect();
        let rest: Vec<Uuid> = entries[split..].iter().map(|(c, _)| **c).collect();
        assert_eq!(failed, first.iter().map(|c| (*c, true)).collect::<Vec<_>>());
        assert_eq!(deferred, rest, "they wait for the next round");
    }

    /// One chunk held up past the bound, as on rows readers hold, leaves the
    /// rest of the round to run.
    ///
    /// Mutation: end the round at the first timeout → RED.
    #[tokio::test(start_paused = true)]
    async fn one_timed_out_chunk_leaves_the_round_running() {
        let channels = three_chunks();
        let entries: Vec<(&Uuid, &Staged)> = channels.iter().collect();
        let community = CommunityId::from_uuid(Uuid::new_v4());
        let mut writes = 0;
        let (failed, deferred) = write_chunks(community, &entries, |_| {
            writes += 1;
            let first = writes == 1;
            async move {
                if first {
                    tokio::time::sleep(WRITE_TIMEOUT * 2).await;
                }
                Ok(Vec::new())
            }
        })
        .await;
        assert_eq!(writes, 3);
        assert_eq!(failed.len(), WRITE_CHUNK);
        assert!(deferred.is_empty());
    }

    /// A chunk that fails, rather than hanging, leaves the rest of the round
    /// to run.
    #[tokio::test(start_paused = true)]
    async fn a_failed_chunk_leaves_the_round_running() {
        let channels = three_chunks();
        let entries: Vec<(&Uuid, &Staged)> = channels.iter().collect();
        let community = CommunityId::from_uuid(Uuid::new_v4());
        let mut writes = 0;
        let (failed, deferred) = write_chunks(community, &entries, |_| {
            writes += 1;
            let first = writes == 1;
            async move {
                if first {
                    Err(crate::DbError::InvalidData("held".into()))
                } else {
                    Ok(Vec::new())
                }
            }
        })
        .await;
        assert_eq!(writes, 3);
        assert_eq!(failed.len(), WRITE_CHUNK);
        assert!(deferred.is_empty());
    }
}
