//! What push reads of `/buzz/v1` read state: where each matched message sits
//! (its thread, its channel timeline, or both) and which of those scopes each
//! lease author muted, followed or took part in lately. A thread unfollowed
//! with `set_follow` is stored as `muted` too (see `docs/buzz-v1-activity.md`,
//! Thread follows).

use std::collections::{HashMap, HashSet};

use super::*;

/// The thread a reply sits in, by the activity writer's rule: a reply at
/// depth 1 or more whose root is not itself. A depth-1 reply broadcast to the
/// channel sits in the channel timeline as well.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplyPlace {
    /// The channel the thread is in.
    pub channel_id: Uuid,
    /// The thread's root event id.
    pub root_id: Vec<u8>,
    /// A depth-1 reply also shown in the channel timeline.
    pub broadcast: bool,
    /// The author of the message this reply answers, when the reply earns
    /// attention: answering someone makes them part of the thread, as the
    /// activity writer records it, but that record lands after the reply
    /// commits, so push reads it from the reply itself.
    pub answers: Option<Vec<u8>>,
}

/// One batch's read state for push.
#[derive(Debug, Default)]
pub struct PushReadState {
    /// Where each reply in the batch sits, by event id. A message missing
    /// here sits in its channel timeline only.
    pub replies: HashMap<Vec<u8>, ReplyPlace>,
    /// Muted `(channel, actor, root_id)` scopes; an empty `root_id` is the
    /// channel timeline.
    pub muted: HashSet<(Uuid, Vec<u8>, Vec<u8>)>,
    /// `(channel, actor, root_id)` threads that stay awake in a muted
    /// channel: followed, or not muted and taken part in within the activity
    /// list's horizon ([`crate::store::activity::HORIZON_SECONDS`]).
    pub awake: HashSet<(Uuid, Vec<u8>, Vec<u8>)>,
}

impl PushReadState {
    /// Whether every scope `event_id` sits in is quiet for `actor`. A channel
    /// timeline is quiet when muted. A thread is quiet when muted (or
    /// unfollowed), or when its channel is muted and the thread is not awake
    /// for `actor` (followed, taken part in lately, or this reply answers
    /// them). A message outside any channel has no read state, so it is never
    /// quiet.
    pub fn quiet_for(&self, channel: Option<Uuid>, event_id: &[u8], actor: &[u8]) -> bool {
        let Some(channel) = channel else {
            return false;
        };
        let key = |root: &[u8]| (channel, actor.to_vec(), root.to_vec());
        let channel_muted = self.muted.contains(&key(&[]));
        let Some(place) = self.replies.get(event_id) else {
            return channel_muted;
        };
        let thread = key(&place.root_id);
        let awake = self.awake.contains(&thread) || place.answers.as_deref() == Some(actor);
        let thread_quiet = self.muted.contains(&thread) || (channel_muted && !awake);
        thread_quiet && (!place.broadcast || channel_muted)
    }
}

/// Where each reply among `event_ids` in the scope's channels sits, and whom
/// it answers. Top-level messages have no row.
async fn reply_places(
    connection: &mut sqlx::PgConnection,
    scope: &Scope,
    event_ids: &[Vec<u8>],
) -> Result<HashMap<Vec<u8>, ReplyPlace>> {
    let (community, channels) = scope.channels_key()?;
    sqlx::query(
        "SELECT t.event_id, t.channel_id, t.root_event_id, \
            t.depth = 1 AND t.broadcast AS broadcast, \
            CASE WHEN NOT EXISTS (SELECT 1 FROM jsonb_array_elements(e.tags) a \
                WHERE a->>0 = 'audience' AND a->>1 = 'agents') THEN p.pubkey END AS answers \
         FROM thread_metadata t \
         LEFT JOIN events e ON e.community_id = $1 AND e.created_at = t.event_created_at \
           AND e.id = t.event_id \
         LEFT JOIN events p ON p.community_id = $1 AND p.created_at = t.parent_event_created_at \
           AND p.id = t.parent_event_id \
         WHERE t.community_id = $1 AND t.channel_id = ANY($2) AND t.event_id = ANY($3) \
           AND t.depth >= 1 AND t.root_event_id IS NOT NULL AND t.root_event_id <> t.event_id",
    )
    .bind(community.as_uuid())
    .bind(channels)
    .bind(event_ids)
    .fetch_all(connection)
    .await?
    .into_iter()
    .map(|row| {
        Ok((
            row.try_get("event_id")?,
            ReplyPlace {
                channel_id: row.try_get("channel_id")?,
                root_id: row.try_get("root_event_id")?,
                broadcast: row.try_get("broadcast")?,
                answers: row.try_get("answers")?,
            },
        ))
    })
    .collect()
}

