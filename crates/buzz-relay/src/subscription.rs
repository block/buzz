//! Subscription registry with active WebSocket indexes for targeted fan-out.

use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use dashmap::DashMap;
use nostr::{Alphabet, Filter, Kind, PublicKey, SingleLetterTag};
use uuid::Uuid;

use buzz_core::{filter::filters_match, kind::KIND_READ_STATE_CHANGED, CommunityId, StoredEvent};

/// Connection identifier — a UUID assigned to each WebSocket connection.
pub type ConnId = Uuid;
/// Subscription identifier — the client-supplied string from a REQ message.
pub type SubId = String;

/// The kinds an addressed (live mention) subscription may name, and the only
/// channel events published to the addressed topics: chat messages, message
/// edits, reminders and workflow approval requests. None of them is p-gated,
/// so the existing `#p` read rules stay untouched.
pub const ADDRESSED_KINDS: [u16; 4] = [
    buzz_core::kind::KIND_STREAM_MESSAGE as u16,
    buzz_core::kind::KIND_STREAM_MESSAGE_EDIT as u16,
    buzz_core::kind::KIND_STREAM_REMINDER as u16,
    buzz_core::kind::KIND_WORKFLOW_APPROVAL_REQUESTED as u16,
];

/// Whether `kind` is one an addressed subscription can receive.
pub fn is_addressed_kind(kind: Kind) -> bool {
    ADDRESSED_KINDS.contains(&kind.as_u16())
}

/// Which of a node's subscriptions an event is routed to.
///
/// A channel event reaches a node on up to two topics: its channel's topic,
/// and its community's addressed topic when it mentions someone. Each topic delivers to
/// its own kind of scope, so a subscription gets the event once whichever
/// topics this node retains. Local ingest has both copies at hand.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FanoutRoute {
    /// Ingested on this node: channel and addressed scopes both match.
    Local,
    /// Received on a `Channel(id)` topic: channel scopes only.
    Channel,
    /// Received on an `Addressed` topic: addressed scopes only.
    Addressed,
}

impl FanoutRoute {
    fn reaches_channel_scopes(self) -> bool {
        !matches!(self, Self::Addressed)
    }

    pub(crate) fn reaches_addressed_scopes(self) -> bool {
        !matches!(self, Self::Channel)
    }
}

/// What the registry knows about an addressed scope that cannot change for the
/// life of its subscription. Which channels the reader may read is decided per
/// delivery from the reader's current access; the registry holds a
/// channel-scoped token's channels, and the Redis link epoch the subscription's
/// live interest is promised on (see [`Self::on_link_epoch`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AddressedAccess {
    token_channels: Option<Arc<[Uuid]>>,
    link_epoch: u64,
    /// Whether the scope's filter selects by the reader's groups (see
    /// [`crate::reader_groups`]) rather than by `#p`: every `g`-tagged event
    /// of its kinds reaches it, and delivery checks the reader is in one of
    /// the event's groups.
    reader_groups: bool,
}

impl AddressedAccess {
    /// The access of a connection whose token is limited to `token_channels`,
    /// if it is.
    pub fn new(token_channels: Option<&[Uuid]>) -> Self {
        Self {
            token_channels: token_channels.map(Arc::from),
            link_epoch: 0,
            reader_groups: false,
        }
    }

    /// This access, for a filter that selects by the reader's groups: it is
    /// indexed under one community-wide key per kind, and each delivery is
    /// gated on the reader being in a group the event names.
    pub fn for_reader_groups(mut self) -> Self {
        self.reader_groups = true;
        self
    }

    /// This access, for a subscription whose live delivery is promised on the
    /// Redis link `epoch` (see `handlers::req::confirm_addressed_live`). A
    /// link-loss sweep retires only holders on an older epoch, so a REQ that
    /// replaced one on the recovered link survives it.
    pub fn on_link_epoch(mut self, epoch: u64) -> Self {
        self.link_epoch = epoch;
        self
    }

    /// Whether the connection's token reaches `channel_id`.
    pub fn permits(&self, channel_id: Uuid) -> bool {
        self.token_channels
            .as_ref()
            .is_none_or(|allowed| allowed.contains(&channel_id))
    }
}

/// Server-resolved live-routing scope: the community-global topic, a set of
/// authorized channels, an addressed selection of channel events, or any mix.
///
/// Each filter of a live subscription has its own scope, and a live event
/// reaches the subscription only through a filter that both matches the event
/// and has the event's channel (or the global topic, for a channel-less event)
/// in its scope. Filters are ORed, so one request-wide scope would let a
/// filter receive a channel that only a sibling filter may read.
///
/// The same type describes a subscription's retained pubsub topics: the union
/// of its filters' scopes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubscriptionScope {
    global: bool,
    channels: Vec<Uuid>,
    /// Channel events the filter selects by its `#p`, from any channel the
    /// reader may read. Set only for a filter that opted in (see
    /// [`crate::addressed`]).
    addressed: Option<AddressedAccess>,
}

impl SubscriptionScope {
    /// Community-global events only.
    pub fn global() -> Self {
        Self {
            global: true,
            ..Self::default()
        }
    }

    /// Events from any of these authorized channels. Duplicates are dropped.
    pub fn channels(channel_ids: impl IntoIterator<Item = Uuid>) -> Self {
        let mut scope = Self::default();
        for channel_id in channel_ids {
            scope.add_channel(channel_id);
        }
        scope
    }

    /// This scope plus community-global events.
    pub fn with_global(mut self) -> Self {
        self.global = true;
        self
    }

    /// This scope plus the channel events the filter's `#p` selects. The
    /// filter must be one [`crate::addressed::parse_req`] accepted: kinds
    /// within [`ADDRESSED_KINDS`] and a `#p`, which index it. A channel-less
    /// event of those kinds matches the same filter in history, so the scope
    /// also takes the community-global topic, whose own gates apply.
    pub fn with_addressed(mut self, access: AddressedAccess) -> Self {
        self.addressed = Some(access);
        self.global = true;
        self
    }

    /// This scope plus the channel events that name a group, for a filter
    /// that selects by the reader's groups (see [`crate::reader_groups`]).
    /// Unlike [`Self::with_addressed`] it takes no community-global topic: an
    /// event with no channel never counts as a group mention.
    pub fn with_reader_groups(mut self, access: AddressedAccess) -> Self {
        self.addressed = Some(access.for_reader_groups());
        self
    }

    fn add_channel(&mut self, channel_id: Uuid) {
        // Sorted, so equal sets compare equal whatever the request order and
        // `matches_channel` can binary-search.
        if let Err(at) = self.channels.binary_search(&channel_id) {
            self.channels.insert(at, channel_id);
        }
    }

    /// Drop `channel_id`. Returns whether the scope held it.
    fn remove_channel(&mut self, channel_id: Uuid) -> bool {
        let before = self.channels.len();
        self.channels.retain(|candidate| *candidate != channel_id);
        self.channels.len() != before
    }

    /// Whether this scope delivers an event of `channel_id` (`None`: a
    /// channel-less event) that arrived on `route`, and if so whether it
    /// does through the addressed scope. An addressed delivery does not name
    /// its channel, so the caller must prove the reader reads it.
    fn matches_channel(&self, channel_id: Option<Uuid>, route: FanoutRoute) -> Option<bool> {
        let Some(channel_id) = channel_id else {
            return self.global.then_some(false);
        };
        let addressed = route.reaches_addressed_scopes()
            && self
                .addressed
                .as_ref()
                .is_some_and(|access| access.permits(channel_id));
        let named =
            route.reaches_channel_scopes() && self.channels.binary_search(&channel_id).is_ok();
        // Fail closed: a delivery any addressed scope makes is gated.
        (addressed || named).then_some(addressed)
    }

    fn is_empty(&self) -> bool {
        !self.global && self.channels.is_empty() && self.addressed.is_none()
    }

    /// The union of `scopes`: every topic any of them retains, once.
    pub fn union<'a>(scopes: impl IntoIterator<Item = &'a SubscriptionScope>) -> Self {
        let mut union = Self::default();
        for scope in scopes {
            union.global |= scope.global;
            for &channel_id in &scope.channels {
                union.add_channel(channel_id);
            }
            if union.addressed.is_none() {
                union.addressed.clone_from(&scope.addressed);
            }
        }
        union
    }

    /// Return the channels retained by this routing scope.
    pub fn channel_ids(&self) -> &[Uuid] {
        &self.channels
    }

    /// Whether this routing scope retains the community-global topic.
    pub fn is_global(&self) -> bool {
        self.global
    }

    /// Whether this routing scope retains the addressed topic.
    pub fn is_addressed(&self) -> bool {
        self.addressed.is_some()
    }
}

/// Index key combining a channel and event kind for O(1) fan-out lookups.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct IndexKey {
    /// The channel this key is scoped to.
    pub channel_id: Uuid,
    /// The Nostr event kind this key is scoped to.
    pub kind: Kind,
}

/// A value that every filter of a global subscription is constrained to, so
/// fan-out only visits subscriptions naming the event's own value.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum GlobalSelector {
    /// A `#p` recipient.
    P(String),
    /// An event author.
    Author(PublicKey),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct GlobalSelectorIndexKey {
    community_id: CommunityId,
    /// `None` for a kindless filter, which matches the selector at any kind.
    kind: Option<Kind>,
    selector: GlobalSelector,
}

/// Addressed index key: the community, a mention kind, and a `#p` recipient
/// or every group. Independent of the global selector index and its budget.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct AddressedIndexKey {
    community_id: CommunityId,
    kind: Kind,
    selector: AddressedSelector,
}

/// What an addressed filter selects mentions by.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum AddressedSelector {
    /// A `#p` recipient.
    P(String),
    /// Any group: one community-wide key per kind that routes every
    /// `g`-tagged event to the subscriptions that read mentions through the
    /// reader's groups (see [`crate::reader_groups`]). Which group the
    /// event names is checked on delivery, by the group queue (see
    /// [`crate::handlers::group_fanout`]), so a join or a leave never moves a
    /// registration. The ordinary fan-out never looks this key up.
    AnyGroup,
}

/// One fan-out index entry a subscription occupies. All slots of one
/// subscription share its community.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum IndexSlot {
    Addressed(AddressedIndexKey),
    ChannelKind(IndexKey),
    ChannelWildcard(Uuid),
    GlobalSelector(GlobalSelectorIndexKey),
    GlobalKind(Kind),
    GlobalWildcard,
}

/// Cancels its token when the registration holding it is dropped, so a close
/// waiting for a silenced holder's room stops the moment that holder is gone.
#[derive(Debug)]
struct RetireOnDrop(tokio_util::sync::CancellationToken);

impl Drop for RetireOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// What one attempt to queue a frame on a connection's outbound channel did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameSend {
    /// The frame was queued.
    Queued,
    /// The outbound buffer is full: the client is not draining.
    Full,
    /// The connection is closing or gone.
    Closed,
}

/// What [`SubscriptionRegistry::send_to_addressed_holder`] did with a frame.
#[derive(Debug)]
pub enum AddressedSend {
    /// The frame was queued.
    Queued,
    /// The buffer was full: the frame was lost and the holder silenced. The
    /// token is cancelled when the holder leaves the registry.
    Lost(tokio_util::sync::CancellationToken),
    /// The connection is closing; its teardown retires the holder.
    ConnectionClosed,
}

/// A registered live subscription: each filter with its server-resolved scope.
#[derive(Debug, Clone)]
struct LiveSubscription {
    community_id: CommunityId,
    /// Which registration this is: unique per registry, so a same-ID
    /// replacement is told apart from the holder a match was found on.
    generation: u64,
    filters: Vec<(Filter, SubscriptionScope)>,
    /// Delivery has stopped: a live mention frame could not be queued, and
    /// the subscription is being closed (see
    /// [`SubscriptionRegistry::send_to_addressed_holder`]). Nothing more is
    /// sent to it. Dropping the registration, by whatever path removes it,
    /// cancels the close's wait for room.
    silenced: Option<Arc<RetireOnDrop>>,
    /// The relay lost a group mention this subscription may have been owed,
    /// and its close is scheduled (see
    /// [`SubscriptionRegistry::claim_group_loss`]). It keeps receiving until
    /// that close, so one close is enough however many mentions are lost.
    group_loss_claimed: bool,
}

/// One subscription an event matched, as fan-out found it: who, which
/// registration, and whether the match went through an addressed scope. The
/// access gate reads the flag the match was made with, and delivery sends only
/// while the registration is still the holder
/// ([`SubscriptionRegistry::send_to_holder`]); neither re-reads the ID, which a
/// same-ID REQ may have handed to a different subscription since.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FanoutMatch {
    /// The connection and subscription ID.
    pub key: (ConnId, SubId),
    /// The registration that matched.
    pub generation: u64,
    /// Whether the match went through an addressed scope, which proves nothing
    /// about the channel.
    pub addressed: bool,
    /// Whether the matched subscription is a live mention subscription, by
    /// whichever of its filters matched. Separate from `addressed`: a
    /// channel-less event matches it through its global scope, which says
    /// nothing about the channel but still means the subscription was promised
    /// every mention. `send_fanout_frames` ends the connection when it cannot
    /// queue the frame of such a match.
    pub holder_addressed: bool,
}

impl FanoutMatch {
    /// The matched connection.
    pub fn conn_id(&self) -> ConnId {
        self.key.0
    }

    /// The matched subscription ID.
    pub fn sub_id(&self) -> &str {
        &self.key.1
    }
}

/// How an event matched a subscription's filters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FilterMatch {
    /// Some filter that matched has an addressed scope.
    addressed: bool,
    /// Every filter that matched is a reader-groups filter, so the event is a
    /// mention only if the reader is in one of the groups it names. The
    /// ordinary fan-out leaves such a match to the group queue.
    only_by_groups: bool,
}

impl std::borrow::Borrow<(ConnId, SubId)> for FanoutMatch {
    fn borrow(&self) -> &(ConnId, SubId) {
        &self.key
    }
}

impl LiveSubscription {
    /// The pubsub topics this subscription retains.
    fn topics(&self) -> SubscriptionScope {
        SubscriptionScope::union(self.filters.iter().map(|(_, scope)| scope))
    }

    /// Whether some filter both matches `event` and has its channel in scope
    /// for `route`. A read-state signal reaches only a filter that names its
    /// kind: a client that did not ask for it has no use for it.
    fn matches(&self, event: &StoredEvent, route: FanoutRoute) -> Option<FilterMatch> {
        let must_name_kind = must_name_kind(event);
        let mut matched: Option<FilterMatch> = None;
        for (filter, scope) in &self.filters {
            if must_name_kind && filter.kinds.is_none() {
                continue;
            }
            let Some(addressed) = scope.matches_channel(event.channel_id, route) else {
                continue;
            };
            let by_groups = scope.addressed.as_ref().is_some_and(|a| a.reader_groups);
            // A reader-groups filter holds only for an event that names a
            // group.
            if (by_groups && event_groups(event).is_empty())
                || !filters_match(std::slice::from_ref(filter), event)
            {
                continue;
            }
            matched = Some(match matched {
                None => FilterMatch {
                    addressed,
                    only_by_groups: by_groups,
                },
                Some(so_far) => FilterMatch {
                    addressed: so_far.addressed | addressed,
                    only_by_groups: so_far.only_by_groups && by_groups,
                },
            });
        }
        matched
    }

    /// The Redis link epoch an addressed filter's live delivery is promised
    /// on. `None` for a subscription with no addressed filter.
    fn addressed_epoch(&self) -> Option<u64> {
        self.filters
            .iter()
            .find_map(|(_, scope)| scope.addressed.as_ref().map(|access| access.link_epoch))
    }

    /// Whether this subscription has an addressed filter. Addressed filters
    /// are never mixed with others, so it then has nothing else.
    fn is_addressed(&self) -> bool {
        self.filters
            .iter()
            .any(|(_, scope)| scope.addressed.is_some())
    }

    /// Stop delivery; the returned token is cancelled when this registration
    /// is dropped.
    fn silence(&mut self) -> tokio_util::sync::CancellationToken {
        let retired = tokio_util::sync::CancellationToken::new();
        self.silenced = Some(Arc::new(RetireOnDrop(retired.clone())));
        retired
    }

    /// Every index entry that can surface an event this subscription matches.
    /// Each filter is indexed under its own channels; the filters with a
    /// global scope share the global indexes.
    fn index_slots(&self) -> HashSet<IndexSlot> {
        let mut slots = HashSet::new();
        let mut global_filters = Vec::new();
        for (filter, scope) in &self.filters {
            let kinds = filter.kinds.as_ref();
            for &channel_id in &scope.channels {
                match kinds {
                    // No `kinds` constraint: every kind in this channel.
                    None => {
                        slots.insert(IndexSlot::ChannelWildcard(channel_id));
                    }
                    // Per NIP-01, `kinds: []` matches nothing, so an empty
                    // list adds no slot.
                    Some(kinds) => {
                        slots.extend(
                            kinds
                                .iter()
                                .map(|&kind| IndexSlot::ChannelKind(IndexKey { channel_id, kind })),
                        );
                    }
                }
            }
            if scope.addressed.is_some() {
                slots.extend(addressed_index_keys(
                    self.community_id,
                    filter,
                    scope.addressed.as_ref().is_some_and(|a| a.reader_groups),
                ));
            }
            if scope.global {
                global_filters.push(filter);
            }
        }
        if global_filters.is_empty() {
            return slots;
        }
        // When every global filter is p- or author-constrained, they use the
        // narrower selector index; otherwise all of them stay on the generic
        // kind/wildcard indexes.
        if let Some(keys) =
            extract_global_selector_index_keys(self.community_id, global_filters.iter().copied())
        {
            slots.extend(keys.into_iter().map(IndexSlot::GlobalSelector));
            return slots;
        }
        for filter in global_filters {
            match &filter.kinds {
                None => {
                    slots.insert(IndexSlot::GlobalWildcard);
                }
                Some(kinds) => {
                    slots.extend(kinds.iter().map(|&kind| IndexSlot::GlobalKind(kind)));
                }
            }
        }
        slots
    }
}

/// A removed subscription's server-resolved routing scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemovedSubscription {
    /// Server-resolved community this subscription belonged to.
    pub community_id: CommunityId,
    /// Server-resolved topics retained by the removed subscription.
    pub scope: SubscriptionScope,
}

/// Result of removing one revoked channel from a live subscription scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelSubscriptionUpdate {
    /// Client-supplied subscription identifier.
    pub sub_id: SubId,
    /// Whether no topics remain and the subscription was removed.
    pub removed: bool,
}

