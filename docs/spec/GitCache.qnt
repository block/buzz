// Model of the object-store cache around a governed land: the announce-time
// empty seed, lost cache writes, the doors that load committed state, and
// the adoption of pushes from relays that predate governed lands. The row
// models (GitGovernanceLand.tla, MCGitGovernanceLand.tla) have one pointer,
// the row; this module adds the cache beside it.
//
// - The row (`git_repo_names.manifest`) is the commit point. A land swaps
//   it from the manifest its push loaded, under the community's serving
//   lease, then writes the cache by CAS on the cache ETag it loaded. That
//   cache write can be lost (the relay dies, or another writer moved it).
// - The announcement reserves the name, then seeds the cache with the empty
//   manifest only if it has none (IfNoneMatch *). A first push can land in
//   between, so the seed can win the cache after the row names that push.
// - The push's load reads the row and the cache. It seeds a row that has
//   none from the cache, adopts a chain of legacy pushes built on the row
//   when the repository is ungoverned, and otherwise serves the row when
//   the cache trails it, or refuses with 409. A read only checks adoption
//   and otherwise serves the row. Neither writes the object store.
// - A legacy relay writes the cache only, building on whatever it holds.
// - Community deletion waits until no serving lease is held, then freezes
//   the inventory: nothing may write the object store after that.
//
// Each FIX_* constant enables one rule of the implemented cache protocol.
// `fixed` is that code; `current` is the code before it.
//
//   quint run docs/spec/GitCache.qnt --main fixed --invariant safety \
//     --max-samples 200000 --seed 0x1
//
// The same command with any other module reports a counterexample, except
// `fixedNearBound` and `sweepStaleOnly`, which satisfy it. Keep the default
// step depth: shorter runs miss `pastBoundOnly`. Random simulation does not
// reach a seed or absent cache at the bound, which needs three lost cache
// writes and then a late seed write; the relay tests
// `a_late_seed_cache_write_cannot_strand_the_repository` and
// `a_late_create_only_cache_write_cannot_strand_the_repository` cover it.
module gitcache {
  // Doors write nothing; before, a door repaired a trailing cache itself,
  // with no serving lease.
  const FIX_NO_DOOR_WRITE: bool
  // An absent cache, and an ancestor of the row within TRAIL_HOPS, trail;
  // before, only the row's direct parent (or none, for a parentless row).
  const FIX_TRAILS: bool
  // The empty seed trails any row.
  const FIX_SEED_TRAILS: bool
  // Only the canonical seed is the seed; the loose check accepts any empty
  // parentless manifest, including one that names another HEAD.
  const FIX_EXACT_SEED: bool
  // Adoption follows a legacy chain back to the row within ADOPT_HOPS;
  // before, only a manifest whose parent is the row.
  const FIX_ADOPT_CHAIN: bool
  // Guards the fix must keep: adoption checks the repository is ungoverned,
  // and that the cache descends from the row.
  const GUARD_UNGOVERNED: bool
  const GUARD_DESCENDS: bool
  // The enable adopts first: before the governance commit it sweeps the
  // repository through `adopted`, and governs only after a sweep that
  // succeeded. GUARD_SWEEP off governs with no sweep; GUARD_SWEEP_ERRORS
  // off governs after a sweep whose check failed (an error swallowed, as
  // `committed_for_read` does).
  const GUARD_SWEEP: bool
  const GUARD_SWEEP_ERRORS: bool
  // The sweep selects only ungoverned repositories. Off, it runs on a stale
  // check that says ungoverned after governance went on.
  const GUARD_SWEEP_FRESH: bool
  // How many manifests a cache may trail the row by, or a legacy chain lead
  // it by: CHAIN_HOPS in land.rs, 32. Modules set it lower to reach it.
  const HOPS: int
  // A write's load that finds the cache exactly HOPS behind the row first
  // advances it to the row, under a serving lease of its own, by CAS on the
  // ETag it read; if that write is lost, or lands unconfirmed (lease lost
  // after the PUT), the push is refused with 503, and the cache is at most
  // advanced to the row (`advance` in land.rs). Off, nothing advances it.
  const FIX_BOUND: bool
  // An absent or seed cache is advanced once the row is HOPS deep; without
  // it, a delayed cache write on the seed can leave the cache past the bound.
  const FIX_SEED_BOUND: bool
  // The advance's own lease: its acquire refuses once frozen (503) and its
  // PUT runs inside `protect`, so it can't write after the freeze. Off drops
  // both, and the advance writes the object store unleased. Model-only: no
  // Rust test removes only the advance lease.
  const GUARD_ADVANCE_LEASE: bool
  // The enable seeds a row with no manifest from the cache, so a legacy
  // push after governance hits the row's 409 instead of seeding it.
  const FIX_SWEEP_SEEDS: bool
  // A governed repository with no row takes no state from the cache: a
  // load seeds the row only from the announcement's seed and refuses any
  // other cache with 409, and a read serves nothing.
  const FIX_SEED_GOVERNED: bool

