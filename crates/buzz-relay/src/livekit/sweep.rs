//! Reconstruct authority from current Buzz state; RoomService is only presence.
use super::{
    presence::{self, Seat},
    Control, ControlError,
};
use crate::state::AppState;
use buzz_conformance::livekit::{Cause, HuddleAction};
use buzz_db::Scope;
use buzz_huddle_gate::{decide, identity, parse_room, room_name, Name, Parsed, Room};
use futures_util::{stream, StreamExt};
use livekit_protocol::ParticipantInfo;
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

// Bound outstanding RoomService/DB work, including during a mass reconnect.
const CONCURRENCY: usize = 8;
type Mains = HashMap<(String, String), Seat>;

/// The community a room belongs to, if its name is canonical.
pub(super) fn community(room: &Parsed) -> Option<u128> {
    match room {
        Parsed::Ours(Name::Main { community, .. } | Name::Side { community, .. }) => {
            Some(*community)
        }
        Parsed::Foreign | Parsed::Malformed => None,
    }
}

impl Control {
    /// Inspect owned rooms with bounded concurrency, evicting invalid seats.
    /// Foreign rooms are untouched; failures propagate after other evictions.
    pub async fn sweep(&self, state: &AppState) -> Result<(), ControlError> {
        self.sweep_communities(state, &HashSet::from([None])).await
    }

    /// [`Self::sweep`], limited to the rooms of `wanted` unless it holds `None`.
    pub(super) async fn sweep_communities(
        &self,
        state: &AppState,
        wanted: &HashSet<Option<u128>>,
    ) -> Result<(), ControlError> {
        let rooms = self.rooms.list_rooms(vec![]).await.map_err(|error| {
            tracing::warn!(
                operation = "ListRooms",
                error = super::control::service_error(&error),
                "LiveKit RoomService failed"
            );
            ControlError::Unavailable
        })?;
        let pass = Uuid::new_v4().to_string();
        let cause = Cause::Pass(pass.clone());
        let rooms: Vec<_> = rooms
            .into_iter()
            .filter_map(|room| {
                let parsed = parse_room(&self.config.prefix, &room.name);
                let asked = wanted.contains(&None) || wanted.contains(&community(&parsed));
                (asked && !matches!(parsed, Parsed::Foreign)).then_some((room.name, parsed))
            })
            .collect();
        self.emit(HuddleAction::Pass {
            pass: pass.clone(),
            rooms: rooms.iter().map(|(name, _)| name.clone()).collect(),
        });
        let mut failed = false;
        let mut snapshots = Vec::new();
        let mut unlisted = HashSet::new();
        let mut listing = stream::iter(rooms.into_iter().map(|(name, parsed)| async move {
            let result = self.rooms.list_participants(&name).await;
            (name, parsed, result)
        }))
        .buffer_unordered(CONCURRENCY);
        while let Some((name, parsed, result)) = listing.next().await {
            self.trace_listing(&cause, &name, result.as_ref().ok().map(|p| p.as_slice()));
            match result {
                Ok(participants) => snapshots.push((name, parsed, participants)),
                Err(error) => {
                    tracing::warn!(operation = "ListParticipants", room = %name, error = super::control::service_error(&error), "LiveKit RoomService failed");
                    failed = true;
                    unlisted.insert(name);
                }
            }
        }
        let mut unavailable = HashSet::new();
        let mut mains = Mains::new();
        // This map lasts one pass only, not an authority cache or retry ledger.
        let mut main_work = Vec::new();
        for (name, parsed, participants) in &snapshots {
            if let Parsed::Ours(Name::Main { community, huddle }) = parsed {
                for info in participants {
                    main_work.push((name, *community, *huddle, info));
                }
            }
        }
        let mut tasks = Vec::new();
        for (name, community, huddle, info) in main_work {
            let pass = &pass;
            let cause = &cause;
            tasks.push(async move {
                let mut seen = std::borrow::Cow::Borrowed(info);
                let mut verdict = main_seat(state, community, huddle, info).await;
                if matches!(verdict, Ok(None) | Err(ControlError::Denied)) {
                    // The listing can predate a renewal; only a fresh row removes.
                    let (row, rejudged) = self
                        .rejudge_main(state, name, community, huddle, info)
                        .await;
                    verdict = rejudged;
                    seen = std::borrow::Cow::Owned(row);
                }
                let (seat, mut failed) = match verdict {
                    Ok(seat) => (seat, false),
                    Err(ControlError::Unavailable) => {
                        self.trace_unavailable(pass, name, &info.identity);
                        return (name.clone(), info.identity.clone(), None, true, true);
                    }
                    // Gone since the listing: nothing to remove or keep.
                    Err(ControlError::Denied) => {
                        self.trace_unavailable(pass, name, &info.identity);
                        return (name.clone(), info.identity.clone(), None, false, false);
                    }
                };
                if let Some(seat) = &seat {
                    failed |= self
                        .keep_with_timeout(
                            pass,
                            name,
                            &seen,
                            &seat.party,
                            &Room::Main { community, huddle },
                        )
                        .await
                        .is_err();
                } else {
                    self.trace_deny(pass, name, &info.identity);
                    failed |= self.remove(cause, name, &info.identity).await.is_err();
                }
                (name.clone(), info.identity.clone(), seat, failed, false)
            });
        }
        let mut checking = stream::iter(tasks).buffer_unordered(CONCURRENCY);
        while let Some((room, identity, seat, error, unreadable)) = checking.next().await {
            failed |= error;
            if unreadable {
                unavailable.insert((room.clone(), identity.clone()));
            }
            if let Some(seat) = seat {
                mains.insert((room, identity), seat);
            }
        }
        let mut side_work = Vec::new();
        for (name, parsed, participants) in &snapshots {
            if !matches!(parsed, Parsed::Ours(Name::Main { .. })) {
                for info in participants {
                    side_work.push((name, parsed, info));
                }
            }
        }
        let mut tasks = Vec::new();
        for (name, parsed, info) in side_work {
            let pass = &pass;
            let cause = &cause;
            let mains = &mains;
            let unlisted = &unlisted;
            let unavailable = &unavailable;
            tasks.push(async move {
                let unknown =
                    |key: &(String, String)| unlisted.contains(&key.0) || unavailable.contains(key);
                let mut seen = std::borrow::Cow::Borrowed(info);
                let mut verdict = self.judge_side(state, parsed, info, mains, unknown).await;
                if matches!(verdict, Ok(None)) {
                    // Room listings are independent reads, so a main snapshot
                    // can predate a renewal or join its side snapshot shows.
                    // A fresh read may rescue the seat; an unreadable one
                    // defers only what the side row alone does not refuse.
                    // The fallback judges the newest row read: the listed one
                    // only when the side re-read itself failed.
                    let (row, rejudged) = self.rejudge_side(state, parsed, info).await;
                    verdict = match rejudged {
                        Err(ControlError::Unavailable) if !self.within_ceiling(parsed, &row) => {
                            Ok(None)
                        }
                        rejudged => rejudged,
                    };
                    seen = std::borrow::Cow::Owned(row);
                }
                match verdict {
                    Ok(Some((holder, room))) => self
                        .keep_with_timeout(pass, name, &seen, &holder, &room)
                        .await
                        .is_err(),
                    Ok(None) => {
                        self.trace_deny(pass, name, &info.identity);
                        self.remove(cause, name, &info.identity).await.is_err()
                    }
                    Err(error) => {
                        self.trace_unavailable(pass, name, &info.identity);
                        matches!(error, ControlError::Unavailable)
                    }
                }
            });
        }
        let mut checking = stream::iter(tasks).buffer_unordered(CONCURRENCY);
        while let Some(error) = checking.next().await {
            failed |= error;
        }
        if failed {
            Err(ControlError::Unavailable)
        } else {
            Ok(())
        }
    }