/// Thread-safe registry of active subscriptions with targeted in-memory fan-out indexes.
#[derive(Debug, Default)]
pub struct SubscriptionRegistry {
    /// The generation the next registration takes.
    next_generation: AtomicU64,
    /// Maps conn_id → sub_id → live subscription (filters with their scopes).
    /// Storing scopes alongside filters enables O(1) targeted index removal
    /// and gives lifecycle code the exact Redis topics to release.
    subs: DashMap<ConnId, HashMap<SubId, LiveSubscription>>,
    channel_kind_index: DashMap<(CommunityId, IndexKey), Vec<(ConnId, SubId)>>,
    /// Subscriptions with a channel_id but no kind filter — need to receive ALL kinds.
    channel_wildcard_index: DashMap<(CommunityId, Uuid), Vec<(ConnId, SubId)>>,
    /// Global subscriptions indexed by kind — avoids O(all_subs) scan for global events.
    global_kind_index: DashMap<(CommunityId, Kind), Vec<(ConnId, SubId)>>,
    /// Global subscriptions indexed by kind and a `#p` recipient or author.
    global_selector_index: DashMap<GlobalSelectorIndexKey, Vec<(ConnId, SubId)>>,
    /// Global subscriptions with no kind filter — wildcard, receives all global events.
    global_wildcard_index: DashMap<CommunityId, Vec<(ConnId, SubId)>>,
    /// Addressed subscriptions by community, mention kind and `#p` recipient.
    /// Its own index, so it never depends on sibling filters or on the global
    /// selector index's key budget.
    addressed_index: DashMap<AddressedIndexKey, Vec<(ConnId, SubId)>>,
}

impl SubscriptionRegistry {
    /// Creates a new empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces any existing subscription with the same sub_id (NIP-01), scoped
    /// to the server-resolved community that owns the connection. Every filter
    /// gets the same scope: `channel_id`, or community-global when `None`.
    pub fn register_scoped(
        &self,
        community_id: CommunityId,
        conn_id: ConnId,
        sub_id: SubId,
        filters: Vec<Filter>,
        channel_id: Option<Uuid>,
    ) -> Option<RemovedSubscription> {
        let scope = channel_id
            .map(|channel_id| SubscriptionScope::channels([channel_id]))
            .unwrap_or_else(SubscriptionScope::global);
        self.register_same_scope(community_id, conn_id, sub_id, filters, scope)
    }

    /// Register a subscription whose every filter is scoped to all of
    /// `channel_ids`.
    pub fn register_channels_scoped(
        &self,
        community_id: CommunityId,
        conn_id: ConnId,
        sub_id: SubId,
        filters: Vec<Filter>,
        channel_ids: Vec<Uuid>,
    ) -> Option<RemovedSubscription> {
        self.register_same_scope(
            community_id,
            conn_id,
            sub_id,
            filters,
            SubscriptionScope::channels(channel_ids),
        )
    }

    fn register_same_scope(
        &self,
        community_id: CommunityId,
        conn_id: ConnId,
        sub_id: SubId,
        filters: Vec<Filter>,
        scope: SubscriptionScope,
    ) -> Option<RemovedSubscription> {
        let filters = filters
            .into_iter()
            .map(|filter| (filter, scope.clone()))
            .collect();
        self.register_filters_scoped(community_id, conn_id, sub_id, filters)
    }

    /// Register a subscription in which each filter has its own
    /// server-resolved scope, replacing any existing subscription with the
    /// same sub_id (NIP-01). Returns the replaced subscription, whose topics
    /// the caller releases.
    pub fn register_filters_scoped(
        &self,
        community_id: CommunityId,
        conn_id: ConnId,
        sub_id: SubId,
        filters: Vec<(Filter, SubscriptionScope)>,
    ) -> Option<RemovedSubscription> {
        let removed = self.remove_subscription(conn_id, &sub_id);

        let subscription = LiveSubscription {
            community_id,
            generation: self.next_generation.fetch_add(1, Ordering::SeqCst),
            filters,
            silenced: None,
            group_loss_claimed: false,
        };
        let slots = subscription.index_slots();
        self.subs
            .entry(conn_id)
            .or_default()
            .insert(sub_id.clone(), subscription);
        metrics::gauge!("buzz_subscriptions_active").increment(1.0);

        for slot in slots {
            self.add_to_slot(community_id, slot, conn_id, &sub_id);
        }

        removed
    }

    /// Test-only convenience wrapper preserving the original single-tenant test API.
    #[cfg(test)]
    pub fn register(
        &self,
        conn_id: ConnId,
        sub_id: SubId,
        filters: Vec<Filter>,
        channel_id: Option<Uuid>,
    ) {
        self.register_scoped(test_community(), conn_id, sub_id, filters, channel_id);
    }

    /// Remove a single subscription and clean up its index entries.
    pub fn remove_subscription(
        &self,
        conn_id: ConnId,
        sub_id: &str,
    ) -> Option<RemovedSubscription> {
        self.remove_subscription_inner(conn_id, sub_id, || {})
    }

    fn remove_subscription_inner<F>(
        &self,
        conn_id: ConnId,
        sub_id: &str,
        after_remove: F,
    ) -> Option<RemovedSubscription>
    where
        F: FnOnce(),
    {
        let mut conn_subs = self.subs.get_mut(&conn_id)?;
        let subscription = conn_subs.remove(sub_id)?;

        after_remove();
        self.remove_from_index(conn_id, sub_id, &subscription);
        drop(conn_subs);

        metrics::gauge!("buzz_subscriptions_active").decrement(1.0);
        Some(RemovedSubscription {
            community_id: subscription.community_id,
            scope: subscription.topics(),
        })
    }

    /// Remove all subscriptions for a connection and clean up index entries.
    pub fn remove_connection(&self, conn_id: ConnId) -> Vec<RemovedSubscription> {
        let mut removed = Vec::new();
        if let Some((_, conn_subs)) = self.subs.remove(&conn_id) {
            let count = conn_subs.len();
            for (sub_id, subscription) in &conn_subs {
                self.remove_from_index(conn_id, sub_id, subscription);
                removed.push(RemovedSubscription {
                    community_id: subscription.community_id,
                    scope: subscription.topics(),
                });
            }
            metrics::gauge!("buzz_subscriptions_active").decrement(count as f64);
        }
        removed
    }

    /// Remove one revoked channel from every filter of every matching
    /// subscription in a community. Each affected subscription is reported
    /// once, because it retained the channel's topic once. A subscription keeps
    /// its other channels and any global scope; one with no topics left is
    /// removed entirely.
    pub fn remove_channel_subscriptions_scoped(
        &self,
        community_id: CommunityId,
        conn_id: ConnId,
        channel_id: Uuid,
    ) -> Vec<ChannelSubscriptionUpdate> {
        let sub_ids: Vec<SubId> = self
            .subs
            .get(&conn_id)
            .map(|conn_subs| {
                conn_subs
                    .iter()
                    .filter_map(|(sub_id, subscription)| {
                        (subscription.community_id == community_id
                            && subscription
                                .filters
                                .iter()
                                .any(|(_, scope)| scope.channel_ids().contains(&channel_id)))
                        .then_some(sub_id.clone())
                    })
                    .collect()
            })
            .unwrap_or_default();

        let mut updates = Vec::with_capacity(sub_ids.len());
        for sub_id in sub_ids {
            let Some(mut conn_subs) = self.subs.get_mut(&conn_id) else {
                break;
            };
            let Some(subscription) = conn_subs.get_mut(&sub_id) else {
                continue;
            };
            let before = subscription.index_slots();
            let mut held = false;
            for (_, scope) in &mut subscription.filters {
                held |= scope.remove_channel(channel_id);
            }
            if !held {
                // A same-ID replacement took the ID after the snapshot.
                continue;
            }
            let removed = subscription.topics().is_empty();
            // Drop only the slots no remaining filter needs, so the
            // subscription stays reachable for its other topics throughout.
            let after = subscription.index_slots();
            for slot in before.difference(&after) {
                self.remove_from_slot(community_id, slot, conn_id, &sub_id);
            }
            if removed {
                conn_subs.remove(&sub_id);
                metrics::gauge!("buzz_subscriptions_active").decrement(1.0);
            }
            updates.push(ChannelSubscriptionUpdate { sub_id, removed });
        }
        updates
    }

    /// Test-only convenience wrapper preserving the original single-tenant test API.
    #[cfg(test)]
    pub fn remove_channel_subscriptions(&self, conn_id: ConnId, channel_id: Uuid) -> Vec<SubId> {
        self.remove_channel_subscriptions_scoped(test_community(), conn_id, channel_id)
            .into_iter()
            .filter(|update| update.removed)
            .map(|update| update.sub_id)
            .collect()
    }

    /// Return the distinct connection IDs holding any subscription scoped to
    /// `channel_id` (both kind-filtered and wildcard channel subscriptions) in
    /// one server-resolved community.
    pub fn channel_subscriber_conns_scoped(
        &self,
        community_id: CommunityId,
        channel_id: Uuid,
    ) -> Vec<ConnId> {
        let mut conns: HashSet<ConnId> = HashSet::new();
        for entry in self.channel_kind_index.iter() {
            if entry.key().0 == community_id && entry.key().1.channel_id == channel_id {
                conns.extend(entry.value().iter().map(|(conn_id, _)| *conn_id));
            }
        }
        if let Some(entry) = self.channel_wildcard_index.get(&(community_id, channel_id)) {
            conns.extend(entry.value().iter().map(|(conn_id, _)| *conn_id));
        }
        conns.into_iter().collect()
    }

    /// Test-only convenience wrapper preserving the original single-tenant test API.
    #[cfg(test)]
    pub fn channel_subscriber_conns(&self, channel_id: Uuid) -> Vec<ConnId> {
        self.channel_subscriber_conns_scoped(test_community(), channel_id)
    }

    /// Return every subscription whose filters match the given event in one
    /// server-resolved community.
    #[tracing::instrument(skip_all)]
    pub fn fan_out_scoped(
        &self,
        community_id: CommunityId,
        event: &StoredEvent,
    ) -> Vec<FanoutMatch> {
        self.fan_out_routed(community_id, event, FanoutRoute::Local)
    }

    /// [`Self::fan_out_scoped`] for an event that arrived on the topic `route`
    /// names: only the scopes that topic delivers to match.
    #[tracing::instrument(skip_all)]
    pub fn fan_out_routed(
        &self,
        community_id: CommunityId,
        event: &StoredEvent,
        route: FanoutRoute,
    ) -> Vec<FanoutMatch> {
        let mut results = Vec::new();
        let mut seen = HashSet::new();

        if let Some(channel_id) = event.channel_id {
            if route.reaches_channel_scopes() {
                let key = IndexKey {
                    channel_id,
                    kind: event.event.kind,
                };
                if let Some(candidates) = self
                    .channel_kind_index
                    .get(&(community_id, key))
                    .map(|entry| entry.value().clone())
                {
                    for (conn_id, sub_id) in candidates {
                        self.push_match(
                            conn_id,
                            &sub_id,
                            community_id,
                            event,
                            route,
                            &mut results,
                            &mut seen,
                        );
                    }
                }
                // Also check wildcard (channel-only, kindless) index.
                if let Some(wildcards) = self
                    .channel_wildcard_index
                    .get(&(community_id, channel_id))
                    .map(|entry| entry.value().clone())
                {
                    for (conn_id, sub_id) in wildcards {
                        self.push_match(
                            conn_id,
                            &sub_id,
                            community_id,
                            event,
                            route,
                            &mut results,
                            &mut seen,
                        );
                    }
                }
            }
            if route.reaches_addressed_scopes() {
                for key in addressed_event_keys(community_id, event) {
                    if let Some(candidates) = self
                        .addressed_index
                        .get(&key)
                        .map(|entry| entry.value().clone())
                    {
                        for (conn_id, sub_id) in candidates {
                            self.push_match(
                                conn_id,
                                &sub_id,
                                community_id,
                                event,
                                route,
                                &mut results,
                                &mut seen,
                            );
                        }
                    }
                }
            }
        } else {
            // Global event (channel_id = None) — use global indexes for sub-linear fan-out.
            // Only filters with a global scope are in these indexes, and
            // `push_match` re-checks the matching filter's scope.
            // Skips the kindless lists, which can be long, for an event none of
            // them can receive.
            let must_name_kind = must_name_kind(event);
            let selector_keys = event_global_selectors(event)
                .into_iter()
                .flat_map(|selector| {
                    [Some(event.event.kind), None].map(|kind| GlobalSelectorIndexKey {
                        community_id,
                        kind,
                        selector: selector.clone(),
                    })
                })
                .filter(|key| key.kind.is_some() || !must_name_kind);
            for key in selector_keys {
                if let Some(candidates) = self
                    .global_selector_index
                    .get(&key)
                    .map(|entry| entry.value().clone())
                {
                    for (conn_id, sub_id) in candidates {
                        self.push_match(
                            conn_id,
                            &sub_id,
                            community_id,
                            event,
                            route,
                            &mut results,
                            &mut seen,
                        );
                    }
                }
            }
            if let Some(candidates) = self
                .global_kind_index
                .get(&(community_id, event.event.kind))
                .map(|entry| entry.value().clone())
            {
                for (conn_id, sub_id) in candidates {
                    self.push_match(
                        conn_id,
                        &sub_id,
                        community_id,
                        event,
                        route,
                        &mut results,
                        &mut seen,
                    );
                }
            }
            // Also check global wildcard (kindless global subs).
            if let Some(wildcards) = self
                .global_wildcard_index
                .get(&community_id)
                .filter(|_| !must_name_kind)
                .map(|entry| entry.value().clone())
            {
                for (conn_id, sub_id) in wildcards {
                    self.push_match(
                        conn_id,
                        &sub_id,
                        community_id,
                        event,
                        route,
                        &mut results,
                        &mut seen,
                    );
                }
            }
        }

        // NOTE: The scoping invariant is per filter and symmetric:
        // - A filter without a global scope does NOT receive global events.
        // - A filter receives a channel event only if that channel is in its
        //   own scope, never through a sibling filter's scope.
        // This prevents both directions of information leakage: channel content
        // leaking to global subscribers, and global infrastructure events (like
        // membership notifications) leaking to channel subscribers.

        results
    }

    /// Test-only convenience wrapper preserving the original single-tenant test API.
    #[cfg(test)]
    pub fn fan_out(&self, event: &StoredEvent) -> Vec<(ConnId, SubId)> {
        ids(self.fan_out_scoped(test_community(), event))
    }

    /// Return the filters for a specific subscription, or `None` if not found.
    pub fn get_filters(&self, conn_id: ConnId, sub_id: &str) -> Option<Vec<Filter>> {
        self.subs.get(&conn_id).and_then(|conn_subs| {
            conn_subs.get(sub_id).map(|subscription| {
                subscription
                    .filters
                    .iter()
                    .map(|(filter, _)| filter.clone())
                    .collect()
            })
        })
    }

    /// How many addressed subscriptions `conn_id` holds, not counting `sub_id`
    /// (the ID a REQ is about to replace).
    pub fn addressed_subscription_count(&self, conn_id: ConnId, replacing: &str) -> usize {
        self.subs.get(&conn_id).map_or(0, |conn_subs| {
            conn_subs
                .iter()
                .filter(|(sub_id, subscription)| {
                    sub_id.as_str() != replacing && subscription.is_addressed()
                })
                .count()
        })
    }

    /// Whether any addressed subscription is indexed for `event`'s kind and one
    /// of its `p` tags, or reads it through its reader's groups. A cheap index
    /// probe, so a node can drop an addressed event nobody here reads before it
    /// takes a queue slot.
    pub fn has_addressed_interest(&self, community_id: CommunityId, event: &StoredEvent) -> bool {
        addressed_event_keys(community_id, event)
            .iter()
            .any(|key| self.addressed_index.contains_key(key))
            || self.has_group_interest(community_id, event)
    }

    /// The addressed subscriptions on this node whose live delivery is
    /// promised on a Redis link epoch before `epoch`, as `(conn, sub,
    /// generation)`: after the link moved to `epoch` they may have lost
    /// mentions they cannot recover. One promised on `epoch` or later was
    /// confirmed after the loss and is not among them.
    pub fn addressed_subscriptions_before(&self, epoch: u64) -> Vec<(ConnId, SubId, u64)> {
        let mut found = Vec::new();
        for conn_entry in self.subs.iter() {
            for (sub_id, subscription) in conn_entry.value() {
                if subscription
                    .addressed_epoch()
                    .is_some_and(|promised| promised < epoch)
                {
                    found.push((*conn_entry.key(), sub_id.clone(), subscription.generation));
                }
            }
        }
        found
    }

    /// Every addressed subscription on this node, whatever epoch it is on.
    #[cfg(test)]
    pub fn addressed_subscriptions(&self) -> Vec<(ConnId, SubId)> {
        self.addressed_subscriptions_before(u64::MAX)
            .into_iter()
            .map(|(conn_id, sub_id, _)| (conn_id, sub_id))
            .collect()
    }

    /// Remove `sub_id` only while registration `generation` still holds it, so
    /// a sweep that listed a holder cannot retire a same-ID replacement.
    pub fn remove_holder(
        &self,
        conn_id: ConnId,
        sub_id: &str,
        generation: u64,
    ) -> Option<RemovedSubscription> {
        let mut conn_subs = self.subs.get_mut(&conn_id)?;
        if conn_subs.get(sub_id)?.generation != generation {
            return None;
        }
        let subscription = conn_subs.remove(sub_id)?;
        self.remove_from_index(conn_id, sub_id, &subscription);
        drop(conn_subs);

        metrics::gauge!("buzz_subscriptions_active").decrement(1.0);
        Some(RemovedSubscription {
            community_id: subscription.community_id,
            scope: subscription.topics(),
        })
    }

    /// Run `send` only while the registration `found` matched still holds its
    /// ID. The registration cannot be replaced while `send` runs: the holder
    /// is read under the connection's map entry, which a replacement needs to
    /// write. So a match is delivered to the subscription it was made on, or
    /// to nobody; never to a same-ID replacement it was not made for.
    /// `send` must not touch the registry.
    pub fn send_to_holder<R>(&self, found: &FanoutMatch, send: impl FnOnce() -> R) -> Option<R> {
        let conn_subs = self.subs.get(&found.key.0)?;
        let holder = conn_subs.get(&found.key.1)?;
        (holder.generation == found.generation && holder.silenced.is_none()).then(send)
    }

    /// [`Self::send_to_holder`] for a live mention subscription, whose lost
    /// frame is a mention the client cannot see. `send` reports whether the
    /// frame was queued. One that was not silences the holder in the same
    /// critical section, so no other fan-out worker can queue a frame for it
    /// after the lost one; it stays registered until its close retires it
    /// under the lifecycle lock (see
    /// `handlers::close::close_overflowed_mention_subscription`).
    ///
    /// `None` when the match's registration is gone, replaced or already
    /// silenced. A connection that is closing is not silenced: its teardown
    /// retires the holder, and a closed channel is not a full buffer.
    ///
    /// The critical section is the shard's write guard. In the one workload
    /// measured (`addressed_send_contention`, synthetic sends) it was faster
    /// than the read guard on one shard and comparable when spread over
    /// shards; the benchmark leaves out the frame conversion and the tokio
    /// send.
    pub fn send_to_addressed_holder(
        &self,
        found: &FanoutMatch,
        send: impl FnOnce() -> FrameSend,
    ) -> Option<AddressedSend> {
        let mut conn_subs = self.subs.get_mut(&found.key.0)?;
        let holder = conn_subs.get_mut(&found.key.1)?;
        if holder.generation != found.generation || holder.silenced.is_some() {
            return None;
        }
        match send() {
            FrameSend::Queued => Some(AddressedSend::Queued),
            FrameSend::Closed => Some(AddressedSend::ConnectionClosed),
            FrameSend::Full => Some(AddressedSend::Lost(holder.silence())),
        }
    }