  type M = { parent: int, empty: bool, seed: bool, late: bool }
  type Push = { phase: str, base: int, seen: int }

  pure val NONE = -1
  pure val SEED = 0                   // the empty manifest's id
  pure val ALL_HOPS = 16              // more than any chain MAX_MANIFESTS allows
  pure val MAX_MANIFESTS = 8
  pure val PUSHERS = Set(1, 2)
  pure val LEGACY_PUSHES = 2
  pure val IDLE: Push = { phase: "idle", base: NONE, seen: 0 }

  pure def parentOf(ms: int -> M, m: int): int = if (m == NONE) NONE else ms.get(m).parent

  // `anc` is among `from`'s first `hops` parents; NONE stands for reaching
  // the root.
  pure def within(ms: int -> M, from: int, anc: int, hops: int): bool =
    1.to(hops).fold({ p: parentOf(ms, from), found: false }, (acc, _i) =>
      if (acc.found) acc
      else if (acc.p == anc) { p: acc.p, found: true }
      else { p: parentOf(ms, acc.p), found: false }).found

  // `m` or one of its ancestors was written by a legacy push after
  // governance went on.
  pure def hasLate(ms: int -> M, m: int): bool =
    1.to(ALL_HOPS).fold({ p: m, found: false }, (acc, _i) =>
      if (acc.found or acc.p == NONE) acc
      else { p: parentOf(ms, acc.p), found: ms.get(acc.p).late }).found

  // ---- State -------------------------------------------------------------

  var row: int                // committed manifest, NONE before the first
  var cache: int              // object-store pointer, NONE before any write
  var cacheVer: int           // its ETag; 0 while absent
  var manifests: int -> M
  var nextId: int
  var seeded: bool
  var governed: bool
  var frozen: bool
  var leases: int
  var push: int -> Push
  var legacyLeft: int
  // History variables; they constrain nothing.
  var outOfBand: bool         // a legacy write the rollout rules forbid
  var refused: bool           // a door answered 409
  var frozenWrite: bool       // the object store was written after the freeze
  var forked: bool            // the row moved to a non-descendant
  var governedAdopt: bool     // a governed repository's row was adopted
  var clobbered: bool         // a land's cache write replaced a choice its manifest lacks
  var enabling: str           // "idle", or the enable's sweep: "swept" or "failed"
  var racedPush: bool         // a legacy push landed while an enable was in flight
  var governedNoRow: bool     // governance went on over a legacy cache with no row
  var lateServed: bool        // a door served a legacy push made after governance

  // ---- Door rules ----------------------------------------------------------

  def isSeed(m: int): bool = m != NONE and
    (if (FIX_EXACT_SEED) manifests.get(m).seed
     else manifests.get(m).empty and manifests.get(m).parent == NONE)

  def trails(r: int, c: int): bool =
    if (c == NONE) FIX_TRAILS or within(manifests, r, NONE, 1)
    else if (isSeed(c) and FIX_SEED_TRAILS) true
    else within(manifests, r, c, if (FIX_TRAILS) HOPS else 1)

  def adoptable(r: int, c: int): bool = and {
    c != NONE,
    not(GUARD_DESCENDS) or within(manifests, c, r, if (FIX_ADOPT_CHAIN) HOPS else 1),
    not(GUARD_UNGOVERNED) or not(governed),
  }

  def inFlight: bool = PUSHERS.exists(p => push.get(p).phase != "idle")

  // ---- Actions -------------------------------------------------------------

  action init = all {
    row' = NONE, cache' = NONE, cacheVer' = 0,
    manifests' = Map(SEED -> { parent: NONE, empty: true, seed: true, late: false }),
    nextId' = 1, seeded' = false, governed' = false, frozen' = false,
    leases' = 0, push' = PUSHERS.mapBy(_ => IDLE), legacyLeft' = LEGACY_PUSHES,
    outOfBand' = false, refused' = false, frozenWrite' = false,
    forked' = false, governedAdopt' = false, clobbered' = false,
    enabling' = "idle", racedPush' = false, governedNoRow' = false, lateServed' = false,
  }

  // The announcement's seed: IfNoneMatch *, after the name is reserved.
  // The announcement takes a serving lease for its pointer write
  // (side_effects.rs, acquire_serving_write), so it can't run after the freeze.
  action seed = all {
    not(seeded),
    not(frozen),
    seeded' = true,
    cache' = if (cacheVer == 0) SEED else cache,
    cacheVer' = if (cacheVer == 0) 1 else cacheVer,
    frozenWrite' = frozenWrite,
    row' = row, manifests' = manifests, nextId' = nextId, governed' = governed,
    frozen' = frozen, leases' = leases, push' = push, legacyLeft' = legacyLeft,
    outOfBand' = outOfBand, refused' = refused, forked' = forked,
    governedAdopt' = governedAdopt, clobbered' = clobbered,
      enabling' = enabling, racedPush' = racedPush, governedNoRow' = governedNoRow, lateServed' = lateServed,
  }

