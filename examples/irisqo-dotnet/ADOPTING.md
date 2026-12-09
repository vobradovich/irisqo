# irisqo in a .NET service

How to move the background work of an ASP.NET Core service to irisqo, from nothing or from Hangfire, Quartz.NET,
TickerQ, Coravel or a `BackgroundService`. The steps are written for a person and for a coding agent alike: each ends
with a check that says it is done. The code it copies is in `Shop/Irisqo` ([README.md](README.md#what-is-where)).

## Does it fit

irisqo calls HTTP endpoints. It fits when the work can be a request to the service, the service has a URL irisqo
reaches, and a run that happens twice does no harm (delivery is at least once).

It does not fit, or not alone:

- work that is no request: a long CPU loop in the process, a job that keeps state in memory between runs;
- an order between jobs: a flow limits how many run at once, it promises no order;
- a workflow of many steps with state and waits: a `relay` chains one response into one next request; more is
  Temporal or Durable Functions;
- messaging between services (publish, subscribe, sagas): MassTransit, Wolverine, NServiceBus;
- a run more often than once a second.

## The steps

### 1. Run irisqo

- **The database.** For the outbox (a job in the transaction of the work), irisqo's schema is in the service
  database: `irisqo migrations run` as a deploy step, then irisqo with `--no-migrate`
  ([docs/migrations.md](../../docs/migrations.md)). The role of the service needs the rights of
  [docs/outbox.md](../../docs/outbox.md). Without the outbox, irisqo may have its own database.
- **The signing key.** `echo "whsec_$(openssl rand -base64 32)"`, to irisqo as `IRISQO_SIGNING_KEY`, to the
  service as `Irisqo:SigningKeys:0`. A rotation: both keys on both sides, then the old one removed.
- **The API token.** `IRISQO_API_TOKEN` and `Irisqo:ApiToken`, unless the API is on a private port.
- **The targets.** irisqo refuses private addresses unless `IRISQO_ALLOW_TARGETS` names them (the network of the
  service).

Check: `curl $IRISQO/api/v1/jobs -H "authorization: Bearer $TOKEN"` answers `200`; the UI opens at `/ui`.

### 2. Copy the code

Copy the folders of `Shop/Irisqo` the service needs, under any name; the namespaces stay `Irisqo.*`:

| Folder | When | Packages |
|---|---|---|
| `Client` | always | `Microsoft.Extensions.Http.Resilience` |
| `AspNetCore` | irisqo calls this service | (the ASP.NET Core framework) |
| `EntityFrameworkCore` | EF Core on Postgres, the outbox | `Npgsql.EntityFrameworkCore.PostgreSQL` |

Check: the project builds.

### 3. Register

```jsonc
"Irisqo": { "BaseUrl": "http://irisqo:8102", "ApiToken": "…", "SigningKeys": ["whsec_…"] },
"Service": { "Url": "http://orders:8080" }   // where irisqo reaches this service: never localhost
```

```csharp
var serviceUrl = builder.Configuration["Service:Url"]?.TrimEnd('/')
    ?? throw new InvalidOperationException("Service:Url is required.");
var irisqoConfig = builder.Configuration.GetSection("Irisqo");
builder.Services.AddIrisqoClient(irisqoConfig);
builder.Services.AddAuthentication().AddIrisqo(irisqoConfig);
builder.Services.AddAuthorization();
…
app.UseAuthentication();
app.UseAuthorization();
var jobs = app.MapGroup("/jobs").RequireIrisqo();   // every endpoint irisqo calls, and only those
```

A service that has authentication already adds the scheme to it: `AddIrisqo` names its own scheme, and
`RequireIrisqo` asks for it alone, so the default scheme of the service stays as it is.

Check: the service starts; without `SigningKeys` it refuses to (`AllowUnsigned` is for development only).

### 4. Turn each job into an endpoint

One job type is one endpoint under the group, its arguments one record as the body:

```csharp
// Hangfire: BackgroundJob.Enqueue<IEmails>(e => e.SendWelcome(userId));
jobs.MapPost("/send-welcome", async (UserRef input, IEmails emails, CancellationToken ct) =>
{
    await emails.SendWelcome(input.UserId, ct);
    return Results.NoContent();
});
public sealed record UserRef(long UserId);
```

- The body is JSON, written when the job is queued: ids, not entities; a record the endpoint binds.
- The answer is the outcome: `2xx` done, `5xx`/`408`/`429` retried by the `retry` of the job, another `4xx` failed
  at once (a missing row is `422`, not a retry).
- `CancellationToken` is the request's: it fires when irisqo drops the connection at the `timeout` of the job, and the
  attempt fails as a `5xx` does.
- A run may come twice. Setting the same status twice is harmless. Reading the clock again changes the result. Save such work
  under a unique key with `db.SaveChangesOnceAsync(constraintName)`: a key of the work (one receipt per order), or the
  id of the delivery, `IrisqoDelivery.JobId` (one report per run). A call to another service gets that key to
  repeat on. ([README.md](README.md#repeats))

Check: a test calls the endpoint twice with the same delivery id and finds the work done once; an unsigned call
answers `401`.

### 5. Queue

```csharp
var job = IrisqoJob.Post($"{serviceUrl}/jobs/send-welcome", new UserRef(user.Id))
    .Key($"user-{user.Id}-welcome")          // the work, once: a repeated call returns the same job
    .Retry(IrisqoRetry.Exponential(10, 30))  // irisqo retries nothing unless told
    .Timeout(TimeSpan.FromSeconds(60));      // 3 s unless told
await db.EnqueueIrisqoAsync(job);            // in the transaction of the work (the outbox)
await irisqo.EnqueueAsync(job);              // or over HTTP
```

- In a transaction that changes data, the outbox: the job commits with the work or not at all. Under
  `EnableRetryOnFailure`, use the execution strategy and check for a committed row in `verifySucceeded` if the
  commit reply is lost ([README.md](README.md#in-another-service)).
- Every job states its `Retry` and `Timeout`: the defaults are no retry and 3 s.
- A `Key` on every job that does a piece of work once. Without one, a call repeated after a lost answer is not
  retried by the client (it would queue twice).

Check: the job appears in the UI, runs, and its result is at `GET /api/v1/jobs/{id}/result`.

### 6. Schedules

A schedule is the job of step 5 with a rule after it, declared by an id:

```csharp
// "Cleanup": { "Cron": "0 3 * * *", "TimeZone": "Europe/Berlin" }
builder.Services.Configure<CleanupOptions>(builder.Configuration.GetSection("Cleanup"));
builder.Services.AddIrisqoSchedule("nightly-cleanup", sp =>
{
    var o = sp.GetRequiredService<IOptions<CleanupOptions>>().Value;
    return IrisqoJob.Post($"{serviceUrl}/jobs/nightly-cleanup")
        .Retry(IrisqoRetry.Fixed(3, 60))
        .Cron(o.Cron).TimeZone(o.TimeZone);
});

builder.Services.AddIrisqoSchedule("hourly-sync", IrisqoJob.Post($"{serviceUrl}/jobs/sync").Cron("0 * * * *"));
```

The rule is `.Cron(…)` or `.Interval(…)`, then `.TimeZone(…)` and `.Until(…)`; the job's own settings go before it.
A schedule takes no `.Key(…)`: its id is the key. The factory runs at start, so the URL and the rule may come from
the options; an empty cron or zone, or a factory that throws, stops the start. The id stays in the code: it names the schedule in irisqo, and an id changed in the configuration makes
a second schedule while the first one goes on. A schedule removed from the code also goes on: delete it in the UI or
with `DELETE /api/v1/schedules/{id}`.

Declared at every start, by id. An unchanged declaration changes nothing: a deploy moves no run and lifts no pause.
A changed one (the rule, the zone, `until` or the job) replaces the waiting run: the last deploy wins. Runs missed while irisqo was down are one
late run. A run that must not overlap the previous one has a `FlowKey`: an undeclared flow runs one job at a time.

Check: the schedule is in the UI with its next time.

### 7. Deploy

The endpoint before the job: an older replica answers `404`, and that fails the job at once. So a new job type ships
its endpoint in one release and queues it in the next, or both together behind a flag turned on after the rollout.

## From Hangfire

| Hangfire | irisqo |
|---|---|
| `BackgroundJob.Enqueue<T>(x => x.Do(id))` | an endpoint, `IrisqoJob.Post(url, new Ref(id))` |
| `BackgroundJob.Schedule(…, TimeSpan)` / `DateTimeOffset` | `.Delay(TimeSpan)` / `.At(DateTimeOffset)` |
| `RecurringJob.AddOrUpdate(id, …, cron, new() { TimeZone = … })` | `AddIrisqoSchedule(id, IrisqoJob.Post(url).Cron(cron).TimeZone(tz))` |
| `RecurringJob.TriggerJob(id)` | queue its job once more |
| `BackgroundJob.ContinueJobWith(parent, …)` | `.Callback(IrisqoCallback.Relay(url))`: the response of the parent is the request of the next |
| `[AutomaticRetry(Attempts = 10)]` (the default: 10 for every job) | `.Retry(…)` on each job: the default is none |
| no timeout | `.Timeout(…)`: 3 s unless set |
| `[Queue("critical")]`, workers per queue | `.Priority(…)`; a `FlowKey` with a declared concurrency |
| `[DisableConcurrentExecution]`, Throttling (Pro) | `.FlowKey("…")`: one at a time undeclared; `PUT /api/v1/flows/{id}` for a concurrency and a rate |
| `BackgroundJob.Delete(id)` | `irisqo.CancelAsync(id)`: a waiting job only, `false` for a running one |
| `BackgroundJob.Requeue(id)` | `POST /api/v1/jobs/{id}/retry`, or Retry in the UI |
| the Dashboard | `/ui` |
| `IBackgroundJobClient` in a `TransactionScope` | `db.EnqueueIrisqoAsync(job)` in the EF Core transaction |
| `PerformContext`: the job id, the retry count | an `IrisqoDelivery` parameter: `JobId`, `Attempt` |
| Batches (Pro) | none |

What changes beyond the names:

- **The arguments.** Hangfire stores a method call and its arguments, and runs it in any process that has the
  type. irisqo stores a URL and a JSON body: a renamed endpoint breaks the waiting jobs as a renamed method does,
  and the body is the contract.
- **The worker.** No `AddHangfireServer`: the service's own instances answer the requests, scaled as the API is.
  A job that ran for an hour inside a Hangfire worker is now a request held open as long: its `timeout` is at most
  `--max-timeout` (300 s unless raised), and proxies on the way have their own limits. Long work is split in steps.
- **Retries.** Hangfire retried every failure 10 times by default; a job moved as is would not retry at all.

## From Quartz.NET

| Quartz.NET | irisqo |
|---|---|
| `IJob.Execute(context)` | an endpoint |
| `JobDataMap` | the body, a record |
| `CronScheduleBuilder.CronSchedule(cron).InTimeZone(tz)` | `.Cron(cron).TimeZone(tz)` after the job (5 fields, or 6 with seconds) |
| `SimpleScheduleBuilder.WithInterval(…).RepeatForever()` | `.Interval(…)` after the job |
| `.EndAt(…)` | `.Until(…)` |
| `.StartAt(…)` of a one-off trigger | `.At(…)` on a job |
| `[DisallowConcurrentExecution]` on the job of a trigger | nothing to set: a schedule has one run at a time, the next is made when it ends |
| `context.ScheduledFireTimeUtc`, `context.RefireCount` | an `IrisqoDelivery` parameter: `ScheduledFor`, `Attempt` |
| misfire instructions | none: missed runs are one late run |
| `scheduler.TriggerJob(key)` | queue its job once more |
| an ADO.NET job store, clustering | irisqo on Postgres, any number of instances |
| `JobExecutionException(refireImmediately)` | a `5xx` and a `.Retry(…)` |

Quartz cron has 6 or 7 fields with seconds first and `?`; irisqo takes 5, or 6 with seconds. Rewrite each
expression and check its next time in the UI.

## From TickerQ

From 10.5.0 (October 2026) TickerQ is source-available under a commercial agreement, not MIT or Apache-2.0: free
below US$5M of revenue, a subscription above, and no job runs without a certificate file. 10.3.0 is the last
MIT/Apache release.

| TickerQ | irisqo |
|---|---|
| `[TickerFunction("Name")]`, `TickerFunctionContext<T>` | an endpoint, `T` its body |
| `ITimeTickerManager.AddAsync(new TimeTickerEntity { Function, ExecutionTime, Request })` | `irisqo.EnqueueAsync(IrisqoJob.Post(url, body).At(…))` |
| `timeTickerManager.StageAsync(…)` in the EF Core transaction | `db.EnqueueIrisqoAsync(job)`: any isolation level, no lock shared with a scheduler |
| `[TickerFunction("Name", "0 6 * * *")]`, `ICronTickerManager`, `CronTickerEntity { Expression, TimeZoneId }` | `AddIrisqoSchedule(id, IrisqoJob.Post(url).Cron(…).TimeZone(…))` |
| `Retries` and `RetryIntervals` (a list of seconds) | `.Retry(…)`: a policy (`fixed`, `fibonacci`, `exponential`), a count, a delay; no list |
| `TimeoutSeconds` (10 min by default) | `.Timeout(…)` (3 s unless set) |
| `context.Id` as the idempotency key; `RetryCount`, `ScheduledFor` | an `IrisqoDelivery` parameter: `JobId`; `Attempt`, `ScheduledFor` |
| a child with `RunCondition.OnSuccess` | `.Callback(IrisqoCallback.Relay(url))`: the response of the parent is the request of the child |
| a child with `OnFailure`, `OnCancelled` | `.Callback(IrisqoCallback.Webhook(url) with { Types = [Failed, Cancelled] })` |
| parallel groups, `Group*` conditions, chains deeper than one step | none: an endpoint queues its next jobs in its own transaction (the outbox) |
| `SkipIfAlreadyRunning` | nothing to set: a schedule has one run at a time across the cluster, the next is made when it ends |
| `maxConcurrency` of a function: per node | a `FlowKey` with a declared concurrency and rate: for the whole cluster |
| `MissedExecutionAction`, `CatchUpMode` | none: missed runs are one late run |
| schedule policies (work hours, holidays) | none: the endpoint answers `2xx` without doing the work, or a cron rule says it |
| progress, cooperative cancellation of a running job | none: a cancel stops a waiting job only |
| `DeleteAsync(id)` | `irisqo.CancelAsync(id)` |
| the Dashboard | `/ui` |
| Node.js and Python workers over gRPC | any service with an HTTP endpoint |

What changes beyond the names:

- **The storage.** TickerQ's tables (schema `ticker`, about twenty) are in the service's EF model and its migrations;
  irisqo's schema has its own migrator and is not in the model. After the switch a migration of the service drops
  TickerQ's tables.
- **The claim.** TickerQ polls and claims each job with a conditional update in a Serializable transaction that
  first locks one row per namespace, so queueing and claiming on every node, and every `StageAsync`, wait on that
  row in turn. irisqo claims with `SKIP LOCKED` and no lock shared by all writers.
- **The worker.** The job runs in the service as a request, not on a TickerQ thread of the host: the same
  instances answer it, under the timeout of the request.

## From Coravel, a `BackgroundService`, a timer

`scheduler.Schedule<T>().DailyAt(3, 0)`, a `PeriodicTimer` loop or `IHostedService` with a timer become schedules
(step 6). Coravel's queue and a `Channel<T>` lose their work on a restart; as jobs (step 5) they survive it. The loop
and its hosted service are removed.

## The switch

1. Ship the endpoints (step 4); the old system still runs the work.
2. Queue new work to irisqo; the old system stops getting new jobs. For a recurring job, the same release declares
   it in irisqo and removes it from the old system (`RecurringJob.RemoveIfExists(id)`, `scheduler.DeleteJob(key)`,
   `cronTickerManager.DeleteAsync(id)`): during the rollout both may run it once, so it is idempotent (step 4).
3. Let the old queue drain: its waiting and retried jobs run out where they are.
4. Remove the old packages, their tables and their dashboard.

## For an agent

When moving a project, do the steps in order and keep these true; a review checks each:

- Every endpoint irisqo calls is under `RequireIrisqo()`, and no other endpoint is.
- Every job sets `Retry` and `Timeout` explicitly, and has a `Key` when it does a piece of work once.
- Every endpoint is idempotent, or saves under a unique key with `SaveChangesOnceAsync`; a test calls it twice.
- A job queued with a change of data is queued with `db.EnqueueIrisqoAsync` in that transaction, not over HTTP
  after the commit.
- The body is a record of ids and values, never an entity, a `DbContext` object or a delegate.
- A missing row answers `4xx`, not `5xx`: a retry would not find it either.
- Targets are built from the configured URL of the service, never `localhost`.
- The signing key and the API token come from configuration or secrets, never the code.
- Hangfire's 10 default retries, Quartz's misfire rules and TickerQ's 10 minute timeout are not carried over
  silently: each job states what it needs.
- Nothing of the old system is removed until its queue is empty.
