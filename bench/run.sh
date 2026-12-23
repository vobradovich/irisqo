#!/usr/bin/env bash
# The benchmarks of irisqo (README.md). The host needs bash and docker only.
#   run.sh <scenario> <S|M|L>     drain | enqueue | latency | storm | flows | kill9 | all
# REPS=3 repeats, DURATION=60 seconds of enqueue load and latency stream, OUT=results/<name> the directory of the numbers,
# VARIANTS="noop-1 http-3" only these variants, IRISQO_IMAGE=... a released image instead of this checkout.
set -euo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

scenario=${1:-}
size=${2:-}
case $scenario in drain | enqueue | latency | storm | flows | kill9) scenarios=$scenario ;;
  all)
    scenarios='storm drain enqueue latency flows'
    [ "$size" = S ] || scenarios+=' kill9' ;;
  *) sed -n '2,5s/^# *//p' run.sh; exit 1 ;;
esac
n=$(size "$size")
tpl=tpl_$n
reps=${REPS:-3}
duration=${DURATION:-60}
out=${OUT:-results/$(date +%Y-%m-%d)}
drain_timeout=${DRAIN_TIMEOUT:-1200}
tmp=$(mktemp -d)
rep=0 variant=- run_ok=1 failed=0

# one line a metric; report.sh makes the tables
put() { echo "$scenario,$variant,$size,$rep,$1,$2" >> "$out/raw.csv"; printf '  %s=%s' "$1" "$2"; }

fail() { run_ok=0; echo "  FAILED: $1"; }
# runs the check $2 (SQL, one boolean) and marks the run
check() { [ "$(sql bench -c "SELECT CASE WHEN ($2) THEN 1 ELSE 0 END")" = 1 ] || fail "$1"; }

wants() { [ -z "${VARIANTS:-}" ] || [[ " $VARIANTS " == *" $1 "* ]]; }

# a run starts from a copy of the template $1 and no irisqo; its number goes on from the runs already in the file
fresh() {
  dc rm -sf irisqo >/dev/null 2>&1
  sql postgres -c "DROP DATABASE IF EXISTS bench WITH (FORCE)" -c "CREATE DATABASE bench TEMPLATE $1 STRATEGY FILE_COPY"
  run_ok=1
  rep=$(awk -F, -v k="$scenario,$variant,$size" '$1","$2","$3 == k && $4 > m { m = $4 } END { print m + 1 }' "$out/raw.csv")
  put started 1 >/dev/null
  printf '%s %s %s #%s' "$scenario" "$variant" "$size" "$rep"
}

finish() { put ok "$run_ok"; echo; [ "$run_ok" = 1 ] || failed=1; }

# start <instances>: all of them registered, and the API answers
start() {
  local end=$((SECONDS + 60))
  dc up -d --no-build --scale irisqo="$1" irisqo
  until [ "$(sql bench -c "SELECT count(*) FROM instances WHERE version <> 'seed'")" -ge "$1" ] \
    && dc exec -T target wget -qO /dev/null http://irisqo:8102/ready 2>/dev/null; do
    if [ $SECONDS -ge $end ]; then echo "irisqo is not ready after 60 s"; dc logs --tail 20 irisqo; exit 1; fi
    sleep 0.2
  done
}

# load <jobs> <url> [flow] [retry json]: queues jobs with SQL in one transaction, as many rows as enqueue_v1 writes
load() {
  sql bench -v n="$1" -v url="$2" -v flow="${3:-}" -v retry="${4:-null}" <<'SQL'
WITH j AS (
    INSERT INTO jobs (meta, headers, body)
    SELECT jsonb_strip_nulls(jsonb_build_object('sink', CASE WHEN :'url' LIKE 'noop:%' THEN 'noop' ELSE 'http' END,
        'method', 'POST', 'url', :'url', 'flow_key', nullif(:'flow', ''), 'retry', :'retry'::jsonb, 'priority', 0)),
        '{"content-type": "application/json"}',
        convert_to(format('{"order_id": %s, "customer": "c-%s", "amount": 100, "currency": "EUR", "note": "a body of 100 bytes"}', g, g % 9973), 'UTF8')
    FROM generate_series(1, :n) AS g RETURNING id
), e AS (
    INSERT INTO enqueued (id) SELECT id FROM j WHERE :'flow' = ''
), w AS (
    INSERT INTO waiting (id, flow_key) SELECT id, :'flow' FROM j WHERE :'flow' <> ''
)
INSERT INTO history (id, attempt, kind) SELECT id, 0, CASE WHEN :'flow' = '' THEN 'enqueued' ELSE 'waiting' END FROM j;
SQL
}

