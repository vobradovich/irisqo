# Batches

A **batch** is a set of jobs queued together, with one callback when all of them have ended: fan-out and fan-in.
Job fields: [`json-v1.md`](json-v1.md); callbacks: [`callbacks.md`](callbacks.md); tables: [`sql.md`](sql.md).

> **Beta.** Batches are new: their design and logic may change in a later release.

- All the jobs of a batch are given when it is created, in one transaction: all of them are queued or none. No job
  joins or leaves later.
- A job of a batch is a job like any other: its own retries, flow, priority, callback, history and page. The batch
  gives it no order and no limit (a limit is a [flow](flow-control-v1.md)).
- A batch is **open** until every job has reached its outcome (`completed`, `failed`, `cancelled`), then **finished**,
  once and for good.

## API

| request | what it does |
|---|---|
| `POST /api/v1/batches` | creates a batch and queues its jobs |
| `GET /api/v1/batches` | a page of the batches, newest first |
| `GET /api/v1/batches/{id}` | the batch and its counters |
| `GET /api/v1/batches/{id}/jobs` | a page of its jobs, with the status of each |
| `POST /api/v1/batches/{id}/cancel` | cancels its jobs that wait |

In SQL, `enqueue_batch_v1(batch jsonb)` creates one ([below](#enqueue_batch_v1)). `/to/` does not: a request there is
one job.

### Request

```jsonc
// POST /api/v1/batches
{
  "key": "invoices-2026-12",
  "jobs": [                               // 1 to 1000
    { "url": "https://billing.example/invoices", "body": { "customer": 1 },
      "retry": { "policy": "exponential", "count": 5, "delay": 2 }, "flow_key": "billing" },
    { "url": "https://billing.example/invoices", "body": { "customer": 2 }, "key": "invoice-2" }
  ],
  "callback": { "url": "https://me.example/hooks/irisqo" }
}
```

| Field | Type | Rules |
|---|---|---|
| `jobs` | array | Required, 1 to 1000 jobs of [JSON v1](json-v1.md), without a schedule (`cron`, `interval`, `tz`, `until`). `at`, `delay`, `retry`, `flow_key`, `priority`, `key` and `callback` work as in a single job. |
| `key` | string | 1 to 255 visible ASCII characters, no space. Makes a repeat safe, see [Keys](#keys). |
| `callback` | object | As the [callback](callbacks.md#request) of a job, without `types`. See [Callback](#callback). |

The whole request is up to `--max-batch-body-size` (4 MiB by default, or `--max-body-size` when that is more); the body
of each job is up to `--max-body-size`, as in a single request.

### Answer

```jsonc
{ "id": 7, "key": "invoices-2026-12", "job_ids": [101, 102] }   // in the order of the request
```

| Status | When |
|---|---|
| `201 Created` | A new batch. `Location: /api/v1/batches/7`. |
| `200 OK` | The batch of a repeated `key`; `job_ids` are the jobs still kept. Nothing is queued. |
| `400 Bad Request` | Invalid fields, no jobs, or a job `key` twice in the batch. |
| `409 Conflict` | A job `key` that another job already has. |
| `413 Content Too Large` | Over 1000 jobs or over the size. |

One invalid job refuses the batch, and nothing is stored. The problem lists every error of every job; inside a batch
the field of a job is named with its place, from 0:

```json
{
  "title": "Invalid parameters", "status": 400, "detail": "2 parameters are invalid.",
  "errors": [
    { "parameter": "jobs[3].url", "detail": "must be an http, https or noop URL" },
    { "parameter": "callback.method", "detail": "must be POST or PUT" }
  ]
}
```

### Keys

- **The key of the batch** works as the key of a job: a repeat returns the existing batch, whatever its jobs, so a
  `POST` whose answer was lost is repeated safely. The API checks the request first, so the repeat has to be valid
  too, else it is a `400`; `enqueue_batch_v1` looks at the key alone. It is looked up before the keys of the jobs: a
  repeat is a `200`, not a conflict with its own jobs. The keys of batches and of jobs are apart: `order-42` may be
  both. It is held while the batch is kept.
- **The key of a job** that exists already, in this queue or twice in the request, refuses the batch. A single job
  returns the existing one instead; here that job would be outside the batch, perhaps still running when the callback
  says that all have ended. The `409` names each such key and the id of its job.

Give the batch a `key` when its jobs have keys: without it, a repeat after a lost answer is a `409`.

### The state of a batch

```jsonc
// GET /api/v1/batches/7
{
  "id": 7, "key": "invoices-2026-12",
  "created_at": "2026-12-20T10:00:00Z",
  "finished_at": "2026-12-20T10:04:12Z",  // absent while the batch is open
  "total": 1000,
  "completed": 990, "failed": 7, "cancelled": 2,
  "deleted": 1,                           // deleted by hand before the batch finished
  "remaining": 0,                         // total less the four above
  "succeeded": false,                     // only when finished: completed = total
  "callback": { "url": "https://me.example/hooks/irisqo", "mode": "webhook" },   // as declared, when there is one
  "callback_job_id": 1204                 // the callback job, when one was made
}
```

An open batch is counted on request. A finished one has the counters of the moment it finished: they stay as they are
when the retention deletes its jobs or a job is retried. `callback` is as in the `meta` of a job: of its
`headers` only the values of the open ones are shown.

`GET /api/v1/batches/{id}/jobs` gives its jobs, oldest first, as a [list of jobs](json-v1.md#list-of-jobs): `status` filters (the states of the
UI: `scheduled`, `retrying`, `waiting`, `enqueued`, `processing`, `completed`, `failed`, `cancelled`), `limit` and
`cursor` page as there. It shows the jobs as they are now, so after a manual retry it may differ from
the counters. `GET /api/v1/jobs/{id}` of a job of a batch has its `batch_id`.

### The list

`GET /api/v1/batches?state=open&limit=10` answers `{ "limit", "cursor", "next_cursor", "data" }`, as the
[list of jobs](json-v1.md#list-of-jobs);
each item of `data` is the batch as above. Newest first, by `id`.

| Parameter | Rules |
|---|---|
| `state` | `open` or `finished`; both when absent. |
| `key` | The whole key: at most one batch. |
| `limit` | 1 to 100, 10 when absent: each open batch of the page is counted, about 0.5 ms for 1000 jobs. |
| `cursor` | The `next_cursor` of the previous page; it is null on the last one. |

## When a batch is finished

A job counts by its **outcome**, not by its attempts: a job that waits for a retry keeps the batch open.

| What happens | The batch |
|---|---|
| the last attempt fails | counts it as `failed` |
| a user cancels the job | counts it as `cancelled` |
| the job is in a paused flow, or its `at` is next month | stays open until then |
| an instance dies | stays open: the job runs again after its lease |
| a user deletes the job while the batch is open | counts it as `deleted`: how it ended is not known, so the batch did not succeed |
| a user retries an ended job while the batch is open | waits for its new outcome |
| a user retries a job of a finished batch | changes nothing: no second callback, the same counters |
| the callback of a job runs, or fails | does not see it: the callback of a job is not a job of the batch |

A batch has no deadline of its own: what bounds it is the `retry` and the `timeout` of its jobs.

### Cancel

`POST /api/v1/batches/{id}/cancel` cancels the jobs that wait: scheduled, between retries, in a flow, in the queue.
Each is cancelled as by `POST /api/v1/jobs/{id}/cancel`, in a transaction of its own, and makes its own `cancelled`
callback if it has one. It answers `200` with the state of the batch, `409` when the batch is finished, `404` when
there is none.

A running job is not stopped. When it fails and has retries left, it waits for the next one, as after no cancel:
cancel the batch again to take it. The batch finishes when the last running job ends, with its callback.

## Callback

One type, made once, when the batch finishes, however its jobs ended: `irisqo.batch.finished`. Whether all went well is
in the body, `data.batch.succeeded`. The name is not `completed`: for a job that means a success.

```jsonc
{
  "type": "irisqo.batch.finished",
  "timestamp": "2026-12-20T10:04:12Z",    // finished_at
  "data": {
    "batch": {
      "id": 7, "key": "invoices-2026-12",
      "created_at": "2026-12-20T10:00:00Z",
      "total": 1000, "completed": 990, "failed": 7, "cancelled": 2, "deleted": 1,
      "succeeded": false
    },
    "unsuccessful": [                     // every failed and cancelled job, by id
      { "id": 131, "key": "invoice-31", "status": "failed" },
      { "id": 140, "status": "cancelled" }
    ],
    "url": "https://irisqo.example/api/v1/batches/7"    // with --public-url; else the path
  }
}
```

`unsuccessful` is whole: a batch has at most 1000 jobs. It is `[]` when there are none. The responses are not in it: read them at
`GET /api/v1/jobs/{id}/result`.

| `mode` | Body | Headers |
|---|---|---|
| `webhook` (default) | the JSON above | `webhook-*`, as [Standard Webhooks](callbacks.md#headers) |
| `relay` | the same JSON: a batch has no response of its own to relay | `Irisqo-*`, with `Irisqo-Batch-Id`, `Irisqo-Batch-Key` (when it has a key) and `Irisqo-Event-Type`; no `Irisqo-Parent-*` |

Everything else is as in the callback of a job: the `cb_` key, the [signature](callbacks.md#signature), its own
retries, timeout, `flow_key` and priority, the same defaults, the target checks. The callback goes on the trace
of the request that created the batch.

**The next step.** `relay` to `/to/` of irisqo queues the next job when the batch ends, with the summary as its body
([A chain through irisqo](callbacks.md#a-chain-through-irisqo)). It is queued after failures too: the target looks at
`succeeded`.

**The callback and retries by hand.** A failed job retried after the callback makes no second one. To hear of it, give
the job a callback of its own.

## enqueue_batch_v1

`enqueue_batch_v1(batch jsonb) RETURNS bigint` creates a batch inside the caller's transaction, the
[outbox](outbox.md) of a fan-out, and returns its id. `batch` is the JSON of the API.

```sql
BEGIN;
UPDATE billing_runs SET status = 'queued' WHERE month = '2026-12';
SELECT irisqo.enqueue_batch_v1(jsonb_build_object(
    'key', 'invoices-2026-12',
    'jobs', (SELECT jsonb_agg(jsonb_build_object(
                'url', 'https://billing.internal/invoices',
                'body', jsonb_build_object('customer', c.id)) ORDER BY c.id)
             FROM customers c WHERE c.active),
    'callback', jsonb_build_object('url', 'https://billing.internal/hooks/invoices')));
COMMIT;
```

- The checks are those of `enqueue_v1` for each job (unknown fields are refused) and of the API for the batch; the limit
  is 1000 jobs, with none on the size. No rows in the query above is `jobs: null`, an error: skip the call.
- `traceparent` and `tracestate` of the batch are fields too, for its callback; each job has its own.
- An error fails the transaction of the caller. It names the first invalid job: `jobs[3]: …`. A job `key` that exists is
  a `unique_violation` (`23505`).
- A repeated `key` returns the id of the existing batch and does not look at `jobs`.
- A role other than the owner needs, besides the [grants](sql.md#enqueue_v1) of `enqueue_v1`:
  `GRANT SELECT, INSERT ON irisqo.batches`.

`enqueue_v1` and `enqueue_batch_v1` share one function for a job, `insert_job_v1(job jsonb, p_batch_id bigint)`: the
checks are written once. `enqueue_v1` keeps its arguments and its behaviour.

## Schema

```sql
CREATE TABLE batches (
    id          bigint PRIMARY KEY GENERATED ALWAYS AS IDENTITY,
    key         text NULL,
    created_at  timestamptz NOT NULL DEFAULT now(),
    meta        jsonb NOT NULL,          -- callback, traceparent, tracestate
    total       int NOT NULL CHECK (total > 0),
    -- written once, when it finishes
    finished_at timestamptz NULL,
    completed   int NULL,
    failed      int NULL,
    cancelled   int NULL,                -- deleted = total - completed - failed - cancelled
    callback_job_id bigint NULL          -- no foreign key: kept after the job is deleted
);
CREATE UNIQUE INDEX ux_batches_key     ON batches (key) WHERE key IS NOT NULL;
CREATE INDEX ix_batches_open           ON batches (id) WHERE finished_at IS NULL;
CREATE INDEX ix_batches_finished_at    ON batches (finished_at, id) WHERE finished_at IS NOT NULL;

-- in `jobs`
batch_id bigint NULL
CREATE INDEX ix_jobs_batch_id ON jobs (batch_id, id) WHERE batch_id IS NOT NULL;
-- the callbacks, of jobs and of batches: the filter of the job list
CREATE INDEX ix_jobs_callbacks ON jobs (id) WHERE meta ? 'callback_as';
```

The upgrade, and the indexes on a big `jobs`: [migrations.md](migrations.md#building-the-indexes-of-jobs-first).

`batch_id` has no foreign key: a batch is deleted only when it has no jobs, and no job joins it later.

**The callback job** has no `parent_id` (it has no parent job) and no `batch_id` (it is not a job of the batch). Its
`meta.callback_batch_id` says which batch made it, its history `callback of batch 7`.

## How it works

### Creating

One transaction: the row of `batches`, the jobs in the order of the request, each with its row in `scheduled`, `waiting`
or `enqueued` and in `history`. Both inserts have `ON CONFLICT (key) WHERE key IS NOT NULL DO NOTHING`: the indexes on
`key` are partial, and without the predicate Postgres finds no index for the conflict and refuses the statement.

- When the key exists, the batch is read in a new statement. It may be gone by then (the retention): then the insert is
  tried again.
- Fewer rows inserted in `jobs` than the batch has is the `409`, after a rollback.
- The insert waits for another transaction that holds the same key, as `enqueue_v1` does: only its commit says whether
  the key is taken. The API inserts the jobs in the order of their keys, so two batches with the same keys wait one way
  and the later one gets the `409`; the ids are given before, in the order of the request. SQL inserts them as they come:
  two transactions with the same keys in another order may deadlock. Postgres ends one: the API repeats its own once, in
  SQL the caller repeats the transaction.

The workers and the promoter are woken after the commit, as for a job.

### Finishing

No outcome writes to `batches`, and none tells anybody about its batch: the completer, a cancel and a delete stay as they
are. A counter in the row would make the outcomes of 1000 jobs wait for one lock, one after another. Instead the
scheduler looks: on each tick (`poll_interval`, 1 s), as its last step, it looks through the open batches
(`ix_batches_open`) for those that have no job left without a row in `processed`.

- One query finds the oldest open batch after a given id whose jobs have all ended. The tick finishes it and asks for the
  next one, until there is none or `poll_interval` is spent.
- Each tick starts at the oldest open batch again: what is left of this tick goes first in the next one, and new batches,
  however many, do not keep it from the old ones. Nothing is kept between the ticks.
- The jobs of a batch are looked at from the newest id, which usually ends last, so most checks of an open batch stop at
  the first job.
- There is nothing to lose: a process that dies, an outcome written by an older version, a change by hand in SQL are
  all seen by the next tick.

The cost of a tick that finds no ended batch, measured on Postgres 17 with the data in memory:

| Open batches | The query |
|---|---|
| 10 000 of 100 jobs, the newest job not ended | 15 ms |
| 1000 of 1000 jobs, only the oldest job not ended (the worst case) | 330 ms |

The query looks at all the open batches, and only the 10 s of a background call bound it: some 30 000 batches of the
worst case would be too many, and none would finish.

Every instance with the role `scheduler` looks on its own. Without one no batch finishes, as no delayed job runs.

Each batch found is finished in a transaction of its own:

```sql
-- 1. take it; another scheduler has it: skip
SELECT key, created_at, meta, total FROM batches
WHERE id = $1 AND finished_at IS NULL
FOR UPDATE SKIP LOCKED;

-- 2. count and list, in one new statement: a snapshot taken after the lock
SELECT count(*) AS jobs, count(p.id) AS ended,
       count(*) FILTER (WHERE p.status = 'completed') AS completed, …,
       coalesce(jsonb_agg(jsonb_strip_nulls(jsonb_build_object('id', j.id, 'key', j.key, 'status', p.status))
                          ORDER BY j.id)
                    FILTER (WHERE p.status <> 'completed'), '[]') AS unsuccessful
FROM jobs AS j LEFT JOIN processed AS p ON p.id = j.id
WHERE j.batch_id = $1;
-- ended < jobs (a retry by hand came in between): ROLLBACK, the batch stays open

-- 3. finish, with the callback job, its queue row and its history
UPDATE batches SET finished_at = now(), completed = …, callback_job_id = … WHERE id = $1;
```

- **One callback.** The lock lets one scheduler in, and the row it leaves behind is not `finished_at IS NULL`. The
  callback commits with `finished_at`: neither without the other.
- **It waits for nobody.** A locked batch is skipped. The one that holds it finishes it, or fails and leaves it to the
  next tick.
- **One snapshot.** The counters and `unsuccessful` come from the same statement, so the callback never reports a failure
  it does not list. That snapshot is the end of the batch: a retry or a delete by hand that commits after it changes
  nothing, as one made after the finish.
- A callback that cannot be sent (a forbidden header in a row written by hand) or read is not made;
  the batch finishes without it, with a line in the log.

### Retention

- The jobs of an open batch are not deleted, however old: the callback has to list them.
- So the purge of `processed` no longer starts from the oldest row each time: old jobs of open batches would be read
  again by every statement. It looks at 1000 rows by `(at, id)`, deletes the ones it may, and goes on after the last one
  it looked at, also when it deleted none. When its time is up, the next run goes on from there; at the end it starts
  again.
- After the finish each job goes by its own class, `--retention` or `--retention-failed`, counted from the end of the
  batch, not of the job: the receiver of the callback can read the results of a batch that took weeks. The batch is deleted when it
  has no jobs left, and its `key` is free again:

  ```sql
  DELETE FROM batches WHERE id = ANY(ARRAY(
      SELECT b.id FROM (
          SELECT id FROM batches
          WHERE finished_at < now() - $1 AND (finished_at, id) > ($2, $3)
          ORDER BY finished_at, id LIMIT 1000
      ) AS b
      WHERE NOT EXISTS (SELECT 1 FROM jobs AS j WHERE j.batch_id = b.id)))
  ```

  `$1` is the shorter of the periods that are on (`0` is off: kept for ever), `$2` and `$3` the last batch looked at, as
  above (the service also gets it back, left out here). `ix_batches_finished_at` is for this query: the batches still
  within the period are not read. With both periods `0` no batch is deleted, not even one whose jobs were all deleted by
  hand, and its `key` stays taken.
- A batch that never ends (a paused flow, a retry of months) is kept with its jobs: cancel it.

## Guarantees

- The jobs of a batch are all queued or none, with the transaction of the caller in `enqueue_batch_v1`.
- A batch finishes once, after the outcome of its last job. Its callback job is made once, in the same transaction
  (unless it [cannot be sent](#finishing)).
- The callback is delivered as any job: tried until a `2xx` or until its retries end, then it is `failed` and waits in the
  UI. It can arrive twice: drop duplicates by the signed id, `webhook-id` in `webhook`, `Irisqo-Job-Id` in `relay`.
- The callback is made by the next tick of a scheduler, within about 1 s of the last outcome; later when a tick has more
  to do than fits in it.
- The counters of a finished batch do not change.
- No order: neither of the jobs of a batch, nor between the callbacks of its jobs and its own.

## UI

The UI shows and does nothing that the API cannot:

| UI | API |
|---|---|
| `/ui/batches`: newest first, `open` or `finished`, the progress (`990 / 1000 · 7 failed`) | `GET /api/v1/batches`, `state` |
| its search, by the whole `key` or the `id`, as in the job list | `key`; `GET /api/v1/batches/{id}` |
| `/ui/batches/{id}`: the counters, the callback (URL, mode, the job that delivers it) | `GET /api/v1/batches/{id}`: `callback`, `callback_job_id` |
| its jobs, with a filter by status | `GET /api/v1/batches/{id}/jobs`, `status` |
| `Cancel`, while it is open (`/ui/batches/{id}/cancel`) | `POST /api/v1/batches/{id}/cancel` |
| the page of a job links to its batch | `batch_id` of the job |
| the page of the callback job: `Callback of batch 7` | `meta.callback_batch_id` of the job |

In the job list the callback of a batch is under the source `Callbacks`, not `Direct`. A batch is created only by the API
and by SQL: the UI has no form for it.

## Not in this version

- **Adding jobs to an open batch.** Its jobs are known from the start, so a batch cannot finish before the client has
  given all of them. It can be added later without a change of what is here: `POST /api/v1/batches/{id}/jobs` locks the
  row of the batch, as the finish does, then either adds the jobs to it or finds it finished, a `409`. Two uses, two needs:
  - a job that fans out into its own batch, which stays open while that job runs: the job has to know the batch (a header
    `Irisqo-Batch-Id`), and its retry adds the same jobs again, so a `key` that is in this batch already has to be a
    repeat, not a conflict;
  - a client that loads a batch in portions: the first ones may end before the last is sent, so the batch needs an
    explicit close, and a rule for a client that never closes it.
- **`types`, or separate callbacks for success and failure.** One type with `succeeded` is enough for a receiver; a
  filter can be added later.
- **An empty batch.** Refused: more often a mistake of the client than a wish for a callback.
- **A faster finish.** The process that writes an outcome could name its batch to the scheduler's check at once, as the
  promoter gets its flows. It needs no migration; worth it when the query gets long.
- **More than 1000 jobs.** Split them: each batch has its own callback, and the receiver counts them.
- **Retry of the failed jobs of a batch at once, deleting a batch.**
- **Nested batches and graphs.** A chain is a `relay` to `/to/`.
