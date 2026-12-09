# A .NET service on irisqo

A small ASP.NET Core service (EF Core, Npgsql) whose background work runs on irisqo. Every activity is an
ordinary HTTP endpoint of the service, declared where the others are; irisqo is the infrastructure that calls it
later, again on failure, at least once. A job is the URL of the endpoint and its body.

```bash
docker compose up -d --build     # postgres, migrate, irisqo, shop
curl -i -X POST localhost:8080/orders -H 'content-type: application/json' -d '{"item": "book"}'
curl localhost:8080/orders       # confirmed in a moment; its receipt follows
open http://localhost:8102/ui    # the queue
docker compose down -v
```

Tests start Postgres and irisqo in containers and the shop in the test process
(`docker build -t irisqo:dev .` at the root of the repository first, or `IRISQO_IMAGE`; the image must sign
deliveries):

```bash
dotnet test     # TUnit on Microsoft.Testing.Platform (global.json); package versions: Directory.Packages.props
```

To move a service of your own to irisqo, from Hangfire, Quartz.NET, TickerQ or a `BackgroundService` too:
[ADOPTING.md](ADOPTING.md), steps with a check each, for a person or a coding agent.

The build treats warnings as errors (`Directory.Build.props`, `.editorconfig`): an unused `using` or a broken XML comment fails it.

## The endpoints irisqo calls

They are in `Shop/Program.cs`, each declared by hand:

| Endpoint | Called by | A repeat |
|---|---|---|
| `POST /activities/order-confirm` | a job queued with the order, in its transaction | harmless: confirming twice is confirming once |
| `POST /activities/order-receipt` | a `relay`: the response of `order-confirm` is its request | dropped by the key of receipts, the order |
| `POST /activities/order-reminder` | a job queued over HTTP for a specific time | keeps the latest planned time |
| `POST /activities/daily-report` | the schedule `daily-report`, `0 6 * * *` in Europe/Berlin | dropped by the key of reports, the job of the run |
| `POST /webhooks/irisqo` | a `webhook`: the outcome of a reminder that did not go out (failed, cancelled) | dropped by the key of events, `webhook-id` |

Only irisqo may call them, by the usual ASP.NET Core authentication:

```csharp
builder.Services.AddAuthentication().AddIrisqo(irisqoConfig);   // the scheme Irisqo
builder.Services.AddAuthorization();
…
app.UseAuthentication();
app.UseAuthorization();
var activities = app.MapGroup("/activities").RequireIrisqo();   // an authorization policy
```