  // A door loads the committed state. It runs under no lease; a request
  // admitted before the freeze can still load after it.
  action load(p: int): bool = {
    val r = if (row == NONE) cache else row   // seed an empty row
    val repair = not(FIX_NO_DOOR_WRITE) and r != NONE and cache != r and trails(r, cache)
    // At the bound: exactly HOPS behind the row (FIX_BOUND). An absent or seed
    // cache trails at any depth, yet a land's delayed cache write conditioned
    // on it can still win; it is at the bound once the row is HOPS deep
    // (FIX_SEED_BOUND).
    val atBound = FIX_BOUND and row != NONE and (
      if (cache == NONE or isSeed(cache)) FIX_SEED_BOUND and not(within(manifests, row, NONE, HOPS))
      else within(manifests, row, cache, HOPS) and not(within(manifests, row, cache, HOPS - 1)))
    val outcome =
      if (FIX_SEED_GOVERNED and governed and row == NONE and cache != NONE and not(isSeed(cache))) "refuse"
      else if (r == NONE or cache == r) "same"
      else if (trails(r, cache)) "trails"
      else if (adoptable(r, cache)) "adopt"
      else "refuse"
    nondet cas = Set("won", "lost", "unconfirmed").oneOf()
    // The advance, if any, is its own step before the land: its CAS can win,
    // lose, or win with the lease lost after the PUT. Unless it won and was
    // confirmed, or the freeze fences it, the load answers 503.
    val fenced = GUARD_ADVANCE_LEASE and frozen
    val advanced = atBound and outcome == "trails" and cas != "lost" and not(fenced)
    val unavailable = atBound and outcome == "trails" and (cas != "won" or fenced)
    all {
      push.get(p).phase == "idle",
      row' = if (outcome == "adopt") cache else if (outcome == "refuse" or unavailable) row else r,
      cache' = if (repair or advanced) r else cache,
      cacheVer' = if (repair or advanced) cacheVer + 1 else cacheVer,
      frozenWrite' = (frozenWrite or ((repair or advanced) and frozen)),
      forked' = (forked or (outcome == "adopt" and not(within(manifests, cache, r, ALL_HOPS)))),
      governedAdopt' = (governedAdopt or (outcome == "adopt" and governed)),
      refused' = (refused or outcome == "refuse"),
      lateServed' = (lateServed or (outcome != "refuse" and hasLate(manifests, if (outcome == "adopt") cache else r))),
      push' = push.set(p,
        if (outcome == "refuse" or unavailable) IDLE
        else {
          phase: "loaded",
          base: if (outcome == "adopt") cache else r,
          seen: if (repair or advanced) cacheVer + 1 else cacheVer,
        }),
      manifests' = manifests, nextId' = nextId, seeded' = seeded,
      governed' = governed, frozen' = frozen, leases' = leases,
      legacyLeft' = legacyLeft, outOfBand' = outOfBand,
      // As for a land's cache write, replacing nothing or the seed loses nothing.
      clobbered' = (clobbered or (advanced and cache != NONE and not(manifests.get(cache).seed)
        and not(within(manifests, r, cache, ALL_HOPS)))),
      enabling' = enabling, racedPush' = racedPush, governedNoRow' = governedNoRow,
    }
  }

  // The read door only checks adoption, serves the row
  // otherwise, and never refuses or seeds the row. It writes nothing.
  action read = {
    val adopt = row != NONE and cache != row and adoptable(row, cache)
    // With no row the read serves the cache, unless governed (FIX_SEED_GOVERNED):
    // then it serves only the announcement seed and answers 409 to any other.
    val refuse = FIX_SEED_GOVERNED and governed and row == NONE and cache != NONE and not(isSeed(cache))
    all {
      row' = if (adopt) cache else row,
      lateServed' = (lateServed or
        (not(refuse) and hasLate(manifests, if (row == NONE or adopt) cache else row))),
      refused' = (refused or refuse),
      forked' = (forked or (adopt and not(within(manifests, cache, row, ALL_HOPS)))),
      governedAdopt' = (governedAdopt or (adopt and governed)),
      cache' = cache, cacheVer' = cacheVer, manifests' = manifests,
      nextId' = nextId, seeded' = seeded, governed' = governed, frozen' = frozen,
      leases' = leases, push' = push, legacyLeft' = legacyLeft,
      outOfBand' = outOfBand, frozenWrite' = frozenWrite,
      clobbered' = clobbered,
      enabling' = enabling, racedPush' = racedPush, governedNoRow' = governedNoRow,
    }
  }

  // A load not followed by a land: a push refused before it.
  action abandon(p: int): bool = all {
    push.get(p).phase == "loaded",
    push' = push.set(p, IDLE),
    row' = row, cache' = cache, cacheVer' = cacheVer, manifests' = manifests,
    nextId' = nextId, seeded' = seeded, governed' = governed, frozen' = frozen,
    leases' = leases, legacyLeft' = legacyLeft, outOfBand' = outOfBand,
    refused' = refused, frozenWrite' = frozenWrite, forked' = forked,
    governedAdopt' = governedAdopt, clobbered' = clobbered,
      enabling' = enabling, racedPush' = racedPush, governedNoRow' = governedNoRow, lateServed' = lateServed,
  }

  // The land: take the serving lease, swap the row from the loaded manifest
  // to a new one built on it. A lost swap answers 409 superseded.
  action land(p: int): bool = {
    val pr = push.get(p)
    val won = row == pr.base
    all {
      pr.phase == "loaded",
      not(frozen),
      nextId < MAX_MANIFESTS,
      row' = if (won) nextId else row,
      manifests' = if (won) manifests.put(nextId, { parent: pr.base, empty: false, seed: false, late: false }) else manifests,
      nextId' = if (won) nextId + 1 else nextId,
      leases' = if (won) leases + 1 else leases,
      push' = push.set(p, if (won) { ...pr, phase: "landed", base: nextId } else IDLE),
      cache' = cache, cacheVer' = cacheVer, seeded' = seeded, governed' = governed,
      frozen' = frozen, legacyLeft' = legacyLeft, outOfBand' = outOfBand,
      refused' = refused, frozenWrite' = frozenWrite, forked' = forked,
      governedAdopt' = governedAdopt, clobbered' = clobbered,
      enabling' = enabling, racedPush' = racedPush, governedNoRow' = governedNoRow, lateServed' = lateServed,
    }
  }

  // After commit, under the lease: CAS the cache on the loaded ETag. The
  // write may be lost, and may lose its race; either leaves the cache
  // trailing.
  action cacheWrite(p: int): bool = {
    val pr = push.get(p)
    all {
      pr.phase == "landed",
      nondet lost = Set(true, false).oneOf()
      val wins = not(lost) and cacheVer == pr.seen
      all {
        cache' = if (wins) pr.base else cache,
        cacheVer' = if (wins) cacheVer + 1 else cacheVer,
        frozenWrite' = (frozenWrite or (wins and frozen)),
        clobbered' = (clobbered or (wins and cache != NONE and not(manifests.get(cache).seed)
          and not(within(manifests, pr.base, cache, ALL_HOPS)))),
      },
      leases' = leases - 1,
      push' = push.set(p, IDLE),
      enabling' = enabling, racedPush' = racedPush, governedNoRow' = governedNoRow, lateServed' = lateServed,
      row' = row, manifests' = manifests, nextId' = nextId, seeded' = seeded,
      governed' = governed, frozen' = frozen, legacyLeft' = legacyLeft,
      outOfBand' = outOfBand, refused' = refused, forked' = forked,
      governedAdopt' = governedAdopt,
    }
  }

  // A relay that predates governed lands writes the cache only. The
  // rollout allows it on an ungoverned repository, built on the row or on
  // a legacy chain built on it, while no current relay is writing.
  action legacyPush = {
    val allowed = and {
      not(governed),
      not(inFlight),
      row == NONE or cache == row or within(manifests, cache, row, HOPS),
    }
    all {
      legacyLeft > 0,
      not(frozen),
      nextId < MAX_MANIFESTS,
      nondet headOnly = Set(true, false).oneOf()
      all {
        cache' = nextId,
        cacheVer' = cacheVer + 1,
        // headOnly: an empty manifest with no parent that names another HEAD.
        manifests' = manifests.put(nextId,
          if (headOnly) { parent: NONE, empty: true, seed: false, late: governed }
          else { parent: cache, empty: false, seed: false, late: governed }),
        // A legacy push while an enable is in flight is unsupported: the
        // relay can't fence it, so the sweep can't see it.
        outOfBand' = (outOfBand or not(allowed) or (headOnly and row != NONE) or enabling != "idle"),
      },
      nextId' = nextId + 1,
      legacyLeft' = legacyLeft - 1,
      row' = row, seeded' = seeded, governed' = governed, frozen' = frozen,
      leases' = leases, push' = push, refused' = refused,
      frozenWrite' = frozenWrite, forked' = forked, governedAdopt' = governedAdopt, clobbered' = clobbered,
      enabling' = enabling, racedPush' = (racedPush or enabling != "idle"), governedNoRow' = governedNoRow, lateServed' = lateServed,
    }
  }

  // The enable's sweep, after the command is authorized: adopt any legacy
  // chain built on the row through `adopted`. The check can fail (a
  // manifest GET or the adoption write). It never seeds a missing row.
  // `newly_governed` (buzz-db store/governance.rs) runs
  // the command's own `admit` and keeps only repos `governed()` says are
  // ungoverned, which is `not(governed)` here; the sweep is
  // `adopt_before_governing` (relay handlers/governance.rs, api/git/land.rs).
  // That authorization precedes it is assumed, not modeled; the test
  // `a_refused_or_replayed_enable_touches_no_repository` checks it.
  // `governance_enable_pins_the_existing_manifest_before_the_first_load`
  // checks that the sweep leaves a reservation without a pointer alone.
  action sweep = all {
    not(GUARD_SWEEP_FRESH) or not(governed),
    enabling == "idle",
    nondet fails = Set(true, false).oneOf()
    val adopt = not(fails) and row != NONE and cache != row and adoptable(row, cache)
    // The pin goes through git_repo_bootstrap_manifest, whose own governed
    // check under the lock refuses any pointer but the seed once governed:
    // adopt_before_governing gets 409 and the command is refused.
    val blocked = FIX_SWEEP_SEEDS and FIX_SEED_GOVERNED and governed
      and row == NONE and cache != NONE and not(isSeed(cache))
    val seedRow = FIX_SWEEP_SEEDS and not(fails) and not(blocked) and row == NONE and cache != NONE
    all {
      enabling' = if (fails or blocked) "failed" else "swept",
      row' = if (adopt or seedRow) cache else row,
      forked' = (forked or (adopt and not(within(manifests, cache, row, ALL_HOPS)))),
      governedAdopt' = (governedAdopt or (adopt and governed)),
    },
    cache' = cache, cacheVer' = cacheVer, manifests' = manifests,
    nextId' = nextId, seeded' = seeded, governed' = governed, frozen' = frozen,
    leases' = leases, push' = push, legacyLeft' = legacyLeft,
    outOfBand' = outOfBand, refused' = refused, frozenWrite' = frozenWrite,
    clobbered' = clobbered, racedPush' = racedPush, governedNoRow' = governedNoRow, lateServed' = lateServed,
  }

  // A failed sweep refuses the command; the admin can retry.
  action enableRefused = all {
    enabling == "failed",
    enabling' = "idle",
    row' = row, cache' = cache, cacheVer' = cacheVer, manifests' = manifests,
    nextId' = nextId, seeded' = seeded, governed' = governed, frozen' = frozen,
    leases' = leases, push' = push, legacyLeft' = legacyLeft,
    outOfBand' = outOfBand, refused' = refused, frozenWrite' = frozenWrite,
    forked' = forked, governedAdopt' = governedAdopt, clobbered' = clobbered,
    racedPush' = racedPush, governedNoRow' = governedNoRow, lateServed' = lateServed,
  }

  // The governance commit.
  action govern = all {
    not(governed),
    if (not(GUARD_SWEEP)) true
    else if (GUARD_SWEEP_ERRORS) enabling == "swept"
    else enabling != "idle",
    governed' = true,
    enabling' = "idle",
    governedNoRow' = (governedNoRow or (row == NONE and cache != NONE and not(isSeed(cache)))),
    row' = row, cache' = cache, cacheVer' = cacheVer, manifests' = manifests,
    nextId' = nextId, seeded' = seeded, frozen' = frozen, leases' = leases,
    push' = push, legacyLeft' = legacyLeft, outOfBand' = outOfBand,
    refused' = refused, frozenWrite' = frozenWrite, forked' = forked,
    governedAdopt' = governedAdopt, clobbered' = clobbered, racedPush' = racedPush,
    lateServed' = lateServed,
  }


  // Deletion drains the serving leases, then freezes the inventory.
  action freeze = all {
    not(frozen),
    leases == 0,
    frozen' = true,
    row' = row, cache' = cache, cacheVer' = cacheVer, manifests' = manifests,
    nextId' = nextId, seeded' = seeded, governed' = governed, leases' = leases,
    push' = push, legacyLeft' = legacyLeft, outOfBand' = outOfBand,
    refused' = refused, frozenWrite' = frozenWrite, forked' = forked,
    governedAdopt' = governedAdopt, clobbered' = clobbered,
      enabling' = enabling, racedPush' = racedPush, governedNoRow' = governedNoRow, lateServed' = lateServed,
  }

  action step = any {
    nondet p = PUSHERS.oneOf()
    any { load(p), abandon(p), land(p), cacheWrite(p) },
    seed,
    read,
    legacyPush,
    sweep,
    enableRefused,
    govern,
    freeze,
  }

  // ---- Invariants ----------------------------------------------------------

  // A repository is refused only after a write the rollout forbids: the
  // seed race, lost cache writes and allowed legacy chains strand nothing.
  val noStrand: bool = not(outOfBand) implies not(refused)

  // Nothing writes the object store after deletion froze its inventory.
  val noWriteAfterFreeze: bool = not(frozenWrite)

  // The row only moves forward: every move keeps the old row in its history.
  val rowLinear: bool = not(forked)

  // A governed repository's row moves only by a land.
  val governedMovesOnlyByLand: bool = not(governedAdopt)

  // A land's cache write replaces only the seed or an ancestor of what it
  // writes, so nothing the cache held is lost.
  val noClobber: bool = not(clobbered)

  // No door serves a legacy push made after governance went on: it gets
  // 409, as a governed repository's row moves only by a land.
  val noLateServe: bool = not(lateServed)

  val safety: bool = and { noStrand, noWriteAfterFreeze, rowLinear, governedMovesOnlyByLand, noClobber,
    noLateServe }
}

