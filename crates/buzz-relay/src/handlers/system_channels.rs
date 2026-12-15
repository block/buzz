//! Query scope for channels that a read reaches only by naming them.
//!
//! The implicit channel set of a query, from `get_accessible_channel_ids`,
//! holds only the legacy channel types
//! ([`buzz_core::channel::LEGACY_CHANNEL_TYPES`]). It leaves out system
//! channels (`channel_type = 'system'`, which exist only for access control)
//! and every type added later. These are **named-only** channels. A filter
//! adds the named-only channels that the reader can read (member, or open)
//! only when it names them:
//!
//! - `#h` lists the channel, on any kinds;
//! - `#d` lists the channel, on a filter whose kinds are all 39000–39003.
//!
//! A filter whose kinds are all 39000–39003 also opts in to every readable
//! **system** channel when it has `#t:["system"]` (the channel type tag) or
//! any `#P` (the creator tag). The filter then matches as usual, so
//! `{kinds:[39000], #P:[creator], #t:[label]}` finds one creator's labeled
//! channel, system or not. Existing clients send neither on these kinds. In
//! the same way, `#t:["group"]` opts in to every readable **group** (and `#P`
//! does not). An opt-in never adds a channel of another named-only type: each
//! new type needs its own opt-in.
//!
//! The addition is per filter. Another filter in the same request keeps the
//! implicit set, so naming one channel cannot widen a sibling filter.

use buzz_db::{EventQuery, Scope};
use std::borrow::Cow;
use std::collections::HashSet;

use nostr::{Alphabet, Filter, SingleLetterTag};
use uuid::Uuid;

use buzz_core::channel::ChannelType;
use buzz_core::CommunityId;

use crate::state::AppState;
use crate::subscription::SubscriptionScope;

/// The named-only channels a request may add to a filter's scope: the
/// readable channels of non-legacy types, and which of them are system
/// channels or groups an opt-in may add. A filter reads one only by naming
/// it; a filter that opts in also reads every such channel of its type (see
/// the module docs). An unlisted channel the reader is not a member of is
/// never one of them, so only a filter that names it reads it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct NamedOnlyChannels {
    ids: Vec<Uuid>,
    system: Vec<Uuid>,
    groups: Vec<Uuid>,
    /// Mentionable groups outside a channel-scoped token's channels. The
    /// token may still read their kind:39000, as it may read a person's
    /// profile, so it can find a group to mention; nothing else of them. Only
    /// a filter that asks `#t:["mentionable"]` reads them, so the snapshot
    /// itself must still advertise the group: one written after it stopped
    /// being mentionable is left out by the same query.
    token_metadata_groups: Vec<Uuid>,
    /// What the named lookup found of the channels it was asked about, beside
    /// the readable ones: the grants to read a kind of a channel without
    /// reading it (NIP-MA). See [`NamedGrants`].
    grants: NamedGrants,
}

/// The grants the named access lookup
/// ([`buzz_db::channel_members::get_named_access`]) found among the channels a
/// request names outside its cached access, which a cached grant cannot answer
/// for: it may predate a channel created, or a handoff made, on another pod.
/// They come from the same statement as the readable named-only channels, so a
/// reader that names nothing outside its access looks nothing up.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct NamedGrants {
    /// The channels the lookup was asked about.
    looked_up: Vec<Uuid>,
    /// Those whose kind:39000 the reader may read without the channel.
    metadata: Vec<Uuid>,
    /// Those whose member list (kind:39002) the reader may read without the
    /// channel, each bound to the one list it covers, if it covers one.
    lists: Vec<buzz_db::membership_authority::ListGrant>,
}

impl NamedGrants {
    /// The reader's metadata grants for a request: `cached` (from its member
    /// read) for every channel the lookup was not asked about, and the
    /// lookup's own answer for those it was.
    pub(crate) fn metadata_with(&self, cached: &[Uuid]) -> Vec<Uuid> {
        // A reader with no cached grant has only the lookup's own.
        if cached.is_empty() {
            return self.metadata.clone();
        }
        // A set, not a scan of the lookup's names per cached grant: a reader
        // may hold thousands of grants.
        let looked_up: HashSet<&Uuid> = self.looked_up.iter().collect();
        let mut grants: Vec<Uuid> = cached
            .iter()
            .copied()
            .filter(|channel| !looked_up.contains(channel))
            .collect();
        grants.extend(&self.metadata);
        grants
    }

    /// [`Self::metadata_with`] for the member-list grants.
    pub(crate) fn lists_with(
        &self,
        cached: &[buzz_db::membership_authority::ListGrant],
    ) -> Vec<buzz_db::membership_authority::ListGrant> {
        let looked_up: HashSet<&Uuid> = self.looked_up.iter().collect();
        let mut grants: Vec<_> = cached
            .iter()
            .filter(|grant| !looked_up.contains(&grant.channel))
            .cloned()
            .collect();
        grants.extend(self.lists.iter().cloned());
        grants
    }
}

impl NamedOnlyChannels {
    /// From [`buzz_db::channel_members::get_named_access`], which looked up
    /// `named`: the readable channels, and the grants among `named`.
    pub(crate) fn from_access(
        access: &buzz_db::channel_members::NamedAccess,
        named: &[Uuid],
    ) -> Self {
        let mut channels = Self::from_readable(&access.channels);
        channels.grants = NamedGrants {
            looked_up: named.to_vec(),
            metadata: access.metadata_grants.clone(),
            lists: access.list_grants.clone(),
        };
        channels
    }

    /// The grants the named lookup found, if it ran.
    pub(crate) fn grants(&self) -> &NamedGrants {
        &self.grants
    }

    /// From `(id, channel_type)` rows of non-legacy channels. A repeated
    /// channel is kept once.
    pub(crate) fn from_typed<S: AsRef<str>>(rows: impl IntoIterator<Item = (Uuid, S)>) -> Self {
        Self::from_rows(
            rows.into_iter()
                .map(|(id, channel_type)| (id, channel_type, true)),
        )
    }

    /// From [`buzz_db::channel_members::get_readable_named_only_channels`],
    /// which says which channels the opt-in may add.
    pub(crate) fn from_readable(
        rows: &[buzz_db::channel_members::ReadableNamedOnlyChannel],
    ) -> Self {
        Self::from_rows(
            rows.iter()
                .map(|row| (row.id, row.channel_type.as_str(), row.opt_in)),
        )
    }

