//! What Postgres and one index hold now for messages a shadow search missed:
//! `buzz-admin search-index lookup`. `scripts/triage-search-shadow.mjs` reads
//! the answer to give each missed message a cause, so the field names are its
//! interface. It holds event ids, times and field names, never message text.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use buzz_core::CommunityId;
use buzz_db::search_index::IndexState;
use buzz_db::search_lookup::MessageRecord;
use buzz_db::Db;
use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::generations::GenerationError;
use crate::opensearch::{Comparison, SearchIndex};

/// Most messages one lookup takes.
pub const MAX_LOOKUP_IDS: usize = 100;

/// How long the index has to answer.
const INDEX_TIMEOUT: Duration = Duration::from_secs(10);

/// The answer of [`lookup`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Lookup {
    /// The community the messages belong to.
    pub community: uuid::Uuid,
    /// The physical index looked in.
    pub index: String,
    /// Its generation, or `None` for the index from before generations.
    pub generation: Option<i64>,
    /// Whether that index still takes writes, and still exists.
    pub index_state: LookedUpIndex,
    /// When the lookup started, before it read Postgres.
    pub checked_at: DateTime<Utc>,
    /// One entry per distinct message, in the order asked.
    pub messages: Vec<MessageLookup>,
}

/// The state of the index a lookup reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LookedUpIndex {
    /// Filling, and written beside the active index.
    Building,
    /// Serving searches.
    Active,
    /// Replaced: it takes no more writes, so what it lacks says nothing about
    /// messages stored since.
    Retiring,
    /// Deleted: only Postgres can answer.
    Retired,
    /// The index from before generations, with none recorded yet.
    Unrecorded,
}

/// One message of a [`Lookup`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MessageLookup {
    /// The event id, in hex.
    pub event_id: String,
    /// Its row.
    pub postgres: PostgresMessage,
    /// Its queued index updates for this index's generation: the ones tagged
    /// with it, and the untagged ones, which go to every index written now.
    pub outbox: QueuedUpdates,
    /// Its document.
    pub index: IndexedMessage,
}

/// The event row of a message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PostgresMessage {
    /// Whether there is a row, and whether it is deleted.
    pub status: RowStatus,
    /// When the relay stored it, on the relay's clock.
    pub received_at: Option<DateTime<Utc>>,
    /// When it was deleted.
    pub deleted_at: Option<DateTime<Utc>>,
    /// Its latest live edit.
    pub latest_edit: Option<EditTimes>,
    /// When the relay last stored or deleted an edit of it.
    pub last_edit_activity: Option<DateTime<Utc>>,
}

/// Whether the community holds a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RowStatus {
    /// Stored and not deleted.
    Live,
    /// Marked deleted.
    Deleted,
    /// No row.
    Absent,
}

/// The times of an edit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EditTimes {
    /// When its author's client says it was made.
    pub created_at: DateTime<Utc>,
    /// When the relay stored it, on the relay's clock.
    pub received_at: DateTime<Utc>,
}

/// The queued index updates of a message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QueuedUpdates {
    /// One waits to be written.
    pub pending: bool,
    /// One failed and is parked.
    pub parked: bool,
}

/// The document of a message, as a search would see it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum IndexedMessage {
    /// A search can see it.
    Present {
        /// The non-text fields that differ from what Postgres holds, by name;
        /// `None` when Postgres holds no message to index.
        stale_fields: Option<Vec<&'static str>>,
    },
    /// A complete search did not see it.
    Missing,
    /// The index could not say. Never a sign that the message is missing.
    Error {
        /// Why.
        error: String,
    },
}