module fixed {
  import gitcache(FIX_NO_DOOR_WRITE = true, FIX_TRAILS = true, FIX_SEED_TRAILS = true, FIX_EXACT_SEED = true,
    FIX_ADOPT_CHAIN = true, GUARD_UNGOVERNED = true, GUARD_DESCENDS = true, GUARD_SWEEP = true, GUARD_SWEEP_ERRORS = true, GUARD_SWEEP_FRESH = true,
    HOPS = 32, FIX_BOUND = true, FIX_SEED_BOUND = true, FIX_SWEEP_SEEDS = true, FIX_SEED_GOVERNED = true, GUARD_ADVANCE_LEASE = true).*
}

// Disabling cache fencing and recovery violates safety.
module current {
  import gitcache(FIX_NO_DOOR_WRITE = false, FIX_TRAILS = false, FIX_SEED_TRAILS = false, FIX_EXACT_SEED = false,
    FIX_ADOPT_CHAIN = false, GUARD_UNGOVERNED = true, GUARD_DESCENDS = true, GUARD_SWEEP = true, GUARD_SWEEP_ERRORS = true, GUARD_SWEEP_FRESH = true,
    HOPS = 32, FIX_BOUND = false, FIX_SEED_BOUND = false, FIX_SWEEP_SEEDS = false, FIX_SEED_GOVERNED = false, GUARD_ADVANCE_LEASE = true).*
}