    async fn keep_with_timeout(
        &self,
        pass: &str,
        name: &str,
        info: &ParticipantInfo,
        holder: &buzz_huddle_gate::Party,
        room: &Room,
    ) -> Result<(), ControlError> {
        if let Some(update) = presence::timeout_update(info, holder, room) {
            match self
                .rooms
                .update_participant(name, &info.identity, update)
                .await
            {
                Ok(updated)
                    if updated.identity == info.identity
                        && decide(holder, room).is_some_and(|grant| {
                            presence::permissions_match(updated.permission.as_ref(), grant)
                        }) =>
                {
                    self.trace_keep(pass, name, &updated, holder, room);
                }
                result => {
                    let error = result.as_ref().err().map(super::control::service_error);
                    tracing::warn!(
                        operation = "UpdateParticipant",
                        room = name,
                        ?error,
                        "LiveKit timeout permission change was not confirmed"
                    );
                    self.trace_unavailable(pass, name, &info.identity);
                    return Err(ControlError::Unavailable);
                }
            }
        } else {
            self.trace_keep(pass, name, info, holder, room);
        }
        Ok(())
    }

    /// Before removing a main seat, judge a fresh read of exactly that seat,
    /// returning the row judged. `Denied` means it has left.
    async fn rejudge_main(
        &self,
        state: &AppState,
        room: &str,
        community: u128,
        huddle: u128,
        info: &ParticipantInfo,
    ) -> (ParticipantInfo, Result<Option<Seat>, ControlError>) {
        let fresh = match self.rooms.get_participant(room, &info.identity).await {
            Ok(fresh) => fresh,
            Err(error) => {
                let code = super::control::service_error(&error);
                if code != "not_found" {
                    tracing::warn!(
                        operation = "RejudgeMain",
                        room,
                        error = code,
                        "LiveKit RoomService failed"
                    );
                }
                let error = match code {
                    "not_found" => ControlError::Denied,
                    _ => ControlError::Unavailable,
                };
                return (info.clone(), Err(error));
            }
        };
        let verdict = match main_seat(state, community, huddle, &fresh).await {
            Err(ControlError::Denied) => Ok(None),
            verdict => verdict,
        };
        (fresh, verdict)
    }

