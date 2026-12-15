//! The channels a reader may read a kind of without reading the channel
//! (NIP-MA grants), as one set-backed value.
//!
//! A reader may hold thousands of grants, and a request may name thousands of
//! channels. Every caller that tests names against grants goes through this
//! type, which is built once per request, so no caller scans a list of grants
//! per name. Testing `k` names costs `k` lookups; building the set costs one
//! pass over the grants, and nothing at all when there are none.

use std::collections::HashSet;

use uuid::Uuid;

/// Up to this many channels a set is a plain list: testing a channel is a
/// scan of at most this many ids, and no hash table is built or hashed into.
const SMALL: usize = 8;

/// A set of channels with the order they were first given in, no repeats.
///
/// Up to [`SMALL`] channels it is only the ordered list; past that it also
/// holds an index. The choice is the set's own, so no caller picks between a
/// scan and a lookup.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GrantSet {
    ordered: Vec<Uuid>,
    /// The same channels, indexed; `None` while there are few (or none), so a
    /// small set costs no table and can be built in a `const`.
    set: Option<HashSet<Uuid>>,
}

impl GrantSet {
    /// No grants.
    pub const fn new() -> Self {
        Self {
            ordered: Vec::new(),
            set: None,
        }
    }

    /// The grants of `ids`, a repeated channel kept once, in first-seen order.
    /// Nothing is allocated for an empty input.
    pub fn from_ids(ids: impl IntoIterator<Item = Uuid>) -> Self {
        let mut ordered: Vec<Uuid> = Vec::new();
        let mut set: Option<HashSet<Uuid>> = None;
        for id in ids {
            let seen = match &mut set {
                Some(set) => !set.insert(id),
                None => ordered.contains(&id),
            };
            if seen {
                continue;
            }
            ordered.push(id);
            if set.is_none() && ordered.len() > SMALL {
                set = Some(ordered.iter().copied().collect());
            }
        }
        Self { ordered, set }
    }

    /// Whether there is no grant.
    pub fn is_empty(&self) -> bool {
        self.ordered.is_empty()
    }

    /// How many channels are granted.
    pub fn len(&self) -> usize {
        self.ordered.len()
    }

    /// Whether `channel` is granted: a scan of a few, or one lookup.
    pub fn contains(&self, channel: &Uuid) -> bool {
        match &self.set {
            Some(set) => set.contains(channel),
            None => self.ordered.contains(channel),
        }
    }

    /// Whether the set is small enough to be tested by scanning it, which a
    /// caller walking a long list uses to skip hashing that list.
    pub fn is_small(&self) -> bool {
        self.set.is_none()
    }

    /// The channels, in the order they were first given.
    pub fn as_slice(&self) -> &[Uuid] {
        &self.ordered
    }

    /// The channels, in the order they were first given.
    pub fn iter(&self) -> impl Iterator<Item = &Uuid> + '_ {
        self.ordered.iter()
    }

    /// Whether any of `names` is granted.
    pub fn any_of(&self, names: &[Uuid]) -> bool {
        names.iter().any(|name| self.contains(name))
    }

    /// The grants among `names`, each once, in the order of `names`: what a
    /// filter that names channels reads of the grants. Returns before
    /// allocating when there are no names or no grants.
    pub fn named_in(&self, names: &[Uuid]) -> Self {
        if self.is_empty() || names.is_empty() {
            return Self::default();
        }
        Self::from_ids(names.iter().copied().filter(|name| self.contains(name)))
    }

    /// Keep only the grants in `allowed` (a token's channels), by one pass over
    /// the grants against `allowed` indexed once.
    pub fn retain_in(&mut self, allowed: &[Uuid]) {
        if self.is_empty() {
            return;
        }
        let allowed: HashSet<&Uuid> = allowed.iter().collect();
        *self = Self::from_ids(
            self.ordered
                .iter()
                .copied()
                .filter(|channel| allowed.contains(channel)),
        );
    }
}

impl FromIterator<Uuid> for GrantSet {
    fn from_iter<I: IntoIterator<Item = Uuid>>(ids: I) -> Self {
        Self::from_ids(ids)
    }
}

impl From<Vec<Uuid>> for GrantSet {
    fn from(ids: Vec<Uuid>) -> Self {
        Self::from_ids(ids)
    }
}

impl<'a> IntoIterator for &'a GrantSet {
    type Item = &'a Uuid;
    type IntoIter = std::slice::Iter<'a, Uuid>;

    fn into_iter(self) -> Self::IntoIter {
        self.ordered.iter()
    }
}