// A door repairs a trailing cache with no lease: violates noWriteAfterFreeze.
module doorWriteOnly {
  import gitcache(FIX_NO_DOOR_WRITE = false, FIX_TRAILS = true, FIX_SEED_TRAILS = true, FIX_EXACT_SEED = true,
    FIX_ADOPT_CHAIN = true, GUARD_UNGOVERNED = true, GUARD_DESCENDS = true, GUARD_SWEEP = true, GUARD_SWEEP_ERRORS = true, GUARD_SWEEP_FRESH = true,
    HOPS = 32, FIX_BOUND = true, FIX_SEED_BOUND = true, FIX_SWEEP_SEEDS = true, FIX_SEED_GOVERNED = true, GUARD_ADVANCE_LEASE = true).*
}

// Only the row's direct parent trails: two lost cache writes violate
// noStrand.
module oneHopTrailOnly {
  import gitcache(FIX_NO_DOOR_WRITE = true, FIX_TRAILS = false, FIX_SEED_TRAILS = true, FIX_EXACT_SEED = true,
    FIX_ADOPT_CHAIN = true, GUARD_UNGOVERNED = true, GUARD_DESCENDS = true, GUARD_SWEEP = true, GUARD_SWEEP_ERRORS = true, GUARD_SWEEP_FRESH = true,
    HOPS = 32, FIX_BOUND = true, FIX_SEED_BOUND = true, FIX_SWEEP_SEEDS = true, FIX_SEED_GOVERNED = true, GUARD_ADVANCE_LEASE = true).*
}

