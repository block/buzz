#!/usr/bin/env bash
# Model-checks the Git-on-object-storage protocol (docs/git-on-object-storage.md),
# the governance of Git repositories (GitGovernance.tla), how a governed push
# lands (GitGovernanceLand.tla), that the landing refines both
# (MCGitGovernanceLand.tla), LiveKit huddle authority
# (docs/livekit-huddles.md), and NIP-FI virtual issuer policy.
#
#   docs/spec/check.sh            run the whole suite
#   docs/spec/check.sh NAME...    run only the exact check names given
#                                 (livekit selects one configuration)
#                                 unknown name: exit status 2
#
# The suite has two halves.  The protocol as specified must satisfy every
# property.  Each seeded design error must violate the property named for it;
# a seeded error that goes undetected fails the suite, because it would mean
# the properties do not constrain that part of the design.
# A last check asserts that a behavior of interest never occurs and must be
# violated too, which shows the model reaches that behavior.
#
# Environment:
#   TLA2TOOLS_JAR   path to tla2tools.jar (default: downloaded next to this file)
#   TLC_OUT         directory for TLC output and counterexamples (default: temp)
#   TLC_WORKERS     TLC worker threads (default: auto)
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)

# Reject names that are not checks before doing any work.  Otherwise a
# misspelled name selects nothing and the run reports success without having
# checked anything.  The names are read from the `check` lines of this file.
known=$({ echo refdb; sed -nE 's/^([fglm]?check|livekit) +([a-z0-9-]+) .*/\2/p' "$here/$(basename "$0")"; })
for name in "$@"; do
  if ! printf '%s\n' "$known" | grep -qxF -- "$name"; then
    echo "error: unknown check '$name'" >&2
    echo "known checks: $(printf '%s' "$known" | tr '\n' ' ')" >&2
    exit 2
  fi
done
cd "$here"

TLC_VERSION=1.7.4
TLC_SHA256=936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88
jar=${TLA2TOOLS_JAR:-$here/tla2tools.jar}
out=${TLC_OUT:-$(mktemp -d "${TMPDIR:-/tmp}/buzz-tlc.XXXXXX")}
workers=${TLC_WORKERS:-auto}
mkdir -p "$out"

sha256() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | cut -d' ' -f1
  else shasum -a 256 "$1" | cut -d' ' -f1; fi
}

if [ ! -f "$jar" ]; then
  echo "fetching TLC $TLC_VERSION"
  curl -fsSL -o "$jar.part" \
    "https://github.com/tlaplus/tlaplus/releases/download/v$TLC_VERSION/tla2tools.jar"
  mv "$jar.part" "$jar"
fi
if [ "$(sha256 "$jar")" != "$TLC_SHA256" ]; then
  echo "error: $jar is not TLC $TLC_VERSION (sha256 mismatch)" >&2
  exit 2
fi

failures=0
selected=("$@")

wanted() {
  [ ${#selected[@]} -eq 0 ] && return 0
  local n
  for n in "${selected[@]}"; do [ "$n" = "$1" ] && return 0; done
  return 1
}

# tlc NAME MODULE CONFIG -> writes $out/NAME.txt, prints "<verdict> <states>"
#   verdict: "pass", "violated:<property>", or "error"
tlc() {
  local name=$1 module=$2 config=$3 log="$out/$1.txt" verdict states
  # The default heap, 25% of RAM, is only about 4 GB on a 16 GB hosted runner.
  java -XX:+UseParallelGC -XX:MaxRAMPercentage=75 -cp "$jar" \
    tlc2.TLC -workers "$workers" -deadlock \
    -metadir "$out/$name.meta" -config "$config" "$module" >"$log" 2>&1 || true
  rm -rf "$out/$name.meta"
  if grep -q "Model checking completed. No error has been found." "$log"; then
    verdict=pass
  elif grep -q "Error: Invariant .* is violated" "$log"; then
    verdict="violated:$(sed -n 's/^Error: Invariant \(.*\) is violated.*/\1/p' "$log" | head -1)"
  elif grep -q "Error: Action property .* of module GitRefDB is violated" "$log"; then
    # The refinement: a step that is not a step of the abstract specification.
    verdict="violated:Refines"
  elif grep -q "Error: Action property .* is violated" "$log"; then
    verdict="violated:$(sed -n 's/^Error: Action property \(.*\) is violated.*/\1/p' "$log" | head -1)"
  elif grep -q "Error: Temporal properties were violated" "$log"; then
    # TLC does not name the temporal property; callers check only one.
    verdict=violated:temporal
  else
    verdict=error
    tail -n 30 "$log" >&2 # name the cause (out of memory, disk, crash) in the job log
  fi
  states=$(sed -n 's/^\([0-9,]*\) states generated, \([0-9,]*\) distinct states found.*/\2/p' "$log" | tail -1)
  echo "$verdict ${states:-?}"
}

# check NAME EXPECT [sed-expression...]
#   EXPECT is "pass" or the property the configuration must violate.
#   The sed expressions rewrite MCGitOnObjectStore.cfg into this configuration.
check() {
  local name=$1 expect=$2 cfg="$out/$1.cfg" e result verdict states start
  local args=(-e '/^\\\*/d') # drop the comment header of the base configuration
  shift 2
  wanted "$name" || return 0
  for e in "$@"; do args+=(-e "$e"); done
  if [ "$expect" != pass ]; then
    # Check only the property this seeded error is expected to violate, so
    # the verdict names it whatever else the error also breaks.  The state
    # view is dropped: its justification (MCGitOnObjectStore.tla) holds for
    # the protocol as specified, and under a seeded error it can hide the
    # violation (it hides a deleted pack that no manifest in use lists yet).
    args+=(-e '/^INVARIANT /d' -e '/^PROPERTY /d' -e '/^VIEW /d')
  fi
  sed "${args[@]}" MCGitOnObjectStore.cfg >"$cfg"
  case "$expect" in
    pass) ;;
    Refines | ParentIsPredecessor) echo "PROPERTY $expect" >>"$cfg" ;;
    *) echo "INVARIANT $expect" >>"$cfg" ;;
  esac
  start=$(date +%s)
  result=$(tlc "$name" MCGitOnObjectStore.tla "$cfg")
  verdict=${result% *}; states=${result#* }
  report "$name" "$expect" "$verdict" "$states" $(( $(date +%s) - start ))
}

