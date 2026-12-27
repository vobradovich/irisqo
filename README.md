<div align="center">

<p align="center"><a href="https://irisqo.dev"><img src="assets/logo.svg" alt="irisqo" width="160"></a></p>

<h1>irisqo: a self-hosted HTTP job queue on Postgres</h1>

<p>A job is an <strong>HTTP request</strong>. irisqo stores it in Postgres and handles delivery,
retries, scheduling and concurrency. Like QStash or Zeplo, but on <strong>your</strong> Postgres,
calling <strong>your</strong> services.</p>

<p align="center">
  <a href="https://github.com/vobradovich/irisqo/actions/workflows/ci.yml"><img alt="CI" src="https://img.shields.io/github/actions/workflow/status/vobradovich/irisqo/ci.yml?style=for-the-badge"></a>
  <a href="LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-blue?style=for-the-badge"></a>
  <img alt="Postgres" src="https://img.shields.io/badge/Postgres-14%E2%80%9318-336791?style=for-the-badge&logo=postgresql&logoColor=white">
  <img alt="Rust" src="https://img.shields.io/badge/Rust-2024-orange?style=for-the-badge&logo=rust&logoColor=white">
</p>

<p align="center"><strong>
  <a href="https://irisqo.dev">Website</a> ·
  <a href="#quick-start">Quick start</a> ·
  <a href="#outbox-embedded-mode">Outbox</a> ·
  <a href="#features">Features</a> ·
  <a href="#api">API</a> ·
  <a href="#ui">UI</a> ·
  <a href="#running">Running</a> ·
  <a href="#docs">Docs</a>
</strong></p>

<p align="center"><a href="docs/screenshots/jobs.png"><img src="docs/screenshots/jobs.png" alt="irisqo UI: the queue stats and the jobs by state" width="900"></a></p>

</div>

---

**Status:** beta: delivery, retries, schedules, the API and the outbox are stable and change only by adding;
flows may still change their design.  
**License:** MIT.

## Quick start

```bash
git clone https://github.com/vobradovich/irisqo && cd irisqo
docker compose up -d          # Postgres and irisqo, built from this checkout
```

Queue a request: prefix its URL with `/to/`.

```bash
curl -i -X POST 'http://localhost:8102/to/https://postman-echo.com/post' \
  -H 'content-type: application/json' -d '{"hello": "irisqo"}'
# HTTP/1.1 201 Created
# location: /api/v1/jobs/1
```