// The seed that wins after a first push does not trail: violates noStrand.
module seedRaceOnly {
  import gitcache(FIX_NO_DOOR_WRITE = true, FIX_TRAILS = true, FIX_SEED_TRAILS = false, FIX_EXACT_SEED = false,
    FIX_ADOPT_CHAIN = true, GUARD_UNGOVERNED = true, GUARD_DESCENDS = true, GUARD_SWEEP = true, GUARD_SWEEP_ERRORS = true, GUARD_SWEEP_FRESH = true,
    HOPS = 32, FIX_BOUND = true, FIX_SEED_BOUND = true, FIX_SWEEP_SEEDS = true, FIX_SEED_GOVERNED = true, GUARD_ADVANCE_LEASE = true).*
}

// Only a direct legacy child is adopted: two legacy pushes violate noStrand.
module oneHopAdoptOnly {
  import gitcache(FIX_NO_DOOR_WRITE = true, FIX_TRAILS = true, FIX_SEED_TRAILS = true, FIX_EXACT_SEED = true,
    FIX_ADOPT_CHAIN = false, GUARD_UNGOVERNED = true, GUARD_DESCENDS = true, GUARD_SWEEP = true, GUARD_SWEEP_ERRORS = true, GUARD_SWEEP_FRESH = true,
    HOPS = 32, FIX_BOUND = true, FIX_SEED_BOUND = true, FIX_SWEEP_SEEDS = true, FIX_SEED_GOVERNED = true, GUARD_ADVANCE_LEASE = true).*
}