# livekit NAME EXPECT [sed-expression...]
#   As check, for MCLiveKitHuddle.cfg.  EXPECT is "pass", an invariant, or
#   one of the temporal properties Eviction and Retirement.
livekit() {
  local name=$1 expect=$2 cfg="$out/$1.cfg" e result verdict start
  local args=(-e '/^\\\*/d')
  shift 2
  wanted "$name" || return 0
  for e in "$@"; do args+=(-e "$e"); done
  if [ "$expect" != pass ]; then args+=(-e '/^INVARIANT /d' -e '/^PROPERTY /d'); fi
  sed "${args[@]}" MCLiveKitHuddle.cfg >"$cfg"
  case "$expect" in
    pass) ;;
    # TypeOK stays: fairness over Minted is sound only while it holds.
    ConvergesAfterRestore) echo "PROPERTY $expect" >>"$cfg" ;;
    Eviction | Retirement) printf 'INVARIANT TypeOK\nPROPERTY %s\n' "$expect" >>"$cfg" ;;
    *) echo "INVARIANT $expect" >>"$cfg" ;;
  esac
  start=$(date +%s)
  result=$(tlc "$name" MCLiveKitHuddle.tla "$cfg")
  verdict=${result% *}
  # Only $expect was checked, so a temporal violation is a violation of it.
  [ "$verdict" = violated:temporal ] && verdict="violated:$expect"
  report "$name" "$expect" "$verdict" "${result#* }" $(( $(date +%s) - start ))
}

# temporal NAME MODULE: is the definition of NAME in MODULE an action
# property ([][...]_vars) rather than a state predicate?  The definition is
# its first line and the indented lines that follow it.
temporal() {
  awk -v name="$1" '
    $0 ~ "^" name " ==" { inside = 1; print; next }
    inside && /^[ \t]/ { print; next }
    { inside = 0 }' "$2" | grep -q "\]_vars"
}

# gcheck NAME EXPECT SCENARIO [FAULT]
#   A check of GitGovernance: MCGitGovernance.cfg with the scenario and, if
#   given, the seeded error; EXPECT as for check.
gcheck() {
  local name=$1 expect=$2 scenario=$3 fault=${4:-} cfg="$out/$1.cfg" result start
  local args=(-e '/^\\\*/d' -e "s/Scenario = \"authority\"/Scenario = \"$scenario\"/")
  wanted "$name" || return 0
  [ -n "$fault" ] && args+=(-e "s/Faults = {}/Faults = {\"$fault\"}/")
  [ "$expect" != pass ] && args+=(-e '/^INVARIANT /d' -e '/^PROPERTY /d')
  sed "${args[@]}" MCGitGovernance.cfg >"$cfg"
  if [ "$expect" != pass ]; then
    if temporal "$expect" GitGovernance.tla || temporal "$expect" MCGitGovernance.tla; then
      echo "PROPERTY $expect" >>"$cfg"
    else
      echo "INVARIANT $expect" >>"$cfg"
    fi
  fi
  start=$(date +%s)
  result=$(tlc "$name" MCGitGovernance.tla "$cfg")
  report "$name" "$expect" "${result% *}" "${result#* }" $(( $(date +%s) - start ))
}

