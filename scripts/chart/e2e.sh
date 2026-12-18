#!/usr/bin/env bash
# Installs the chart into a namespace of its own and breaks things: scripts/chart/e2e.sh <context> [image:tag]
# The namespace irisqo-e2e must not exist; it is deleted at the end (KEEP=1 keeps it).
set -euo pipefail
cd "$(dirname "$0")/../.."
context=${1:?the kubectl context: orbstack, kind-kind}
image=${2:-irisqo:dev}
ns=irisqo-e2e
token=e2e-token-0123456789
server="app.kubernetes.io/component=server"
body="{\"url\": \"http://receiver.$ns.svc.cluster.local/echo?msg=hi\"}"
tmp=$(mktemp -d)

k() { kubectl --context "$context" -n $ns "$@"; }
step() { echo "== $*"; }
fail() { echo "FAIL: $*" >&2; exit 1; }
sql() { k exec deploy/postgres -- psql -h 127.0.0.1 -U postgres -qAtc "SET search_path TO irisqo" -c "$1"; }
# the chart, with the values given
release() {
  helm --kube-context "$context" -n $ns upgrade --install irisqo charts/irisqo --wait --timeout 1m \
    --set image.repository="${image%:*}",image.tag="${image##*:}",existingSecret=irisqo \
    --set replicaCount=2,dbConnections=12,shutdownTimeout=5 "$@" > /dev/null
}
# queues a job to the receiver, prints its id; the Service may start a moment after its pods are ready
job() {
  k exec deploy/receiver -- curl -sS --fail-with-body --retry 10 --retry-delay 1 --retry-connrefused "http://irisqo:8102/api/v1/jobs" \
    -H "Authorization: Bearer $token" -H 'Content-Type: application/json' \
    -d "$body" | sed -n 's/.*"id": *"\{0,1\}\([0-9]*\).*/\1/p'
}
# waits until only the 2 pods of the last rollout are left: the ones in preStop still take jobs, with the old options
settled() {
  for _ in $(seq 60); do
    pods=$(k get pod -l $server -o name)
    (($(wc -l <<< "$pods") != 2)) || return 0
    sleep 0.5
  done
  fail "not 2 pods: $pods"
}
# waits for the job to be processed, prints its status
status() {
  for _ in $(seq 60); do
    s=$(sql "SELECT status FROM processed WHERE id = $1")
    [[ -z "$s" ]] || { echo "$s"; return; }
    sleep 0.5
  done
  fail "job $1 is not processed"
}
# queues a job and compares how it ends
ends() { # status, what the job is
  id=$(job)
  got=$(status "$id")
  [[ "$got" == "$1" ]] || fail "the job $2 is $got, not $1"
}
first_pod() { k get pod -l $server -o jsonpath='{.items[0].metadata.name}'; }
cleanup() {
  code=$?
  rm -rf "$tmp"
  if ((code)); then
    k get pods,jobs || true
    k logs -l app.kubernetes.io/name=irisqo --prefix --tail 5 || true
  fi
  [[ -n "${KEEP:-}" ]] || kubectl --context "$context" delete namespace $ns --wait=false > /dev/null
  exit $code
}

kubectl --context "$context" create namespace $ns
trap cleanup EXIT
kubectl --context "$context" label namespace $ns pod-security.kubernetes.io/enforce=restricted > /dev/null
k create secret generic irisqo --from-literal=IRISQO_API_TOKEN=$token \
  --from-literal=IRISQO_DB_URL=postgres://postgres:e2e@postgres/postgres > /dev/null
k apply -f scripts/chart/stand.yaml > /dev/null
k rollout status deploy/postgres deploy/receiver --timeout 3m > /dev/null

step "an install migrates an empty database, and a private target is refused"
release
ends failed "to a private target"

step "an upgrade with allowTargets delivers the job to a Service of the cluster"
ip=$(k get service receiver -o jsonpath='{.spec.clusterIP}')
release --set "allowTargets={$ip}"
settled
ends completed "to an allowed target"

step "a rolling restart under load loses no request and no job"
k exec deploy/receiver -- sh -c "
  while [ ! -e /tmp/stop ]; do
    curl -s -m 10 -o /dev/null -w '%{http_code}\n' http://irisqo:8102/api/v1/jobs -H 'Authorization: Bearer $token' \
      -H 'Content-Type: application/json' -d '$body'
    sleep 0.02
  done" > "$tmp/codes" &
load=$!
k rollout restart deploy/irisqo > /dev/null
k rollout status deploy/irisqo --timeout 3m > /dev/null
settled
k exec deploy/receiver -- touch /tmp/stop
wait $load
sent=$(($(wc -l < "$tmp/codes")))
bad=$(grep -vc '^20[01]$' "$tmp/codes" || true)
((sent > 50 && bad == 0)) || fail "$bad of $sent requests failed"
for _ in $(seq 60); do
  # and the one of the step before
  completed=$(($(sql "SELECT count(*) FROM processed WHERE status = 'completed'") - 1))
  ((completed < sent)) || break
  sleep 0.5
done
((completed == sent)) || fail "$completed of $sent jobs completed"
echo "$sent jobs"

step "an unfinished request does not hold a pod until SIGKILL"
pod=$(first_pod)
pod_ip=$(k get pod "$pod" -o jsonpath='{.status.podIP}')
answer=$tmp/answer
: > "$answer"
k exec deploy/receiver -- sh -c "(printf 'POST /api/v1/jobs HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer $token\r\n\
Content-Type: application/json\r\nContent-Length: 100\r\nExpect: 100-continue\r\n\r\n'; sleep 60) | nc $pod_ip 8102" > "$answer" 2>&1 &
# the handler waits for the body
for _ in $(seq 20); do
  ! grep -q '100 Continue' "$answer" || break
  sleep 0.5
done
grep -q '100 Continue' "$answer" || fail "the request is not open: $(cat "$answer")"
start=$SECONDS
k delete pod "$pod" > /dev/null
took=$((SECONDS - start))
# preStop 5 + shutdownTimeout 5; the grace period is 45
((took >= 9 && took < 25)) || fail "the pod stopped in $took s"
echo "$took s"

step "without the database the pods, a new one too, are not ready and do not restart"
k rollout status deploy/irisqo --timeout 1m > /dev/null
k scale deploy/postgres --replicas 0 > /dev/null
k wait pod -l app=postgres --for=delete --timeout 1m > /dev/null
down=$SECONDS
k delete pod "$(first_pod)" > /dev/null
k wait pod -l $server --for=condition=Ready=false --timeout 1m > /dev/null
# past the 3 failures of the liveness probe
while ((SECONDS - down < 35)); do sleep 1; done
restarts=$(k get pod -l $server -o jsonpath='{.items[*].status.containerStatuses[0].restartCount}')
[[ "$restarts" == "0 0" ]] || fail "restarts: $restarts"

step "the database comes back, and the pods deliver again"
k scale deploy/postgres --replicas 1 > /dev/null
k rollout status deploy/postgres --timeout 1m > /dev/null
start=$SECONDS
k wait pod -l $server --for=condition=Ready --timeout 30s > /dev/null
echo "ready in $((SECONDS - start)) s"
ends completed "after the outage"
echo OK
