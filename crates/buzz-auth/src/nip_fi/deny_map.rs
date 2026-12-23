//! In-memory NIP-FI deny set.
//!
//! Holds `(iss, pubkey) → (until, scope)` entries.  A [`DenyScope`] is the
//! whole key or, from a command's `revoke_through`, only assertions issued at
//! or before a cutoff.  The map itself is RAM; the relay restores it from the
//! shared store ([`super::CommandReplayGuard`]) at startup and after every
//! lost subscription.  While a restore is pending,
//! [`NipFiDenyMap::is_denied`] fails closed for every key.
//!
//! * **Restore fence**: [`NipFiDenyMap::begin_restore`] opens a new generation
//!   and closes admission; [`NipFiDenyMap::finish_restore`] reopens it only
//!   for the generation that is still current, so a restore overtaken by a
//!   newer one can never reopen admission.
//!
//! ## Invariants
//!
//! * **Merge rule** ([`DenyEntry::merge`]): two active entries keep
//!   `max(until)`, whole-key scope beats a cutoff, and two cutoffs keep the
//!   larger one — an accepted disconnect MUST NOT shorten or narrow an active
//!   deny.  An expired entry contributes nothing. [FI-TRACE-DENY-SET]
//! * **Past-`until` commands**: close sessions but MUST NOT create, shorten or
//!   strengthen an active entry.  With no active entry the expired value is
//!   stored, immediately inactive. [FI-TRACE-DENY-SET]
//! * **Per-issuer capacity cap**: each issuer has a hard ceiling on live entries.
//!   A capacity failure returns `Err(DenySetFull)` without inserting anything —
//!   the spec requires `503` here and neither the jti nor the deny entry is
//!   recorded. [FI-TRACE-DENY-SET]
//! * **Cross-issuer isolation**: capacity of issuer A MUST NOT affect issuer B.
//! * **Cross-pod capacity miss**: `merge_cross_pod_deny` returning `CapacityExceeded`
//!   preserves the existing shard contents; the caller closes the delivered
//!   target's sessions and reports/metrics the outcome.  No issuer-wide denial
//!   is synthesized.  Async propagation loss with issuer re-push is the
//!   sanctioned recovery. [NIP-FI.md:306-336]
//! * **jti reservation** and **deny-entry insertion** are both-or-neither.
//!   [`NipFiDenyMap::reserve`] runs every fallible check and holds a pending
//!   slot against both budgets; [`Reservation::commit`] then cannot fail, and
//!   dropping an uncommitted [`Reservation`] frees the slot.  The command
//!   verifier takes the cross-pod claim between the two. [VerifyCommandJwt step 7]
//! * **Issuer-global scope**: the deny applies across all communities served
//!   under that issuer. [FI-TRACE-DENY-SET]
//! * **Self-eviction**: expired entries and jtis are pruned on write, only when
//!   the shard is at capacity, so the map stays bounded without putting an
//!   O(n) sweep on every write.  Reads compare against `now`, so a lingering
//!   expired entry or jti is never treated as active.

use chrono::{DateTime, Utc};
use dashmap::DashMap;
use nostr::PublicKey;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

// ── Error type ────────────────────────────────────────────────────────────────

/// Returned when the per-issuer deny-set capacity is exhausted.
///
/// The caller MUST respond `503` and MUST NOT record the jti; the same signed
/// command remains replayable (the command identity was not consumed).
/// [VerifyCommandJwt step 7]
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("deny set full for issuer")]
pub struct DenySetFull;

// ── Deny entries ──────────────────────────────────────────────────────────────

/// Which assertions naming a denied key an entry refuses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DenyScope {
    /// Every assertion: a command without `revoke_through`.
    WholeKey,
    /// Assertions whose verified signed `iat` is at or before this
    /// NumericDate: a command's `revoke_through`.
    IssuedThrough(i64),
}

impl DenyScope {
    /// The scope of a command's optional `revoke_through`.
    pub fn from_revoke_through(revoke_through: Option<i64>) -> Self {
        revoke_through.map_or(Self::WholeKey, Self::IssuedThrough)
    }

    /// The `revoke_through` this scope carries, `None` for the whole key.
    pub const fn revoke_through(self) -> Option<i64> {
        match self {
            Self::WholeKey => None,
            Self::IssuedThrough(cutoff) => Some(cutoff),
        }
    }

    /// True when an assertion issued at `issued_at` is on the revoked side.
    /// Compares the full instant, so a fractional `iat` just after C is not
    /// covered.
    pub fn covers(self, issued_at: DateTime<Utc>) -> bool {
        match self {
            Self::WholeKey => true,
            Self::IssuedThrough(cutoff) => match DateTime::from_timestamp(cutoff, 0) {
                Some(cutoff) => issued_at <= cutoff,
                // Beyond the representable range: past every instant, or before it.
                None => cutoff > 0,
            },
        }
    }

    /// The stronger of two scopes: whole-key wins, else the later cutoff.
    pub fn union(self, other: Self) -> Self {
        match (self, other) {
            (Self::IssuedThrough(a), Self::IssuedThrough(b)) => Self::IssuedThrough(a.max(b)),
            _ => Self::WholeKey,
        }
    }
}

/// One `(iss, pubkey)` deny: active while `now < until`, over `scope`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DenyEntry {
    /// End of the deny, exact.
    pub until: DateTime<Utc>,
    /// The assertions it refuses.
    pub scope: DenyScope,
}

impl DenyEntry {
    /// A whole-key deny until `until`.
    pub const fn whole_key(until: DateTime<Utc>) -> Self {
        Self {
            until,
            scope: DenyScope::WholeKey,
        }
    }

    /// True while the entry is in force.
    pub fn is_active(&self, now: DateTime<Utc>) -> bool {
        now < self.until
    }

    /// True when the entry refuses an assertion issued at `issued_at`.
    pub fn denies(&self, issued_at: DateTime<Utc>, now: DateTime<Utc>) -> bool {
        self.is_active(now) && self.scope.covers(issued_at)
    }

    /// `incoming` merged over `existing` at `now`.  Two active entries keep
    /// `max(until)` and the [`DenyScope::union`] of their scopes; an expired
    /// entry contributes nothing, so an expired `incoming` leaves an active
    /// `existing` unchanged and otherwise `incoming` replaces it.
    pub fn merge(existing: Option<Self>, incoming: Self, now: DateTime<Utc>) -> Self {
        match existing {
            Some(existing) if existing.is_active(now) => {
                if !incoming.is_active(now) {
                    return existing;
                }
                Self {
                    until: existing.until.max(incoming.until),
                    scope: existing.scope.union(incoming.scope),
                }
            }
            _ => incoming,
        }
    }
}

/// A bare `until` is a whole-key deny.
impl From<DateTime<Utc>> for DenyEntry {
    fn from(until: DateTime<Utc>) -> Self {
        Self::whole_key(until)
    }
}

// ── Per-issuer shard ──────────────────────────────────────────────────────────

/// One issuer's worth of deny entries and jti deduplication state.
///
/// Reserve and commit each take the shard mutex separately; the pending slot
/// held between them keeps the jti and deny entry both-or-neither.
struct IssuerShard {
    /// Deny entries: hex-encoded pubkey → entry.
    entries: HashMap<String, DenyEntry>,
    /// Reserved jtis: jti string → effective_expiry.  Expired jtis are evicted
    /// when the jti budget is full so the map never grows to replay-corpus size.
    jtis: HashMap<String, DateTime<Utc>>,
    /// Maximum number of deny entries for this issuer.
    capacity: usize,
    /// Maximum number of jti reservations for this issuer.
    /// Bounded separately so an issuer cannot exhaust memory by replaying
    /// distinct jtis faster than they expire, even for already-denied keys.
    /// Set to `capacity * 2` at construction; with each jti capped at
    /// `MAX_JTI_BYTES` this keeps jti memory O(capacity × MAX_JTI_BYTES), with
    /// headroom for in-flight update commands on already-denied keys.
    max_jti_count: usize,
    /// jtis of uncommitted reservations.  Each counts against the jti budget
    /// and is treated as already reserved.
    pending_jtis: HashSet<String>,
    /// Target keys of uncommitted reservations, with their count.  A key not
    /// in `entries` occupies one entry slot however many reservations name it.
    /// Eviction keeps entries for these keys so commit never needs a new slot.
    pending_keys: HashMap<String, usize>,
}

impl IssuerShard {
    fn new(capacity: usize) -> Self {
        Self {
            entries: HashMap::new(),
            jtis: HashMap::new(),
            capacity,
            // JTI resource bound: allow up to 2× capacity JTI reservations.
            // This gives one active command per entry slot plus headroom for
            // one in-flight update command per already-denied key without
            // blocking normal operation.  Still O(capacity) memory.
            max_jti_count: capacity.saturating_mul(2).max(1),
            pending_jtis: HashSet::new(),
            pending_keys: HashMap::new(),
        }
    }

    /// Entry slots in use: live-or-expired entries plus pending new keys.
    fn entry_slots(&self) -> usize {
        let pending_new = self
            .pending_keys
            .keys()
            .filter(|k| !self.entries.contains_key(*k))
            .count();
        self.entries.len() + pending_new
    }