    /// Judge a side seat against its exact main dependencies: keep, remove
    /// (`Ok(None)`), or defer (`Err`). Known invalidity removes before unknowns defer.
    async fn judge_side(
        &self,
        state: &AppState,
        parsed: &Parsed,
        info: &ParticipantInfo,
        mains: &Mains,
        unknown: impl Fn(&(String, String)) -> bool,
    ) -> Result<Option<(buzz_huddle_gate::Party, Room)>, ControlError> {
        if let Parsed::Ours(Name::Side {
            community,
            huddle,
            agent,
            admission,
        }) = parsed
        {
            let main = room_name(
                &self.config.prefix,
                Name::Main {
                    community: *community,
                    huddle: *huddle,
                },
            );
            let seat = presence::seat(
                info,
                *community,
                chrono::Utc::now().timestamp() as u64,
                true,
            );
            let holder = (main.clone(), info.identity.clone());
            let agent = (main, identity(*agent, *admission));
            let invalid = seat.as_ref().is_none_or(|seat| {
                let holder_invalid = !unknown(&holder)
                    && !mains.get(&holder).is_some_and(|holder| {
                        seat.deadline <= holder.deadline
                            && seat.party.owner == holder.party.owner
                            && seat.parent == holder.parent
                    });
                let agent_invalid = !unknown(&agent)
                    && !mains
                        .get(&agent)
                        .is_some_and(|agent| seat.agent_deadline <= agent.deadline);
                holder_invalid || agent_invalid
            });
            if !invalid && (unknown(&holder) || unknown(&agent)) {
                // A failed listing is unknown; a room absent from ListRooms is not.
                // Unknown/deleted communities still fail closed.
                let community = buzz_core::CommunityId::from_uuid(Uuid::from_u128(*community));
                match state
                    .db
                    .lookup_community_host(Scope::Fleet, community)
                    .await
                {
                    Ok(None) => {}
                    _ => return Err(ControlError::Unavailable),
                }
            }
        }
        match self.side_decision(state, parsed, info, mains).await {
            Err(ControlError::Denied) => Ok(None),
            result => result,
        }
    }

    /// Whether a side seat's own row is within what any main room could
    /// grant it: parseable, unexpired, and permitted no more than `decide`
    /// gives it beside the most generous agent of its room. Outside this, no
    /// main read can rescue it.
    fn within_ceiling(&self, parsed: &Parsed, info: &ParticipantInfo) -> bool {
        let Parsed::Ours(Name::Side {
            community,
            huddle,
            agent,
            admission,
        }) = parsed
        else {
            return false;
        };
        let now = chrono::Utc::now().timestamp() as u64;
        let Some(seat) = presence::seat(info, *community, now, true) else {
            return false;
        };
        let agent = buzz_huddle_gate::Party {
            key: *agent,
            admission: *admission,
            community: *community,
            owner: Some(seat.party.owner.unwrap_or(seat.party.key)),
            authorized: true,
            timed_out: false,
        };
        let holder = buzz_huddle_gate::Party {
            authorized: true,
            ..seat.party
        };
        let room = Room::Side {
            community: *community,
            huddle: *huddle,
            agent,
        };
        decide(&holder, &room)
            .is_some_and(|grant| presence::permissions_match(info.permission.as_ref(), grant))
    }

