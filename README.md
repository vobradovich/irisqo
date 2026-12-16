<div align="center">

<p align="center"><a href="https://irisqo.dev"><img src="assets/logo.svg" alt="irisqo" width="160"></a></p>

<h1>irisqo: a self-hosted HTTP job queue on Postgres</h1>

<p>A job is an <strong>HTTP request</strong>. Retries, delays, cron and concurrency live in irisqo,
not in an in-process job SDK. Like QStash or Zeplo, but on <strong>your</strong> Postgres,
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

```http
POST https://irisqo/to/https://orders.internal/api/sync
Authorization: Bearer …
Irisqo-Forward-Authorization: Bearer …
```

**Status:** early product (usable PoC). Core delivery works; items under Planned are in progress.  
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

The job is sent in a moment; its result is at `http://localhost:8102/api/v1/jobs/1/result`, and the UI is at
<http://localhost:8102/ui>. The API and the UI are open until you set `--api-token`
(see [Authentication](#authentication)), so the port is bound to `127.0.0.1`: set `IRISQO_API_TOKEN` in
`docker-compose.yml` before publishing it to other hosts.

With your own Postgres, take the single binary of your platform from a
[release](https://github.com/vobradovich/irisqo/releases): Linux amd64 and arm64 (static, any distribution),
macOS arm64 and amd64, Windows amd64; `checksums.txt` has their SHA-256.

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

irisqo in the service's own database is a ready transactional outbox for HTTP: the transaction that changes
the order also queues the request, and irisqo delivers it, at least once.

```sql
BEGIN;
INSERT INTO orders (id, item) VALUES (42, 'book');
SELECT irisqo.enqueue_v1('{"url": "https://billing.internal/orders/42", "key": "order-42"}');
COMMIT;  -- a ROLLBACK takes the job with it
```

What it gives and what it does not (order), the rights, sidecar or deployment: [docs/outbox.md](docs/outbox.md).
Runnable with `docker compose up`: [examples/outbox](examples/outbox/docker-compose.yml).

### Design

- Postgres Backend: 14–18
- Claim with `FOR UPDATE SKIP LOCKED`
- KISS
- DRY: outbox in Postgres, not reimplemented in every service

### Features

#### Working now

- [x] Persistent queue on Postgres
- [x] Multi-instance scaling (heartbeats, lock reaping, graceful shutdown)
- [x] Retries with backoff, delays, timeouts
- [x] Schedules: interval and cron, time zones, `until`; declared by `PUT /api/v1/schedules/{id}`, or by a job with `cron` or `interval` (`POST /api/v1/jobs`, `/to/`), whose `key` is the id
- [x] Proxy enqueue via `/to/{url}`, idempotency with `_key`
- [x] Jobs and schedules API (cancel, retry); a job as JSON (`POST /api/v1/jobs`), described by OpenAPI (`/api/v1/openapi.json`)
- [x] A transactional outbox (embedded mode): `enqueue_v1(job jsonb)` in the service transaction, irisqo in the service database ([docs/outbox.md](docs/outbox.md))
- [x] Flow keys (beta: the design may change): per-key concurrency, rate, pause; undeclared keys default to 1; no order guarantee; `PUT /api/v1/flows/{id}`, Flows UI
- [x] Server-rendered UI (htmx, Pico CSS, no CDN)
- [x] OpenTelemetry (traces, metrics, logs over OTLP), Prometheus `/metrics`
- [x] SSRF protections, bearer auth, `problem+json` errors
- [x] Signed deliveries: `Irisqo-Signature` on every delivery, with the keys of `--signing-key` ([docs/callbacks.md](docs/callbacks.md#signature))
- [x] Callbacks of jobs: `webhook` (Standard Webhooks, signed) and `relay` (the response on to the next service, signed as any delivery) ([docs/callbacks.md](docs/callbacks.md))
- [x] Roles: `--roles api,ui,worker,scheduler,retention` scale the parts apart; Docker image
- [x] Migrations by the built-in migrator, or as a deploy step (`irisqo migrations run`)
- [x] Retention per class: `--retention` for the completed and cancelled jobs, `--retention-failed` for the dead letters

#### Planned

- [ ] Per-host limit of the targets
- [ ] Schedules: run now
- [ ] Batches (`POST /api/v1/jobs/batch`: an array in one transaction)
- [ ] Bulk actions (cancel, retry, delete by a filter)
- [ ] Helm chart
- [ ] .NET SDK

### Docs

- [JSON v1](docs/json-v1.md): the job, its retry, callback and schedule
- [SQL](docs/sql.md): the schema, transactional enqueue (`enqueue_v1`) and the Postgres settings
- [Outbox](docs/outbox.md): a transactional outbox in the service database (embedded mode); what it gives, order, rights, sidecar or deployment
- [Callbacks](docs/callbacks.md): `webhook` and `relay`, signatures, delivery
- [Flow control v1](docs/flow-control-v1.md): flows, concurrency and rate (beta)
- [Migrations](docs/migrations.md): runs, privileges, poolers
- [Problems](docs/problems.md): the errors of the API
- [.NET example](examples/irisqo-dotnet): an ASP.NET Core service whose activities are its own endpoints: `enqueue_v1` in an EF Core transaction, the client, signed deliveries without repeats


## API

### Queue
To queue a request, simply prefix a request with {{host}}/to/ and we’ll queue and forward the request with the exact same method/body/query.
```
@host=http://localhost:8102

###
GET {{host}}/to/https://postman-echo.com/get
```

Response Headers
- `irisqo-job-id` - this is the ID of the request job
- `irisqo-schedule-id` - ID of the new schedule
- `irisqo-job-key` - the key of the job, as a delivery names it: `_key` as given, or `{schedule-id}-{ulid}` for a schedule run (with `_key`, the schedule id is `_key`).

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

The forwarded headers are stored for the target and never given back: the API
(`GET /api/v1/jobs/{id}`) and the UI show their names, and the values of the open ones only
(`Content-Type`, `Content-Encoding`, `Content-Language`, `Accept`, `Accept-Encoding`,
`Accept-Language`, `User-Agent`, `Cache-Control`); any other value reads `••••`.

Every delivery also carries:
- `Irisqo-Job-Id` - the job, the same on every attempt and signed: delivery is at least once, use it to drop repeats of a delivery;
- `Irisqo-Attempt` - the attempt, from 0; a job released at a shutdown keeps its attempt, so a delivery the shutdown cut off is repeated with the same one;
- `Irisqo-Job-Key` - the `key` of the job, when it has one in ASCII (a schedule run: `{schedule}-{ULID}`): the service's own, use it to drop repeats of the work (the same work queued again); not signed;
- `Irisqo-Schedule-Id` - the schedule of a schedule run (every run is a new job);
- `Irisqo-Scheduled-At` - unix seconds, the time of a schedule run by its rule, the same on every attempt (a run late
  after downtime has the time of the rule, not of its start); a run started by hand (`…/run`) has none; not signed;
- `Irisqo-Timestamp` - unix seconds, taken on every attempt: two attempts in one second can have the same time and signature, so drop repeats by `Irisqo-Job-Id`;
- `Irisqo-Signature` - with `--signing-key`, `v1,<base64>`: HMAC-SHA256 of `{Irisqo-Job-Id}.{Irisqo-Timestamp}.{body}`, so the target checks that irisqo sent it ([Signature](docs/callbacks.md#signature));
- `traceparent`/`tracestate` - the trace context (see Telemetry).

### Retries
Automatically retry requests that fail by adding the `_retry` query parameter.
```
GET {{host}}/to/https://postman-echo.com/get?_retry=3
```

Retry Backoff: `N|fixed|S` waits `S` seconds before every retry (`N` alone retries at once),
`N|fibonacci|S` waits `S` × 1, 1, 2, 3, 5, … and `N|exponential|S` waits `S` × 1, 2, 4, 8, …;
an optional fourth part caps the backoff delay (`N|exponential|S|M`, seconds)
```
GET {{host}}/to/https://postman-echo.com/get?_retry=3|fixed|5

GET {{host}}/to/https://postman-echo.com/get?_retry=3|fibonacci|5

GET {{host}}/to/https://postman-echo.com/get?_retry=8|exponential|2|300
```

In JSON (`POST /api/v1/jobs`, `PUT /api/v1/schedules/{id}`, `enqueue_v1`): `retry` is an object,
`{"policy": "exponential", "count": 8, "delay": 2, "max_delay": 300}` (`policy`: `fixed`, `fibonacci`,
`exponential`; `max_delay` for the last two; `count` up to 9999, delays up to 604800 seconds (7 days)).
The API also takes the same text as `_retry`: `"8|exponential|2|300"`, and `"none"`, no retries said
out loud (`{"policy": "fixed", "count": 0}`): for a callback, whose absent policy is a default of
its own.

Retried: network errors, timeouts, `408`, `425`, `429` and `5xx`. Any other `4xx` fails the job at once.
Delays get ±20 % jitter, never come sooner than the response `Retry-After` (seconds or HTTP-date),
and are capped at 24 hours unless the policy sets them (`delay` of `fixed`, `max_delay`).

### Timeout
`_timeout` sets the request timeout in milliseconds (default `--timeout`, 3000), capped by `--max-timeout` (default 300000).

### Delay
Delay a request by adding the `_delay` (seconds) or `_at` (RFC 3339 or Unix time) query parameter.
```
GET {{host}}/to/https://postman-echo.com/get?_delay=5
```

### Jobs and schedules
```
POST   {{host}}/api/v1/jobs                       a job as JSON: url (http, https; noop://… is the noop sink), method (POST), retry, timeout, delay | at, flow_key, priority, headers, body | body_base64, key, callback; cron | interval, tz, until
GET    {{host}}/api/v1/jobs/{id}                  the job
GET    {{host}}/api/v1/jobs/{id}/result           its result
GET    {{host}}/api/v1/jobs/{id}/history          its history
POST   {{host}}/api/v1/jobs/{id}/cancel           a pending job ends as cancelled (409 when running or done)
POST   {{host}}/api/v1/jobs/{id}/retry            a processed job runs once more (409 when pending or running)
DELETE {{host}}/api/v1/jobs/{id}
POST   {{host}}/api/v1/schedules/{id}/pause       pause, and cancel the pending run
POST   {{host}}/api/v1/schedules/{id}/resume      resume a paused or stopped schedule
POST   {{host}}/api/v1/schedules/{id}/run         run now: a new job of the declaration; the next run keeps its time
PUT    {{host}}/api/v1/schedules/{id}             create or update a schedule: the fields of a job and cron | interval, tz, until
DELETE {{host}}/api/v1/schedules/{id}
```
A new job or schedule returns `201 Created`, an existing one `200 OK`: a repeated job key returns that job while the
job is kept (`--retention`, `--retention-failed` for a failed one); once it is deleted, the same key creates a new
job. An unchanged schedule declaration changes nothing, so a service can declare its schedules at every start
without replacing a pending run or lifting a pause. A changed one replaces the pending run, unless the schedule is paused; a
run that has started (running, or waiting for a retry) finishes with its own request, and the next run is the new one. See [JSON v1](docs/json-v1.md#schedules).

`cron` has 5 fields (`minute hour day month weekday`) or 6 with seconds first; weekdays are
`0`–`7` from Sunday (`0` and `7`) or names (`MON`). It runs by the clock of `tz` (an IANA name,
default UTC), as cron does when the clock changes: a fixed time that is there twice runs once, at
the first; one that is not there runs when the clock jumps over it; a frequent rule (`*/15 * * * *`,
`0 * * * *`) runs at the times the clock shows.

All endpoints, with their fields and responses, are in the OpenAPI description: `GET {{host}}/api/v1/openapi.json`.
The same description is checked in as [docs/openapi.yaml](docs/openapi.yaml), the contract the SDKs are generated from (`UPDATE_SPEC=1 cargo test` refreshes it); `irisqo openapi` prints it as JSON.
For the generators that do not read OpenAPI 3.1 or its unions (NSwag, Refitter, Kiota), [docs/openapi-3.0.yaml](docs/openapi-3.0.yaml) is the same API in 3.0, stricter: `retry` is only the object, `at` and `until` only a time, a tagged union (`JobRetry`, the `sink` of `JobMeta`, the `result` of `JobResultMeta`) is one object with the tag as an enum.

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
A missing job, result or schedule is a `404` with a `detail` (a `GET` of a job not processed yet has
no result either; a `DELETE` of a missing one stays `204`). Other errors carry only their status,
with `trace_id`: see [docs/problems.md](docs/problems.md).

### Authentication
With `--api-token` (better `IRISQO_API_TOKEN`: a flag shows in `ps`) the API (`/to/*`, `/api/v1/*`)
asks for `Authorization: Bearer <token>`; without it or with a wrong one the answer is a `401`
problem with `WWW-Authenticate: Bearer`. Several tokens, comma separated, let a new one roll out
before the old one goes; each needs at least 16 characters (`openssl rand -hex 32`).

```http
POST {{host}}/to/https://postman-echo.com/post
Authorization: Bearer {{token}}
```

The caller's `Authorization` stays here: only `Irisqo-Forward-*` headers reach the target.
`/live`, `/ready` and `/metrics` need no token. Without a token the API and the UI are open, and an instance
outside development says so in its log at start.

The UI asks for the same token at `/ui/login` and keeps a pass in an `HttpOnly` cookie: the token's
HMAC of an expiry a week ahead, not the token itself, `SameSite=Lax`, and `Secure` behind an HTTPS
proxy (`X-Forwarded-Proto: https`). A pass lasts until it expires or its token is removed from
`--api-token`; the button in the header logs out.

### Targets
Outside development a job cannot call a non-public address: loopback, the private networks
(`10/8`, `172.16/12`, `192.168/16`, `fc00::/7`), link-local (`169.254/16` with the cloud metadata
service, `fe80::/10`), CGNAT, multicast and the other reserved ranges. An IP address or `localhost`
in the URL is refused when the job is created (`400`, `url`: `is a private address`). A host name is
checked when it is resolved, and the connection goes only to the addresses that pass: a job whose
name resolves only to private addresses fails without retries (`Blocked target`). Redirects are not
followed.

`--allow-targets 10.1.0.0/16,192.168.1.10` (`IRISQO_ALLOW_TARGETS`) allows these networks anyway;
`--env development` allows every address.

## UI
`/ui` serves a server-rendered UI (`/` sends a browser there): Askama templates, [htmx](https://htmx.org) for the partial updates and
a stylesheet of its own (`assets/app.css`, in cascade layers). Both are compiled into the binary (`assets/`), so
there is nothing to fetch from a CDN, and the pages carry a strict `Content-Security-Policy`
(no inline scripts or styles). The New job form builds the same `/to/` request as the API and goes
through the same validation; its preview shows that request. The form goes only in POST bodies, its
preview too: a header value typed in it stays out of URLs and their logs. Clone fills it with the request of a job,
Edit of a schedule with its declaration, in the zone of the schedule:
a hidden header value shows as `••••` and stays as it is while the URL keeps its origin (another
origin needs it typed again), and the callback, which the form has no fields for, is kept. A schedule
changed since its form was opened is not overwritten: the form asks to open it again.
The theme follows the system setting; the switch in the header picks light or dark instead, kept in
the browser (`assets/theme.js`; with `assets/copy.js`, the copy buttons, the only scripts besides htmx).
A request of the UI that changes something (a form, cancel, delete, pause) must come from the UI
itself: the browser's `Sec-Fetch-Site`, or else its `Origin` against the host (`X-Forwarded-Host`
behind a proxy). A page of another site cannot make a user's browser post to it (`403`).

<table>
  <tr>
    <td width="50%"><a href="docs/screenshots/job.png"><img src="docs/screenshots/job.png" alt="Job: the request, the result and the history"></a><br><sub>Job</sub></td>
    <td width="50%"><a href="docs/screenshots/new-job.png"><img src="docs/screenshots/new-job.png" alt="New job: the form and the same request with the API"></a><br><sub>New job</sub></td>
  </tr>
  <tr>
    <td width="50%"><a href="docs/screenshots/schedules.png"><img src="docs/screenshots/schedules.png" alt="Schedules: rule, next and last run"></a><br><sub>Schedules</sub></td>
    <td width="50%"><a href="docs/screenshots/flows.png"><img src="docs/screenshots/flows.png" alt="Flows: limits, waiting and running jobs"></a><br><sub>Flows</sub></td>
  </tr>
  <tr>
    <td colspan="2"><a href="docs/screenshots/instances.png"><img src="docs/screenshots/instances.png" alt="Instances: the processes on the queue"></a><br><sub>Instances</sub></td>
  </tr>
</table>

- **Jobs** (the screenshot at the top): the queue stats and the jobs by state (scheduled, retrying, waiting, enqueued,
  processing, completed, failed, cancelled), searchable by id, key or URL as one types (a part of a URL from 3 characters; with the finished jobs in the list, through the newest 200 000 job ids, then the next ones on request, with a 3 s deadline and a refresh every 5 s); a finished job shows the duration of its last attempt; a row opens its history in place.
  The Live badge in the header refreshes the lists every 2 s (5 s on Instances) and pauses them.
- **Job**: the request, the result, the history, the time of its schedule's rule; retry, clone, cancel, delete; copy buttons for the key,
  flow, trace and bodies. With `--trace-url` (e.g. `http://localhost:5080/web/traces?trace_id={trace_id}`)
  the trace links to it.
- **New job**: the form; its preview is the same request with the API.
- **Schedules**: rule, state, next and last run; pause, resume, run now, edit, delete. The page of a schedule: its declaration (request, headers, body, retry, flow) and its runs, newest first, each with the time of its rule or "run now".
- **Flows**: declared flows with their limits, waiting and running jobs; create, edit, pause, delete.
- **Stats**: the finished jobs over an hour by the minute, 6 hours by 5 minutes, 24 hours by the hour, 7 days by 6 hours,
  30 days by the day (a bar opens its period), retried and released jobs, the average and longest duration; for 24
  hours at most the slowest jobs and those with the most attempts; the schedules whose last run failed. From 1-minute
  buckets closed 30 seconds after their end, the latest minutes counted live (once a second at most) ([docs/sql.md](docs/sql.md#stats)); a `--retention` of a few minutes or less
  deletes jobs before their minute is counted.
- **Instances**: the irisqo processes on this queue: roles, state, last heartbeat, start, the jobs
  each holds and its results of the last 24 hours.
- **Settings**: the options of this instance, read-only; secrets are never shown.

## Running

```bash
IRISQO_DB_URL=postgres://user:pass@localhost/irisqo cargo run --release -- --help
```

| Option | Default | |
|---|---|---|
| `--port` | 8102 | API port |
| `--workers` | 16 | worker tasks; each holds and runs up to `--prefetch` jobs at once |
| `--db-url` | — | Postgres URL, `postgres://user:pass@host/db`; better `IRISQO_DB_URL`: a flag shows in `ps`. Required |
| `--db-connections` | 32 | connections per instance, keep the sum over instances below Postgres `max_connections`. The background services take 2 + worker 2 (3 with `--max-response-size` above 1 MiB) + scheduler 2 + retention 1 of them, + 1 for the promoter with `worker`, `api` or `ui` (8 with every role, 9 with `--max-response-size` above 1 MiB), API and UI the rest |
| `--db-schema` | irisqo | Postgres schema of the tables and functions, created when missing; `IRISQO_DB_SCHEMA` |
| `--db-statement-timeout` | — | ms, at most 10000: `statement_timeout` of the background services' connections, so the server ends a statement they gave up on (they wait 10 s at most for any call). Not through PgBouncer, which refuses it; with or without it, set `idle_in_transaction_session_timeout` on the server, see [Connection poolers](docs/migrations.md#connection-poolers); `IRISQO_DB_STATEMENT_TIMEOUT` |
| `--interval` | 200 | ms before the first re-poll of an empty queue; the pause doubles with each empty poll and starts over when a claim finds jobs |
| `--max-interval` | 1000 | ms, longest pause between polls of an empty queue |
| `--no-wake` | — | a job queued by the API, the UI or the scheduler of this process does not wake its worker: it waits for the next poll (fewer, larger claims, a delay up to `--max-interval`) |
| `--prefetch` | 4 | jobs a worker holds and runs at once; in flight in all: `workers x prefetch` (64 by default), one fetch takes that many |
| `--timeout` / `--max-timeout` | 3000 / 300000 | default and max request timeout, ms; `--max-timeout` at most 999999999 (the longest `timeout` of `enqueue_v1`) |
| `--retention` | 7d | how long a completed or cancelled job is kept (and a stopped instance listed): `7d`, `2d10h`, `12h`; `0` keeps them; a schedule goes only when it is finished, not paused and has no jobs left |
| `--retention-failed` | 30d | how long a failed job (a dead letter) is kept, `0` keeps them |
| `--trace-url` | — | UI link to a trace, `{trace_id}` is replaced |
| `--public-url` | — | the address the receivers of the callbacks reach irisqo at: a webhook links the result of its job with it (`data.result.url`), else with the path, see [Callbacks](docs/callbacks.md) |
| `--shutdown-timeout` | 20 | s the running jobs get to finish on shutdown; keep it under the orchestrator grace period (30 s in Kubernetes) |
| `--api-token` | — | bearer tokens of the API, comma separated, see [Authentication](#authentication) |
| `--allow-targets` | — | private addresses and networks a job may call anyway, see [Targets](#targets) |
| `--ca-file` | — | PEM file of CA certificates the calls to the targets trust besides the system store; the default `rustls` build only, another refuses to start. For Postgres: `?sslmode=verify-full&sslrootcert=/path` in the URL |
| `--signing-key` | — | keys that sign the deliveries and the callbacks, comma separated (several: a rotation), each `whsec_` and the base64 of 24 to 64 bytes; better `IRISQO_SIGNING_KEY`: a flag shows in `ps`. See [Signature](docs/callbacks.md#signature) |
| `--env` | production | `development`, `staging` or `production`: development serves `/echo` and `/error`; also `deployment.environment.name` in the telemetry |
| `--no-migrate` | — | do not create the schema or run the migrations: apply them first with `irisqo migrations run`, see [Migrations](docs/migrations.md) |
| `--no-create-schema` | — | the schema exists, do not create it: for a role without `CREATE` on the database, which `CREATE SCHEMA IF NOT EXISTS` needs even for an existing schema, see [Privileges](docs/migrations.md#privileges) |
| `--roles` | all | what this process does: `api`, `ui`, `worker`, `scheduler`, `retention`, comma separated; see [Roles](#roles) |

Each option can also be set by an `IRISQO_` variable, in the environment or a `.env` file:
`--max-timeout` is `IRISQO_MAX_TIMEOUT`, `--env` is `IRISQO_ENV`. The command line wins.

`--max-body-size` (`IRISQO_MAX_BODY_SIZE`) limits the full HTTP request body when submitting a job.
The default is 65536 bytes (64 KiB). For JSON jobs this includes the metadata, target headers and payload.
`--max-response-size` (`IRISQO_MAX_RESPONSE_SIZE`) limits the target's response body, in the bytes it
sends (a compressed body counts compressed). The default is 65536 bytes (64 KiB). A longer response fails
the job with `Response Too Large`, and it is not retried: the target has already got the request. Each response
is held in memory until its result is written, so a raised limit needs memory of several times the limit ×
`--workers` × `--prefetch` per instance. A response above 1 MiB is written by its worker on its own, one at a
time, and that worker takes no new job until then: smaller ones are written in batches of 16 MiB at most. With a
10 MiB limit and 9 MB responses, about 40 in flight took up to 0.9 GB per instance.

The database URL is required: set `IRISQO_DB_URL` (better than `--db-url`: a flag shows the password in `ps`).

### Roles

One process does everything by default. `--roles` (`IRISQO_ROLES`) says what a process does, so that the
parts can be scaled apart:

| Role | What it does |
|---|---|
| `api` | `/to/*` and `/api/v1/*`: queues the jobs and manages them (`/echo` and `/error` in development) |
| `ui` | the pages under `/ui`; they read the database themselves, so `ui` needs no `api` |
| `worker` | runs the jobs: calls the targets, writes the results, retries, sends the callbacks |
| `scheduler` | moves due delayed jobs to the queue, promotes waiting jobs of flows with a free place, releases stuck locks and the jobs of dead instances, records the queue metrics (`irisqo.queue.*`), closes the buckets of the statistics |
| `retention` | deletes the jobs older than `--retention` (`--retention-failed` for the failed ones), for up to 30 s a minute; with every period `0` it does not run |

Every process, whatever its roles, serves `/live`, `/ready` and `/metrics` on `--port` and registers
itself (the Instances page shows the roles it really runs). `/ready` is 503 while the database is
read-only, unmigrated or silent for 2 s.

```bash
irisqo                                   # all in one (the default)
irisqo --roles api,ui                    # the API and the UI
irisqo --roles worker -w 32              # workers
irisqo --roles worker,ui                 # workers with the UI of the queue
irisqo --roles scheduler,retention       # background, one or two replicas
```

At least one process of the cluster needs `scheduler`: without it delayed jobs never start, the jobs of a flow written by SQL (`enqueue_v1`) are promoted only when a job of their flow ends, stuck locks are
not released and the jobs of a dead instance stay with it. Several are safe. An empty or unknown role, or
only `retention` with both `--retention` and `--retention-failed` at `0`, is an error.

### Migrations

By default every instance creates the schema and runs the migrations at the start. To do it as a separate
deploy step, run `irisqo migrations run` and start the servers with `--no-migrate`; do so when the servers
connect through a `transaction` pooler (PgBouncer, PgDog, Odyssey, Supavisor): the lock of the migrations
does not work there. `irisqo migrations sql` prints them as one script for Flyway, Liquibase, EF or `psql`.

[docs/migrations.md](docs/migrations.md) covers how a run works, versions and rollback, the privileges
(`--no-create-schema`), the poolers that work and their settings, `--recreate` for development, and the errors.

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
OTLP is plain HTTP: a local collector/agent or OpenObserve.

#### Traces
Jobs continue the trace of the request that created them (W3C `traceparent`/`tracestate`):

- every attempt is a `job.run` span, a child of that request (so retries are siblings),
  with `job.id`, `job.attempt`, `job.schedule_id` and `job.outcome` (`completed`, `failed`, `retry`);
- the outgoing request is a client span, and the receiver gets its `traceparent`/`tracestate`;
- every run of a schedule starts its own trace, with a link to the request that created the
  schedule (one trace per schedule would grow forever);
- the result (`/api/v1/jobs/{id}/result`) has the `trace_id` and `span_id` of its attempt.

#### Metrics
| Metric | Type | Attributes |
|---|---|---|
| `http.server.request.duration` | histogram, s | `http.request.method`, `http.route`, `http.response.status_code` |
| `http.server.active_requests` | up-down counter | `http.request.method` |
| `http.client.request.duration` | histogram, s | `http.request.method`, `server.address`, `server.port`, `http.response.status_code`, `error.type` |
| `db.client.connection.count` | gauge | `db.client.connection.pool.name` (`http`, `services`), `db.client.connection.state` (`idle`, `used`) |
| `db.client.connection.max` | gauge | `db.client.connection.pool.name` |
| `irisqo.jobs.created` | counter | `job.type` (`immediate`, `delayed`, `scheduled`): jobs created by requests, not the ones that create none |
| `irisqo.job.attempt.duration` | histogram, s | `job.outcome` (`completed`, `failed`, `retry`) |
| `irisqo.job.queue.duration` | histogram, s | `job.flow` (`none`, `declared`, `undeclared`): from due (a job of a flow: promoted) to claimed |
| `irisqo.schedule.lateness` | histogram, s | how late the first attempt of a schedule run is claimed after the time of its rule (a run now has none) |
| `irisqo.jobs.in_flight` | up-down counter | attempts running on the instance |
| `irisqo.queue.depth` | gauge | `state` (`scheduled`, `waiting`, `enqueued`, `processing`), the whole queue, every 15 s |
| `irisqo.queue.lag` | gauge, s | how long the oldest job ready for a worker has waited (`waiting` is no lag) |
| `irisqo.locks.expired` | counter | jobs released by the lock reaper |
| `irisqo.instances.expired` | counter | instances declared dead |
| `irisqo.retention.deleted` | counter | `kind` (`completed`, `cancelled`, `failed`, `schedules`, `instances`) |

`irisqo.queue.*` describe the whole queue: every instance reports the same values, aggregate them
with `max`, not `sum`.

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
At least once. Every instance sends a heartbeat; jobs of an instance silent for 30 s are released. Each claimed job has
a 30 s lease that the heartbeat renews while the worker holds it, however long the job runs or waits: a job no longer
held (a failed result write, a lost claim) is released when its lease ends.
A late result of such an attempt is rejected: a job is completed only by its current attempt.
A background service waits for a database call 10 s at most, the wait for a connection included: a call past it closes
its connection (a frozen server, a connection dead without a reset) and is repeated, its answer counted as lost.
On `SIGINT`/`SIGTERM` the instance stops taking jobs, finishes the ones in
flight (up to `--shutdown-timeout`), writes their results and releases the rest: an abandoned
attempt runs again elsewhere.

## Development

```bash
# unit tests
cargo test

# integration tests: every test gets its own fresh database on this server
DATABASE_URL=postgres://postgres@localhost/postgres cargo test --features integration-tests

# the same checks as CI
cargo fmt --all --check
cargo clippy --all-targets --all-features -- -D warnings
cargo deny check
cargo machete
```
