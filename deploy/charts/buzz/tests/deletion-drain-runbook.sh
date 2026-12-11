#!/usr/bin/env bash
# The upgrade runbook (deploy/charts/buzz/README.md, "Required stop before the
# build that replaces the community write fence lock") must find every drain
# Job, including one made from a template that had no Job labels and that has
# no pod or lease yet. Two checks:
#
# 1. The rendered CronJob labels the Jobs it creates, so later Jobs match
#    `kubectl get jobs -l`.
# 2. The runbook's owner-based stop script picks an unlabelled Job with no pod,
#    and nothing else, against a stand-in `kubectl`, and it fails (rather than
#    reading "nothing found") when a `kubectl get` fails.
set -euo pipefail

chart="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
readme="$chart/README.md"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

# 1. Rendered labels.
rendered="$(helm template rel "$chart" \
  --set relayUrl=wss://buzz.example.com \
  --set ownerPubkey=0000000000000000000000000000000000000000000000000000000000000000 \
  --set externalPostgresql.url=postgres://u:p@h:5432/d \
  --set externalRedis.url=redis://h:6379 \
  --set s3.endpoint=https://s3.example.com \
  --set s3.bucket=b --set s3.accessKey=k --set s3.secretKey=s \
  --set operatorJobs.deletionDrain.enabled=true \
  --show-only templates/deletion-drain-cronjob.yaml)"
job_labels="$(printf '%s\n' "$rendered" | awk '
  /^  jobTemplate:/ {in_jt=1; next}
  in_jt && /^    metadata:/ {in_meta=1; next}
  in_meta && /^    spec:/ {exit}
  in_meta {print}')"
for expected in 'app.kubernetes.io/component: deletion-drain' 'app.kubernetes.io/instance: rel' 'app.kubernetes.io/name: buzz'; do
  printf '%s\n' "$job_labels" | grep -q "$expected" || {
    echo "jobTemplate.metadata.labels lacks '$expected'" >&2
    exit 1
  }
done

# 2. The runbook's step-2 script, taken from the README so the two cannot
#    drift, run against a stand-in `kubectl`.
script="$work/stop.sh"
awk '/^   set -euo pipefail/{f=1} f{last=($0 ~ /^   echo "no drain Job or pod is left"/); sub(/^   /, ""); print; if (last) exit}' "$readme" \
  | sed 's/<release>/rel/g' > "$script"
grep -q 'no drain Job or pod is left' "$script" || { echo "the runbook's stop script is missing from the README" >&2; exit 1; }
grep -q 'kubectl patch cronjob "\$CRON" -p' "$readme" || { echo "the runbook does not suspend the CronJob" >&2; exit 1; }

mkdir "$work/bin"
cat > "$work/bin/kubectl" <<'KUBECTL'
#!/usr/bin/env bash
# A cluster with: a Job from the pre-upgrade template (no labels, no pod, no
# lease), a labelled Job of the same CronJob, and another CronJob's Job.
# STATE holds the Jobs; a delete removes them. FAIL_GET_JOBS_CALL=n makes the
# nth `get jobs` fail; FAIL_GET_PODS=1 makes every `get pods` fail.
calls="$STATE.calls"
case "$1 $2" in
  "get jobs")
    echo x >> "$calls"
    n="$(wc -l < "$calls" | tr -d ' ')"
    if [ "${FAIL_GET_JOBS_CALL:-0}" = "$n" ]; then
      echo "Unable to connect to the server: i/o timeout" >&2
      exit 1
    fi
    case " $* " in
      # Only the Job made from the current template has labels.
      *" -l "*) grep '2932' "$STATE" || true ;;
      *) cat "$STATE" ;;
    esac
    ;;
  "get pods")
    if [ "${FAIL_GET_PODS:-0}" = 1 ]; then
      echo "pods is forbidden" >&2
      exit 1
    fi
    ;;
  "delete job")
    shift 2
    for job in "$@"; do
      case "$job" in --*) continue ;; esac
      echo "$job" >> "$DELETED"
      grep -v "^$job " "$STATE" > "$STATE.new" || true
      mv "$STATE.new" "$STATE"
    done
    ;;
  *) echo "unexpected kubectl call: $*" >&2; exit 1 ;;
esac
KUBECTL
chmod +x "$work/bin/kubectl"

export DELETED="$work/deleted" STATE="$work/state"
reset_cluster() {
  : > "$DELETED"
  : > "$STATE.calls"
  printf '%s\n' \
    'rel-buzz-deletion-drain-2931 rel-buzz-deletion-drain' \
    'rel-buzz-deletion-drain-2932 rel-buzz-deletion-drain' \
    'other-report-77 other-report' > "$STATE"
}
run_script() { PATH="$work/bin:$PATH" bash "$script" > "$work/out" 2> "$work/err"; }

# Healthy cluster: both Jobs go, the other CronJob's Job stays, and the
# verification passes.
reset_cluster
run_script || { echo "the runbook script failed on a healthy cluster:" >&2; cat "$work/err" >&2; exit 1; }
expected=$'rel-buzz-deletion-drain-2931\nrel-buzz-deletion-drain-2932'
actual="$(cat "$DELETED")"
if [ "$actual" != "$expected" ]; then
  echo "the runbook deleted:" >&2
  printf '%s\n' "$actual" >&2
  exit 1
fi

# A failed listing must fail the script, never read as an empty list.
expect_failure() {
  label="$1"
  if run_script; then
    echo "the runbook script succeeded although $label" >&2
    exit 1
  fi
}
reset_cluster
FAIL_GET_JOBS_CALL=1 expect_failure "the first Job listing failed"
[ ! -s "$DELETED" ] || { echo "the runbook deleted Jobs after a failed listing" >&2; exit 1; }
reset_cluster
FAIL_GET_JOBS_CALL=2 expect_failure "the verification's Job listing failed"
reset_cluster
FAIL_GET_PODS=1 expect_failure "the pod listing failed"

# Anything left over fails the verification: a Job that survives its delete.
reset_cluster
mv "$work/bin/kubectl" "$work/bin/kubectl.real"
cat > "$work/bin/kubectl" <<'KUBECTL'
#!/usr/bin/env bash
[ "$1 $2" = "delete job" ] && exit 0
exec "$(dirname "$0")/kubectl.real" "$@"
KUBECTL
chmod +x "$work/bin/kubectl"
expect_failure "a drain Job was left behind"
mv "$work/bin/kubectl.real" "$work/bin/kubectl"

echo "ok: labels rendered; the runbook selects the unlabelled Job and no other, and stops on a failed listing"