    /// `(id, channel_type, opt_in)` rows; the first row for a channel wins.
    fn from_rows<S: AsRef<str>>(rows: impl IntoIterator<Item = (Uuid, S, bool)>) -> Self {
        let mut channels = Self::default();
        let mut seen = HashSet::new();
        for (id, channel_type, opt_in) in rows {
            if seen.insert(id) {
                channels.push(id, channel_type.as_ref(), opt_in);
            }
        }
        channels
    }

    fn insert(&mut self, id: Uuid, channel_type: &str) {
        if !self.ids.contains(&id) {
            self.push(id, channel_type, true);
        }
    }

    fn push(&mut self, id: Uuid, channel_type: &str, opt_in: bool) {
        self.ids.push(id);
        if !opt_in {
            return;
        }
        match channel_type.parse() {
            Ok(ChannelType::System) => self.system.push(id),
            Ok(ChannelType::Group) => self.groups.push(id),
            _ => {}
        }
    }

    /// Every readable named-only channel, of any non-legacy type.
    pub(crate) fn ids(&self) -> &[Uuid] {
        &self.ids
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.ids.is_empty() && self.token_metadata_groups.is_empty()
    }

    fn retain(&mut self, allowed: &[Uuid]) {
        self.ids.retain(|id| allowed.contains(id));
        self.system.retain(|id| allowed.contains(id));
        self.groups.retain(|id| allowed.contains(id));
    }
}

/// Whether `filter`'s `#t` is exactly `["mentionable"]`. `#t` values are
/// OR'd, so another value beside it would match snapshots that no longer
/// advertise the group.
fn filter_asks_only_for_mentionable(filter: &Filter) -> bool {
    filter
        .generic_tags
        .get(&SingleLetterTag::lowercase(Alphabet::T))
        .is_some_and(|values| {
            values.len() == 1
                && values
                    .iter()
                    .all(|value| value == buzz_core::channel::MENTIONABLE_GROUP_TAG)
        })
}

/// Whether `filter` asks for kind:39000 (channel metadata) and nothing else.
fn filter_is_metadata_only(filter: &Filter) -> bool {
    filter.kinds.as_ref().is_some_and(|kinds| {
        !kinds.is_empty()
            && kinds
                .iter()
                .all(|kind| u32::from(kind.as_u16()) == buzz_core::kind::KIND_NIP29_GROUP_METADATA)
    })
}

/// Whether every kind in `filter` is a NIP-29 group-state kind (39000–39003).
pub(crate) fn filter_is_group_state_only(filter: &Filter) -> bool {
    filter.kinds.as_ref().is_some_and(|kinds| {
        !kinds.is_empty()
            && kinds.iter().all(|kind| {
                (buzz_core::kind::KIND_NIP29_GROUP_METADATA
                    ..=buzz_core::kind::KIND_NIP29_GROUP_ROLES)
                    .contains(&u32::from(kind.as_u16()))
            })
    })
}

/// Channel IDs that `filter` names: its `#h` values, and its `#d` values when
/// the filter asks only for group-state kinds. Malformed values are skipped.
pub(crate) fn named_channels(filter: &Filter) -> impl Iterator<Item = Uuid> + '_ {
    h_named_channels(filter).chain(d_named_channels(filter))
}

/// Channel IDs that `filter` names with `#d`, when it asks only for group-state
/// kinds (a `#d` of another kind is no channel). Malformed values are skipped.
pub(crate) fn d_named_channels(filter: &Filter) -> impl Iterator<Item = Uuid> + '_ {
    filter_is_group_state_only(filter)
        .then(|| {
            filter
                .generic_tags
                .get(&SingleLetterTag::lowercase(Alphabet::D))
        })
        .flatten()
        .into_iter()
        .flatten()
        .filter_map(|value| value.parse::<Uuid>().ok())
}

/// Channel IDs that `filter` names with `#h`. Malformed values are skipped.
pub(crate) fn h_named_channels(filter: &Filter) -> impl Iterator<Item = Uuid> + '_ {
    filter
        .generic_tags
        .get(&SingleLetterTag::lowercase(Alphabet::H))
        .into_iter()
        .flatten()
        .filter_map(|value| value.parse::<Uuid>().ok())
}

/// Which channel names enter a request's membership confirmation and its
/// filters' live scopes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LiveNames {
    /// `#h`, and group-state `#d` (see [`named_channels`]).
    All,
    /// `#h` only. A request whose names exceed the explicit-channel limit
    /// only because of group-state `#d` keeps the behavior from before `#d`
    /// routed live: its `#d` channels are served from the cached access set
    /// in history, and its group-state filters route community-global only.
    HOnly,
}

/// Every distinct channel the filters name under `names`, in request order,
/// plus the [`LiveNames`] to use. `#d` names are dropped, rather than the
/// request refused, when counting them would pass `limit`; callers bound
/// `#h` names separately.
pub(crate) fn channels_named_by_filters(
    filters: &[Filter],
    limit: usize,
) -> (Vec<Uuid>, LiveNames) {
    let mut seen = HashSet::new();
    let all: Vec<Uuid> = filters
        .iter()
        .flat_map(named_channels)
        .filter(|id| seen.insert(*id))
        .collect();
    if all.len() <= limit {
        return (all, LiveNames::All);
    }
    let mut seen = HashSet::new();
    let h_only = filters
        .iter()
        .flat_map(h_named_channels)
        .filter(|id| seen.insert(*id))
        .collect();
    (h_only, LiveNames::HOnly)
}

/// Which named-only types a filter opts in to (see [`filter_opts_in`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct OptIn {
    system: bool,
    groups: bool,
}

impl OptIn {
    fn any(self) -> bool {
        self.system || self.groups
    }
}

/// Which readable named-only channels `filter` opts in to. Only a filter
/// whose kinds are all group-state kinds opts in: to system channels when it
/// has `#t:["system"]` or any `#P`, and to groups when it has
/// `#t:["group"]` or `#t:["mentionable"]` (a mentionable group's discovery
/// tag). It never opts in to another named-only type.
fn filter_opts_in(filter: &Filter) -> OptIn {
    if !filter_is_group_state_only(filter) {
        return OptIn::default();
    }
    let has_type = |channel_type: ChannelType| {
        filter
            .generic_tags
            .get(&SingleLetterTag::lowercase(Alphabet::T))
            .is_some_and(|values| values.iter().any(|value| value == channel_type.as_str()))
    };
    let creator = filter
        .generic_tags
        .get(&SingleLetterTag::uppercase(Alphabet::P))
        .is_some_and(|values| !values.is_empty());
    let mentionable = filter
        .generic_tags
        .get(&SingleLetterTag::lowercase(Alphabet::T))
        .is_some_and(|values| {
            values
                .iter()
                .any(|value| value == buzz_core::channel::MENTIONABLE_GROUP_TAG)
        });
    OptIn {
        system: has_type(ChannelType::System) || creator,
        groups: has_type(ChannelType::Group) || mentionable,
    }
}