// Adoption without the governance check: violates governedMovesOnlyByLand.
module adoptGovernedOnly {
  import gitcache(FIX_NO_DOOR_WRITE = true, FIX_TRAILS = true, FIX_SEED_TRAILS = true, FIX_EXACT_SEED = true,
    FIX_ADOPT_CHAIN = true, GUARD_UNGOVERNED = false, GUARD_DESCENDS = true, GUARD_SWEEP = true, GUARD_SWEEP_ERRORS = true, GUARD_SWEEP_FRESH = true,
    HOPS = 32, FIX_BOUND = true, FIX_SEED_BOUND = true, FIX_SWEEP_SEEDS = true, FIX_SEED_GOVERNED = true, GUARD_ADVANCE_LEASE = true).*
}

// Adoption without the ancestry check: violates rowLinear.
module adoptForkOnly {
  import gitcache(FIX_NO_DOOR_WRITE = true, FIX_TRAILS = true, FIX_SEED_TRAILS = true, FIX_EXACT_SEED = true,
    FIX_ADOPT_CHAIN = true, GUARD_UNGOVERNED = true, GUARD_DESCENDS = false, GUARD_SWEEP = true, GUARD_SWEEP_ERRORS = true, GUARD_SWEEP_FRESH = true,
    HOPS = 32, FIX_BOUND = true, FIX_SEED_BOUND = true, FIX_SWEEP_SEEDS = true, FIX_SEED_GOVERNED = true, GUARD_ADVANCE_LEASE = true).*
}

// Any empty parentless manifest counts as the seed: a land overwrites a
// legacy HEAD choice, violating noClobber.
module looseSeedOnly {
  import gitcache(FIX_NO_DOOR_WRITE = true, FIX_TRAILS = true, FIX_SEED_TRAILS = true, FIX_EXACT_SEED = false,
    FIX_ADOPT_CHAIN = true, GUARD_UNGOVERNED = true, GUARD_DESCENDS = true, GUARD_SWEEP = true, GUARD_SWEEP_ERRORS = true, GUARD_SWEEP_FRESH = true,
    HOPS = 32, FIX_BOUND = true, FIX_SEED_BOUND = true, FIX_SWEEP_SEEDS = true, FIX_SEED_GOVERNED = true, GUARD_ADVANCE_LEASE = true).*
}

// The enable governs with no sweep while a legacy push waits to be adopted:
// the row is governed, so the push is never adopted and every write gets
// 409.
module governUnreconciled {
  import gitcache(FIX_NO_DOOR_WRITE = true, FIX_TRAILS = true, FIX_SEED_TRAILS = true, FIX_EXACT_SEED = true,
    FIX_ADOPT_CHAIN = true, GUARD_UNGOVERNED = true, GUARD_DESCENDS = true,
    GUARD_SWEEP = false, GUARD_SWEEP_ERRORS = true, GUARD_SWEEP_FRESH = true,
    HOPS = 32, FIX_BOUND = true, FIX_SEED_BOUND = true, FIX_SWEEP_SEEDS = true, FIX_SEED_GOVERNED = true, GUARD_ADVANCE_LEASE = true).*
}

// The enable governs after a sweep whose check failed, as reusing
// `committed_for_read` (which swallows the error) would: violates noStrand.
module sweepSwallowsOnly {
  import gitcache(FIX_NO_DOOR_WRITE = true, FIX_TRAILS = true, FIX_SEED_TRAILS = true,
    FIX_EXACT_SEED = true, FIX_ADOPT_CHAIN = true, GUARD_UNGOVERNED = true, GUARD_DESCENDS = true,
    GUARD_SWEEP = true, GUARD_SWEEP_ERRORS = false, GUARD_SWEEP_FRESH = true,
    HOPS = 32, FIX_BOUND = true, FIX_SEED_BOUND = true, FIX_SWEEP_SEEDS = true, FIX_SEED_GOVERNED = true, GUARD_ADVANCE_LEASE = true).*
}

// The sweep runs on a stale check that says the repository is ungoverned
// after governance went on.
module sweepStaleOnly {
  import gitcache(FIX_NO_DOOR_WRITE = true, FIX_TRAILS = true, FIX_SEED_TRAILS = true,
    FIX_EXACT_SEED = true, FIX_ADOPT_CHAIN = true, GUARD_UNGOVERNED = true, GUARD_DESCENDS = true,
    GUARD_SWEEP = true, GUARD_SWEEP_ERRORS = true, GUARD_SWEEP_FRESH = false,
    HOPS = 32, FIX_BOUND = true, FIX_SEED_BOUND = true, FIX_SWEEP_SEEDS = true, FIX_SEED_GOVERNED = true, GUARD_ADVANCE_LEASE = true).*
}

