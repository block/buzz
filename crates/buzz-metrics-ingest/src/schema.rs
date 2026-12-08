//! Version-one allowlist, matching the public metrics plugin's redacted records.
//! Deserialization rejects unknown fields, including nested fields and raw query text.
use std::collections::HashSet;

use serde::{Deserialize, Serialize};

const MAX_COUNT: u32 = 1_000_000_000;

macro_rules! tokens {
    ($name:ident { $($(#[$attr:meta])* $variant:ident),+ $(,)? }) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize)]
        #[serde(rename_all = "snake_case")]
        pub(crate) enum $name { $($(#[$attr])* $variant),+ }
    };
}
tokens!(Operation {
    Query,
    Search,
    Publish,
    Auth,
    Media,
    Other
});
tokens!(Priority {
    Foreground,
    Background
});
tokens!(RequestOutcome {
    Ok,
    Timeout,
    RateLimited,
    #[serde(rename = "http_5xx")]
    Http5xx,
    Aborted,
    Network
});
tokens!(UiOutcome { Ok, Empty, Error });
tokens!(Trigger { Click, Keyboard });
tokens!(Scope {
    Global,
    Conversation
});
tokens!(QueryOutcome {
    Results,
    Empty,
    Failed,
    Superseded,
    Unsettled
});
tokens!(Relation {
    Extends,
    Shortens,
    Edits,
    New,
    Same,
    Refilter
});
tokens!(Operator {
    From,
    In,
    After,
    Before,
    On,
    During
});
tokens!(Reason {
    Closed,
    ScopeChanged,
    Disposed,
    SubscribersChanged,
    Other
});
tokens!(ClickKind { Open, Action });
tokens!(Source {
    Relay,
    Device,
    Local,
    Unknown
});
tokens!(Group {
    Messages,
    Channels,
    People,
    Agents,
    Chats,
    DirectMessages,
    Pages,
    Recents,
    Unread,
    Settings,
    Plugins,
    Other
});

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize)]
pub(crate) enum Bucket {
    #[serde(rename = "1")]
    One,
    #[serde(rename = "2")]
    Two,
    #[serde(rename = "3")]
    Three,
    #[serde(rename = "4-5")]
    FourFive,
    #[serde(rename = "6-10")]
    SixTen,
    #[serde(rename = "11+")]
    ElevenPlus,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OpenCount {
    group: Group,
    position: Bucket,
    count: u32,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Record {
    Request {
        schema: u8,
        level: u8,
        app_version: String,
        community: String,
        operation: Operation,
        priority: Priority,
        duration_ms: u32,
        bytes: u32,
        outcome: RequestOutcome,
        #[serde(skip_serializing_if = "Option::is_none")]
        traceparent: Option<String>,
    },
    RequestCount {
        schema: u8,
        level: u8,
        app_version: String,
        operation: Operation,
        outcome: RequestOutcome,
        count: u32,
    },
    Ui {
        schema: u8,
        level: u8,
        app_version: String,
        community: String,
        operation: String,
        trigger: Trigger,
        duration_ms: u32,
        outcome: UiOutcome,
    },
    SearchSession {
        schema: u8,
        level: u8,
        app_version: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        eligible: u32,
        eligible_empty: u32,
        eligible_failed: u32,
        eligible_opened: u32,
        navigation_session: bool,
        reason: Reason,
        opens: Vec<OpenCount>,
        #[serde(skip_serializing_if = "Option::is_none")]
        event_count: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        truncated: Option<bool>,
        queries: u32,
        superseded: u32,
        unsettled: u32,
        actions: u32,
    },
    SearchQuery {
        schema: u8,
        level: u8,
        app_version: String,
        session_id: String,
        seq: u32,
        query_id: String,
        attempt: u32,
        scope: Scope,
        outcome: QueryOutcome,
        relation: Relation,
        since_previous: Option<u32>,
        previous_query_id: Option<String>,
        char_count: u32,
        word_count: u32,
        quoted: bool,
        has_url: bool,
        operators: Vec<Operator>,
    },
    SearchClick {
        schema: u8,
        level: u8,
        app_version: String,
        session_id: String,
        seq: u32,
        query_id: String,
        attempt: u32,
        kind: ClickKind,
        group: Group,
        position: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        relay_rank: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        below_messages: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        source: Option<Source>,
    },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Batch {
    schema: u8,
    pub(crate) records: Vec<Record>,
}

/// Static error deliberately excludes untrusted field names, values and bodies.
#[derive(Debug, thiserror::Error)]
#[error("invalid schema-v1 metrics batch")]
pub(crate) struct InvalidBatch;

impl Batch {
    pub(crate) fn parse(bytes: &[u8]) -> Result<Self, InvalidBatch> {
        let batch: Self = serde_json::from_slice(bytes).map_err(|_| InvalidBatch)?;
        if batch.schema != 1 || batch.records.is_empty() || batch.records.len() > 25 {
            return Err(InvalidBatch);
        }
        if batch.records.iter().any(|record| !record.valid()) {
            return Err(InvalidBatch);
        }
        Ok(batch)
    }
}

fn version(schema: u8, level: u8, expected: u8, app: &str) -> bool {
    schema == 1
        && level == expected
        && !app.is_empty()
        && app.len() <= 64
        && app
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".+_-".contains(&b))
}
fn positive(value: u32, max: u32) -> bool {
    value > 0 && value <= max
}
fn uuid(value: &str) -> bool {
    value.len() == 36
        && uuid::Uuid::parse_str(value).is_ok_and(|id| {
            id.hyphenated().to_string().eq_ignore_ascii_case(value)
                && (1..=8).contains(&id.get_version_num())
                && id.get_variant() == uuid::Variant::RFC4122
        })
}
fn event_id(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn origin(value: &str) -> bool {
    value.len() <= 256
        && url::Url::parse(value).is_ok_and(|url| {
            url.scheme() == "https"
                && url.username().is_empty()
                && url.password().is_none()
                && !value.contains('*')
                && url.origin().ascii_serialization() == value
        })
}
fn traceparent(value: &str) -> bool {
    let b = value.as_bytes();
    b.len() == 55
        && value.starts_with("00-")
        && &b[52..] == b"-00"
        && b[35] == b'-'
        && [&b[3..35], &b[36..52]].iter().all(|part| {
            part.iter()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
                && part.iter().any(|b| *b != b'0')
        })
}

impl Record {
    pub(crate) fn trace_context(&self) -> Option<(&str, &str)> {
        let Self::Request {
            traceparent: Some(value),
            ..
        } = self
        else {
            return None;
        };
        Some((value.get(3..35)?, value.get(36..52)?))
    }
    fn valid(&self) -> bool {
        match self {
            Self::Request {
                schema,
                level,
                app_version,
                community,
                duration_ms,
                bytes,
                traceparent: trace,
                ..
            } => {
                version(*schema, *level, 2, app_version)
                    && origin(community)
                    && *duration_ms <= 3_600_000
                    && *bytes <= MAX_COUNT
                    && trace.as_deref().is_none_or(traceparent)
            }
            Self::RequestCount {
                schema,
                level,
                app_version,
                count,
                ..
            } => version(*schema, *level, 1, app_version) && positive(*count, MAX_COUNT),
            Self::Ui {
                schema,
                level,
                app_version,
                community,
                operation,
                duration_ms,
                ..
            } => {
                version(*schema, *level, 2, app_version)
                    && origin(community)
                    && operation == "channel_open_to_visible_rows"
                    && *duration_ms <= 3_600_000
            }
            Self::SearchSession {
                schema,
                level,
                app_version,
                session_id,
                eligible,
                eligible_empty,
                eligible_failed,
                eligible_opened,
                opens,
                event_count,
                truncated,
                queries,
                superseded,
                unsettled,
                actions,
                ..
            } => {
                let links = match level {
                    1 => session_id.is_none() && event_count.is_none() && truncated.is_none(),
                    2 => {
                        session_id.as_deref().is_some_and(uuid)
                            && event_count.is_some_and(|count| positive(count, 65))
                            && truncated.is_some()
                    }
                    _ => false,
                };
                let mut unique = HashSet::new();
                *schema == 1
                    && version(*schema, *level, *level, app_version)
                    && links
                    && [queries, superseded, unsettled, actions, eligible]
                        .iter()
                        .all(|n| **n <= MAX_COUNT)
                    && *eligible <= *queries
                    && *eligible_opened <= *eligible
                    && u64::from(*eligible_empty) + u64::from(*eligible_failed)
                        <= u64::from(*eligible)
                    && opens.len() <= 72
                    && opens.iter().all(|open| {
                        positive(open.count, 1_000_000)
                            && unique.insert((open.group, open.position))
                    })
            }
            Self::SearchQuery {
                schema,
                level,
                app_version,
                session_id,
                seq,
                query_id,
                attempt,
                since_previous,
                previous_query_id,
                char_count,
                word_count,
                operators,
                ..
            } => {
                version(*schema, *level, 2, app_version)
                    && uuid(session_id)
                    && uuid(query_id)
                    && positive(*seq, 1_000_000)
                    && positive(*attempt, 10_000)
                    && *char_count <= 4096
                    && *word_count <= 4096
                    && since_previous.is_none_or(|n| n <= 30_000)
                    && previous_query_id.as_deref().is_none_or(uuid)
                    && since_previous.is_some() == previous_query_id.is_some()
                    && operators.len() <= 6
                    && operators.iter().copied().collect::<HashSet<_>>().len() == operators.len()
            }
            Self::SearchClick {
                schema,
                level,
                app_version,
                session_id,
                seq,
                query_id,
                attempt,
                kind,
                position,
                id,
                relay_rank,
                below_messages,
                ..
            } => {
                version(*schema, *level, 2, app_version)
                    && uuid(session_id)
                    && uuid(query_id)
                    && positive(*seq, 1_000_000)
                    && positive(*attempt, 10_000)
                    && positive(*position, 10_000)
                    && relay_rank.is_none_or(|n| positive(n, 10_000))
                    && match id {
                        Some(id) => {
                            event_id(id) && *kind == ClickKind::Open && below_messages.is_none()
                        }
                        None => below_messages.is_some() && relay_rank.is_none(),
                    }
            }
        }
    }
}

#[cfg(test)]
mod tests;
