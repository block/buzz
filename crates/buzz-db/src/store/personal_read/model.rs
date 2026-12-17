use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Maximum independent operations in one HTTP request.
pub const MAX_INTENTS: usize = 100;
/// Default unread-tracking duration, not event or encrypted NIP-RS retention.
pub const DEFAULT_RETENTION_SECONDS: u32 = 30 * 24 * 60 * 60;
/// Message kinds that count as activity and can be unread or marked through
/// (not edits or reactions).
pub const ELIGIBLE_KINDS: [i32; 4] = [9, 40002, 45001, 45003];

/// The 32 bytes of a 64-character hex event id; `None` for anything else.
pub fn parse_event_id(value: &str) -> Option<[u8; 32]> {
    if value.len() != 64 || value.bytes().any(|b| !b.is_ascii_hexdigit()) {
        return None;
    }
    hex::decode(value).ok()?.try_into().ok()
}

/// A channel or canonical thread; absence of a root denotes only the channel timeline.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(deny_unknown_fields)]
pub struct ReadTarget {
    /// Channel UUID, interpreted only in the authenticated community.
    pub channel_id: Uuid,
    /// Canonical thread-root event ID, when targeting one thread.
    pub root_id: Option<String>,
}

/// How much of a conversation or thread reaches the person.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReadState {
    /// A conversation is unread on any new message; a thread while the
    /// person is part of it.
    Default,
    /// Never unread; mentions are still counted.
    Muted,
}

impl ReadState {
    /// The stored and wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            ReadState::Default => "default",
            ReadState::Muted => "muted",
        }
    }
}

/// Fixed operands make retries converge without a server operation journal.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReadIntent {
    /// Advance a context through one fixed message, including equal
    /// arrivals, and clear a manual unread. The position never moves back.
    MarkThrough {
        /// Channel or canonical thread being marked.
        target: ReadTarget,
        /// Fixed anchor; retry must not substitute the latest message.
        message_id: String,
    },
    /// Read one message without moving the context's read position. Only
    /// what the list draws per message changes: a mention of the person
    /// stops being unread. For a message that does not tag them the intent is
    /// still applied: it changes nothing the list draws, but takes the next
    /// counter value and, like any mark, closes the NIP-RS carryover.
    MarkRead {
        /// Channel or canonical thread the message belongs to.
        target: ReadTarget,
        /// The message read.
        message_id: String,
    },
    /// Flag a context unread until the next `mark_through`. With a message,
    /// also move the read position back to just before it, if it had
    /// passed it: that message and everything after it is unread again,
    /// mentions included. Nothing before it is read by this.
    MarkUnread {
        /// Channel or canonical thread being flagged.
        target: ReadTarget,
        /// The first message to show unread.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message_id: Option<String>,
    },
    /// The one-time carryover of NIP-RS unread state at the switch to
    /// `/buzz/v1`: flag a context unread, as `MarkUnread` without a message
    /// does, but only while the person has made no mark or unread here; a
    /// `set_state` of any kind leaves it open. After their first mark or
    /// unread it changes nothing, so a carryover retried late cannot undo what
    /// they did since.
    CarryUnread {
        /// Channel or canonical thread unread under NIP-RS.
        target: ReadTarget,
    },
    /// Follow, mute or reset a context.
    SetState {
        /// Channel or canonical thread.
        target: ReadTarget,
        /// The new state.
        state: ReadState,
    },
}

impl ReadIntent {
    /// The context the intent changes.
    pub fn target(&self) -> &ReadTarget {
        match self {
            ReadIntent::MarkThrough { target, .. }
            | ReadIntent::MarkRead { target, .. }
            | ReadIntent::MarkUnread { target, .. }
            | ReadIntent::CarryUnread { target }
            | ReadIntent::SetState { target, .. } => target,
        }
    }
}

/// Outcome for one independent transaction, never acknowledged before commit.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum IntentOutcome {
    /// The intent committed.
    Applied,
    /// Missing and forbidden contexts deliberately share one outcome.
    Blocked,
    /// Invalid operands; no changes committed for this intent.
    Invalid,
}

/// What one intent did: its wire outcome, and whether it changed read state
/// another device can observe. The wire outcome says only `applied` for a
/// repeat that left everything as it was, so a caller that tells the person's
/// other devices uses `changed`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IntentResult {
    /// What the wire reports.
    pub outcome: IntentOutcome,
    /// Whether the intent left read state different from before: a position,
    /// state or unread flag, or a mention's read state. Always false unless
    /// `outcome` is `Applied`.
    pub changed: bool,
}

impl IntentResult {
    /// A blocked intent, which changed nothing.
    pub const BLOCKED: Self = Self {
        outcome: IntentOutcome::Blocked,
        changed: false,
    };
    /// An invalid intent, which changed nothing.
    pub const INVALID: Self = Self {
        outcome: IntentOutcome::Invalid,
        changed: false,
    };

    /// A committed intent.
    pub const fn applied(changed: bool) -> Self {
        Self {
            outcome: IntentOutcome::Applied,
            changed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn intents_parse_strictly() {
        let target = json!({"channel_id": Uuid::nil()});
        let parse = |value: serde_json::Value| serde_json::from_value::<ReadIntent>(value);
        assert!(matches!(
            parse(json!({"type":"mark_unread","target":target})),
            Ok(ReadIntent::MarkUnread {
                message_id: None,
                ..
            })
        ));
        assert!(matches!(
            parse(json!({"type":"mark_unread","target":target,"message_id":"ab"})),
            Ok(ReadIntent::MarkUnread {
                message_id: Some(_),
                ..
            })
        ));
        assert!(matches!(
            parse(json!({"type":"mark_read","target":target,"message_id":"ab"})),
            Ok(ReadIntent::MarkRead { .. })
        ));
        assert!(parse(json!({"type":"mark_read","target":target})).is_err());
        assert!(matches!(
            parse(json!({"type":"carry_unread","target":target})),
            Ok(ReadIntent::CarryUnread { .. })
        ));
        assert!(parse(json!({"type":"carry_unread","target":target,"message_id":"ab"})).is_err());
    }
}