/// The member lists (kind:39002, NIP-MA) a reader may read without reading
/// their channels, which carry the list each grant is bound to, with the
/// channels they cover as a [`GrantSet`] built once: the same owner as the
/// other grants, so no caller scans a list of grants per name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ListGrants {
    grants: Vec<crate::membership_authority::ListGrant>,
    channels: GrantSet,
}

impl ListGrants {
    /// No grants.
    pub const fn new() -> Self {
        Self {
            grants: Vec::new(),
            channels: GrantSet::new(),
        }
    }

    /// The grants, and the set of the channels they cover.
    pub fn from_grants(grants: Vec<crate::membership_authority::ListGrant>) -> Self {
        let channels = GrantSet::from_ids(grants.iter().map(|grant| grant.channel));
        Self { grants, channels }
    }

    /// Whether there is no grant.
    pub fn is_empty(&self) -> bool {
        self.grants.is_empty()
    }

    /// The channels the grants cover.
    pub fn channels(&self) -> &GrantSet {
        &self.channels
    }

    /// The grants, in the order they were given.
    pub fn as_slice(&self) -> &[crate::membership_authority::ListGrant] {
        &self.grants
    }

    /// The grants of the channels among `names`: what a filter that names
    /// channels reads of them. The channels are found by one lookup per name;
    /// only when some grant is dropped are the grants walked once. Returns
    /// before allocating when there are no names or no grants.
    pub fn named_in(&self, names: &[Uuid]) -> Self {
        if self.is_empty() || names.is_empty() {
            return Self::new();
        }
        let wanted = self.channels.named_in(names);
        if wanted.len() == self.channels.len() {
            return self.clone();
        }
        Self::from_grants(
            self.grants
                .iter()
                .filter(|grant| wanted.contains(&grant.channel))
                .cloned()
                .collect(),
        )
    }

    /// Keep only the grants of channels in `allowed` (a token's channels).
    pub fn retain_in(&mut self, allowed: &[Uuid]) {
        if self.is_empty() {
            return;
        }
        let allowed: HashSet<&Uuid> = allowed.iter().collect();
        *self = Self::from_grants(
            self.grants
                .iter()
                .filter(|grant| allowed.contains(&grant.channel))
                .cloned()
                .collect(),
        );
    }
}

/// Whether any of `names` is among `channels`. One name is a direct scan of
/// `channels`; several are indexed once and `channels` is scanned once, so the
/// cost is `names + channels`, not their product. Returns before allocating
/// when either is empty.
pub fn any_named_in(names: &[Uuid], channels: &[Uuid]) -> bool {
    match names {
        [] => false,
        _ if channels.is_empty() => false,
        [one] => channels.contains(one),
        _ => {
            let names: HashSet<&Uuid> = names.iter().collect();
            channels.iter().any(|channel| names.contains(channel))
        }
    }
}

/// The ones of `names` found in any of `pools`, each once: the requested
/// channels a reader's access covers. The names are indexed (they are the
/// short side) and each pool is scanned once; nothing is hashed that is not a
/// name. Returns before allocating when there are no names.
pub fn names_found_in<'a>(
    names: &[Uuid],
    pools: impl IntoIterator<Item = &'a [Uuid]>,
) -> HashSet<Uuid> {
    if names.is_empty() {
        return HashSet::new();
    }
    let wanted: HashSet<&Uuid> = names.iter().collect();
    let mut found = HashSet::new();
    for pool in pools {
        for channel in pool {
            if wanted.contains(channel) {
                found.insert(*channel);
            }
        }
    }
    found
}