The signature is the scheme `Irisqo`: it is checked over the bytes as sent
([docs/callbacks.md](../../docs/callbacks.md#signature)), from the `Irisqo-*` headers of a job and a `relay`, the
`webhook-*` ones of a webhook; the time may be five minutes off; any key of `Irisqo:SigningKeys` may match (a
rotation). Unsigned: `401`. The service refuses to start without a key unless `Irisqo:AllowUnsigned`.

An endpoint of a job takes the delivery as a parameter:

```csharp
activities.MapPost("/daily-report", async (IrisqoDelivery delivery, ShopDb db, CancellationToken ct) => …);
```

`delivery.JobId` is signed and the same on every attempt. `Attempt`, `Key`, `ScheduleId` and `ScheduledFor` (the time
of a schedule run by its rule: a 6:00 run late after downtime still says 6:00) come from headers the signature does
not cover: for logs and decisions, not for trust. A webhook binds no `IrisqoDelivery` (a `400`): its id is
`user.IrisqoDeliveryId()`, the `webhook-id`, and its job is in the body.

### Repeats

Delivery is at least once: a lost answer, a timeout or a crash delivers the job again. An endpoint that is idempotent by
itself needs nothing (`order-confirm` sets a status). Other endpoints write under a unique
key and save with `db.SaveChangesOnceAsync(key)`, the name of that constraint: a repeat breaks the key, its changes are
dropped (and logged) and it answers as the first did. Another constraint broken is a failure: a 500, retried. A repeat
that comes while the first saves waits on the key, then finds it taken. The key is in the data:

- **a key of the work**, when there is one: a receipt per order;
- **the id of the delivery** otherwise (`delivery.JobId`): a report per run of the schedule. A new run, Run
  Now or a Clone of the job is a new job with a new id, so a new report; Retry of a done job keeps its id, and is
  dropped as a repeat.

Not `Irisqo-Job-Key`: the signature does not cover it. A webhook is the exception, its key is `webhook-id`, signed.

The shop puts the same planned time in `.At(at)` and the signed body of `order-reminder`. A single conditional
update sets `Order.RemindedAt` only if it is empty or earlier. Concurrent deliveries and late retries keep the
latest planned time, even if the worker runs late. A body without `at` is a `400`.

One `SaveChanges` is one transaction, so the service needs no transaction of its own around the endpoint, and its
context may retry (`EnableRetryOnFailure`): a save retried after a commit whose answer was lost finds its key taken.
The work and its key are written together; a call to another service is not, so pass it the key to repeat on.

The endpoint itself is plain: it binds its body, uses the scoped `ShopDb` and returns its answer. The answer is what
irisqo reads:

| Answer | irisqo |
|---|---|
| `2xx` (the body is the result: a `relay` sends it on) | done |
| `5xx`, `408`, `425`, `429`, no answer within the `timeout` of the job | retries, by the `retry` of the job |
| any other `4xx`: `422` for an order that does not exist, `400` for a body that does not bind, `401` not signed, `404` no such endpoint | fails at once |

## Queueing

```csharp
var shop = new ShopUrl(builder.Configuration["Shop:Url"]
    ?? throw new InvalidOperationException("Shop:Url is required."));

var job = IrisqoJob.Post(shop.For("/activities/order-confirm"), new OrderRef(order.Id))
    .Key($"order-{order.Id}-confirm")
    .Retry(IrisqoRetry.Exponential(10, 15, 3600))
    .Timeout(TimeSpan.FromSeconds(30))
    .Callback(IrisqoCallback.Relay(shop.For("/activities/order-receipt")));
await db.EnqueueIrisqoAsync(job);   // in the transaction of the order: a rollback takes the job with it
await irisqo.EnqueueAsync(job);        // or over HTTP, outside any transaction
```

`IrisqoJob.Post` returns an `IrisqoJob`. Each chained method returns a new record, so you can reuse a template.
Keep the return value when calling a method separately, for example `job = job.Key("order-42")`. The same
applies to schedules.

Every job here has a key (`.Key(…)`, the work it does once). A repeated key returns the job there is, so a call to irisqo
repeated after a lost answer does not queue the work twice. The key names the work: a new order has a new one, and so
does every request for a reminder, so two requests are two reminders.

`IrisqoClient` has the standard resilience handler (`Microsoft.Extensions.Http.Resilience`): a call is bounded (5 s an
attempt, 15 s in all) and repeated on a transient failure when it is safe to send twice: `GET`, `PUT`, `DELETE` and the
`POST` of a job with a key (without one, a repeat would make a second job). A cancel is not repeated: its second answer, `409`, would hide the first.

Nothing is implied: irisqo retries no job unless it says so (a callback has a retry of its own by default), waits 3 s for an answer unless `Timeout` says
otherwise (at most `--max-timeout`, 300 s), and `Shop:Url` is the address irisqo reaches the service at, never localhost
(`IRISQO_ALLOW_TARGETS` for a private one).

A schedule is a job with a rule, declared at start by its id:

```csharp
builder.Services.AddIrisqoSchedule("daily-report",
    IrisqoJob.Post(shop.For("/activities/daily-report"))
        .Retry(IrisqoRetry.Exponential(5, 60))
        .Cron("0 6 * * *").TimeZone("Europe/Berlin"));
```

The job comes first, then the rule: `.Cron("…")` or `.Interval(TimeSpan.FromHours(2))`, with `.TimeZone(…)` and
`.Until(…)`. A schedule takes no `.Key(…)`: its id is the key. The shop reads `Shop:Url` once at startup and uses it for
the schedule and the endpoints. For a rule that depends on services, `AddIrisqoSchedule` also accepts a factory
that runs at startup. An empty cron or zone, or a factory that throws, stops the start.
The id stays in the code: a new id is a second schedule. It calls `DeclareScheduleAsync(id, schedule)` at every start. An unchanged
declaration changes nothing: the waiting run, its time and a pause stay, so a deploy does not move an interval. A changed
one (the rule, the zone, `until` or the job) replaces the waiting run, or keeps the pause of a paused schedule
([docs/json-v1.md](../../docs/json-v1.md#declaring-a-schedule-again)).

## What is where

`Shop/Irisqo` is what a product would ship as three packages, here three folders of one project. None knows the shop;
`EntityFrameworkCore` uses the job of `Client`:

| Folder (namespace) | What | Needs |
|---|---|---|
| `Client` (`Irisqo.Client`) | `IrisqoJob` (the job, its extension methods, retry and callback, [docs/json-v1.md](../../docs/json-v1.md)), `IrisqoSchedule`, `IrisqoClient` (enqueue, read a job, declare and delete a schedule, cancel, the raw result as a stream), `AddIrisqoClient` with its resilience handler, `AddIrisqoSchedule` | `Microsoft.Extensions.Http.Resilience` |
| `AspNetCore` (`Irisqo.AspNetCore`) | the scheme `Irisqo` (`AddIrisqo`, `RequireIrisqo`, `IrisqoDeliveryId`), `IrisqoDelivery`, the signature recipe | ASP.NET Core |
| `EntityFrameworkCore` (`Irisqo.EntityFrameworkCore`) | the outbox `db.EnqueueIrisqoAsync(job)` (`irisqo.enqueue_v1` in the current transaction of the `DbContext`), `SaveChangesOnceAsync` for repeats | `Client`, EF Core with Npgsql |

The rest is the shop: `Shop/Program.cs` (the endpoints and the registrations), `Shop/Shop.cs` (the model and `ShopDb`).

`Client` and `AspNetCore` read one configuration section:

```jsonc
"Irisqo": {
  "BaseUrl": "http://irisqo:8102",   // Client
  "ApiToken": "…",                   // Client: --api-token
  "SigningKeys": ["whsec_…"],        // AspNetCore: --signing-key, several for a rotation
  "AllowUnsigned": false             // AspNetCore: development only
}
```

### In another service

Copy the folders you need into the project, under any name; the namespaces stay `Irisqo.*`:

- **Only queue jobs and declare schedules:** `Client`. `services.AddIrisqoClient(section)`, then `IrisqoClient` from DI.
- **Also take deliveries:** `AspNetCore`. `AddAuthentication().AddIrisqo(section)` and `AddAuthorization()`;
  `RequireIrisqo()` on the endpoints irisqo calls.
- **With EF Core and Postgres:** `EntityFrameworkCore`. `db.EnqueueIrisqoAsync` for the outbox, which needs the
  schema of irisqo in the same database; `SaveChangesOnceAsync` and a unique key for an endpoint that is not idempotent.

[`POST /orders`](Shop/Program.cs) uses `ExecuteInTransactionAsync` with `EnableRetryOnFailure`. Each attempt
writes the order and its job in one transaction. If the connection drops during commit, `verifySucceeded` looks
up the generated order id in Postgres. If the order exists, the shop returns the original order and job ids.
Otherwise EF Core retries the transaction with a clean change tracker.

This covers database retries within one request. A separate `POST /orders` creates another order, even for
the same item. To deduplicate client retries, persist a unique request id supplied by the caller.

With another database, `SaveChangesOnceAsync` reads its unique violation instead of the one of Postgres (`23505`).

The client is written by hand, as records: it uses a few calls of the API. A generated one covers all of them.

## A generated client

Generate from [docs/openapi-3.0.yaml](../../docs/openapi-3.0.yaml) (OpenAPI 3.0.3), not `docs/openapi.yaml` (3.1):
NSwag and Refitter do not read 3.1, and Kiota stops on its unions. Both files are written by `UPDATE_SPEC=1 cargo test`
from the same description. The receiver of webhooks has its own: [docs/webhook-3.0.yaml](../../docs/webhook-3.0.yaml)
(`CallbackWebhook`).

The 3.0 file is stricter than the API:

- `retry` is only the object (the API also takes the text `5|exponential|2`); `at` and `until` are only a time (the API
  also takes unix seconds).
- A union tagged by a field is one class with the tag as an enum: `JobRetry.Policy`, `JobMeta.Sink`
  (`url` and `method` are there for `http`), `JobResultMeta.Result` (`status_code` and `version` for `http`, `error` for
  `error`). The fields of one kind are optional in the class: `delay` is required by the API for `fibonacci` and
  `exponential` (`400` without it), optional only for `fixed`.
- The limits are in the schema: `timeout` 1 to 999999999 ms (capped by `--max-timeout`), `delay` up to 999999999 s,
  `interval` at least 1, `retry.count` up to 9999, retry delays up to 604800 s.

Tried and building with no errors on .NET 11:

```bash
# NSwag 14.8: one client class, no dependency
dotnet tool install NSwag.ConsoleCore
dotnet nswag openapi2csclient /input:docs/openapi-3.0.yaml /output:Irisqo.cs /namespace:Irisqo.Api \
  /JsonLibrary:SystemTextJson /JsonLibraryVersion:9.0 /GenerateNullableReferenceTypes:true \
  /GenerateOptionalPropertiesAsNullable:true /ClassName:IrisqoApi /OperationGenerationMode:SingleClientFromOperationId

# Refitter 2.4.5: a Refit interface (package Refit), settings in a .refitter file (below)
dotnet tool install refitter
dotnet refitter --settings-file irisqo.refitter

# Kiota 1.39: request builders (package Microsoft.Kiota.Bundle); DOTNET_ROLL_FORWARD=Major on a newer .NET than its own
dotnet tool install Microsoft.OpenApi.Kiota
dotnet kiota generate -l csharp -d docs/openapi-3.0.yaml -o Irisqo -n Irisqo.Api -c IrisqoApi
```

```json
{
  "openApiPath": "docs/openapi-3.0.yaml",
  "namespace": "Irisqo.Api",
  "outputFilename": "Irisqo.cs",
  "naming": { "useOpenApiTitle": false, "interfaceName": "IrisqoApi" },
  "useCancellationTokens": true,
  "optionalParameters": true,
  "operationNameGenerator": "SingleClientFromOperationId",
  "skipDefaultAdditionalProperties": true,
  "codeGeneratorSettings": {
    "generateNullableReferenceTypes": true,
    "generateOptionalPropertiesAsNullable": true,
    "jsonLibraryVersion": 9.0
  }
}
```

What to know about the generated code:

- **The JSON library version 9.0 or later** (`/JsonLibraryVersion:9.0`, `"jsonLibraryVersion": 9.0`). Below it NSwag and
  Refitter mark an enum value with `[EnumMember]`, which `System.Text.Json` ignores: it writes `"Exponential"` (refused)
  and cannot read the webhook type `irisqo.job.completed`. Refit's default camelCase hides it for one-word values only.
  From 9.0 they emit `[JsonStringEnumMemberName]` and every value reads and writes as the API has it. On .NET 8:
  the package `System.Text.Json` 9.x.
- **A list of enums in NSwag** (`callback.types`) has no converter and is sent as numbers (`[1]`, refused). Add one in
  the partial class: `static partial void UpdateJsonSerializerSettings(JsonSerializerOptions settings) =>
  settings.Converters.Add(new JsonStringEnumConverter<CallbackType>());`. Refit has one by default.
- **Optional properties nullable** (`GenerateOptionalPropertiesAsNullable`): without it `At` is a `DateTimeOffset`,
  and an absent time is sent as `0001-01-01`.
- **Absent fields are sent as `null`** (`"callback": null`, `"at": null`): the API takes `null` as absent.
  `irisqo.enqueue_v1` does too, but it refuses fields it does not know even when `null`, and `JobRequest` always has
  `cron`, `interval`, `tz` and `until` (schedules are declared over HTTP only). `db.EnqueueIrisqoAsync` takes an
  `IrisqoJob`; a generated `JobRequest` goes to the function itself, serialized with
  `DefaultIgnoreCondition = JsonIgnoreCondition.WhenWritingNull`:
  `db.Database.SqlQuery<long>($"SELECT irisqo.enqueue_v1({json}::jsonb) AS \"Value\"")`.
- **`body`** is `object` in NSwag and Refitter, serialized with the options of the client, not of the endpoint that
  reads it. In Kiota it is an `UntypedNode` (`UntypedObject`, `UntypedString`, …).
- **Errors** are `application/problem+json` with `errors` per field: NSwag throws `ApiException<Problem>` where the
  operation describes one and a plain `ApiException` elsewhere (`404` and `409` of a cancel), so catch `ApiException`
  and read `StatusCode`; Refit throws an `ApiException` with `GetContentAsAsync<Problem>()`.
- **Ids are `long`** (`int64`).

What stays by hand over a generated client, as `Shop/Irisqo` does it:

- the extension methods on a job: `TimeSpan` for `delay` (seconds) and `timeout` (milliseconds), `delay` and `at` not together,
  `IrisqoRetry.Exponential(…)` with its `delay`;
- what the resilience handler may repeat: the `POST` of a job only with a key (`IsRepeatable`); a generated client does
  not know it;
- a cancel as `bool`: `409` (running or done) and `404` are answers, not errors;
- the raw result (`GET /api/v1/jobs/{id}/result/raw`): NSwag throws on `204` and on a stored failure of the target
  (`500`), Refit reads the body as JSON, Kiota drops it. `GetResultRawAsync` keeps the stream and tells the answer of
  the target from an error of irisqo by `irisqo-attempt`;
- a schedule: `PutSchedule(id, job)` takes `cron`, `interval`, `tz` and `until` in the job;
- the receiver: the signature and the repeats are not in the description.

## What a real service changes

- The tables are made by SQL at start (`ShopDb.Schema`): use EF migrations.
- Deploy an endpoint before anything queues jobs for it: an older replica answers `404`, and that fails the job.
- Set `--api-token` and `Irisqo:ApiToken` when the API is not on a private port.