/// Whether `filter` could need a named-only channel added to its scope.
fn filter_needs_named_only_channels(filter: &Filter, implicit: &[Uuid]) -> bool {
    if filter_opts_in(filter).any() {
        return true;
    }
    let implicit: HashSet<Uuid> = implicit.iter().copied().collect();
    named_channels(filter).any(|id| !implicit.contains(&id))
}

/// The channels that `filters` name outside the implicit set, deduplicated.
/// Only these can be unlisted channels the request reaches.
fn named_outside(filters: &[Filter], implicit: &[Uuid]) -> Vec<Uuid> {
    let mut seen: HashSet<Uuid> = implicit.iter().copied().collect();
    filters
        .iter()
        .flat_map(named_channels)
        .filter(|id| seen.insert(*id))
        .collect()
}

/// The channels `filter` may read: the implicit set, plus the readable
/// named-only channels the filter names, plus every readable system channel
/// when it opts in.
pub(crate) fn filter_channel_scope<'a>(
    filter: &Filter,
    implicit: &'a [Uuid],
    named_only: &NamedOnlyChannels,
) -> Cow<'a, [Uuid]> {
    if named_only.is_empty() {
        return Cow::Borrowed(implicit);
    }
    let mut readable: HashSet<Uuid> = named_only.ids.iter().copied().collect();
    let mut candidates: Vec<Uuid> = named_channels(filter).collect();
    let opt_in = filter_opts_in(filter);
    if opt_in.system {
        candidates.extend(&named_only.system);
    }
    if opt_in.groups {
        candidates.extend(&named_only.groups);
    }
    // A scoped token reads a mentionable group's stored kind:39000 only: a
    // filter whose kinds are exactly that and that asks `#t:["mentionable"]`,
    // alone or with the group's `#d`. The filter's own `#t` then binds the
    // read to snapshots that still advertise the group, in the same query, so
    // a group that stops being mentionable between this check and the read
    // is not returned. Live routes leave these groups out
    // (`filter_live_scope`).
    if filter_is_metadata_only(filter) && filter_asks_only_for_mentionable(filter) {
        readable.extend(&named_only.token_metadata_groups);
        candidates.extend(&named_only.token_metadata_groups);
    }
    let mut seen: HashSet<Uuid> = implicit.iter().copied().collect();
    let extra: Vec<Uuid> = candidates
        .into_iter()
        .filter(|id| readable.contains(id) && seen.insert(*id))
        .collect();
    if extra.is_empty() {
        return Cow::Borrowed(implicit);
    }
    let mut scope = implicit.to_vec();
    scope.extend(extra);
    Cow::Owned(scope)
}

/// Most system channels a discovery read lists in SQL (see
/// [`narrow_system_discovery`]). A reader in more keeps the general read. The
/// cap keeps the `d_tag` list near the size where seeking each value costs
/// about as much as the general read.
const MAX_SYSTEM_DISCOVERY_CHANNELS: usize = 1000;

/// Narrow a system-channel discovery read to the channels it can match.
///
/// This applies to a filter whose kinds are all group-state kinds, whose
/// only `#t` value is `system`, and that has no `#d` or `#h`. Only a system
/// channel's group state carries `["t","system"]`: the implicit set holds
/// legacy types only, and no label can be a type name
/// ([`buzz_core::channel::RESERVED_CHANNEL_LABELS`]). The filter's scope adds
/// exactly the readable system channels (see [`filter_channel_scope`]). So
/// the read can match only rows of `named_only`'s system channels, and each
/// such row's `d` tag is its channel id.
///
/// The query then lists those channels as `d_tag` values, which the
/// group-state index seeks with the relay key. It also matches `#p` as an
/// exact tag instead of through `event_mentions`, so the planner starts from
/// those channels and not from every roster that mentions the reader. An open
/// system channel is in the list but its roster may not mention the reader,
/// so `#p` stays in SQL and cannot leave a page short. Every other predicate
/// still applies, so the result does not change. No readable system channel
/// means the read matches nothing.
pub(crate) fn narrow_system_discovery(
    query: &mut EventQuery,
    filter: &Filter,
    named_only: &NamedOnlyChannels,
) {
    let tag = |letter| filter.generic_tags.get(&SingleLetterTag::lowercase(letter));
    let only_system = tag(Alphabet::T).is_some_and(|values| {
        !values.is_empty()
            && values
                .iter()
                .all(|value| value == buzz_core::channel::ChannelType::System.as_str())
    });
    if !filter_is_group_state_only(filter)
        || !only_system
        || tag(Alphabet::D).is_some()
        || tag(Alphabet::H).is_some()
        || named_only.system.len() > MAX_SYSTEM_DISCOVERY_CHANNELS
    {
        return;
    }
    if named_only.system.is_empty() {
        query.kinds = Some(Vec::new());
        return;
    }
    query.d_tags = Some(named_only.system.iter().map(Uuid::to_string).collect());
    if let Some(values) = tag(Alphabet::P).filter(|values| !values.is_empty()) {
        query.p_tag_hex = None;
        query
            .tag_values
            .push(("p".to_owned(), values.iter().cloned().collect()));
    }
}