/// The `(channel, root_id)` scopes a batch's messages sit in: each channel's
/// timeline (an empty `root_id`), and each reply's thread.
fn batch_scopes(channels: &[Uuid], replies: &HashMap<Vec<u8>, ReplyPlace>) -> Vec<(Uuid, Vec<u8>)> {
    let mut scopes: Vec<(Uuid, Vec<u8>)> = channels
        .iter()
        .map(|channel| (*channel, Vec::new()))
        .chain(
            replies
                .values()
                .map(|place| (place.channel_id, place.root_id.clone())),
        )
        .collect();
    scopes.sort_unstable();
    scopes.dedup();
    scopes
}

/// The rows `actors` hold on exactly the given `(channel, root_id)` scopes
/// that are muted, or keep a thread awake (followed, or taken part in within
/// the activity list's horizon), as `((channel, actor, root_id), awake)`. A
/// taken-part row is read only where its actor muted the channel, the one
/// place it matters, so busy unmuted threads add no rows. The activity writer
/// records a person's own reply a moment after it commits, so another reply
/// matched in that moment does not see it yet; a reply answering them does
/// not wait on that (see [`ReplyPlace::answers`]).
async fn scope_states(
    connection: &mut sqlx::PgConnection,
    community: CommunityId,
    actors: &[Vec<u8>],
    scopes: &[(Uuid, Vec<u8>)],
) -> Result<Vec<((Uuid, Vec<u8>, Vec<u8>), bool)>> {
    let (channels, roots): (Vec<Uuid>, Vec<Vec<u8>>) = scopes.iter().cloned().unzip();
    sqlx::query(
        "SELECT f.channel_id, f.actor, f.root_id, f.state <> 'muted' AS awake \
         FROM personal_read_frontiers f \
         JOIN UNNEST($3::uuid[], $4::bytea[]) AS s(channel_id, root_id) \
           ON f.channel_id = s.channel_id AND f.root_id = s.root_id \
         WHERE f.community_id = $1 AND f.actor = ANY($2) \
           AND (f.state IN ('muted', 'followed') \
             OR (f.root_id <> ''::bytea \
               AND f.engaged_at >= now() - make_interval(secs => $5) \
               AND EXISTS (SELECT 1 FROM personal_read_frontiers m \
                 WHERE m.community_id = $1 AND m.actor = f.actor \
                   AND m.channel_id = f.channel_id AND m.root_id = ''::bytea \
                   AND m.state = 'muted')))",
    )
    .bind(community.as_uuid())
    .bind(actors)
    .bind(&channels)
    .bind(&roots)
    .bind(crate::store::activity::HORIZON_SECONDS as f64)
    .fetch_all(connection)
    .await?
    .into_iter()
    .map(|row| {
        Ok((
            (
                row.try_get("channel_id")?,
                row.try_get("actor")?,
                row.try_get("root_id")?,
            ),
            row.try_get("awake")?,
        ))
    })
    .collect()
}