IDLE="NOT EXISTS (SELECT 1 FROM enqueued) AND NOT EXISTS (SELECT 1 FROM claimed)
      AND NOT EXISTS (SELECT 1 FROM waiting) AND NOT EXISTS (SELECT 1 FROM scheduled)"

# until the condition $1; false after $2 seconds
wait_for() {
  local end=$((SECONDS + $2))
  until [ "$(sql bench -c "SELECT $1")" = t ]; do
    [ $SECONDS -lt $end ] || return 1
    sleep 0.5
  done
}
# the same, but a timeout fails the run; default: until the queue is empty
finished() { wait_for "${1:-$IDLE}" "${2:-$drain_timeout}" || fail "not finished in ${2:-$drain_timeout} s"; }

cpu() { dc exec -T "$1" sed -n 's/^usage_usec //p' /sys/fs/cgroup/cpu.stat; }
hits() { dc exec -T target wget -qO- http://127.0.0.1/stub_status | awk 'NR == 3 { print $3 }'; }
# what the Postgres container spends from meter to meter_stop: call it before the queries of the report
wal() { sql bench -c 'SELECT pg_current_wal_lsn(), wal_sync, wal_sync_time FROM pg_stat_wal'; }
meter() { cpu0=$(cpu postgres); read -r lsn0 syncs0 sync_ms0 < <(wal); }
meter_stop() { cpu1=$(cpu postgres); read -r lsn1 syncs1 sync_ms1 < <(wal); }
# per 1000 jobs, of $1 jobs
cost() {
  [ "$1" -gt 0 ] || return 0
  put pg_cpu_ms_per_1k $(((cpu1 - cpu0) / $1))
  put wal_kb_per_1k "$(sql bench -c "SELECT round(('$lsn1'::pg_lsn - '$lsn0') / 1024 * 1000 / $1)")"
  # the disk of the run: a slow run with slow flushes says nothing about irisqo
  put wal_flush_ms "$(sql bench -c "SELECT coalesce(round((($sync_ms1 - $sync_ms0) / nullif($syncs1 - $syncs0, 0))::numeric, 2), 0)")"
}

# percentiles <prefix> <filter on j>: from the start of the enqueue's transaction (jobs.created_at) to that of the claim,
# by the clock of Postgres; the commit of the enqueue is inside
percentiles() {
  local p50 p99 p999 max count
  read -r count p50 p99 p999 max < <(sql bench <<SQL
SELECT count(*), round((1000 * percentile_cont(0.5) WITHIN GROUP (ORDER BY w))::numeric, 1),
    round((1000 * percentile_cont(0.99) WITHIN GROUP (ORDER BY w))::numeric, 1),
    round((1000 * percentile_cont(0.999) WITHIN GROUP (ORDER BY w))::numeric, 1), round((1000 * max(w))::numeric, 1)
FROM (SELECT extract(epoch FROM h.at - j.created_at) AS w
      FROM jobs j JOIN history h ON h.id = j.id AND h.kind = 'claimed' AND h.attempt = 0
      WHERE j.id > $base AND $2) AS s
SQL
)
  if [ "$count" = 0 ]; then fail "no jobs in $1"; return; fi
  put "$1n" "$count"; put "$1p50_ms" "$p50"; put "$1p99_ms" "$p99"; put "$1p999_ms" "$p999"; put "$1max_ms" "$max"
}

LOAD="j.meta ? 'priority'"      # the jobs of load(): enqueue_v1 and the API leave a priority of 0 out
base_id() { base=$(sql bench -c 'SELECT coalesce(max(id), 0) FROM jobs'); }

# The generators run in containers of their own: their CPU is not the CPU of Postgres.
# oha <arguments>: the JSON goes to $tmp/oha.json. -r 0: it would follow the Location of 201 Created
oha() {
  dc run --rm -T --name irisqo-bench-load oha --no-tui --output-format json -r 0 -w -m POST -T application/json "$@" > "$tmp/oha.json"
}
# reads "<201s> <201s a second> <p50> <p99>" of the last oha; any other answer or an error fails the run
oha_result() {
  local other
  read -r accepted rps p50 p99 other < <(sql bench -v j="$(cat "$tmp/oha.json")" <<'SQL'
SELECT created, round(created / (j->'summary'->>'total')::numeric), round((j->'latencyPercentiles'->>'p50')::numeric * 1000, 1),
    round((j->'latencyPercentiles'->>'p99')::numeric * 1000, 1),
    (SELECT coalesce(sum(value::bigint), 0) FROM jsonb_each_text(j->'statusCodeDistribution') WHERE key <> '201')
        + (SELECT coalesce(sum(value::bigint), 0) FROM jsonb_each_text(j->'errorDistribution'))
FROM (SELECT :'j'::jsonb AS j, coalesce((:'j'::jsonb->'statusCodeDistribution'->>'201')::bigint, 0) AS created) AS s;
SQL
)
  [ "$other" = 0 ] || fail "$other requests were not answered with 201"
}
# pgbench <arguments>: the statement on stdin, the log of the transactions to $tmp/pgbench.log
pgbench() {
  dc run --rm -T --name irisqo-bench-load pgbench sh -ec 'cat > s.sql; pgbench -n -M prepared -l -f s.sql "$@" >&2; cat pgbench_log.*' \
    pgbench "$@" > "$tmp/pgbench.log" 2> "$tmp/pgbench.err" || { cat "$tmp/pgbench.err"; exit 1; }
}

# stream <rate> [query]: POST /to/ at a steady rate until stream_stop, whatever the queue does
stream() {
  dc run --rm -T --name irisqo-bench-stream oha --no-tui --output-format json -r 0 -w -z 1h -c 32 -q "$1" --latency-correction \
    -m POST -T application/json -d '{"order_id": 42}' --rand-regex-url "http://irisqo:8102/to/http://target/ok${2:-}" >/dev/null 2>&1 &
  stream_pid=$!
}
stream_stop() {
  docker kill irisqo-bench-stream >/dev/null 2>&1 || fail 'the stream had ended before the run did'
  wait "$stream_pid" 2>/dev/null || true
}
# the stream kept 90 % of the rate $1 from $2 to $3 (epochs)
check_stream() {
  check "the stream kept its rate of $1 a second" \
    "(SELECT count(*) FROM jobs j WHERE j.id > $base AND NOT $LOAD AND j.created_at BETWEEN to_timestamp($2) AND to_timestamp($3)) >= 0.9 * $1 * ($3 - $2)"
}
now() { sql bench -c "SELECT extract(epoch FROM clock_timestamp())"; }

# ---- 1. A backlog of n jobs is there, irisqo starts: how fast does it go?
drain() {
  local kind instances h0
  for variant in noop-1 noop-3 http-1 http-3; do
    wants $variant || continue
    kind=${variant%-*} instances=${variant#*-}
    fresh tpl_empty
    base=0
    if [ "$kind" = noop ]; then load "$n" noop://bench; else load "$n" http://target/ok; fi
    sql bench -c 'VACUUM ANALYZE' -c CHECKPOINT
    h0=$(hits); meter
    start "$instances"
    finished
    meter_stop
    put jobs_per_s "$(sql bench -c "SELECT round(count(*) / extract(epoch FROM max(at) - (SELECT min(at) FROM history WHERE kind = 'claimed'))) FROM processed")"
    cost "$n"
    check 'every job completed at the first attempt' "(SELECT count(*) FROM processed WHERE status = 'completed' AND attempt = 0) = $n AND $IDLE"
    [ "$kind" = noop ] || check 'the target got as many requests as there are jobs' "$(($(hits) - h0 - 1)) = $n"
    finish
  done
}

# ---- 2. As many enqueues as 64 HTTP or 16 SQL clients can make, while the workers deliver them
enqueue() {
  local accepted rps p50 p99 backlog
  for variant in http sql; do
    wants $variant || continue
    fresh "$tpl"; base_id
    start 1
    sql bench -c CHECKPOINT
    meter
    if [ $variant = http ]; then
      oha -z "${duration}s" -c 64 -d '{"order_id": 42, "customer": "c-42", "amount": 100, "currency": "EUR", "note": "a body of 100 bytes"}' \
        http://irisqo:8102/to/http://target/ok
    else
      pgbench -c 16 -j 4 -T "$duration" <<'SQL'
SELECT enqueue_v1('{"url": "http://target/ok", "body": {"order_id": 42, "customer": "c-42", "amount": 100, "currency": "EUR", "note": "a body of 100 bytes"}}');
SQL
    fi
    backlog=$(sql bench -c "SELECT count(*) FROM enqueued")
    finished
    meter_stop
    if [ $variant = http ]; then
      oha_result
    else
      # the lines of the log: client, number, microseconds, script, the second and the microsecond of the end
      read -r accepted rps p50 p99 < <({
        echo 'CREATE TEMP TABLE l (client int, n int, us bigint, script int, s bigint, frac int); COPY l FROM STDIN WITH (DELIMITER $$ $$);'
        cat "$tmp/pgbench.log"
        echo '\.'
        echo 'SELECT count(*), round(count(*) / (max(s + frac / 1e6) - min(s + frac / 1e6 - us / 1e6))::numeric),
              round((percentile_cont(0.5) WITHIN GROUP (ORDER BY us) / 1000)::numeric, 1),
              round((percentile_cont(0.99) WITHIN GROUP (ORDER BY us) / 1000)::numeric, 1) FROM l;'
      } | sql bench)
    fi
    put accepted_per_s "$rps"; put p50_ms "$p50"; put p99_ms "$p99"; put backlog_at_end "$backlog"
    cost "$accepted"
    check 'every accepted job completed, and no other' "$accepted > 0 AND (SELECT count(*) FROM processed WHERE id > $base AND status = 'completed') = $accepted AND $IDLE"
    finish
  done
}

# ---- 3. 1000 jobs a second, over HTTP or by enqueue_v1: from the enqueue to the start of the delivery
latency() {
  local accepted rps p50 p99
  for variant in http sql; do
    wants $variant || continue
    fresh "$tpl"; base_id
    start 1
    sql bench -c CHECKPOINT
    meter
    if [ $variant = http ]; then
      oha -z "${duration}s" -c 64 -q 1000 --latency-correction -d '{"order_id": 42}' http://irisqo:8102/to/http://target/ok
    else
      # an SQL enqueue does not wake the workers: the job waits for their next poll
      pgbench -c 8 -j 2 -R 1000 -T "$duration" <<'SQL'
SELECT enqueue_v1('{"url": "http://target/ok", "body": {"order_id": 42}}');
SQL
    fi
    finished
    meter_stop
    if [ $variant = http ]; then oha_result; else accepted=$(wc -l < "$tmp/pgbench.log" | tr -d ' '); fi
    put duration_s "$duration"
    put rate_per_s $((accepted / duration))
    percentiles '' true
    cost "$accepted"
    check 'the load kept its rate' "$accepted >= $duration * 970"
    check 'every accepted job completed, and no other' "(SELECT count(*) FROM processed WHERE id > $base AND status = 'completed') = $accepted AND $IDLE"
    finish
  done
}

# ---- 4. n jobs fail and retry 5 times, 1 s apart, while 500 new jobs a second come
storm() {
  variant=500-new-per-s
  local t0 t1 t1b t2
  fresh "$tpl"; base_id
  start 1
  stream 500; sleep 12
  t0=$(now)
  load "$n" http://target/fail '' '{"policy": "fixed", "count": 5, "delay": 1}'
  finished "(SELECT count(*) = $n FROM processed WHERE id > $base AND status = 'failed')"
  stream_stop
  finished
  # the storm: from the first claim to the last result; its first attempts are older than the new jobs of that time and go first
  read -r t1 t1b < <(sql bench -c "SELECT extract(epoch FROM min(h.at)), extract(epoch FROM max(h.at)) FROM jobs j JOIN history h USING (id) WHERE j.id > $base AND $LOAD AND h.kind = 'claimed' AND h.attempt = 0")
  t2=$(sql bench -c "SELECT extract(epoch FROM max(at)) FROM processed WHERE id > $base AND status = 'failed'")
  put storm_s "$(sql bench -c "SELECT round($t2 - $t1, 1)")"
  put attempts_per_s "$(sql bench -c "SELECT round($n * 6 / ($t2 - $t1))")"
  # the first 2 s of the stream are the start of its clients
  percentiles before_ "j.created_at BETWEEN (SELECT min(created_at) + interval '2 s' FROM jobs WHERE id > $base) AND to_timestamp($t0) AND NOT $LOAD"
  put first_attempts_s "$(sql bench -c "SELECT round($t1b - $t1, 1)")"
  percentiles first_attempts_ "j.created_at BETWEEN to_timestamp($t1) AND to_timestamp($t1b) AND NOT $LOAD"
  percentiles retries_ "j.created_at BETWEEN to_timestamp($t1b) AND to_timestamp($t2) AND NOT $LOAD"
  check_stream 500 "$t1" "$t2"
  check 'every failing job had 6 attempts' "(SELECT count(*) FROM processed WHERE id > $base AND status = 'failed' AND attempt = 5) = $n"
  check 'every new job completed at the first attempt' "$IDLE AND NOT EXISTS (SELECT 1 FROM jobs j LEFT JOIN processed p USING (id) WHERE j.id > $base AND NOT $LOAD AND (p.status, p.attempt) IS DISTINCT FROM ('completed', 0))"
  finish
}

# ---- 5. 1000 customers make 200 jobs a second, one job of a customer at a time; then a neighbour queues n jobs
flows() {
  local t0 t1 t2 peak
  for variant in neighbour-in-flow neighbour-without-flow; do
    wants $variant || continue
    fresh "$tpl"; base_id
    sql bench -c "INSERT INTO flows (flow_id, concurrency) VALUES ('neighbour', 16)"
    start 1
    sql bench > "$tmp/claimed" 2>/dev/null <<'SQL' &
SET application_name = 'irisqo-bench-watch';
SELECT count(*) FROM claimed WHERE flow_key = 'neighbour' \watch i=0.1
SQL
    watch_pid=$!
    stream 200 '\?_flow_key=customer-[0-9]{3}'; sleep 12
    t0=$(now)
    if [ $variant = neighbour-in-flow ]; then load "$n" http://target/ok neighbour; else load "$n" http://target/ok; fi
    t1=$(now)
    # at most 30 s of the neighbour: the rest of its jobs is dropped with the database
    wait_for "(SELECT count(*) = $n FROM jobs j JOIN processed USING (id) WHERE j.id > $base AND $LOAD)" 30 || true
    t2=$(sql bench -c "SELECT extract(epoch FROM max(h.at)) FROM jobs j JOIN history h USING (id) WHERE j.id > $base AND $LOAD AND h.kind = 'claimed'")
    stream_stop
    finished "NOT EXISTS (SELECT 1 FROM jobs j LEFT JOIN processed p USING (id) WHERE j.id > $base AND NOT $LOAD AND p.id IS NULL)" 60
    watch_stop
    percentiles before_ "j.created_at BETWEEN (SELECT min(created_at) + interval '2 s' FROM jobs WHERE id > $base) AND to_timestamp($t0) AND NOT $LOAD"
    percentiles during_ "j.created_at BETWEEN to_timestamp($t1) AND to_timestamp($t2) AND NOT $LOAD"
    put neighbour_per_s "$(sql bench -c "SELECT round(count(*) / ($t2 - $t1)) FROM jobs j JOIN processed p USING (id) WHERE j.id > $base AND $LOAD AND p.at BETWEEN to_timestamp($t1) AND to_timestamp($t2)")"
    if [ $variant = neighbour-in-flow ]; then
      peak=$(sort -n "$tmp/claimed" | tail -1)
      put neighbour_sampled_peak "${peak:-0}"
      check 'no sample saw more than 16 jobs of the neighbour, and one saw some' "${peak:-0} BETWEEN 1 AND 16"
    fi
    check_stream 200 "$t1" "$t2"
    check 'every job of the customers completed' "NOT EXISTS (SELECT 1 FROM jobs j LEFT JOIN processed p USING (id) WHERE j.id > $base AND NOT $LOAD AND p.status IS DISTINCT FROM 'completed')"
    finish
  done
}
watch_stop() {
  sql postgres -c "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE application_name = 'irisqo-bench-watch'" >/dev/null
  kill "$watch_pid" 2>/dev/null || true
  wait "$watch_pid" 2>/dev/null || true
}

# ---- 6. 3 instances deliver n jobs, one of them is killed with SIGKILL every second and started again (S is drained too soon, `all S` leaves it out)
kill9() {
  variant=3-instances
  local kills=0 victim last h0 requests
  fresh tpl_empty; base=0
  load "$n" http://target/ok
  sql bench -c 'VACUUM ANALYZE' -c CHECKPOINT
  h0=$(hits)
  start 3
  while :; do
    sleep 1
    [ "$(sql bench -c 'SELECT EXISTS (SELECT 1 FROM enqueued)')" = t ] || break
    victim=irisqo-bench-irisqo-$((kills % 3 + 1))
    docker kill -s KILL "$victim" >/dev/null
    last=$(now)
    kills=$((kills + 1))
    docker start "$victim" >/dev/null
  done
  finished
  requests=$(($(hits) - h0 - 1))
  put kills "$kills"
  put lost "$(sql bench -c "SELECT $n - count(*) FROM processed WHERE status = 'completed'")"
  put taken_back "$(sql bench -c "SELECT count(*) FROM history WHERE kind = 'retried'")"
  # the target counts requests, not jobs: more of them than jobs, not how many jobs came again
  put extra_requests $((requests - n))
  [ "$kills" = 0 ] || put last_kill_to_done_s "$(sql bench -c "SELECT round(extract(epoch FROM max(at)) - $last, 1) FROM processed")"
  check 'an instance was killed while it had jobs' "$kills > 0 AND EXISTS (SELECT 1 FROM history WHERE kind = 'retried')"
  check 'every job completed' "(SELECT count(*) FROM processed WHERE status = 'completed') = $n AND $IDLE"
  finish
}

# what the numbers are of: runs of another binary do not go into the same file (the id of an image changes with every build)
binary_line() { echo "binary: $(docker run --rm --entrypoint sha256sum "${IRISQO_IMAGE:-irisqo:bench}" /usr/local/bin/irisqo | cut -d' ' -f1)"; }
environment() {
  echo "date: $(date -u +%Y-%m-%dT%H:%MZ)"
  echo "host: $(sysctl -n machdep.cpu.brand_string 2>/dev/null || sed -n 's/^model name.*: //p' /proc/cpuinfo | head -1), $(uname -sm)"
  docker info --format 'docker: {{.OperatingSystem}}, {{.NCPU}} CPUs, {{.MemTotal}} bytes of memory' 2>/dev/null
  echo "irisqo: ${IRISQO_IMAGE:-$(git describe --tags --always --dirty)}, default options"
  binary_line
  sql postgres -c "SELECT 'postgres: ' || version()" \
    -c "SELECT name || ' = ' || current_setting(name) FROM pg_settings WHERE name IN ('shared_buffers', 'max_wal_size', 'autovacuum_naptime', 'fsync', 'synchronous_commit', 'full_page_writes') ORDER BY 1"
  dc exec -T postgres pg_test_fsync -s 1 -f /var/lib/postgresql/data/fsync.tmp 2>/dev/null | awk '$1 == "fdatasync" && !s++ { print "one 8 kB fdatasync: " int($2) " a second" }'
}

# the names of the containers and databases are fixed: one run at a time
lock=${TMPDIR:-/tmp}/irisqo-bench.lock
mkdir "$lock" 2>/dev/null || { echo "another run is going (or was killed: then rmdir $lock)" >&2; exit 1; }
clean_up() {
  trap - ERR
  docker rm -f irisqo-bench-stream irisqo-bench-load >/dev/null 2>&1 || true
  [ -z "${watch_pid:-}" ] || watch_stop >/dev/null 2>&1 || true
  dc rm -sf irisqo >/dev/null 2>&1 || true
  rm -rf "${tmp:?}"
  rmdir "$lock"
}
trap clean_up EXIT
trap 'exit 130' INT TERM
# a scenario never ends without a word
set -E
trap 'echo "run.sh $scenario $size: line $LINENO failed: $BASH_COMMAND" >&2' ERR

stand_up
mkdir -p "$out"
if [ ! -f "$out/environment.txt" ]; then
  environment > "$tmp/environment.txt"
  mv "$tmp/environment.txt" "$out/environment.txt"
elif [ "$(grep '^binary: ' "$out/environment.txt")" != "$(binary_line)" ]; then
  echo "$out has the numbers of another build of irisqo: give a new OUT" >&2
  exit 1
fi
touch "$out/raw.csv"
migrated_db tpl_empty
case $scenarios in *enqueue* | *latency* | *storm* | *flows*)
  migrated_db "$tpl"
  fill "$tpl" "$n" 0 ;;
esac
for _ in $(seq "$reps"); do
  for scenario in $scenarios; do $scenario; done
done
exit $failed