    /// Run `enqueue` for the registration of `sub_id` on `conn_id` only while
    /// it is not silenced, holding the same guard a live send takes, so a
    /// history replay frame and a live loss cannot interleave: either the
    /// replay frame is queued first, or the replay sees the silence and stops
    /// (the close sends the terminal frame). `None` when it is silenced. A
    /// registration that is not there cannot be sent to live, so nothing
    /// races `enqueue`.
    pub fn unless_silenced<R>(
        &self,
        conn_id: ConnId,
        sub_id: &str,
        enqueue: impl FnOnce() -> R,
    ) -> Option<R> {
        let conn_subs = self.subs.get_mut(&conn_id);
        let silenced = conn_subs
            .as_ref()
            .and_then(|conn_subs| conn_subs.get(sub_id))
            .is_some_and(|holder| holder.silenced.is_some());
        let result = (!silenced).then(enqueue);
        drop(conn_subs);
        result
    }

    /// Return the total number of active subscriptions across all connections.
    pub fn total_subscriptions(&self) -> usize {
        self.subs.iter().map(|e| e.value().len()).sum()
    }

    /// Return the total number of connections with at least one active subscription.
    pub fn total_connections(&self) -> usize {
        self.subs.len()
    }

    /// Snapshot the number of active subscriptions per community.
    ///
    /// The usage poller sums it into `buzz_total_subscriptions`.
    /// Snapshotting avoids gauge drift from mismatched inc/dec across communities.
    pub fn per_community_subscriptions(&self) -> std::collections::HashMap<CommunityId, u64> {
        let mut counts: std::collections::HashMap<CommunityId, u64> =
            std::collections::HashMap::new();
        for conn_entry in self.subs.iter() {
            for subscription in conn_entry.value().values() {
                *counts.entry(subscription.community_id).or_default() += 1;
            }
        }
        counts
    }

    #[allow(clippy::too_many_arguments)] // one private helper; every call passes the same fan-out state
    fn push_match(
        &self,
        conn_id: ConnId,
        sub_id: &str,
        community_id: CommunityId,
        event: &StoredEvent,
        route: FanoutRoute,
        results: &mut Vec<FanoutMatch>,
        seen: &mut HashSet<(ConnId, SubId)>,
    ) {
        if let Some((found, how)) = self.find_match(conn_id, sub_id, community_id, event, route) {
            if !how.only_by_groups && seen.insert(found.key.clone()) {
                results.push(found);
            }
        }
    }

    /// The match of `event` with the registration now under `sub_id`, if any.
    fn find_match(
        &self,
        conn_id: ConnId,
        sub_id: &str,
        community_id: CommunityId,
        event: &StoredEvent,
        route: FanoutRoute,
    ) -> Option<(FanoutMatch, FilterMatch)> {
        let conn_subs = self.subs.get(&conn_id)?;
        let subscription = conn_subs.get(sub_id)?;
        // Candidate snapshots can become stale while a same-ID replacement
        // moves the subscription. Re-check its authoritative per-filter
        // scope before matching so an old index entry cannot deliver
        // across scopes.
        if subscription.community_id != community_id {
            return None;
        }
        let how = subscription.matches(event, route)?;
        let found = FanoutMatch {
            key: (conn_id, sub_id.to_string()),
            generation: subscription.generation,
            addressed: how.addressed,
            holder_addressed: subscription.is_addressed(),
        };
        Some((found, how))
    }

    /// Whether any subscription here reads `event`'s kind through its
    /// reader's groups, and `event` names a group. A cheap index probe, so a
    /// node queues group work only for an event someone may be owed.
    pub fn has_group_interest(&self, community_id: CommunityId, event: &StoredEvent) -> bool {
        any_group_key(community_id, event)
            .is_some_and(|key| self.addressed_index.contains_key(&key))
    }

    /// The subscriptions `event` matches only through their reader-groups
    /// filters: the ones [`Self::fan_out_routed`] leaves out. Each is a
    /// mention only if its reader is in a group the event names, which the
    /// caller checks (see [`crate::handlers::group_fanout`]). A subscription
    /// that also selects the event by `#p` is not here: it gets the event
    /// once, from the ordinary fan-out.
    pub fn fan_out_groups(
        &self,
        community_id: CommunityId,
        event: &StoredEvent,
    ) -> Vec<FanoutMatch> {
        let Some(candidates) = any_group_key(community_id, event).and_then(|key| {
            self.addressed_index
                .get(&key)
                .map(|entry| entry.value().clone())
        }) else {
            return Vec::new();
        };
        candidates
            .into_iter()
            .filter_map(|(conn_id, sub_id)| {
                self.find_match(
                    conn_id,
                    &sub_id,
                    community_id,
                    event,
                    FanoutRoute::Addressed,
                )
            })
            .filter(|(_, how)| how.only_by_groups)
            .map(|(found, _)| found)
            .collect()
    }

    /// Claim the close `found`'s registration is owed because the relay lost
    /// a group mention that may have been its reader's. `true` once per
    /// registration, so many losses schedule one close; `false` when it is
    /// gone, replaced, claimed already or being closed.
    pub fn claim_group_loss(&self, found: &FanoutMatch) -> bool {
        let Some(mut conn_subs) = self.subs.get_mut(&found.key.0) else {
            return false;
        };
        let Some(holder) = conn_subs.get_mut(&found.key.1) else {
            return false;
        };
        let claimed = holder.generation == found.generation
            && holder.silenced.is_none()
            && !holder.group_loss_claimed;
        holder.group_loss_claimed |= claimed;
        claimed
    }

    /// Stop delivery to `found`'s registration so that it can be closed, as a
    /// lost frame does in [`Self::send_to_addressed_holder`]. `None` when it
    /// is gone, replaced or already silenced; otherwise the token that is
    /// cancelled when the registration is dropped.
    pub fn silence(&self, found: &FanoutMatch) -> Option<tokio_util::sync::CancellationToken> {
        let mut conn_subs = self.subs.get_mut(&found.key.0)?;
        let holder = conn_subs.get_mut(&found.key.1)?;
        if holder.generation != found.generation || holder.silenced.is_some() {
            return None;
        }
        Some(holder.silence())
    }

    /// Removes a subscription from every index slot it occupies, using
    /// targeted lookups instead of a full scan.
    fn remove_from_index(&self, conn_id: ConnId, sub_id: &str, subscription: &LiveSubscription) {
        for slot in subscription.index_slots() {
            self.remove_from_slot(subscription.community_id, &slot, conn_id, sub_id);
        }
    }

    fn add_to_slot(
        &self,
        community_id: CommunityId,
        slot: IndexSlot,
        conn_id: ConnId,
        sub_id: &str,
    ) {
        let entry = (conn_id, sub_id.to_string());
        match slot {
            IndexSlot::Addressed(key) => self.addressed_index.entry(key).or_default().push(entry),
            IndexSlot::ChannelKind(key) => self
                .channel_kind_index
                .entry((community_id, key))
                .or_default()
                .push(entry),
            IndexSlot::ChannelWildcard(channel_id) => self
                .channel_wildcard_index
                .entry((community_id, channel_id))
                .or_default()
                .push(entry),
            IndexSlot::GlobalSelector(key) => self
                .global_selector_index
                .entry(key)
                .or_default()
                .push(entry),
            IndexSlot::GlobalKind(kind) => self
                .global_kind_index
                .entry((community_id, kind))
                .or_default()
                .push(entry),
            IndexSlot::GlobalWildcard => self
                .global_wildcard_index
                .entry(community_id)
                .or_default()
                .push(entry),
        }
    }

    fn remove_from_slot(
        &self,
        community_id: CommunityId,
        slot: &IndexSlot,
        conn_id: ConnId,
        sub_id: &str,
    ) {
        match slot {
            IndexSlot::Addressed(key) => {
                remove_index_entry(&self.addressed_index, key, conn_id, sub_id)
            }
            IndexSlot::ChannelKind(key) => remove_index_entry(
                &self.channel_kind_index,
                &(community_id, key.clone()),
                conn_id,
                sub_id,
            ),
            IndexSlot::ChannelWildcard(channel_id) => remove_index_entry(
                &self.channel_wildcard_index,
                &(community_id, *channel_id),
                conn_id,
                sub_id,
            ),
            IndexSlot::GlobalSelector(key) => {
                remove_index_entry(&self.global_selector_index, key, conn_id, sub_id)
            }
            IndexSlot::GlobalKind(kind) => remove_index_entry(
                &self.global_kind_index,
                &(community_id, *kind),
                conn_id,
                sub_id,
            ),
            IndexSlot::GlobalWildcard => {
                remove_index_entry(&self.global_wildcard_index, &community_id, conn_id, sub_id)
            }
        }
    }
}

/// Removes one subscription from an index bucket, then drops the bucket if it
/// is still empty. The bucket guard is released between the two steps, and a
/// registration from another connection can refill the bucket in that gap, so
/// the drop re-checks emptiness under the shard lock.
fn remove_index_entry<K: Eq + Hash>(
    index: &DashMap<K, Vec<(ConnId, SubId)>>,
    key: &K,
    conn_id: ConnId,
    sub_id: &str,
) {
    let emptied = match index.get_mut(key) {
        Some(mut entries) => {
            entries.retain(|(cid, sid)| !(*cid == conn_id && sid == sub_id));
            entries.is_empty()
        }
        None => return,
    };
    if emptied {
        #[cfg(test)]
        test_hooks::before_empty_bucket_drop();
        index.remove_if(key, |_, entries| entries.is_empty());
    }
}

/// Test-only hook into the gap between emptying an index bucket and dropping it.
#[cfg(test)]
mod test_hooks {
    use std::cell::RefCell;

    thread_local! {
        static BEFORE_EMPTY_BUCKET_DROP: RefCell<Option<Box<dyn FnOnce()>>> =
            const { RefCell::new(None) };
    }

    /// Runs `hook` once, on this thread, the next time a bucket is emptied.
    pub(super) fn arm_before_empty_bucket_drop(hook: impl FnOnce() + 'static) {
        BEFORE_EMPTY_BUCKET_DROP.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(super) fn before_empty_bucket_drop() {
        if let Some(hook) = BEFORE_EMPTY_BUCKET_DROP.with(|slot| slot.borrow_mut().take()) {
            hook();
        }
    }
}

/// The `(conn, sub)` pairs of `matches`, for assertions that need no more.
#[cfg(test)]
fn ids(matches: Vec<FanoutMatch>) -> Vec<(ConnId, SubId)> {
    matches.into_iter().map(|found| found.key).collect()
}

fn p_tag() -> SingleLetterTag {
    SingleLetterTag::lowercase(Alphabet::P)
}

/// Most selector-index keys one global subscription may occupy. Keys are the
/// product of a filter's kinds and its `#p` values or authors, so a large
/// filter would otherwise allocate millions of them; past this budget the
/// subscription stays on the kind/wildcard indexes instead.
const MAX_GLOBAL_SELECTOR_KEYS: usize = 4096;

/// Index keys for a global subscription whose every filter is constrained to
/// `#p` recipients or to authors, with or without kinds, within
/// [`MAX_GLOBAL_SELECTOR_KEYS`]. Each filter is keyed by its `#p` values when
/// it names them, else by its authors. `None` means it needs the broader
/// kind/wildcard indexes.
fn extract_global_selector_index_keys<'a>(
    community_id: CommunityId,
    filters: impl IntoIterator<Item = &'a Filter>,
) -> Option<Vec<GlobalSelectorIndexKey>> {
    let p_tag = p_tag();
    let mut seen = HashSet::new();
    let mut keys = Vec::new();
    let mut budget = MAX_GLOBAL_SELECTOR_KEYS;

    for filter in filters {
        let kinds: Vec<Option<Kind>> = match &filter.kinds {
            Some(kinds) if kinds.is_empty() => continue,
            Some(kinds) => kinds.iter().copied().map(Some).collect(),
            None => vec![None],
        };

        let selectors: Vec<GlobalSelector> =
            match (filter.generic_tags.get(&p_tag), &filter.authors) {
                (Some(values), _) => values.iter().cloned().map(GlobalSelector::P).collect(),
                (None, Some(authors)) => authors
                    .iter()
                    .copied()
                    .map(GlobalSelector::Author)
                    .collect(),
                (None, None) => return None,
            };
        if selectors.is_empty() {
            return None;
        }
        budget = budget.checked_sub(kinds.len().saturating_mul(selectors.len()))?;

        for kind in kinds {
            for selector in &selectors {
                let key = GlobalSelectorIndexKey {
                    community_id,
                    kind,
                    selector: selector.clone(),
                };
                if seen.insert(key.clone()) {
                    keys.push(key);
                }
            }
        }
    }

    Some(keys)
}

/// Most `#p` recipients one addressed filter may name. With the four addressed
/// kinds that bounds a filter at 1024 index keys. [`crate::addressed`] refuses
/// a filter over it, so the registry never indexes more.
pub const MAX_ADDRESSED_P_VALUES: usize = 256;

/// The groups `event` mentions: its `g` tags, as push reads them (see
/// `handlers::groups::mentioned_groups_lenient`). Empty for an event with no
/// channel or a kind that does not mention groups.
fn event_groups(event: &StoredEvent) -> Vec<Uuid> {
    crate::handlers::groups::mentioned_groups_lenient(event)
}

/// Addressed index keys for `filter`: each addressed kind it names, crossed
/// with each `#p` recipient. A kind outside [`ADDRESSED_KINDS`] adds none.
///
/// A filter that selects by the reader's groups (`reader_groups`) takes one
/// key per kind that mentions groups instead, whatever group an event names:
/// which group is checked per reader on delivery.
fn addressed_index_keys(
    community_id: CommunityId,
    filter: &Filter,
    reader_groups: bool,
) -> impl Iterator<Item = IndexSlot> + '_ {
    let recipients = filter.generic_tags.get(&p_tag());
    let selectors: Vec<AddressedSelector> = if reader_groups {
        vec![AddressedSelector::AnyGroup]
    } else {
        recipients
            .into_iter()
            .flatten()
            .map(|p| AddressedSelector::P(p.clone()))
            .collect()
    };
    filter
        .kinds
        .iter()
        .flatten()
        .copied()
        .flat_map(move |kind| {
            selectors
                .clone()
                .into_iter()
                .filter(move |selector| selector_takes_kind(selector, kind))
                .map(move |selector| {
                    IndexSlot::Addressed(AddressedIndexKey {
                        community_id,
                        kind,
                        selector,
                    })
                })
        })
}

/// Whether an addressed filter selecting by `selector` may name `kind`: the
/// live mention kinds for `#p`, the kinds that mention groups for the
/// reader's groups.
fn selector_takes_kind(selector: &AddressedSelector, kind: Kind) -> bool {
    match selector {
        AddressedSelector::P(_) => is_addressed_kind(kind),
        AddressedSelector::AnyGroup => {
            crate::handlers::groups::mentions_groups(u32::from(kind.as_u16()))
        }
    }
}

/// The addressed index keys an event can be routed by: its kind crossed with
/// each distinct `p` tag. Empty for a kind addressed filters cannot name.
/// Groups have their own key, [`any_group_key`].
fn addressed_event_keys(community_id: CommunityId, event: &StoredEvent) -> Vec<AddressedIndexKey> {
    let kind = event.event.kind;
    let mut seen = HashSet::new();
    let mut keys = Vec::new();
    let mut push = |selector: AddressedSelector| {
        if selector_takes_kind(&selector, kind) && seen.insert(selector.clone()) {
            keys.push(AddressedIndexKey {
                community_id,
                kind,
                selector,
            });
        }
    };
    // Must read `p` tags exactly as `buzz_core::filter::filters_match` does.
    for tag in event.event.tags.iter() {
        if tag.kind().to_string() != "p" {
            continue;
        }
        if let Some(value) = tag.content() {
            push(AddressedSelector::P(value.to_string()));
        }
    }
    keys
}

/// The index key of the subscriptions that may read `event` through their
/// reader's groups. `None` when it names no group.
fn any_group_key(community_id: CommunityId, event: &StoredEvent) -> Option<AddressedIndexKey> {
    (!event_groups(event).is_empty()).then_some(AddressedIndexKey {
        community_id,
        kind: event.event.kind,
        selector: AddressedSelector::AnyGroup,
    })
}

/// Whether only a filter that names `event`'s kind receives it.
fn must_name_kind(event: &StoredEvent) -> bool {
    event.event.kind.as_u16() as u32 == KIND_READ_STATE_CHANGED
}

/// The selectors a global event can be routed by: each distinct `#p` value
/// and its author.
fn event_global_selectors(event: &StoredEvent) -> Vec<GlobalSelector> {
    let mut seen = HashSet::new();
    let mut selectors = Vec::new();
    // Must read `p` tags exactly as `buzz_core::filter::filters_match` does, or
    // fan-out silently skips subscriptions that match.
    for tag in event.event.tags.iter() {
        if tag.kind().to_string() != "p" {
            continue;
        }
        if let Some(value) = tag.content() {
            let value = value.to_string();
            if seen.insert(value.clone()) {
                selectors.push(GlobalSelector::P(value));
            }
        }
    }
    selectors.push(GlobalSelector::Author(event.event.pubkey));
    selectors
}

#[cfg(test)]
fn test_community() -> CommunityId {
    CommunityId::from_uuid(Uuid::nil())
}

#[cfg(test)]
mod tests {
    use super::*;
    use buzz_core::StoredEvent;
    use chrono::Utc;
    use nostr::{EventBuilder, Keys, Kind, Tag};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    fn make_stored_event(kind: Kind, channel_id: Option<Uuid>) -> StoredEvent {
        let keys = Keys::generate();
        let event = EventBuilder::new(kind, "test")
            .tags([])
            .sign_with_keys(&keys)
            .expect("sign");
        StoredEvent::with_received_at(event, Utc::now(), channel_id, true)
    }

    fn make_stored_event_with_p(kind: Kind, p: &str, channel_id: Option<Uuid>) -> StoredEvent {
        let keys = Keys::generate();
        let event = EventBuilder::new(kind, "test")
            .tags([Tag::parse(["p", p]).expect("valid p tag")])
            .sign_with_keys(&keys)
            .expect("sign");
        StoredEvent::with_received_at(event, Utc::now(), channel_id, true)
    }

