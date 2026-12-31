#!/usr/bin/env bash
# Proves MultiTenantAuth.spthy and requires every seeded design error in its
# Git section (S9) to be caught.
#
#   docs/spec/check-tamarin.sh
#
# The model as specified must verify every lemma, in both relay settings:
# `git_legacy_root_proofs` off (the default build) and on (-D GIT_LEGACY_ROOT).
# Each seeded error must falsify the lemma named for it; one that does not
# fails the suite, because the lemma would not constrain that part of the
# design. A row marked `equivalent` records a seeded error that the model
# shows cannot matter, and fails if that ever changes.
#
# Needs tamarin-prover 1.12 and maude on PATH.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
model="$here/MultiTenantAuth.spthy"
out=$(mktemp -d "${TMPDIR:-/tmp}/buzz-tamarin.XXXXXX")
failures=0

# prove NAME DEFINES... -> prints "<lemma>: verified|falsified|other" lines
prove() {
  local name=$1; shift
  tamarin-prover --derivcheck-timeout=0 "$@" --prove "$model" >"$out/$name.txt" 2>&1 || true
  sed -n '/summary of summaries/,$p' "$out/$name.txt" \
    | sed -nE 's/^  ([a-z0-9_]+) \((all-traces|exists-trace)\): ([a-z]+).*/\1 \3/p'
}

# whole NAME FALSIFIED DEFINES...: every lemma verifies, except the one named
# FALSIFIED ("-" for none), which must be falsified in that setting.
whole() {
  local name=$1 falsified=$2; shift 2
  local res total bad
  res=$(prove "$name" "$@")
  total=$(printf '%s\n' "$res" | grep -c . || true)
  bad=$(printf '%s\n' "$res" | grep -v "^$falsified falsified\$" | grep -vc ' verified$' || true)
  if [ "$falsified" != - ] && ! printf '%s\n' "$res" | grep -qx "$falsified falsified"; then
    bad=$((bad + 1))
  fi
  if [ "$total" -gt 0 ] && [ "$bad" -eq 0 ]; then
    printf '  ok    %-28s %s lemmas as expected\n' "$name" "$total"
  else
    printf '  FAIL  %-28s %s lemmas, %s not as expected\n' "$name" "$total" "$bad"
    failures=$((failures + 1))
  fi
}

# seeded NAME EXPECT LEMMA DEFINES...: EXPECT is falsified or equivalent.
seeded() {
  local name=$1 expect=$2 lemma=$3; shift 3
  local got
  got=$(tamarin-prover --derivcheck-timeout=0 "$@" --prove="$lemma" "$model" 2>&1 \
    | sed -nE "s/^  $lemma \((all-traces|exists-trace)\): ([a-z]+).*/\2/p" || true)
  local want=falsified
  [ "$expect" = equivalent ] && want=verified
  if [ "$got" = "$want" ]; then
    printf '  ok    %-28s %s %s\n' "$name" "$lemma" "$got"
  else
    printf '  FAIL  %-28s %s %s, expected %s\n' "$name" "$lemma" "${got:-error}" "$want"
    failures=$((failures + 1))
  fi
}

echo "The model verifies"
whole model -
# With legacy repo-root proofs on, relay-side endpoint binding must fail and
# every other lemma (including Desktop handle scope) must still verify.
whole model-legacy-root git_relay_endpoint_binding_assumes_legacy_off -DGIT_LEGACY_ROOT

echo
echo "Each seeded error in S9 is caught"
seeded svc-unbound      falsified git_proofs_within_desktop_handle_scope -DMUT_GIT_SVC
seeded provider-any-repo falsified git_proofs_within_desktop_handle_scope -DMUT_GIT_REPO
seeded config-host      falsified git_proofs_within_desktop_handle_scope -DMUT_GIT_TENANT_HOST
seeded fi-unpaired      falsified git_proofs_within_desktop_handle_scope -DMUT_GIT_PAIRING
seeded expired-handle   falsified git_provider_refuses_after_handle_expiry -DMUT_GIT_HANDLE_EXPIRY
seeded fi-cached        falsified git_proofs_require_live_tenant_assertion -DMUT_GIT_FI_CACHE
seeded fi-any-audience  falsified git_proofs_require_live_tenant_assertion -DMUT_GIT_AUDIENCE
seeded deny-skipped     falsified git_proofs_not_after_deny -DMUT_GIT_DENY
seeded door-skipped     falsified git_admission_requires_door -DMUT_GIT_DOOR
seeded relay-svc-unbound falsified git_relay_endpoint_binding_assumes_legacy_off -DMUT_GIT_SVC
seeded relay-config-host falsified git_relay_endpoint_binding_assumes_legacy_off -DMUT_GIT_TENANT_HOST
seeded relay-method-unbound falsified git_relay_endpoint_binding_assumes_legacy_off -DMUT_GIT_METHOD
# The signed method checked against itself while `u` stays exact: the route
# fixes the method for each endpoint, so this cannot widen a Desktop handle's
# scope (relay-method-unbound above shows the relay check itself is live).
seeded method-unbound   equivalent git_proofs_within_desktop_handle_scope -DMUT_GIT_METHOD

echo
if [ "$failures" -ne 0 ]; then
  echo "$failures check(s) did not give the expected result; see $out"
  exit 1
fi
echo "all checks gave the expected result"
