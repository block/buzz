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

/// Whether the person follows a thread, set with `set_follow`.
///
/// Waits on product answers (see `docs/buzz-v1-activity.md`, "Thread
/// follows"): an unfollowed thread is stored as `muted`, so it is never unread
/// but a mention in it still counts; and `auto` exists to hand a thread back to
/// the engagement rule.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Follow {
    /// Listed, and unread when its newest reply is someone else's and after
    /// the read position, with no 30-day engagement window.
    Followed,
    /// Never unread; mentions are still counted. Stored as `muted`. `invalid`
    /// on a DM thread, since an unfollow never silences a DM.
    Unfollowed,
    /// Back to the default: listed and unread while the person is part of it.
    Auto,
}

impl Follow {
    /// The follow a thread's stored state means.
    pub(super) fn of_stored(state: &str) -> Self {
        match state {
            FOLLOWED => Follow::Followed,
            "muted" => Follow::Unfollowed,
            _ => Follow::Auto,
        }
    }

    /// The stored state.
    pub fn stored(self) -> &'static str {
        match self {
            Follow::Followed => FOLLOWED,
            Follow::Unfollowed => ReadState::Muted.as_str(),
            Follow::Auto => ReadState::Default.as_str(),
        }
    }
}

/// How far ahead of the relay's clock a follow's `at` may be: the clock error
/// NIP-98 allows the request that carries it.
pub const MAX_FOLLOW_LEAD_SECONDS: i64 = 120;

/// The stored state of a followed thread. Only `set_follow` writes it, and
/// the list reports it as state `default` with `follow: "followed"`, so a
/// client that predates follows never meets an unknown state.
pub const FOLLOWED: &str = "followed";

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
    /// `carry_state`, `set_state` or `set_follow` of any kind leaves it open.
    /// After their first mark or unread it changes nothing, so a carryover
    /// retried late cannot undo what they did since.
    CarryUnread {
        /// Channel or canonical thread unread under NIP-RS.
        target: ReadTarget,
    },
    /// One-time carryover of mute state from an older client: sets `state`
    /// only if this context has never had an explicit `set_state` (or
    /// `set_follow`) recorded (`state_set_at IS NULL`). Leaves `state_set_at`
    /// unset and leaves the NIP-RS unread carryover open.
    /// Advertised as `buzz-v1-carry-state` in NIP-11 `supported_extensions`.
    CarryState {
        /// Channel or canonical thread.
        target: ReadTarget,
        /// The carried state.
        state: ReadState,
    },
    /// Mute or reset a context. On a followed thread either one ends the
    /// follow.
    SetState {
        /// Channel or canonical thread.
        target: ReadTarget,
        /// The new state.
        state: ReadState,
    },
    /// Follow, unfollow or reset a thread. A channel target is `invalid`, and
    /// so is an unfollow of a DM thread. `blocked` in a channel the person is
    /// not a member of, whose threads they are never shown.
    /// Advertised as `buzz-v1-thread-follow` in NIP-11 `supported_extensions`.
    SetFollow {
        /// Canonical thread; `root_id` is required.
        target: ReadTarget,
        /// The new follow.
        follow: Follow,
        /// When the person chose it, Unix seconds. With it the choice applies
        /// only over an older one, so a late import or retry never undoes a
        /// newer choice; of two in the same second an unfollow wins. More than
        /// [`MAX_FOLLOW_LEAD_SECONDS`] ahead of the relay is `invalid`.
        /// Without it the choice always applies, as made now.
        /// Advertised as `buzz-v1-follow-sync` in NIP-11 `supported_extensions`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at: Option<u32>,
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
            | ReadIntent::CarryState { target, .. }
            | ReadIntent::SetState { target, .. }
            | ReadIntent::SetFollow { target, .. } => target,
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
    /// Whether a thread intent also changed its conversation's unread, by
    /// moving the thread's position across the broadcast reply the
    /// conversation shows as its preview.
    pub conversation: bool,
}

impl IntentResult {
    /// A blocked intent, which changed nothing.
    pub const BLOCKED: Self = Self {
        outcome: IntentOutcome::Blocked,
        changed: false,
        conversation: false,
    };
    /// An invalid intent, which changed nothing.
    pub const INVALID: Self = Self {
        outcome: IntentOutcome::Invalid,
        changed: false,
        conversation: false,
    };

    /// A committed intent.
    pub const fn applied(changed: bool) -> Self {
        Self {
            outcome: IntentOutcome::Applied,
            changed,
            conversation: false,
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
        assert!(matches!(
            parse(json!({"type":"set_follow","target":target,"follow":"followed"})),
            Ok(ReadIntent::SetFollow {
                follow: Follow::Followed,
                ..
            })
        ));
        assert!(parse(json!({"type":"set_follow","target":target,"follow":"on"})).is_err());
        assert!(parse(json!({"type":"set_follow","target":target})).is_err());
        let at = |at: serde_json::Value| json!({"type":"set_follow","target":target,"follow":"followed","at":at});
        assert!(matches!(
            parse(at(json!(0))),
            Ok(ReadIntent::SetFollow { at: Some(0), .. })
        ));
        for bad in [json!(-1), json!(1.5), json!("1"), json!(4_294_967_296_u64)] {
            assert!(parse(at(bad)).is_err());
        }
        // The follow is not a state: `set_state` and `carry_state` keep their two values.
        assert!(parse(json!({"type":"set_state","target":target,"state":"followed"})).is_err());
        assert!(matches!(
            parse(json!({"type":"carry_state","target":target,"state":"muted"})),
            Ok(ReadIntent::CarryState {
                state: ReadState::Muted,
                ..
            })
        ));
        assert!(matches!(
            parse(json!({"type":"carry_state","target":target,"state":"default"})),
            Ok(ReadIntent::CarryState {
                state: ReadState::Default,
                ..
            })
        ));
        assert!(parse(json!({"type":"carry_state","target":target,"state":"followed"})).is_err());
        assert!(parse(json!({"type":"carry_state","target":target})).is_err());
        assert!(parse(
            json!({"type":"carry_state","target":target,"state":"muted","message_id":"ab"})
        )
        .is_err());
    }
}