# lcheck NAME EXPECT [sed-expression...]
#   A check of GitGovernanceLand: GitGovernanceLand.cfg rewritten by the
#   expressions; EXPECT as for check.
lcheck() {
  local name=$1 expect=$2 cfg="$out/$1.cfg" e result start
  local args=(-e '/^\\\*/d')
  shift 2
  wanted "$name" || return 0
  for e in "$@"; do args+=(-e "$e"); done
  [ "$expect" != pass ] && args+=(-e '/^INVARIANT /d' -e '/^PROPERTY /d')
  sed "${args[@]}" GitGovernanceLand.cfg >"$cfg"
  if [ "$expect" != pass ]; then
    if temporal "$expect" GitGovernanceLand.tla; then
      echo "PROPERTY $expect" >>"$cfg"
    else
      echo "INVARIANT $expect" >>"$cfg"
    fi
  fi
  start=$(date +%s)
  result=$(tlc "$name" GitGovernanceLand.tla "$cfg")
  report "$name" "$expect" "${result% *}" "${result#* }" $(( $(date +%s) - start ))
}

# mcheck NAME EXPECT [sed-expression...]
#   A check of the refinement in MCGitGovernanceLand.tla; EXPECT as for
#   check.  A seeded check keeps only the property it names, so any
#   violation TLC reports is of that property.
mcheck() {
  local name=$1 expect=$2 cfg="$out/$1.cfg" e result verdict start
  local args=(-e '/^\\\*/d')
  shift 2
  wanted "$name" || return 0
  for e in "$@"; do args+=(-e "$e"); done
  [ "$expect" != pass ] && args+=(-e '/^INVARIANT /d' -e '/^PROPERTY /d')
  sed "${args[@]}" MCGitGovernanceLand.cfg >"$cfg"
  [ "$expect" != pass ] && echo "PROPERTY $expect" >>"$cfg"
  start=$(date +%s)
  result=$(tlc "$name" MCGitGovernanceLand.tla "$cfg")
  case "$result" in violated:*) verdict="violated:$expect" ;; *) verdict=${result%% *} ;; esac
  report "$name" "$expect" "$verdict" "${result##* }" $(( $(date +%s) - start ))
}

report() {
  local name=$1 expect=$2 verdict=$3 states=$4 secs=$5 want status
  if [ "$expect" = pass ]; then want=pass; else want="violated:$expect"; fi
  if [ "$verdict" = "$want" ]; then status=ok; else status=FAIL; failures=$((failures + 1)); fi
  printf '%-4s %-22s expected %-34s got %-34s %12s states %4ss\n' \
    "$status" "$name" "$want" "$verdict" "$states" "$secs"
}

# Substitutions.
ONE_CLIENT='s/Clients = {c1, c2}/Clients = {c1}/'
THREE_CLIENTS='s/Clients = {c1, c2}/Clients = {c1, c2, c3}/'
ONE_REF='s/Refs = {main, dev}/Refs = {main}/'
TWO_OBJECTS='s/Oids = {o1}/Oids = {o1, o2}/'
NO_SETTER='s/HasSetter = TRUE/HasSetter = FALSE/'
READER='s/HasReader = FALSE/HasReader = TRUE/'
STALE='s/StaleClients = FALSE/StaleClients = TRUE/'
PARENT='s/ParentLinks = FALSE/ParentLinks = TRUE/'
VERSION='s/EtagMode = "content"/EtagMode = "version"/'
CONSTANT_ETAG='s/EtagMode = "content"/EtagMode = "constant"/'
LEGACY='s/Decision = "ground-truth"/Decision = "legacy"/'
REPORT='s/Decision = "ground-truth"/Decision = "report"/'
NO_VIEW='/^VIEW /d'
NO_CRASH='s/GitMayCrash = TRUE/GitMayCrash = FALSE/'
fault() { echo "s/Faults = {}/Faults = {\"$1\"}/"; }

echo "TLC output: $out"
echo
echo "The abstract specification"
if wanted refdb; then
  start=$(date +%s)
  result=$(tlc refdb GitRefDB.tla GitRefDB.cfg)
  report refdb pass "${result% *}" "${result#* }" $(( $(date +%s) - start ))
fi

echo
echo "The protocol as specified (must satisfy every property)"
check push            pass
check objects         pass "$ONE_CLIENT" "$TWO_OBJECTS" "$NO_SETTER" "$READER"
check three-clients   pass "$THREE_CLIENTS" "$ONE_REF" "$NO_SETTER"
check stale-commands  pass "$ONE_CLIENT" "$STALE" "$TWO_OBJECTS" "$NO_SETTER"
check parent-links    pass "$PARENT" "$NO_SETTER"
check version-etag    pass "$VERSION" "$NO_SETTER"
check no-view         pass "$NO_VIEW" "$NO_SETTER"

