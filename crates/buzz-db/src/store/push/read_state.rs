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
        quiet_reply(
            channel_muted,
            self.muted.contains(&thread),
            awake,
            place.broadcast,
        )
    }
}

fn quiet_reply(channel_muted: bool, thread_muted: bool, awake: bool, broadcast: bool) -> bool {
    (thread_muted || (channel_muted && !awake)) && (!broadcast || channel_muted)
}

// One event and one author at final revalidation. Join only the two exact
// frontier keys and the parent of this reply. A mention needs none of this.
pub(super) const MUTE_COLUMNS: &str = r#",
    COALESCE(c.state = 'muted', false) AS channel_muted,
    CASE WHEN t.event_id IS NOT NULL THEN t.depth = 1 AND t.broadcast END AS broadcast,
    COALESCE(f.state = 'muted', false) AS thread_muted,
    COALESCE(f.state = 'followed' OR f.engaged_at >= now() - make_interval(secs => $4)
        OR (p.pubkey = o.author AND NOT EXISTS (
            SELECT 1 FROM jsonb_array_elements(e.tags) a
            WHERE a->>0 = 'audience' AND a->>1 = 'agents')), false) AS awake
"#;
pub(super) const MUTE_JOINS: &str = r#"
    LEFT JOIN thread_metadata t ON t.community_id = o.community_id
        AND t.channel_id = e.channel_id AND t.event_created_at = e.created_at
        AND t.event_id = e.id AND t.depth >= 1 AND t.root_event_id <> e.id
    LEFT JOIN personal_read_frontiers c ON c.community_id = o.community_id
        AND c.actor = o.author AND c.channel_id = e.channel_id AND c.root_id = ''::bytea
    LEFT JOIN personal_read_frontiers f ON f.community_id = o.community_id
        AND f.actor = o.author AND f.channel_id = e.channel_id AND f.root_id = t.root_event_id
    LEFT JOIN events p ON p.community_id = o.community_id
        AND p.created_at = t.parent_event_created_at AND p.id = t.parent_event_id
"#;