/// The grants not already in `channels`, in grant order: what a scope names
/// beyond the channels it already holds. The smaller side is indexed.
pub fn grants_beyond(channels: &[Uuid], grants: &GrantSet) -> Vec<Uuid> {
    if grants.is_empty() {
        return Vec::new();
    }
    if channels.is_empty() {
        return grants.as_slice().to_vec();
    }
    // A few grants: each is one scan of the channels, which is the whole cost,
    // with nothing hashed.
    if grants.is_small() {
        return grants
            .iter()
            .filter(|grant| !channels.contains(grant))
            .copied()
            .collect();
    }
    if channels.len() <= grants.len() {
        let present: HashSet<&Uuid> = channels.iter().collect();
        grants
            .iter()
            .filter(|grant| !present.contains(grant))
            .copied()
            .collect()
    } else {
        // The grants are indexed already: scan the channels once for the ones
        // they hold, then drop those.
        let held: HashSet<Uuid> = channels
            .iter()
            .filter(|channel| grants.contains(channel))
            .copied()
            .collect();
        grants
            .iter()
            .filter(|grant| !held.contains(grant))
            .copied()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn ids_of(count: usize) -> Vec<Uuid> {
        (0..count).map(|_| Uuid::new_v4()).collect()
    }

    /// The cost bound shared by the tests below: 50,000 names against 50,000
    /// grants is 2.5 billion comparisons for a scan per name, which takes
    /// seconds in a debug build; a lookup per name takes milliseconds.
    fn within_bound(started: Instant) {
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
    }

    /// A set keeps each channel once, in first-seen order, and answers
    /// membership by lookup.
    /// Mutation: keep repeats, or answer `contains` by scanning → RED.
    #[test]
    fn a_grant_set_keeps_first_seen_order_without_repeats() {
        let (a, b, c) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let grants = GrantSet::from_ids([b, a, b, c, a]);
        assert_eq!(grants.as_slice(), &[b, a, c]);
        assert!(grants.contains(&a) && !grants.contains(&Uuid::new_v4()));
        assert!(GrantSet::new().is_empty() && GrantSet::from_ids([]).is_empty());
        assert_eq!(
            grants.named_in(&[c, c, Uuid::new_v4(), b]).as_slice(),
            &[c, b]
        );
        assert!(grants.named_in(&[]).is_empty() && GrantSet::new().named_in(&[a]).is_empty());
        let mut kept = grants.clone();
        kept.retain_in(&[c, a]);
        assert_eq!(kept.as_slice(), &[a, c]);
        assert!(kept.contains(&a) && !kept.contains(&b));
    }

    /// A few grants are a list, tested by scanning it, with no table built or
    /// hashed into: one grant, and up to eight; more than that is indexed. A
    /// scope merge of a few grants against a long channel list scans the list
    /// once and hashes none of it.
    /// Mutation: always build the index, or hash the channel list in the small
    /// path of `grants_beyond` → the small-set assertions are RED.
    #[test]
    fn a_few_grants_are_tested_by_scanning_and_more_are_indexed() {
        let ids = ids_of(9);
        assert!(GrantSet::from_ids([ids[0]]).is_small());
        assert!(GrantSet::from_ids(ids[..8].iter().copied()).is_small());
        assert!(!GrantSet::from_ids(ids.iter().copied()).is_small());
        assert!(GrantSet::new().is_small());
        // Repeats do not count toward the size.
        assert!(GrantSet::from_ids(std::iter::repeat_n(ids[0], 100)).is_small());
        let one = GrantSet::from_ids([ids[0]]);
        assert!(one.contains(&ids[0]) && !one.contains(&ids[1]));
        let channels = ids_of(50_000);
        let held = GrantSet::from_ids([channels[49_999], ids[1]]);
        assert_eq!(grants_beyond(&channels, &held), vec![ids[1]]);
    }

    /// Admission, the scope and the COUNT paths test names against grants and
    /// channels through these: each is linear in names plus grants.
    /// Mutation: scan `ordered` in `contains`, or index the longer side of
    /// `grants_beyond`/`any_named_in` per name → the bound is exceeded (RED).
    #[test]
    fn testing_many_names_against_many_grants_is_linear() {
        let many = 50_000;
        let (names, other, channels) = (ids_of(many), ids_of(many), ids_of(many));
        let grants = GrantSet::from_ids(other.iter().copied());

        let started = Instant::now();
        assert!(!grants.any_of(&names));
        within_bound(started);

        let started = Instant::now();
        assert!(grants.named_in(&names).is_empty());
        assert_eq!(grants.named_in(&other).len(), many);
        within_bound(started);

        let started = Instant::now();
        assert!(!any_named_in(&names, &channels));
        assert!(any_named_in(&[channels[many - 1], names[0]], &channels));
        within_bound(started);

        let started = Instant::now();
        let found = names_found_in(&names, [channels.as_slice(), other.as_slice()]);
        assert!(found.is_empty());
        assert_eq!(names_found_in(&channels, [channels.as_slice()]).len(), many);
        within_bound(started);

        // Both orientations of the scope merge: more channels than grants, and
        // more grants than channels.
        let started = Instant::now();
        assert_eq!(grants_beyond(&channels, &grants), other);
        let few = GrantSet::from_ids(other.iter().copied().take(10));
        assert_eq!(grants_beyond(&channels, &few), other[..10].to_vec());
        assert_eq!(grants_beyond(&other[..10], &grants), other[10..].to_vec());
        within_bound(started);

        let started = Instant::now();
        let mut limited = grants.clone();
        limited.retain_in(&other[..many / 2]);
        assert_eq!(limited.len(), many / 2);
        within_bound(started);
    }
}