echo
echo "Seeded design errors (each must violate the property named)"
check legacy-unauthorized  PublishIsAuthorizedChange "$LEGACY" "$NO_SETTER" "$NO_CRASH"
check legacy-silent-drop   NoSilentDrop              "$LEGACY" "$NO_SETTER" "$NO_CRASH"
check legacy-crash-drop    NoSilentDrop              "$LEGACY" "$NO_SETTER"
check legacy-refinement    Refines                   "$LEGACY" "$NO_SETTER"
check report-unauthorized  PublishIsAuthorizedChange "$REPORT" "$NO_SETTER" "$NO_CRASH"
check report-crash-drop    NoSilentDrop              "$REPORT" "$NO_SETTER"
check report-refinement    Refines                   "$REPORT" "$NO_SETTER"
check no-hook              PublishIsAuthorizedChange "$(fault no-hook)" "$NO_SETTER"
check no-cas-guard         Refines                   "$(fault no-cas-guard)" "$NO_SETTER"
check stale-base           Refines                   "$(fault stale-base)" "$NO_SETTER"
check stale-base-chain     ParentIsPredecessor       "$(fault stale-base)" "$NO_SETTER" "$PARENT"
check constant-etag        Refines                   "$CONSTANT_ETAG" "$NO_SETTER"
check constant-etag-setter Refines                   "$CONSTANT_ETAG" "$ONE_CLIENT"
check ack-before-cas       Refines                   "$(fault ack-before-cas)" "$NO_SETTER"
check cas-before-upload    Fence                     "$(fault cas-before-upload)" "$NO_SETTER"
check gc-pending-upload    Fence                     "$(fault gc)" "$ONE_CLIENT" "$TWO_OBJECTS" "$NO_SETTER"
check gc-reader            ReaderComplete            "$(fault gc)" "$ONE_CLIENT" "$TWO_OBJECTS" "$NO_SETTER" "$READER"
check drop-parent-packs    PublishedClosed           "$(fault drop-parent-packs)" "$ONE_CLIENT" "$TWO_OBJECTS" "$NO_SETTER"
check no-connectivity      PublishedClosed           "$(fault no-connectivity)" "$ONE_CLIENT" "$TWO_OBJECTS" "$NO_SETTER"

echo
echo "Coverage (a behavior of the protocol as specified that must be reachable)"
check relayed-ok           NeverRelaysOk             "$NO_SETTER"

# LiveKit huddle authority.  The full configuration checks the safety
# invariants over two communities.  Liveness, leaves, deadlines and the
# liveness faults use one community.  That loses nothing: TypeOK, checked over
# two, puts every seat in its own admission's community, and ValidIn reads only
# that community, so a second community cannot change whether a seat is swept.
# Restarts are checked twice: liveness with one human, and safety with two, so
# a non-owner human still meets a restart.  Separation under restart is argued,
# not checked: one community cannot leak, and Restart only removes seats.
MAIN_SWEEP='s/^SPECIFICATION Spec$/SPECIFICATION MainSweepSpec/; s/^INVARIANT Safety$/INVARIANT NoMainEvictionOfValidSeatAtJudgment/'
ONE_COMMUNITY='s/Communities = {c1, c2}/Communities = {c1}/'
RESTART='s/MaxRestarts = 0/MaxRestarts = 1/'
HISTORY='s/History = FALSE/History = TRUE/'
LEAVES='s/Leaves = FALSE/Leaves = TRUE/'
ONE_HUMAN='s/Humans = {h1, h2}/Humans = {h1}/'
SAFETY_ONLY='/^PROPERTY /d'
SNAPSHOTS='s/^SPECIFICATION Spec$/SPECIFICATION SnapshotSpec/'
MISSING_MAIN='s/SnapshotStartsMissing = FALSE/SnapshotStartsMissing = TRUE/'
SNAPSHOT_RECOVERY='s/^SPECIFICATION Spec$/SPECIFICATION SnapshotRecoverySpec/; s/^PROPERTY .*$/PROPERTY RecoversAfterCutoff/'
SNAPSHOT_SAFETY='s/^INVARIANT Safety$/INVARIANT SnapshotSafety/'
TIMEOUT='s/^SPECIFICATION Spec$/SPECIFICATION TimeoutSpec/; s/^INVARIANT Safety$/INVARIANT TimeoutGrantSafety/'
LATE_RESTORE='s/^SPECIFICATION Spec$/SPECIFICATION LateRestoreSpec/; /^INVARIANT /d; s/^PROPERTY .*$/PROPERTY ConvergesAfterRestore/'

echo
echo "LiveKit huddles as specified (must satisfy every property)"
livekit livekit                pass "$SAFETY_ONLY"
livekit livekit-restart        pass "$ONE_COMMUNITY" "$ONE_HUMAN" "$RESTART"
livekit livekit-restart-safety pass "$ONE_COMMUNITY" "$RESTART" "$SAFETY_ONLY"
livekit livekit-leave          pass "$ONE_COMMUNITY" "$ONE_HUMAN" "$LEAVES"
livekit livekit-sweep-main     pass "$MAIN_SWEEP" "$SAFETY_ONLY"
livekit livekit-sweep-renew    pass "$SNAPSHOTS" "$SAFETY_ONLY" "$SNAPSHOT_SAFETY"
livekit livekit-sweep-join     pass "$SNAPSHOTS" "$SAFETY_ONLY" "$SNAPSHOT_SAFETY" "$MISSING_MAIN"
livekit livekit-sweep-recovery pass "$SNAPSHOT_RECOVERY" "$SNAPSHOT_SAFETY"
livekit livekit-timeout        pass "$TIMEOUT" "$SAFETY_ONLY"
livekit livekit-timeout-reconcile pass "$LATE_RESTORE"

