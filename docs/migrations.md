# Migrations

The migrations of [`sql/migrations`](../sql/migrations) are embedded in the binary: each version carries
exactly its own. They run with the sqlx migrator, which records what it applied in `_sqlx_migrations`.
[docs/sql.md](sql.md) describes the tables and functions they create.

Everything lives in one Postgres schema, `--db-schema` (`IRISQO_DB_SCHEMA`, `irisqo` by default). The
migrations name no schema: every connection makes it the default one with the startup parameter
`options=-c search_path=…`. The name is up to 63 characters of `a-z`, `0-9` and `_`, starting with a
letter or `_`, not `pg_*`. Several installations can share a database, each in its own schema.

## When they run

**At the start of every instance**, by default: enough for a single instance and for development.

**As a deploy step**, when several instances start together, when the servers connect through a
`transaction` pooler (see [Connection poolers](#connection-poolers)), or when their role may not change
the schema. In Kubernetes: a Job or a Helm `pre-install,pre-upgrade` hook with the new image,
as [the chart](deploy.md#the-chart) does.

```bash
IRISQO_DB_URL=postgres://user:pass@host/db irisqo migrations run --db-schema irisqo
IRISQO_DB_URL=postgres://user:pass@pooler/db irisqo --db-schema irisqo --no-migrate
```

`irisqo migrations run` takes:

| Option | Default | |
|---|---|---|
| `--db-url` | — | required; better `IRISQO_DB_URL`, a flag shows in `ps` |
| `--db-schema` | irisqo | the schema to create and migrate |
| `--no-create-schema` | — | the schema exists, see [Privileges](#privileges) |
| `--recreate` | — | **drops the schema with all its data** first, see [Development](#development) |
| `--env` | production | only `--recreate` looks at it |

## How a run works

1. `pg_advisory_lock` on an id derived from the database name: a second run waits here. The lock is per
   database, so installations that share one wait for each other too.
2. `CREATE SCHEMA IF NOT EXISTS`, unless `--no-create-schema`.
3. Creates `_sqlx_migrations` when missing.
4. Fails if a recorded migration differs from the binary's (`VersionMismatch` with its number). One the binary does not have is skipped: a newer version applied it ([Versions and
   rollback](#versions-and-rollback)).
5. Applies each new migration in its own transaction; one that fails rolls back and stops the run.
6. Releases the lock.

A run with nothing new is cheap and safe to repeat. What a database has:

```sql
SELECT version, description, installed_on, success FROM irisqo._sqlx_migrations ORDER BY version;
```

## Versions and rollback

The migrations only go forward: a new version adds migrations and never changes old ones (a migration
of a release is fixed: a database migrated by it fails the checksum of an edited one).

An older version on a newer database skips the migrations it does not know and starts, so an old pod
restarted during a rollout, or a rollback to the previous image, works. It runs if the newer migrations
kept the schema compatible, otherwise restore a backup taken before the upgrade.

So the migrations only add: nothing is dropped or renamed in the release that stops using it. One release
adds the new column, table or function and uses both, the next one drops the old.

A migration that alters a table of the queue starts with `SET LOCAL lock_timeout = '5s'`. Its `ALTER TABLE` takes
the table's strongest lock: behind a long transaction on the table (a report, `pg_dump`) it would wait, and every
claim and enqueue would wait behind it. With the limit the run fails instead, and the start or the deploy step is
repeated.

## The migrations

| Migration | Release | What it does | An older binary on it |
|---|---|---|---|
| `0001_init` | 0.4.0 | the schema: the state tables, `jobs`, `history`, `schedules`, `flows`, `instances`, the functions | — |
| `0002_jobs_scheduled_at` | 0.5.0 | adds `jobs.scheduled_at` (`Irisqo-Scheduled-At`); metadata only. The run each schedule has waiting is delivered without the header, the runs after it with | works; its schedule runs are delivered without the header |
| `0003_schedule_declaration` | 0.5.0 | adds the declaration to `schedules` (`start_at`, `delay`, `meta`, `headers`, `body`) and moves the state of the runs to `schedule_runs` (`next_id`, `next_at`, `last_id`, `paused`; the old columns stay unused); fills them from the `next_id` job, deletes the schedules whose job is gone, finishes the ones whose `until` has passed or whose last run is done; builds `ix_jobs_schedule_runs` on `jobs` in place of `ix_jobs_schedule_id`; see [Upgrading to the schedule declaration](#upgrading-to-the-schedule-declaration) | not compatible: see below |
| `0004_history_retried` | 0.5.0 | builds `ix_history_retried` on `history` (the retries and releases of the Stats page): a write lock on `history` while it reads the table once, about 1 s per 10 million rows, and the queue waits. On a big `history`, build it first by hand, `CREATE INDEX CONCURRENTLY ix_history_retried ON history (at) WHERE kind IN ('retried', 'released');` (outside a transaction; the writes go on), and the migration skips it (`IF NOT EXISTS`). An interrupted `CONCURRENTLY` leaves an invalid index that `IF NOT EXISTS` would skip too: `DROP INDEX ix_history_retried;` and build it again | works |
| `0005_stats` | 0.5.0 | adds `processed.started_at` (metadata only) and the tables of the statistics, `stats` and `stats_top` ([sql.md](sql.md#stats)). The statistics start at the upgrade: for its first 24 hours the 24 h counters of the Jobs page and the Stats page count only the jobs since then | works; the jobs it finishes have no duration, and it closes no bucket |
| `0006_batches` | 0.6.0 | adds the table `batches`, the column `jobs.batch_id` (metadata only) and `enqueue_batch_v1` ([batches.md](batches.md#schema)); `enqueue_v1` keeps its arguments, no longer loses a job whose `key` is freed during the call, and **refuses a `key` that is empty, is not a string, or has a space or a character that is not ASCII**, as the API does: before the upgrade, change the services that queue such keys (their transaction would fail) | works; the batches it ends jobs of are finished by a scheduler of the new version, and its retention does not know the open batches: a job it deletes from one counts as `deleted` |
| `0007_jobs_indexes` | 0.6.0 | builds `ix_jobs_batch_id` and `ix_jobs_callbacks` on `jobs`: the inserts, the enqueue, wait while it reads the table twice. On a big `jobs`, [build them first](#building-the-indexes-of-jobs-first) | works |
| `0008_kafka` | 0.7.0 | `enqueue_v1` and `enqueue_batch_v1` take `kafka://` URLs ([kafka.md](kafka.md)) | works, but fails every Kafka job it takes: queue them only [after the upgrade](kafka.md#rolling-it-out) |

## Building the indexes of jobs first

`0007_jobs_indexes` builds two indexes by a plain `CREATE INDEX`, which holds the inserts into `jobs`, the enqueue, until
both are done. The first took 0.2 s for 3 million jobs in memory on Postgres 17; the second reads `meta` too, and both
take longer from a disk. On a big `jobs`, build them by hand before the upgrade, outside a transaction (the inserts go
on), and the migrations skip what is there:

```sql
ALTER TABLE irisqo.jobs ADD COLUMN IF NOT EXISTS batch_id bigint NULL;
CREATE INDEX CONCURRENTLY ix_jobs_batch_id ON irisqo.jobs (batch_id, id) WHERE batch_id IS NOT NULL;
CREATE INDEX CONCURRENTLY ix_jobs_callbacks ON irisqo.jobs (id) WHERE meta ? 'callback_as';
```

An interrupted `CONCURRENTLY` leaves an invalid index, which the migration would skip too: drop it
(`DROP INDEX irisqo.ix_jobs_batch_id;`) and build it again. Before the upgrade this must give `t` for both:

```sql
SELECT indexrelid::regclass, indisvalid FROM pg_index
WHERE indexrelid IN ('irisqo.ix_jobs_batch_id'::regclass, 'irisqo.ix_jobs_callbacks'::regclass);
```

An instance with an invalid `ix_jobs_batch_id` is not ready (`/ready` is 503); the log says why, also once at the start.
Without a valid `ix_jobs_callbacks` only the `Callbacks` filter of the job list is slow.

The migration does not use `CONCURRENTLY` itself: with a second instance starting, it deadlocks on the
`pg_advisory_lock` of the migrator and leaves an invalid index (seen on Postgres 17).

## Upgrading to the schedule declaration

`0003_schedule_declaration` is a breaking change: an old instance does not keep the stored declaration (a schedule it
changes keeps the old request in it), so old and new instances cannot run together. No rolling update.

1. Stop every instance of the old version.
2. Back up the database.
3. Run the migrations (`irisqo migrations run`, or the first new instance). The index `ix_jobs_schedule_runs` reads all
   of `jobs` and holds its inserts meanwhile: in embedded mode, the transactions of the service that call
   `enqueue_v1` wait for it.
4. Start the new version.

**Roll back** only by restoring the backup: on the new schema the old version cannot insert a schedule (`meta` is
`NOT NULL`).

**Existing schedules** (the details are in [sql.md](sql.md#migration-0003)):

- The declaration is copied from the current run. A schedule whose run retention deleted is deleted; the next
  declaration creates it again (`201`).
- The `at` and `delay` they were declared with cannot be recovered, so the first declaration with either is a change:
  the pause stays and the run is created again. A `delay` counts from that declaration (`next(now + delay)`); with an
  `until` that leaves no run it is refused (`400`) and changes nothing: declare it without `delay`, or with a later
  `until`.
- A schedule whose `until` has passed, or whose last run is done, is finished; a pending last run is kept and finishes
  it. A schedule whose run was cancelled is stopped: `resume` goes on.

**The API changes**: an unchanged declaration changes nothing (it used to replace the run and lift the pause), a
changed one keeps the pause, and a cancelled or deleted current run is continued only by `resume`.

**Limitation**: a run retried by hand on a pause, which finished before the upgrade, did not move `next_at`. A `resume`
after the upgrade, before that time, runs that slot once more. It needs a pause, a manual retry, the upgrade and an
early `resume`, so it is rare; SQL cannot restore the time (a cron rule is evaluated in Rust).

## Databases migrated on Windows

The Windows binaries of 0.4.0 and 0.5.0 have CRLF in the migrations, so their checksums differ: any other binary refuses
the database (`VersionMismatch(1)`). The schema is the same. Stop the old instances, correct the checksums (with your
`--db-schema` for `irisqo`) and start the new version:

```sql
UPDATE irisqo._sqlx_migrations m SET checksum = decode(v.lf, 'hex')
FROM (VALUES
  (1, '7c07340df9a9ab9d725b38ab5ee2d7df8bdc8e5fccb89ece7d1fa50b67fcc2ae29639a4cb284c47c8c599aed693b3d75',
      '3062495d9c3f89207dfd0d3b8b29b56490f47f57bed90d3cdc22896f4c5a67881470dc19dc6baa279f4229ad06115354'),
  (2, 'b215f5f6390af5cb5fd7fb9ef2faafda4e13226713290551c641de6f1f0a91d03578b4b9cf40b79297eb7225d41762df',
      '2945dd1d6dda9688f65b5dc1d92e3800b5688b9cfb5163ba414605e92ef90af49c927f788e32d04ea1289cc468d9d89a'),
  (3, '972524e0f48535fa380573e4cd15620808004993b999111cda2fe867bda71e37d1d08b97c6081a3e30fb0cf664147b8e',
      '476695b46cfab05973567e79a2b458bcb5991008d97e8200842513d0fdcbaa5ef87dfc2b2719ed9ee43d01a50bf1ed17'),
  (4, 'de0417ddb1e7924b292f804db29972c9925f03e9a7bb535117be0ae851fe2882210b79aa7fb725456e52c170df3d172b',
      '76291f8b5c0ff9d69a568c3840039b3f6e4d3df7bbd24e45abc61bac0a240c78984af742434d22808fab2ea2625a06ac'),
  (5, '8f58f8174159fdd0583c3fe18dcc32645baa29a5ed77cb42df3367b16a79e64427c9e64b1aa16bea23e2a059437460cb',
      'c1ec88022384dc33606701040aabf85c013e507d820585d3a04899cceb8ae9eebeb6e99a0acba138668e14a7ae05e092')
) AS v (version, crlf, lf)
WHERE m.version = v.version AND m.checksum = decode(v.crlf, 'hex');
```

## Privileges

The migrations and the servers connect as the same role, which owns the tables and functions; the
migrations grant nothing to other roles. When another role ran them (another tool), the servers need `USAGE` on all the
sequences of the schema besides the rights on its tables: they take the ids of a batch with `nextval`.

`CREATE SCHEMA IF NOT EXISTS` needs `CREATE` on the database even when the schema exists. Without it the
run fails with `permission denied for database`: a DBA creates the schema, and the migrations (and
servers without `--no-migrate`) get `--no-create-schema`.

```sql
CREATE SCHEMA irisqo AUTHORIZATION irisqo;
-- or, for a schema that someone else owns:
GRANT USAGE, CREATE ON SCHEMA irisqo TO irisqo;
```

## With another tool

`irisqo migrations sql` prints the migrations as one script for Flyway, Liquibase, EF or `psql`, with no
database needed. It creates the schema (unless `--no-create-schema`), sets `search_path` to it, then
each migration under `-- migration N: name`.

```bash
irisqo migrations sql --db-schema irisqo | psql "$DATABASE_URL" -v ON_ERROR_STOP=1
```

A `SET LOCAL` in a migration acts only in a transaction: run the script with `psql --single-transaction`, or let
the tool apply each migration in its own.

Start the servers with `--no-migrate` then: with an empty `_sqlx_migrations` they would apply everything
again and fail. A database that irisqo has already migrated needs a baseline in the other tool at the
last version in `_sqlx_migrations`.

## Connection poolers

A pooler has to keep the startup parameter `options` (the schema) on every server connection, and a
`transaction` pool has to support the named prepared statements of sqlx (`sqlx_s_1`, …). Checked
locally with Postgres 16 and 18, running the migrations and the jobs:

| Pooler | `session` | `transaction` |
|---|---|---|
| PgBouncer 1.26.1 and later | works | works with `max_prepared_statements` above 0 (200 by default since 1.24); with Postgres 17 and older only with the schema on the role, see below |
| PgBouncer 1.20–1.26.0 | works | update: CVE-2026-107349 (an endless loop on parsing `options`), see below |
| PgBouncer 1.19 and older | works | the connection is refused (`unsupported startup parameter`) |
| PgDog | works | works |
| Odyssey 1.5.3 | works | works with `pool_reserve_prepared_statement yes` |
| Supavisor 2.10.2 | works | works with the tenant flag `named_prepared_statements` (`NAMED_PREPARED_STATEMENTS_ENABLED=true`) |
| pgcat 1.2.0 | works with `ALTER ROLE` below | works with `ALTER ROLE` below and `prepared_statements_cache_size` above 0 |

In `transaction` mode PgBouncer keeps on a server connection only the parameters the server reports, and
Postgres reports `search_path` only since 18. With Postgres 17 and older a statement runs with the schema of
the client that opened the server connection: checked with 1.26.1 and Postgres 17, of 300 jobs created through
one installation 297 went into the tables of another installation behind the same pool. With one
installation alone it works by chance, until another client of the same database and role (a second
installation, `psql`) opens a connection with another `search_path`. So with Postgres 17 and older set the
schema on the role, as for pgcat below, and give each installation its own role: PgBouncer pools by
database and role.

Older PgBouncer in `transaction` mode, until it is updated:
- 1.26.0 keeps the schema as 1.26.1 does, with the same limit on Postgres 17 and older (not checked again).
- 1.20–1.25 keep it only with Postgres 18 and `track_extra_parameters = search_path`. Without the setting
  they refuse the connection; with it on an older Postgres they lose the schema silently.
- Do not use `ignore_startup_parameters = options` as a workaround: it drops the schema.

`--db-statement-timeout` is another `-c` of `options`, and PgBouncer refuses it in every mode
(`unsupported startup parameter in options: statement_timeout`, checked with 1.26.1): it passes on only the
parameters it tracks. Through PgBouncer leave it unset, or set it on the role of the services
(`ALTER ROLE … SET statement_timeout`) when the migrations run as another role. The other poolers are not
checked with it.

`statement_timeout` does not end a transaction left open between two statements: the outcome of a schedule run
and its next run are one transaction, and when the connection dies between them the server keeps it open, with
the lock on the job, until it notices the client is gone (its TCP keepalive, about two hours by default). Set
`idle_in_transaction_session_timeout` on the server or the role (`ALTER ROLE … SET
idle_in_transaction_session_timeout = '30s'`); as a startup parameter PgBouncer refuses it too.

Two more server settings for a network that drops connections silently, on the server or the role as well:

- `client_connection_check_interval = '1s'` (Postgres 14 and later, Linux). A call of the services past its
  deadline (10 s) closes its connection, but a statement waiting on a lock goes on on the server, and the pool
  opens another connection. During a long lock (an `ALTER TABLE`, a forgotten transaction) such backends pile
  up until `max_connections` runs out for everyone: 246 after four minutes on a test stand of three instances.
  With the setting the server notices the client is gone while it waits: 12 backends. `--db-statement-timeout`
  ends them too, but not through PgBouncer.
- `tcp_keepalives_idle = 60`: the session of a client that vanished keeps its slot until the server's TCP
  keepalive notices, about two hours by default; with 60 and the Linux defaults of the other two keepalive
  settings, about 12 minutes.

pgcat drops the startup parameters, so set the schema on the role (the same for PgBouncer with Postgres 17
and older, a role per installation):

```sql
ALTER ROLE irisqo SET search_path = irisqo;
```

The poolers of the cloud providers (Supabase, Neon, RDS Proxy, Azure, Cloud SQL) are not checked: check
their pool mode and prepared statements.

### Not through a transaction pool

The migrator's lock is a session lock, and a `transaction` pool moves statements between server
connections:

- PgBouncer, PgDog and Supavisor may send the release to another connection (`you don't own a lock`).
  The lock stays on a pooled connection, and every later run waits, a direct one too, and so does every
  instance started without `--no-migrate`, until the pooler closes that connection (`server_idle_timeout`,
  `server_lifetime`). Or the lock does not keep the runs apart: three instances started together through
  PgBouncer 1.26.1 and Postgres 17, two failed with `duplicate key value violates unique constraint
  "pg_namespace_nspname_index"` (both created the schema) and `no schema has been selected to create in` (the
  schema lost, above).
- Odyssey releases advisory locks after each transaction: nothing waits, but runs are no longer kept
  apart, and instances that start together fail with `duplicate key value violates unique constraint`.
  Supavisor did that too.

So run `irisqo migrations run` directly or through a `session` pool, and start the servers behind a
`transaction` pool with `--no-migrate`.

To release a lock left behind, list the holders, then terminate those idle for a while (a working run
is idle for a moment between statements, and other applications may hold such locks too):

```sql
SELECT l.pid, a.client_addr, a.application_name, a.state, a.state_change
FROM pg_locks l JOIN pg_stat_activity a USING (pid)
WHERE l.locktype = 'advisory' AND l.granted AND l.objsubid = 1 AND a.datname = current_database();

SELECT pg_terminate_backend(l.pid)
FROM pg_locks l JOIN pg_stat_activity a USING (pid)
WHERE l.locktype = 'advisory' AND l.granted AND l.objsubid = 1 AND a.datname = current_database()
  AND a.state = 'idle' AND a.state_change < now() - interval '5 minutes';
```

`RECONNECT` in the PgBouncer console works too.

## Development

```bash
irisqo migrations run --recreate --env development
```

`--recreate` **drops the schema with all its data** and creates it anew. It is refused in `production`,
the default; the environment comes from `--env` or `IRISQO_ENV`, so it cannot tell a production database
declared as `development`. It never drops `public` and is refused with `--no-create-schema`.

## Troubleshooting

| What you see | Why | What to do |
|---|---|---|
| The start or `migrations run` hangs | another run holds the lock, or a lock stays behind in a `transaction` pool | wait, or [release it](#not-through-a-transaction-pool) |
| `permission denied for database` | the role may not create schemas | [`--no-create-schema`](#privileges) |
| `VersionMismatch(…)` | migrated by a build with another version of that migration | development: `--recreate`; otherwise the binary of the same release |
| `VersionMismatch(1)`, and a Windows binary of 0.4.0 or 0.5.0 migrated the database | its migrations have CRLF line ends | [correct the checksums](#databases-migrated-on-windows) |
| `relation "jobs" does not exist` | a pooler dropped `options` | [Connection poolers](#connection-poolers) |
| `prepared statement "sqlx_s_1" already exists` (or `does not exist`) | a `transaction` pool without named prepared statements | turn them on, [Connection poolers](#connection-poolers) |
| `duplicate key value violates unique constraint` when several instances start | migrations through a pooler that drops the lock (Odyssey, Supavisor) | restart them; run the migrations as a deploy step |