/// The live routing scope of `filter`: the channels it names (see
/// [`named_channels`]) that it may read, plus the community-global topic when
/// it has no `#h`.
///
/// Live routing follows the filter's own names, never a sibling's. A filter
/// without `#h` receives community-global events, as before. A group-state
/// filter also receives later replacements for the channels its `#d` names.
/// A filter that reaches a channel only through the implicit set or a system
/// opt-in does not receive that channel's live events; its history read is
/// unchanged. With [`LiveNames::HOnly`], `#d` does not name channels.
///
/// `metadata_channels` and `list_channels` are the channels whose kind:39000
/// and member list (kind:39002) the reader may read without reading the
/// channel (NIP-MA, `Db::group_metadata_channels` and
/// `Db::member_list_channels`). A filter that reads that kind and names one
/// routes that channel's live events too; the fan-out gate then lets through
/// only that kind.
pub(crate) fn filter_live_scope(
    filter: &Filter,
    implicit: &[Uuid],
    named_only: &NamedOnlyChannels,
    names: LiveNames,
    metadata_channels: &buzz_db::GrantSet,
    list_channels: &buzz_db::GrantSet,
) -> SubscriptionScope {
    let named: Vec<Uuid> = match names {
        LiveNames::All => named_channels(filter).collect(),
        LiveNames::HOnly => h_named_channels(filter).collect(),
    };
    // The named channels the reader may read: found in its channel scope by
    // indexing the names (the short side) and scanning the scope once, or
    // granted the kind the filter reads. A filter that names nothing allocates
    // nothing.
    let in_scope = if named.is_empty() {
        HashSet::new()
    } else {
        buzz_db::grant_set::names_found_in(
            &named,
            [filter_channel_scope(filter, implicit, named_only).as_ref()],
        )
    };
    let reads_metadata = super::req::filter_reads_group_metadata(filter);
    let reads_lists = super::req::filter_reads_member_lists(filter);
    // A scoped token's read of a mentionable group outside its channels is
    // historical only: the group may stop being mentionable while the
    // subscription is open.
    let scope = SubscriptionScope::channels(named.into_iter().filter(|id| {
        (in_scope.contains(id)
            || (reads_metadata && metadata_channels.contains(id))
            || (reads_lists && list_channels.contains(id)))
            && !named_only.token_metadata_groups.contains(id)
    }));
    if filter
        .generic_tags
        .contains_key(&SingleLetterTag::lowercase(Alphabet::H))
    {
        scope
    } else {
        scope.with_global()
    }
}

/// Whether any of `filters` could need a named-only channel added to its
/// scope: it opts in to system channels or names a channel outside
/// `implicit`.
pub(crate) fn filters_need_named_only_channels(filters: &[Filter], implicit: &[Uuid]) -> bool {
    filters
        .iter()
        .any(|filter| filter_needs_named_only_channels(filter, implicit))
}

/// The named-only channels the reader can read, narrowed to the token's
/// channel scope, when at least one filter could use them. Returns an empty
/// set when no filter opts in or names a channel outside the implicit set.
///
/// `cached` is the reader's access from
/// [`AppState::get_channel_access_cached`], read with `implicit`. Its
/// named-only channels are the non-legacy ones the reader is a member of
/// and the listed open ones. It answers
/// the opt-in, which needs exactly those, and every name it holds. Only a
/// request that names a channel outside both sets, such as an unlisted open
/// channel, reads the database, so a fleet reconnect costs no extra read per
/// client. A request that must see the reader's own just-accepted membership
/// write refreshes the member half first
/// ([`AppState::refresh_member_channels`]).
pub(crate) async fn readable_named_only_channels_for_filters(
    state: &AppState,
    community: CommunityId,
    pubkey: &[u8],
    filters: &[Filter],
    implicit: &[Uuid],
    cached: &crate::state::ChannelAccess,
    token_channel_ids: Option<&[Uuid]>,
) -> Result<NamedOnlyChannels, buzz_db::DbError> {
    if !filters_need_named_only_channels(filters, implicit) {
        return Ok(NamedOnlyChannels::default());
    }
    let named = named_outside(filters, implicit);
    let cached_ids: HashSet<Uuid> = cached.named_only().map(|(id, _)| *id).collect();
    let mut readable = if named.iter().all(|id| cached_ids.contains(id)) {
        metrics::counter!("buzz_named_only_channel_reads_total", "source" => "cache").increment(1);
        NamedOnlyChannels::from_typed(
            cached
                .named_only()
                .map(|(id, channel_type)| (*id, channel_type.as_str())),
        )
    } else {
        metrics::counter!("buzz_named_only_channel_reads_total", "source" => "db").increment(1);
        let scope = crate::state::user_scope(community, pubkey)?;
        if filters.iter().any(|filter| {
            super::req::filter_reads_group_metadata(filter)
                || super::req::filter_reads_member_lists(filter)
        }) {
            // The grants to read a kind of a named channel without the channel
            // (NIP-MA) come from this same lookup, not a second query after it.
            NamedOnlyChannels::from_access(&state.db.get_named_access(scope, &named).await?, &named)
        } else {
            // No filter reads a kind a grant opens (kind:39000, kind:39002), so
            // none is looked up: paging
            // a channel the reader is no member of (an unlisted open one) asks
            // the writer for the channel alone.
            NamedOnlyChannels::from_readable(
                &state
                    .db
                    .get_readable_named_only_channels(scope, &named)
                    .await?,
            )
        }
    };
    if let Some(allowed) = token_channel_ids {
        // A scoped token may still find mentionable groups to mention, as it
        // may look up profiles to `p` someone: it reads their kind:39000.
        // Only a metadata-only filter that asks `#t:["mentionable"]` reaches
        // them (see `filter_channel_scope`).
        let opts_in = filters.iter().any(|filter| {
            filter_is_metadata_only(filter) && filter_asks_only_for_mentionable(filter)
        });
        let outside: Vec<Uuid> = readable
            .groups
            .iter()
            .copied()
            .filter(|_| opts_in)
            .filter(|id| !allowed.contains(id))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        readable.retain(allowed);
        if state.config.mentionable_groups && !outside.is_empty() {
            readable.token_metadata_groups = state
                .db
                .mentionable_groups_among(buzz_db::Scope::Channels(community, outside))
                .await?;
        }
    }
    Ok(readable)
}

/// Move named-only channels out of the repaired tail of the implicit set.
///
/// A request re-checks membership for named channels missing from its first
/// lookups, and [`super::req::confirm_requested_channel_access`] appends each
/// confirmed one to the implicit set. Only legacy types
/// ([`buzz_core::channel::LEGACY_CHANNEL_TYPES`]) may stay there. A named-only
/// channel lands in the tail when the reader joins it between the lookups and
/// the re-check. This moves it to `named_only`, so only the filters that name
/// it can read it (and, for a system channel, the filters that opt in).
///
/// `repaired_from` is the length of `implicit` before the re-check. The tail
/// after it holds the repaired channels; nothing before it is named-only.
pub(crate) async fn keep_repaired_named_only_channels_named(
    state: &AppState,
    community: CommunityId,
    implicit: &mut Vec<Uuid>,
    repaired_from: usize,
    named_only: &mut NamedOnlyChannels,
) -> Result<(), buzz_db::DbError> {
    let Some(repaired) = implicit
        .get(repaired_from..)
        .filter(|tail| !tail.is_empty())
    else {
        return Ok(());
    };
    let typed = state
        .db
        .named_only_channels_among(Scope::Channels(community, repaired.to_vec()))
        .await?;
    move_named_only_channels(implicit, repaired_from, &typed, named_only);
    Ok(())
}