echo
echo "LiveKit seeded design errors (each must violate the property named)"
livekit livekit-client-community   MintAuthorized       "$(fault client-community)"
livekit livekit-room-no-community  CommunitySeparation  "$(fault room-no-community)"
livekit livekit-side-unscoped      CommunitySeparation  "$(fault side-unscoped)"
livekit livekit-empty-room         CommunitySeparation  "$(fault empty-room)"
livekit livekit-side-any-member    SidePublishOwnerOnly "$(fault side-any-member)"
livekit livekit-agent-publishes    SidePublishOwnerOnly "$(fault agent-publishes-side)"
livekit livekit-agent-hears-main   AgentDeafInMain      "$(fault agent-hears-main)"
livekit livekit-no-revocation      Eviction             "$(fault no-revocation)" "$ONE_COMMUNITY"
livekit livekit-single-remove      Eviction             "$(fault single-remove)" "$ONE_COMMUNITY"
livekit livekit-sweep-main-only    Eviction             "$(fault sweep-main-only)" "$ONE_COMMUNITY"
livekit livekit-webhook-authority  Eviction             "$(fault webhook-authority)" "$ONE_COMMUNITY"
livekit livekit-no-deadline        Retirement           "$(fault no-deadline)" "$ONE_COMMUNITY" "$ONE_HUMAN" "$LEAVES"
livekit livekit-side-agent-unbound Retirement           "$(fault side-agent-unbound)" "$ONE_COMMUNITY" "$ONE_HUMAN" "$LEAVES"
livekit livekit-renew-unchecked    Eviction             "$(fault renew-unchecked)" "$ONE_COMMUNITY" "$ONE_HUMAN" "$LEAVES"

echo
livekit livekit-sweep-stale-main-seat NoMainEvictionOfValidSeatAtJudgment "$MAIN_SWEEP" "$(fault sweep-stale-main-seat)"
livekit livekit-sweep-remove-fresh-main NoMainEvictionOfValidSeatAtJudgment "$MAIN_SWEEP" "$(fault sweep-remove-fresh-main)"
livekit livekit-sweep-stale-renew NoRenewalSkewRemoval "$SNAPSHOTS" "$(fault sweep-no-main-reread)"
livekit livekit-sweep-stale-join  NoMissingMainRemoval "$SNAPSHOTS" "$(fault sweep-no-main-reread)" "$MISSING_MAIN"
livekit livekit-sweep-stale-expiry NoStaleSideExpiryDenial "$SNAPSHOTS" "$(fault sweep-no-side-reread)"
livekit livekit-sweep-parallel NoFreshRenewalSkewRemoval "$SNAPSHOTS" "$(fault sweep-parallel-rereads)"
livekit livekit-timeout-publishes TimeoutGrantSafety "$TIMEOUT" "$(fault timeout-publishes)"
livekit livekit-timeout-renew-restores TimeoutGrantSafety "$TIMEOUT" "$(fault renew-restores)"
livekit livekit-timeout-no-reconcile ConvergesAfterRestore "$LATE_RESTORE" "$(fault skip-timeout-reconcile)"

echo
echo "LiveKit coverage (the races must be reachable)"
livekit livekit-sweep-main-unfenced NoMainRenewalAfterRecheckRemoval "$MAIN_SWEEP"
livekit livekit-timeout-late-restore NoLateRestore "$LATE_RESTORE"
livekit livekit-rejoin-race        NeverRejoinAfterRemove "$ONE_COMMUNITY" "$HISTORY"
livekit livekit-late-renew         RenewBeforeDeadline  "$ONE_COMMUNITY" "$ONE_HUMAN" "$LEAVES"
livekit livekit-sweep-unfenced    NoRemovalAfterMainRegisters "$SNAPSHOTS"

echo
echo "Governance as specified (must satisfy every property)"
gcheck gov-stored pass stored
gcheck gov-authority     pass authority
gcheck gov-review        pass review
gcheck gov-fresh-target  pass fresh
gcheck gov-stale-allowed pass staleok
gcheck gov-named-base    pass named
gcheck gov-check         pass check
gcheck gov-codeowners    pass owners
gcheck gov-rules         pass rules
gcheck gov-secrets       pass secrets
gcheck gov-reads         pass reads
gcheck gov-governance    pass governance
gcheck gov-roles         pass roles
gcheck gov-repush        pass repush
gcheck gov-alias         pass alias
gcheck gov-fence         pass fence
gcheck gov-attest        pass attest
gcheck gov-unattested    pass unattested
gcheck gov-cap           pass cap

