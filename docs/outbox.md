# Outbox

irisqo is a ready transactional outbox for HTTP: the transaction that changes the order also writes the
request that tells another service about it, and irisqo delivers that request. There is no outbox table and
no relay to write, no CDC and no logical replication, no second database.

irisqo runs in two modes, on the same schema and the same binary:

- **Outbox** (embedded mode): the schema `irisqo` lives in the service's own database. The service queues a
  job with `SELECT irisqo.enqueue_v1(job)` in its own transaction, and irisqo runs next to it, on the same
  database, only to deliver the jobs.
- **Central**: irisqo has a database of its own, and the services queue jobs over its API (`/to/`,
  `POST /api/v1/jobs`), as in the [Quick start](../README.md#quick-start).

A runnable example: [examples/outbox](../examples/outbox/docker-compose.yml).

## Outbox or central

Outbox, when the service has Postgres and a request must go out if and only if the business change is
committed. The load of the queue lands on the service's database.

Central, when the services have no Postgres, or several services share one queue, or the queue must not
load their databases. A job queued over HTTP is not part of the caller's transaction: retry the call with
the same `key` to queue it once.

Several services in one database: a schema each (`--db-schema`), each with its own irisqo.

## What the outbox gives

- **The job exists if and only if the transaction commits.** A `ROLLBACK` takes the job with it; a commit
  makes it visible to the workers.
- **Delivery at least once.** A job is retried by its `retry` until the target answers `2xx`: network
  errors, timeouts, `408`, `425`, `429` and `5xx` are retried, any other `4xx` fails the job at once
  ([Retries](../README.md#retries)). A crash, a failover or a lost answer runs the job again with
  `attempt + 1`, so the target can get a request twice. Two repeats, two ids:
  - a repeat of the delivery (the same job again): by `Irisqo-Job-Id`, the same on every attempt and signed
    with `--signing-key` ([Signature](callbacks.md#signature)), so a replayed request is caught too. It is a
    number of one database: a target of several deployments keeps their ids apart;
  - a repeat of the work (the service queued it again, the first job is gone or was made in another
    database): by `Irisqo-Job-Key`, the `key` the service queued the job with. It is the
    service's own and finds its own record. It is not signed: a check of the service's own mistakes, not
    of a forged request.
- **A dead letter, not a loss.** A job out of retries ends as `failed` and stays for `--retention-failed`
  (30 days), in the UI and the API. A `callback` with `"types": ["irisqo.job.failed"]` tells the service
  ([Callbacks](callbacks.md)); `POST /api/v1/jobs/{id}/retry` runs it once more.
- **One job per `key`.** `enqueue_v1` with a `key` that exists returns the existing job, so a service step
  that is repeated queues its request once. The key is held while the job is kept: after `--retention`
  (7 days) the same key queues a new job.

- **A fan-out in one transaction.** `enqueue_batch_v1` queues up to 1000 jobs and reports once when all of them have
  ended ([Batches](batches.md#enqueue_batch_v1)).

What it does not give:

- **No order.** Jobs can be delivered in another order than they were queued, see below.
- **HTTP and Kafka only.** A job is an HTTP request or a [Kafka message](kafka.md). RabbitMQ and the like need an HTTP
  endpoint in front of them.
- **Not at once.** A job queued with `enqueue_v1` does not wake a worker: an idle worker sees it at its
  next poll, within `--max-interval` (1 s). A busy worker polls again as soon as it has room.

## Order

The outbox promises delivery, not order, and irisqo does not order the jobs for three reasons:

- **Retries.** A job that failed waits for its retry while the queue goes on: the newer jobs go first. A
  queue that waited instead would stop on one bad target.
- **Parallel workers.** The workers of all the instances take jobs at once (`SKIP LOCKED`), workers ×
  `--prefetch` in flight.
- **Commit order is not id order.** A job gets its id when it is inserted: a transaction that started first
  and commits last has the smaller id and the later commit.

A `flow_key` per aggregate (`order-42`, an undeclared flow: one job at a time, see
[Flow control](flow-control-v1.md)) keeps the target from getting two requests about one order at once.
It does not order them: a retry still loses its place.

Order lives in the data, then. Two ways:

**A version.** The transaction that changes the order raises its version and puts it in the job:

```sql
BEGIN;
WITH o AS (
    UPDATE orders SET status = 'paid', version = version + 1
    WHERE id = 42
    RETURNING id, status, version
)
SELECT irisqo.enqueue_v1(jsonb_build_object(
    'url', 'https://billing.internal/orders/' || o.id,
    'body', jsonb_build_object('order_id', o.id, 'status', o.status, 'version', o.version),
    'key', 'order-' || o.id || '-v' || o.version,
    'flow_key', 'order-' || o.id))
FROM o;
COMMIT;
```

The `UPDATE` locks the row of the order, so a second transaction on the same order waits for the first to
commit: the versions of one order follow the order of the commits. The target keeps the last version it
applied and skips an older one:

```sql
INSERT INTO order_copy (id, status, version) VALUES ($1, $2, $3)
ON CONFLICT (id) DO UPDATE SET status = excluded.status, version = excluded.version
WHERE order_copy.version < excluded.version;
```

A skipped request (an older version or a repeat) still answers `2xx`: anything else is retried.

**No state in the job.** The job says only "order 42 changed", and the target reads the order as it is now
(`GET /orders/42`). Then neither the order of the requests nor a repeat matters.

## The schema and the rights

Everything is in one schema, `--db-schema` (`irisqo`). irisqo connects as a role of its own (`irisqo`
below), which owns the schema, its tables and functions; it does not touch the tables of the service.

```sql
CREATE ROLE irisqo LOGIN PASSWORD '…';
GRANT CONNECT, CREATE ON DATABASE shop TO irisqo;  -- irisqo creates the schema itself
```

`CREATE` on the database is needed by `CREATE SCHEMA IF NOT EXISTS` even when the schema exists. Without it,
a DBA creates the schema, and irisqo runs with `--no-create-schema`:

```sql
CREATE ROLE irisqo LOGIN PASSWORD '…';
GRANT CONNECT ON DATABASE shop TO irisqo;
CREATE SCHEMA irisqo AUTHORIZATION irisqo;
```

`enqueue_v1` runs with the rights of its caller. A service that connects as another role needs:

```sql
GRANT USAGE ON SCHEMA irisqo TO shop;
GRANT SELECT, INSERT ON irisqo.jobs TO shop;
GRANT INSERT ON irisqo.enqueued, irisqo.waiting, irisqo.scheduled, irisqo.history TO shop;
GRANT USAGE ON ALL SEQUENCES IN SCHEMA irisqo TO shop;  -- history_seq, the default of history.seq
GRANT SELECT, INSERT ON irisqo.batches TO shop;  -- only for enqueue_batch_v1
```

The migrations grant nothing ([Privileges](migrations.md#privileges)): check the grants after an upgrade.

## Migrations

A deploy step, before the new pods start, and `--no-migrate` on the pods:

```bash
IRISQO_DB_URL=postgres://irisqo:…@db/shop irisqo migrations run
IRISQO_DB_URL=postgres://irisqo:…@db/shop irisqo --roles worker --no-migrate
```

Or with the service's own migrations (Flyway, Liquibase, EF): `irisqo migrations sql > V42__irisqo.sql`
prints them as one script; on an upgrade, add the new `-- migration N` parts. The pods start with
`--no-migrate` then. See [docs/migrations.md](migrations.md).

## Enqueue in the service transaction

In SQL, as in [Order](#order); the simplest:

```sql
BEGIN;
INSERT INTO orders (id, item) VALUES (42, 'book');
SELECT irisqo.enqueue_v1('{
  "url": "https://shop.internal/orders/42/confirm",
  "body": {"order_id": 42},
  "key": "order-42-confirm",
  "retry": {"policy": "exponential", "count": 5, "delay": 2}
}');  -- the job id
COMMIT;  -- a ROLLBACK takes the job with it
```

C#, EF Core with Npgsql:

```csharp
await using var tx = await db.Database.BeginTransactionAsync();
db.Orders.Add(order);
await db.SaveChangesAsync();
var job = JsonSerializer.Serialize(new
{
    url = $"https://shop.internal/orders/{order.Id}/confirm",
    body = new { order_id = order.Id },
    key = $"order-{order.Id}-confirm",
});
await db.Database.ExecuteSqlInterpolatedAsync($"SELECT irisqo.enqueue_v1({job}::jsonb)");
await tx.CommitAsync();
```

Without EF, the same call is a `new NpgsqlCommand("SELECT irisqo.enqueue_v1($1::jsonb)", conn, tx)`.

The job is the [Job JSON v1](json-v1.md) without the schedule; [docs/sql.md](sql.md#enqueue_v1) has the
details. A header of the job may not be one that irisqo sets itself (`host`, `traceparent`, `irisqo-*`, …).
`enqueue_v1` checks only the format: a private target (`*.internal` resolves to `10.…`) is refused
when the job runs, unless the workers allow it with `--allow-targets` ([Targets](../README.md#targets)).

## Sidecar or deployment

The roles ([Roles](../README.md#roles)) split the same way in both:

| Where | Roles |
|---|---|
| a sidecar in each service pod, or a deployment of its own | `worker` |
| one instance (two at most) | `scheduler,retention` |
| an internal deployment, when wanted | `ui` (reads the database itself); `api` to manage jobs over HTTP |

A sidecar scales with the service, and each replica is a worker on the same queue. A deployment of its own
scales apart from the service and takes fewer connections. The manifest of a sidecar: [Deploy](deploy.md#sidecar). At least one process needs `scheduler`:
without it delayed jobs and the retries that wait a delay never start, and the jobs of a dead instance stay
with it. No `api` is
needed to queue jobs with `enqueue_v1`.

## Poolers

The workers can go through a `transaction` pool with `--no-migrate`; the migrations go directly or through
a `session` pool. Which poolers work and their settings: [Connection poolers](migrations.md#connection-poolers).

## A shared database

- **Long transactions.** A transaction that stays open (a report, `idle in transaction`, a stuck
  migration) holds the `xmin` horizon: vacuum cannot remove the rows that every job deletes from
  `enqueued` and `claimed`, and the claims slow down. Watch `age(backend_xmin)` in `pg_stat_activity`, set
  `idle_in_transaction_session_timeout`, and keep the transactions that queue jobs short: a job is not
  seen until the commit.
- **Connections.** Each irisqo process opens up to `--db-connections` (32): replicas × `--db-connections`
  plus the service's own pools stay below `max_connections` (100 by default). With sidecars, lower it:
  a `--roles worker` process needs at least 6, 5 for its services and 1 for the probes
  ([Running](../README.md#running)).
- **Retention.** The `retention` role deletes the completed and cancelled jobs, with their history, after
  `--retention` (7 days) and the failed ones after `--retention-failed` (30 days). The deletes are writes
  on the service's database too.