impl Db {
    /// Load the batch's `/buzz/v1` read state for push filtering: two
    /// statements on one connection. Only muted rows and the rows that keep a
    /// thread awake are read, and only on the scopes the batch's messages sit
    /// in (each channel's timeline and each reply's thread) for the given
    /// actors, so the result is bounded by those people's rows there. Callers pass only the lease authors a
    /// mute can matter for: a non-member reaches a wake only by a mention,
    /// which a mute never holds back.
    ///
    /// Scope: [`Scope::Channels`], the batch's channels. A cross-actor read:
    /// it reads the given lease authors' muted rows in those channels.
    #[datastore_span(name = "push_read_state", system = "postgresql")]
    pub async fn push_read_state(
        &self,
        scope: Scope,
        event_ids: &[Vec<u8>],
        actors: &[Vec<u8>],
    ) -> Result<PushReadState> {
        let (community, channels) = scope.channels_key()?;
        if channels.is_empty() || actors.is_empty() {
            return Ok(PushReadState::default());
        }
        let mut connection = acquire_operation_connection(
            &self.pool,
            crate::observability::WriterOperation::Maintenance,
        )
        .await?;
        let replies = reply_places(&mut connection, &scope, event_ids).await?;
        let scopes = batch_scopes(channels, &replies);
        let (awake, muted) = scope_states(&mut connection, community, actors, &scopes)
            .await?
            .into_iter()
            .partition::<Vec<_>, _>(|(_, awake)| *awake);
        let keys = |rows: Vec<(_, bool)>| rows.into_iter().map(|(key, _)| key).collect();
        Ok(PushReadState {
            replies,
            muted: keys(muted),
            awake: keys(awake),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACTOR: &[u8] = &[7; 32];
    const ROOT: &[u8] = &[1; 32];
    const TOP: &[u8] = &[2; 32];
    const REPLY: &[u8] = &[3; 32];
    const BROADCAST: &[u8] = &[4; 32];

    fn state(channel: Uuid, muted_roots: &[&[u8]], awake_roots: &[&[u8]]) -> PushReadState {
        let keys = |roots: &[&[u8]]| {
            roots
                .iter()
                .map(|root| (channel, ACTOR.to_vec(), root.to_vec()))
                .collect()
        };
        PushReadState {
            replies: HashMap::from([
                (
                    REPLY.to_vec(),
                    ReplyPlace {
                        channel_id: channel,
                        root_id: ROOT.to_vec(),
                        broadcast: false,
                        answers: None,
                    },
                ),
                (
                    BROADCAST.to_vec(),
                    ReplyPlace {
                        channel_id: channel,
                        root_id: ROOT.to_vec(),
                        broadcast: true,
                        answers: None,
                    },
                ),
            ]),
            muted: keys(muted_roots),
            awake: keys(awake_roots),
        }
    }

    /// Each message is quiet only when every scope it sits in is quiet, and
    /// a channel mute quiets the threads in it that are not awake for the
    /// actor. Mutations: drop the awake override → RED (awake thread under a
    /// muted channel); keep channel mutes out of threads → RED (reply under a
    /// muted channel); let either scope quiet a broadcast reply → RED.
    #[test]
    fn a_message_is_quiet_only_where_all_its_scopes_are_quiet() {
        let channel = Uuid::new_v4();
        let none: &[&[u8]] = &[];
        let timeline: &[u8] = &[];
        // (muted, awake, [top-level, reply, broadcast reply])
        type Roots<'a> = &'a [&'a [u8]];
        let cases: [(Roots, Roots, [bool; 3]); 6] = [
            (none, none, [false, false, false]),
            (&[timeline], none, [true, true, true]),
            (&[ROOT], none, [false, true, false]),
            (&[timeline, ROOT], none, [true, true, true]),
            (&[timeline], &[ROOT], [true, false, false]),
            (none, &[ROOT], [false, false, false]),
        ];
        for (muted, awake, expected) in cases {
            let state = state(channel, muted, awake);
            let quiet = |event: &[u8]| state.quiet_for(Some(channel), event, ACTOR);
            assert_eq!(
                [quiet(TOP), quiet(REPLY), quiet(BROADCAST)],
                expected,
                "muted {muted:?}, awake {awake:?}: top-level, reply, broadcast reply"
            );
        }
    }

    /// A reply that answers the actor keeps its thread awake in a muted
    /// channel, though their part in it is not recorded yet, but not in a
    /// thread they muted. Mutations: drop the answer rule → RED (the answer
    /// goes quiet); let it beat a thread mute → RED.
    #[test]
    fn a_reply_answering_the_actor_keeps_its_thread_awake() {
        let channel = Uuid::new_v4();
        let timeline: &[u8] = &[];
        let answered = |muted: &[&[u8]], whom: &[u8]| {
            let mut state = state(channel, muted, &[]);
            if let Some(place) = state.replies.get_mut(REPLY) {
                place.answers = Some(whom.to_vec());
            }
            state.quiet_for(Some(channel), REPLY, ACTOR)
        };
        assert!(!answered(&[timeline], ACTOR), "answers me, channel muted");
        assert!(answered(&[timeline], &[8; 32]), "answers someone else");
        assert!(
            answered(&[timeline, ROOT], ACTOR),
            "answers me, thread muted"
        );
    }

    #[test]
    fn mutes_are_per_actor_and_channel_and_need_a_channel() {
        let channel = Uuid::new_v4();
        let state = state(channel, &[&[]], &[]);
        assert!(state.quiet_for(Some(channel), TOP, ACTOR));
        assert!(
            !state.quiet_for(Some(channel), TOP, &[8; 32]),
            "other actor"
        );
        assert!(
            !state.quiet_for(Some(Uuid::new_v4()), TOP, ACTOR),
            "other channel"
        );
        assert!(!state.quiet_for(None, TOP, ACTOR), "no channel");
    }

    /// The lookup reads each channel's timeline once and each reply's thread
    /// once, never every root crossed with every channel.
    #[test]
    fn batch_scopes_are_each_timeline_and_each_reply_thread() {
        let (first, second) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let replies = state(first, &[], &[]).replies;
        assert_eq!(
            batch_scopes(&[second, first], &replies),
            [
                (first, Vec::new()),
                (first, ROOT.to_vec()),
                (second, Vec::new())
            ]
        );
    }
}