echo
echo "Seeded governance errors (each must violate the property named)"
gcheck announcer-is-owner        LandsUnderCurrentAuthority    authority  announcer-is-owner
gcheck owner-borrows-agent-repo  LandsUnderCurrentAuthority    authority  owner-borrows-agent-repo
gcheck agent-uses-owner          LandsUnderCurrentAuthority    authority  agent-uses-owner
gcheck grant-uncapped            LandsUnderCurrentAuthority    authority  grant-uncapped
gcheck grant-cap-ignored         LandsUnderCurrentAuthority    cap        grant-cap-ignored
gcheck grant-cap-at-use-only     GrantCommandsAuthorized       cap        grant-cap-at-use-only
gcheck writer-reads              ReadsAreGovernedAndRecorded   cap        writer-reads
gcheck writer-owner-grants       ReadsAreGovernedAndRecorded   cap        writer-owner-grants
gcheck issue-by-nonowner GrantCommandsAuthorized stored issue-by-nonowner
gcheck revoke-by-outsider GrantCommandsAuthorized stored revoke-by-outsider
gcheck repo-admin-revokes-wildcard GrantCommandsAuthorized stored repo-admin-revokes-wildcard
gcheck grant-any-repo            LandsUnderCurrentAuthority    authority  grant-any-repo
gcheck grant-level-ignored       LandsUnderCurrentAuthority    authority  grant-level-ignored
gcheck owner-ban-ignored         LandsUnderCurrentAuthority    authority  owner-ban-ignored
gcheck authority-at-receive      LandsUnderCurrentAuthority    authority  authority-at-receive
gcheck unowned-agent-unattributed ReceiptsMatchDecisions authority unowned-agent-unattributed
gcheck owner-replaceable         OwnerPinned                   authority  owner-replaceable
gcheck no-receipt-on-refusal     ReceiptsMatchDecisions        authority  no-receipt-on-refusal
gcheck agent-is-own-principal    LandsUnderCurrentAuthority    review     agent-is-own-principal
gcheck self-approval             LandsUnderCurrentAuthority    review     self-approval
gcheck agent-approves            LandsUnderCurrentAuthority    review     agent-approves
gcheck evidence-drops-owner      LandsUnderCurrentAuthority    attest     evidence-drops-owner
gcheck unattested-approves       LandsUnderCurrentAuthority    unattested unattested-approves
gcheck ci-as-human               LandsUnderCurrentAuthority    review     ci-as-human
gcheck stale-approval            LandsUnderCurrentAuthority    review     stale-approval
gcheck evidence-any-repo         LandsUnderCurrentAuthority    review     evidence-any-repo
gcheck evidence-any-ref          LandsUnderCurrentAuthority    review     evidence-any-ref
gcheck eligibility-at-approve    LandsUnderCurrentAuthority    review     eligibility-at-approve
gcheck target-tip-ignored        LandsUnderCurrentAuthority    fresh      target-tip-ignored
gcheck named-tip-ignored         LandsUnderCurrentAuthority    named      target-tip-ignored
gcheck untrusted-check           LandsUnderCurrentAuthority    check      untrusted-check
gcheck trusted-for-any-check     LandsUnderCurrentAuthority    check      trusted-for-any-check
gcheck first-pass-wins           LandsUnderCurrentAuthority    check      first-pass-wins
gcheck codeowners-from-change    LandsUnderCurrentAuthority    owners     codeowners-from-change
gcheck skip-unknown              LandsUnderCurrentAuthority    rules      skip-unknown
gcheck repo-overrides-floor      LandsUnderCurrentAuthority    rules      repo-overrides-floor
gcheck branches-only             LandsUnderCurrentAuthority    rules      branches-only
gcheck tag-history-unguarded     GuardedHistoryKept            rules      branches-only
gcheck scan-tip-only             SecretsNeverShown             secrets    scan-tip-only
gcheck scan-governed-only        SecretsNeverShown             secrets    scan-governed-only
gcheck release-on-refusal        SecretsNeverShown             secrets    release-on-refusal
gcheck visible-before-scan       QuarantineHolds               secrets    visible-before-scan
gcheck evidence-shows-quarantine QuarantineHolds               secrets    evidence-shows-quarantine
gcheck any-ref-decides           LandsUnderCurrentAuthority    secrets    any-ref-decides
gcheck evidence-for-community    ReadsAreGovernedAndRecorded   reads      evidence-for-community
gcheck state-for-community       ReadsAreGovernedAndRecorded   reads      state-for-community
gcheck unrecorded-read           ReadsAreGovernedAndRecorded   reads      unrecorded-read
gcheck read-skips-owner-admission ReadsAreGovernedAndRecorded authority read-skips-owner-admission
gcheck archive-drops-record      RecordOnlyGrows               reads      archive-drops-record
gcheck archive-ignored          LandsUnderCurrentAuthority    reads      archive-ignored
gcheck repo-admin-floor          GovernanceByCurrentAuthority  governance repo-admin-floor
gcheck repo-admin-labels         GovernanceByCurrentAuthority  governance repo-admin-labels
gcheck head-by-maintainer        GovernanceByCurrentAuthority  governance head-by-maintainer
gcheck announcer-rebinds         GovernanceByCurrentAuthority  governance announcer-rebinds
gcheck bind-dest-by-grant        GovernanceByCurrentAuthority  governance bind-dest-by-grant
gcheck authority-at-sign         GovernanceByCurrentAuthority  governance authority-at-sign
gcheck channel-tags-protect      GovernedDocsOnlyByCommand     governance channel-tags-protect
gcheck freshness-window-only     CommandsApplyOnceWhereMeant   governance freshness-window-only
gcheck command-unbound           CommandsApplyOnceWhereMeant   governance command-unbound
gcheck unrecorded-governance     EveryGovernanceChangeRecorded governance unrecorded-governance
gcheck grant-admins-channel      RoleChangesByCurrentAuthority roles      grant-admins-channel
gcheck pusher-of-new-only        LandsUnderCurrentAuthority    repush     pusher-of-new-only
gcheck receipt-omits-evidence    ReceiptsMatchDecisions        review     receipt-omits-evidence
gcheck receipt-omits-checks      ReceiptsMatchDecisions        check      receipt-omits-checks
gcheck receipt-at-accept         ReceiptsMatchDecisions        fence      receipt-at-accept
gcheck receipt-at-publish        ReceiptsMatchDecisions        check      receipt-at-publish
gcheck unfenced-accept           RefsMoveOnlyByLanding         fence      unfenced-accept
gcheck ban-unfenced              ReservationsFenced            fence      ban-unfenced
gcheck fence-nominal             ReservationsFenced            fence      fence-nominal
gcheck abort-receipted           ReceiptsMatchDecisions        fence      abort-receipted
gcheck accept-after-expiry       LandsUnderCurrentAuthority    fence      authority-at-receive