    /// Evict expired entries and jtis.  O(n); called only from
    /// [`Self::full_after_eviction`] so the common write path never stalls
    /// `is_denied` readers behind a sweep.
    ///
    /// State named by a pending reservation is kept: its slot is already
    /// counted, so dropping it would let another reservation take the slot
    /// the commit relies on.
    fn evict_expired(&mut self, now: DateTime<Utc>) {
        let (pending_keys, pending_jtis) = (&self.pending_keys, &self.pending_jtis);
        self.entries
            .retain(|k, entry| entry.is_active(now) || pending_keys.contains_key(k));
        self.jtis
            .retain(|j, exp| *exp > now || pending_jtis.contains(j));
    }

    /// True if `full` holds even after evicting expired state.  The sweep runs
    /// only when `full` already holds.
    fn full_after_eviction(&mut self, now: DateTime<Utc>, full: impl Fn(&Self) -> bool) -> bool {
        if !full(self) {
            return false;
        }
        self.evict_expired(now);
        full(self)
    }

    /// The active entry for `pubkey_hex`, if any.
    fn active(&self, pubkey_hex: &str, now: DateTime<Utc>) -> Option<DenyEntry> {
        self.entries
            .get(pubkey_hex)
            .copied()
            .filter(|entry| entry.is_active(now))
    }

    /// Merge `entry` into the stored entry for `pubkey_hex`.  Returns `true`
    /// when the stored entry changed: new, extended, or widened in scope.
    fn put(&mut self, pubkey_hex: &str, entry: DenyEntry, now: DateTime<Utc>) -> bool {
        let existing = self.entries.get(pubkey_hex).copied();
        let merged = DenyEntry::merge(existing, entry, now);
        self.entries.insert(pubkey_hex.to_owned(), merged);
        existing != Some(merged)
    }

    /// Run every fallible check and hold a pending slot for `(jti, key)`.
    ///
    /// Eviction may run first, but it only drops expired state that no
    /// pending reservation names, which is always safe.
    fn reserve(
        &mut self,
        jti: &str,
        pubkey_hex: &str,
        now: DateTime<Utc>,
    ) -> Result<(), ReserveError> {
        // Replay check: a live or pending jti → AuthorizationDenied.  An
        // expired, not-yet-evicted reservation is treated as absent.
        if self.pending_jtis.contains(jti) || self.jtis.get(jti).is_some_and(|exp| *exp > now) {
            return Err(ReserveError::JtiAlreadyReserved);
        }

        // JTI resource bound: cap jti reservations at max_jti_count so an
        // issuer cannot exhaust memory by sending distinct jtis for already-denied
        // keys faster than they expire.  Uses CapacityExceeded so the caller
        // responds 503 and the command remains replayable (jti not burned).
        // Overwriting an expired reservation of the same jti does not grow the map.
        if !self.jtis.contains_key(jti)
            && self.full_after_eviction(now, |s| {
                s.jtis.len() + s.pending_jtis.len() >= s.max_jti_count
            })
        {
            return Err(ReserveError::CapacityExceeded);
        }

        // Entry capacity: an existing or already-pending key needs no new slot.
        if !self.entries.contains_key(pubkey_hex)
            && !self.pending_keys.contains_key(pubkey_hex)
            && self.full_after_eviction(now, |s| s.entry_slots() >= s.capacity)
        {
            return Err(ReserveError::CapacityExceeded);
        }

        self.pending_jtis.insert(jti.to_owned());
        *self.pending_keys.entry(pubkey_hex.to_owned()).or_default() += 1;
        Ok(())
    }

    /// Drop a pending reservation's hold on its jti and key.
    fn release(&mut self, jti: &str, pubkey_hex: &str) {
        self.pending_jtis.remove(jti);
        if let Some(count) = self.pending_keys.get_mut(pubkey_hex) {
            *count -= 1;
            if *count == 0 {
                self.pending_keys.remove(pubkey_hex);
            }
        }
    }

    /// Turn a pending reservation into the jti reservation plus deny entry.
    /// Infallible: [`Self::reserve`] already holds both slots.
    fn commit(
        &mut self,
        jti: &str,
        jti_effective_expiry: DateTime<Utc>,
        pubkey_hex: &str,
        entry: DenyEntry,
        now: DateTime<Utc>,
    ) {
        self.release(jti, pubkey_hex);
        self.put(pubkey_hex, entry, now);
        self.jtis.insert(jti.to_owned(), jti_effective_expiry);
    }

    /// Insert or [`DenyEntry::merge`] a deny entry.
    ///
    /// Used directly for cross-pod propagation, where replay idempotency is
    /// achieved by the merge rule alone — no jti tracking needed.
    /// Returns `Err(CapacityExceeded)` without mutating the entry map if the
    /// key is new and the shard is full even after eviction.
    fn merge_entry(
        &mut self,
        pubkey_hex: &str,
        entry: DenyEntry,
        source: DenySource,
        now: DateTime<Utc>,
    ) -> Result<bool, CapacityExceeded> {
        if source == DenySource::Stored && !entry.is_active(now) {
            return Ok(false);
        }
        // Overwriting an existing (active or expired) entry never grows the
        // map, and a pending key already holds the slot this entry fills.
        if !self.entries.contains_key(pubkey_hex)
            && !self.pending_keys.contains_key(pubkey_hex)
            && self.full_after_eviction(now, |s| s.entry_slots() >= s.capacity)
        {
            return Err(CapacityExceeded);
        }
        Ok(self.put(pubkey_hex, entry, now))
    }
}

/// A pending slot in one issuer shard for a command's jti and deny entry.
///
/// [`Self::commit`] turns it into the jti reservation plus deny entry;
/// dropping it uncommitted (any error, or a cancelled future) frees the slot.
#[must_use = "dropping a reservation releases it"]
pub(crate) struct Reservation {
    shards: Arc<DashMap<String, Mutex<IssuerShard>>>,
    issuer: String,
    jti: String,
    /// `None` once committed.
    pubkey_hex: Option<String>,
}

impl Reservation {
    /// Record the jti and merge the deny entry.  Cannot fail on capacity.
    pub(crate) fn commit(
        mut self,
        jti_effective_expiry: DateTime<Utc>,
        entry: DenyEntry,
        now: impl FnOnce() -> DateTime<Utc>,
    ) {
        let pubkey_hex = self
            .pubkey_hex
            .take()
            .expect("reservation not yet committed");
        // `now` is read under the lock: an entry that expired while this
        // commit waited must contribute nothing to the merge.
        self.with_shard(|shard| {
            shard.commit(&self.jti, jti_effective_expiry, &pubkey_hex, entry, now())
        });
    }

    /// Shards are never removed, so the reserved shard exists.  A poisoned
    /// lock is entered anyway: `is_denied` already fails closed for it, and
    /// release must not panic in `Drop`.
    fn with_shard(&self, f: impl FnOnce(&mut IssuerShard)) {
        if let Some(shard) = self.shards.get(&self.issuer) {
            f(&mut shard.lock().unwrap_or_else(|e| e.into_inner()));
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if let Some(pubkey_hex) = self.pubkey_hex.take() {
            self.with_shard(|shard| shard.release(&self.jti, &pubkey_hex));
        }
    }
}

/// The shard has no room for a new deny entry, even after eviction.
struct CapacityExceeded;

impl From<CapacityExceeded> for ReserveError {
    fn from(_: CapacityExceeded) -> Self {
        Self::CapacityExceeded
    }
}

/// Reasons an atomic reserve can fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReserveError {
    /// The jti was already reserved — replay attempt.
    JtiAlreadyReserved,
    /// Per-issuer capacity ceiling reached.
    CapacityExceeded,
}

/// The deny-set verdict for one key, from [`NipFiDenyMap::deny_status`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DenyStatus {
    /// No active entry: admit.
    Allowed,
    /// An active entry (or a poisoned shard): refuse as revoked.
    Denied,
    /// A restore is pending, so the deny set is unknown: refuse as
    /// authorization unavailable.
    Unavailable,
}

/// Whether a deny came from a live command or a snapshot of active entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DenySource {
    /// A delivered command still closes its target after expiry.
    Live,
    /// A stored row only applies while active.
    Stored,
}

/// Outcome of a cross-pod deny merge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrossPodMergeResult {
    /// Entry was inserted or its `until` extended.
    Merged,
    /// The map already covered the entry or the stored row expired.
    Unchanged,
    /// Issuer is not locally configured; message rejected.
    UnknownIssuer,
    /// Per-issuer capacity ceiling reached; the missed entry was not recorded.
    /// The caller should close any sessions matching the delivered target despite
    /// the capacity miss, and report/metric the outcome.
    CapacityExceeded,
    /// Shard mutex is poisoned; issuer is fail-closed.
    ShardPoisoned,
}

// ── Public map ────────────────────────────────────────────────────────────────

