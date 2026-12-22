# Job JSON v1

The one description of a job: the body of `POST /api/v1/jobs` and `PUT /api/v1/schedules/{id}`,
the argument of `enqueue_v1(job jsonb)`, and the `meta` of a job that `GET /api/v1/jobs/{id}`
returns. `/to/` and the "New job" form take the same fields as flat parameters.

Several jobs at once, with one callback when all of them have ended: [Batches](batches.md).

## Request

```jsonc
{
  "url": "https://pay.example/charge",   // required
  "method": "POST",
  "headers": { "content-type": "application/json" },
  "body": { "order_id": 7 },
  "key": "order-42",
  "at": "2030-01-01T00:00:00Z",

  "retry": { "policy": "exponential", "count": 5, "delay": 2, "max_delay": 300 },
  "timeout": 10000,
  "flow_key": "payments",
  "priority": 10,

  "callback": {
    "url": "https://me.example/hooks/irisqo",
    "mode": "webhook",
    "headers": { "authorization": "Bearer cb-secret" },
    "retry": { "policy": "fixed", "count": 10, "delay": 30 }
  }
}
```

### Fields

An optional field set to `null` is the same as one left out, in `retry` and `callback` too.

| Field | Type | Default | Rules |
|-------|------|---------|-------|
| `url` | string | — | Required. `http://` or `https://` is the `http` sink; `kafka://cluster/topic?key=…` is a [Kafka message](kafka.md); `noop://…` is the `noop` sink (completes at once, does nothing). Stored in its canonical form (WHATWG URL): lowercase host, an IDN host as punycode, no default port, `.` and `..` resolved, the rest percent-encoded. `enqueue_v1` stores it as given. |
| `method` | string | `POST` | HTTP method, any case (`post` is `POST`). `http` sink only. |
| `headers` | object of strings | — | Headers for the target. Names that differ only by case are refused. |
| `body` | any JSON | — | A string is sent as it is, any other value as JSON text (`content-type` defaults to JSON). |
| `body_base64` | string | — | Base64 of a binary body. Not together with `body`. |
| `tombstone` | boolean | `false` | `true` sends a null value, [a tombstone](kafka.md#a-tombstone). Only for a `kafka` sink with a `?key=`, not together with `body` or `body_base64`. |
| `key` | string | — | 1 to 255 visible ASCII characters, no space. A repeated key returns the existing job while it is kept (`--retention`, `--retention-failed` for a failed one). Sent to the target as `Irisqo-Job-Key`. With `cron` or `interval`, the schedule id. |
| `at` | string or number | now | RFC 3339 time or unix seconds, to the second: a fraction is dropped. Not together with `delay`. A time in the past runs now. |
| `delay` | number | — | Seconds from now, up to 999999999. Not together with `at`. |
| `retry` | object or string | no retries | See [Retry](#retry). |
| `timeout` | number | `--timeout` (3000) | Milliseconds, 1 to 999999999; capped by `--max-timeout`. Refused for a `kafka` sink. |
| `flow_key` | string | — | 1 to 128 characters of `a-z 0-9 . _ : -`, starting with a letter or digit. Empty is none. |
| `priority` | number | 0 | 32-bit integer. Higher runs first among the jobs with a flow, or among those without (the two share the claims); a job of a flow once promoted; equal ones go new jobs before retries, then oldest first. A steady stream of higher ones delays the lower ones without a bound. |
| `callback` | object | no callback | See [Callback](#callback). |
| `cron` | string | — | See [Schedules](#schedules). |
| `interval` | number | — | See [Schedules](#schedules). |
| `tz` | string | `UTC` | See [Schedules](#schedules). |
| `until` | string or number | — | See [Schedules](#schedules). |

Unknown fields: the API ignores them, `enqueue_v1` refuses them (in the job, the callback and a
retry policy). The OpenAPI 3.0 description ([openapi-3.0.yaml](openapi-3.0.yaml)), for client
generators, has the first form of each choice only: `retry` an object, `at` and `until` a time. `traceparent` and `tracestate` are taken from the request headers by the API;
`enqueue_v1` accepts them as fields.

### Retry

```jsonc
{ "policy": "exponential", "count": 5, "delay": 2, "max_delay": 300 }
```

| Field | Type | Rules |
|-------|------|-------|
| `policy` | string | `fixed`, `fibonacci` or `exponential`. |
| `count` | number | Retries before the job fails, 0 to 9999. |
| `delay` | number | Seconds, 0 to 604800. Required for `fibonacci` and `exponential`; `fixed` defaults to 0 (retry at once). |
| `max_delay` | number | Seconds, 0 to 604800. `fibonacci` and `exponential` only; 86400 when absent. |

The delay before retry *n* (0-based):

- `fixed`: `delay`;
- `fibonacci`: `delay` × 1, 1, 2, 3, 5, 8, …;
- `exponential`: `delay` × 1, 2, 4, 8, 16, …;

capped by `max_delay` and spread by ±20 % so that jobs failed together do not retry together.

The API and `/to/` also take the policy as text:

| Text | Object |
|------|--------|
| `none` | `{ "policy": "fixed", "count": 0 }` |
| `N` | `{ "policy": "fixed", "count": N }` |
| `N\|fixed\|S` | `{ "policy": "fixed", "count": N, "delay": S }` |
| `N\|fibonacci\|S` | `{ "policy": "fibonacci", "count": N, "delay": S }` |
| `N\|exponential\|S\|M` | `{ "policy": "exponential", "count": N, "delay": S, "max_delay": M }` |

`,` works as a separator too. `enqueue_v1` takes the object only.

### Callback

A request that irisqo makes when the job reaches its outcome. See [callbacks.md](callbacks.md).

| Field | Type | Default | Rules |
|-------|------|---------|-------|
| `url` | string | — | Required. `http://` or `https://`. |
| `method` | string | `POST` | `POST` or `PUT`, any case. |
| `mode` | string | `webhook` | `webhook` or `relay`. |
| `types` | array of strings | webhook: all three; relay: `irisqo.job.completed` | `irisqo.job.completed`, `irisqo.job.failed`, `irisqo.job.cancelled`. Not empty. |
| `headers` | object of strings | — | Headers of the callback request. |
| `retry` | object or string | exponential, 10 × 300 s, up to 86400 s | As [Retry](#retry); `none` is no retries. |
| `timeout` | number | 30000 | Milliseconds, at least 1. |
| `flow_key` | string | — | As the job's; not inherited from the job. |
| `priority` | number | 0 | As the job's. |

### Schedules

`cron` or `interval` (not both) repeats the job:

| Field | Rules |
|-------|-------|
| `cron` | A cron expression of 5 fields, or 6 with seconds first. |
| `interval` | Seconds between runs, at least 1. |
| `tz` | IANA zone of `cron` (`Europe/Berlin`), default UTC. Only with `cron` or `interval`. |
| `until` | As `at`: no run after it. Only with `cron` or `interval`. |
| `key` | The schedule id; a new ULID when absent. A repeated key declares the schedule again. |

A schedule with no run by its `until` is refused with `400` (`until`, or `interval` / `cron`).

Every run is a new job with the key `{id}-{ULID}`: the schedule id and a new lowercase ULID, up
to 282 characters (the limit of 1 to 255 is for a key the client sets).

The runs missed while irisqo was down are not made up: the waiting run starts once, late, and the
next one is the first time of the rule after it. A target for which a late run is of no use
compares `Irisqo-Scheduled-At` (the time of the run by its rule) with its clock and answers `2xx`
without doing the work: only it knows how late is too late. After
`POST /api/v1/jobs/{id}/run` that time may be ahead of the clock.

`PUT /api/v1/schedules/{id}` takes the same body: the path `id` is the `key`, and `cron` or
`interval` is required. An invalid id is the error of `id`.

### Declaring a schedule again

A service declares its schedules at every start, so an unchanged declaration changes nothing. A declaration is
`cron` or `interval`, `tz`, `until`, `at`, `delay` and the job (`url`, `method`, `retry`, `timeout`, `flow_key`,
`priority`, `headers`, `body`, `callback`); the trace context is not part of it. `at` is compared as written, also
after it has passed, `delay` as the number of seconds; leaving out one that was set is a change.

| Schedule | Declaration | Result | Answer |
|---|---|---|---|
| new | any | the first run at `next(max(at, now))` or `next(now + delay)` | `201`, the first run |
| any | unchanged | nothing: the run, its time and the pause stay | `200`, the last run |
| not paused | changed | the pending run is replaced | `200`, the new run |
| paused | changed | the pending run is cancelled; it stays paused and runs at the new time after a `resume` | `200`, the last run |
| any | changed, the current run running or waiting for a retry | the run goes on; the next run is the first of the new declaration, made when the run ends (the next time of its rule, if that time has passed) | `200`, the last run |
| new, or changed | no run by `until` | nothing | `400` |

The last run keeps its `id` after retention deleted its job; its `key` is then omitted. A run now (below) is
never the last run.

**Runs.** Each run is a new job; a running job, and a retry of it, keep their own request. Only the current run
advances the schedule, once, to the next time of the rule after `max(its time, now)`: the runs a schedule makes never
overlap (a run retried by hand runs on its own), and the times of the rule passed during a long run (and its retries)
are dropped. The schedule is finished when no time is left by `until`.

**Pause and resume.** A pause cancels the pending run if it has not started (a running run and its retries go on);
retried by hand, that run still takes its slot. A `resume` makes the next run when none is pending or running, also
after the current run was cancelled or deleted (an unchanged declaration does not); a finished schedule stays
finished.

**Run now.** `POST /api/v1/schedules/{id}/run` queues a new job of the declaration at once (`201`, a new id
and key `{id}-{ULID}`, a flow and a priority as declared), whatever the state of the schedule, paused and
finished too. It is not a run of the rule: it has no `Irisqo-Scheduled-At`, does not advance the schedule, and
the next run keeps its time, so it can run beside the current one. A run of the same request again is
a new job, not a retry: a receiver drops a repeated `Irisqo-Job-Id`.

**Retention** deletes a schedule only when it is finished, not paused and has no jobs left.

## Response

| Status | When |
|--------|------|
| `201 Created` | A new job, or the first run of a new schedule. |
| `200 OK` | The existing job of a repeated `key`, or the run of a schedule declared again (see above). |
| `400 Bad Request` | Invalid fields: an RFC 9457 problem with `errors`, see [problems.md](problems.md). |
| `503 Service Unavailable` | Repeat after `Retry-After`, see [problems.md](problems.md#other-errors). |

The body is the job (`id`, `key`, `schedule_id`); the same is in the `Location` and `Irisqo-*`
headers. `/to/` answers with the same statuses and headers, without a body.

Errors are named by field, for `/to/` too: `delay`, `retry`, `callback.url`, `callback.retry`.

## Stored meta

`meta` of a job as `GET /api/v1/jobs/{id}` returns it and `jobs.meta` stores it:

```jsonc
{
  "sink": "http",                 // "http", "kafka" or "noop"
  "method": "POST",               // http only, upper case
  "url": "https://pay.example/charge",   // http and kafka
  "tombstone": true,              // kafka only, a null value
  "retry": { "policy": "exponential", "count": 5, "delay": 2, "max_delay": 300 },
  "timeout": 10000,               // the request's, or --timeout
  "flow_key": "payments",
  "priority": 10,
  "callback": {
    "url": "https://me.example/hooks/irisqo",
    "mode": "webhook",
    "headers": { "authorization": "…" },   // the API shows the values of open headers only
    "retry": { "policy": "fixed", "count": 10, "delay": 30 }
  },
  "traceparent": "00-4bf92f35…-01",
  "tracestate": "…",
  "callback_as": "webhook",       // set on a callback job only, by the callback that made it
  "callback_batch_id": 7          // set on the callback job of a batch only: that batch
}
```

- `retry` is always stored as the object; absent means no retries (for a callback: its default).
- Absent optional fields are left out.
- `body`, `headers`, `key`, `schedule_id`, `parent_id`, `batch_id` (the [batch](batches.md) of the job) and `scheduled_at` (the time of a schedule run by its rule) of a job are not in `meta`.
- Nor is its state: `status` (`scheduled`, `retrying`, `waiting`, `enqueued`, `processing`, `completed`, `failed`,
  `cancelled`), `attempt` (from 0) and `status_at`: when a `scheduled` or `retrying` job is due, since when the job
  is in any other status. The list of jobs has them too, and no `body`.

## List of jobs

```http
GET /api/v1/jobs?status=failed&source=schedule&url=pay.example&limit=50
```

- `status`: `active`, `scheduled`, `retrying`, `waiting`, `enqueued`, `processing`, `completed`, `failed`,
  `cancelled` or `all` (default).
- `source`: `schedule`, `callbacks`, `direct` or `any` (default). The runs of a deleted schedule are `direct`.
- `key`: the whole key, at most one job. With an id, read `GET /api/v1/jobs/{id}`.
- `url`: a part of the URL.
- `parent_id`: the [callbacks](callbacks.md#api) of this job.
- `schedule_id`: the runs of this schedule, a run now too. None once the schedule is deleted.

All the filters apply: a completed job with this key is not in `status=active`, and the list is empty.

The answer is `{ "limit": 50, "cursor": null, "next_cursor": 1234, "data": […] }`: newest first, without `body`,
100 jobs per page by default and 1000 at most.

Pass `next_cursor` as `cursor` to get the next page; it is null on the last one. Do not stop at a short page: a search
by URL among finished jobs reads 200,000 job IDs at a time, so its page may have few jobs, or none, and a `next_cursor`
(not with `schedule_id`: it searches all the runs). A search by URL, a `schedule_id`, or a `source` among finished jobs,
that takes over 3 seconds is a `400`: narrow it by other filters.

`GET /api/v1/batches/{id}/jobs` answers the same, oldest first, with `status`, `limit` and `cursor` only.

Every list with a `cursor` pages so: `limit` (100 by default, 1000 at most; for batches 10 and 100) and `cursor` in,
`{ limit, cursor, next_cursor, data }` out. The cursor is a number for the lists of jobs, batches and the history of a
job, a text for the others; a client passes it back as it came.

## Instances

`GET /api/v1/instances` lists the irisqo processes by start time, the newest first. `processing` counts the jobs an
instance holds now.

Filter by `status`: `running`, `stale`, `stopped`, `live` (running or stale) or `all` (default). An instance is stale
after 10 seconds without a heartbeat.

## Statistics

- `GET /api/v1/stats/queue`: the jobs by state now, the lag and the live instances.
- `GET /api/v1/stats/jobs`: the finished jobs of the whole queue by slots of time.
- `GET /api/v1/stats/top-jobs`: up to 20 jobs, the longest (`by=duration`, the default) or those with the most
  attempts (`by=attempt`, only the ones tried again). Of the closed minutes only.
- `GET /api/v1/stats/failing-schedules`: up to 50 active schedules whose last finished run failed. It looks at the last
  10 runs of each and skips the cancelled ones.
- `GET /api/v1/schedules/{id}/stats`: the finished runs of a schedule by the time they were due. The runs now are
  counted apart (`manual`); `retried` counts the runs that needed a retry, not the retries.

```http
GET /api/v1/stats/jobs?period=24h&since=2026-12-14T00:00:00Z
```

| `period` | Slot | Slots | Jobs | Top jobs | Schedule |
|---|---|---|---|---|---|
| `1h` | 1 minute | 60 | yes | yes | yes |
| `6h` | 5 minutes | 72 | yes | yes | yes |
| `24h` (default) | 1 hour | 24 | yes | yes | yes |
| `7d` | 6 hours | 28 | yes | | yes |
| `30d` | 1 day | 30 | yes | | |

`since` is the start of the period, rounded down to a UTC slot; without it the last slot is the current one. For the period
before, pass the `since` of the answer minus the length of the period. A start after the latest period, or before what is kept (30 days of
the job statistics, 24 hours of the top), is a `400`. A schedule has the runs that the retention has not deleted.

```json
{
  "period": "24h",
  "since": "2026-12-14T00:00:00Z",
  "until": "2026-12-15T00:00:00Z",
  "closed_until": "2026-12-15T00:00:00Z",
  "totals": {
    "completed": 9120, "failed": 14, "cancelled": 2, "retried": 31, "released": 0,
    "duration_avg_seconds": 0.21, "duration_max_seconds": 14.2
  },
  "slots": [{ "at": "2026-12-14T00:00:00Z", "completed": 380 }]
}
```

Every slot is there, the empty ones too, with the counts of `totals` (shortened above). A slot that ends after
`closed_until` may still grow: while the scheduler stands still, some of its minutes are not counted until it catches up.

Each instance caches an answer for a second, the top and the failing schedules for 15, and the `404` of a schedule for a
second too. After a `503` wait for `Retry-After`.

## `/to/`

`/to/{url}` takes the target as the path and the fields as `_`-prefixed query parameters:

| Parameter | Field |
|-----------|-------|
| `_delay`, `_at`, `_timeout`, `_retry`, `_flow_key`, `_priority`, `_key` | as in JSON |
| `_cron`, `_interval`, `_tz`, `_until` | as in JSON |
| `_tombstone` | as in JSON, `true` or `false`, the request has no body |
| `_callback_url`, `_callback_method`, `_callback_mode`, `_callback_types`, `_callback_retry`, `_callback_timeout`, `_callback_flow_key`, `_callback_priority` | `callback.*` |
| `Irisqo-Callback-*` headers | `callback.headers` |

Of a parameter given twice the last one counts; a repeated `_tombstone` is refused.

The request's method, headers, body and other query parameters go to the target, the parameters as they
came (`%20` does not become `+`), so a presigned URL keeps its signature. Only a `'` of an HTTP URL
becomes `%27`, as in JSON. `_retry` and `_callback_retry` are the text form of a policy; `_callback_types` is a comma-separated
list. Errors are named as the JSON fields (`delay`, `callback.url`).
