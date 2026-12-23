# Benchmarks

On an Apple M5 Pro laptop, one irisqo instance drained a backlog of 200,000 HTTP jobs at **30,800 jobs/s**.
Three instances reached **59,100 jobs/s**. The target was a local nginx server that replied immediately.
With a slower endpoint, the time spent waiting for responses matters. Each instance has 64 delivery slots by default.

Under a steady load of 1,000 HTTP enqueues/s, a worker claimed half the jobs within **1.3 ms** and 99% within **51 ms**.
A sudden backlog changed that considerably. [Limiting one busy customer](#a-noisy-neighbour) brought the other
customers’ p99 down from 246 ms to 27 ms.

These are results for **irisqo 0.7.0** (91eba84), measured on 23 December 2026.
[Run them locally](#run-locally).

## Test setup

- Apple M5 Pro, 24 GB RAM, macOS. Docker ran in OrbStack with 15 CPUs and 12 GB of memory.
  PostgreSQL, irisqo, nginx and the load generators shared the VM. The laptop was in use during the tests.
- irisqo used its default worker settings. PostgreSQL 17.12 had `fsync` and `synchronous_commit` on,
  1 GB of shared buffers, `max_wal_size` set to 8 GB and a 10 s autovacuum interval.
  See [Compose settings](compose.yml) and [Postgres tuning](../docs/sql.md#postgres-settings).
- Each run started from a fresh database copy. All 69 runs passed their scenario checks.
  Tables show rounded medians across runs. Brackets give the minimum and maximum.
  Each case ran three times, except both enqueue tests and the single-instance HTTP drain of 2 million jobs, which ran six times each.
  Each percentile is calculated per run before taking the median.

## Throughput

### Draining a backlog

The `drain` test queues all jobs before starting irisqo. Throughput is the number of completed jobs divided by
the time from the first claim to the last recorded result. HTTP jobs send about 100 bytes to nginx and receive
11 bytes back. A `noop` job goes through the queue without making an HTTP request.

| Backlog | HTTP, 1 instance | HTTP, 3 instances | Noop, 1 instance | Noop, 3 instances |
|---:|---:|---:|---:|---:|
| 20,000 | 27,000 | 41,100 | 31,700 | 47,400 |
| 200,000 | 30,800 | 59,100 | 31,300 | 63,300 |
| 2,000,000 | 21,100 | 41,500 | 26,100 | 45,900 |

All rates are in jobs/s. The single-instance HTTP rate for 2 million jobs ranged from 20,000 to 24,100 jobs/s.

### Enqueuing while workers deliver

The `enqueue` test starts with 200,000 finished jobs. Clients submit jobs as fast as possible for 60 seconds
while one instance delivers them. The latency columns measure how long the client waited for a response.
The SQL clients commit each job separately.

| Submission path | Accepted jobs/s | Client p50 | Client p99 | Mean WAL sync time |
|---|---:|---:|---:|---:|
| HTTP `POST /to/`, 64 clients | 12,400 [11,200–14,200] | 4.1 ms | 14.4 ms | 0.78 ms |
| SQL `enqueue_v1`, 16 clients | 12,700 [11,900–14,400] | 1.1 ms | 4.4 ms | 0.59 ms |

The `enqueued` table was empty at the end of all 12 load tests. This is a snapshot. Jobs could still be in flight.

## Time to first claim

The `latency`, `storm` and `flows` tests measure how long a new job waits for a worker.
PostgreSQL timestamps both ends, from the start of the enqueue transaction (`jobs.created_at`) to the
first claim in `history`. This includes time spent committing the enqueue. The HTTP call to the target comes later.

### Steady traffic

The `latency` test starts with 200,000 finished jobs and submits 1,000 jobs/s.

| Submission path | Run duration | p50 | p99 |
|---|---:|---:|---:|
| HTTP | 5 min | 1.3 ms | 51 ms |
| SQL | 1 min | 98 ms | 201 ms |

An HTTP enqueue wakes workers. A job inserted through SQL waits for the next poll.
The default polling interval is 200 ms under steady load and can reach 1 s when idle.

### A retry storm

While 500 new jobs arrive each second, `storm` adds 200,000 jobs that always fail.
Each gets one initial attempt and five retries with a fixed 1 s delay. The workers processed
1.2 million failing attempts at 12,500 attempts/s. The table tracks the **new jobs** by when they arrived.

| Arrival window | p50 | p99 |
|---|---:|---:|
| Before the burst | 1.1 ms | 2.5 ms |
| While workers claimed the first attempts | 10.7 s | 20.7 s |
| After the last first claim, while retries continued | 3.2 ms | 68 ms [31–232] |

The initial backlog took 21 s to claim. New jobs waited behind those older jobs, but took priority over retries.

### A noisy neighbour

In `flows`, 1,000 customers each have their own flow and together submit 200 jobs/s.
One more customer queues 200,000 jobs at once. The test compares two configurations for that customer.

| Busy customer | Other customers’ p99 before | p50 during | p99 during | Busy customer’s jobs/s |
|---|---:|---:|---:|---:|
| Flow limited to 16 concurrent jobs | 4.3 ms | 4.4 ms | 27 ms | 2,655 |
| No flow | 5.8 ms | 16.4 ms | 246 ms | 11,895 |

The limit reduced wait times for the other customers at the cost of draining the busy customer’s backlog more slowly.
The test observes the burst for up to 30 s, then waits for the other customers’ jobs to finish.
The busy customer may still have work left. The highest sampled concurrency was 16 in all three limited runs.
Sampling every 100 ms can miss shorter spikes.

## Recovery after `kill -9`

The `kill9` test starts three instances with 2 million HTTP jobs. Roughly once a second it kills one instance
with `SIGKILL` and restarts it, rotating through the three while jobs remain queued.

**All 2 million jobs were marked completed in PostgreSQL in each of the three runs.**
Delivery is [at least once](../README.md#delivery-guarantees). A worker can die after the target receives a request
but before the worker records the result.

| Per run | Median [min–max] |
|---|---:|
| Instances killed | 38 [35–38] |
| Retries recorded | 3,563 [3,068–3,775] |
| HTTP requests above 2 million | 1,489 [1,030–1,568] |
| Last kill to last recorded result | 26.0 s [25.1–26.1] |

nginx counts requests across all jobs. The surplus tells us how many extra requests arrived.
It cannot identify which jobs were delivered more than once or verify delivery of each individual job.

## Comparing releases

We ran 0.6.0 and 0.7.0 on the same laptop on the same day.

| Test | 0.6.0 | 0.7.0 | Runs per version |
|---|---:|---:|---:|
| HTTP drain, 2 million jobs, 1 instance (jobs/s) | 22,500 [20,000–25,200] | 21,100 [20,000–24,100] | 6 |
| HTTP drain, 2 million jobs, 3 instances (jobs/s) | 42,900 [42,700–43,100] | 41,500 [41,200–41,600] | 3 |
| HTTP enqueue (jobs/s) | 10,600 [9,700–13,400] | 12,400 [11,200–14,200] | 6 |
| SQL enqueue (jobs/s) | 12,000 [6,200–12,200] | 12,700 [11,900–14,400] | 6 |
| HTTP time to claim, p99 (ms) | 50 [48–53] | 51 [44–52] | 3 |
| SQL time to claim, p99 (ms) | 207 [201–275] | 201 [201–283] | 3 |

With three instances, 0.7.0 drained the backlog about 3% more slowly. It ran first in every pair for that test.
Enqueue throughput was higher on 0.7.0, which also had faster WAL syncs. For HTTP enqueue the median
sync time fell from 0.97 to 0.78 ms. These runs cannot separate the effects of version, run order and storage performance.

## Run locally

Run from the repository root with Bash and Docker Compose. The first command runs a scenario, the second prints its tables.

```bash
OUT=results/local bench/run.sh drain M
bench/report.sh bench/results/local
```

`S` means 20,000 jobs, `M` 200,000 and `L` 2 million. For `drain` and `kill9` this is the backlog.
For `enqueue` and `latency` it is the number of finished jobs already in the database.
For `storm` and `flows` it sets both the finished history and the size of the burst.

```bash
bench/run.sh all M                         # all scenarios, three runs each
bench/full.sh results/local-full           # published workload mix, about an hour
bench/seed.sh down                         # remove the containers and their database volume
```

Run one benchmark at a time. Relative output paths are resolved inside `bench/`. Reusing a directory appends runs
for the same binary. Use a fresh directory for each comparison. [full.sh](full.sh) runs each case three times by default.
To match the published sample counts, add three more runs of each enqueue path and the single-instance HTTP drain.

```bash
OUT=results/local-full bench/run.sh enqueue M
OUT=results/local-full VARIANTS=http-1 bench/run.sh drain L
```

[run.sh](run.sh) accepts `REPS`, `DURATION` (seconds for enqueue and latency), `VARIANTS` and
`IRISQO_IMAGE` (a release image from 0.4.0 onward). By default it builds the current checkout.
`all S` skips `kill9` because the backlog can drain before the first kill.

[report.sh](report.sh) accepts multiple result directories and reports medians and ranges for passing runs.
Check the pass counts alongside the numbers. The raw files also include PostgreSQL container CPU time and WAL volume
per 1,000 jobs. These counters cover the workload through queue drain, a wider window than the throughput clock.
`wal_flush_ms` is the change in `pg_stat_wal.wal_sync_time` divided by the change in `wal_sync` over that window.

## Explore the UI with sample data

```bash
bench/seed.sh M
```

Open [localhost:8103/ui](http://localhost:8103/ui). The script recreates the demo database with six days of jobs
in every state, including flows, schedules, batches, callbacks, retries and statistics. It requires irisqo 0.6.0 or later.
Size L uses about 2.6 GB.

By default only the API and UI run, so the queue stays as seeded. To process the sample jobs against the local nginx target,
run `SEED_ROLES=api,ui,worker,scheduler bench/seed.sh M`. This recreates the demo data.