/// Relay-wide in-memory NIP-FI deny set.
///
/// One `Arc<NipFiDenyMap>` is held in `AppState`; the HTTP disconnect endpoint
/// and the WS admission check share it.
///
/// The deny-check interface is intentionally transport-agnostic — S5 (HTTP
/// enforcement) calls `is_denied` from HTTP admission without any WS coupling.
#[derive(Clone)]
pub struct NipFiDenyMap {
    /// Per-issuer shards.  Each shard owns its own Mutex so cross-issuer
    /// capacity exhaustion is impossible to cause cross-issuer denial.
    shards: Arc<DashMap<String, Mutex<IssuerShard>>>,
    /// Default per-issuer capacity, used when no issuer-specific override exists.
    default_capacity: usize,
    /// Current restore generation and the latest generation restored.
    /// Admission is open only while they are equal.
    restore: Arc<(AtomicU64, AtomicU64)>,
}

/// A per-issuer capacity override supplied at construction time.
#[derive(Debug, Clone)]
pub struct IssuerCapacity {
    /// The exact issuer URI this capacity applies to.
    pub issuer: String,
    /// Maximum number of live deny entries for this issuer.
    pub capacity: usize,
}

impl NipFiDenyMap {
    /// Construct a new deny map.
    ///
    /// `default_capacity` is the per-issuer entry ceiling used for any issuer
    /// not listed in `issuer_capacities`.  Must be > 0.
    ///
    /// A zero capacity would make every command a 503; callers must validate
    /// before construction.
    pub fn new(default_capacity: usize, issuer_capacities: Vec<IssuerCapacity>) -> Self {
        let shards: DashMap<String, Mutex<IssuerShard>> = DashMap::new();
        for ic in issuer_capacities {
            shards.insert(ic.issuer, Mutex::new(IssuerShard::new(ic.capacity)));
        }
        Self {
            shards: Arc::new(shards),
            default_capacity,
            restore: Arc::default(),
        }
    }