/// Look up `events` of `community`, at most [`MAX_LOOKUP_IDS`], in Postgres
/// and in the index named `index_name`, or the active one. Changes nothing.
///
/// Postgres is read first, so a message is `Missing` only if the index still
/// lacked it after its row was read. A failed index read is an `Error` on
/// every message, beside what Postgres holds. Refuses a name that is no
/// recorded index.
pub async fn lookup(
    db: &Db,
    index: &SearchIndex,
    community: CommunityId,
    events: &[[u8; 32]],
    index_name: Option<&str>,
) -> Result<Lookup, GenerationError> {
    let mut seen = HashSet::new();
    let events: Vec<[u8; 32]> = events
        .iter()
        .copied()
        .filter(|event| seen.insert(*event))
        .collect();
    if events.is_empty() || events.len() > MAX_LOOKUP_IDS {
        return Err(GenerationError::Refused(format!(
            "a lookup takes 1 to {MAX_LOOKUP_IDS} event ids, got {}",
            events.len()
        )));
    }
    let checked_at = Utc::now();
    let (index, generation, index_state) = find_index(db, index, index_name).await?;
    let records = db
        .search_outbox_store()
        .lookup(community, &events, generation)
        .await?;
    let indexed = if index_state == LookedUpIndex::Retired {
        Err("the index is retired".to_string())
    } else {
        let documents: Vec<_> = records
            .iter()
            .map(|record| (record.event_id, record.document.as_ref()))
            .collect();
        index
            .stored_documents(community, &documents, Instant::now() + INDEX_TIMEOUT)
            .await
            .map_err(|error| error.kind())
    };
    let messages = records
        .iter()
        .map(|record| {
            let indexed = match &indexed {
                Ok(found) => indexed_message(found.get(&record.event_id)),
                Err(error) => IndexedMessage::Error {
                    error: error.clone(),
                },
            };
            message(record, indexed)
        })
        .collect();
    Ok(Lookup {
        community: *community.as_uuid(),
        index: index.index_name().to_string(),
        generation,
        index_state,
        checked_at,
        messages,
    })
}

/// The recorded index named `name`, or the active one. As a relay's searches
/// do, it falls back to the configured index while no generation is recorded.
async fn find_index(
    db: &Db,
    index: &SearchIndex,
    name: Option<&str>,
) -> Result<(SearchIndex, Option<i64>, LookedUpIndex), GenerationError> {
    let generations = db.search_index_store().all().await?;
    if generations.is_empty() && name.is_none_or(|name| name == index.index_name()) {
        return Ok((index.clone(), None, LookedUpIndex::Unrecorded));
    }
    let found = generations.iter().find(|generation| match name {
        Some(name) => generation.index_name == name,
        None => generation.state == IndexState::Active,
    });
    let Some(generation) = found else {
        return Err(GenerationError::Refused(match name {
            Some(name) => format!("no generation is recorded for index {name}"),
            None => "no active generation is recorded".into(),
        }));
    };
    index.check_prefix(&generation.index_name)?;
    let state = match generation.state {
        IndexState::Building => LookedUpIndex::Building,
        IndexState::Active => LookedUpIndex::Active,
        IndexState::Retiring => LookedUpIndex::Retiring,
        IndexState::Retired => LookedUpIndex::Retired,
    };
    Ok((index.at(generation), Some(generation.generation), state))
}

fn indexed_message(found: Option<&Comparison>) -> IndexedMessage {
    match found {
        None => IndexedMessage::Missing,
        Some(Ok(stale_fields)) => IndexedMessage::Present {
            stale_fields: stale_fields.clone(),
        },
        Some(Err(error)) => IndexedMessage::Error {
            error: error.kind(),
        },
    }
}

fn message(record: &MessageRecord, index: IndexedMessage) -> MessageLookup {
    let event = record.event;
    let deleted_at = event.and_then(|event| event.deleted_at);
    MessageLookup {
        event_id: hex::encode(record.event_id),
        postgres: PostgresMessage {
            status: match (event, deleted_at) {
                (None, _) => RowStatus::Absent,
                (Some(_), Some(_)) => RowStatus::Deleted,
                (Some(_), None) => RowStatus::Live,
            },
            received_at: event.map(|event| event.received_at),
            deleted_at,
            latest_edit: event
                .and_then(|event| event.latest_edit)
                .map(|edit| EditTimes {
                    created_at: edit.created_at,
                    received_at: edit.received_at,
                }),
            last_edit_activity: event.and_then(|event| event.last_edit_activity),
        },
        outbox: QueuedUpdates {
            pending: record.pending,
            parked: record.parked,
        },
        index,
    }
}