echo
echo "Governance coverage (behaviors of the design that must be reachable)"
gcheck wildcard-land-revoked NeverStopsAfterWildcardLand stored
gcheck lands-reviewed      NeverLandsReviewed review
gcheck alias-creator-reviews NeverAliasCreatorReviews alias
gcheck lands-checked       NeverLandsChecked  check
gcheck lands-owned         NeverLandsOwned    owners
gcheck lands-by-agent      NeverLandsByAgent  review
gcheck lands-member-agent-no-grant NeverLandsByMemberAgentWithoutGrant authority
gcheck lands-grant-only-agent NeverLandsByGrantOnlyAgent fence
gcheck lands-over-lower-grant NeverLandsOverLowerGrant authority
gcheck lands-owner-outside NeverLandsWithOwnerOutside authority
gcheck lands-over-ceiling NeverLandsOverCeiling cap
gcheck lands-by-unowned-agent NeverLandsByUnownedAgent authority
gcheck reads-by-grant-only-agent NeverReadsByGrantOnlyAgent fence
gcheck reads-archived       NeverReadsArchived reads
gcheck rebinds             NeverRebinds       governance
gcheck owned-by-approval   NeverOwnedByApproval attest
gcheck stale-base-counts   NeverCountsOldBase staleok
gcheck lands-named-base    NeverLandsReviewed named
gcheck refuses-stale-target NeverRefusesStaleTarget named
gcheck aborts              NeverAborts               fence
gcheck publish-after-expiry NeverPublishesAfterExpiry fence
gcheck governs-while-reserved NeverGovernsWhileReserved fence

echo
echo "Landing a decision (protocol \"row\" is the design)"
LOCK='s/Protocol = "row"/Protocol = "lock"/'
NO_DEATH='s/MayCrash = TRUE/MayCrash = FALSE/'
NO_EXPIRY='s/Expiry = 1/Expiry = 9/'
lcheck land-row             pass
lcheck land-lock-ideal      pass                       "$LOCK" "$NO_DEATH" "$NO_EXPIRY"
lcheck land-lock-death      LandsUnderCurrentAuthority "$LOCK" "$NO_EXPIRY"
lcheck land-lock-unrecorded EveryLandRecorded          "$LOCK" "$NO_EXPIRY"
lcheck land-lock-expiry     LandsUnderCurrentAuthority "$LOCK" "$NO_DEATH"
lcheck unlocked-read        LandsUnderCurrentAuthority 's/Faults = {}/Faults = {"unlocked-read"}/'
lcheck expiry-at-read       LandsUnderCurrentAuthority 's/Faults = {}/Faults = {"expiry-at-read"}/'
lcheck blind-swap           NoLostUpdate               's/Faults = {}/Faults = {"blind-swap"}/'
lcheck land-reachable       NeverLands
lcheck commit-after-expiry  CommitsBeforeExpiry

echo
echo "The row protocol refines GitGovernance and GitRefDB"
mcheck refines-row                  pass
mcheck refines-unlocked-read        GovRefined   's/Faults = {}/Faults = {"unlocked-read"}/'
mcheck refines-expiry-at-read       GovRefined   's/Faults = {}/Faults = {"expiry-at-read"}/'
mcheck refines-blind-swap           GovRefined   's/Faults = {}/Faults = {"blind-swap"}/'
mcheck refines-blind-swap-refdb     RefDBRefined 's/Faults = {}/Faults = {"blind-swap"}/'
mcheck refines-publish-after-expiry GovNeverPublishesAfterExpiry
mcheck refines-aborts               GovNeverAborts