    /// Open a new restore generation and close admission until
    /// [`Self::finish_restore`] is called with it.
    pub fn begin_restore(&self) -> u64 {
        self.restore.0.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Reopen admission if `generation` is still the current one.
    pub fn finish_restore(&self, generation: u64) -> bool {
        let current = self.restore.0.load(Ordering::SeqCst);
        if current != generation {
            return false;
        }
        self.restore.1.fetch_max(generation, Ordering::SeqCst);
        // A newer generation may have begun meanwhile; it compares unequal.
        true
    }

    /// True once the current restore generation has completed.
    pub fn is_restored(&self) -> bool {
        self.restore.1.load(Ordering::SeqCst) == self.restore.0.load(Ordering::SeqCst)
    }

    /// The issuers this map holds shards for (every configured issuer).
    pub fn issuers(&self) -> Vec<String> {
        self.shards.iter().map(|s| s.key().clone()).collect()
    }

    /// Returns `true` when `(iss, pubkey)` has an active deny entry at `now`,
    /// whatever its scope.
    ///
    /// Used by S4 (WS admission step 6) and S5 (HTTP admission step 5).
    /// [FI-TRACE-DENY-SET]
    ///
    /// Fails **closed**: a poisoned shard lock returns `true` (deny) so that a
    /// damaged shard cannot silently admit a denied pubkey.
    ///
    /// Also fails closed (returns `true` for every key) while a restore is
    /// pending.
    pub fn is_denied(&self, issuer: &str, pubkey: &PublicKey, now: DateTime<Utc>) -> bool {
        self.denies(issuer, pubkey, DateTime::<Utc>::MIN_UTC, now)
    }

    /// Returns `true` when an active entry for `(iss, pubkey)` covers an
    /// assertion with verified signed `iat` `issued_at`, or while a restore
    /// is pending.  Fails closed on a poisoned shard.
    pub fn denies(
        &self,
        issuer: &str,
        pubkey: &PublicKey,
        issued_at: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> bool {
        self.deny_status(issuer, pubkey, issued_at, now) != DenyStatus::Allowed
    }

    /// The deny-set verdict for an assertion naming `(iss, pubkey)` with
    /// verified signed `iat` `issued_at`, read once:
    /// [`DenyStatus::Unavailable`] while a restore is pending, else
    /// [`DenyStatus::Denied`] for an active entry covering it or a poisoned
    /// shard (fail closed), else [`DenyStatus::Allowed`].  [FI-TRACE-DENY-SET]
    pub fn deny_status(
        &self,
        issuer: &str,
        pubkey: &PublicKey,
        issued_at: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> DenyStatus {
        if !self.is_restored() {
            return DenyStatus::Unavailable;
        }
        let denied = match self.shards.get(issuer) {
            Some(shard) => shard
                .lock()
                .map(|guard| {
                    guard
                        .active(&pubkey.to_hex(), now)
                        .is_some_and(|entry| entry.scope.covers(issued_at))
                })
                .unwrap_or(true), // poisoned shard → fail closed (deny)
            None => false,
        };
        if denied {
            DenyStatus::Denied
        } else {
            DenyStatus::Allowed
        }
    }

    /// Hold a pending slot for `(iss, jti)` and the deny entry for `pubkey`.
    ///
    /// * `Ok(reservation)` — both budgets hold a slot until the reservation is
    ///   committed or dropped.
    /// * `Err(ReserveError::JtiAlreadyReserved)` — replay (live or pending
    ///   jti); map is unchanged, caller responds `AuthorizationDenied`.
    /// * `Err(ReserveError::CapacityExceeded)` — full or poisoned; map is
    ///   unchanged, caller responds `503 deny set full`.
    ///
    /// [VerifyCommandJwt step 7]
    pub(crate) fn reserve(
        &self,
        issuer: &str,
        jti: &str,
        pubkey: &PublicKey,
        now: DateTime<Utc>,
    ) -> Result<Reservation, ReserveError> {
        let pubkey_hex = pubkey.to_hex();
        let shard = self
            .shards
            .entry(issuer.to_owned())
            .or_insert_with(|| Mutex::new(IssuerShard::new(self.default_capacity)));
        shard
            .lock()
            .map_err(|_| ReserveError::CapacityExceeded)? // poisoned = fail closed
            .reserve(jti, &pubkey_hex, now)?;
        Ok(Reservation {
            shards: Arc::clone(&self.shards),
            issuer: issuer.to_owned(),
            jti: jti.to_owned(),
            pubkey_hex: Some(pubkey_hex),
        })
    }

    /// The scope a close scan for `(iss, pubkey)` applies after a command of
    /// scope `command`: its union with any active stored entry, so a stronger
    /// merged deny also closes.  A poisoned shard closes the whole key.
    pub fn close_scope(
        &self,
        issuer: &str,
        pubkey: &PublicKey,
        command: DenyScope,
        now: DateTime<Utc>,
    ) -> DenyScope {
        let stored = match self.shards.get(issuer) {
            Some(shard) => match shard.lock() {
                Ok(guard) => guard.active(&pubkey.to_hex(), now).map(|entry| entry.scope),
                Err(_) => Some(DenyScope::WholeKey),
            },
            None => None,
        };
        stored.map_or(command, |stored| stored.union(command))
    }

    /// Reserve and immediately commit, for tests of the local map alone.
    #[cfg(test)]
    pub(crate) fn atomic_reserve_and_insert(
        &self,
        issuer: &str,
        jti: &str,
        jti_effective_expiry: DateTime<Utc>,
        pubkey: &PublicKey,
        until: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<(), ReserveError> {
        self.reserve(issuer, jti, pubkey, now)?.commit(
            jti_effective_expiry,
            DenyEntry::whole_key(until),
            || now,
        );
        Ok(())
    }

    /// Merge a cross-pod deny entry (e.g. from Redis propagation).
    ///
    /// Idempotent: repeated delivery of the same `(issuer, pubkey, entry)` is
    /// a no-op under the [`DenyEntry::merge`] rule.  No synthetic jti is
    /// allocated — replay idempotency is structural, not tracked.
    ///
    /// Only merges into **locally-configured** issuer shards.  An unknown
    /// issuer returns [`CrossPodMergeResult::UnknownIssuer`] so the consumer
    /// can reject without allocating state.
    ///
    /// On capacity exhaustion, returns [`CrossPodMergeResult::CapacityExceeded`]
    /// without altering the shard.  The caller is responsible for closing the
    /// delivered target's sessions and reporting/metricing the outcome; no
    /// issuer-wide denial is synthesized.  [NIP-FI.md:306-336]
    pub fn merge_cross_pod_deny(
        &self,
        issuer: &str,
        pubkey: &PublicKey,
        entry: impl Into<DenyEntry>,
        now: impl FnOnce() -> DateTime<Utc>,
    ) -> CrossPodMergeResult {
        self.merge_deny(issuer, pubkey, entry.into(), DenySource::Live, now)
    }

    /// Merge a live command or a stored deny, judging activity under the
    /// issuer lock before a stored row can consume a slot or trigger a close.
    pub fn merge_deny(
        &self,
        issuer: &str,
        pubkey: &PublicKey,
        entry: DenyEntry,
        source: DenySource,
        now: impl FnOnce() -> DateTime<Utc>,
    ) -> CrossPodMergeResult {
        let pubkey_hex = pubkey.to_hex();
        // Only operate on pre-configured shards — never allocate for unknown issuers.
        match self.shards.get(issuer) {
            None => CrossPodMergeResult::UnknownIssuer,
            Some(shard) => match shard.lock() {
                Err(_) => {
                    // Shard is poisoned — we cannot obtain the lock.  A poisoned
                    // mutex already causes `is_denied` to return `true` (the
                    // `unwrap_or(true)` path), so the issuer is implicitly
                    // fail-closed without any explicit write.
                    CrossPodMergeResult::ShardPoisoned
                }
                Ok(mut guard) => match guard.merge_entry(&pubkey_hex, entry, source, now()) {
                    Ok(true) => CrossPodMergeResult::Merged,
                    Ok(false) => CrossPodMergeResult::Unchanged,
                    Err(CapacityExceeded) => {
                        // Cannot record the deny entry — return the outcome so
                        // the caller can close the delivered target's sessions
                        // and report/metric the capacity miss.  No issuer-wide
                        // denial is synthesized; active entries are preserved.
                        // [NIP-FI.md:306-336]
                        CrossPodMergeResult::CapacityExceeded
                    }
                },
            },
        }
    }

    /// Hex encoding of `pubkey`, for downstream logging and wire use.
    pub fn pubkey_hex(pubkey: &PublicKey) -> String {
        pubkey.to_hex()
    }

    /// Poisons `iss`'s shard mutex so tests outside this crate can drive the
    /// fail-closed `ShardPoisoned` paths.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn poison_shard_for_test(&self, iss: &str) {
        let shards = Arc::clone(&self.shards);
        let iss = iss.to_owned();
        let _ = std::thread::spawn(move || {
            let shard = shards.get(&iss).expect("shard must exist");
            let _guard = shard.lock();
            panic!("intentional shard poison (test)");
        })
        .join();
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, Utc};
    use nostr::Keys;

    fn key() -> PublicKey {
        Keys::generate().public_key()
    }

    fn map() -> NipFiDenyMap {
        NipFiDenyMap::new(100, vec![])
    }

    #[test]
    fn pending_restore_denies_every_key_until_its_generation_finishes() {
        let m = map();
        let key = Keys::generate().public_key();
        assert!(!m.is_denied("iss", &key, Utc::now()), "a new map is open");

        let first = m.begin_restore();
        assert!(
            m.is_denied("iss", &key, Utc::now()),
            "closed while restoring"
        );
        assert_eq!(
            m.deny_status("iss", &key, DateTime::<Utc>::MIN_UTC, Utc::now()),
            DenyStatus::Unavailable,
            "closed as unavailable, not revoked"
        );
        // A reconnect opens a newer generation before the first finishes.
        let second = m.begin_restore();
        assert!(!m.finish_restore(first), "a stale restore must not reopen");
        assert!(m.is_denied("iss", &key, Utc::now()));
        assert!(m.finish_restore(second));
        assert!(!m.is_denied("iss", &key, Utc::now()));
        // Clones share the fence.
        let clone = m.clone();
        m.begin_restore();
        assert!(clone.is_denied("iss", &key, Utc::now()));
    }

    fn iss() -> &'static str {
        "https://issuer.example.com"
    }

    // ── FI-TRACE-DENY-SET: basic admit/deny ──────────────────────────────────

    #[test]
    fn not_denied_when_no_entry() {
        let m = map();
        assert!(
            !m.is_denied(iss(), &key(), Utc::now()),
            "no entry → admitted"
        );
    }

    #[test]
    fn denied_when_active_entry() {
        let m = map();
        let k = key();
        let until = Utc::now() + Duration::seconds(300);
        m.atomic_reserve_and_insert(iss(), "jti-1", until, &k, until, Utc::now())
            .expect("first insert");
        assert!(m.is_denied(iss(), &k, Utc::now()), "active entry → denied");
    }

    #[test]
    fn admitted_after_until_expires() {
        let m = map();
        let k = key();
        let until = Utc::now() - Duration::seconds(1); // already expired
        m.atomic_reserve_and_insert(iss(), "jti-exp", until, &k, until, Utc::now())
            .expect("insert with past-until");
        // is_denied with `now` past `until` → not denied
        assert!(
            !m.is_denied(iss(), &k, Utc::now()),
            "expired entry → admitted"
        );
    }

    // ── FI-TRACE-DENY-SET: merge rule ────────────────────────────────────────

    #[test]
    fn merge_rule_longer_command_wins() {
        let m = map();
        let k = key();
        let now = Utc::now();
        let longer = now + Duration::seconds(600);
        let shorter = now + Duration::seconds(300);

        // Insert longer first.
        m.atomic_reserve_and_insert(iss(), "jti-A", longer, &k, longer, now)
            .expect("insert longer");
        // Insert shorter — must not shorten.
        m.atomic_reserve_and_insert(iss(), "jti-B", shorter, &k, shorter, now)
            .expect("insert shorter");

        // Check just before shorter would expire (still in longer window).
        let check_time = now + Duration::seconds(400);
        assert!(
            m.is_denied(iss(), &k, check_time),
            "merge rule: longer deny survives shorter command"
        );
    }

    #[test]
    fn merge_rule_longer_command_second_wins() {
        let m = map();
        let k = key();
        let now = Utc::now();
        let shorter = now + Duration::seconds(300);
        let longer = now + Duration::seconds(600);

        // Insert shorter first, then longer.
        m.atomic_reserve_and_insert(iss(), "jti-A", shorter, &k, shorter, now)
            .expect("insert shorter");
        m.atomic_reserve_and_insert(iss(), "jti-B", longer, &k, longer, now)
            .expect("insert longer");

        let check_time = now + Duration::seconds(400);
        assert!(
            m.is_denied(iss(), &k, check_time),
            "delivery order does not matter — longer wins regardless"
        );
    }

    #[test]
    fn past_until_command_over_active_entry_leaves_active_unchanged() {
        let m = map();
        let k = key();
        let now = Utc::now();
        let active_until = now + Duration::seconds(600);
        let past_until = now - Duration::seconds(60);

        // Active entry first.
        m.atomic_reserve_and_insert(iss(), "jti-A", active_until, &k, active_until, now)
            .expect("insert active");

        // Past-until command: max(active_until, past_until) = active_until.
        m.atomic_reserve_and_insert(iss(), "jti-B", past_until, &k, past_until, now)
            .expect("past-until insert");

        // Active entry unchanged.
        let check_time = now + Duration::seconds(400);
        assert!(
            m.is_denied(iss(), &k, check_time),
            "past-until command must not shorten active deny"
        );
    }

    #[test]
    fn past_until_command_absent_entry_inserts_expired() {
        let m = map();
        let k = key();
        let now = Utc::now();
        let past_until = now - Duration::seconds(60);

        // Past-until, no existing entry → insert with expired value → immediately inactive.
        m.atomic_reserve_and_insert(iss(), "jti-A", past_until, &k, past_until, now)
            .expect("past-until on absent entry");

        // Not denied (entry is immediately expired).
        assert!(
            !m.is_denied(iss(), &k, now),
            "past-until with no prior entry creates no future denial"
        );
    }

    // ── Replay prevention ────────────────────────────────────────────────────

    #[test]
    fn jti_replay_is_rejected() {
        let m = map();
        let k = key();
        let until = Utc::now() + Duration::seconds(300);

        m.atomic_reserve_and_insert(iss(), "jti-same", until, &k, until, Utc::now())
            .expect("first use");
        let result = m.atomic_reserve_and_insert(iss(), "jti-same", until, &k, until, Utc::now());
        assert_eq!(
            result,
            Err(ReserveError::JtiAlreadyReserved),
            "replayed jti must be rejected"
        );
    }

    // ── Capacity ─────────────────────────────────────────────────────────────

    #[test]
    fn jti_resource_bound_limits_replay_state_for_already_denied_keys() {
        // max_jti_count = capacity * 2 = 4 (for capacity=2).
        // Fill all 4 JTI slots across 2 keys, then verify a fifth jti is rejected.
        // This proves the bound is enforced even though entry capacity is not
        // exhausted (only 2 entries for 2 keys, entry capacity is 2 — no new
        // entries would be inserted).
        //
        // Mutation anchor: removing the JTI resource-bound check would let
        // the jtis map grow without limit even though no new deny entries are
        // added (because the update path bypasses the entry-capacity check).
        let m = NipFiDenyMap::new(
            2,
            vec![IssuerCapacity {
                issuer: iss().to_owned(),
                capacity: 2,
            }],
        );
        let now = Utc::now();
        let until = now + Duration::seconds(300);
        let k1 = key();
        let k2 = key();

        // 4 commands across 2 keys: fills all 4 JTI slots (2 per key, 2*2=4).
        m.atomic_reserve_and_insert(iss(), "jti-k1-a", until, &k1, until, now)
            .expect("k1 first command");
        m.atomic_reserve_and_insert(
            iss(),
            "jti-k1-b",
            until + Duration::seconds(1),
            &k1,
            until + Duration::seconds(1),
            now,
        )
        .expect("k1 second command (update, within jti bound)");
        m.atomic_reserve_and_insert(iss(), "jti-k2-a", until, &k2, until, now)
            .expect("k2 first command");
        m.atomic_reserve_and_insert(
            iss(),
            "jti-k2-b",
            until + Duration::seconds(1),
            &k2,
            until + Duration::seconds(1),
            now,
        )
        .expect("k2 second command (update, within jti bound)");

        // 5th JTI: max_jti_count=4 exhausted → CapacityExceeded.
        let result = m.atomic_reserve_and_insert(
            iss(),
            "jti-k1-c",
            until + Duration::seconds(2),
            &k1,
            until + Duration::seconds(2),
            now,
        );
        assert_eq!(
            result,
            Err(ReserveError::CapacityExceeded),
            "jti resource bound must reject the fifth jti (max_jti_count=4 exhausted)"
        );
    }

    #[test]
    fn capacity_exceeded_returns_error_without_inserting() {
        // Capacity = 2, three distinct pubkeys.
        let m = NipFiDenyMap::new(2, vec![]);
        let now = Utc::now();
        let until = now + Duration::seconds(300);

        let k1 = key();
        let k2 = key();
        let k3 = key();

        m.atomic_reserve_and_insert(iss(), "jti-1", until, &k1, until, now)
            .expect("k1");
        m.atomic_reserve_and_insert(iss(), "jti-2", until, &k2, until, now)
            .expect("k2");
        let result = m.atomic_reserve_and_insert(iss(), "jti-3", until, &k3, until, now);
        assert_eq!(
            result,
            Err(ReserveError::CapacityExceeded),
            "third distinct key must be rejected when cap=2"
        );
        // k3 is NOT denied (entry was not inserted).
        assert!(!m.is_denied(iss(), &k3, now), "k3 must not be denied");
    }

    #[test]
    fn update_to_existing_key_does_not_count_against_entry_capacity() {
        // capacity=2: two entry slots, but only one is used.
        // An update to the existing key uses the second JTI slot but does NOT
        // add a second entry — verifies the entry-capacity check allows updates.
        // (JTI capacity is a separate bound: capacity=2 gives max_jti_count=2,
        // so the second JTI fits without hitting the JTI resource bound either.)
        let m = NipFiDenyMap::new(2, vec![]);
        let now = Utc::now();
        let k = key();
        let until_a = now + Duration::seconds(300);
        let until_b = now + Duration::seconds(600);

        m.atomic_reserve_and_insert(iss(), "jti-a", until_a, &k, until_a, now)
            .expect("first insert");
        // Same key, longer until — entry count stays at 1 (update), jti count goes to 2.
        m.atomic_reserve_and_insert(iss(), "jti-b", until_b, &k, until_b, now)
            .expect("update same key must succeed: only one entry used, entry-capacity is 2");

        assert!(
            m.is_denied(iss(), &k, now + Duration::seconds(400)),
            "updated entry is active"
        );
    }

    #[test]
    fn cross_issuer_capacity_is_independent() {
        let iss_a = "https://a.example.com";
        let iss_b = "https://b.example.com";
        // issuer A has capacity 1
        let m = NipFiDenyMap::new(
            100,
            vec![IssuerCapacity {
                issuer: iss_a.to_owned(),
                capacity: 1,
            }],
        );

        let now = Utc::now();
        let until = now + Duration::seconds(300);
        let k1 = key();
        let k2 = key();
        let k3 = key();

        // Fill issuer A.
        m.atomic_reserve_and_insert(iss_a, "jti-a1", until, &k1, until, now)
            .expect("iss_a k1");
        // Issuer B is at default capacity (100) → must accept.
        m.atomic_reserve_and_insert(iss_b, "jti-b1", until, &k2, until, now)
            .expect("iss_b k2 must succeed independent of iss_a capacity");
        // Issuer A is at capacity 1 → must reject.
        let result = m.atomic_reserve_and_insert(iss_a, "jti-a2", until, &k3, until, now);
        assert_eq!(
            result,
            Err(ReserveError::CapacityExceeded),
            "iss_a capacity exhaustion must not affect iss_b, and vice versa"
        );
    }

    // ── Poison-path: is_denied must fail closed ───────────────────────────────

    #[test]
    fn poisoned_shard_is_denied_fails_closed() {
        let iss = "https://poison.example.com";
        // Construct the map with a pre-registered shard for this issuer.
        let m = std::sync::Arc::new(NipFiDenyMap::new(
            10,
            vec![IssuerCapacity {
                issuer: iss.to_owned(),
                capacity: 10,
            }],
        ));
        let m_clone = std::sync::Arc::clone(&m);
        let k = key();

        // Poison the real IssuerShard by spawning a thread that acquires the
        // shard Mutex (which wraps a real IssuerShard) and then panics.
        // A thread panic while holding a Mutex guard poisons the mutex.
        let _ = std::thread::spawn(move || {
            let shard_ref = m_clone.shards.get(iss).expect("shard must exist");
            let _guard = shard_ref.lock().expect("lock acquired");
            panic!("intentional poison");
        })
        .join(); // Err(_) expected — that's the proof the thread panicked.

        // The shard is now poisoned.  is_denied must return true (fail closed).
        // Mutation anchor: reverting unwrap_or(true) → unwrap_or(false) makes
        // this assertion fail — that is the defect Thufir identified in pass 1.
        assert!(
            m.is_denied(iss, &k, Utc::now()),
            "poisoned shard must return true from is_denied (fail closed)"
        );

        // Confirm the normal path still works on a clean map.
        let clean = std::sync::Arc::new(NipFiDenyMap::new(
            10,
            vec![IssuerCapacity {
                issuer: iss.to_owned(),
                capacity: 10,
            }],
        ));
        let k2 = key();
        let until2 = Utc::now() + Duration::seconds(300);
        clean
            .atomic_reserve_and_insert(iss, "jti-clean", until2, &k2, until2, Utc::now())
            .expect("insert on clean map");
        assert!(
            clean.is_denied(iss, &k2, Utc::now()),
            "active entry on clean map must return true"
        );
    }

    // ── remote_merge: idempotent cross-pod semantics ─────────────────────────

    #[test]
    fn remote_merge_shorter_after_longer_does_not_shorten() {
        // Map with iss() pre-registered so merge_cross_pod_deny can operate on it.
        let m = NipFiDenyMap::new(
            100,
            vec![IssuerCapacity {
                issuer: iss().to_owned(),
                capacity: 100,
            }],
        );
        let k = key();
        let now = Utc::now();
        let longer = now + Duration::seconds(600);
        let shorter = now + Duration::seconds(300);

        // First merge: longer.
        assert_eq!(
            m.merge_cross_pod_deny(iss(), &k, longer, || now),
            CrossPodMergeResult::Merged
        );
        // Second merge: shorter — must not shorten.
        assert_eq!(
            m.merge_cross_pod_deny(iss(), &k, shorter, || now),
            CrossPodMergeResult::Unchanged
        );
        // At 400s: still denied (longer wins).
        assert!(
            m.is_denied(iss(), &k, now + Duration::seconds(400)),
            "shorter-after-longer remote merge must not shorten the deny"
        );
    }

    #[test]
    fn remote_merge_replay_is_idempotent() {
        // Map with iss() pre-registered so merge_cross_pod_deny can operate on it.
        let m = NipFiDenyMap::new(
            100,
            vec![IssuerCapacity {
                issuer: iss().to_owned(),
                capacity: 100,
            }],
        );
        let k = key();
        let now = Utc::now();
        let until = now + Duration::seconds(300);

        // Deliver twice.
        assert_eq!(
            m.merge_cross_pod_deny(iss(), &k, until, || now),
            CrossPodMergeResult::Merged
        );
        assert_eq!(
            m.merge_cross_pod_deny(iss(), &k, until, || now),
            CrossPodMergeResult::Unchanged
        );
        // Still denied at 200s (no spurious second-insert count growth).
        assert!(
            m.is_denied(iss(), &k, now + Duration::seconds(200)),
            "replay must be idempotent"
        );
    }

    #[test]
    fn remote_merge_unknown_issuer_rejected() {
        let m = map(); // default issuer is "https://issuer.example.com", not "unknown"
        let k = key();
        let until = Utc::now() + Duration::seconds(300);
        assert_eq!(
            m.merge_cross_pod_deny("https://unknown.example.com", &k, until, Utc::now),
            CrossPodMergeResult::UnknownIssuer,
            "unknown issuer must be rejected without allocating state"
        );
        // No shard was created for the unknown issuer.
        assert!(
            m.shards.get("https://unknown.example.com").is_none(),
            "no shard must be allocated for unknown issuer"
        );
    }

    // ── remote_merge: capacity oracle (two-pod divergent model) ──────────────
    //
    // Verifies that ordinary remote capacity exhaustion leaves active entries
    // intact, returns the capacity outcome, and does NOT synthesize issuer-wide
    // denial or unrelated-key denial.  Uses two capacity-1 maps modeling
    // divergent pods with the same issuer.
    //
    // Mandatory reds:
    //  (a) guard/evict the active entry on capacity → original k1 entry gone;
    //      entry-retention assertion fails
    //  (b) synthesize issuer-wide denial (set blocked) → missed-target and
    //      unrelated-key is_denied assertions fail
    //  (c) admit at exact equality (use <= instead of <) → equality assertion fails

    #[test]
    fn remote_merge_of_pending_key_uses_its_reserved_slot() {
        // Another pod wins the shared claim for k while this pod's reservation
        // for k is pending; the propagated deny must land and survive the
        // local reservation being dropped, without exceeding capacity.
        let now = Utc::now();
        let until = now + Duration::seconds(300);
        let (k, other) = (key(), key());
        let m = NipFiDenyMap::new(
            1,
            vec![IssuerCapacity {
                issuer: iss().to_owned(),
                capacity: 1,
            }],
        );
        let pending = m.reserve(iss(), "jti-local", &k, now).expect("slot free");

        assert_eq!(
            m.merge_cross_pod_deny(iss(), &k, until, || now),
            CrossPodMergeResult::Merged
        );
        drop(pending);

        assert!(m.is_denied(iss(), &k, now), "the remote deny must survive");
        assert_eq!(
            m.merge_cross_pod_deny(iss(), &other, until, || now),
            CrossPodMergeResult::CapacityExceeded,
            "k still holds the only slot"
        );
    }

    #[test]
    fn commit_after_remote_merge_of_pending_key_max_merges_into_one_entry() {
        let now = Utc::now();
        let (remote_until, local_until) =
            (now + Duration::seconds(600), now + Duration::seconds(300));
        let (k, other) = (key(), key());
        let m = NipFiDenyMap::new(
            1,
            vec![IssuerCapacity {
                issuer: iss().to_owned(),
                capacity: 1,
            }],
        );
        let pending = m.reserve(iss(), "jti-local", &k, now).expect("slot free");
        assert_eq!(
            m.merge_cross_pod_deny(iss(), &k, remote_until, || now),
            CrossPodMergeResult::Merged
        );
        pending.commit(local_until, DenyEntry::whole_key(local_until), || now);

        assert!(
            m.is_denied(iss(), &k, local_until + Duration::seconds(1)),
            "the later until wins"
        );
        assert!(!m.is_denied(iss(), &k, remote_until));
        assert_eq!(
            m.merge_cross_pod_deny(iss(), &other, remote_until, || now),
            CrossPodMergeResult::CapacityExceeded,
            "still one entry"
        );
    }

    #[test]
    fn remote_merge_capacity_exceeded_preserves_active_entry_and_does_not_deny_missed_or_unrelated()
    {
        // Two capacity-1 maps modeling divergent pods (pod A, pod B).
        // Pod A locally contains target k_a; pod B locally contains target k_b.
        // Both have the same finite TTL.
        let now = Utc::now();
        let until = now + Duration::seconds(300);
        let k_a = key();
        let k_b = key();
        let k_unrelated = key();

        let make_map = |local_key: &PublicKey| {
            let m = NipFiDenyMap::new(
                1,
                vec![IssuerCapacity {
                    issuer: iss().to_owned(),
                    capacity: 1,
                }],
            );
            // Pre-fill with the local target.
            m.atomic_reserve_and_insert(iss(), "jti-local", until, local_key, until, now)
                .expect("local pre-fill must succeed");
            m
        };

        // Pod A map: has k_a, receives k_b cross-pod.
        let map_a = make_map(&k_a);
        let result_a = map_a.merge_cross_pod_deny(iss(), &k_b, until, || now);
        assert_eq!(
            result_a,
            CrossPodMergeResult::CapacityExceeded,
            "cross-delivery of k_b to pod A (capacity=1, already holds k_a) must return CapacityExceeded"
        );
        // Pod A still has its original k_a entry — capacity miss must not evict.
        assert!(
            map_a.is_denied(iss(), &k_a, now),
            "pod A must still deny k_a after capacity miss"
        );
        // Pod A must NOT deny the missed k_b via issuer-wide block.
        assert!(
            !map_a.is_denied(iss(), &k_b, now),
            "pod A must NOT deny missed target k_b — no issuer-wide denial on capacity miss"
        );
        // Pod A must NOT deny an unrelated key.
        assert!(
            !map_a.is_denied(iss(), &k_unrelated, now),
            "pod A must NOT deny unrelated key after capacity miss"
        );

        // Pod B map: has k_b, receives k_a cross-pod.
        let map_b = make_map(&k_b);
        let result_b = map_b.merge_cross_pod_deny(iss(), &k_a, until, || now);
        assert_eq!(
            result_b,
            CrossPodMergeResult::CapacityExceeded,
            "cross-delivery of k_a to pod B (capacity=1, already holds k_b) must return CapacityExceeded"
        );
        assert!(
            map_b.is_denied(iss(), &k_b, now),
            "pod B must still deny k_b after capacity miss"
        );
        assert!(
            !map_b.is_denied(iss(), &k_a, now),
            "pod B must NOT deny missed target k_a"
        );

        // At exact equality with the TTL both entries are admitted (now < until fails).
        assert!(
            !map_a.is_denied(iss(), &k_a, until),
            "k_a must be admitted at exact equality with TTL"
        );
        assert!(
            !map_b.is_denied(iss(), &k_b, until),
            "k_b must be admitted at exact equality with TTL"
        );

        // Delayed already-expired remote entry: may return capacity outcome but
        // must not alter the live entry or deny the expired target / unrelated key.
        let expired_until = now - Duration::seconds(1);
        let map_c = make_map(&k_a); // pre-filled with k_a active
        let result_c = map_c.merge_cross_pod_deny(iss(), &k_b, expired_until, || now);
        // Expired remote entry is treated as a new (already-expired) entry; since
        // the shard is at capacity merge_cross_pod_deny returns CapacityExceeded.
        // The live k_a entry must remain; k_b and k_unrelated must not be denied.
        assert!(
            map_c.is_denied(iss(), &k_a, now),
            "live k_a must survive a capacity-miss with expired remote target"
        );
        assert!(
            !map_c.is_denied(iss(), &k_b, now),
            "expired k_b must not be map-denied after capacity miss"
        );
        assert!(
            !map_c.is_denied(iss(), &k_unrelated, now),
            "unrelated key must not be denied after capacity miss with expired remote"
        );
        // Confirm the result is CapacityExceeded (expired entry still counts as
        // new against a full shard — it has no active existing entry).
        assert_eq!(
            result_c,
            CrossPodMergeResult::CapacityExceeded,
            "expired remote against full shard must return CapacityExceeded"
        );
    }

    #[test]
    fn remote_merge_poisoned_shard_returns_shard_poisoned() {
        let iss = "https://poison-remote.example.com";
        let m = std::sync::Arc::new(NipFiDenyMap::new(
            10,
            vec![IssuerCapacity {
                issuer: iss.to_owned(),
                capacity: 10,
            }],
        ));
        let m_clone = std::sync::Arc::clone(&m);
        let k = key();
        let until = Utc::now() + Duration::seconds(300);

        // Poison the shard.
        let _ = std::thread::spawn(move || {
            let shard_ref = m_clone.shards.get(iss).expect("shard must exist");
            let _guard = shard_ref.lock().expect("lock acquired");
            panic!("intentional poison for remote_merge test");
        })
        .join();

        assert_eq!(
            m.merge_cross_pod_deny(iss, &k, until, Utc::now),
            CrossPodMergeResult::ShardPoisoned,
            "poisoned shard must return ShardPoisoned"
        );
    }

    // ── Blocker 2: JTI replay-bound boundary tests ────────────────────────────

    #[test]
    fn concurrent_same_issuer_reservations_do_not_exceed_jti_budget() {
        use std::sync::Barrier;

        // capacity=2 → JTI ceiling = 4.  One pre-denied target key so the
        // deny-entry capacity cannot become the limiting factor.
        let m = Arc::new(NipFiDenyMap::new(
            2,
            vec![IssuerCapacity {
                issuer: iss().to_owned(),
                capacity: 2,
            }],
        ));
        let now = Utc::now();
        let until = now + Duration::seconds(300);

        // Pre-deny one key so all subsequent threads are updates (bypass entry cap).
        let pre_key = key();
        m.atomic_reserve_and_insert(iss(), "jti-pre", until, &pre_key, until, now)
            .expect("pre-insert");

        let n_threads: usize = 8;
        let barrier = Arc::new(Barrier::new(n_threads));
        let mut handles = Vec::with_capacity(n_threads);

        for i in 0..n_threads {
            let m_clone = Arc::clone(&m);
            let b = Arc::clone(&barrier);
            let k_clone = pre_key;
            let jti = format!("concurrent-jti-{i}");
            handles.push(std::thread::spawn(move || {
                b.wait(); // release all threads simultaneously
                m_clone.atomic_reserve_and_insert(iss(), &jti, until, &k_clone, until, now)
            }));
        }

        let results: Vec<_> = handles
            .into_iter()
            .map(|h| h.join().expect("thread must not panic"))
            .collect();

        let successes = results.iter().filter(|r| r.is_ok()).count();
        let capacity_exceeded = results
            .iter()
            .filter(|r| matches!(r, Err(ReserveError::CapacityExceeded)))
            .count();

        // The pre-insert consumes 1 JTI slot; ceiling is 4; so exactly 3 of the
        // concurrent threads succeed (4 - 1 = 3 remaining slots).
        assert_eq!(
            successes,
            3,
            "exactly 3 concurrent successes allowed (4 JTI ceiling - 1 pre-used = 3), got {successes}"
        );
        assert_eq!(
            successes + capacity_exceeded,
            n_threads,
            "every result must be Ok or CapacityExceeded"
        );

        // Confirm the shard's JTI count is exactly at the ceiling.
        let live_jtis = m.shards.get(iss()).unwrap().lock().unwrap().jtis.len();
        assert_eq!(
            live_jtis, 4,
            "shard must have exactly 4 live JTIs (ceiling), found {live_jtis}"
        );
    }

    #[test]
    fn jti_budget_rejection_is_unapplied_and_exact_jti_retries_after_expiry() {
        use chrono::TimeZone;

        let cap = 2usize;
        // capacity=2 → JTI ceiling=4.  Use fixed synthetic timestamps.
        let m = NipFiDenyMap::new(
            cap,
            vec![IssuerCapacity {
                issuer: iss().to_owned(),
                capacity: cap,
            }],
        );
        let t0 = Utc.with_ymd_and_hms(2030, 1, 1, 0, 0, 0).unwrap();
        let k = key();
        let deny_deadline = t0 + Duration::seconds(10); // existing deny until t0+10s

        // Fill all 4 JTI slots:
        //  jti-0: expiry t0+2s (the short one — will expire first)
        //  jti-1..3: expiry t0+20s
        m.atomic_reserve_and_insert(
            iss(),
            "jti-0",
            t0 + Duration::seconds(2),
            &k,
            deny_deadline,
            t0,
        )
        .expect("slot 0");
        m.atomic_reserve_and_insert(
            iss(),
            "jti-1",
            t0 + Duration::seconds(20),
            &k,
            deny_deadline,
            t0,
        )
        .expect("slot 1");
        m.atomic_reserve_and_insert(
            iss(),
            "jti-2",
            t0 + Duration::seconds(20),
            &k,
            deny_deadline,
            t0,
        )
        .expect("slot 2");
        m.atomic_reserve_and_insert(
            iss(),
            "jti-3",
            t0 + Duration::seconds(20),
            &k,
            deny_deadline,
            t0,
        )
        .expect("slot 3");

        // Attempt candidate JTI X with a long deny deadline (t0+30s).
        // JTI budget is full (4/4) → must fail with CapacityExceeded.
        let x_jti_expiry = t0 + Duration::seconds(25);
        let x_deny_deadline = t0 + Duration::seconds(30);
        let result =
            m.atomic_reserve_and_insert(iss(), "jti-X", x_jti_expiry, &k, x_deny_deadline, t0);
        assert_eq!(
            result,
            Err(ReserveError::CapacityExceeded),
            "JTI budget full → CapacityExceeded"
        );

        // jti-X must NOT be recorded in the JTI set.
        {
            let shard = m.shards.get(iss()).unwrap();
            let guard = shard.lock().unwrap();
            assert!(
                !guard.jtis.contains_key("jti-X"),
                "jti-X must be absent from JTI set after budget rejection"
            );
            // The deny deadline must NOT have been extended (still t0+10s from
            // the last successful insert — the max-merge should not have applied X).
            let stored_until = guard.entries.get(&k.to_hex()).unwrap().until;
            assert_eq!(
                stored_until, deny_deadline,
                "deny deadline must not be extended by a rejected JTI-budget command"
            );
        }

        // At t0+15s: the deny deadline (t0+10s) has passed → key should be admitted.
        let t_after_deny = t0 + Duration::seconds(15);
        assert!(
            !m.is_denied(iss(), &k, t_after_deny),
            "key must be admitted at t0+15s (deny deadline t0+10s expired)"
        );

        // Now retry jti-X at t0+3s: jti-0 (expiry t0+2s) has expired, freeing a slot.
        // jti-X itself is still valid (expiry t0+25s > t0+3s).
        // Retry uses the same deny_deadline=t0+30s.
        let t_retry = t0 + Duration::seconds(3);
        let result_retry =
            m.atomic_reserve_and_insert(iss(), "jti-X", x_jti_expiry, &k, x_deny_deadline, t_retry);
        assert!(
            result_retry.is_ok(),
            "retry of jti-X after jti-0 expired must succeed, got: {result_retry:?}"
        );

        // jti-X is now in the JTI set.
        {
            let shard = m.shards.get(iss()).unwrap();
            let guard = shard.lock().unwrap();
            assert!(
                guard.jtis.contains_key("jti-X"),
                "jti-X must be present after successful retry"
            );
        }

        // At t0+15s: deny deadline is now t0+30s (max of t0+10s and t0+30s) → denied.
        assert!(
            m.is_denied(iss(), &k, t_after_deny),
            "key must be denied at t0+15s after successful retry (deadline now t0+30s)"
        );
    }

    // ── Eviction only at capacity ─────────────────────────────────────────────

    #[test]
    fn insert_into_shard_full_of_expired_entries_succeeds() {
        use chrono::TimeZone;

        // Mutation anchor: dropping the evict-and-recheck on the entry-capacity
        // path returns a false CapacityExceeded here.
        let m = NipFiDenyMap::new(2, vec![]);
        let t0 = Utc.with_ymd_and_hms(2030, 1, 1, 0, 0, 0).unwrap();
        let until = t0 + Duration::seconds(10);
        let (k1, k2, k3) = (key(), key(), key());
        m.atomic_reserve_and_insert(iss(), "jti-1", until, &k1, until, t0)
            .expect("k1");
        m.atomic_reserve_and_insert(iss(), "jti-2", until, &k2, until, t0)
            .expect("k2");

        let later = t0 + Duration::seconds(20);
        let later_until = later + Duration::seconds(10);
        m.atomic_reserve_and_insert(iss(), "jti-3", later_until, &k3, later_until, later)
            .expect("expired entries must not hold capacity against a new insert");
        assert!(m.is_denied(iss(), &k3, later), "k3 must be denied");
        assert!(!m.is_denied(iss(), &k1, later), "expired k1 stays admitted");
    }

    #[test]
    fn write_below_capacity_does_not_sweep_expired_state() {
        use chrono::TimeZone;

        // Mutation anchor: restoring an unconditional sweep on every write
        // evicts k1's expired entry and jti here.
        let m = map();
        let t0 = Utc.with_ymd_and_hms(2030, 1, 1, 0, 0, 0).unwrap();
        let until = t0 + Duration::seconds(10);
        let (k1, k2) = (key(), key());
        m.atomic_reserve_and_insert(iss(), "jti-1", until, &k1, until, t0)
            .expect("k1");

        let later = t0 + Duration::seconds(20);
        let later_until = later + Duration::seconds(10);
        m.atomic_reserve_and_insert(iss(), "jti-2", later_until, &k2, later_until, later)
            .expect("k2");

        let shard = m.shards.get(iss()).unwrap();
        let guard = shard.lock().unwrap();
        assert_eq!(guard.entries.len(), 2, "below capacity: no entry sweep");
        assert_eq!(guard.jtis.len(), 2, "below capacity: no jti sweep");
    }

    #[test]
    fn expired_unevicted_jti_is_not_a_replay() {
        use chrono::TimeZone;

        // Mutation anchor: reverting the replay check to `contains_key` rejects
        // the post-expiry reuse; not overwriting the stored expiry admits the
        // final replay.
        let m = map();
        let t0 = Utc.with_ymd_and_hms(2030, 1, 1, 0, 0, 0).unwrap();
        let k = key();
        let until = t0 + Duration::seconds(60);
        m.atomic_reserve_and_insert(iss(), "jti-A", t0 + Duration::seconds(2), &k, until, t0)
            .expect("first reservation");

        // jti-A expired at t0+2 but lingers (shard is far below capacity).
        let t1 = t0 + Duration::seconds(3);
        m.atomic_reserve_and_insert(iss(), "jti-A", t0 + Duration::seconds(30), &k, until, t1)
            .expect("expired reservation must not count as a replay");

        // The re-reservation overwrote the expiry, so jti-A is live again.
        assert_eq!(
            m.atomic_reserve_and_insert(
                iss(),
                "jti-A",
                t0 + Duration::seconds(30),
                &k,
                until,
                t0 + Duration::seconds(5)
            ),
            Err(ReserveError::JtiAlreadyReserved),
            "re-reserved jti must be live until its new expiry"
        );
    }

    #[test]
    fn cross_pod_merge_into_full_shard_evicts_only_expired_entries() {
        use chrono::TimeZone;

        // Mutation anchor: dropping the evict-and-recheck makes the second
        // merge return CapacityExceeded; evicting live entries makes the first
        // merge succeed.
        let m = NipFiDenyMap::new(
            1,
            vec![IssuerCapacity {
                issuer: iss().to_owned(),
                capacity: 1,
            }],
        );
        let t0 = Utc.with_ymd_and_hms(2030, 1, 1, 0, 0, 0).unwrap();
        let until = t0 + Duration::seconds(10);
        let (k_a, k_b) = (key(), key());
        m.atomic_reserve_and_insert(iss(), "jti-a", until, &k_a, until, t0)
            .expect("fill the single slot");

        let t_live = t0 + Duration::seconds(5);
        assert_eq!(
            m.merge_cross_pod_deny(iss(), &k_b, t_live + Duration::seconds(60), || t_live),
            CrossPodMergeResult::CapacityExceeded,
            "full shard with a live entry must still reject a new key"
        );
        assert!(m.is_denied(iss(), &k_a, t_live), "live k_a is preserved");

        let t_expired = t0 + Duration::seconds(20);
        assert_eq!(
            m.merge_cross_pod_deny(iss(), &k_b, t_expired + Duration::seconds(60), || t_expired),
            CrossPodMergeResult::Merged,
            "an expired entry must not hold the slot"
        );
        assert!(m.is_denied(iss(), &k_b, t_expired), "k_b must be denied");
    }

    // ── revoke_through scopes ────────────────────────────────────────────────

    fn scoped_map() -> NipFiDenyMap {
        NipFiDenyMap::new(
            100,
            vec![IssuerCapacity {
                issuer: iss().to_owned(),
                capacity: 100,
            }],
        )
    }

    fn at(secs: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(secs, 0).unwrap()
    }

    fn cutoff(until: DateTime<Utc>, c: i64) -> DenyEntry {
        DenyEntry {
            until,
            scope: DenyScope::IssuedThrough(c),
        }
    }

    #[test]
    fn cutoff_entry_refuses_old_assertions_and_admits_fresh_ones() {
        let m = scoped_map();
        let k = key();
        let now = at(1_000);
        m.merge_cross_pod_deny(iss(), &k, cutoff(at(2_000), 1_000), || now);
        assert!(m.denies(iss(), &k, at(1_000), now), "iat == C is refused");
        assert!(m.denies(iss(), &k, at(999), now));
        assert!(!m.denies(iss(), &k, at(1_001), now), "iat > C is admitted");
        assert!(
            !m.denies(iss(), &k, at(1_000), at(2_000)),
            "now == until admits"
        );
    }

    #[test]
    fn fractional_iat_just_after_the_cutoff_is_not_covered() {
        let scope = DenyScope::IssuedThrough(1_000);
        assert!(scope.covers(at(1_000)), "iat == C is covered");
        let half = DateTime::from_timestamp(1_000, 500_000_000).unwrap();
        assert!(!scope.covers(half), "iat == C + 0.5 is not covered");
        let m = scoped_map();
        let k = key();
        m.merge_cross_pod_deny(iss(), &k, cutoff(at(2_000), 1_000), || at(1_000));
        assert!(m.denies(iss(), &k, at(1_000), at(1_001)));
        assert!(!m.denies(iss(), &k, half, at(1_001)));
    }

    #[test]
    fn same_deadline_whole_key_overrides_a_cutoff_in_either_order() {
        let now = at(1_000);
        for whole_first in [true, false] {
            let m = scoped_map();
            let k = key();
            let whole = DenyEntry::whole_key(at(2_000));
            let cut = cutoff(at(2_000), 1_000);
            let (a, b) = if whole_first {
                (whole, cut)
            } else {
                (cut, whole)
            };
            m.merge_cross_pod_deny(iss(), &k, a, || now);
            m.merge_cross_pod_deny(iss(), &k, b, || now);
            assert!(m.denies(iss(), &k, at(1_500), now), "whole key wins");
        }
    }

    #[test]
    fn same_deadline_later_cutoff_wins_in_either_order() {
        let now = at(1_000);
        for later_first in [true, false] {
            let m = scoped_map();
            let k = key();
            let (a, b) = (cutoff(at(2_000), 1_100), cutoff(at(2_000), 1_000));
            let (a, b) = if later_first { (a, b) } else { (b, a) };
            m.merge_cross_pod_deny(iss(), &k, a, || now);
            m.merge_cross_pod_deny(iss(), &k, b, || now);
            assert!(m.denies(iss(), &k, at(1_100), now));
            assert!(!m.denies(iss(), &k, at(1_101), now));
        }
    }

    #[test]
    fn stored_deny_checks_expiry_under_the_shard_lock_before_insertion() {
        let map = scoped_map();
        let shard = map.shards.get(iss()).unwrap();
        let entry = DenyEntry::whole_key(at(1_500));
        for now in [entry.until, entry.until + Duration::nanoseconds(1)] {
            let result = map.merge_deny(iss(), &key(), entry, DenySource::Stored, || {
                assert!(matches!(
                    shard.try_lock(),
                    Err(std::sync::TryLockError::WouldBlock)
                ));
                now
            });
            assert_eq!(result, CrossPodMergeResult::Unchanged);
            assert!(shard.lock().unwrap().entries.is_empty());
        }
    }

    #[test]
    fn entry_expiring_while_a_commit_waits_on_the_shard_lock_contributes_nothing() {
        use std::sync::atomic::{AtomicI64, Ordering};
        use std::sync::mpsc;
        let m = scoped_map();
        let k = key();
        m.merge_cross_pod_deny(iss(), &k, DenyEntry::whole_key(at(1_500)), || at(1_000));
        let clock = AtomicI64::new(1_000);
        let reservation = m.reserve(iss(), "jti-lock", &k, at(1_000)).unwrap();
        let shard = m.shards.get(iss()).unwrap();
        let guard = shard.lock().unwrap();
        let (attempting_tx, attempting_rx) = mpsc::channel();
        let (read_tx, read_rx) = mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                attempting_tx.send(()).unwrap();
                reservation.commit(at(2_500), cutoff(at(2_500), 1_600), || {
                    read_tx.send(()).unwrap();
                    at(clock.load(Ordering::SeqCst))
                });
            });
            // The worker is now attempting the held lock. A clock read before
            // the lock would arrive here while the lock is still held.
            attempting_rx.recv().unwrap();
            assert!(
                read_rx
                    .recv_timeout(std::time::Duration::from_millis(200))
                    .is_err(),
                "the merge clock must not be read before the shard lock"
            );
            // The old entry expires while the commit is still waiting.
            clock.store(1_600, Ordering::SeqCst);
            drop(guard);
        });
        drop(shard);
        let now = at(1_600);
        assert!(
            !m.denies(iss(), &k, at(1_601), now),
            "expired whole-key not carried over"
        );
        assert!(m.denies(iss(), &k, at(1_600), now));
    }

    #[test]
    fn expired_whole_key_contributes_nothing_to_a_later_cutoff() {
        let m = scoped_map();
        let k = key();
        m.merge_cross_pod_deny(iss(), &k, DenyEntry::whole_key(at(1_500)), || at(1_000));
        let now = at(1_600);
        m.merge_cross_pod_deny(iss(), &k, cutoff(at(2_500), 1_600), || now);
        assert!(!m.denies(iss(), &k, at(1_601), now), "fresh token admitted");
        assert!(m.denies(iss(), &k, at(1_600), now));
    }

    #[test]
    fn past_until_cutoff_never_weakens_or_strengthens_an_active_entry() {
        let m = scoped_map();
        let k = key();
        let now = at(1_000);
        m.merge_cross_pod_deny(iss(), &k, cutoff(at(2_000), 900), || now);
        m.merge_cross_pod_deny(iss(), &k, DenyEntry::whole_key(at(500)), || now);
        assert!(
            !m.denies(iss(), &k, at(901), now),
            "expired whole key adds nothing"
        );
        assert!(m.denies(iss(), &k, at(900), now));
        assert_eq!(
            m.close_scope(iss(), &k, DenyScope::IssuedThrough(100), now),
            DenyScope::IssuedThrough(900),
            "close scope widens to the stronger active entry"
        );
    }

    #[test]
    fn poisoned_shard_close_scope_is_whole_key() {
        let m = scoped_map();
        let k = key();
        let now = at(1_000);
        m.merge_cross_pod_deny(iss(), &k, cutoff(at(2_000), 900), || now);
        m.poison_shard_for_test(iss());
        assert_eq!(
            m.close_scope(iss(), &k, DenyScope::IssuedThrough(100), now),
            DenyScope::WholeKey,
            "a poisoned shard fails closed to the whole key"
        );
    }

    /// Widening the scope at the same `until` is a change, so a restore
    /// closes the sessions it newly covers; the same entry again is not.
    #[test]
    fn same_until_scope_widening_is_merged_not_unchanged() {
        let m = NipFiDenyMap::new(
            100,
            vec![IssuerCapacity {
                issuer: iss().to_owned(),
                capacity: 100,
            }],
        );
        let k = key();
        let now = Utc::now();
        let until = now + Duration::seconds(600);
        let scoped = |c| DenyEntry {
            until,
            scope: DenyScope::IssuedThrough(c),
        };
        let merge = |entry: DenyEntry| m.merge_cross_pod_deny(iss(), &k, entry, || now);
        assert_eq!(merge(scoped(10)), CrossPodMergeResult::Merged);
        assert_eq!(merge(scoped(10)), CrossPodMergeResult::Unchanged);
        assert_eq!(merge(scoped(5)), CrossPodMergeResult::Unchanged);
        assert_eq!(
            merge(scoped(20)),
            CrossPodMergeResult::Merged,
            "later cutoff"
        );
        assert_eq!(
            merge(DenyEntry::whole_key(until)),
            CrossPodMergeResult::Merged,
            "whole key"
        );
        assert_eq!(merge(scoped(30)), CrossPodMergeResult::Unchanged);
    }
}