    #[test]
    fn test_subscription_registry_register_and_fan_out() {
        let registry = SubscriptionRegistry::new();
        let conn_id = Uuid::new_v4();
        let channel_id = Uuid::new_v4();
        let sub_id = "sub1".to_string();

        let filters = vec![Filter::new().kind(Kind::TextNote)];
        registry.register(conn_id, sub_id.clone(), filters, Some(channel_id));

        let event = make_stored_event(Kind::TextNote, Some(channel_id));
        let matches = registry.fan_out(&event);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].0, conn_id);
        assert_eq!(matches[0].1, sub_id);
    }

    #[test]
    fn multi_channel_subscription_fans_out_only_requested_channels() {
        let registry = SubscriptionRegistry::new();
        let conn_id = Uuid::new_v4();
        // Fixed IDs in descending order, so the scope must sort them.
        let channel_a = Uuid::from_u128(2);
        let channel_b = Uuid::from_u128(1);
        let unrelated = Uuid::from_u128(3);
        let sub_id = "multi-channel".to_string();
        let filters = vec![Filter::new()
            .kind(Kind::TextNote)
            .custom_tag(
                SingleLetterTag::lowercase(Alphabet::H),
                channel_a.to_string(),
            )
            .custom_tag(
                SingleLetterTag::lowercase(Alphabet::H),
                channel_b.to_string(),
            )];

        registry.register_channels_scoped(
            test_community(),
            conn_id,
            sub_id.clone(),
            filters,
            vec![channel_a, channel_b],
        );

        assert_eq!(
            registry.fan_out(&make_stored_event(Kind::TextNote, Some(channel_a))),
            vec![(conn_id, sub_id.clone())]
        );
        assert_eq!(
            registry.fan_out(&make_stored_event(Kind::TextNote, Some(channel_b))),
            vec![(conn_id, sub_id)]
        );
        assert!(registry
            .fan_out(&make_stored_event(Kind::TextNote, Some(unrelated)))
            .is_empty());
        assert!(registry
            .fan_out(&make_stored_event(Kind::TextNote, None))
            .is_empty());
    }

    #[test]
    fn subscription_at_the_channel_cap_fans_out_only_its_channels() {
        let registry = SubscriptionRegistry::new();
        let conn_id = Uuid::new_v4();
        let sub_id = "channel-cap".to_string();
        // Fixed IDs, registered in reverse so the scope must sort them.
        let channels: Vec<Uuid> = (1..=2048).rev().map(Uuid::from_u128).collect();
        let (first, middle, last) = (
            Uuid::from_u128(1),
            Uuid::from_u128(1024),
            Uuid::from_u128(2048),
        );
        let outsider = Uuid::from_u128(4096);
        let filters = vec![Filter::new().kind(Kind::TextNote).custom_tags(
            SingleLetterTag::lowercase(Alphabet::H),
            channels.iter().map(Uuid::to_string),
        )];

        registry.register_channels_scoped(
            test_community(),
            conn_id,
            sub_id.clone(),
            filters,
            channels,
        );

        let delivers = |channel_id| {
            registry.fan_out(&make_stored_event(Kind::TextNote, Some(channel_id)))
                == vec![(conn_id, sub_id.clone())]
        };
        assert!(delivers(first));
        assert!(delivers(middle));
        assert!(delivers(last));
        assert!(!delivers(outsider));

        registry.remove_channel_subscriptions(conn_id, middle);

        assert!(delivers(first));
        assert!(!delivers(middle));
        assert!(delivers(last));
    }

    #[test]
    fn test_subscription_registry_remove() {
        let registry = SubscriptionRegistry::new();
        let conn_id = Uuid::new_v4();
        let channel_id = Uuid::new_v4();
        let sub_id = "sub1".to_string();

        let filters = vec![Filter::new().kind(Kind::TextNote)];
        registry.register(conn_id, sub_id.clone(), filters, Some(channel_id));

        registry.remove_subscription(conn_id, &sub_id);

        let event = make_stored_event(Kind::TextNote, Some(channel_id));
        let matches = registry.fan_out(&event);
        assert!(matches.is_empty());
    }

    #[test]
    fn test_subscription_removal_cannot_delete_replacement_index() {
        let registry = Arc::new(SubscriptionRegistry::new());
        let conn_id = Uuid::new_v4();
        let channel_id = Uuid::new_v4();
        let sub_id = "same-id".to_string();
        let filters = vec![Filter::new().kind(Kind::TextNote)];
        registry.register(conn_id, sub_id.clone(), filters.clone(), Some(channel_id));

        let (removed_tx, removed_rx) = std::sync::mpsc::sync_channel(0);
        let (resume_tx, resume_rx) = std::sync::mpsc::sync_channel(0);
        let remove_registry = Arc::clone(&registry);
        let remove_sub_id = sub_id.clone();
        let remove = std::thread::spawn(move || {
            remove_registry.remove_subscription_inner(conn_id, &remove_sub_id, || {
                removed_tx.send(()).expect("signal authoritative removal");
                resume_rx.recv().expect("resume index cleanup");
            })
        });

        removed_rx.recv().expect("old subscription removed");

        let (registered_tx, registered_rx) = std::sync::mpsc::sync_channel(0);
        let register_registry = Arc::clone(&registry);
        let register_sub_id = sub_id.clone();
        let register = std::thread::spawn(move || {
            register_registry.register(conn_id, register_sub_id, filters, Some(channel_id));
            registered_tx
                .send(())
                .expect("signal replacement registration");
        });

        let replacement_finished_early = registered_rx
            .recv_timeout(Duration::from_millis(100))
            .is_ok();
        resume_tx.send(()).expect("resume old cleanup");
        remove.join().expect("removal thread completes");
        if !replacement_finished_early {
            registered_rx
                .recv_timeout(Duration::from_secs(1))
                .expect("replacement registration completes");
        }
        register.join().expect("registration thread completes");
        assert!(
            !replacement_finished_early,
            "replacement must wait until old index cleanup is complete"
        );

        let event = make_stored_event(Kind::TextNote, Some(channel_id));
        assert_eq!(
            registry.fan_out(&event),
            vec![(conn_id, sub_id)],
            "replacement must remain reachable through its index"
        );
    }

    #[test]
    fn test_stale_candidate_snapshot_does_not_cross_subscription_scope() {
        let registry = SubscriptionRegistry::new();
        let conn_id = Uuid::new_v4();
        let channel_a = Uuid::new_v4();
        let channel_b = Uuid::new_v4();
        let sub_id = "same-id".to_string();
        let filters = vec![Filter::new().kind(Kind::TextNote)];
        registry.register(conn_id, sub_id.clone(), filters.clone(), Some(channel_a));

        // Reproduce fan-out's unlocked candidate snapshot, then move the same
        // subscription ID before the authoritative subscription lookup.
        let key = IndexKey {
            channel_id: channel_a,
            kind: Kind::TextNote,
        };
        let candidates = registry
            .channel_kind_index
            .get(&(test_community(), key))
            .expect("channel A candidate exists")
            .value()
            .clone();
        registry.register(conn_id, sub_id, filters, Some(channel_b));

        let event = make_stored_event(Kind::TextNote, Some(channel_a));
        let mut results = Vec::new();
        let mut seen = HashSet::new();
        for (candidate_conn_id, candidate_sub_id) in candidates {
            registry.push_match(
                candidate_conn_id,
                &candidate_sub_id,
                test_community(),
                &event,
                FanoutRoute::Local,
                &mut results,
                &mut seen,
            );
        }

        assert!(
            results.is_empty(),
            "replacement on channel B received channel A event through stale snapshot"
        );
    }

    #[test]
    fn test_fan_out_concurrent_with_subscription_replacement_completes() {
        let registry = Arc::new(SubscriptionRegistry::new());
        let conn_id = Uuid::new_v4();
        let channel_id = Uuid::new_v4();
        let sub_id = "sub1".to_string();
        let filters = vec![Filter::new().kind(Kind::TextNote)];
        registry.register(conn_id, sub_id.clone(), filters.clone(), Some(channel_id));
        let event = Arc::new(make_stored_event(Kind::TextNote, Some(channel_id)));
        let deadline = Instant::now() + Duration::from_secs(2);

        let fan_out_registry = Arc::clone(&registry);
        let fan_out_event = Arc::clone(&event);
        let fan_out = std::thread::spawn(move || {
            while Instant::now() < deadline {
                let _ = fan_out_registry.fan_out(&fan_out_event);
            }
        });

        let replace_registry = Arc::clone(&registry);
        let replace = std::thread::spawn(move || {
            while Instant::now() < deadline {
                replace_registry.register(
                    conn_id,
                    sub_id.clone(),
                    filters.clone(),
                    Some(channel_id),
                );
            }
        });

        fan_out.join().expect("fan-out thread completes");
        replace.join().expect("replacement thread completes");
    }

    #[test]
    fn test_subscription_registry_remove_connection() {
        let registry = SubscriptionRegistry::new();
        let conn_id = Uuid::new_v4();
        let channel_id = Uuid::new_v4();

        registry.register(
            conn_id,
            "sub1".to_string(),
            vec![Filter::new().kind(Kind::TextNote)],
            Some(channel_id),
        );
        registry.register(
            conn_id,
            "sub2".to_string(),
            vec![Filter::new().kind(Kind::Metadata)],
            Some(channel_id),
        );

        assert_eq!(registry.total_subscriptions(), 2);

        registry.remove_connection(conn_id);

        assert_eq!(registry.total_subscriptions(), 0);
        assert_eq!(registry.total_connections(), 0);
    }

    #[test]
    fn test_subscription_registry_channel_kind_index() {
        let registry = SubscriptionRegistry::new();
        let channel_id = Uuid::new_v4();

        let mut conn_ids = Vec::new();
        for i in 0..3 {
            let conn_id = Uuid::new_v4();
            conn_ids.push(conn_id);
            registry.register(
                conn_id,
                format!("sub{i}"),
                vec![Filter::new().kind(Kind::TextNote)],
                Some(channel_id),
            );
        }

        let event = make_stored_event(Kind::TextNote, Some(channel_id));
        let matches = registry.fan_out(&event);
        assert_eq!(matches.len(), 3);

        let event_meta = make_stored_event(Kind::Metadata, Some(channel_id));
        let matches_meta = registry.fan_out(&event_meta);
        assert!(matches_meta.is_empty());
    }

    #[test]
    fn test_subscription_registry_replace_existing() {
        let registry = SubscriptionRegistry::new();
        let conn_id = Uuid::new_v4();
        let channel_id = Uuid::new_v4();

        registry.register(
            conn_id,
            "sub1".to_string(),
            vec![Filter::new().kind(Kind::TextNote)],
            Some(channel_id),
        );

        registry.register(
            conn_id,
            "sub1".to_string(),
            vec![Filter::new().kind(Kind::Metadata)],
            Some(channel_id),
        );

        let event1 = make_stored_event(Kind::TextNote, Some(channel_id));
        let matches1 = registry.fan_out(&event1);
        assert!(matches1.is_empty());

        let event0 = make_stored_event(Kind::Metadata, Some(channel_id));
        let matches0 = registry.fan_out(&event0);
        assert_eq!(matches0.len(), 1);
    }

    #[test]
    fn test_subscription_registry_no_channel_slow_path() {
        let registry = SubscriptionRegistry::new();
        let conn_id = Uuid::new_v4();

        registry.register(
            conn_id,
            "sub1".to_string(),
            vec![Filter::new().kind(Kind::TextNote)],
            None, // no channel
        );

        let event = make_stored_event(Kind::TextNote, None);
        let matches = registry.fan_out(&event);
        assert_eq!(matches.len(), 1);
    }

    #[test]
    fn test_subscription_registry_get_filters() {
        let registry = SubscriptionRegistry::new();
        let conn_id = Uuid::new_v4();
        let filters = vec![Filter::new().kind(Kind::TextNote)];

        registry.register(conn_id, "sub1".to_string(), filters.clone(), None);

        let retrieved = registry.get_filters(conn_id, "sub1");
        assert!(retrieved.is_some());
        assert_eq!(retrieved.unwrap().len(), 1);

        let missing = registry.get_filters(conn_id, "nonexistent");
        assert!(missing.is_none());
    }

    #[test]
    fn test_remove_from_index_targeted_no_full_scan() {
        // Verify that removing a subscription only touches the relevant index keys.
        // We register subs for two different channels and two different kinds,
        // then remove one and confirm the other channel's index is untouched.
        let registry = SubscriptionRegistry::new();
        let conn_a = Uuid::new_v4();
        let conn_b = Uuid::new_v4();
        let channel_x = Uuid::new_v4();
        let channel_y = Uuid::new_v4();

        registry.register(
            conn_a,
            "sub_a".to_string(),
            vec![Filter::new().kind(Kind::TextNote)],
            Some(channel_x),
        );
        registry.register(
            conn_b,
            "sub_b".to_string(),
            vec![Filter::new().kind(Kind::TextNote)],
            Some(channel_y),
        );

        registry.remove_subscription(conn_a, "sub_a");

        let key_x = IndexKey {
            channel_id: channel_x,
            kind: Kind::TextNote,
        };
        assert!(registry
            .channel_kind_index
            .get(&(test_community(), key_x))
            .is_none());

        let key_y = IndexKey {
            channel_id: channel_y,
            kind: Kind::TextNote,
        };
        let entries = registry
            .channel_kind_index
            .get(&(test_community(), key_y))
            .expect("channel_y index intact");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, conn_b);
    }

    #[test]
    fn test_kindless_channel_subscription_receives_all_kinds() {
        // A subscription with channel_id but NO kind filter should receive events
        // of any kind posted to that channel.
        let registry = SubscriptionRegistry::new();
        let conn_id = Uuid::new_v4();
        let channel_id = Uuid::new_v4();
        let sub_id = "wildcard_sub".to_string();

        let filters = vec![Filter::new()]; // kindless — no .kind() constraint
        registry.register(conn_id, sub_id.clone(), filters, Some(channel_id));

        let event_text = make_stored_event(Kind::TextNote, Some(channel_id));
        let matches = registry.fan_out(&event_text);
        assert_eq!(matches.len(), 1, "kindless sub should receive TextNote");
        assert_eq!(matches[0].0, conn_id);
        assert_eq!(matches[0].1, sub_id);

        let event_meta = make_stored_event(Kind::Metadata, Some(channel_id));
        let matches = registry.fan_out(&event_meta);
        assert_eq!(matches.len(), 1, "kindless sub should receive Metadata");

        let event_custom = make_stored_event(Kind::Custom(9999), Some(channel_id));
        let matches = registry.fan_out(&event_custom);
        assert_eq!(matches.len(), 1, "kindless sub should receive custom kind");

        let other_channel = Uuid::new_v4();
        let event_other = make_stored_event(Kind::TextNote, Some(other_channel));
        let matches = registry.fan_out(&event_other);
        assert!(
            matches.is_empty(),
            "kindless sub should not receive events from other channels"
        );
    }

    /// Mutation: drop the kind check from `LiveSubscription::matches` → RED.
    #[test]
    fn read_state_signal_reaches_only_a_filter_that_names_its_kind() {
        let registry = SubscriptionRegistry::new();
        let me = "ab".repeat(32);
        let mine = Filter::new().custom_tag(SingleLetterTag::lowercase(Alphabet::P), &me);
        let signal = Kind::Custom(KIND_READ_STATE_CHANGED as u16);
        let [kindless, wildcard, named] = [0; 3].map(|_| Uuid::new_v4());
        let filters = [
            (kindless, mine.clone()),
            (wildcard, Filter::new()),
            (named, mine.kind(signal)),
        ];
        for (conn, filter) in filters {
            registry.register(conn, "s".to_string(), vec![filter], None);
        }
        let reached = |kind| -> HashSet<Uuid> {
            let event = make_stored_event_with_p(kind, &me, None);
            let matches = registry.fan_out(&event).into_iter();
            matches.map(|(conn, _)| conn).collect()
        };
        assert_eq!(reached(signal), HashSet::from([named]));
        // Any other kind still reaches them.
        assert_eq!(reached(Kind::TextNote), HashSet::from([kindless, wildcard]));
    }

    #[test]
    fn test_kindless_subscription_remove_cleans_wildcard_index() {
        // Verify that removing a kindless subscription cleans up the wildcard index.
        let registry = SubscriptionRegistry::new();
        let conn_id = Uuid::new_v4();
        let channel_id = Uuid::new_v4();

        let filters = vec![Filter::new()]; // kindless
        registry.register(conn_id, "sub1".to_string(), filters, Some(channel_id));

        assert!(registry
            .channel_wildcard_index
            .get(&(test_community(), channel_id))
            .is_some());

        registry.remove_subscription(conn_id, "sub1");

        assert!(registry
            .channel_wildcard_index
            .get(&(test_community(), channel_id))
            .is_none());

        let event = make_stored_event(Kind::TextNote, Some(channel_id));
        let matches = registry.fan_out(&event);
        assert!(matches.is_empty());
    }

    #[test]
    fn test_kindless_and_kinded_subs_coexist() {
        // Both a kindless sub and a kind-specific sub in the same channel should
        // both receive events of the matching kind.
        let registry = SubscriptionRegistry::new();
        let conn_wildcard = Uuid::new_v4();
        let conn_kinded = Uuid::new_v4();
        let channel_id = Uuid::new_v4();

        registry.register(
            conn_wildcard,
            "sub_wildcard".to_string(),
            vec![Filter::new()],
            Some(channel_id),
        );

        registry.register(
            conn_kinded,
            "sub_kinded".to_string(),
            vec![Filter::new().kind(Kind::TextNote)],
            Some(channel_id),
        );

        let event_text = make_stored_event(Kind::TextNote, Some(channel_id));
        let matches = registry.fan_out(&event_text);
        assert_eq!(
            matches.len(),
            2,
            "both wildcard and kinded sub should match TextNote"
        );

        let event_meta = make_stored_event(Kind::Metadata, Some(channel_id));
        let matches = registry.fan_out(&event_meta);
        assert_eq!(matches.len(), 1, "only wildcard sub should match Metadata");
        assert_eq!(matches[0].0, conn_wildcard);
    }

    #[test]
    fn test_kindless_subscription_replace() {
        // Replacing a kindless sub with a kinded sub should move it from wildcard
        // index to kind-specific index, and vice versa.
        let registry = SubscriptionRegistry::new();
        let conn_id = Uuid::new_v4();
        let channel_id = Uuid::new_v4();

        registry.register(
            conn_id,
            "sub1".to_string(),
            vec![Filter::new()],
            Some(channel_id),
        );
        assert!(registry
            .channel_wildcard_index
            .get(&(test_community(), channel_id))
            .is_some());

        registry.register(
            conn_id,
            "sub1".to_string(),
            vec![Filter::new().kind(Kind::TextNote)],
            Some(channel_id),
        );

        assert!(registry
            .channel_wildcard_index
            .get(&(test_community(), channel_id))
            .is_none());

        let key = IndexKey {
            channel_id,
            kind: Kind::TextNote,
        };
        assert!(registry
            .channel_kind_index
            .get(&(test_community(), key))
            .is_some());

        let event_meta = make_stored_event(Kind::Metadata, Some(channel_id));
        let matches = registry.fan_out(&event_meta);
        assert!(matches.is_empty());

        let event_text = make_stored_event(Kind::TextNote, Some(channel_id));
        let matches = registry.fan_out(&event_text);
        assert_eq!(matches.len(), 1);
    }

    #[test]
    fn test_empty_kinds_array_matches_nothing() {
        // NIP-01: `kinds: []` means "match no kinds". A subscription with an
        // explicit empty kinds list should never receive any events — it should
        // NOT be treated as a wildcard (match-all).
        let registry = SubscriptionRegistry::new();
        let conn_id = Uuid::new_v4();
        let channel_id = Uuid::new_v4();

        let filter_empty_kinds = Filter::new().kinds(vec![] as Vec<Kind>);
        registry.register(
            conn_id,
            "sub_empty_kinds".to_string(),
            vec![filter_empty_kinds],
            Some(channel_id),
        );

        assert!(
            registry
                .channel_wildcard_index
                .get(&(test_community(), channel_id))
                .is_none(),
            "kinds:[] sub must NOT be in the wildcard index"
        );

        let key = IndexKey {
            channel_id,
            kind: Kind::TextNote,
        };
        assert!(
            registry
                .channel_kind_index
                .get(&(test_community(), key))
                .is_none(),
            "kinds:[] sub must NOT be in the kind-specific index"
        );

        let event = make_stored_event(Kind::TextNote, Some(channel_id));
        let matches = registry.fan_out(&event);
        assert!(
            matches.is_empty(),
            "kinds:[] sub must not receive any events (got {:?})",
            matches
        );

        let event_meta = make_stored_event(Kind::Metadata, Some(channel_id));
        let matches = registry.fan_out(&event_meta);
        assert!(
            matches.is_empty(),
            "kinds:[] sub must not receive Metadata events"
        );
    }

    #[test]
    fn test_global_sub_does_not_receive_channel_events() {
        // Security regression test: a global subscription (channel_id = None) must
        // NOT receive events that are scoped to a channel. Doing so would bypass the
        // channel membership check and leak private channel content.
        let registry = SubscriptionRegistry::new();
        let conn_id = Uuid::new_v4();
        let channel_id = Uuid::new_v4();

        registry.register(
            conn_id,
            "global_sub".to_string(),
            vec![Filter::new().kind(Kind::TextNote)],
            None, // global — no channel scope
        );

        let channel_event = make_stored_event(Kind::TextNote, Some(channel_id));
        let matches = registry.fan_out(&channel_event);
        assert!(
            matches.is_empty(),
            "global sub must not receive channel-scoped events (got {:?})",
            matches
        );

        let global_event = make_stored_event(Kind::TextNote, None);
        let matches = registry.fan_out(&global_event);
        assert_eq!(
            matches.len(),
            1,
            "global sub should still receive non-channel events"
        );
        assert_eq!(matches[0].0, conn_id);
    }

    #[test]
    fn test_empty_kinds_array_remove_is_noop() {
        // Removing a kinds:[] subscription should not panic or corrupt the index.
        let registry = SubscriptionRegistry::new();
        let conn_id = Uuid::new_v4();
        let channel_id = Uuid::new_v4();

        let filter_empty_kinds = Filter::new().kinds(vec![] as Vec<Kind>);
        registry.register(
            conn_id,
            "sub_empty".to_string(),
            vec![filter_empty_kinds],
            Some(channel_id),
        );

        registry.remove_subscription(conn_id, "sub_empty");

        assert!(registry
            .channel_wildcard_index
            .get(&(test_community(), channel_id))
            .is_none());
        let key = IndexKey {
            channel_id,
            kind: Kind::TextNote,
        };
        assert!(registry
            .channel_kind_index
            .get(&(test_community(), key))
            .is_none());
    }

    #[test]
    fn test_remove_channel_subscriptions_only_evicts_target_channel() {
        let registry = SubscriptionRegistry::new();
        let conn_id = Uuid::new_v4();
        let channel_a = Uuid::new_v4();
        let channel_b = Uuid::new_v4();

        registry.register(
            conn_id,
            "sub-a".to_string(),
            vec![Filter::new().kind(Kind::TextNote)],
            Some(channel_a),
        );
        registry.register(
            conn_id,
            "sub-b".to_string(),
            vec![Filter::new().kind(Kind::TextNote)],
            Some(channel_b),
        );

        let removed = registry.remove_channel_subscriptions(conn_id, channel_a);
        assert_eq!(removed, vec!["sub-a".to_string()]);

        let event_a = make_stored_event(Kind::TextNote, Some(channel_a));
        assert!(registry.fan_out(&event_a).is_empty());

        let event_b = make_stored_event(Kind::TextNote, Some(channel_b));
        let matches_b = registry.fan_out(&event_b);
        assert_eq!(matches_b.len(), 1);
        assert_eq!(matches_b[0].1, "sub-b");
    }

    #[test]
    fn test_channel_subscriber_conns_dedupes_and_scopes_to_channel() {
        let registry = SubscriptionRegistry::new();
        let conn_a = Uuid::new_v4();
        let conn_b = Uuid::new_v4();
        let conn_other = Uuid::new_v4();
        let channel = Uuid::new_v4();
        let channel_other = Uuid::new_v4();

        // conn_a: a kinded + a wildcard sub on the channel — must dedupe to one entry.
        registry.register(
            conn_a,
            "kinded".to_string(),
            vec![Filter::new().kind(Kind::TextNote)],
            Some(channel),
        );
        registry.register(
            conn_a,
            "wildcard".to_string(),
            vec![Filter::new()],
            Some(channel),
        );
        // conn_b: kinded sub on the channel.
        registry.register(
            conn_b,
            "b".to_string(),
            vec![Filter::new().kind(Kind::Metadata)],
            Some(channel),
        );
        // conn_other: subscribed to a different channel — must be excluded.
        registry.register(
            conn_other,
            "other".to_string(),
            vec![Filter::new().kind(Kind::TextNote)],
            Some(channel_other),
        );

        let mut conns = registry.channel_subscriber_conns(channel);
        conns.sort();
        let mut expected = vec![conn_a, conn_b];
        expected.sort();
        assert_eq!(conns, expected);
    }

    #[test]
    fn test_evict_all_subscribers_leaves_no_channel_subscriptions() {
        // Models the reaper's evict_all_channel_subscriptions: remove every
        // subscriber conn of a channel, leaving the channel with zero live subs
        // while an unrelated channel is untouched. This is the registry behavior
        // that lets an auto-archived channel stop fanning out without a storm.
        let registry = SubscriptionRegistry::new();
        let conn_a = Uuid::new_v4();
        let conn_b = Uuid::new_v4();
        let reaped = Uuid::new_v4();
        let survivor = Uuid::new_v4();

        registry.register(
            conn_a,
            "a".to_string(),
            vec![Filter::new().kind(Kind::TextNote)],
            Some(reaped),
        );
        registry.register(
            conn_b,
            "b".to_string(),
            vec![Filter::new().kind(Kind::TextNote)],
            Some(reaped),
        );
        registry.register(
            conn_a,
            "keep".to_string(),
            vec![Filter::new().kind(Kind::TextNote)],
            Some(survivor),
        );

        for conn_id in registry.channel_subscriber_conns(reaped) {
            registry.remove_channel_subscriptions(conn_id, reaped);
        }

        assert!(registry.channel_subscriber_conns(reaped).is_empty());
        assert!(registry
            .fan_out(&make_stored_event(Kind::TextNote, Some(reaped)))
            .is_empty());
        // Unrelated channel still fans out.
        let survivor_matches = registry.fan_out(&make_stored_event(Kind::TextNote, Some(survivor)));
        assert_eq!(survivor_matches.len(), 1);
        assert_eq!(survivor_matches[0].1, "keep");
    }

    #[test]
    fn test_global_kind_index_fan_out() {
        // Global subscriptions with explicit kinds should use the global_kind_index
        // for sub-linear fan-out instead of scanning all subs.
        let registry = SubscriptionRegistry::new();
        let conn_a = Uuid::new_v4();
        let conn_b = Uuid::new_v4();

        registry.register(
            conn_a,
            "global_text".to_string(),
            vec![Filter::new().kind(Kind::TextNote)],
            None,
        );
        registry.register(
            conn_b,
            "global_meta".to_string(),
            vec![Filter::new().kind(Kind::Metadata)],
            None,
        );

        let event_text = make_stored_event(Kind::TextNote, None);
        let matches = registry.fan_out(&event_text);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].0, conn_a);

        let event_meta = make_stored_event(Kind::Metadata, None);
        let matches = registry.fan_out(&event_meta);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].0, conn_b);

        // Unrelated kind matches nobody.
        let event_custom = make_stored_event(Kind::Custom(9999), None);
        assert!(registry.fan_out(&event_custom).is_empty());
    }

    #[test]
    fn test_global_selector_index_fan_out_targets_matching_p() {
        let registry = SubscriptionRegistry::new();
        let conn_a = Uuid::new_v4();
        let conn_b = Uuid::new_v4();
        let kind = Kind::Custom(buzz_core::kind::KIND_AGENT_OBSERVER_FRAME as u16);
        let p_a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let p_b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

        registry.register(
            conn_a,
            "observer_a".to_string(),
            vec![Filter::new().kind(kind).custom_tags(p_tag(), [p_a])],
            None,
        );
        registry.register(
            conn_b,
            "observer_b".to_string(),
            vec![Filter::new().kind(kind).custom_tags(p_tag(), [p_b])],
            None,
        );

        assert!(
            registry
                .global_kind_index
                .get(&(test_community(), kind))
                .is_none(),
            "fully p-constrained global subscriptions should use the selector index"
        );

        let event = make_stored_event_with_p(kind, p_a, None);
        let matches = registry.fan_out(&event);
        assert_eq!(matches, vec![(conn_a, "observer_a".to_string())]);
    }

    #[test]
    fn test_global_selector_index_p_removal_cleanup() {
        let registry = SubscriptionRegistry::new();
        let conn_id = Uuid::new_v4();
        let kind = Kind::Custom(buzz_core::kind::KIND_AGENT_OBSERVER_FRAME as u16);
        let p = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let filter = Filter::new().kind(kind).custom_tags(p_tag(), [p]);
        let key = GlobalSelectorIndexKey {
            community_id: test_community(),
            kind: Some(kind),
            selector: GlobalSelector::P(p.to_string()),
        };

        registry.register(conn_id, "observer".to_string(), vec![filter], None);
        assert!(registry.global_selector_index.get(&key).is_some());

        registry.remove_subscription(conn_id, "observer");
        assert!(registry.global_selector_index.get(&key).is_none());

        let event = make_stored_event_with_p(kind, p, None);
        assert!(registry.fan_out(&event).is_empty());
    }

    fn make_stored_event_by(keys: &Keys, kind: Kind) -> StoredEvent {
        let event = EventBuilder::new(kind, "online")
            .sign_with_keys(keys)
            .expect("sign");
        StoredEvent::with_received_at(event, Utc::now(), None, true)
    }

    fn author_key(kind: Kind, author: &Keys) -> GlobalSelectorIndexKey {
        GlobalSelectorIndexKey {
            community_id: test_community(),
            kind: Some(kind),
            selector: GlobalSelector::Author(author.public_key()),
        }
    }

    #[test]
    fn test_global_selector_index_fan_out_targets_matching_author() {
        let registry = SubscriptionRegistry::new();
        let presence = Kind::Custom(buzz_core::kind::KIND_PRESENCE_UPDATE as u16);
        let alice = Keys::generate();
        let bob = Keys::generate();
        let carol = Keys::generate();
        let watches_alice = Uuid::new_v4();
        let watches_bob = Uuid::new_v4();

        registry.register(
            watches_alice,
            "presence".to_string(),
            vec![Filter::new()
                .kind(presence)
                .authors([alice.public_key(), carol.public_key()])],
            None,
        );
        registry.register(
            watches_bob,
            "presence".to_string(),
            vec![Filter::new().kind(presence).author(bob.public_key())],
            None,
        );

        assert!(
            registry
                .global_kind_index
                .get(&(test_community(), presence))
                .is_none(),
            "fully author-constrained global subscriptions should use the selector index"
        );
        assert_eq!(
            registry.fan_out(&make_stored_event_by(&alice, presence)),
            vec![(watches_alice, "presence".to_string())]
        );
        assert_eq!(
            registry.fan_out(&make_stored_event_by(&bob, presence)),
            vec![(watches_bob, "presence".to_string())]
        );
        assert!(registry
            .fan_out(&make_stored_event_by(&Keys::generate(), presence))
            .is_empty());
        assert!(registry
            .fan_out(&make_stored_event_by(&alice, Kind::TextNote))
            .is_empty());
    }

    #[test]
    fn test_global_selector_index_author_removal_paths() {
        let registry = SubscriptionRegistry::new();
        let presence = Kind::Custom(buzz_core::kind::KIND_PRESENCE_UPDATE as u16);
        let alice = Keys::generate();
        let bob = Keys::generate();
        let conn_id = Uuid::new_v4();
        let alice_filter = vec![Filter::new().kind(presence).author(alice.public_key())];

        // CLOSE.
        registry.register(conn_id, "presence".to_string(), alice_filter.clone(), None);
        assert!(registry
            .global_selector_index
            .get(&author_key(presence, &alice))
            .is_some());
        registry.remove_subscription(conn_id, "presence");
        assert!(registry
            .global_selector_index
            .get(&author_key(presence, &alice))
            .is_none());

        // Same-ID replacement moves the subscription to the new author.
        registry.register(conn_id, "presence".to_string(), alice_filter, None);
        registry.register(
            conn_id,
            "presence".to_string(),
            vec![Filter::new().kind(presence).author(bob.public_key())],
            None,
        );
        assert!(registry
            .global_selector_index
            .get(&author_key(presence, &alice))
            .is_none());
        assert!(registry
            .fan_out(&make_stored_event_by(&alice, presence))
            .is_empty());
        assert_eq!(
            registry.fan_out(&make_stored_event_by(&bob, presence)),
            vec![(conn_id, "presence".to_string())]
        );

        // Disconnect.
        registry.remove_connection(conn_id);
        assert!(registry.global_selector_index.is_empty());
        assert!(registry
            .fan_out(&make_stored_event_by(&bob, presence))
            .is_empty());
    }

    #[test]
    fn index_cleanup_keeps_a_registration_from_another_connection() {
        let presence = Kind::Custom(buzz_core::kind::KIND_PRESENCE_UPDATE as u16);
        let alice = Keys::generate();
        let channel_id = Uuid::new_v4();
        // (case, filter, channel scope, an event the filter routes)
        let cases = [
            (
                "author selector",
                Filter::new().kind(presence).author(alice.public_key()),
                None,
                make_stored_event_by(&alice, presence),
            ),
            (
                "global kind",
                Filter::new().kind(Kind::TextNote),
                None,
                make_stored_event(Kind::TextNote, None),
            ),
            (
                "global wildcard",
                Filter::new(),
                None,
                make_stored_event(Kind::TextNote, None),
            ),
            (
                "channel kind",
                Filter::new().kind(Kind::TextNote),
                Some(channel_id),
                make_stored_event(Kind::TextNote, Some(channel_id)),
            ),
            (
                "channel wildcard",
                Filter::new(),
                Some(channel_id),
                make_stored_event(Kind::TextNote, Some(channel_id)),
            ),
        ];

        for (case, filter, channel, event) in cases {
            let registry = Arc::new(SubscriptionRegistry::new());
            let leaving = Uuid::new_v4();
            let joining = Uuid::new_v4();
            registry.register(leaving, "s".to_string(), vec![filter.clone()], channel);

            // The last subscriber leaves; another connection subscribes to the
            // same bucket after it is emptied and before it is dropped.
            let joined = Arc::new(std::sync::atomic::AtomicBool::new(false));
            {
                let registry = Arc::clone(&registry);
                let joined = Arc::clone(&joined);
                test_hooks::arm_before_empty_bucket_drop(move || {
                    registry.register(joining, "s".to_string(), vec![filter], channel);
                    joined.store(true, std::sync::atomic::Ordering::SeqCst);
                });
            }
            registry.remove_connection(leaving);

            assert!(
                joined.load(std::sync::atomic::Ordering::SeqCst),
                "{case}: hook did not run"
            );
            assert_eq!(
                registry.fan_out(&event),
                vec![(joining, "s".to_string())],
                "{case}: cleanup dropped the new subscriber's bucket"
            );
        }
    }

    #[test]
    fn global_selector_index_falls_back_past_the_key_budget() {
        let registry = SubscriptionRegistry::new();
        let kinds = [Kind::Custom(20001), Kind::Custom(20002)];
        let authors: Vec<Keys> = (0..MAX_GLOBAL_SELECTOR_KEYS)
            .map(|_| Keys::generate())
            .collect();
        let pubkeys: Vec<PublicKey> = authors.iter().map(Keys::public_key).collect();
        // One past budget across both kinds.
        let over = MAX_GLOBAL_SELECTOR_KEYS / kinds.len() + 1;
        let p_values: Vec<String> = pubkeys[..over].iter().map(PublicKey::to_hex).collect();
        let conn_id = Uuid::new_v4();

        // Exactly at budget: one kind per author key.
        registry.register(
            conn_id,
            "at".to_string(),
            vec![Filter::new()
                .kind(kinds[0])
                .authors(pubkeys.iter().copied())],
            None,
        );
        assert_eq!(
            registry.global_selector_index.len(),
            MAX_GLOBAL_SELECTOR_KEYS
        );
        registry.remove_subscription(conn_id, "at");
        assert!(registry.global_selector_index.is_empty());

        // One past budget, by authors and by `#p`: the generic kind index
        // carries them and still routes every author or recipient.
        for filter in [
            Filter::new()
                .kinds(kinds)
                .authors(pubkeys[..over].iter().copied()),
            Filter::new()
                .kinds(kinds)
                .custom_tags(p_tag(), p_values.iter().cloned()),
        ] {
            registry.register(conn_id, "over".to_string(), vec![filter], None);
            assert!(registry.global_selector_index.is_empty());
            assert_eq!(registry.global_kind_index.len(), kinds.len());
            registry.remove_connection(conn_id);
            assert!(registry.global_kind_index.is_empty());
        }

        registry.register(
            conn_id,
            "over".to_string(),
            vec![Filter::new()
                .kinds(kinds)
                .authors(pubkeys[..over].iter().copied())],
            None,
        );
        assert_eq!(
            registry.fan_out(&make_stored_event_by(&authors[over - 1], kinds[1])),
            vec![(conn_id, "over".to_string())]
        );
    }

    #[test]
    fn test_global_selector_index_falls_back_unless_every_filter_is_constrained() {
        let registry = SubscriptionRegistry::new();
        let presence = Kind::Custom(buzz_core::kind::KIND_PRESENCE_UPDATE as u16);
        let alice = Keys::generate();
        let conn_id = Uuid::new_v4();

        // One author-constrained filter plus one kind-only filter: the
        // kind-only filter must still see every author's events.
        registry.register(
            conn_id,
            "mixed".to_string(),
            vec![
                Filter::new().kind(presence).author(alice.public_key()),
                Filter::new().kind(presence),
            ],
            None,
        );
        assert!(registry.global_selector_index.is_empty());
        assert_eq!(
            registry.fan_out(&make_stored_event_by(&Keys::generate(), presence)),
            vec![(conn_id, "mixed".to_string())]
        );
    }

    #[test]
    fn test_global_selector_index_prefers_p_when_filter_names_both() {
        let registry = SubscriptionRegistry::new();
        let kind = Kind::Custom(buzz_core::kind::KIND_AGENT_OBSERVER_FRAME as u16);
        let author = Keys::generate();
        let p = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let conn_id = Uuid::new_v4();

        registry.register(
            conn_id,
            "both".to_string(),
            vec![Filter::new()
                .kind(kind)
                .author(author.public_key())
                .custom_tags(p_tag(), [p])],
            None,
        );
        assert!(registry
            .global_selector_index
            .get(&author_key(kind, &author))
            .is_none());

        let event = EventBuilder::new(kind, "frame")
            .tags([Tag::parse(["p", p]).expect("valid p tag")])
            .sign_with_keys(&author)
            .expect("sign");
        let event = StoredEvent::with_received_at(event, Utc::now(), None, true);
        assert_eq!(
            registry.fan_out(&event),
            vec![(conn_id, "both".to_string())]
        );
        // The author alone is not enough: the filter also requires the `#p`.
        assert!(registry
            .fan_out(&make_stored_event_by(&author, kind))
            .is_empty());
    }

    /// A set whose filters each name `#p` or authors routes by selector, each
    /// filter by its own; a `kinds: []` filter beside them matches nothing
    /// and needs no key.
    #[test]
    fn test_global_selector_index_routes_mixed_p_and_author_filters() {
        let registry = SubscriptionRegistry::new();
        let presence = Kind::Custom(buzz_core::kind::KIND_PRESENCE_UPDATE as u16);
        let alice = Keys::generate();
        let p = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let conn_id = Uuid::new_v4();

        registry.register(
            conn_id,
            "mixed".to_string(),
            vec![
                Filter::new().custom_tags(p_tag(), [p]),
                Filter::new().kind(presence).author(alice.public_key()),
                Filter::new().kinds(Vec::<Kind>::new()),
            ],
            None,
        );
        assert!(registry.global_kind_index.is_empty());
        assert!(registry
            .global_wildcard_index
            .get(&test_community())
            .is_none());
        assert_eq!(registry.global_selector_index.len(), 2);

        let delivered = vec![(conn_id, "mixed".to_string())];
        assert_eq!(
            registry.fan_out(&make_stored_event_with_p(Kind::TextNote, p, None)),
            delivered
        );
        assert_eq!(
            registry.fan_out(&make_stored_event_by(&alice, presence)),
            delivered
        );
        assert!(registry
            .fan_out(&make_stored_event_by(&alice, Kind::TextNote))
            .is_empty());

        registry.remove_subscription(conn_id, "mixed");
        assert!(registry.global_selector_index.is_empty());
    }

    /// `None`, an empty list, or a random subset of `pool`.
    fn random_constraint<T: Clone>(
        next: &mut impl FnMut(usize) -> usize,
        pool: &[T],
    ) -> Option<Vec<T>> {
        match next(4) {
            0 => None,
            1 => Some(Vec::new()),
            _ => Some(pool.iter().filter(|_| next(2) == 0).cloned().collect()),
        }
    }

    /// Indexed global fan-out delivers to exactly the subscriptions a full
    /// `filters_match` scan selects, once each, across random filter sets,
    /// `p`-tag shapes and connections holding several subscriptions.
    #[test]
    fn global_fan_out_matches_a_full_filter_scan() {
        // xorshift64*, seeded, so a failing case reproduces.
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = move |n: usize| -> usize {
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            (state.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) as usize % n
        };
        let kinds = [
            Kind::TextNote,
            Kind::Reaction,
            Kind::Custom(buzz_core::kind::KIND_PRESENCE_UPDATE as u16),
        ];
        let authors: Vec<Keys> = (0..3).map(|_| Keys::generate()).collect();
        let author_keys: Vec<PublicKey> = authors.iter().map(Keys::public_key).collect();
        let p_values = ["a".repeat(64), "b".repeat(64), "not-hex".to_string()];
        let conn_ids: Vec<ConnId> = (0..8).map(|_| Uuid::new_v4()).collect();

        let registry = SubscriptionRegistry::new();
        let mut subscriptions = Vec::new();
        for i in 0..60 {
            let filters: Vec<Filter> = (0..=next(3))
                .map(|_| {
                    let mut filter = Filter::new();
                    if let Some(kinds) = random_constraint(&mut next, &kinds) {
                        filter = filter.kinds(kinds);
                    }
                    if let Some(authors) = random_constraint(&mut next, &author_keys) {
                        filter = filter.authors(authors);
                    }
                    if let Some(values) = random_constraint(&mut next, &p_values) {
                        filter = filter.custom_tags(p_tag(), values);
                    }
                    filter
                })
                .collect();
            let (conn_id, sub_id) = (conn_ids[next(conn_ids.len())], format!("sub-{i}"));
            registry.register(conn_id, sub_id.clone(), filters.clone(), None);
            subscriptions.push((conn_id, sub_id, filters));
        }
        assert!(!registry.global_selector_index.is_empty());

        for _ in 0..2_000 {
            let tags: Vec<Tag> = (0..next(4))
                .map(|_| {
                    let value = p_values[next(p_values.len())].as_str();
                    let parts = match next(5) {
                        0 => vec!["p", value],
                        1 => vec!["p", value, "wss://relay.example"],
                        2 => vec!["P", value],
                        3 => vec!["p"],
                        _ => vec!["e", value],
                    };
                    Tag::parse(parts).expect("valid tag")
                })
                .collect();
            let event = EventBuilder::new(kinds[next(kinds.len())], "x")
                .tags(tags)
                .sign_with_keys(&authors[next(authors.len())])
                .expect("sign");
            let event = StoredEvent::with_received_at(event, Utc::now(), None, true);

            let expected: HashSet<(ConnId, SubId)> = subscriptions
                .iter()
                .filter(|(_, _, filters)| filters_match(filters, &event))
                .map(|(conn_id, sub_id, _)| (*conn_id, sub_id.clone()))
                .collect();
            let delivered = registry.fan_out(&event);
            let delivered_set: HashSet<_> = delivered.iter().cloned().collect();
            assert_eq!(delivered.len(), delivered_set.len(), "duplicate delivery");
            assert_eq!(
                delivered_set, expected,
                "kind {:?}, tags {:?}",
                event.event.kind, event.event.tags
            );
        }
    }

    #[test]
    fn test_global_selector_index_kindless_filters_skip_wildcard_scan() {
        let registry = SubscriptionRegistry::new();
        let presence = Kind::Custom(buzz_core::kind::KIND_PRESENCE_UPDATE as u16);
        let alice = Keys::generate();
        let p = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let mentions = Uuid::new_v4();
        let follows = Uuid::new_v4();

        registry.register(
            mentions,
            "mentions".to_string(),
            vec![Filter::new().custom_tags(p_tag(), [p])],
            None,
        );
        registry.register(
            follows,
            "follows".to_string(),
            vec![Filter::new().author(alice.public_key())],
            None,
        );
        assert!(
            registry
                .global_wildcard_index
                .get(&test_community())
                .is_none(),
            "kindless p- or author-constrained subscriptions should use the selector index"
        );

        // Any kind reaches the matching selector, and only it.
        assert_eq!(
            registry.fan_out(&make_stored_event_with_p(Kind::TextNote, p, None)),
            vec![(mentions, "mentions".to_string())]
        );
        assert_eq!(
            registry.fan_out(&make_stored_event_by(&alice, presence)),
            vec![(follows, "follows".to_string())]
        );
        assert!(registry
            .fan_out(&make_stored_event_by(&Keys::generate(), presence))
            .is_empty());

        registry.remove_connection(mentions);
        registry.remove_subscription(follows, "follows");
        assert!(registry.global_selector_index.is_empty());
    }

    #[test]
    fn test_global_wildcard_index_fan_out() {
        // A global subscription with no kind filter should receive all global events.
        let registry = SubscriptionRegistry::new();
        let conn_id = Uuid::new_v4();

        registry.register(
            conn_id,
            "global_wildcard".to_string(),
            vec![Filter::new()], // kindless
            None,
        );

        let event_text = make_stored_event(Kind::TextNote, None);
        let matches = registry.fan_out(&event_text);
        assert_eq!(matches.len(), 1);

        let event_meta = make_stored_event(Kind::Metadata, None);
        let matches = registry.fan_out(&event_meta);
        assert_eq!(matches.len(), 1);

        // Must NOT receive channel-scoped events.
        let channel_event = make_stored_event(Kind::TextNote, Some(Uuid::new_v4()));
        assert!(registry.fan_out(&channel_event).is_empty());
    }

    #[test]
    fn test_global_index_removal_cleanup() {
        // Removing a global subscription should clean up the global indexes.
        let registry = SubscriptionRegistry::new();
        let conn_id = Uuid::new_v4();

        // Kind-specific global sub.
        registry.register(
            conn_id,
            "g1".to_string(),
            vec![Filter::new().kind(Kind::TextNote)],
            None,
        );
        assert!(registry
            .global_kind_index
            .get(&(test_community(), Kind::TextNote))
            .is_some());

        registry.remove_subscription(conn_id, "g1");
        assert!(registry
            .global_kind_index
            .get(&(test_community(), Kind::TextNote))
            .is_none());

        // Wildcard global sub.
        registry.register(conn_id, "g2".to_string(), vec![Filter::new()], None);
        assert!(registry
            .global_wildcard_index
            .get(&test_community())
            .is_some());

        registry.remove_subscription(conn_id, "g2");
        assert!(registry
            .global_wildcard_index
            .get(&test_community())
            .is_none());
    }

    #[test]
    fn test_global_and_channel_subs_are_isolated() {
        // Global subs must not see channel events; channel subs must not see global events.
        // This tests the invariant with the new global index in place.
        let registry = SubscriptionRegistry::new();
        let conn_global = Uuid::new_v4();
        let conn_channel = Uuid::new_v4();
        let channel_id = Uuid::new_v4();

        registry.register(
            conn_global,
            "global".to_string(),
            vec![Filter::new().kind(Kind::TextNote)],
            None,
        );
        registry.register(
            conn_channel,
            "channel".to_string(),
            vec![Filter::new().kind(Kind::TextNote)],
            Some(channel_id),
        );

        let global_event = make_stored_event(Kind::TextNote, None);
        let matches = registry.fan_out(&global_event);
        assert_eq!(matches.len(), 1);
        assert_eq!(
            matches[0].0, conn_global,
            "only global sub sees global event"
        );

        let channel_event = make_stored_event(Kind::TextNote, Some(channel_id));
        let matches = registry.fan_out(&channel_event);
        assert_eq!(matches.len(), 1);
        assert_eq!(
            matches[0].0, conn_channel,
            "only channel sub sees channel event"
        );
    }

    #[test]
    fn scoped_registry_does_not_cross_fanout_same_channel_and_kind() {
        let registry = SubscriptionRegistry::new();
        let community_a = CommunityId::from_uuid(Uuid::from_u128(0xaaaa));
        let community_b = CommunityId::from_uuid(Uuid::from_u128(0xbbbb));
        let conn_a = Uuid::new_v4();
        let conn_b = Uuid::new_v4();
        let channel_id = Uuid::from_u128(0xcccc);

        registry.register_scoped(
            community_a,
            conn_a,
            "a".to_string(),
            vec![Filter::new().kind(Kind::TextNote)],
            Some(channel_id),
        );
        registry.register_scoped(
            community_b,
            conn_b,
            "b".to_string(),
            vec![Filter::new().kind(Kind::TextNote)],
            Some(channel_id),
        );

        let event = make_stored_event(Kind::TextNote, Some(channel_id));
        assert_eq!(
            ids(registry.fan_out_scoped(community_a, &event)),
            vec![(conn_a, "a".to_string())]
        );
        assert_eq!(
            ids(registry.fan_out_scoped(community_b, &event)),
            vec![(conn_b, "b".to_string())]
        );
    }

    #[test]
    fn scoped_global_registry_does_not_cross_fanout_same_kind() {
        let registry = SubscriptionRegistry::new();
        let community_a = CommunityId::from_uuid(Uuid::from_u128(0xaaaa));
        let community_b = CommunityId::from_uuid(Uuid::from_u128(0xbbbb));
        let conn_a = Uuid::new_v4();
        let conn_b = Uuid::new_v4();

        registry.register_scoped(
            community_a,
            conn_a,
            "a".to_string(),
            vec![Filter::new().kind(Kind::TextNote)],
            None,
        );
        registry.register_scoped(
            community_b,
            conn_b,
            "b".to_string(),
            vec![Filter::new().kind(Kind::TextNote)],
            None,
        );

        let event = make_stored_event(Kind::TextNote, None);
        assert_eq!(
            ids(registry.fan_out_scoped(community_a, &event)),
            vec![(conn_a, "a".to_string())]
        );
        assert_eq!(
            ids(registry.fan_out_scoped(community_b, &event)),
            vec![(conn_b, "b".to_string())]
        );
    }

    #[test]
    fn scoped_remove_channel_subscriptions_keeps_same_channel_in_other_community() {
        let registry = SubscriptionRegistry::new();
        let community_a = CommunityId::from_uuid(Uuid::from_u128(0xaaaa));
        let community_b = CommunityId::from_uuid(Uuid::from_u128(0xbbbb));
        let conn_a = Uuid::new_v4();
        let conn_b = Uuid::new_v4();
        let channel_id = Uuid::from_u128(0xcccc);

        registry.register_scoped(
            community_a,
            conn_a,
            "a".to_string(),
            vec![Filter::new().kind(Kind::TextNote)],
            Some(channel_id),
        );
        registry.register_scoped(
            community_b,
            conn_b,
            "b".to_string(),
            vec![Filter::new().kind(Kind::TextNote)],
            Some(channel_id),
        );

        let removed = registry.remove_channel_subscriptions_scoped(community_a, conn_a, channel_id);
        assert_eq!(removed.len(), 1);

        let event = make_stored_event(Kind::TextNote, Some(channel_id));
        assert!(registry.fan_out_scoped(community_a, &event).is_empty());
        assert_eq!(
            ids(registry.fan_out_scoped(community_b, &event)),
            vec![(conn_b, "b".to_string())]
        );
    }

    #[test]
    fn revoking_one_channel_keeps_multi_channel_subscription_live() {
        let registry = SubscriptionRegistry::new();
        let community = CommunityId::from_uuid(Uuid::from_u128(0xaaaa));
        let conn = Uuid::new_v4();
        let channel_a = Uuid::new_v4();
        let channel_b = Uuid::new_v4();
        let filters = vec![Filter::new().kind(Kind::TextNote)];
        registry.register_channels_scoped(
            community,
            conn,
            "multi".to_string(),
            filters,
            vec![channel_a, channel_b],
        );

        let updates = registry.remove_channel_subscriptions_scoped(community, conn, channel_a);
        assert_eq!(
            updates,
            vec![ChannelSubscriptionUpdate {
                sub_id: "multi".to_string(),
                removed: false,
            }]
        );
        assert!(ids(registry.fan_out_scoped(
            community,
            &make_stored_event(Kind::TextNote, Some(channel_a))
        ))
        .is_empty());
        assert_eq!(
            ids(registry.fan_out_scoped(
                community,
                &make_stored_event(Kind::TextNote, Some(channel_b))
            )),
            vec![(conn, "multi".to_string())]
        );

        let updates = registry.remove_channel_subscriptions_scoped(community, conn, channel_b);
        assert_eq!(
            updates,
            vec![ChannelSubscriptionUpdate {
                sub_id: "multi".to_string(),
                removed: true,
            }]
        );
    }

    #[test]
    fn per_community_subscriptions_snapshot_is_correctly_scoped() {
        // Verify that per_community_subscriptions() returns the correct
        // per-community counts and that removal keeps the snapshot accurate.
        let registry = SubscriptionRegistry::new();
        let community_a = CommunityId::from_uuid(Uuid::from_u128(0xaaaa));
        let community_b = CommunityId::from_uuid(Uuid::from_u128(0xbbbb));
        let conn_a = Uuid::new_v4();
        let conn_b = Uuid::new_v4();
        let channel = Uuid::new_v4();

        // 2 subs in community A, 1 sub in community B.
        registry.register_scoped(
            community_a,
            conn_a,
            "a1".to_string(),
            vec![Filter::new().kind(Kind::TextNote)],
            Some(channel),
        );
        registry.register_scoped(
            community_a,
            conn_a,
            "a2".to_string(),
            vec![Filter::new().kind(Kind::Metadata)],
            None,
        );
        registry.register_scoped(
            community_b,
            conn_b,
            "b1".to_string(),
            vec![Filter::new().kind(Kind::TextNote)],
            Some(channel),
        );

        let snap = registry.per_community_subscriptions();
        assert_eq!(snap.get(&community_a), Some(&2), "community A: 2 subs");
        assert_eq!(snap.get(&community_b), Some(&1), "community B: 1 sub");

        // Remove one sub from community A — snapshot should reflect it.
        registry.remove_subscription(conn_a, "a1");
        let snap2 = registry.per_community_subscriptions();
        assert_eq!(
            snap2.get(&community_a),
            Some(&1),
            "community A: 1 sub after removal"
        );
        assert_eq!(snap2.get(&community_b), Some(&1), "community B: unchanged");
    }

    #[test]
    fn per_community_subscriptions_drops_to_zero_when_all_subs_removed() {
        // Regression: when the last subscription for a community is removed,
        // per_community_subscriptions() must return no entry (not stale nonzero).
        // The usage poller emits one explicit zero for the previously observed
        // label before allowing its idle timeout to remove the series.
        let registry = SubscriptionRegistry::new();
        let community = CommunityId::from_uuid(Uuid::from_u128(0xcccc));
        let conn = Uuid::new_v4();

        registry.register_scoped(
            community,
            conn,
            "c1".to_string(),
            vec![Filter::new().kind(Kind::TextNote)],
            None,
        );

        // Verify nonzero before removal.
        let snap1 = registry.per_community_subscriptions();
        assert_eq!(snap1.get(&community), Some(&1), "1 sub before removal");

        // Remove the only sub — community should no longer appear in snapshot.
        registry.remove_subscription(conn, "c1");
        let snap2 = registry.per_community_subscriptions();
        assert!(
            snap2.get(&community).copied().unwrap_or(0) == 0,
            "community must have 0 subs after last removal; got {:?}",
            snap2.get(&community)
        );
    }

    fn group_state_event(channel_id: Uuid, extra: &[[&str; 2]]) -> StoredEvent {
        let keys = Keys::generate();
        let mut tags = vec![Tag::parse(["d", &channel_id.to_string()]).expect("d tag")];
        tags.extend(extra.iter().map(|tag| Tag::parse(*tag).expect("tag")));
        let event = EventBuilder::new(Kind::Custom(39000), "")
            .tags(tags)
            .sign_with_keys(&keys)
            .expect("sign");
        StoredEvent::with_received_at(event, Utc::now(), Some(channel_id), true)
    }

    fn group_state_filter() -> Filter {
        Filter::new().kind(Kind::Custom(39000))
    }

    #[test]
    fn channel_reaches_only_the_filter_that_names_it() {
        // Filter A names channel `a` by `#d` but also requires `#t:x`; filter
        // B (`#P`) has only the global scope. A replacement for `a` without
        // `t:x` matches B but not A, so it must not reach the subscription:
        // B may not read `a` just because its sibling named it.
        let registry = SubscriptionRegistry::new();
        let conn = Uuid::new_v4();
        let a = Uuid::new_v4();
        let creator = Keys::generate().public_key().to_hex();
        let named = group_state_filter()
            .custom_tag(SingleLetterTag::lowercase(Alphabet::D), a.to_string())
            .custom_tag(SingleLetterTag::lowercase(Alphabet::T), "x");
        let by_creator =
            group_state_filter().custom_tag(SingleLetterTag::uppercase(Alphabet::P), &creator);
        registry.register_filters_scoped(
            test_community(),
            conn,
            "s".to_string(),
            vec![
                (named, SubscriptionScope::channels([a]).with_global()),
                (by_creator, SubscriptionScope::global()),
            ],
        );

        assert!(
            registry
                .fan_out(&group_state_event(a, &[["P", &creator]]))
                .is_empty(),
            "a sibling's channel must not reach a filter that does not name it"
        );
        assert_eq!(
            registry.fan_out(&group_state_event(a, &[["t", "x"]])),
            vec![(conn, "s".to_string())],
            "the naming filter receives its own channel's replacement"
        );
    }

    #[test]
    fn mixed_named_and_global_filters_each_keep_live_delivery() {
        let registry = SubscriptionRegistry::new();
        let conn = Uuid::new_v4();
        let a = Uuid::new_v4();
        let other = Uuid::new_v4();
        let named =
            group_state_filter().custom_tag(SingleLetterTag::lowercase(Alphabet::D), a.to_string());
        let global = Filter::new().kind(Kind::TextNote);
        registry.register_filters_scoped(
            test_community(),
            conn,
            "s".to_string(),
            vec![
                (named, SubscriptionScope::channels([a]).with_global()),
                (global, SubscriptionScope::global()),
            ],
        );
        let hit = vec![(conn, "s".to_string())];

        assert_eq!(registry.fan_out(&group_state_event(a, &[])), hit);
        assert_eq!(
            registry.fan_out(&make_stored_event(Kind::TextNote, None)),
            hit
        );
        assert!(registry.fan_out(&group_state_event(other, &[])).is_empty());
        assert!(registry
            .fan_out(&make_stored_event(Kind::TextNote, Some(a)))
            .is_empty());
    }

    #[test]
    fn per_filter_topics_retain_and_release_each_topic_once() {
        let registry = SubscriptionRegistry::new();
        let conn = Uuid::new_v4();
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let filters = vec![
            (
                group_state_filter(),
                SubscriptionScope::channels([a, b]).with_global(),
            ),
            (
                Filter::new().kind(Kind::TextNote),
                SubscriptionScope::channels([a]),
            ),
            (
                Filter::new().kind(Kind::Metadata),
                SubscriptionScope::global(),
            ),
        ];
        assert!(registry
            .register_filters_scoped(test_community(), conn, "s".into(), filters.clone())
            .is_none());

        // Replacement reports the union of the old filters' topics, once each.
        let replaced = registry
            .register_filters_scoped(test_community(), conn, "s".into(), filters)
            .expect("replaced");
        assert_eq!(
            replaced.scope,
            SubscriptionScope::channels([a, b]).with_global()
        );

        // Revoking `a` reports the subscription once and keeps it live for
        // `b` and the global topic; both filters lose `a`.
        let updates = registry.remove_channel_subscriptions_scoped(test_community(), conn, a);
        assert_eq!(
            updates,
            vec![ChannelSubscriptionUpdate {
                sub_id: "s".into(),
                removed: false,
            }]
        );
        assert!(registry.fan_out(&group_state_event(a, &[])).is_empty());
        assert!(registry
            .fan_out(&make_stored_event(Kind::TextNote, Some(a)))
            .is_empty());
        assert_eq!(registry.fan_out(&group_state_event(b, &[])).len(), 1);
        assert_eq!(
            registry
                .fan_out(&make_stored_event(Kind::Metadata, None))
                .len(),
            1
        );
        assert!(registry.channel_subscriber_conns(a).is_empty());

        let removed = registry.remove_connection(conn);
        assert_eq!(
            removed,
            vec![RemovedSubscription {
                community_id: test_community(),
                scope: SubscriptionScope::channels([b]).with_global(),
            }]
        );
        assert!(registry.channel_kind_index.is_empty());
        assert!(registry.global_kind_index.is_empty());
    }

    #[test]
    fn revoking_the_last_channel_of_a_channel_only_subscription_removes_it() {
        let registry = SubscriptionRegistry::new();
        let conn = Uuid::new_v4();
        let a = Uuid::new_v4();
        registry.register_filters_scoped(
            test_community(),
            conn,
            "s".into(),
            vec![
                (
                    Filter::new().kind(Kind::TextNote),
                    SubscriptionScope::channels([a]),
                ),
                (group_state_filter(), SubscriptionScope::channels([a])),
            ],
        );
        let updates = registry.remove_channel_subscriptions_scoped(test_community(), conn, a);
        assert_eq!(
            updates,
            vec![ChannelSubscriptionUpdate {
                sub_id: "s".into(),
                removed: true,
            }]
        );
        assert!(registry.get_filters(conn, "s").is_none());
        assert!(registry.channel_kind_index.is_empty());
    }

    // ---- Addressed (live mention) scopes ----

    const CHAT: Kind = Kind::Custom(9);

    fn pubkey_hex() -> String {
        Keys::generate().public_key().to_hex()
    }

    fn addressed_filter(kinds: &[u16], recipients: &[String]) -> Filter {
        Filter::new()
            .kinds(kinds.iter().map(|&k| Kind::Custom(k)))
            .custom_tags(p_tag(), recipients.iter().cloned())
    }

    fn register_addressed(
        registry: &SubscriptionRegistry,
        conn: ConnId,
        sub: &str,
        filter: Filter,
        access: AddressedAccess,
    ) {
        registry.register_filters_scoped(
            test_community(),
            conn,
            sub.to_string(),
            vec![(filter, SubscriptionScope::default().with_addressed(access))],
        );
    }

    /// The one match of an addressed subscription `sub` on `conn` for a
    /// mention of `me`.
    fn addressed_match(registry: &SubscriptionRegistry, me: &str) -> FanoutMatch {
        let matches = registry.fan_out_scoped(
            test_community(),
            &make_stored_event_with_p(CHAT, me, Some(Uuid::new_v4())),
        );
        assert_eq!(matches.len(), 1);
        matches.into_iter().next().expect("one match")
    }

    /// A lost frame silences the holder and hands back a token that is
    /// cancelled exactly when that registration leaves the registry, by a
    /// removal or by a same-ID replacement, so a close waiting for room ends
    /// then. A silenced holder is not sent to, and history replay stops.
    ///
    /// Mutation: drop `RetireOnDrop`'s `Drop` impl → the token is never
    /// cancelled (RED). Skip the silenced check in `unless_silenced` → the
    /// replay frame is enqueued (RED).
    #[test]
    fn a_lost_addressed_frame_silences_until_the_holder_is_dropped() {
        let me = pubkey_hex();
        for replace in [false, true] {
            let registry = SubscriptionRegistry::new();
            let conn = Uuid::new_v4();
            let register = |registry: &SubscriptionRegistry| {
                register_addressed(
                    registry,
                    conn,
                    "m",
                    addressed_filter(&ADDRESSED_KINDS, std::slice::from_ref(&me)),
                    AddressedAccess::default(),
                )
            };
            register(&registry);
            let found = addressed_match(&registry, &me);
            let Some(AddressedSend::Lost(retired)) =
                registry.send_to_addressed_holder(&found, || FrameSend::Full)
            else {
                panic!("the lost frame silences the holder");
            };
            assert!(
                registry
                    .send_to_addressed_holder(&found, || FrameSend::Queued)
                    .is_none(),
                "a silenced holder is not sent to"
            );
            assert_eq!(registry.unless_silenced(conn, "m", || ()), None);
            assert!(!retired.is_cancelled(), "still registered");
            if replace {
                register(&registry);
                assert_eq!(registry.unless_silenced(conn, "m", || ()), Some(()));
            } else {
                registry.remove_subscription(conn, "m");
            }
            assert!(retired.is_cancelled(), "dropped with its registration");
        }
    }

    /// A send to a closing connection is neither a loss nor a silence: the
    /// holder keeps taking frames (its teardown retires it), so a normal
    /// disconnect starts no overflow close.
    ///
    /// Mutation: silence on `FrameSend::Closed` like `Full` → the next send
    /// is refused (RED).
    #[test]
    fn a_send_to_a_closing_connection_does_not_silence_the_holder() {
        let me = pubkey_hex();
        let registry = SubscriptionRegistry::new();
        let conn = Uuid::new_v4();
        register_addressed(
            &registry,
            conn,
            "m",
            addressed_filter(&ADDRESSED_KINDS, std::slice::from_ref(&me)),
            AddressedAccess::default(),
        );
        let found = addressed_match(&registry, &me);
        assert!(matches!(
            registry.send_to_addressed_holder(&found, || FrameSend::Closed),
            Some(AddressedSend::ConnectionClosed)
        ));
        assert!(matches!(
            registry.send_to_addressed_holder(&found, || FrameSend::Queued),
            Some(AddressedSend::Queued)
        ));
        assert_eq!(registry.unless_silenced(conn, "m", || ()), Some(()));
    }

    /// Contention evidence for the mention send path, run by hand:
    /// `cargo test -p buzz-relay --release --lib -- --ignored --nocapture
    /// addressed_send_contention`. Sixteen threads deliver to sixteen mention
    /// subscriptions on one connection, so every send hits the same registry
    /// shard. That is hotter than the relay allows (four mention
    /// subscriptions per connection), and each thread has a private queue
    /// where the relay shares one per connection. `BENCH_SPREAD=1` gives each
    /// thread its own connection instead. It times mention sends (the shard
    /// write guard) against plain `send_to_holder` (the shard read guard) and
    /// against a per-subscription mutex under the read guard. The send is a
    /// std `sync_channel` push: it leaves out the frame conversion, the
    /// `connections` lookup and the tokio send, so it understates the
    /// critical section a production send holds.
    #[test]
    #[ignore = "benchmark: run by hand in release"]
    fn addressed_send_contention() {
        const THREADS: usize = 16;
        const SENDS: usize = 100_000;
        let me = pubkey_hex();
        let spread = std::env::var("BENCH_SPREAD").is_ok();
        let registry = SubscriptionRegistry::new();
        let one_conn = Uuid::new_v4();
        for i in 0..THREADS {
            let conn = if spread { Uuid::new_v4() } else { one_conn };
            register_addressed(
                &registry,
                conn,
                &format!("m{i}"),
                addressed_filter(&ADDRESSED_KINDS, std::slice::from_ref(&me)),
                AddressedAccess::default(),
            );
        }
        let matches = registry.fan_out_scoped(
            test_community(),
            &make_stored_event_with_p(CHAT, &me, Some(Uuid::new_v4())),
        );
        assert_eq!(matches.len(), THREADS);
        type Send<'a> = &'a (dyn Fn(&FanoutMatch, &std::sync::Mutex<()>, &std::sync::mpsc::SyncSender<u8>)
                 + Sync);
        let run = |label: &str, send: Send<'_>| {
            let start = std::time::Instant::now();
            std::thread::scope(|scope| {
                for found in &matches {
                    scope.spawn(move || {
                        let gate = std::sync::Mutex::new(());
                        let (tx, rx) = std::sync::mpsc::sync_channel(SENDS + 1);
                        for _ in 0..SENDS {
                            send(found, &gate, &tx);
                        }
                        drop(rx);
                    });
                }
            });
            let elapsed = start.elapsed();
            println!(
                "{label:<30} {:>8.1} ms  {:>7.1} ns per send per thread",
                elapsed.as_secs_f64() * 1e3,
                elapsed.as_nanos() as f64 / SENDS as f64
            );
        };
        for _ in 0..3 {
            run("plain: shard read guard", &|found, _, tx| {
                registry.send_to_holder(found, || tx.try_send(1).is_ok());
            });
            run("mention: shard write guard", &|found, _, tx| {
                registry.send_to_addressed_holder(found, || {
                    if tx.try_send(1).is_ok() {
                        FrameSend::Queued
                    } else {
                        FrameSend::Full
                    }
                });
            });
            run("read guard + per-sub mutex", &|found, gate, tx| {
                let conn_subs = registry.subs.get(&found.key.0).expect("conn");
                let holder = conn_subs.get(&found.key.1).expect("holder");
                let _gate = gate
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if holder.generation == found.generation && holder.silenced.is_none() {
                    let _ = tx.try_send(1);
                }
            });
        }
    }

    #[test]
    fn addressed_scope_receives_p_tagged_channel_events_from_any_channel() {
        let registry = SubscriptionRegistry::new();
        let conn = Uuid::new_v4();
        let me = pubkey_hex();
        register_addressed(
            &registry,
            conn,
            "m",
            addressed_filter(&ADDRESSED_KINDS, std::slice::from_ref(&me)),
            AddressedAccess::default(),
        );
        let hit = vec![(conn, "m".to_string())];
        for channel in [Uuid::new_v4(), Uuid::new_v4()] {
            assert_eq!(
                registry.fan_out(&make_stored_event_with_p(CHAT, &me, Some(channel))),
                hit,
                "a mention in any channel is delivered"
            );
        }
        let other = pubkey_hex();
        assert!(
            registry
                .fan_out(&make_stored_event_with_p(
                    CHAT,
                    &other,
                    Some(Uuid::new_v4())
                ))
                .is_empty(),
            "another recipient's mention"
        );
        assert!(
            registry
                .fan_out(&make_stored_event(CHAT, Some(Uuid::new_v4())))
                .is_empty(),
            "an event that mentions no one"
        );
        assert!(
            registry
                .fan_out(&make_stored_event_with_p(
                    Kind::TextNote,
                    &me,
                    Some(Uuid::new_v4())
                ))
                .is_empty(),
            "a kind outside the mention kinds"
        );
        // A channel-less event of the mention kinds is in the filter's history
        // (a kind:46010 may be posted without `h`), so it is live too, through
        // the community-global scope rather than the addressed one.
        assert_eq!(
            registry.fan_out_scoped(test_community(), &make_stored_event_with_p(CHAT, &me, None)),
            vec![FanoutMatch {
                key: (conn, "m".to_string()),
                generation: 0,
                addressed: false,
                holder_addressed: true,
            }],
            "a channel-less mention is delivered as a plain global match"
        );
        assert!(
            registry
                .fan_out(&make_stored_event_with_p(CHAT, &other, None))
                .is_empty(),
            "a channel-less event for another recipient"
        );
    }

    /// Mutation: drop the `is_addressed_kind` filter from
    /// `addressed_index_keys` → the filter's kind-1 key is indexed and the
    /// count below is 2.
    #[test]
    fn addressed_index_holds_only_the_mention_kinds() {
        let registry = SubscriptionRegistry::new();
        let conn = Uuid::new_v4();
        let me = pubkey_hex();
        // A filter the request parser would refuse; the registry still must
        // not index a kind outside the mention kinds.
        register_addressed(
            &registry,
            conn,
            "m",
            addressed_filter(&[9, 1], std::slice::from_ref(&me)),
            AddressedAccess::default(),
        );
        assert_eq!(registry.addressed_index.len(), 1);
        assert!(registry
            .fan_out(&make_stored_event_with_p(
                Kind::TextNote,
                &me,
                Some(Uuid::new_v4())
            ))
            .is_empty());
    }

    #[test]
    fn a_token_limited_to_channels_receives_addressed_events_only_from_them() {
        let registry = SubscriptionRegistry::new();
        let conn = Uuid::new_v4();
        let (allowed, other) = (Uuid::new_v4(), Uuid::new_v4());
        let me = pubkey_hex();
        register_addressed(
            &registry,
            conn,
            "m",
            addressed_filter(&[9], std::slice::from_ref(&me)),
            AddressedAccess::new(Some(&[allowed])),
        );
        assert_eq!(
            registry.fan_out(&make_stored_event_with_p(CHAT, &me, Some(allowed))),
            vec![(conn, "m".to_string())]
        );
        assert!(registry
            .fan_out(&make_stored_event_with_p(CHAT, &me, Some(other)))
            .is_empty());
    }

    /// A channel event reaches a node on its channel topic and on an addressed
    /// topic. Each topic delivers to its own scope kind, so a sub gets it once.
    #[test]
    fn each_route_reaches_only_its_own_scope_kind() {
        let registry = SubscriptionRegistry::new();
        let channel = Uuid::new_v4();
        let me = pubkey_hex();
        let (channel_conn, addressed_conn) = (Uuid::new_v4(), Uuid::new_v4());
        registry.register(
            channel_conn,
            "c".into(),
            vec![Filter::new().kind(CHAT)],
            Some(channel),
        );
        register_addressed(
            &registry,
            addressed_conn,
            "a",
            addressed_filter(&[9], std::slice::from_ref(&me)),
            AddressedAccess::default(),
        );
        let event = make_stored_event_with_p(CHAT, &me, Some(channel));
        let sorted = |mut v: Vec<(ConnId, SubId)>| {
            v.sort();
            v
        };
        let both = sorted(vec![
            (channel_conn, "c".to_string()),
            (addressed_conn, "a".to_string()),
        ]);
        assert_eq!(
            sorted(ids(registry.fan_out_routed(
                test_community(),
                &event,
                FanoutRoute::Local
            ))),
            both
        );
        assert_eq!(
            ids(registry.fan_out_routed(test_community(), &event, FanoutRoute::Channel)),
            vec![(channel_conn, "c".to_string())]
        );
        assert_eq!(
            ids(registry.fan_out_routed(test_community(), &event, FanoutRoute::Addressed)),
            vec![(addressed_conn, "a".to_string())]
        );
    }

    /// A subscription whose other filter names a channel or the global scope
    /// does not widen the addressed filter, and the addressed filter does not
    /// widen the other: scope is per filter.
    #[test]
    fn a_sibling_filter_neither_gains_nor_grants_addressed_scope() {
        let registry = SubscriptionRegistry::new();
        let conn = Uuid::new_v4();
        let (mine, theirs) = (pubkey_hex(), pubkey_hex());
        registry.register_filters_scoped(
            test_community(),
            conn,
            "mixed".into(),
            vec![
                (
                    addressed_filter(&[9], std::slice::from_ref(&mine)),
                    SubscriptionScope::default().with_addressed(AddressedAccess::default()),
                ),
                (
                    addressed_filter(&[9], std::slice::from_ref(&theirs)),
                    SubscriptionScope::global(),
                ),
            ],
        );
        let channel = Uuid::new_v4();
        assert_eq!(
            registry.fan_out(&make_stored_event_with_p(CHAT, &mine, Some(channel))),
            vec![(conn, "mixed".to_string())]
        );
        assert!(
            registry
                .fan_out(&make_stored_event_with_p(CHAT, &theirs, Some(channel)))
                .is_empty(),
            "the global-scope sibling does not receive channel events"
        );
        assert_eq!(
            registry.fan_out(&make_stored_event_with_p(CHAT, &theirs, None)),
            vec![(conn, "mixed".to_string())],
            "the sibling still receives global events"
        );
        assert_eq!(
            registry.fan_out(&make_stored_event_with_p(CHAT, &mine, None)),
            vec![(conn, "mixed".to_string())],
            "the addressed filter receives the global events its own filter selects"
        );
        let stranger = pubkey_hex();
        assert!(
            registry
                .fan_out(&make_stored_event_with_p(CHAT, &stranger, None))
                .is_empty(),
            "and no others"
        );
    }

    /// The addressed index has its own keys: a sibling filter that pushes the
    /// global selector index past its budget leaves it alone.
    #[test]
    fn addressed_index_does_not_depend_on_the_global_selector_budget() {
        let registry = SubscriptionRegistry::new();
        let conn = Uuid::new_v4();
        let recipients: Vec<String> = (0..MAX_ADDRESSED_P_VALUES).map(|_| pubkey_hex()).collect();
        let authors: Vec<Keys> = (0..MAX_GLOBAL_SELECTOR_KEYS + 1)
            .map(|_| Keys::generate())
            .collect();
        registry.register_filters_scoped(
            test_community(),
            conn,
            "big".into(),
            vec![
                (
                    addressed_filter(&ADDRESSED_KINDS, &recipients),
                    SubscriptionScope::default().with_addressed(AddressedAccess::default()),
                ),
                (
                    Filter::new().authors(authors.iter().map(Keys::public_key)),
                    SubscriptionScope::global(),
                ),
            ],
        );
        assert!(
            registry.global_selector_index.is_empty(),
            "the global filter fell back past its budget"
        );
        assert_eq!(
            registry.addressed_index.len(),
            MAX_ADDRESSED_P_VALUES * ADDRESSED_KINDS.len()
        );
        assert_eq!(
            registry.fan_out(&make_stored_event_with_p(
                CHAT,
                &recipients[MAX_ADDRESSED_P_VALUES - 1],
                Some(Uuid::new_v4())
            )),
            vec![(conn, "big".to_string())]
        );
    }

    #[test]
    fn addressed_index_entries_leave_with_the_subscription_or_its_replacement() {
        let registry = SubscriptionRegistry::new();
        let conn = Uuid::new_v4();
        let (first, second) = (pubkey_hex(), pubkey_hex());
        register_addressed(
            &registry,
            conn,
            "m",
            addressed_filter(&[9, 40007], std::slice::from_ref(&first)),
            AddressedAccess::default(),
        );
        assert_eq!(registry.addressed_index.len(), 2);

        // Same-ID replacement with another recipient: the old keys go.
        register_addressed(
            &registry,
            conn,
            "m",
            addressed_filter(&[9], std::slice::from_ref(&second)),
            AddressedAccess::default(),
        );
        assert_eq!(registry.addressed_index.len(), 1);
        assert!(registry
            .fan_out(&make_stored_event_with_p(
                CHAT,
                &first,
                Some(Uuid::new_v4())
            ))
            .is_empty());

        // Replacement by a channel subscription: none left.
        registry.register(
            conn,
            "m".into(),
            vec![Filter::new().kind(CHAT)],
            Some(Uuid::new_v4()),
        );
        assert!(registry.addressed_index.is_empty());
        assert!(registry.addressed_subscriptions().is_empty());

        register_addressed(
            &registry,
            conn,
            "m",
            addressed_filter(&[9], std::slice::from_ref(&second)),
            AddressedAccess::default(),
        );
        registry.remove_connection(conn);
        assert!(registry.addressed_index.is_empty());
    }

    #[test]
    fn addressed_subscriptions_are_counted_per_connection_without_the_replaced_id() {
        let registry = SubscriptionRegistry::new();
        let (conn, other_conn) = (Uuid::new_v4(), Uuid::new_v4());
        let me = pubkey_hex();
        for (c, id) in [(conn, "a"), (conn, "b"), (other_conn, "z")] {
            register_addressed(
                &registry,
                c,
                id,
                addressed_filter(&[9], std::slice::from_ref(&me)),
                AddressedAccess::default(),
            );
        }
        registry.register(conn, "plain".into(), vec![Filter::new().kind(CHAT)], None);
        assert_eq!(registry.addressed_subscription_count(conn, "new"), 2);
        assert_eq!(registry.addressed_subscription_count(conn, "a"), 1);
        assert_eq!(
            registry.addressed_subscription_count(Uuid::new_v4(), "a"),
            0
        );
        let mut all = registry.addressed_subscriptions();
        all.sort();
        let mut expected = vec![
            (conn, "a".to_string()),
            (conn, "b".to_string()),
            (other_conn, "z".to_string()),
        ];
        expected.sort();
        assert_eq!(all, expected);
    }

    /// The dispatcher drops an addressed event before queueing only when the
    /// index has no subscription for it.
    #[test]
    fn addressed_interest_is_an_exact_index_probe() {
        let registry = SubscriptionRegistry::new();
        let conn = Uuid::new_v4();
        let (me, other) = (pubkey_hex(), pubkey_hex());
        register_addressed(
            &registry,
            conn,
            "m",
            addressed_filter(&[9], std::slice::from_ref(&me)),
            AddressedAccess::default(),
        );
        let channel = Some(Uuid::new_v4());
        assert!(registry.has_addressed_interest(
            test_community(),
            &make_stored_event_with_p(CHAT, &me, channel)
        ));
        assert!(!registry.has_addressed_interest(
            test_community(),
            &make_stored_event_with_p(CHAT, &other, channel)
        ));
        assert!(!registry.has_addressed_interest(
            test_community(),
            &make_stored_event_with_p(Kind::Custom(40007), &me, channel)
        ));
        assert!(!registry.has_addressed_interest(
            CommunityId::from_uuid(Uuid::new_v4()),
            &make_stored_event_with_p(CHAT, &me, channel)
        ));
    }

    #[test]
    fn a_repeated_p_tag_delivers_once() {
        let registry = SubscriptionRegistry::new();
        let conn = Uuid::new_v4();
        let me = pubkey_hex();
        register_addressed(
            &registry,
            conn,
            "m",
            addressed_filter(&[9], std::slice::from_ref(&me)),
            AddressedAccess::default(),
        );
        let event = EventBuilder::new(CHAT, "x")
            .tags([
                Tag::parse(["p", &me]).expect("p"),
                Tag::parse(["p", &me]).expect("p"),
            ])
            .sign_with_keys(&Keys::generate())
            .expect("sign");
        let stored = StoredEvent::with_received_at(event, Utc::now(), Some(Uuid::new_v4()), true);
        assert_eq!(registry.fan_out(&stored), vec![(conn, "m".to_string())]);
    }

    /// A revoked channel leaves an addressed subscription alone: it names no
    /// channel, and access is checked on every delivery.
    #[test]
    fn revoking_a_channel_does_not_touch_an_addressed_subscription() {
        let registry = SubscriptionRegistry::new();
        let conn = Uuid::new_v4();
        let me = pubkey_hex();
        register_addressed(
            &registry,
            conn,
            "m",
            addressed_filter(&[9], std::slice::from_ref(&me)),
            AddressedAccess::default(),
        );
        assert!(registry
            .remove_channel_subscriptions_scoped(test_community(), conn, Uuid::new_v4())
            .is_empty());
        assert_eq!(
            registry.addressed_subscriptions(),
            vec![(conn, "m".to_string())]
        );
    }

    /// A match carries whether it went through an addressed scope, and the
    /// generation of the registration it was made on; a same-ID replacement is
    /// a new generation.
    ///
    /// Mutation: report `addressed: false` for every match, or reuse one
    /// generation per ID → this test fails.
    #[test]
    fn a_match_carries_its_addressed_flag_and_registration_generation() {
        let registry = SubscriptionRegistry::new();
        let (addressed_conn, plain_conn) = (Uuid::new_v4(), Uuid::new_v4());
        let me = pubkey_hex();
        let channel = Uuid::new_v4();
        register_addressed(
            &registry,
            addressed_conn,
            "m",
            addressed_filter(&[9], std::slice::from_ref(&me)),
            AddressedAccess::default(),
        );
        registry.register(
            plain_conn,
            "p".into(),
            vec![Filter::new().kind(CHAT)],
            Some(channel),
        );
        let found = registry.fan_out_scoped(
            test_community(),
            &make_stored_event_with_p(CHAT, &me, Some(channel)),
        );
        let flag = |conn| {
            found
                .iter()
                .find(|found| found.conn_id() == conn)
                .map(|found| (found.addressed, found.generation))
        };
        let (addressed, first) = flag(addressed_conn).expect("addressed match");
        let (plain, second) = flag(plain_conn).expect("plain match");
        assert!(addressed && !plain);
        assert_ne!(first, second, "each registration has its own generation");

        // The same ID, registered again, is a different holder.
        register_addressed(
            &registry,
            addressed_conn,
            "m",
            addressed_filter(&[9], std::slice::from_ref(&me)),
            AddressedAccess::default(),
        );
        let replaced = registry.fan_out_scoped(
            test_community(),
            &make_stored_event_with_p(CHAT, &me, Some(channel)),
        );
        let replaced = replaced
            .iter()
            .find(|found| found.conn_id() == addressed_conn)
            .expect("replacement matches");
        assert!(replaced.generation > second);
    }

    /// A match is sent only while the registration it was made on holds its ID,
    /// whichever way a same-ID REQ changed the subscription in between.
    ///
    /// Mutation: have `send_to_holder` run `send` without comparing
    /// generations → both stale matches are sent.
    #[test]
    fn a_match_is_sent_only_while_its_registration_holds_the_id() {
        let registry = SubscriptionRegistry::new();
        let conn = Uuid::new_v4();
        let me = pubkey_hex();
        let channel = Uuid::new_v4();
        let event = make_stored_event_with_p(CHAT, &me, Some(channel));
        let plain = |registry: &SubscriptionRegistry| {
            registry.register(
                conn,
                "m".into(),
                vec![Filter::new().kind(CHAT)],
                Some(channel),
            );
        };
        let addressed = |registry: &SubscriptionRegistry| {
            register_addressed(
                registry,
                conn,
                "m",
                addressed_filter(&[9], std::slice::from_ref(&me)),
                AddressedAccess::default(),
            );
        };

        // Plain, then replaced by an addressed holder.
        plain(&registry);
        let stale = registry.fan_out_scoped(test_community(), &event).remove(0);
        assert!(!stale.addressed);
        assert_eq!(registry.send_to_holder(&stale, || "sent"), Some("sent"));
        addressed(&registry);
        assert_eq!(registry.send_to_holder(&stale, || "sent"), None);

        // Addressed, then replaced by a plain holder.
        let stale = registry.fan_out_scoped(test_community(), &event).remove(0);
        assert!(stale.addressed);
        plain(&registry);
        assert_eq!(registry.send_to_holder(&stale, || "sent"), None);

        // Gone altogether.
        let stale = registry.fan_out_scoped(test_community(), &event).remove(0);
        registry.remove_subscription(conn, "m");
        assert_eq!(registry.send_to_holder(&stale, || "sent"), None);
    }

    /// `remove_holder` retires the registration it was given, and leaves a
    /// same-ID replacement alone.
    ///
    /// Mutation: ignore the generation in `remove_holder` → the replacement is
    /// removed.
    #[test]
    fn remove_holder_leaves_a_same_id_replacement_alone() {
        let registry = SubscriptionRegistry::new();
        let conn = Uuid::new_v4();
        let me = pubkey_hex();
        let register = |epoch| {
            register_addressed(
                &registry,
                conn,
                "m",
                addressed_filter(&[9], std::slice::from_ref(&me)),
                AddressedAccess::default().on_link_epoch(epoch),
            );
        };
        register(0);
        let listed = registry.addressed_subscriptions_before(1);
        assert_eq!(listed.len(), 1, "a holder on epoch 0 is older than epoch 1");
        let (_, _, old) = listed[0].clone();
        register(1);
        assert!(
            registry.addressed_subscriptions_before(1).is_empty(),
            "a holder promised delivery on epoch 1 is not older than it"
        );
        assert!(registry.remove_holder(conn, "m", old).is_none());
        assert_eq!(registry.addressed_subscriptions().len(), 1);
        let (_, _, current) = registry.addressed_subscriptions_before(2).remove(0);
        assert!(registry.remove_holder(conn, "m", current).is_some());
        assert!(registry.addressed_subscriptions().is_empty());
        assert!(registry.addressed_index.is_empty());
    }

    // ---- Reader-groups scopes ----

    fn group_event(
        kind: Kind,
        groups: &[Uuid],
        p: Option<&str>,
        channel: Option<Uuid>,
    ) -> StoredEvent {
        let keys = Keys::generate();
        let mut tags: Vec<Tag> = groups
            .iter()
            .map(|g| Tag::parse(["g", &g.to_string()]).expect("g tag"))
            .collect();
        tags.extend(p.map(|p| Tag::parse(["p", p]).expect("p tag")));
        let event = EventBuilder::new(kind, "test")
            .tags(tags)
            .sign_with_keys(&keys)
            .expect("sign");
        StoredEvent::with_received_at(event, Utc::now(), channel, true)
    }

    fn register_reader_groups(registry: &SubscriptionRegistry, conn: ConnId, me: Option<&str>) {
        let mut filters = vec![(
            Filter::new().kinds([Kind::Custom(9), Kind::Custom(40002)]),
            SubscriptionScope::default().with_reader_groups(AddressedAccess::default()),
        )];
        if let Some(me) = me {
            filters.push((
                addressed_filter(&ADDRESSED_KINDS, &[me.to_string()]),
                SubscriptionScope::default().with_addressed(AddressedAccess::default()),
            ));
        }
        registry.register_filters_scoped(test_community(), conn, "m".to_string(), filters);
    }

    /// A reader-groups filter is routed by one key per kind that mentions
    /// groups, whatever group an event names, and only by the group fan-out:
    /// the ordinary one never returns it. An event with no group, no channel,
    /// or a kind outside the group kinds does not match.
    /// Mutation: index per group instead of any group, return a match by
    /// groups alone from `fan_out_routed`, take a channel-less event, or index
    /// the `p` kinds → RED.
    #[test]
    fn a_reader_groups_filter_is_routed_by_any_group_and_only_by_the_group_fanout() {
        let registry = SubscriptionRegistry::new();
        let conn = Uuid::new_v4();
        register_reader_groups(&registry, conn, None);
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let channel = Some(Uuid::new_v4());
        let event = group_event(CHAT, &[a, b], None, channel);
        let matches = registry.fan_out_groups(test_community(), &event);
        assert_eq!(matches.len(), 1);
        assert!(matches[0].addressed && matches[0].holder_addressed);
        assert!(registry.fan_out_scoped(test_community(), &event).is_empty());
        let none =
            |event: StoredEvent| registry.fan_out_groups(test_community(), &event).is_empty();
        assert!(none(group_event(CHAT, &[], None, channel)), "no group");
        assert!(none(group_event(CHAT, &[a], None, None)), "no channel");
        assert!(
            none(group_event(Kind::Custom(40007), &[a], None, channel)),
            "kind"
        );
        assert!(
            none(group_event(Kind::TextNote, &[a], None, channel)),
            "kind"
        );
        // A kind both sides take, and one only the group side takes.
        assert_eq!(
            registry
                .fan_out_groups(
                    test_community(),
                    &group_event(Kind::Custom(40002), &[a], None, channel)
                )
                .len(),
            1
        );
    }

    /// When the same subscription also selects by `#p`, an event that
    /// `p`-tags the reader goes out on the ordinary path alone, whatever groups
    /// it names, so the reader gets one frame; one that only names a group
    /// goes out on the group path alone.
    /// Mutation: call a match by both sides `only_by_groups`, or keep it in
    /// `fan_out_groups` → RED.
    #[test]
    fn a_direct_mention_takes_the_ordinary_path_alone() {
        let registry = SubscriptionRegistry::new();
        let me = pubkey_hex();
        register_reader_groups(&registry, Uuid::new_v4(), Some(&me));
        let group = Uuid::new_v4();
        let channel = Some(Uuid::new_v4());
        for (groups, p, paths) in [
            (vec![group], Some(me.as_str()), (1, 0)),
            (vec![], Some(me.as_str()), (1, 0)),
            (vec![group], None, (0, 1)),
        ] {
            let event = group_event(CHAT, &groups, p, channel);
            let ordinary = registry.fan_out_scoped(test_community(), &event).len();
            let by_groups = registry.fan_out_groups(test_community(), &event).len();
            assert_eq!((ordinary, by_groups), paths, "{groups:?} {p:?}");
        }
    }

    /// A lost group mention claims one close per registration, however many
    /// are lost, and a same-ID replacement starts unclaimed.
    /// Mutation: drop the `group_loss_claimed` check or the generation check
    /// → RED.
    #[test]
    fn a_group_loss_is_claimed_once_per_registration() {
        let registry = SubscriptionRegistry::new();
        let conn = Uuid::new_v4();
        register_reader_groups(&registry, conn, None);
        let event = group_event(CHAT, &[Uuid::new_v4()], None, Some(Uuid::new_v4()));
        let first = registry.fan_out_groups(test_community(), &event).remove(0);
        assert!(registry.claim_group_loss(&first));
        assert!(!registry.claim_group_loss(&first), "one close is enough");
        register_reader_groups(&registry, conn, None);
        assert!(!registry.claim_group_loss(&first), "a replaced holder");
        assert!(registry.silence(&first).is_none(), "a replaced holder");
        let second = registry.fan_out_groups(test_community(), &event).remove(0);
        assert!(registry.claim_group_loss(&second));
        assert!(registry.silence(&second).is_some());
        assert!(registry.silence(&second).is_none(), "silenced once");
    }

    /// The registry holds nothing per group: one subscription reading through
    /// groups occupies one index entry per group kind, and a node drops an
    /// event that names a group only when no such subscription is indexed.
    /// Mutation: index per group, or drop `has_group_interest` from
    /// `has_addressed_interest` → RED.
    #[test]
    fn interest_in_group_events_is_one_key_per_kind() {
        let registry = SubscriptionRegistry::new();
        let community = test_community();
        let event = group_event(CHAT, &[Uuid::new_v4()], None, Some(Uuid::new_v4()));
        assert!(!registry.has_addressed_interest(community, &event));
        register_reader_groups(&registry, Uuid::new_v4(), None);
        assert!(registry.has_addressed_interest(community, &event));
        assert_eq!(registry.addressed_index.len(), 2, "kinds 9 and 40002");
        let other_kind = group_event(
            Kind::Custom(45001),
            &[Uuid::new_v4()],
            None,
            Some(Uuid::new_v4()),
        );
        assert!(!registry.has_addressed_interest(community, &other_kind));
    }
}