# fcheck NAME EXPECT [FAULT] [MODULE]
fcheck() {
  local name=$1 expect=$2 cfg="$out/$1.cfg" result start
  local module=${4:-NipFi}
  wanted "$name" || return 0
  if [ "$expect" = pass ]; then
    cp "$module.cfg" "$cfg"
  else
    sed -e '/^INVARIANT /d' -e "s/\"none\"/\"${3:-none}\"/" "$module.cfg" >"$cfg"
    echo "INVARIANT $expect" >>"$cfg"
  fi
  start=$(date +%s)
  result=$(tlc "$name" "$module.tla" "$cfg")
  report "$name" "$expect" "${result% *}" "${result#* }" $(( $(date +%s) - start ))
}

echo
echo "NIP-FI virtual issuer"
fcheck fi-policy     pass
fcheck fi-operator-edit AuthoritySeparated operator-edit
fcheck fi-member-edit AuthoritySeparated member-edit
fcheck fi-disabled-edit AuthoritySeparated disabled-edit
fcheck fi-community-switch AuthoritySeparated community-switch
fcheck fi-disabled-admit CommunityBound disabled-admit
fcheck fi-disabled-entry NoDisabledEntry
fcheck fi-disabled-live LiveTrustCurrent disabled-live
fcheck fi-disabled-release DeferredTrustCurrent disabled-release
fcheck fi-live-switch LiveTrustCurrent live-switch
fcheck fi-enqueue-switch LiveTrustCurrent enqueue-switch
fcheck fi-release-switch DeferredTrustCurrent release-switch
fcheck fi-read-admit StateAvailable unavailable
fcheck fi-read-live StateAvailable unavailable-live
fcheck fi-read-release StateAvailable unavailable-release
fcheck fi-link-release NoReleaseAfterLink
fcheck fi-replay     AuthoritySeparated replay
fcheck fi-owner-self SelfTrusted owner-conflict
fcheck fi-owner-agent DelegationTrusted owner-conflict
fcheck fi-owner-ok   NoMatchingOwner
fcheck fi-owner-link LiveTrustCurrent late-link
fcheck fi-pairing    SelfTrusted pairing
fcheck fi-client     SelfTrusted           client
fcheck fi-owner      DelegationTrusted     owner
fcheck fi-oa         DelegationTrusted     oa
fcheck fi-audience   CommunityBound        audience
fcheck fi-cross      CommunityBound        borrow
fcheck fi-membership MembershipIndependent grant
fcheck fi-live       LiveTrustCurrent      cached
fcheck fi-live-regrant LiveTrustCurrent    live-regrant
fcheck fi-expired    LiveTrustCurrent      expired
fcheck fi-deferred   DeferredTrustCurrent  snapshot
fcheck fi-self-ok    NoSelf
fcheck fi-agent-ok   NoAgent
fcheck fi-removal    NoRemoval
fcheck fi-after-expiry NoExecutionAfterExpiry
fcheck fi-regrant-ok   NoRegrant
fcheck fi-regrant      DeferredTrustCurrent  regrant
fcheck fi-permissions  MembershipIndependent permissions

fcheck fi-compat pass none NipFiCompatibility
fcheck fi-mixed Independent neighbor NipFiCompatibility
fcheck fi-fallback-empty OrdinaryResult fallback-empty NipFiCompatibility
fcheck fi-force-empty OrdinaryAdmission force-empty NipFiCompatibility
fcheck fi-ignore-scheme ExplicitResult ignore-scheme NipFiCompatibility
fcheck fi-repair Repair skip-repair NipFiCompatibility
fcheck fi-empty-missing NoMissingChange fallback-empty NipFiCompatibility
fcheck fi-empty-bearer NoBearerChange fallback-empty NipFiCompatibility
fcheck fi-off-explicit NoOffChange none NipFiCompatibility
fcheck fi-shadow-explicit NoShadowChange none NipFiCompatibility
fcheck fi-disabled-explicit NoUnmappedChange none NipFiCompatibility
fcheck fi-mapped-virtual NoNewIssuer none NipFiCompatibility
fcheck fi-unmapped-virtual NoVirtualOnly none NipFiCompatibility

fcheck fi-disconnect pass none NipFiDisconnect
fcheck fi-close-owner ScopedDisconnect owner NipFiDisconnect
fcheck fi-close-audio ScopedDisconnect audio NipFiDisconnect
fcheck fi-close-issuer ScopedDisconnect issuer NipFiDisconnect
fcheck fi-close-generation ScopedDisconnect generation NipFiDisconnect
fcheck fi-close-through ScopedDisconnect through NipFiDisconnect
fcheck fi-close-exact ScopedDisconnect exact NipFiDisconnect
fcheck fi-open-socket ImmediateRevocation open NipFiDisconnect
fcheck fi-peer-cache ImmediateRevocation cache NipFiDisconnect
fcheck fi-old-schedule ImmediateRevocation schedule NipFiDisconnect
fcheck fi-delayed-scan NoDelayedScan none NipFiDisconnect

echo
if [ "$failures" -ne 0 ]; then
  echo "$failures check(s) did not give the expected result; see $out"
  exit 1
fi
echo "all checks gave the expected result"