// The bound and the seed rules all off, with HOPS = 2: a cache more than
// HOPS behind strands writes, violating noStrand, and a row without a
// manifest can be seeded by a legacy push made after governance, violating
// noLateServe.
module boundAndSeedRulesOff {
  import gitcache(FIX_NO_DOOR_WRITE = true, FIX_TRAILS = true, FIX_SEED_TRAILS = true,
    FIX_EXACT_SEED = true, FIX_ADOPT_CHAIN = true, GUARD_UNGOVERNED = true, GUARD_DESCENDS = true,
    GUARD_SWEEP = true, GUARD_SWEEP_ERRORS = true, GUARD_SWEEP_FRESH = true,
    HOPS = 2, FIX_BOUND = false, FIX_SEED_BOUND = false, FIX_SWEEP_SEEDS = false, FIX_SEED_GOVERNED = false, GUARD_ADVANCE_LEASE = true).*
}

// The bound within reach (HOPS = 2): the fixed code satisfies safety.
module fixedNearBound {
  import gitcache(FIX_NO_DOOR_WRITE = true, FIX_TRAILS = true, FIX_SEED_TRAILS = true,
    FIX_EXACT_SEED = true, FIX_ADOPT_CHAIN = true, GUARD_UNGOVERNED = true, GUARD_DESCENDS = true,
    GUARD_SWEEP = true, GUARD_SWEEP_ERRORS = true, GUARD_SWEEP_FRESH = true,
    HOPS = 2, FIX_BOUND = true, FIX_SEED_BOUND = true, FIX_SWEEP_SEEDS = true, FIX_SEED_GOVERNED = true, GUARD_ADVANCE_LEASE = true).*
}

// Lands that lose their cache writes leave the cache past the bound: every
// later write is refused. Violates noStrand.
module pastBoundOnly {
  import gitcache(FIX_NO_DOOR_WRITE = true, FIX_TRAILS = true, FIX_SEED_TRAILS = true,
    FIX_EXACT_SEED = true, FIX_ADOPT_CHAIN = true, GUARD_UNGOVERNED = true, GUARD_DESCENDS = true,
    GUARD_SWEEP = true, GUARD_SWEEP_ERRORS = true, GUARD_SWEEP_FRESH = true,
    HOPS = 2, FIX_BOUND = false, FIX_SEED_BOUND = false, FIX_SWEEP_SEEDS = true, FIX_SEED_GOVERNED = true, GUARD_ADVANCE_LEASE = true).*
}

// The enable leaves a row with no manifest alone: once governed, the first
// load refuses the legacy push the cache holds. Violates noStrand.
module unseededEnableOnly {
  import gitcache(FIX_NO_DOOR_WRITE = true, FIX_TRAILS = true, FIX_SEED_TRAILS = true,
    FIX_EXACT_SEED = true, FIX_ADOPT_CHAIN = true, GUARD_UNGOVERNED = true, GUARD_DESCENDS = true,
    GUARD_SWEEP = true, GUARD_SWEEP_ERRORS = true, GUARD_SWEEP_FRESH = true,
    HOPS = 32, FIX_BOUND = true, FIX_SEED_BOUND = true, FIX_SWEEP_SEEDS = false, FIX_SEED_GOVERNED = true, GUARD_ADVANCE_LEASE = true).*
}

// The load seeds a governed empty row from any cache: violates noLateServe.
module seedGovernedOnly {
  import gitcache(FIX_NO_DOOR_WRITE = true, FIX_TRAILS = true, FIX_SEED_TRAILS = true,
    FIX_EXACT_SEED = true, FIX_ADOPT_CHAIN = true, GUARD_UNGOVERNED = true, GUARD_DESCENDS = true,
    GUARD_SWEEP = true, GUARD_SWEEP_ERRORS = true, GUARD_SWEEP_FRESH = true,
    HOPS = 32, FIX_BOUND = true, FIX_SEED_BOUND = true, FIX_SWEEP_SEEDS = true, FIX_SEED_GOVERNED = false, GUARD_ADVANCE_LEASE = true).*
}

// The advance's PUT outside its lease's `protect` can
// write the cache after deletion froze the inventory, violating
// noWriteAfterFreeze.
module unleasedAdvanceOnly {
  import gitcache(FIX_NO_DOOR_WRITE = true, FIX_TRAILS = true, FIX_SEED_TRAILS = true,
    FIX_EXACT_SEED = true, FIX_ADOPT_CHAIN = true, GUARD_UNGOVERNED = true, GUARD_DESCENDS = true,
    GUARD_SWEEP = true, GUARD_SWEEP_ERRORS = true, GUARD_SWEEP_FRESH = true,
    HOPS = 2, FIX_BOUND = true, FIX_SEED_BOUND = true, FIX_SWEEP_SEEDS = true, FIX_SEED_GOVERNED = true, GUARD_ADVANCE_LEASE = false).*
}