fn move_named_only_channels(
    implicit: &mut Vec<Uuid>,
    repaired_from: usize,
    typed: &[(Uuid, String)],
    named_only: &mut NamedOnlyChannels,
) {
    if typed.is_empty() {
        return;
    }
    let repaired = implicit.split_off(repaired_from);
    for id in repaired {
        match typed.iter().find(|(named, _)| *named == id) {
            Some((_, channel_type)) => named_only.insert(id, channel_type),
            None => implicit.push(id),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::Keys;

    fn filter(json: serde_json::Value) -> Filter {
        serde_json::from_value(json).expect("filter")
    }

    fn of_type(channel_type: &str, ids: &[Uuid]) -> NamedOnlyChannels {
        NamedOnlyChannels::from_typed(ids.iter().map(|id| (*id, channel_type.to_owned())))
    }

    /// Merging a reader's cached grants with the lookup's is linear in both:
    /// 50,000 cached grants against 50,000 looked-up names finish in a bound
    /// that quadratic scanning (2.5 billion comparisons) cannot meet.
    /// Mutation: filter with `looked_up.contains` on the list again → RED.
    #[test]
    fn merging_many_grants_is_not_quadratic() {
        let many = 50_000;
        let cached: Vec<Uuid> = (0..many).map(|_| Uuid::new_v4()).collect();
        let looked_up: Vec<Uuid> = (0..many).map(|_| Uuid::new_v4()).collect();
        let grants = NamedGrants {
            looked_up: looked_up.clone(),
            metadata: vec![looked_up[0]],
            lists: Vec::new(),
        };
        let started = std::time::Instant::now();
        let merged = grants.metadata_with(&cached);
        assert_eq!(merged.len(), many + 1);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
    }

    /// The grants of the channels the named lookup was asked about are its own
    /// answer, and every other channel keeps the reader's cached grant: a
    /// channel created on another pod is found though the cache misses it, and
    /// a grant the lookup no longer finds (a handoff elsewhere) is dropped,
    /// while a request that looked nothing up uses the cache as it is.
    /// Mutation: keep a cached grant for a channel the lookup was asked about →
    /// the revoked grant is still read (RED); drop the lookup's answer → the
    /// new channel is missed (RED).
    #[test]
    fn the_named_lookup_owns_the_grants_of_the_names_it_looked_up() {
        let (cached_only, revoked, created, other) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        let cached = [cached_only, revoked];
        // No lookup ran: the cache as it is.
        assert_eq!(
            NamedOnlyChannels::default().grants().metadata_with(&cached),
            cached.to_vec()
        );
        // A lookup of `revoked`, `created` and `other` found only `created`.
        let access = buzz_db::channel_members::NamedAccess {
            channels: Vec::new(),
            metadata_grants: vec![created],
            ..Default::default()
        };
        let named = [revoked, created, other];
        let found = NamedOnlyChannels::from_access(&access, &named);
        let mut grants = found.grants().metadata_with(&cached);
        grants.sort();
        let mut expected = vec![cached_only, created];
        expected.sort();
        assert_eq!(grants, expected);
        // A reader with no cached grant has the lookup's own.
        assert_eq!(found.grants().metadata_with(&[]), vec![created]);

        // The list grants follow the same rule, each bound to its list.
        let list_id = vec![7u8; 32];
        let grant =
            |channel: Uuid, id: Option<&Vec<u8>>| buzz_db::membership_authority::ListGrant {
                channel,
                list_id: id.cloned(),
            };
        let cached_lists = [grant(cached_only, None), grant(revoked, Some(&list_id))];
        let access = buzz_db::channel_members::NamedAccess {
            list_grants: vec![grant(created, Some(&list_id))],
            ..Default::default()
        };
        let found = NamedOnlyChannels::from_access(&access, &named);
        assert_eq!(
            found.grants().lists_with(&cached_lists),
            vec![grant(cached_only, None), grant(created, Some(&list_id))]
        );
    }

    /// A request whose names the reader's cached access answers makes no named
    /// lookup, so no grant is looked up either; one that names a channel
    /// outside it makes the lookup, which is the one read there is, and its
    /// failure is that lookup's. The database is unreachable, so any read
    /// fails: a filter naming only a readable channel succeeds, and one naming
    /// a stale channel besides closes with the lookup's error, as it did before
    /// grants (the readable channel does not save it).
    /// Mutation: look the names up whatever the cache answers → the first case
    /// fails (RED).
    #[tokio::test]
    async fn only_a_name_the_cache_cannot_answer_reads_the_database() {
        let state = crate::state::tests::test_state_with_unreachable_database_url(
            "postgres://buzz@127.0.0.1:1/buzz",
        )
        .await;
        let community = CommunityId::from_uuid(Uuid::new_v4());
        let (readable, stale) = (Uuid::new_v4(), Uuid::new_v4());
        let reader = Keys::generate().public_key().to_bytes().to_vec();
        let read = |names: &[Uuid]| {
            let filters = [filter(serde_json::json!({
                "kinds": [39000],
                "#d": names.iter().map(Uuid::to_string).collect::<Vec<_>>(),
            }))];
            let (state, reader) = (state.clone(), reader.clone());
            async move {
                readable_named_only_channels_for_filters(
                    &state,
                    community,
                    &reader,
                    &filters,
                    &[readable],
                    &crate::state::ChannelAccess::default(),
                    None,
                )
                .await
            }
        };
        assert!(read(&[readable]).await.is_ok(), "the cache answers");
        assert!(
            read(&[readable, stale]).await.is_err(),
            "a stale name is looked up, and a failed lookup fails the read"
        );
    }

    #[test]
    fn named_system_channel_widens_only_its_own_filter() {
        let open = Uuid::new_v4();
        let system = Uuid::new_v4();
        let implicit = vec![open];
        let readable = of_type("system", &[system]);

        let by_h = filter(serde_json::json!({"#h": [system.to_string()]}));
        assert_eq!(
            filter_channel_scope(&by_h, &implicit, &readable).as_ref(),
            &[open, system]
        );

        let by_d = filter(serde_json::json!({"kinds": [39000], "#d": [system.to_string()]}));
        assert_eq!(
            filter_channel_scope(&by_d, &implicit, &readable).as_ref(),
            &[open, system]
        );

        // #d names a channel only on group-state kinds.
        let d_other_kind =
            filter(serde_json::json!({"kinds": [39000, 1], "#d": [system.to_string()]}));
        assert_eq!(
            filter_channel_scope(&d_other_kind, &implicit, &readable).as_ref(),
            &[open]
        );

        // A sibling filter that names nothing keeps the implicit set.
        let sibling = filter(serde_json::json!({"kinds": [9]}));
        assert_eq!(
            filter_channel_scope(&sibling, &implicit, &readable).as_ref(),
            &[open]
        );

        // An unreadable system channel is never added.
        let unreadable = Uuid::new_v4();
        let other = filter(serde_json::json!({"#h": [unreadable.to_string()]}));
        assert_eq!(
            filter_channel_scope(&other, &implicit, &readable).as_ref(),
            &[open]
        );
    }

    #[test]
    fn group_state_names_past_the_limit_drop_out_instead_of_refusing() {
        let h = Uuid::new_v4();
        let d: Vec<String> = (0..3).map(|_| Uuid::new_v4().to_string()).collect();
        let filters = [
            filter(serde_json::json!({"kinds": [9], "#h": [h.to_string()]})),
            filter(serde_json::json!({"kinds": [39000], "#d": d})),
        ];
        let (named, names) = channels_named_by_filters(&filters, 4);
        assert_eq!((named.len(), names), (4, LiveNames::All));
        assert_eq!(
            channels_named_by_filters(&filters, 3),
            (vec![h], LiveNames::HOnly)
        );

        // With `#h` names only, a group-state `#d` filter routes as it did
        // before `#d` routed live: community-global, no named channels.
        let open = Uuid::new_v4();
        let readable = of_type("system", &[]);
        let by_d = filter(serde_json::json!({"kinds": [39000], "#d": [open.to_string()]}));
        assert_eq!(
            filter_live_scope(
                &by_d,
                &[open],
                &readable,
                LiveNames::HOnly,
                &buzz_db::GrantSet::new(),
                &buzz_db::GrantSet::new()
            ),
            SubscriptionScope::global()
        );
        let by_h = filter(serde_json::json!({"kinds": [9], "#h": [open.to_string()]}));
        assert_eq!(
            filter_live_scope(
                &by_h,
                &[open],
                &readable,
                LiveNames::HOnly,
                &buzz_db::GrantSet::new(),
                &buzz_db::GrantSet::new()
            ),
            SubscriptionScope::channels([open])
        );
    }

    #[test]
    fn live_scope_holds_only_the_readable_channels_a_filter_names() {
        let open = Uuid::new_v4();
        let private_outside = Uuid::new_v4();
        let system = Uuid::new_v4();
        let implicit = vec![open];
        let readable = of_type("system", &[system]);
        let live = |json| {
            filter_live_scope(
                &filter(json),
                &implicit,
                &readable,
                LiveNames::All,
                &buzz_db::GrantSet::new(),
                &buzz_db::GrantSet::new(),
            )
        };

        // #h: own readable channels, no global topic.
        assert_eq!(
            live(serde_json::json!({"#h": [open.to_string(), private_outside.to_string()]})),
            SubscriptionScope::channels([open])
        );
        // Group-state #d: named readable channels plus the global topic.
        assert_eq!(
            live(serde_json::json!({
                "kinds": [39000],
                "#d": [open.to_string(), system.to_string(), private_outside.to_string()]
            })),
            SubscriptionScope::channels([open, system]).with_global()
        );
        // #d names nothing on other kinds.
        assert_eq!(
            live(serde_json::json!({"kinds": [39000, 1], "#d": [open.to_string()]})),
            SubscriptionScope::global()
        );
        // The system opt-in and the implicit set widen history, not live routing.
        assert_eq!(
            live(serde_json::json!({"kinds": [39000], "#t": ["system"]})),
            SubscriptionScope::global()
        );
        assert_eq!(
            live(serde_json::json!({"kinds": [9]})),
            SubscriptionScope::global()
        );
    }

    #[test]
    fn a_repaired_system_channel_stays_in_the_filter_that_names_it() {
        let open = Uuid::new_v4();
        let repaired_open = Uuid::new_v4();
        let joined_system = Uuid::new_v4();
        let mut implicit = vec![open, repaired_open, joined_system];
        let mut readable = NamedOnlyChannels::default();
        move_named_only_channels(
            &mut implicit,
            1,
            &[(joined_system, "system".to_owned())],
            &mut readable,
        );
        assert_eq!(implicit, [open, repaired_open]);
        assert_eq!(readable, of_type("system", &[joined_system]));

        let names_it = filter(serde_json::json!({"#h": [joined_system.to_string()]}));
        assert_eq!(
            filter_channel_scope(&names_it, &implicit, &readable).as_ref(),
            &[open, repaired_open, joined_system]
        );
        let sibling = filter(serde_json::json!({"kinds": [39000]}));
        assert_eq!(
            filter_channel_scope(&sibling, &implicit, &readable).as_ref(),
            &[open, repaired_open]
        );
    }

    #[test]
    fn system_type_or_creator_on_group_state_kinds_opts_in() {
        let open = Uuid::new_v4();
        let system_ids = vec![Uuid::new_v4(), Uuid::new_v4()];
        let system = of_type("system", &system_ids);
        let implicit = vec![open];
        let all = [vec![open], system_ids.clone()].concat();
        let creator = Keys::generate().public_key().to_hex();

        for opt_in in [
            serde_json::json!({"kinds": [39000], "#t": ["system"]}),
            serde_json::json!({"kinds": [39002], "#p": [creator], "#t": ["system", "x"]}),
            serde_json::json!({"kinds": [39000, 39003], "#P": [creator]}),
            serde_json::json!({"kinds": [39000], "#P": [creator], "#t": ["agent-attention"]}),
        ] {
            let f = filter(opt_in.clone());
            assert!(filter_needs_named_only_channels(&f, &implicit), "{opt_in}");
            assert_eq!(
                filter_channel_scope(&f, &implicit, &system).as_ref(),
                all.as_slice(),
                "{opt_in}"
            );
        }
        for no_opt_in in [
            // Labels alone, or other kinds, do not opt in.
            serde_json::json!({"kinds": [39000], "#t": ["agent-attention"]}),
            serde_json::json!({"kinds": [39000, 9], "#t": ["system"]}),
            serde_json::json!({"kinds": [9], "#P": [creator]}),
            serde_json::json!({"#t": ["system"]}),
        ] {
            let f = filter(no_opt_in.clone());
            assert!(
                !filter_needs_named_only_channels(&f, &implicit),
                "{no_opt_in}"
            );
            assert_eq!(
                filter_channel_scope(&f, &implicit, &system).as_ref(),
                &[open],
                "{no_opt_in}"
            );
        }
    }

    /// A channel of a type added later is named-only like a system channel,
    /// but the system opt-in (`#t:["system"]`, `#P`) never adds it: only a
    /// filter that names it reads it.
    /// Mutation: add every named-only channel on opt-in → RED.
    #[test]
    fn a_later_type_is_read_only_by_name_even_by_an_opted_in_filter() {
        let open = Uuid::new_v4();
        let system = Uuid::new_v4();
        let later = Uuid::new_v4();
        let implicit = vec![open];
        let mut readable = of_type("system", &[system]);
        readable.insert(later, "future_type");
        let creator = Keys::generate().public_key().to_hex();

        for names_it in [
            serde_json::json!({"#h": [later.to_string()]}),
            serde_json::json!({"kinds": [39000], "#d": [later.to_string()]}),
        ] {
            assert_eq!(
                filter_channel_scope(&filter(names_it.clone()), &implicit, &readable).as_ref(),
                &[open, later],
                "{names_it}"
            );
        }
        for opt_in in [
            serde_json::json!({"kinds": [39000], "#t": ["system", "shared-label"]}),
            serde_json::json!({"kinds": [39000], "#P": [creator]}),
        ] {
            assert_eq!(
                filter_channel_scope(&filter(opt_in.clone()), &implicit, &readable).as_ref(),
                &[open, system],
                "{opt_in}"
            );
        }
    }

    /// `#t:["group"]` on group-state kinds adds every readable group and no
    /// system channel; the system opt-in (`#t:["system"]`, `#P`) adds no
    /// group; and `#t` with both adds both.
    /// Mutation: drop `groups` from `filter_channel_scope`, or let `#P` or
    /// `#t:["system"]` add groups → RED.
    #[test]
    fn group_type_on_group_state_kinds_opts_in_to_groups_only() {
        let open = Uuid::new_v4();
        let system = Uuid::new_v4();
        let group = Uuid::new_v4();
        let implicit = vec![open];
        let mut readable = of_type("system", &[system]);
        readable.insert(group, "group");
        let me = Keys::generate().public_key().to_hex();

        for (f, expected) in [
            (
                serde_json::json!({"kinds": [39000], "#t": ["group"]}),
                vec![open, group],
            ),
            (
                serde_json::json!({"kinds": [39002], "#p": [me], "#t": ["group"]}),
                vec![open, group],
            ),
            (
                serde_json::json!({"kinds": [39000], "#t": ["system"]}),
                vec![open, system],
            ),
            (
                serde_json::json!({"kinds": [39000], "#P": [me]}),
                vec![open, system],
            ),
            (
                serde_json::json!({"kinds": [39000], "#t": ["group", "system"]}),
                vec![open, system, group],
            ),
            (
                serde_json::json!({"kinds": [39000], "#t": ["mentionable"]}),
                vec![open, group],
            ),
            // Other kinds never opt in.
            (
                serde_json::json!({"kinds": [39000, 9], "#t": ["group"]}),
                vec![open],
            ),
            (serde_json::json!({"#t": ["group"]}), vec![open]),
        ] {
            assert_eq!(
                filter_channel_scope(&filter(f.clone()), &implicit, &readable).as_ref(),
                expected.as_slice(),
                "{f}"
            );
        }
    }

    /// A scoped token's read of a mentionable group outside its channels
    /// is historical only: the live scope leaves it out, and only a
    /// kind:39000-only filter asking `#t:["mentionable"]` (alone or with the
    /// group's `#d`) reads it.
    /// Mutation: drop the exclusion from `filter_live_scope`, or let a bare
    /// `#d`, `#t:["group"]` or a mixed-kind filter reach the group → RED.
    #[test]
    fn token_metadata_groups_are_read_by_metadata_filters_and_never_live() {
        let open = Uuid::new_v4();
        let group = Uuid::new_v4();
        let implicit = vec![open];
        let named_only = NamedOnlyChannels {
            token_metadata_groups: vec![group],
            ..Default::default()
        };
        let d = group.to_string();
        for (f, reads) in [
            (serde_json::json!({"kinds": [39000], "#d": [d]}), false),
            (
                serde_json::json!({"kinds": [39000], "#d": [d], "#t": ["mentionable"]}),
                true,
            ),
            (
                serde_json::json!({"kinds": [39000], "#t": ["mentionable"]}),
                true,
            ),
            (
                serde_json::json!({"kinds": [39000], "#t": ["group"]}),
                false,
            ),
            (
                serde_json::json!({"kinds": [39000], "#t": ["mentionable", "group"]}),
                false,
            ),
            (
                serde_json::json!({"kinds": [39000, 39002], "#d": [d]}),
                false,
            ),
        ] {
            let filter = filter(f.clone());
            assert_eq!(
                filter_channel_scope(&filter, &implicit, &named_only).contains(&group),
                reads,
                "{f}"
            );
            let live = filter_live_scope(
                &filter,
                &implicit,
                &named_only,
                LiveNames::All,
                &buzz_db::GrantSet::new(),
                &buzz_db::GrantSet::new(),
            );
            assert!(!live.channel_ids().contains(&group), "{f}");
        }
    }

    #[test]
    fn lookup_runs_only_when_a_filter_names_a_channel_outside_the_implicit_set() {
        let open = Uuid::new_v4();
        let implicit = vec![open];
        assert!(!filter_needs_named_only_channels(
            &filter(serde_json::json!({"kinds": [9]})),
            &implicit
        ));
        assert!(!filter_needs_named_only_channels(
            &filter(serde_json::json!({"#h": [open.to_string()]})),
            &implicit
        ));
        assert!(filter_needs_named_only_channels(
            &filter(serde_json::json!({"#h": [Uuid::new_v4().to_string()]})),
            &implicit
        ));
        assert!(filter_needs_named_only_channels(
            &filter(serde_json::json!({"kinds": [39002], "#d": [Uuid::new_v4().to_string()]})),
            &implicit
        ));
        assert!(!filter_needs_named_only_channels(
            &filter(serde_json::json!({"kinds": [1], "#d": [Uuid::new_v4().to_string()]})),
            &implicit
        ));
    }

    /// A request whose named-only needs the cached access sets cover reads
    /// no database: the connect-time system discovery (`#t:["system"]`) and a
    /// name of a cached system channel. A name outside both sets still reads
    /// the database. The database is unreachable, so any read fails.
    /// Mutation: always take the database branch, or drop either cached
    /// half from `get_channel_access_cached` → RED.
    #[tokio::test]
    async fn cached_access_answers_named_only_needs_without_a_database_read() {
        let state = crate::state::tests::test_state_with_unreachable_database_url(
            "postgres://buzz@127.0.0.1:1/buzz",
        )
        .await;
        let community = CommunityId::from_uuid(Uuid::new_v4());
        let reader = Keys::generate().public_key().to_bytes().to_vec();
        let [stream, member_system, listed_system, unknown] = [(); 4].map(|()| Uuid::new_v4());
        state.seed_member_channels(
            (community, reader.clone()),
            buzz_db::channel_members::ChannelSet {
                implicit: vec![stream],
                // A member of a listed system channel has it in both halves.
                named_only: vec![
                    (member_system, "system".to_owned()),
                    (listed_system, "system".to_owned()),
                ],
                ..Default::default()
            },
        );
        state.open_channels_cache.insert(
            community,
            std::sync::Arc::new(crate::state::OpenChannels {
                ids: Vec::new(),
                named_only: vec![(listed_system, "system".to_owned())],
                read_at: std::time::Instant::now(),
            }),
        );
        let access = state
            .get_channel_access_cached(community, &reader)
            .await
            .expect("both halves are cached");
        assert_eq!(access.implicit, [stream]);

        let read = |filters: Vec<Filter>, token: Option<Vec<Uuid>>| {
            let state = state.clone();
            let reader = reader.clone();
            let access = access.clone();
            async move {
                readable_named_only_channels_for_filters(
                    &state,
                    community,
                    &reader,
                    &filters,
                    &access.implicit,
                    &access,
                    token.as_deref(),
                )
                .await
            }
        };
        let discovery = filter(serde_json::json!({
            "kinds": [39002], "#p": [hex::encode(&reader)], "#t": ["system"]
        }));
        let named = read(vec![discovery.clone()], None)
            .await
            .expect("discovery is served from the cache");
        assert_eq!(named.ids(), &[member_system, listed_system], "each once");
        assert_eq!(
            filter_channel_scope(&discovery, &access.implicit, &named).as_ref(),
            &[stream, member_system, listed_system]
        );

        let by_h = filter(serde_json::json!({"kinds": [9], "#h": [member_system.to_string()]}));
        let named = read(vec![by_h.clone()], None)
            .await
            .expect("a cached name is served from the cache");
        assert_eq!(
            filter_channel_scope(&by_h, &access.implicit, &named).as_ref(),
            &[stream, member_system]
        );

        // The token scope still narrows a cached answer.
        let scoped = read(vec![discovery.clone()], Some(vec![stream, listed_system]))
            .await
            .expect("discovery is served from the cache");
        assert_eq!(scoped.ids(), &[listed_system]);

        let outside = filter(serde_json::json!({"kinds": [9], "#h": [unknown.to_string()]}));
        assert!(
            read(vec![discovery, outside], None).await.is_err(),
            "a name outside the cached sets reads the database"
        );
    }

    /// System discovery lists the readable system channels by `d_tag` and
    /// matches `#p` as an exact tag; any other shape keeps its query.
    /// Mutation: accept a `#t` that also lists a label → RED (that label's
    /// legacy channels would be cut). Drop the cap → RED.
    #[test]
    fn system_discovery_lists_system_channels_by_d_tag() {
        let community = buzz_core::CommunityId::from_uuid(Uuid::nil());
        let system = Uuid::new_v4();
        let readable = of_type("system", &[system]);
        let viewer = "ab".repeat(32);
        let narrowed = |json: serde_json::Value, named_only: &NamedOnlyChannels| {
            let filter = filter(json);
            let mut query = EventQuery::for_community(community);
            query.kinds = Some(vec![39002]);
            query.p_tag_hex = filter
                .generic_tags
                .get(&SingleLetterTag::lowercase(Alphabet::P))
                .and_then(|values| values.iter().next().cloned());
            narrow_system_discovery(&mut query, &filter, named_only);
            query
        };

        let q = narrowed(
            serde_json::json!({"kinds": [39002], "#p": [viewer], "#t": ["system"]}),
            &readable,
        );
        assert_eq!(q.d_tags, Some(vec![system.to_string()]));
        assert_eq!(q.p_tag_hex, None, "no mention join");
        assert_eq!(q.tag_values, vec![("p".to_owned(), vec![viewer.clone()])]);

        let q = narrowed(
            serde_json::json!({"kinds": [39000], "#t": ["system"]}),
            &readable,
        );
        assert_eq!(q.d_tags, Some(vec![system.to_string()]));
        assert!(q.tag_values.is_empty());

        // No readable system channel: nothing can match.
        let q = narrowed(
            serde_json::json!({"kinds": [39002], "#p": [viewer], "#t": ["system"]}),
            &NamedOnlyChannels::default(),
        );
        assert_eq!(q.kinds, Some(Vec::new()));

        // Every other shape keeps its query.
        for other in [
            serde_json::json!({"kinds": [39002], "#p": [viewer]}),
            serde_json::json!({"kinds": [39000], "#t": ["system", "team"]}),
            serde_json::json!({"kinds": [39000], "#P": [viewer]}),
            serde_json::json!({"kinds": [39000, 9], "#t": ["system"]}),
            serde_json::json!({"kinds": [39000], "#t": ["system"], "#d": [system.to_string()]}),
            serde_json::json!({"kinds": [39000], "#t": ["system"], "#h": [system.to_string()]}),
        ] {
            let q = narrowed(other.clone(), &readable);
            assert_eq!(q.d_tags, None, "{other}");
            assert_eq!(q.kinds, Some(vec![39002]), "{other}");
        }

        // Past the cap, the general read stays.
        let many: Vec<Uuid> = (0..=MAX_SYSTEM_DISCOVERY_CHANNELS)
            .map(|_| Uuid::new_v4())
            .collect();
        let q = narrowed(
            serde_json::json!({"kinds": [39000], "#t": ["system"]}),
            &of_type("system", &many),
        );
        assert_eq!(q.d_tags, None);
    }
}