pub(super) fn quiet_at_send(row: &sqlx::postgres::PgRow) -> Result<bool> {
    let channel_muted = row.try_get("channel_muted")?;
    let Some(broadcast) = row.try_get::<Option<bool>, _>("broadcast")? else {
        return Ok(channel_muted);
    };
    Ok(quiet_reply(
        channel_muted,
        row.try_get("thread_muted")?,
        row.try_get("awake")?,
        broadcast,
    ))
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
            CASE WHEN NOT EXISTS (SELECT 1 FROM jsonb_array_elements(CASE WHEN jsonb_typeof(e.tags) = 'array' THEN e.tags ELSE '[]'::jsonb END) a \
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

/// A lease author whose filters matched a message and whose wake depends on
/// their read state: the message's channel, its id, and the author.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ReadStateProbe {
    /// The channel the message is in.
    pub channel_id: Uuid,
    /// The message's event id.
    pub event_id: Vec<u8>,
    /// The lease author.
    pub actor: Vec<u8>,
}

/// Each `(channel, root_id, actor)` to read: a probe's channel timeline (an
/// empty `root_id`) and, for a reply, its thread, for that probe's author
/// only. Each is one primary-key lookup.
fn probe_scopes(
    probes: &[ReadStateProbe],
    replies: &HashMap<Vec<u8>, ReplyPlace>,
) -> (Vec<Uuid>, Vec<Vec<u8>>, Vec<Vec<u8>>) {
    let mut scopes: Vec<(Uuid, Vec<u8>, Vec<u8>)> = probes
        .iter()
        .flat_map(|probe| {
            let thread = replies
                .get(&probe.event_id)
                .map(|place| (place.channel_id, place.root_id.clone(), probe.actor.clone()));
            std::iter::once((probe.channel_id, Vec::new(), probe.actor.clone())).chain(thread)
        })
        .collect();
    scopes.sort_unstable();
    scopes.dedup();
    let mut columns = (Vec::new(), Vec::new(), Vec::new());
    for (channel, root, actor) in scopes {
        columns.0.push(channel);
        columns.1.push(root);
        columns.2.push(actor);
    }
    columns
}

/// The rows the probes' authors hold on exactly their probes' scopes that are
/// muted, or keep a thread awake (followed, or taken part in within the
/// activity list's horizon), as `((channel, actor, root_id), awake)`, in the
/// scope's channels only. A taken-part row is read only where its actor muted the channel, the one
/// place it matters, so busy unmuted threads add no rows. The activity writer
/// records a person's own reply a moment after it commits, so another reply
/// matched in that moment does not see it yet; a reply answering them does
/// not wait on that (see [`ReplyPlace::answers`]).
async fn scope_states(
    connection: &mut sqlx::PgConnection,
    scope: &Scope,
    scopes: (Vec<Uuid>, Vec<Vec<u8>>, Vec<Vec<u8>>),
) -> Result<Vec<((Uuid, Vec<u8>, Vec<u8>), bool)>> {
    let (community, allowed) = scope.channels_key()?;
    let (channels, roots, actors) = scopes;
    sqlx::query(
        "SELECT f.channel_id, f.actor, f.root_id, f.state <> 'muted' AS awake \
         FROM UNNEST($2::uuid[], $3::bytea[], $4::bytea[]) AS s(channel_id, root_id, actor) \
         JOIN personal_read_frontiers f ON f.community_id = $1 AND f.actor = s.actor \
           AND f.channel_id = s.channel_id AND f.root_id = s.root_id \
           AND f.channel_id = ANY($6) \
         WHERE (f.state IN ('muted', 'followed') \
             OR (f.root_id <> ''::bytea \
               AND f.engaged_at >= now() - make_interval(secs => $5) \
               AND EXISTS (SELECT 1 FROM personal_read_frontiers m \
                 WHERE m.community_id = $1 AND m.actor = f.actor \
                   AND m.channel_id = f.channel_id AND m.root_id = ''::bytea \
                   AND m.state = 'muted')))",
    )
    .bind(community.as_uuid())
    .bind(&channels)
    .bind(&roots)
    .bind(&actors)
    .bind(crate::store::activity::HORIZON_SECONDS as f64)
    .bind(allowed)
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
    /// Load the `/buzz/v1` read state push filtering needs for `probes`: two
    /// statements on one connection. Only muted rows and the rows that keep a
    /// thread awake are read, and only for each probe's author on the scopes
    /// its message sits in (its channel timeline and, for a reply, its
    /// thread). Callers pass only lease authors whose filters matched and
    /// whose wake a mute can hold back: a message that tags its reader never
    /// needs this.
    ///
    /// Scope: [`Scope::Channels`], the probes' channels; a probe in any other
    /// channel reads nothing. A cross-actor read: it reads the given lease
    /// authors' rows on their probes' scopes.
    #[datastore_span(name = "push_read_state", system = "postgresql")]
    pub async fn push_read_state(
        &self,
        scope: Scope,
        probes: &[ReadStateProbe],
        deadline: tokio::time::Instant,
    ) -> Result<PushReadState> {
        let (_, channels) = scope.channels_key()?;
        if channels.is_empty() || probes.is_empty() {
            return Ok(PushReadState::default());
        }
        let mut connection = acquire_operation_connection(
            &self.pool,
            crate::observability::WriterOperation::Maintenance,
        )
        .await?;
        let mut event_ids: Vec<Vec<u8>> =
            probes.iter().map(|probe| probe.event_id.clone()).collect();
        event_ids.sort_unstable();
        event_ids.dedup();
        use sqlx::Connection as _;
        let mut tx = connection.begin().await?;
        set_mute_timeout(&mut tx, deadline).await?;
        let replies = reply_places(&mut tx, &scope, &event_ids).await?;
        let scopes = probe_scopes(probes, &replies);
        set_mute_timeout(&mut tx, deadline).await?;
        let (awake, muted) = scope_states(&mut tx, &scope, scopes)
            .await?
            .into_iter()
            .partition::<Vec<_>, _>(|(_, awake)| *awake);
        tx.commit().await?;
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

    /// Each probe reads only its own author's rows, on its message's channel
    /// timeline and, for a reply, its thread; each scope once. Mutations:
    /// pair an author with another probe's scopes → RED (alice reads the
    /// second channel, bob the first's thread); skip reply threads → RED.
    #[test]
    fn probes_read_only_their_own_scopes() {
        let (first, second) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let (alice, bob) = (vec![1u8; 32], vec![2u8; 32]);
        let replies = state(first, &[], &[]).replies;
        let probe = |channel_id, event: &[u8], actor: &Vec<u8>| ReadStateProbe {
            channel_id,
            event_id: event.to_vec(),
            actor: actor.clone(),
        };
        let probes = [
            probe(first, TOP, &alice),
            probe(first, REPLY, &alice),
            probe(first, BROADCAST, &alice),
            probe(first, TOP, &bob),
            probe(second, TOP, &bob),
        ];
        let (channels, roots, actors) = probe_scopes(&probes, &replies);
        let scopes: Vec<(Uuid, Vec<u8>, Vec<u8>)> = channels
            .into_iter()
            .zip(roots)
            .zip(actors)
            .map(|((channel, root), actor)| (channel, root, actor))
            .collect();
        assert_eq!(
            scopes,
            [
                (first, Vec::new(), alice.clone()),
                (first, Vec::new(), bob.clone()),
                (first, ROOT.to_vec(), alice),
                (second, Vec::new(), bob),
            ]
        );
    }
}
