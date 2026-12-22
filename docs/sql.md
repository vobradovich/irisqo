# SQL schema

The schema is made by the migrations of [`sql/migrations`](../sql/migrations) (the list and how they run:
[docs/migrations.md](migrations.md#the-migrations)). No comments there: a migration is checksummed as a whole file,
a comment changes the checksum. This page describes the schema as they leave it.

The migration runs with `search_path = <schema>`, so no name in it is schema-qualified.

A job lives in exactly one of five state tables:

```text
scheduled -> waiting -> enqueued -> claimed -> processed    (only a job of a flow enters waiting)
```

`at` is the time the row entered its state.

A flow key is a name like `order-42` (`^[a-z0-9][a-z0-9._:-]{0,127}$`); a key, and so the id of a schedule, is 1-255 visible ASCII characters without a space: always a header value. They are checked where they come in (API, `enqueue_v1`), not by a regex CHECK on every write (about 12 us each). Up to 0.5 `enqueue_v1` took any key of 1-255 characters without control characters, so an old row may have one that is not a header value: it is delivered without `Irisqo-Job-Key`.

## Entities

### Instances

```sql
CREATE TABLE instances (
    instance_id text PRIMARY KEY,                    -- host:ulid, lower case
    roles       text[] NOT NULL
                CHECK (cardinality(roles) > 0
                       AND roles <@ ARRAY['api', 'ui', 'worker', 'scheduler', 'retention']),
    version     text NOT NULL,
    started_at  timestamptz NOT NULL DEFAULT now(),
    seen_at     timestamptz NOT NULL DEFAULT now(),  -- heartbeat
    stopped_at  timestamptz NULL,                    -- NULL while the instance is live
    flow_cursor text NULL                            -- the cursor of the walk over the undeclared flows
);
```

`flow_cursor`: where the scheduler's pass of the instance stopped in the undeclared flows (`promote_sweep_v1`).

### Flows

A flow is the key of a job that limits concurrency and start rate ([flow-control-v1.md](flow-control-v1.md)). Only a
declared flow has a row; a name without one has concurrency 1, no rate, never paused. A declaration, a pause, a resume
and a removal take the advisory lock of the flow (`pg_advisory_xact_lock`, until the commit): they wait for a promotion
in flight, and a promotion sees the limits before or after the change, never a mix.

```sql
CREATE TABLE flows (
    flow_id     text PRIMARY KEY,               -- 'payments', 'host:api.example.com'
    concurrency int NOT NULL DEFAULT 1
                CHECK (concurrency > 0),        -- jobs running at once
    rate        int NULL
                CHECK (rate > 0),               -- runs per rate_period
    rate_period int NOT NULL DEFAULT 1
                CHECK (rate_period > 0),        -- seconds
    next_at     timestamptz NULL,               -- rate limit (GCRA): when the starts so far are paid off
    paused      boolean NOT NULL DEFAULT false
);
```

### Schedules

A schedule stores its declaration in `schedules` and the state of its runs in `schedule_runs`, one row each. Every run is made from the declaration (`meta`, `headers`, `body`),
never from a job, so a schedule outlives its jobs: a long pause or retention breaks nothing. `rule`: digits only is
an interval in seconds, otherwise cron. The behavior of the API is in [Schedules](json-v1.md#schedules).

```sql
CREATE TABLE schedules (
    schedule_id text PRIMARY KEY,
    -- the declaration: when
    rule        text NOT NULL,                -- '300' or '0 9 * * 1-5'
    tz          text NOT NULL DEFAULT 'UTC',  -- of a cron schedule
    until       timestamptz NULL,
    start_at    timestamptz NULL,             -- `at` as declared, a time that has passed stays
    delay       int NULL,                     -- `delay` as declared, seconds; then start_at is NULL
    -- the declaration: what, the template of a run
    meta        jsonb NOT NULL,               -- with the trace context of the declaration
    headers     jsonb NULL,
    body        bytea NULL,
    -- unused since 0003, the state is in schedule_runs; dropped in a later release
    paused      boolean NOT NULL DEFAULT false,
    next_id     bigint NULL,
    next_at     timestamptz NULL
);

CREATE TABLE schedule_runs (
    schedule_id text PRIMARY KEY REFERENCES schedules ON DELETE CASCADE,
    next_id     bigint NULL,
    next_at     timestamptz NULL,
    last_id     bigint NULL,
    paused      boolean NOT NULL DEFAULT false
);
```

Only a declaration writes `schedules`; every run writes `schedule_runs`. So a run writes a small row, not the
declaration again (about 4 times less WAL with a declaration of 1.3 KB), and `schedules.xmin` is the version of the
declaration: an Edit in the UI carries it, and it tells nothing of the hidden headers or the body.

| Column of `schedule_runs` | Role |
|---|---|
| `next_id` | The current run: the only job that advances the schedule, once. `NULL` when there is none. |
| `next_at` | The time of the next run, by the current declaration: the slot of the current run (its `jobs.scheduled_at`), or the first time of a declaration changed during it. `NULL`: the schedule is finished. It moves on also on a pause, so a slot is counted once. |
| `last_id` | The last run created, excluding a run now; the answer of a declaration. Not a foreign key: kept after its job is deleted. |
| `paused` | No run of the rule is created until a resume; a run now still is. |

Every transition locks the `schedules` row first (`FOR UPDATE`, or the conflict of the upsert), then the
`schedule_runs` row, and decides by their latest version, in statements after the lock, which see a new snapshot: a completion that held the lock is seen.

| Operation | Effect |
|---|---|
| `upsert` | One `INSERT … ON CONFLICT DO UPDATE … WHERE` the stored `rule`, `tz`, `until`, `start_at`, `delay`, `meta` without the trace context, `headers` and `body` are distinct: it locks the row also when they are not, and returns nothing then (unchanged: nothing more). New (`last_id IS NULL`) or changed: cancels the pending run and creates the next one, unless paused (`next_id = NULL`, `next_at` is the time it runs at after a resume). Changed while `next_id` has started (in `claimed`, or a retry with `attempt > 0`): only `next_at` = the first time of the new declaration; the result of the run creates the next run at it. No run by `until`: `400`, the declaration rolled back. A new schedule gets its `schedule_runs` row in the same transaction. An Edit in the UI gives the version it changes (`schedules.xmin` as the form read it): the upsert first locks the row `FOR NO KEY UPDATE` (the lock of its conflict, which the foreign key of a new run does not wait for) and refuses a schedule gone or of another version. |
| `create_run` | The one way to create a run of the rule: the job from the declaration, key `{schedule_id}-{ulid}`, `scheduled_at = next_at`, its `scheduled` and `history` rows; `next_id = last_id = id`. |
| `advance` | Only when `next_id = job_id`. The time is `next(max(next_at, now))` when `next_at` is the run's own `scheduled_at` (or that is `NULL`, a run from before `0002`); else `next_at` moved by a declaration: `next_at` if it is ahead, `next(now)` if it has passed. Creates the run; on a pause only `next_id = NULL` and `next_at`; no time left: both `NULL`. |
| `pause` | `paused = true`, cancels the pending run if it has not started (`attempt = 0`); a running one and its retries go on. `next_id` stays: a manual retry of that run takes its slot. |
| `resume` | `paused = false`. Nothing more while `next_id` is pending or running (any queue table). Else a run at `next_at` if it is ahead, at `next(now)` if it has passed; with `next_at` `NULL` it stays finished. |
| `run_now` | One statement, the schedule is not changed: a job from the declaration, key `{schedule_id}-{ulid}`, `scheduled_at` `NULL`, in `enqueued` (or `waiting` with a flow), with its `history`. It is not `next_id`, so its result does not advance the schedule. Its foreign key waits only for a delete of the schedule in progress, then fails: `404`. It does not wait for `advance`, which locks `FOR NO KEY UPDATE`. |
| `delete` | Deletes the schedule and its run still in `scheduled`. |

Why:

- The comparison covers only the columns of the declaration, no clock, queue or history: the same request is the same
  whatever the schedule is doing. `upsert` takes `ScheduleCreate` apart field by field, so a new field must be named
  there, next to the comparison; the compiler does not check that the comparison has it.
- `next_at` always belongs to the current declaration, the time of a run to `jobs.scheduled_at`: a resume and `advance`
  read the declaration's time from `next_at`, and `advance` tells a used slot (the two equal) from a moved one.
- A changed declaration does not replace a run that has started: a new run beside it would run at the same time, and
  its retries are the same work. Only a pending run that never started is replaced. The check is the cancel itself, at
  `attempt = 0` in the `DELETE`: a check before it would miss a claim committed in between, and two runs would run.
- `advance` runs in the transaction of the result, so the result and the next run are one transition. A rule that no
  longer parses (a cron library that changed) is logged and stops the schedule (`next_id = NULL`): an error would roll
  the result back and the job would be delivered again after its lease, for ever. A resume of it is a server error.
- A delete removes the run from `scheduled` first and the job only by what that `DELETE` returned: it waits for a
  promotion in flight, and a run already in `enqueued` stays (a `DELETE FROM jobs` by a subquery would see the old
  snapshot and cascade over the promoted job).
- Retention (`purge_schedules`) locks the schedules (both rows) with `NOT paused AND next_at IS NULL AND NOT EXISTS (jobs)`
  (`FOR UPDATE SKIP LOCKED`), then deletes the ones still without jobs in a second statement. A run now does not
  change the schedule row, so one `DELETE` would not see its new job; the second statement does.

#### Migration 0003

Adds the declaration columns and fills them from the `next_id` job (`meta`, `headers`, `body`); `start_at` and
`delay` cannot be recovered and stay `NULL`. Creates `schedule_runs` with a row for every schedule left: `next_id`,
`next_at` and `paused` copied, `last_id = next_id`. The old `schedules.next_id`, `next_at` and `paused` stay, unused
and not updated: they go in a later release. Then:

- A schedule whose `next_id` job is gone (retention took it) is deleted: the next declaration creates it again.
- A schedule whose `next_id` run is not pending or running is finished (`schedule_runs.next_id = next_at = NULL`) when its `until`
  has passed, or when it is not paused and that run is `completed` or `failed`: the old code created the next run in
  the transaction of the result, so such a run was the last one. A `cancelled` run or a pause leaves it stopped, and a
  resume goes on. A last run still pending keeps `next_id` and finishes the schedule when it is processed.

Then `meta` is `NOT NULL`; `require_schema` checks that `schedule_runs` exists. Last, `ix_jobs_schedule_runs` on `jobs` replaces `ix_jobs_schedule_id`. The upgrade is in
[migrations.md](migrations.md#upgrading-to-the-schedule-declaration).

### Batches

Jobs queued together, with one callback when all of them have ended: the table `batches`, its columns and how a batch
finishes are in [batches.md](batches.md#schema). No outcome of a job writes to it: the scheduler looks for the open
batches that have no job without a row in `processed` (`features::batches::db::next_ended`, `finish`).

### Jobs: what to run (immutable)

```sql
CREATE TABLE jobs (
    id          bigint PRIMARY KEY GENERATED BY DEFAULT AS IDENTITY,
    created_at  timestamptz NOT NULL DEFAULT now(),
    meta        jsonb NOT NULL,  -- sink, target, method, flow_key, priority...
    headers     jsonb NULL,
    body        bytea NULL,
    key         text NULL,       -- idempotency key, unique
    schedule_id text NULL REFERENCES schedules ON DELETE SET NULL,
    -- the job this one answers
    parent_id   bigint NULL REFERENCES jobs ON DELETE SET NULL,
    -- the time of a schedule run by its rule
    scheduled_at timestamptz NULL,
    -- the batch it was created in (0006); no foreign key: a batch goes after its jobs
    batch_id    bigint NULL
);
CREATE UNIQUE INDEX ux_jobs_key  ON jobs (key) WHERE key IS NOT NULL;
CREATE INDEX ix_jobs_parent_id   ON jobs (parent_id, id) WHERE parent_id IS NOT NULL;
-- the runs of a schedule, newest first (0003, in place of ix_jobs_schedule_id on schedule_id)
CREATE INDEX ix_jobs_schedule_runs ON jobs (schedule_id, id) WHERE schedule_id IS NOT NULL;
-- the jobs of a batch (0007)
CREATE INDEX ix_jobs_batch_id ON jobs (batch_id, id) WHERE batch_id IS NOT NULL;
-- the callbacks, of jobs and of batches: the filter of the job list (0007)
CREATE INDEX ix_jobs_callbacks ON jobs (id) WHERE meta ? 'callback_as';
```

`scheduled_at` (`Irisqo-Scheduled-At`) is written with the run, the same value as `schedule_runs.next_at` then, and never
updated: `next_at` moves on to the next run, so a retry, even from the dead letters, still tells which run it is.

## States

### 1. scheduled: waits for its time

`scheduled`, `enqueued` and `claimed` live on insert and delete: every claim starts at the head of an index, through the
dead entries. Their autovacuum is set by a small number of dead rows (`autovacuum_vacuum_scale_factor = 0`,
`autovacuum_vacuum_threshold = 1000`, and the same for analyze), not by a share of the table.

```sql
CREATE TABLE scheduled (
    id       bigint PRIMARY KEY REFERENCES jobs ON DELETE CASCADE,
    at       timestamptz NOT NULL,         -- when to run
    attempt  int NOT NULL DEFAULT 0
             CHECK (attempt >= 0),
    flow_key     text NULL,                    -- meta.flow_key
    priority int NOT NULL DEFAULT 0   -- meta.priority, higher runs first
);
CREATE INDEX ix_scheduled_at ON scheduled (at, id);  -- the order of promote: ORDER BY at, id LIMIT n
```

The scheduler moves the due jobs, oldest first, to `enqueued` in one statement (`enqueue_scheduled`). `at` is kept,
so the queue lag counts from the moment the job was due. Its cached plan can read the whole table, as the claim's
([Postgres settings](#postgres-settings)): 235 ms for 1000 jobs out of 150 000.

A retry with a delay goes back to `scheduled`, whatever its flow.

`POST /api/v1/jobs/{id}/run` (`run_job_now`) moves one job early, with the same `attempt`: to `enqueued`, or `waiting`
with a flow. A future `at` becomes now, or the queue lag would be negative. A locked row is a `409`, not a wait. A run
of a schedule uses its slot: `advance` counts the next one from `next_at`.

### 2. waiting: a job of a flow without a free place

A job with a `flow_key` enters here (from `scheduled`, the API, `enqueue_v1`, a callback, a requeue, a retry, a
release); the others go to `enqueued`. A flow has `concurrency` places (1 if undeclared), held by its jobs in `claimed`
and `enqueued`. The promotion moves the head of a flow (`priority DESC`, `attempt`, `id`) to `enqueued` while a place is
free.

```sql
CREATE TABLE waiting (
    id       bigint PRIMARY KEY REFERENCES jobs ON DELETE CASCADE,
    attempt  int NOT NULL DEFAULT 0 CHECK (attempt >= 0),
    at       timestamptz NOT NULL DEFAULT now(),  -- since when it waits for a place
    flow_key text NOT NULL,
    priority int NOT NULL DEFAULT 0
) WITH (autovacuum_vacuum_scale_factor = 0, autovacuum_vacuum_threshold = 1000,
        autovacuum_analyze_scale_factor = 0, autovacuum_analyze_threshold = 1000);
CREATE INDEX ix_waiting_flow ON waiting (flow_key, priority DESC, attempt, id);
```

Vacuumed after every 1000 dead rows, like `enqueued`: dead entries at the head of `ix_waiting_flow` are scanned by every
promotion of the flow. Its history starts with `waiting`; the UI shows it as `waiting`.

### 3. enqueued: has its place, waits for a worker (queue lag = claim time - at)

Every row is due and has its place. The claim takes the rows with a flow and without one as two classes, each
by `priority DESC`, `attempt`, `id`. `at`: when the job became due; for a job of a flow, when it was promoted.

```sql
CREATE TABLE enqueued (
    id       bigint PRIMARY KEY REFERENCES jobs ON DELETE CASCADE,
    attempt  int NOT NULL DEFAULT 0
             CHECK (attempt >= 0),
    at       timestamptz NOT NULL DEFAULT now(),  -- since when it waits
    flow_key  text NULL,
    priority int NOT NULL DEFAULT 0
);
CREATE INDEX ix_enqueued_plain     ON enqueued (priority DESC, attempt, id) WHERE flow_key IS NULL;
CREATE INDEX ix_enqueued_promoted  ON enqueued (priority DESC, attempt, id) WHERE flow_key IS NOT NULL;
CREATE INDEX ix_enqueued_flow      ON enqueued (flow_key) WHERE flow_key IS NOT NULL;
```

A partial index per class, not one on `(flow_key IS NULL)`: with the value of a parameter Postgres rewrites
`(flow_key IS NULL) = false` as `flow_key IS NOT NULL`, which that index does not match, and the claim of the jobs
of the flows read and sorted all of `enqueued`.

### 4. claimed: running

`flow_key` and `priority` are copied from `enqueued`. A release or a retry puts the job back in `enqueued`, a job of a
flow in `waiting`.

```sql
CREATE TABLE claimed (
    id          bigint PRIMARY KEY REFERENCES jobs ON DELETE CASCADE,
    attempt     int NOT NULL,
    flow_key        text NULL,
    priority    int NOT NULL DEFAULT 0,
    instance_id text NOT NULL,
    at          timestamptz NOT NULL DEFAULT now(),  -- claim time
    until       timestamptz NOT NULL                 -- the lease: released after it
);
CREATE INDEX ix_claimed_flow        ON claimed (flow_key) WHERE flow_key IS NOT NULL;
CREATE INDEX ix_claimed_instance_id ON claimed (instance_id, id);  -- id: lookups by id + instance
```

`id` is in the key of `ix_claimed_instance_id`: the lookups by `id` and `instance_id` (retry, unlock, completion) must
not read all the jobs of the instance (the planner picked this index over the primary key and filtered ~1000 rows a
lookup).

`until` is the lease of the claim. The claim sets it to `clock_timestamp() + p_lease` (30 s from the claim, not from the
start of its transaction), and the heartbeat of the holder renews it every 5 s for the jobs the worker still holds: from
the claim (in its channel or running) to the write of their outcome, by `(id, attempt)`. The lock reaper of the
scheduler releases a job whose lease has ended (`attempt + 1`, so a late result is rejected); it knows no timeouts. A
job is released ≤ 30 s after its holder stopped holding it: the process died, the write of the outcome failed, or the
answer of the claim never came, so the worker never had it, or the call timed out (a call of a background service
waits 10 s at most, then its connection is closed). A long job, or one waiting behind long jobs, is renewed for
as long as it is held. The renewal skips a locked row (`SKIP LOCKED`), a later beat renews it. `until` has no index:
`claimed` is small and the reaper reads it whole, and the renewal is a HOT update.

### 5. processed: finished

With the response of the target: `outcome`, `headers` and `body`, the body up to `--max-response-size`.
The duration of the attempt that finished is `at - started_at`; a row from before `0005` has no `started_at`.

```sql
CREATE TABLE processed (
    id          bigint PRIMARY KEY REFERENCES jobs ON DELETE CASCADE,
    attempt     int NOT NULL,
    instance_id text NOT NULL,
    at          timestamptz NOT NULL DEFAULT now(),
    status      text NOT NULL
                CONSTRAINT processed_status_check
                CHECK (status IN ('completed', 'failed', 'cancelled')),
    outcome     jsonb NULL,  -- HTTP status | timeout | error, trace ids; NULL: cancelled
    headers     jsonb NULL,
    body        bytea NULL,
    started_at  timestamptz NULL  -- claimed.at of the attempt that finished; NULL: cancelled from the queue
);
CREATE INDEX ix_processed_status_at ON processed (status, at);       -- retention per class
CREATE INDEX ix_processed_status_id ON processed (status, id DESC);  -- UI tabs
```

### History

Journal of state changes, written in the transaction of the change (an outbox); `seq` is the cursor of an indexer.
A job of a flow enters as `waiting` and gets `enqueued` on its promotion (one more row per job); the other jobs enter as
`enqueued`.

```sql
CREATE SEQUENCE history_seq;
CREATE TABLE history (
    seq         bigint NOT NULL DEFAULT nextval('history_seq'),
    id          bigint NOT NULL REFERENCES jobs ON DELETE CASCADE,
    attempt     int NOT NULL,
    at          timestamptz NOT NULL DEFAULT now(),
    kind        text NOT NULL
                CONSTRAINT history_kind_check
                CHECK (kind IN ('scheduled', 'waiting', 'enqueued', 'claimed', 'released', 'retried',
                                'completed', 'failed', 'cancelled', 'callback')),
    instance_id text NULL,
    message     text NULL,
    PRIMARY KEY (seq, at)
);
ALTER SEQUENCE history_seq OWNED BY history.seq;
CREATE INDEX ix_history_id_seq ON history (id, seq);
```

### Ready for partitions

`history` and `processed` are plain tables today, shaped so that a later migration can turn each into the first
partition of a table partitioned by `RANGE (at)` without rewriting it:

- `history` has the partition key in its primary key, `(seq, at)`; `seq` is unique anyway, it comes from a sequence;
- `history.seq` takes a plain sequence, not an identity column: a partition cannot have one. Unlike an identity, a
  sequence needs its own grant: a role that calls `enqueue_v1` needs `USAGE` on `history_seq` ([enqueue_v1](#enqueue_v1));
- the CHECK constraints are named (`processed_status_check`, `history_kind_check`): a partition must carry those of
  its parent under the same names.

`processed` keeps `PRIMARY KEY (id)`, which a partitioned table cannot have: its key must hold `at`, so `id` alone
stops being unique then (a job has one `processed` row because only a `DELETE … RETURNING` from its state table
writes it: a result from `claimed`, a cancel from `scheduled`, `waiting` or `enqueued`; and nothing relies on an
`ON CONFLICT (id)`). The migration builds `CREATE UNIQUE INDEX CONCURRENTLY … (id, at)` first, and makes it the
primary key in place of the old one in the same transaction as the attach.

The migration: a bound `CHECK (at < …) NOT VALID` and its `VALIDATE` (no write lock), then in one transaction rename
the table and its primary key and indexes, create the partitioned parent with the same columns, constraints and
indexes, `ATTACH PARTITION … FOR VALUES FROM (MINVALUE) TO (…)` and give `history_seq` to the new `history.seq`. The
old table is then dropped whole once its rows are past the retention.

### Stats

The finished jobs of the whole queue by minute, for the Stats page and `/api/v1/stats`. A bucket is closed once, 30 seconds after its end,
and is not changed after.

```sql
CREATE TABLE stats (                    -- 30 days
    bucket    timestamptz PRIMARY KEY,
    span      interval NOT NULL,        -- the width of the row: 1 minute
    completed int NOT NULL,
    failed    int NOT NULL,
    cancelled int NOT NULL,
    retried   int NOT NULL,             -- from history
    released  int NOT NULL,             -- from history
    dur_sum   float8 NOT NULL,          -- seconds; the average is dur_sum / dur_count
    dur_count int NOT NULL,             -- the jobs with a started_at
    dur_max   float8 NOT NULL
);
CREATE TABLE stats_top (                -- 1 day: the 20 longest and the 20 with the most attempts of a bucket
    bucket   timestamptz NOT NULL,
    id       bigint NOT NULL,           -- no foreign key: the retention deletes the job, not its row here
    duration float8 NOT NULL,
    attempt  int NOT NULL,
    status   text NOT NULL,             -- of this run
    PRIMARY KEY (bucket, id)
);
CREATE INDEX ix_history_retried ON history (at) WHERE kind IN ('retried', 'released');
```

`db::stats::close_bucket`, every 15 s on an instance with the role `scheduler`, under `pg_try_advisory_xact_lock`:
closes the bucket after `bucket + span` of the last one (none: the last one due) and deletes what is past its period.
A tick repeats it while buckets are due, starting none after 1 s; each is its own transaction.

The API and the UI share one cache per instance (`features::stats::Stats`): requests for the same key at once share one
read. A result is cached for 1 s, or 15 s for the top jobs, the failing schedules and the results of the instances; a
failure for 1 s, or 15 s for the results of the instances.

Each kind keeps up to 256 keys besides those being read: the expired ones go first, then the oldest. Every statement has
a `statement_timeout` of 5 s.

`db::stats::tail`: the minutes after the last closed bucket (5 at most), counted on request from `processed` and
`history`. After a longer stop of the scheduler the minutes between are in neither until it closes them: `closed_until`
is the end of the last closed bucket, none when there is none; the API answers `since` then.

`db::stats::instance_results`: the results of the last 24 hours by instance, for the Instances page. It reads every job
finished in that time; when it fails, the page shows a dash.

`db::stats::failed_schedules`: the active schedules whose newest finished run of their last 10 failed.

`db::stats::run_slots`: the history of a schedule page, not from `stats` (it has no schedule): its runs by the time
of their rule (a run now, `scheduled_at` `NULL`: by `created_at`, and counted apart), counted on request with `jit`
off and a 5 s `statement_timeout`; `retried` counts the runs with `attempt > 0`. The runs of the rule are created in
the order of their times, the next one ahead of its time, and a run now of the period after the last of them before
it: `ix_jobs_schedule_runs` is read back from the newest to that one, not through every run
(`db::jobview::RUNS_IN`, also of the list of runs). A run now is not the bound: one made while the next run waits
has the greater id. The bound compares the pair `(schedule_id, id)`, not `id` alone, as
`GET /api/v1/jobs?schedule_id=` does: with `id` a plan may walk the primary key through every job of the queue since then
(3.5 million in the last hour at 1000 jobs a second). Each run
is looked up in `processed` by its key (`OFFSET 0`): a join reads every job of the queue finished in the period.
Measured with one run a second (600 000 in 7 days) on a queue of 1000 jobs a second: the last hour 3–7 ms, 24 hours
65–75 ms, 7 days 0.5 s, an hour 6 days ago 55 ms. Only what the retention keeps: completed runs 7 days, failed 30.

The counters of the queue are counted on request, at most once a second per instance (`db::stats::queue_stats`): rows per state, `lag_seconds` (age of the
oldest due job), `instances`; `processed_24h` and `failed_24h` are the sums of the buckets of `stats` of the last
24 hours, a few minutes behind.
`waiting` and `enqueued` count the rows of their tables. `lag_seconds` is the age of the oldest row of `enqueued` or
due row of `scheduled`; `waiting` is left out. The same numbers go to `irisqo.queue.depth{job.state}` and
`irisqo.queue.lag`.

`db::stats::queue_waits`: the age of the oldest row of `waiting`, of the flows not paused and of the paused ones, for
`irisqo.queue.wait{flow.paused}`. Only the scheduler asks, every 15 s: it joins every row of `waiting` to the paused flows.

## Postgres settings

A queue of thousands of jobs a second needs `autovacuum_naptime = 10s` (the default is 1 min). The queue
tables are vacuumed and analyzed after every 1000 changes ([States](#1-scheduled-waits-for-its-time)), but
autovacuum visits a database once per `autovacuum_naptime`, and until then:

- every claim reads through the jobs deleted since its last visit. With the default, 5000 jobs a second on one
  instance made a claim 3 times slower by the end of each minute (0.6 to 1.8 ms);
- the plans keep the row counts of the last `ANALYZE`. The service prepares its statements, and Postgres caches a
  generic plan of each: one made after an `ANALYZE` of a near-empty `enqueued` reads and sorts the whole table for
  every claim (33 ms with 150 000 jobs queued instead of 1.3 ms). A backlog that grows from an empty queue (a burst,
  a target down) slows the claim as it grows. With the default, at 8000 jobs a second a short stall became
  115 000 jobs queued and 2000 to 3000 jobs a second for 45 s, until the next visit.

The service keeps the cached plans: planning each claim would cost 0.1 to 0.15 ms, 6 to 12 % more database CPU,
while the setting bounds a stale plan to 10 s. The setting is server-wide:
`postgresql.conf`, `ALTER SYSTEM SET autovacuum_naptime = '10s'` and `SELECT pg_reload_conf()`, or the parameter
group of a managed Postgres.

No setting helps while a transaction stays open: autovacuum keeps every row deleted after it started. Set
`idle_in_transaction_session_timeout`, and watch `age(backend_xmin)` in `pg_stat_activity` and the `xmin` of the
replication slots (a replica with `hot_standby_feedback`).

## Functions

### enqueue_v1

`enqueue_v1(job jsonb) RETURNS bigint`: enqueues inside the caller's transaction (the outbox,
[`outbox.md`](outbox.md)) and returns the job id. `job` is a JSON object, the same fields as `POST /api/v1/jobs`
but the schedule (`cron`, `interval`, `tz`, `until`).
A field that is not known is refused, of the job, its callback or a retry policy: a typo is an error,
not a default.

It runs with the rights of its caller. A role other than the owner of the schema needs:

```sql
GRANT USAGE ON SCHEMA irisqo TO shop;
GRANT SELECT, INSERT ON irisqo.jobs TO shop;
GRANT INSERT ON irisqo.enqueued, irisqo.waiting, irisqo.scheduled, irisqo.history TO shop;
GRANT USAGE ON SEQUENCE irisqo.history_seq TO shop;  -- the default of history.seq
```

```text
url (http, https; kafka://cluster/topic?key=… is a Kafka message; noop://… is the noop sink)
method (default POST), headers (object of strings), body (a string as it is, any other JSON as JSON text with content-type application/json) | body_base64
tombstone (true: a null value, only of a kafka url with a key and without a body)
at (RFC 3339 or unix seconds, 1970 to 9999) | delay (seconds), timeout (ms; none: --timeout when the job runs)
retry (none: no retries) { policy fixed | fibonacci | exponential, count (up to 9999),
      delay (seconds; fixed without it retries at once), max_delay (seconds, backoffs) },
      delays up to 604800; an object only (the text of _retry is for the API)
callback (object; see docs/callbacks.md) { url, method, mode, types, headers, retry (as above),
      timeout, flow_key, priority }
flow_key, priority, key (a repeated key returns the existing job id)
traceparent, tracestate
```

The body is `insert_job_v1(job jsonb, p_batch_id bigint)`, shared with `enqueue_batch_v1`, and the callback is checked
by `prepare_callback_v1(p_callback jsonb, OUT o_callback jsonb, OUT o_error text)`, the retry policy of both by
`validate_retry_v1(p_retry jsonb, p_field text)`: none of them is to be called by a service.

Only the format is checked, not the target (no DNS, no private-address check). Notes on the function body:

- the sink comes from `url`: `noop://…` is the `noop` sink, `kafka://…` the `kafka` one, any other URL an `http` one;
- of a `kafka://` URL ([kafka.md](kafka.md)) `validate_kafka_url_v1(p_url text)` checks the form, the name of the cluster is not: the database does not know
  the settings of the workers;
- of an http(s) URL `validate_url_v1(p_url text, p_field text)` checks the form only: the characters of RFC 3986,
  `[user@]host[:port][path][?query][#fragment]`, a port up to 65535. A wrong address passes (`http://999.1.1.1`): such a
  job fails when it runs, one with such a `callback.url` too, a batch finishes without its callback. The log says why;
  the API and the UI show it with an empty `meta`;
- a header of the job may not have a reserved name, as in the API: `host`, `content-length`,
  `transfer-encoding`, `connection`, `traceparent`, `tracestate`, an empty one or any `irisqo-*`
  (irisqo sets those on delivery, and the target may trust them), whatever the case;
- the fields that are not known are named in the error (`fields that are not known: a, b`), of
  the job and of its callback;
- a retry policy is an object; no retries said out loud is `{"policy": "fixed", "count": 0}`,
  where an absent (or null) policy means a default (a callback);
- the policy is stored as it is, so it has no other field and its numbers are JSON numbers; the
  nulls in it are stripped with the rest of the meta;
- `at` is a usable time, as the API takes it: from 1970 up to 9999-12-31; an RFC 3339 time that
  is not a date (`02-30`) fails the cast and is refused as one out of range;
- a time in the past runs the job now; `delay` is NULL when there is no delay;
- the job meta has the same shape as the one written by the service;
- when the key already exists the call is an idempotent repeat and returns the existing job id. The job of the key may
  be deleted between the insert that meets it and the look for it: then the insert is tried again (before `0006` the
  function returned `NULL` and queued nothing).

### enqueue_batch_v1

`enqueue_batch_v1(batch jsonb) RETURNS bigint`: creates a batch with its jobs inside the caller's transaction and returns
its id ([batches.md](batches.md#enqueue_batch_v1)). The jobs go through `insert_job_v1` in their order; there a key
that another job has is an error. The exception block is one for all the jobs, so a batch costs one subtransaction.

### The claim (`db::jobqueue::CLAIM_SQL`)

A statement of the service, not a function. It deletes up to `$1` rows of `enqueued`: first the jobs without a flow
when `$4`, those with one otherwise (the service flips a coin, 50/50), by `priority DESC`, `attempt`, `id`
(`FOR UPDATE SKIP LOCKED`), and the other class fills what is left. Each class is read with its literal predicate,
`flow_key IS NULL` or `IS NOT NULL`, so its partial index matches whatever the coin; the coin only sets the limits.
Its plan is cached, and stale until the next `ANALYZE` ([Postgres settings](#postgres-settings)).
Then it writes `history`, inserts into `claimed` for
the instance `$2` with `until = clock_timestamp() + $3`, and returns the jobs with the columns of `jobs` a worker needs.
`waited`: seconds from `enqueued.at` to the claim. `flow_declared`: `true` declared, `false` undeclared, `NULL` without
a flow. The service records both as `irisqo.job.queue.duration{job.flow}`. `late`: on a first attempt (`attempt = 0`),
seconds from `jobs.scheduled_at` (the time of the schedule's rule; `NULL` for the other jobs and a run now) to the
claim, recorded as `irisqo.schedule.lateness`. `late` is `NULL` for a run claimed early.

It reads `jobs` in the same statement: a second statement would use another snapshot, and a job enqueued meanwhile
could be claimed without its row, stay in `claimed` and wait for the reaper.

### promote_flow_v1

`promote_flow_v1(p_key text, p_max int) RETURNS int`: moves the head jobs of one flow, `waiting` -> `enqueued`
(`at = now()`), as many as `least(concurrency - (claimed + enqueued), remaining, p_max)` (1 place undeclared, none
paused), `SKIP LOCKED`; it
advances `next_at` by the jobs moved and writes `enqueued` to `history` for each. The caller holds the lock of the flow (`promote_flows_v1`, or a change of the
flow in the service); it takes none. A promotion is final: no function moves a job from `enqueued` back to `waiting`.

The promotion functions run with `enable_bitmapscan` and `enable_seqscan` off. A bitmap scan does not mark dead index
entries: `ix_claimed_flow` grew to thousands of dead entries per live row, and one count read about 1300 heap blocks
(1.5 ms instead of 0.01 ms). An index scan marks them.

Both delete the rows of `waiting` they locked by `ctid` (a TID scan), not by `id`. By `id` the planner may read the
whole `ix_waiting_flow`, where `id` is the last column: an `ANALYZE` of a near-empty `waiting` against a bloated
`waiting_pkey` gave that plan, and it stayed until the next `ANALYZE`, each promotion slower as `waiting` grew.

### promote_flows_v1

`promote_flows_v1(p_keys text[], p_max int, OUT o_moved int, OUT o_skipped text[])`: tries the locks of the names in
a statement of their own and skips the ones taken (the only place that takes them in SQL); `o_skipped` names them,
`o_moved` counts the jobs moved. The locked undeclared names (no row in `flows`,
nothing in `claimed` or `enqueued`) get one head job each in one statement; the locked declared ones go through
`promote_flow_v1`. It moves at most `p_max` jobs in all, whatever the concurrency of the flows: the caller repeats for
the rest. Called by the promoter of the service with the flows that lost or got a job; the promoter tries the
skipped ones again 50 ms later, when the holder has committed.

### promote_sweep_v1

`promote_sweep_v1(p_instance_id text, p_limit int, p_max int, p_declared_share int DEFAULT 50) RETURNS int`: the scheduler's pass.
It picks up to `p_limit` flows with a free place and promotes them with `promote_flows_v1`; it returns at once when
`waiting` is empty. With the chance `p_declared_share` percent the declared flows are picked first, otherwise the
undeclared ones; the other class gets the rest.

- `promote_declared_keys_v1(p_limit int) RETURNS text[]`: declared flows not paused, with a free start, a waiting job
  and `claimed + enqueued < concurrency`; the least loaded first (`n / concurrency`, ties by chance).
- `promote_undeclared_keys_v1(p_limit int, p_flow_cursor text, OUT o_keys text[], OUT o_after text)`: walks the names
  of `waiting` (one probe of `ix_waiting_flow` per name) after `p_flow_cursor`, then from the start up to it, at most
  `greatest(p_limit * 4, 256)` names; keeps those without a row in `flows` and without a job in `claimed` or
  `enqueued`. `o_after`: the last kept name when `p_limit` were found, otherwise the last name looked at. The sweep
  stores it in `instances.flow_cursor` after the promotion: the row lock it takes waits for the heartbeat, not the
  heartbeat for the promotion. The `NOT EXISTS` checks carry `OFFSET 0`: without it the planner hashes the
  whole walk and loses the order. Runs with `enable_seqscan` off.

### flow_rate_left_v1

`flow_rate_left_v1(rate, rate_period, next_at)` returns `remaining`, the starts a flow can make now
([flow-control-v1.md](flow-control-v1.md)), `2147483647` without a rate. The flow list (`rate_left`) and the promotion
both use it. It has no `SET search_path`: a SQL function with a `SET` clause is not inlined, and it uses only built-ins.