    /// Before removing a side seat, judge it again on a fresh read of the
    /// seat and then of exactly its two main dependencies, returning the row
    /// it was judged on. Only that read can remove it.
    async fn rejudge_side(
        &self,
        state: &AppState,
        parsed: &Parsed,
        info: &ParticipantInfo,
    ) -> (
        ParticipantInfo,
        Result<Option<(buzz_huddle_gate::Party, Room)>, ControlError>,
    ) {
        let Parsed::Ours(Name::Side {
            community,
            huddle,
            agent,
            admission,
        }) = parsed
        else {
            return (info.clone(), Ok(None));
        };
        let main = room_name(
            &self.config.prefix,
            Name::Main {
                community: *community,
                huddle: *huddle,
            },
        );
        let side = room_name(
            &self.config.prefix,
            Name::Side {
                community: *community,
                huddle: *huddle,
                agent: *agent,
                admission: *admission,
            },
        );
        let unavailable = |room: &str, error: &livekit_api::services::ServiceError| {
            tracing::warn!(
                operation = "RejudgeSide",
                room,
                error = super::control::service_error(error),
                "LiveKit RoomService failed"
            );
            ControlError::Unavailable
        };
        // Read the seat first, then its main room. A renewal writes main
        // before side, so a main read after a side read covers any deadline
        // that side read shows; reading them together does not. Only Buzz
        // authority reads separate these reads from the removal they decide.
        // A seat that has left needs no removal, and a tombstone would only
        // delay its rejoin: `Denied` here means gone, not refused.
        let info = match self.rooms.get_participant(&side, &info.identity).await {
            Ok(fresh) => fresh,
            Err(error) => {
                let error = match super::control::service_error(&error) {
                    "not_found" => ControlError::Denied,
                    _ => unavailable(&side, &error),
                };
                return (info.clone(), Err(error));
            }
        };
        // A seat past its own lease is no seat, whatever its main room says.
        let now = chrono::Utc::now().timestamp() as u64;
        if presence::seat(&info, *community, now, true).is_none() {
            return (info, Ok(None));
        }
        let verdict = async {
            let listed = self
                .rooms
                .list_participants(&main)
                .await
                .map_err(|error| unavailable(&main, &error))?;
            let deps = [info.identity.clone(), identity(*agent, *admission)];
            let mut mains = Mains::new();
            let mut unknown = HashSet::new();
            for dep in listed.iter().filter(|p| deps.contains(&p.identity)) {
                let key = (main.clone(), dep.identity.clone());
                match main_seat(state, *community, *huddle, dep).await {
                    Ok(Some(seat)) => {
                        mains.insert(key, seat);
                    }
                    Ok(None) | Err(ControlError::Denied) => {}
                    Err(ControlError::Unavailable) => {
                        unknown.insert(key);
                    }
                }
            }
            self.judge_side(state, parsed, &info, &mains, |key| unknown.contains(key))
                .await
        }
        .await;
        (info, verdict)
    }

    // Return the exact parties passed to decide so tracing never reauthorizes
    // against a newer snapshot or invents inputs for an early refusal.
    pub(super) async fn side_decision(
        &self,
        state: &AppState,
        parsed: &Parsed,
        info: &ParticipantInfo,
        mains: &Mains,
    ) -> Result<Option<(buzz_huddle_gate::Party, Room)>, ControlError> {
        let Parsed::Ours(Name::Side {
            community,
            huddle,
            agent,
            admission,
        }) = parsed
        else {
            return Ok(None);
        };
        let main = room_name(
            &self.config.prefix,
            Name::Main {
                community: *community,
                huddle: *huddle,
            },
        );
        let holder = mains.get(&(main.clone(), info.identity.clone()));
        let agent = mains.get(&(main, identity(*agent, *admission)));
        let (Some(holder), Some(agent), Some(mut seat)) = (
            holder,
            agent,
            presence::seat(
                info,
                *community,
                chrono::Utc::now().timestamp() as u64,
                true,
            ),
        ) else {
            return Ok(None);
        };
        let now = chrono::Utc::now().timestamp() as u64;
        if holder.deadline <= now
            || agent.deadline <= now
            || seat.deadline > holder.deadline
            || seat.agent_deadline > agent.deadline
            || seat.party.owner != holder.party.owner
            || seat.parent != holder.parent
        {
            return Ok(None);
        }
        // The side owner can regain a microphone only if the holder and
        // the exact agent admission pass their database checks together.
        let peer = presence::timeout_suspended(info).then_some(agent);
        presence::authorize(state, Uuid::from_u128(*huddle), info, &mut seat, peer).await?;
        let room = Room::Side {
            community: *community,
            huddle: *huddle,
            agent: agent.party,
        };
        Ok(presence::permission_ceiling(&seat.party, &room)
            .is_some_and(|grant| presence::permissions_match(info.permission.as_ref(), grant))
            .then_some((seat.party, room)))
    }
}

pub(super) async fn main_seat(
    state: &AppState,
    community: u128,
    huddle: u128,
    info: &ParticipantInfo,
) -> Result<Option<Seat>, ControlError> {
    #[cfg(test)]
    if state.livekit.get().is_some_and(|control| {
        control.unavailable_main.lock().unwrap().as_deref() == Some(&info.identity)
    }) {
        return Err(ControlError::Unavailable);
    }
    let Some(mut seat) = presence::seat(
        info,
        community,
        chrono::Utc::now().timestamp() as u64,
        false,
    ) else {
        return Ok(None);
    };
    presence::authorize(state, Uuid::from_u128(huddle), info, &mut seat, None).await?;
    Ok(
        presence::permission_ceiling(&seat.party, &Room::Main { community, huddle })
            .is_some_and(|grant| presence::permissions_match(info.permission.as_ref(), grant))
            .then_some(seat),
    )
}
