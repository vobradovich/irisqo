# Deploy and runbook

How to run irisqo in Kubernetes, then [what to do when something is wrong](#runbook). Elsewhere:
[migrations, poolers and Postgres timeouts](migrations.md), [autovacuum](sql.md#postgres-settings),
[the outbox](outbox.md), [roles and pool sizing](../README.md#running).

## Central or embedded

| | Central | Embedded |
|---|---|---|
| Database | irisqo's own | the schema `irisqo` in the service's database |
| Jobs come by | the HTTP API | `enqueue_v1` in the service's transaction ([outbox](outbox.md)), or the API |
| Deploy | the chart | the chart, or a [sidecar](#sidecar) for the workers |
| Choose it when | several services share a queue, or have no Postgres | the job must commit or roll back with the service's data |

## The chart

[`charts/irisqo`](../charts/irisqo): a Deployment, a Service and a Job that runs the migrations before each install
and upgrade. Kubernetes 1.30 or later. It is not published to a registry: install it from a checkout of the tag.

The Secret comes first, because the migrations run before the resources of the chart exist:

```bash
kubectl create secret generic irisqo \
  --from-literal=IRISQO_DB_URL='postgres://user:pass@host/db' \
  --from-literal=IRISQO_API_TOKEN="$(openssl rand -hex 32)" \
  --from-literal=IRISQO_SIGNING_KEY="whsec_$(openssl rand -base64 32)"

helm upgrade --install irisqo charts/irisqo --wait \
  --set existingSecret=irisqo --set 'allowTargets={10.96.0.0/12}'

kubectl port-forward service/irisqo 8102  # http://localhost:8102/ui, the API token signs in
```

[`values.yaml`](../charts/irisqo/values.yaml) describes the values. Any other [option](../README.md#running) goes to
`env` by its variable. The Service is internal; an Ingress is yours to add, with `/metrics` kept off it. A proxy has
its own limit on the size of a request: let it take `--max-batch-body-size` (4 MiB by
default), the size of a [batch](batches.md#request) (nginx takes 1 MiB by default, `client_max_body_size`; ingress-nginx:
`nginx.ingress.kubernetes.io/proxy-body-size`). Else its own `413` comes before irisqo sees the request.

**Connections.** `replicaCount` × `dbConnections`, plus the pools of everything else, stays below `max_connections`.
A rolling update needs more: the stopping pods keep their pools while the new ones start, up to twice the replicas with
long jobs, and the migrations take one connection before that. Through a `transaction` pooler, give the migrations a
direct URL: `migrations.existingSecret`.

**Shutdown.** The grace period is counted from `shutdownTimeout`: 5 s of `preStop` while the Service forgets the pod,
the timeout, and 35 s for a database or a collector that does not answer.

### Allowed targets

Jobs may not call private addresses, so **without `allowTargets` no job reaches a Service of the cluster**.
A Service name resolves to its ClusterIP: allow the range of the Services. The range of the pods is needed only for
headless Services, whose names resolve to the pods.

```bash
# Kubernetes 1.33 and later
kubectl get servicecidr
# earlier: the API server names the range in its refusal
kubectl create service clusterip cidr-probe --tcp=80 --clusterip=1.1.1.1 --dry-run=server
```

A managed cluster shows it in its console too. An allowed network is allowed whole, so keep it narrow:

- the metadata services of the clouds are refused only while no allowed network holds them: `169.254.0.0/16` opens
  most, `100.64.0.0/10` opens `100.100.100.200` (Alibaba), `fd00::/8` opens `fd00:ec2::254` (AWS);
- the range of the Services holds the Kubernetes API and every other Service. Whoever can queue a job can call them:
  set `IRISQO_API_TOKEN`, and a NetworkPolicy when some must stay out of reach.

### Upgrade

`helm upgrade`: the Job migrates, then the pods roll. `--reuse-values` keeps the values of the release.

From a version before 0.6.0 the upgrade is manual: stop every old instance, back up the database, then install the
chart. See [Migrations](migrations.md#the-migrations).

During a rollout the old pods take jobs until they stop, with their old options: after `allowTargets` grows, a job to
a new target may still fail with `Blocked target` until they are gone.

A change of the Secret does not restart the pods: `kubectl rollout restart deployment/irisqo`.

**Rollback**: `helm rollback` returns the pods, never the schema. When the old
version does not work on it, restore the backup: [Versions and rollback](migrations.md#versions-and-rollback).

## Sidecar

Workers in the pod of the service, for the embedded mode. The scheduler and the UI run apart, once per database: the
chart with `roles: ui,scheduler,retention`. Its Job runs the migrations, so deploy it first.

```yaml
spec:
  # above the preStop of the service and --shutdown-timeout
  terminationGracePeriodSeconds: 60
  enableServiceLinks: false  # a Service named irisqo would set IRISQO_PORT=tcp://...
  containers:
    - name: service
      image: registry.example.com/shop:1.0
      lifecycle:
        preStop:
          sleep: { seconds: 20 }  # answers the jobs irisqo finishes meanwhile
    - name: irisqo
      image: ghcr.io/vobradovich/irisqo:0.6.0
      args: [--roles, worker, --no-migrate, --port, "8102"]
      env:
        - name: IRISQO_DB_URL
          valueFrom:
            secretKeyRef: { name: irisqo, key: IRISQO_DB_URL }
        - name: IRISQO_SIGNING_KEY
          valueFrom:
            secretKeyRef: { name: irisqo, key: IRISQO_SIGNING_KEY }
        - { name: IRISQO_DB_CONNECTIONS, value: "6" }
        - { name: IRISQO_SHUTDOWN_TIMEOUT, value: "15" }
        - { name: IRISQO_ALLOW_TARGETS, value: 127.0.0.1/32 }  # the jobs call http://127.0.0.1:8080/...
        - { name: RUST_LOG, value: "error,irisqo=info" }
      startupProbe:  # the port opens after the start, which waits for a database that is down
        httpGet: { path: /live, port: 8102 }
        periodSeconds: 2
        failureThreshold: 1800
      livenessProbe:
        httpGet: { path: /live, port: 8102 }
      securityContext:
        runAsNonRoot: true
        runAsUser: 65532
        allowPrivilegeEscalation: false
        readOnlyRootFilesystem: true
        capabilities: { drop: [ALL] }
```

- **No readiness probe** on irisqo: the pod would leave the Service of your application whenever irisqo loses the
  database.
- **A plain container**, not an init container with `restartPolicy: Always`: that one stops after the service, and
  would go on taking jobs for a service that is gone.
- irisqo may take a job before the service listens. Give the jobs a retry.
- With `127.0.0.1` every worker of the queue must be a sidecar of this service. For a mixed queue use the name of the
  Service.

## Metrics

Over OTLP or at `/metrics`, where `irisqo.jobs.created` is `irisqo_jobs_created_total` and `job.state` is `job_state`
([how to turn them on](../README.md#metrics)).

| Metric | Type | Attributes |
|---|---|---|
| `http.server.request.duration` | histogram, s | `http.request.method`, `http.route`, `http.response.status_code` |
| `http.server.active_requests` | up-down counter | `http.request.method` |
| `http.client.request.duration` | histogram, s | `http.request.method`, `server.address`, `server.port`, `http.response.status_code`, `error.type` |
| `messaging.client.operation.duration` | histogram, s | `irisqo.kafka.cluster`, `error.type` (`unavailable`, `client`, `refused`, `unknown_cluster`): sending the message of a [Kafka job](kafka.md). The topic is not a label: the clients choose it |
| `db.client.connection.count` | gauge | `db.client.connection.pool.name` (`http`, `services`), `db.client.connection.state` (`idle`, `used`) |
| `db.client.connection.max` | gauge | `db.client.connection.pool.name` |
| `irisqo.jobs.created` | counter | `job.type` (`immediate`, `delayed`, `scheduled`): jobs created by requests, not the ones that create none |
| `irisqo.job.attempt.duration` | histogram, s | `job.outcome` (`completed`, `failed`, `retry`) |
| `irisqo.job.queue.duration` | histogram, s | `job.flow` (`none`, `declared`, `undeclared`): from due (a job of a flow: promoted) to claimed |
| `irisqo.schedule.lateness` | histogram, s | how late the first attempt of a schedule run is claimed after the time of its rule (none for a run now or an early run) |
| `irisqo.jobs.in_flight` | up-down counter | attempts running on the instance |
| `irisqo.db.operation.duration` | histogram, s | `operation.name` (below), `error.type` (`timeout`, `connection`, the SQLSTATE or `_OTHER`) when it failed: the database calls of the background services, the wait for a connection included |
| `irisqo.queue.depth` | gauge | `job.state` (`scheduled`, `waiting`, `enqueued`, `processing`), the whole queue, every 15 s |
| `irisqo.queue.lag` | gauge, s | how long the oldest job ready for a worker has waited (`waiting` is no lag) |
| `irisqo.queue.wait` | gauge, s | `flow.paused` (`true`, `false`): how long the oldest `waiting` job has waited for a place in its flow, since it last entered `waiting` |
| `irisqo.locks.expired` | counter | jobs released by the lock reaper |
| `irisqo.instances.expired` | counter | instances declared dead |
| `irisqo.retention.deleted` | counter | `retention.kind` (`completed`, `cancelled`, `failed`, `schedules`, `batches`, `instances`) |

`operation.name`, by role; each instance counts its own calls, so add them up with `sum`:

- `worker`: `claim` (the empty polls too), `write_results`, `write_scheduled_result` (of a schedule run, with its next run), `write_retries`;
- `scheduler`: `enqueue_scheduled`, `promote_sweep`, `finish_batches`, `expire_locks`, `expire_instances`, `count_queue`, `close_stats`;
- `retention`: `purge_jobs`, `purge_schedules`, `purge_batches`, `purge_instances`;
- `worker`, `api` or `ui`: `promote`;
- every instance: `heartbeat`, `renew_leases`, `ready` (the half of the probe that asks the pool `services`),
  `release` (its jobs, at shutdown: over OTLP only, `/metrics` is closed by then).

`http.request.method` is `_OTHER` for a method that is not a standard one; the span has it as it was sent.

`http.client.request.duration` keeps 500 sets of attributes per instance, a set being a target with a method, a status
and an error: a new one past them is counted in one series, `otel.metric.overflow`, without its target.

Each scheduler reports `irisqo.queue.*` for the whole queue, and nothing while it cannot count it (the database is
down). Aggregate across schedulers with `max` to avoid double counting.

## Alerts

From `/metrics` (`OTEL_METRICS_EXPORTER=prometheus`) or OTLP. Starting points, not limits: fit them to your load.

| Alert | Expression | See |
|---|---|---|
| The queue is behind | `max(irisqo_queue_lag_seconds) > 60` for 5 min | [Jobs wait](#jobs-wait) |
| No queue metrics | `absent(irisqo_queue_lag_seconds)` for 5 min: no scheduler runs, or none reaches the database | [Delayed jobs do not start](#delayed-jobs-and-retries-do-not-start), [The database is down](#the-database-is-down) |
| A flow is stuck | `max(irisqo_queue_wait_seconds{flow_paused="false"}) > 600` for 5 min; higher with a slow `rate` | [Jobs wait](#jobs-wait), 4 |
| Old jobs wait in a paused flow | `max(irisqo_queue_wait_seconds{flow_paused="true"}) > 14400` | [Jobs wait](#jobs-wait), 4 |
| The queue grows | `sum(max by (job_state) (irisqo_queue_depth)) > 10000 and sum(max by (job_state) (irisqo_queue_depth)) > 1.2 * sum(max by (job_state) (irisqo_queue_depth offset 30m))` for 30 min; the delayed jobs count too | [Jobs wait](#jobs-wait) |
| Many retries | `sum(rate(irisqo_job_attempt_duration_seconds_count{job_outcome="retry"}[10m])) / sum(rate(irisqo_job_attempt_duration_seconds_count[10m])) > 0.2` for 10 min | [Jobs are retried](#jobs-are-retried) |
| Jobs fail | `sum(rate(irisqo_job_attempt_duration_seconds_count{job_outcome="failed"}[10m])) > 0` | [Jobs fail](#jobs-fail) |
| Claims are slow | `histogram_quantile(0.95, sum by (le) (rate(irisqo_db_operation_duration_seconds_bucket{operation_name="claim"}[5m]))) > 0.1` for 10 min | [Jobs wait](#jobs-wait), 2 |
| An operation keeps failing | `sum by (operation_name) (rate(irisqo_db_operation_duration_seconds_count{error_type!=""}[5m])) > 0` for 10 min | [An operation keeps failing](#an-operation-keeps-failing) |
| Instances die | `sum(increase(irisqo_instances_expired_total[10m])) > 0` | [Jobs run twice](#jobs-run-twice) |
| Leases expire | `sum(increase(irisqo_locks_expired_total[10m])) > 0` | [Jobs run twice](#jobs-run-twice) |
| Pods are not ready | `kube_deployment_status_replicas_unavailable > 0` for 5 min | [Pods are not ready](#pods-are-not-ready), [The database is down](#the-database-is-down) |
| A long transaction | the oldest of the [query below](#long-transactions) is above 5 min | [Long transactions](#long-transactions) |
| Connections run out | `pg_stat_activity` above 80 % of `max_connections` | [Connections](#connections-run-out) |

# Runbook

The SQL is for the schema `irisqo`: `SET search_path TO irisqo;` first. Queue state at a glance:

```bash
kubectl get pods -l app.kubernetes.io/name=irisqo
kubectl logs -l app.kubernetes.io/name=irisqo --prefix --since 10m | grep -E 'WARN|ERROR'
```

```sql
SELECT 'scheduled' AS state, count(*) FROM scheduled UNION ALL SELECT 'waiting', count(*) FROM waiting
UNION ALL SELECT 'enqueued', count(*) FROM enqueued UNION ALL SELECT 'claimed', count(*) FROM claimed;
```

## Jobs wait

`enqueued` grows, the lag rises.

1. `claimed` is near replicas × workers × prefetch (64 per replica): the workers are full. The targets are slow, or
   there are too few workers: add replicas, counting the [connections](#connections-run-out).
2. `claimed` is near zero: no worker runs (the Instances page shows the roles), or the claims are slow
   (`irisqo_db_operation_duration_seconds` of `claim`, about 1 ms): check the [long transactions](#long-transactions).
3. After a bulk insert the plans are stale until autovacuum comes: `ANALYZE jobs, enqueued, scheduled, waiting;`.
   See [Postgres settings](sql.md#postgres-settings).
4. `waiting` grows and `enqueued` does not: the jobs wait for their flow, paused or at its limit. See the Flows page.

## Delayed jobs and retries do not start

`scheduled` holds jobs that are due: no process has the `scheduler` role. Start one; several are safe. Without it the
jobs of dead instances are not released either.

## Jobs are retried

A target is down or slow, limits the rate (`429`) or answers with a `5xx`. Its jobs wait for their next attempt in
`scheduled`, so the lag stays 0. They end as `failed` when the retries run out, or at an answer that is not retried.
Find the reasons:

```sql
SELECT message, count(*) FROM history
WHERE kind = 'retried' AND at > now() - interval '10 minutes' GROUP BY message ORDER BY 2 DESC LIMIT 20;
```

`http_client_request_duration_seconds_count` by `server_address` and `error_type` shows the target. Past the
[limit of the metric](#metrics) a new target has no series of its own (`otel_metric_overflow`); then:

```sql
SELECT substring(j.meta->>'url' FROM '//(?:[^@/?#]*@)?([^/?#]+)') AS target, count(*)
FROM history AS h INNER JOIN jobs AS j ON j.id = h.id
WHERE h.kind = 'retried' AND h.at > now() - interval '10 minutes' GROUP BY target ORDER BY 2 DESC LIMIT 20;
```

## Jobs fail

The job's page shows the attempts and the errors.

| Error | What to do |
|---|---|
| `Blocked target` | add the network to [`allowTargets`](#allowed-targets) |
| `Response Too Large` | a smaller response, or `IRISQO_MAX_RESPONSE_SIZE` |
| a timeout | the `timeout` of the job, or the target |
| `Kafka: …` | [Kafka errors](kafka.md#the-message): the login and the certificates (`client`), the rights to the topic and `max.request.size` (`refused`), the brokers and `min.insync.replicas` (`unavailable`) |
| 4xx | the request or the target; not retried, except 408, 425 and 429 |

Failed jobs stay for `--retention-failed` (30 days). Once the cause is gone, run them again from their page or with
`POST /api/v1/jobs/{id}/retry`. Find them with
`SELECT id, at FROM processed WHERE status = 'failed' ORDER BY id DESC LIMIT 50;`.

## Jobs run twice

Delivery is at least once, so a receiver must drop repeats by `Irisqo-Job-Id`. A burst of repeats means that instances
lost their leases: a pod killed by `SIGKILL` (the node, `OOMKilled`), or a database silent for over 30 s.

```bash
kubectl get pods -l app.kubernetes.io/name=irisqo \
  -o custom-columns='POD:.metadata.name,RESTARTS:.status.containerStatuses[0].restartCount,LAST:.status.containerStatuses[0].lastState.terminated.reason'
```

`OOMKilled`: raise the memory limit, or lower the workers or `IRISQO_MAX_RESPONSE_SIZE`
([response memory](../README.md#running)).

## Pods are not ready

`/ready` is 503 and the log says why: the database does not answer within 2 s, is read-only (a standby after a
failover), or has no current schema (the migrations did not run). The pods stay alive and recover by themselves.

A pod that restarts in a loop stopped at the start: the last lines of `kubectl logs --previous` have the reason, a wrong
option, password or database name. A pod that starts while the database is down waits for it (`waiting for the database`
in the log), for up to an hour before Kubernetes restarts it; a wrong host looks the same.

A readiness probe of your own, without the chart, needs `timeoutSeconds: 3`: `/ready` waits for the database for up to 2 s,
and the default of Kubernetes is 1 s. A probe that gives up first is not in the log or in the `ready` operation.

## The database is down

irisqo recovers by itself: there is nothing to restart. Bring Postgres back, or finish the failover.

- **Meanwhile** the API takes no jobs, and irisqo keeps none aside. For about 15 s the requests wait 10 s and get a
  `500`, then the pods leave the Service and the connections fail. A client repeats the request with the same `key`, so
  that a job whose answer was lost is not created twice. With `enqueue_v1` the service's own transaction fails.
- **After** it the pods are ready and the deliveries go on within seconds. No accepted job is lost, unless the failover
  lost the commit: use a synchronous standby when that matters.
- **Past 30 s** the jobs that were running may be delivered again ([Jobs run twice](#jobs-run-twice)), and the due
  schedules and delayed jobs start at once: expect a burst on the targets.

## An operation keeps failing

A database call of a background service fails again and again. `error_type` says why: `timeout` (no free connection or no
answer in time: 2 s for `ready`, 3 s for `release`, 5 s for `heartbeat` and `renew_leases`, 10 s for the others),
`connection`, the [SQLSTATE](https://www.postgresql.org/docs/current/errcodes-appendix.html) of Postgres, or `_OTHER`.
The log has the whole error: `ERROR`, or `WARN` for `ready` and for a write that is tried again.

- Every operation fails with `timeout` or `connection`: [The database is down](#the-database-is-down).
- One operation fails with `timeout`: its query is slow, see [Long transactions](#long-transactions), or the pool is
  busy: `db_client_connection_count` of the pool `services`, `used` against `db_client_connection_max`.
- `57014`: Postgres ended a slow query at `--db-statement-timeout`, see [Long transactions](#long-transactions).
- `42501`: the role lacks a privilege ([migrations](migrations.md)). `42P01`, `42883`: the schema is older than the binary.

## The upgrade fails

`helm upgrade` stops when the Job of the migrations fails; the old pods go on.

```bash
kubectl logs job/irisqo-migrations
```

[Troubleshooting the migrations](migrations.md#troubleshooting) explains the errors. A run that hangs waits for the lock
of another run, or for one left in a pooler. `lock timeout` means a long transaction on the table: find it below, then
repeat the upgrade.

## Long transactions

The main risk for the queue: vacuum keeps every row deleted since the oldest open transaction began, in any schema of
the database, and the claims read through them.

```sql
SELECT pid, usename, application_name, state, now() - xact_start AS open_for, left(query, 80) AS query
FROM pg_stat_activity
WHERE backend_xmin IS NOT NULL OR backend_xid IS NOT NULL
ORDER BY xact_start NULLS LAST LIMIT 5;
-- a replication slot or a standby with hot_standby_feedback holds them too
SELECT slot_name, active, age(xmin) FROM pg_replication_slots WHERE xmin IS NOT NULL;
SELECT application_name, age(backend_xmin) FROM pg_stat_replication WHERE backend_xmin IS NOT NULL;
```

End it with `SELECT pg_terminate_backend(<pid>);` once you know whose it is: its work rolls back. To prevent it: set
`idle_in_transaction_session_timeout` on the server, `statement_timeout` on the roles of the reports, and run long
reports on a standby without `hot_standby_feedback`.

## Connections run out

`too many clients already`. Who holds them:

```sql
SELECT usename, application_name, state, count(*) FROM pg_stat_activity GROUP BY 1, 2, 3 ORDER BY 4 DESC;
```

Lower `dbConnections` ([pool sizing](../README.md#running)) or the replicas.
Sessions of clients that are gone: [`client_connection_check_interval` and
`tcp_keepalives_idle`](migrations.md#connection-poolers).

## Rotate the secrets

The API tokens and the signing keys are lists. Add the new one next to the old, restart the pods, move the clients or
the receivers to the new one, remove the old, restart again. Signing: [Callbacks](callbacks.md#signature).