The target gets only the `Irisqo-Forward-*` headers, without the prefix: the caller's own
`Authorization` stays with irisqo ([Headers](#headers)).

```http
POST http://localhost:8102/to/https://orders.internal/api/sync
Authorization: Bearer …
Irisqo-Forward-Authorization: Bearer …
```

Append `/result` to the returned `Location` to read the result. Open <http://localhost:8102/ui> to follow the job.
Compose binds to `127.0.0.1`. The API and UI are open by default. Set
[`IRISQO_API_TOKEN`](#authentication) in `docker-compose.yml` before exposing the port to other hosts.

To use your own Postgres, download a [release](https://github.com/vobradovich/irisqo/releases).
The archives cover Linux (static) and macOS on amd64 and arm64, and Windows on amd64.
`checksums.txt` lists the SHA-256 hashes.

```bash
curl -LO https://github.com/vobradovich/irisqo/releases/latest/download/irisqo-linux-amd64.zip
unzip irisqo-linux-amd64.zip && IRISQO_DB_URL=postgres://user:pass@host/irisqo ./irisqo
```

The binaries are not signed: on macOS a downloaded one runs after `xattr -d com.apple.quarantine irisqo`.

Or build the image once and run it:

```bash
docker build -t irisqo .
docker run -p 127.0.0.1:8102:8102 -e IRISQO_DB_URL=postgres://user:pass@host/irisqo irisqo
```

The first start creates the schema. On a small builder (a 2 GiB VM) add `--build-arg CARGO_BUILD_JOBS=2`.

### Outbox (embedded mode)

Run irisqo in your service's database. Queue the HTTP request in the same transaction as the order.
If the transaction commits, irisqo delivers the request at least once.

```sql
BEGIN;
INSERT INTO orders (id, item) VALUES (42, 'book');
SELECT irisqo.enqueue_v1('{"url": "https://billing.internal/orders/42", "key": "order-42"}');
COMMIT;  -- a ROLLBACK takes the job with it
```

See [Outbox](docs/outbox.md) for permissions and deployment. Run `docker compose up` in
[examples/outbox](examples/outbox/docker-compose.yml) to try it.

### Design

Postgres 14–18 stores the queue. Workers claim jobs with `FOR UPDATE SKIP LOCKED`.
Multiple instances can share a queue. Heartbeats renew leases and the scheduler recovers abandoned jobs.
Delivery is [at least once](#delivery-guarantees). Jobs can run out of order.

### Features

#### Working now

- Queue requests by URL, JSON or SQL. Use a key to prevent duplicate jobs.
- Set delays, timeouts and retry policies. Schedule recurring jobs by interval or cron, with a time zone and end time.
- Limit concurrency and rate per [flow](docs/flow-control-v1.md) or pause a flow (beta).
  Undeclared flow keys allow one job at a time.
- [Send callbacks](docs/callbacks.md) as Standard Webhooks or relay the response to another service.
  Optionally sign deliveries and callbacks.
- Send a job to a [Kafka topic](docs/kafka.md) instead of a URL: an outbox for Kafka (beta).
- Queue jobs as a [batch](docs/batches.md) and get one callback when all of them have ended (beta).
- Manage jobs, schedules and flows through the [API](#api) or [UI](#ui).
- Restrict [targets](#targets) and require [authentication](#authentication).
- Run [roles](#roles) separately, configure [migrations](#migrations) and keep failed jobs longer.
- Export [telemetry](#telemetry) over OTLP or expose Prometheus metrics.
- Install in Kubernetes with the [Helm chart](docs/deploy.md#the-chart).

#### Planned

- [ ] .NET SDK

### Docs

- [JSON v1](docs/json-v1.md): the job, its retry, callback and schedule
- [SQL](docs/sql.md): the schema, transactional enqueue (`enqueue_v1`) and the Postgres settings
- [Outbox](docs/outbox.md): ordering, permissions and deployment
- [Callbacks](docs/callbacks.md): `webhook` and `relay`, signatures, delivery
- [Kafka](docs/kafka.md): messages as jobs, the clusters, rolling it out (beta)
- [Batches](docs/batches.md): many jobs, one callback (beta)
- [Flow control v1](docs/flow-control-v1.md): flows, concurrency and rate (beta)
- [Deploy and runbook](docs/deploy.md): Kubernetes (the chart, a sidecar), upgrades, alerts, what to do when something is wrong
- [Migrations](docs/migrations.md): runs, privileges, poolers
- [Problems](docs/problems.md): the errors of the API
- [Benchmarks](bench/README.md): throughput, latency, a retry storm, a noisy neighbour, `kill -9`, and how to run them
- [.NET example](examples/irisqo-dotnet): EF Core transactions, signed deliveries and deduplication in ASP.NET Core


## API

### Queue
Prefix the target URL with `/to/`. irisqo keeps the method and body, reads
[queue parameters](docs/json-v1.md#to) such as `_key` and `_retry`, and forwards the remaining query parameters.

```http
@host=http://localhost:8102

GET {{host}}/to/https://postman-echo.com/get
```

The response includes `irisqo-job-id` and, when available, `irisqo-schedule-id` and `irisqo-job-key`.
For a schedule, `_key` sets the schedule ID. Each run gets a new key, `{schedule-id}-{ULID}`.

### Headers
The target gets only the body headers (`Content-Type`, `Content-Encoding`, `Content-Language`) and the
ones prefixed with `Irisqo-Forward-`, without the prefix; the caller's own `Authorization`, `Cookie`
and other headers are not forwarded.
```
POST {{host}}/to/https://example.com/hook
Authorization: Bearer token-for-irisqo
Irisqo-Forward-Authorization: Bearer token-for-the-target
Content-Type: application/json
```

The API and UI show header names but mask values with `••••` except for `Content-Type`,
`Content-Encoding`, `Content-Language`, `Accept`, `Accept-Encoding`, `Accept-Language`,
`User-Agent` and `Cache-Control`.

Use `Irisqo-Job-Id` to deduplicate deliveries. Two attempts within a second can share a timestamp and signature.

| Delivery header | Meaning |
|---|---|
| `Irisqo-Job-Id` | Stable across attempts |
| `Irisqo-Attempt` | Starts at 0. Shutdown can cause the same attempt to run again |
| `Irisqo-Job-Key` | ASCII job key, if present. Use it to identify repeated work. Unsigned |
| `Irisqo-Schedule-Id` | Schedule that created the job, if any |
| `Irisqo-Scheduled-At` | Scheduled time in Unix seconds, even after downtime. Absent for manual runs. Unsigned |
| `Irisqo-Timestamp` | Unix seconds at delivery |
| `Irisqo-Signature` | With `--signing-key`, a [signature](docs/callbacks.md#signature) per key, formatted as `v1,<base64>`. HMAC-SHA256 covers `{Irisqo-Job-Id}.{Irisqo-Timestamp}.{body}` |
| `traceparent`, `tracestate` | [Trace context](#traces) |

[Webhook callbacks](docs/callbacks.md) use Standard Webhooks headers.

### Retries
Set `_retry` to the number of retries (up to 9999). By default a job has none.

| Example | Wait before each retry |
|---|---|
| `_retry=3` | Retry immediately |
| `_retry=3\|fixed\|5` | 5 seconds |
| `_retry=3\|fibonacci\|5` | 5, 5, 10 seconds |
| `_retry=8\|exponential\|2\|300` | Start at 2 seconds and double, capped at 300 seconds |

For JSON and `enqueue_v1`, use `{"policy":"exponential","count":8,"delay":2,"max_delay":300}`.
Delays are in seconds, up to 604800 (7 days). Only Fibonacci and exponential policies accept
`max_delay`. The API also accepts the text forms above. Use `"none"` to disable a callback's default retries.

irisqo retries network errors, timeouts, HTTP 408, 425, 429 and 5xx. Other 4xx responses fail immediately.
Delays vary by up to 20%. The default cap is 24 hours. A fixed delay can be longer.
`Retry-After` (seconds or HTTP date) sets a minimum wait up to the policy cap.

### Timeout
`_timeout` sets the request timeout in milliseconds (default `--timeout`, 3000), capped by `--max-timeout` (default 300000).

### Delay
Delay a request by adding the `_delay` (seconds) or `_at` (RFC 3339 or Unix time) query parameter.
```
GET {{host}}/to/https://postman-echo.com/get?_delay=5
```

### Jobs and schedules
All paths below start with `/api/v1`. See [JSON v1](docs/json-v1.md) for fields and examples.

| Request | Action |
|---|---|
| `GET /jobs`, `GET /jobs/{id}` | List jobs with their status ([filters and pages](docs/json-v1.md#list-of-jobs)) or read one |
| `POST /jobs` | Submit a JSON job. The method defaults to POST. Use HTTP, HTTPS, [`kafka://…`](docs/kafka.md) for a Kafka message, or `noop://…` for a job that completes without a request |
| `GET /jobs/{id}/result`, `GET /jobs/{id}/result/raw` | Read the result or raw response body |
| `GET /jobs/{id}/history` | Read job history |
| `POST /jobs/{id}/cancel` | Cancel a pending job, otherwise return 409 |
| `POST /jobs/{id}/run` | Run a scheduled or retrying job now, otherwise return 409 |
| `POST /jobs/{id}/retry` | Run a processed job again, otherwise return 409 |
| `DELETE /jobs/{id}` | Delete a job |
| `POST /batches` | Queue up to 1000 jobs, all or none, with one callback when all have ended |
| `GET /batches`, `GET /batches/{id}`, `GET /batches/{id}/jobs` | List batches, read one or its jobs |
| `POST /batches/{id}/cancel` | Cancel the waiting jobs of a batch |
| `GET /schedules`, `GET /schedules/{id}` | List schedules or read one |
| `PUT /schedules/{id}` | Create or update a schedule |
| `POST /schedules/{id}/pause` | Pause and cancel the pending run |
| `POST /schedules/{id}/resume` | Resume a paused or stopped schedule |
| `POST /schedules/{id}/run` | Run now without moving the next run |
| `DELETE /schedules/{id}` | Delete a schedule |
| `GET /jobs?schedule_id={id}` | List the runs of a schedule |
| `GET /schedules/{id}/stats` | Count the runs of a schedule [over a period](docs/json-v1.md#statistics) |
| `GET /stats/queue` | Count the jobs by state |
| `GET /stats/jobs` | Count the finished jobs over 1 hour to 30 days, by slots |
| `GET /stats/top-jobs` | List the slowest jobs or those with the most attempts |
| `GET /stats/failing-schedules` | List the failing schedules |

A new job or schedule returns `201 Created`. An existing one returns `200 OK`.
Reusing a job key returns the same job until retention or deletion removes it.

Use `cron` or `interval` to [declare a schedule](docs/json-v1.md#schedules) with PUT, a JSON job or
`/to/` (`_cron` or `_interval`). For job submissions, the key becomes the schedule ID.
Repeating a declaration preserves the pending run and any pause. Changing it replaces the pending run
unless paused. Running jobs and retries finish with their original request.

`cron` has 5 fields (`minute hour day month weekday`) or 6 with seconds first; weekdays are
`0`–`7` from Sunday (`0` and `7`) or names (`MON`). It runs by the clock of `tz` (an IANA name,
default UTC), as cron does when the clock changes: a fixed time that is there twice runs once, at
the first; one that is not there runs when the clock jumps over it; a frequent rule (`*/15 * * * *`,
`0 * * * *`) runs at the times the clock shows.

The API also lists [instances](docs/json-v1.md#instances) and undeclared flows, and lets you list, read, create, update, pause,
resume and delete flows. See [OpenAPI 3.1](docs/openapi.yaml), `GET /api/v1/openapi.json` or
`irisqo openapi`. Run `UPDATE_SPEC=1 cargo test` to refresh the specs.
[OpenAPI 3.0](docs/openapi-3.0.yaml) simplifies unions for code generators. It uses objects for
`retry`, timestamps for `at` and `until`, and enum tags for variants.

### Errors
Errors are `application/problem+json` ([RFC 9457](https://www.rfc-editor.org/rfc/rfc9457)).
Invalid job parameters are rejected with `400` and every problem at once:
```json
{
  "type": "https://github.com/vobradovich/irisqo/blob/main/docs/problems.md#invalid-parameters",
  "title": "Invalid parameters",
  "status": 400,
  "detail": "2 parameters are invalid.",
  "errors": [
    { "parameter": "delay", "detail": "must be a number of seconds" },
    { "parameter": "cron", "detail": "needs 5 or 6 fields, got 4: e.g. */15 * * * *" }
  ],
  "trace_id": "4bf92f3577b34da6a3ce929d0e0e4736"
}
```
A missing resource or unavailable result returns `404` with a reason in `detail`.
Deleting a missing job or schedule returns `204`. See [Problems](docs/problems.md).

### Authentication

Outside development, irisqo logs a warning if authentication is disabled.
Set `IRISQO_API_TOKEN` to require `Authorization: Bearer <token>` on `/to/*` and `/api/v1/*`.
Missing or invalid credentials return `401` with `WWW-Authenticate: Bearer`.
Each token needs at least 16 characters. Generate one with `openssl rand -hex 32`.
For rotation, list both tokens separated by a comma, then remove the old one.
`/live`, `/ready` and `/metrics` require no token.

Sign in at `/ui/login` with the same token. The `HttpOnly`, `SameSite=Lax` cookie holds an expiry
signed with the token. It expires after a week or becomes invalid when you remove the token.
Behind an HTTPS proxy, set `X-Forwarded-Proto: https` for a `Secure` cookie. Log out from the header.

### Targets
Outside development a job cannot call a non-public address: loopback, the private networks
(`10/8`, `172.16/12`, `192.168/16`, `fc00::/7`), link-local (`169.254/16` with the cloud metadata
service, `fe80::/10`), CGNAT, multicast and the other reserved ranges. A blocked IP address or `localhost`
in the URL is refused when the job is created (`400`, `url`: `is a private address`). A host name is
checked when it is resolved, and the connection goes only to the addresses that pass: a job whose
name resolves only to private addresses fails without retries (`Blocked target`). Redirects are not
followed.

`--allow-targets 10.1.0.0/16,192.168.1.10` (`IRISQO_ALLOW_TARGETS`) allows these networks anyway
(in Kubernetes the range of the Services: [Allowed targets](docs/deploy.md#allowed-targets));
`--env development` allows every address.

## UI
Open `/ui` or follow the redirect from `/`. Askama renders the pages and [htmx](https://htmx.org)
updates them in place. The binary includes all scripts and the layered stylesheet (`assets/app.css`).
The content security policy blocks inline scripts and styles.

Lists switch to cards on narrow screens. Rows have icon buttons and confirmations open in a
`<dialog>` on the page. The theme follows the system until you choose light or dark in the header.
The browser saves your choice. **Live** pauses or resumes automatic updates. Lists refresh every
2 seconds by default, or every 5 seconds for Instances and searches that scan job ID windows.

The UI checks `Sec-Fetch-Site` on writes and falls back to comparing `Origin` with the host
(`X-Forwarded-Host` behind a proxy). Cross-site writes return `403`.

<p align="center"><img src="docs/screenshots/tour.webp" alt="The pages of the UI in turn: jobs, a job, schedules, a schedule, flows, stats, instances, a new job and the jobs on a phone" width="900"></p>
<p align="center"><sub>Full size: <a href="docs/screenshots/jobs.png">Jobs</a> · <a href="docs/screenshots/job.png">Job</a> · <a href="docs/screenshots/schedules.png">Schedules</a> · <a href="docs/screenshots/schedule.png">Schedule</a> · <a href="docs/screenshots/flows.png">Flows</a> · <a href="docs/screenshots/stats.png">Stats</a> · <a href="docs/screenshots/instances.png">Instances</a> · <a href="docs/screenshots/new-job.png">New job</a> · <a href="docs/screenshots/phone.png">Jobs on a phone</a></sub></p>

- **Jobs** shows queue totals and filters by state and source. Expand a row for its history.
  A six-segment bar shows attempts. Finished jobs show the last attempt's duration.
  Search updates as you type. Numbers match IDs or keys. Other searches need at least three
  characters and match a key, else parts of URLs. When results can include finished jobs, URL search
  scans the newest 200,000 job IDs with a 3-second deadline. Choose **Search older jobs** for the next window.
  **Select** pauses the list and adds checkboxes: run now, retry or cancel the picked jobs of a page.
  Jobs in the wrong state are skipped and counted. Completed jobs are never sent again this way.
  **All matching…** selects every job of the list, up to 20,000, on all its pages. The action asks first, then shows
  its progress and can be stopped; it works while the tab is open. Pick one status, or **Active** to cancel all
  the pending jobs. A URL search reads every job, for 15 seconds at most, one search at a time. Cancel leaves out
  the jobs of schedules, and so does Retry of cancelled jobs.
- **Job** shows the request, result, history and scheduled time. Retry, clone, cancel or delete the job.
  Copy keys, trace IDs and bodies. Set `--trace-url` to link to a trace viewer.
- **New job** previews the equivalent `/to/` request and uses the same validation. Both preview and
  submission use POST bodies to keep headers out of URLs. Clone and schedule edits preserve callbacks
  and masked headers. Re-enter masked values if the target origin changes. Reopen the form if another
  edit changed the schedule.
- **Schedules** shows each rule, state, next run and last run. Run now, pause, resume, edit or delete.
  Search by a part of the ID or URL; the list shows 50 schedules per page.
  Open a schedule for its declaration, history chart and runs, newest first. Runs show the scheduled
  time in the schedule's time zone or “run now”. Expand a run for its history. Choose 1 hour, 6 hours, 24 hours or 7 days.
- **Flows** shows limits and waiting jobs. Up to 12 slots appear as segments. Larger limits use a progress bar. Create, edit, pause, resume or delete a flow.
- **Stats** charts finished jobs over 1 hour, 6 hours, 24 hours, 7 days or 30 days.
  Bars span 1 minute, 5 minutes, 1 hour, 6 hours or 1 day respectively.
  Both charts have arrows to move between periods. Select a bar to drill down where available.
  Stats also shows retries, releases, average and longest durations, and schedules whose last run failed.
  For periods up to 24 hours it lists the slowest jobs and those with the most attempts; expand a row
  for its history.
  [Minute totals](docs/sql.md#stats) close 30 seconds after each minute ends. Recent counts update
  at most once a second, the lists every 15 seconds. The [API](docs/json-v1.md#statistics) has the same data. Very short retention can delete jobs before they count.
- **Instances** shows roles, state, start time, last heartbeat, held jobs and results from the past 24 hours.
- **Settings** shows this instance's options read-only and hides secrets.

## Running

```bash
cargo run --release -- --help
```

Set `IRISQO_DB_URL` to your Postgres URL. Use environment variables or a `.env` file for secrets
because command-line arguments can appear in `ps`. Options that take values accept an `IRISQO_`
variable, for example `IRISQO_MAX_TIMEOUT` or `IRISQO_ENV`. Command-line values take precedence.
`--no-wake`, `--no-migrate` and `--no-create-schema` are command-line flags only.

| Option | Default | Purpose |
|---|---|---|
| `--port` | 8102 | HTTP port |
| `--workers` | 16 | Worker tasks per instance |
| `--db-url` | — | Required Postgres URL, e.g. `postgres://user:pass@host/db` |
| `--db-connections` | 32 | Connections per instance. Keep the total below Postgres `max_connections`. See pool sizing below |
| `--db-schema` | irisqo | Schema for tables and functions |
| `--db-statement-timeout` | — | Background connection `statement_timeout` in ms, up to 10000. Omit with PgBouncer. Set `idle_in_transaction_session_timeout` on the server in either case. See [Connection poolers](docs/migrations.md#connection-poolers) |
| `--interval` | 200 | ms before the first re-poll of an empty queue; the pause doubles with each empty poll and starts over when a claim finds jobs |
| `--max-interval` | 1000 | ms, longest pause between polls of an empty queue |
| `--no-wake` | — | a job queued by the API, the UI or the scheduler of this process does not wake its worker: it waits for the next poll (fewer, larger claims, a delay up to `--max-interval`) |
| `--prefetch` | 4 | Concurrent jobs per worker. The instance can run `workers × prefetch` jobs (64 by default) |
| `--timeout` / `--max-timeout` | 3000 / 300000 | default and max request timeout, ms; `--max-timeout` at most 999999999 (the longest `timeout` of `enqueue_v1`) |
| `--retention` | 7d | Keep completed and cancelled jobs and stopped instances for e.g. `7d`, `2d10h` or `12h`. Use `0` to keep indefinitely. Only finished, unpaused schedules with no jobs left are removed |
| `--retention-failed` | 30d | Keep failed jobs (dead letters). Use `0` to keep indefinitely |
| `--trace-url` | — | UI link to a trace, `{trace_id}` is replaced |
| `--public-url` | — | Base URL for webhook result links (`data.result.url`). Defaults to a relative path |
| `--shutdown-timeout` | 20 | Seconds to finish running jobs. Keep below the orchestrator's grace period |
| `--api-token` | — | Comma-separated [bearer tokens](#authentication) |
| `--allow-targets` | — | Extra [target addresses and networks](#targets) |
| `--kafka` | — | Kafka clusters by name, `orders=/path/client.properties`, comma separated ([Kafka](docs/kafka.md)). Not in the Windows binary |
| `--ca-file` | — | Additional PEM CA certificates for targets. Requires the default rustls backend. For Postgres use `?sslmode=verify-full&sslrootcert=/path` in the database URL |
| `--signing-key` | — | Set `IRISQO_SIGNING_KEY` to comma-separated [signing keys](docs/callbacks.md#signature) for rotation. Each starts with `whsec_` followed by 24–64 random bytes encoded as base64 |
| `--env` | production | `development`, `staging` or `production`. Sets `deployment.environment.name`. Development enables `/echo`, `/error` and private targets |
| `--no-migrate` | off | Skip schema creation and migrations. Run `irisqo migrations run` first |
| `--no-create-schema` | off | Use an existing schema when the database role lacks [CREATE privileges](docs/migrations.md#privileges) |
| `--roles` | all | Comma-separated [roles](#roles) |
| `--max-body-size` | 65536 | Submission size in bytes, including metadata, headers and payload for JSON jobs. In a batch, the payload of each job |
| `--max-batch-body-size` | 4194304 | Size of a whole [batch](docs/batches.md) request in bytes. The default grows to `--max-body-size` when that is more |
| `--max-response-size` | 65536 | Response body size in bytes as sent, before decompression |

**Pool sizing.** Reserve 2 background connections per instance. Add 2 for workers, 2 for the
scheduler, 1 for retention and 1 for flow promotion if any of `worker`, `api` or `ui` runs.
Workers need one extra connection when `--max-response-size` exceeds 1 MiB.
With all roles, background tasks use 8 or 9 connections. The API and UI share the rest.

**Response memory.** Oversized responses fail with `Response Too Large` without retrying.
Workers keep responses in memory until written. Budget several times `--max-response-size` ×
`--workers` × `--prefetch` per instance. Workers write responses above 1 MiB individually
and take no new work until the write finishes. Smaller results go in batches up to 16 MiB.
With a 10 MiB limit and 9 MB responses, about 40 in flight took up to 0.9 GB per instance.

### Roles

By default one instance runs all roles. Use `--roles` or `IRISQO_ROLES` to scale them separately.

| Role | What it does |
|---|---|
| `api` | `/to/*` and `/api/v1/*`: queues the jobs and manages them (`/echo` and `/error` in development) |
| `ui` | the pages under `/ui`; they read the database themselves, so `ui` needs no `api` |
| `worker` | runs the jobs: calls the targets, writes the results, retries, sends the callbacks |
| `scheduler` | moves due delayed jobs to the queue, promotes waiting jobs of flows with a free place, releases stuck locks and the jobs of dead instances, records the queue metrics (`irisqo.queue.*`), closes the buckets of the statistics, finishes the batches whose jobs have all ended |
| `retention` | deletes the jobs older than `--retention` (`--retention-failed` for the failed ones), for up to 40 s a minute; with every period `0` it does not run |

Every process, whatever its roles, serves `/live`, `/ready` and optionally [`/metrics`](#metrics) on `--port` and registers
itself (the Instances page shows the roles it really runs). `/ready` is 503 while the database is
read-only, unmigrated or silent for 2 s. An instance that starts while the database is down waits for it.

```bash
irisqo                                   # all in one (the default)
irisqo --roles api,ui                    # the API and the UI
irisqo --roles worker -w 32              # workers
irisqo --roles worker,ui                 # workers with the UI of the queue
irisqo --roles scheduler,retention       # background, one or two replicas
```

Run at least one scheduler. Multiple schedulers are safe. Without one, delayed jobs stall,
expired leases and dead instances go unreaped, and SQL flow jobs may wait until another job
in that flow finishes. Empty or unknown roles are invalid. The retention role alone requires
at least one nonzero retention period.

### Migrations

Each instance creates the schema and applies migrations on startup by default.
For a separate deployment step, run `irisqo migrations run` and start instances with `--no-migrate`.
Use a direct or session connection for migrations. Transaction poolers cannot hold the migration lock.
`irisqo migrations sql` prints a single script for Flyway, Liquibase, EF or `psql`.

See [Migrations](docs/migrations.md) for privileges, poolers, rollback, errors and development resets with `--recreate`.

### Telemetry
Traces, metrics and logs go out over OTLP (HTTP/protobuf), configured by the standard env vars. Their resource
has `service.name`, `deployment.environment.name` and `service.instance.id`, the instance id (`host:ulid`).

| Env var | |
|---|---|
| `OTEL_EXPORTER_OTLP_ENDPOINT` | enables the export of all three signals, e.g. `http://localhost:5080/api/default` |
| `OTEL_EXPORTER_OTLP_HEADERS` | e.g. `Authorization=Basic%20...` |
| `OTEL_{TRACES,METRICS,LOGS}_EXPORTER` | `otlp`, `console` or `none`, per signal |
| `OTEL_METRICS_EXPORTER=prometheus` | serve `/metrics` in the Prometheus text format, see [Metrics](#metrics); a list adds OTLP: `otlp,prometheus` |
| `OTEL_METRIC_EXPORT_INTERVAL` | ms, default 60000 |
| `OTEL_SERVICE_NAME` | default `irisqo` |

`docker-compose.dev.yml` runs Postgres and [OpenObserve](https://github.com/openobserve/openobserve)
(OSS, one container for traces, metrics and logs); the exports for it are in the file.
OTLP goes over `http://` or `https://`; the certificate is checked against the system store (on Linux also
`SSL_CERT_FILE` and `SSL_CERT_DIR`), `--ca-file` is for targets only. A `native-tls` build has plain HTTP only.

#### Traces
Jobs continue the trace of the request that created them (W3C `traceparent`/`tracestate`):

- every attempt is a `job.run` span, a child of that request (so retries are siblings),
  with `job.id`, `job.attempt`, `job.schedule_id` and `job.outcome` (`completed`, `failed`, `retry`);
- the outgoing request is a client span, and the receiver gets its `traceparent`/`tracestate`;
- every run of a schedule starts its own trace, with a link to the request that created the
  schedule (one trace per schedule would grow forever);
- the result (`/api/v1/jobs/{id}/result`) has the `trace_id` and `span_id` of its attempt.

#### Metrics
HTTP requests in and out, job attempts, the queue (depth, lag, wait for a flow), the background database calls and the
connection pools: [the list with its attributes, and the alerts](docs/deploy.md#metrics).

With `OTEL_METRICS_EXPORTER=prometheus` (or `otlp,prometheus`) every instance serves the same
metrics at `GET /metrics` in the Prometheus text format; otherwise `/metrics` is a 404. Names follow
the OTel conventions: `irisqo.jobs.created` is `irisqo_jobs_created_total`, attributes are labels.
It needs no token and its labels hold the target hosts: keep the port off the public network.

```bash
OTEL_METRICS_EXPORTER=prometheus irisqo
curl -s localhost:8102/metrics | grep irisqo_
```

#### Logs
Logs go to stdout and to OTel, both filtered by `RUST_LOG`; a log written inside a span carries
its `trace_id`/`span_id`. Exported spans do not depend on `RUST_LOG`.

### Delivery guarantees
Delivery is **at least once**. A heartbeat renews each claimed job's 30-second lease.
The scheduler releases jobs when their leases expire or their instance goes silent for 30 seconds.
Only the current attempt can finish a job. Late results are discarded.

Background database calls have a 10-second deadline including connection acquisition.
A timeout closes the connection and the service treats the answer as lost.

On `SIGINT` or `SIGTERM`, the instance stops claiming and starting jobs. It waits up to `--shutdown-timeout`
for running jobs and open HTTP requests, writes results and releases unfinished jobs for another attempt.

## Development

```bash
# unit tests
cargo test

# integration tests: every test gets its own fresh database on this server
DATABASE_URL=postgres://postgres@localhost/postgres cargo test --features integration-tests

# the test of a real Kafka: docker run -d -p 9092:9092 apache/kafka:4.1.1
DATABASE_URL=postgres://postgres@localhost/postgres KAFKA_BOOTSTRAP=localhost:9092 \
  cargo test --features integration-tests --test integration real_broker -- --ignored

# the same checks as CI
cargo fmt --all --check
cargo clippy --all-targets --all-features -- -D warnings
cargo deny check
cargo machete
```
