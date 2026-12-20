# Callbacks

A job can name a **callback**: a request (a `POST`, or a `PUT`) that irisqo makes when the job
reaches its outcome. The callback either reports the outcome to you (a signed JSON webhook,
[Standard Webhooks](https://github.com/standard-webhooks/standard-webhooks/blob/main/spec/standard-webhooks.md))
or relays the job's response to the next service as it is.

A callback is a job itself: it has its own retries, timeout, history, trace and page in the UI,
and it is linked to the job that made it (`parent_id`).

Event types are `irisqo.job.completed`, `irisqo.job.failed` and `irisqo.job.cancelled`. A batch has a callback of
its own, `irisqo.batch.finished`, with another body: [Batches](batches.md#callback).

## Modes

`callback.mode` names the format of the delivery.

| `mode` | Fires on | Body sent | Headers |
|---|---|---|---|
| `webhook` (default) | `completed`, `failed`, `cancelled` | JSON, as Standard Webhooks: `type`, `timestamp`, `data` | `webhook-*` |
| `relay` | `completed` by default; any of the types with `types` | the response of the job, byte for byte, on `completed`; no body on the others | `Irisqo-*` |

A job has at most one callback, and an outcome makes at most one callback job.

- **Want to know how it ended?** `webhook`.
- **Want the result to go on to the next service?** `relay`. A job that did not complete relays
  no body, only headers, and only when `types` asks for it.

The mode defines the payload: `relay` sends the response of the job as it is, `webhook` builds
its own JSON. Which outcomes make a callback is not the mode's: `types` chooses.

## Request

The callback is an object, `callback`, of the job. In `/to/` its fields are query parameters with
`_callback_`, as the job's own are with `_`.

| JSON (`callback.`) | `/to/` | Meaning | When absent |
|---|---|---|---|
| `url` | `_callback_url` | `http` or `https` URL; sets the callback | no callback |
| `mode` | `_callback_mode` | `webhook` or `relay` | `webhook` |
| `method` | `_callback_method` | `POST` or `PUT` | `POST` |
| `types` | `_callback_types` (comma separated) | the types that make a callback (see Types) | `webhook`: `irisqo.job.completed`, `irisqo.job.failed`, `irisqo.job.cancelled`; `relay`: `irisqo.job.completed` |
| `headers` | `Irisqo-Callback-*` headers | headers for the callback | none |
| `retry` (`policy`, `count`, `delay`, `max_delay`, as the `retry` of the job) | `_callback_retry` (`N\|kind\|S\|M`, as `_retry`) | retry policy | the default of a callback (see Delivery), not the job's |
| `timeout` | `_callback_timeout` | milliseconds, at least 1 | the default of a callback (see Delivery), not the job's |
| `flow_key` | `_callback_flow_key` | flow of the callback, as `flow_key` | none (not inherited) |
| `priority` | `_callback_priority` | an integer, as the job's `priority` | 0 (not inherited) |

- The method is `POST` unless `method` says `PUT`; any other method is refused.
- `callback` needs its `url`; without it the callback is refused.
- `retry` is an object like the `retry` of a job: `policy` is `fixed`, `fibonacci` or
  `exponential`, with `count`, `delay` and `max_delay`; a policy without its `policy` is
  refused. In the API it can be the text of `_retry` too (`"10|fixed|30"`), not in
  `enqueue_v1`. **`"none"` means no retries**
  (`_callback_retry=none` in `/to/`, the same as `{"policy": "fixed", "count": 0}`); it is not
  the same as leaving the policy out (or `null`), which takes the default of a callback.
- `flow_key` lets a receiver be protected like any target: a concurrency or rate
  limit on `https://ship.example` is a flow. It is not inherited: the job's flow limits the
  job's target, the callback goes elsewhere.
- A callback runs as soon as it is made; there is no callback `delay` or `at`.
- `types` takes the full types, one spelling everywhere (`completed` alone is refused);
  an unknown type is refused, and so is an empty list (no callback is no `url`).
- `headers` are kept like the forwarded headers of a job: the API and the UI show
  their names, and the values of the open ones only (`Content-Type`, `Accept`...); any other
  value reads `••••`.

### Headers of a callback

`callback.headers` must be headers that can be sent:

- a name is a header name (letters, digits and ``!#$%&'*+-.^_`|~``) and a value has no control
  characters;
- not the names of the target request that the client sets itself (`Host`, `Content-Length`,
  `Transfer-Encoding`, `Connection`, `Traceparent`, `Tracestate`), and not the names that irisqo
  sets itself: `Webhook-*` and `Irisqo-*`;
- the one exception is `Irisqo-Forward-<name>` with a `<name>` that may be forwarded (not one of
  the above): it is for the next irisqo of a [chain](#a-chain-through-irisqo), which forwards
  it to its target as `<name>`; its value is shown as `••••`, as any secret;
- names are case-insensitive and cannot repeat.

The API (`POST /api/v1/jobs`, `/to/`) refuses a request that breaks this with a 400,
`enqueue_v1` with an error. A job written to `jobs` by hand with such a header ends as it
would, and **no callback is made** for it (the log of the worker says which header).

### JSON (`POST /api/v1/jobs`)

```json
{
  "method": "POST", "url": "https://pay.example/charge",
  "retry": { "policy": "exponential", "count": 5, "delay": 2 },
  "key": "order-42",
  "callback": {
    "url": "https://me.example/hooks/irisqo",
    "headers": { "Authorization": "Bearer cb-secret" },
    "retry": { "policy": "fixed", "count": 10, "delay": 30 }
  }
}
```

### `/to/`

```
POST {{host}}/to/https://pay.example/charge?_retry=5|exponential|2&_key=order-42&_callback_url=https://me.example/hooks/irisqo&_callback_retry=10|fixed|30
Irisqo-Callback-Authorization: Bearer cb-secret
```

`Irisqo-Callback-*` headers go to the callback without the prefix, as `Irisqo-Forward-*` go to
the target.

### `enqueue_v1`

Takes the same `callback` object as the JSON request, with the same checks, except the
names of `callback.headers` (see above).

## Success

A job is **`completed`** when its last attempt got an HTTP response with a 2xx status, or when
its sink is `noop`. Anything else is a failure: a 3xx, 4xx or 5xx status, a timeout, a
connection error, a response body over `--max-response-size`, a blocked target. One rule for
every job, callbacks included.

irisqo does not follow redirects, so a 3xx response is a failure, and it is not worth another
attempt: it ends the job at once, as a 4xx other than 408, 425 and 429 does.

## `webhook`: Standard Webhooks

### Types

| `type` | When |
|---|---|
| `irisqo.job.completed` | the job completed |
| `irisqo.job.failed` | an attempt failed and no other one follows (no retries left, or the error is not worth one) |
| `irisqo.job.cancelled` | a user cancelled the job while it waited: for its first attempt or for the next one |

A type is a dot-separated name that always has the same payload; a receiver can route on the
prefix (`irisqo.job.*`).

**`callback.types`** says which types make a callback. The filter works when the outcome is
recorded: a type that is not listed makes no callback job, and nothing is written for it.
`relay` takes any of the types too: on a type that is not `irisqo.job.completed` it sends no
body, only the headers (see `relay`).

### Body

The body says what happened (`type`, `timestamp`), which job it happened to (`data.job`), and
how its last attempt ended (`data.result`). `result` has the `meta` of
`GET /api/v1/jobs/{id}/result`, not the headers and the body of the response: the receiver
reads them there, at `result.url` (when the job got a response).

```jsonc
// irisqo.job.completed
{
  "type": "irisqo.job.completed",
  "timestamp": "2026-11-13T10:00:03Z",    // ISO 8601: when the outcome was recorded
  "data": {
    "job": {
      "id": 42,                           // the job that made the callback
      "key": "order-42",                  // when the job has one
      "schedule_id": "01J…",              // when the job is a run of a schedule
      "method": "POST",
      "url": "https://pay.example/charge",
      "attempt": 2                        // the last attempt, from 0
    },
    "result": {
      "meta": {
        "result": "http", "status_code": 201, "version": "HTTP/1.1",
        "trace_id": "4bf92f3577b34da6a3ce929d0e0e4736", "span_id": "00f067aa0ba902b7"
      },
      "url": "https://irisqo.example/api/v1/jobs/42/result"   // with --public-url; else the path
    }
  }
}
```

```jsonc
// irisqo.job.failed: a 5xx after the last retry
{ "type": "irisqo.job.failed", "timestamp": "…",
  "data": { "job": { "id": 42, "attempt": 5, … },
            "result": { "meta": { "result": "http", "status_code": 503, … },
                        "url": "…/api/v1/jobs/42/result" } } }

// irisqo.job.failed: no response
{ "type": "irisqo.job.failed", "timestamp": "…",
  "data": { "job": { "id": 42, "attempt": 5, … },
            "result": { "meta": { "result": "timeout", … } } } }

// irisqo.job.failed: a 2xx response with a body over the limit
{ "type": "irisqo.job.failed", "timestamp": "…",
  "data": { "job": { "id": 42, "attempt": 0, … },
            "result": { "meta": { "result": "http", "status_code": 200,
                                  "error": "response too large: 300 bytes, the limit is 100", … },
                        "url": "…/api/v1/jobs/42/result" } } }

// irisqo.job.cancelled
{ "type": "irisqo.job.cancelled", "timestamp": "…",
  "data": { "job": { "id": 42, "attempt": 1, … },
            "result": { "meta": { "result": "cancelled" } } } }
```

| `type` | `data.result.meta.result` |
|---|---|
| `irisqo.job.completed` | `http` (2xx), `none` (a `noop` job) |
| `irisqo.job.failed` | `http` (not 2xx, or a body over the limit: `meta.error` says so), `timeout`, `error` (no response: connection, blocked target...; the text is in `meta.error`) |
| `irisqo.job.cancelled` | `cancelled` |

- The headers and the body of the response are at `data.result.url`, which is
  `GET /api/v1/jobs/{id}/result` of the job, while the job is kept (`--retention`,
  `--retention-failed`); a body over the limit is not kept (the status and the headers are). The
  link is there only when the job got a response (`meta.result` is `http`): a timeout, an error,
  a cancel or a `noop` job have nothing more to read, and no link.
- `data.result.url` is `--public-url` (`IRISQO_PUBLIC_URL`) and the path:
  `https://irisqo.example/api/v1/jobs/42/result`. Without the option it is the path alone,
  `/api/v1/jobs/42/result`, for the receiver to put after the address of irisqo it knows. The
  option is the address the receivers reach irisqo at, a path included behind a proxy
  (`https://example.com/irisqo`); irisqo cannot know it itself.
- The link is in the body, so it is signed. The receiver still sends its API token only to an
  address of irisqo it knows itself, not to any URL of a body: check the start of the link.
- `data.result.meta.trace_id` / `span_id` are the trace of the last attempt; a cancelled job
  has none.
- Fields of `data.job` that do not apply are left out (`key`, `schedule_id`, and `method`,
  `url` for a `noop` job). Fields are only ever added: ignore the ones you do not know.

### Headers

The headers are the ones of the standard, nothing else of irisqo's:

```
POST https://me.example/hooks/irisqo
Content-Type: application/json
webhook-id: cb_01jc3k8x2m9q5r7t4v6w8y0z1a   ← the key of the callback job; the same on every retry
webhook-timestamp: 1763028009             ← unix seconds, taken on every attempt
webhook-signature: v1,g0hM9SsE+OTPJTGt/tmIKtSyZlE3uFJELVlNIOLJ1OE=     ← see Signature
traceparent: …
Authorization: Bearer cb-secret           ← from callback.headers
```

- `webhook-id` is the key of the callback job, `cb_` and a new lowercase ULID, made when the
  callback is made: use it to drop duplicates. In `relay` the same key is `Irisqo-Job-Key`,
  but there it is not signed: a relay receiver drops duplicates by `Irisqo-Job-Id`.
  It is a key and not the id of the job: the id is a number inside one database, the same in
  another deployment of irisqo, and a receiver cannot tell the two apart by it. The standard
  asks that the id has no `.`, which `cb_` and a ULID have not.
- What `relay` says in `Irisqo-Parent-*` is in the body here: `data.job.id`, `data.job.key`.
- `webhook-timestamp` is the time of the delivery; `timestamp` in the body is the time of the
  outcome. They differ after a retry.
- No `Irisqo-*` header is sent in this mode.

## `relay`

On `completed` (the default), the response of the job goes on to the callback URL:

```
POST https://ship.example/orders
Content-Type: application/json           ← from the response
Irisqo-Job-Id: 44                         ← the callback job, as on every delivery
Irisqo-Job-Key: cb_01jc3k8x2m9q5r7t4v6w8y0z1a   ← its key: the value of webhook-id in a webhook
Irisqo-Attempt: 0
Irisqo-Parent-Id: 42
Irisqo-Parent-Key: order-42               ← when the job has a key
Irisqo-Parent-Status: 201                 ← the HTTP status, when the job got a response
Irisqo-Event-Type: irisqo.job.completed   ← the type: route on it without the body
Irisqo-Timestamp: 1763028009              ← unix seconds, taken on every attempt
Irisqo-Signature: v1,K5oZfzN95Z9UVu1…     ← over Irisqo-Job-Id; see Signature
traceparent: 00-4bf92f…-…-01              ← the trace of the job goes on
Authorization: Bearer for-ship            ← from callback.headers

{"order_id": 7, "amount": 990}            ← the body of the response, byte for byte
```

- **Headers taken from the response:** `Content-Type`, `Content-Encoding`, `Content-Language`
  only, the same body headers that `/to/` takes from a request. `Set-Cookie`, `Authorization`,
  `Location` and the rest stay with irisqo: they were meant for irisqo, not for the next
  service. To see all of them, use `webhook`.
- In `relay` `Irisqo-Job-Id`, `Irisqo-Job-Key` and `Irisqo-Attempt` are about the callback job
  itself (drop duplicates by `Irisqo-Job-Id`: it is signed, the key is not), and
  `Irisqo-Parent-*` about the job that made it, the `data.job` of a webhook. `Irisqo-Parent-Key` lets a receiver find its own record
  (`order-42`) without parsing the body.
- An empty response (204, `noop`) relays an empty body.
- A header of `callback.headers` wins over one taken from the response.
- The relayed request is the end: a callback has no callback of its own.

### `relay` of a job that did not complete

With `callback.types` that name `irisqo.job.failed` or `irisqo.job.cancelled`, `relay` sends
the headers and **no body**: there is no response to relay (a failed one is for `webhook`, which
gives it whole). Nothing is taken from the response either, so no `Content-Type`:

```
POST https://ship.example/orders/failed
Irisqo-Job-Id: 45
Irisqo-Job-Key: cb_01jc3k8x2m9r6s8u5w7x9z1b2c
Irisqo-Attempt: 0
Irisqo-Parent-Id: 42
Irisqo-Parent-Key: order-42
Irisqo-Parent-Status: 503                 ← only when the job got a response: not on timeout, error, cancelled
Irisqo-Event-Type: irisqo.job.failed
Irisqo-Timestamp: 1763028009
Irisqo-Signature: v1,…
```

`Irisqo-Event-Type` says which type it is, so a receiver routes on the header alone.

### A chain through irisqo

A callback has no callback, but a chain A → B → C needs none: relay the response of A to
irisqo itself, to `/to/` of the next step. The body of A becomes a new job to B, with its own
retries, timeout and callback:

```json
{
  "method": "POST", "url": "https://pay.example/charge",
  "callback": {
    "mode": "relay",
    "url": "https://irisqo.example/to/https://ship.example/orders?_retry=5|exponential|2&_callback_url=https://me.example/hooks/irisqo",
    "headers": {
      "Authorization": "Bearer <irisqo api token>",
      "Irisqo-Forward-Authorization": "Bearer for-ship"
    }
  }
}
```

- `Authorization` is for irisqo, `Irisqo-Forward-*` for B, as in any `/to/` request. The
  `Content-Type` of A's response reaches B as well.
- The job to B is a new job, not a callback: its `parent_id` is empty, and the link to A is
  the trace (`traceparent` goes on) and `Irisqo-Parent-Id` in the request to `/to/`.
- irisqo calls itself as a target: when its address is private, allow it with
  `--allow-targets`, or use its public address.

## Signature

Every delivery is signed, not only a callback: a job's own delivery and a `relay` with the
`Irisqo-*` names, a `webhook` with the names of the standard. The recipe is one; what differs
is the id that is signed.

| | `webhook` | any other delivery, `relay` included |
|---|---|---|
| id | `webhook-id`: the key of the callback job | `Irisqo-Job-Id` |
| time | `webhook-timestamp` | `Irisqo-Timestamp` |
| signature | `webhook-signature` | `Irisqo-Signature` |

- **Key.** `--signing-key` (`IRISQO_SIGNING_KEY`), as the standard writes a symmetric key:
  `whsec_` and the base64 of 24 to 64 random bytes (`openssl rand -base64 32`). The key is the
  server's, one for every delivery. The option takes several keys, comma separated, for rotation.
- **What is signed.** `{id}.{timestamp}.{body}`: the id and the time as they are in the
  headers of this delivery, the body as the bytes sent (not parsed and written again; empty
  when there is none). Not to be mixed up with the signing key above.
- **The id.** A webhook signs its `webhook-id`, as the standard asks: `cb_` and a ULID, with no
  `.` in it. Every other delivery signs `Irisqo-Job-Id`, a number: every job has one, while a
  `key` is optional and may hold a `.` (`Irisqo-Job-Key` is not signed). The id is the same on
  every attempt, so a receiver that drops repeats by it drops a replayed delivery too.
- **Not signed: the URL and the method.** A delivery taken on its way to one path of a
  receiver keeps its signature on another path. Drop repeats by `Irisqo-Job-Id` before
  routing, across every handler, not per handler.
- **How.** HMAC-SHA256 with the key (the bytes of the base64 part, without `whsec_`), the
  result in base64, written `v1,<base64>`.
- **Rotation.** With several keys the header holds one `v1,…` per key, separated by a space,
  the first key first. The receiver accepts the delivery when any of them matches.
- **`relay` in 0.4** was signed over `Irisqo-Job-Key`; now it is signed over `Irisqo-Job-Id`,
  as every delivery: a receiver written for 0.4 changes the id it checks.
- **Every attempt.** The time is taken when the attempt is sent, not when the job is made,
  in whole seconds, and the signature is made with it: two attempts in the same second (a
  retry without a delay) can have the same time and the same signature. The time is for
  freshness: a receiver refuses one too far from its own (five minutes, say). Repeats of a
  delivery are dropped by the id, which is the same on every attempt; keep the ids seen for at
  least as long. A repeat of the work (the same work queued again as a new job) has a new id:
  `Irisqo-Job-Key`, the service's own key, catches it; it is not signed.
- **The signature is not required, but without it this is not Standard Webhooks.** Without
  `--signing-key` the id and the time are sent, the signature header is not: the body and the
  headers have the form of the standard, and its libraries refuse such a webhook (they need
  `webhook-signature`). Check it by hand then, or with a secret header of the job
  (`Irisqo-Forward-*`, `callback.headers`). A worker outside development warns about it at
  start. In production a key is recommended.
- A `webhook` receiver checks it with any Standard Webhooks library. Any other receiver does
  the same by hand: the recipe above, with the `Irisqo-*` names:

```python
import base64, hashlib, hmac, time

def from_irisqo(headers, body: bytes, key: str) -> bool:
    """True when irisqo signed this delivery with `key` within five minutes."""
    job_id = headers.get("Irisqo-Job-Id")
    timestamp = headers.get("Irisqo-Timestamp")
    signatures = headers.get("Irisqo-Signature")
    if not job_id or not signatures or not timestamp:
        return False
    if not (timestamp.isascii() and timestamp.isdigit()):
        return False
    if abs(time.time() - int(timestamp)) > 300:
        return False
    secret = base64.b64decode(key.removeprefix("whsec_"))
    signed = f"{job_id}.{timestamp}.".encode() + body
    mac = base64.b64encode(hmac.new(secret, signed, hashlib.sha256).digest()).decode()
    # a rotation: one valid signature of the list is enough
    return any(hmac.compare_digest(f"v1,{mac}", s) for s in signatures.split(" "))
```

## Delivery

- **Made with the outcome.** A callback job is written in the same transaction that records
  the outcome of the job (`processed`) or its cancellation: a callback is neither lost nor
  doubled when an instance stops or a write is repeated. An attempt lost with a stopped
  instance records no outcome (the job is released and runs again), so it makes no callback;
  the attempt that ends the job does.
- **At least once.** A callback can arrive twice. Drop duplicates by the id that is signed:
  `webhook-id` in `webhook`, `Irisqo-Job-Id` in `relay`; both are the same on every retry.
  `webhook-id` is unique across deployments, a job id (`Irisqo-Job-Id`, `data.job.id`,
  `Irisqo-Parent-Id`) is not: two deployments of irisqo can give the same ids, so a receiver
  of several keeps their ids apart (by the signing key that matched, say). `Irisqo-Job-Key`
  is not signed: a replayed relay with another key still has a valid signature. The work a
  callback reports is found by the key of its job (`Irisqo-Parent-Key`, `data.job.key`),
  the service's own.
- **Its own retries.** A callback that fails is retried with its policy and ends `failed` like
  any job. It does not change the status of the job that made it.
- **Its own defaults.** A callback is retried hard and for long, as the standard asks, and not
  as the job is: without `callback.retry` and `callback.timeout` it takes the default of a
  callback, the same in every mode: `exponential`, 10 retries, delay 300 s, longest delay
  86400 s (about three days in all, with jitter), and a timeout of 30 s (capped by
  `--max-timeout`). A job without retries does not lose its callback to one failure of the
  receiver.
- **Targets.** Callback URLs pass the same target checks as jobs (`--allow-targets`).
- **Taken at once.** The body of a callback is built when the outcome is recorded and stored
  with the callback job: deleting the job that made it (retention) does not change it. The
  time and the signature are the exception: they are made when the delivery is sent.

Other cases:

- A repeated `key` returns the existing job and makes no callback.
- Every run of a schedule carries the callback of its declaration.
- A pending run cancelled by its schedule (a pause, or a changed declaration) makes no callback; the history of the
  run says why. Only a user's cancel makes a `cancelled` callback.
- A manual retry of a finished job (cancelled ones included) runs a new attempt, and its
  outcome makes a new callback; `data.job.attempt` tells them apart.
- A callback job can be cancelled or retried by hand like any job.

## History

- **The job** gets no row for its callback: the row of the outcome (`completed`, `failed`,
  `cancelled`) is there already, and a retry has its own `retried` row.
- **The callback job** starts with `enqueued`, with the message `callback of #42`, and goes on
  like any job.

## API and UI

### API

- A job shows `parent_id` in `GET /api/v1/jobs/{id}`: the job it derives from. Only callbacks have one today.
- `GET /api/v1/jobs?parent_id=42` lists the children of a job, its callbacks today, oldest first, as
  `GET /api/v1/jobs/{id}` gives them. It comes in pages: `limit` (100 by default, 1000 at
  most) and `after`, the id of the last job of the previous page. A page with fewer jobs than
  `limit` is the last one.
- OpenAPI: the `callback_*` fields of the job request; the body of a `webhook` is the
  `CallbackWebhook` schema, of a batch `BatchWebhook`, for receivers in the SDKs.
- [`webhook.yaml`](webhook.yaml): the endpoint of a receiver (OpenAPI 3.1), its headers and its
  body, for a server generator (`openapi-generator`, `oapi-codegen`...): put the path of your
  `callback.url` in place of `/irisqo-webhook`. A test keeps it up to date
  (`UPDATE_SPEC=1 cargo test` writes it). [`webhook-3.0.yaml`](webhook-3.0.yaml) is the same in
  OpenAPI 3.0, for the generators that do not read 3.1 (NSwag): the kinds of `result` are one
  object there, `result` an enum and the fields of each kind optional.

### Job list

The **Source** column and filter show where a job comes from. A run of a schedule and a callback
are the same kind of link, and a job is never both (a callback has no `schedule_id`), so one
column holds either:

| The job is | Source shows |
|---|---|
| a run of a schedule | the schedule id, short (`01J…`), the whole id in its title |
| a callback | `↳ #42`, a link to the job that made it; title `callback of #42` |
| the callback of a batch | `↳ batch 7`, a link to the batch |
| neither | nothing |

The **Source** filter: `Any`, `Schedule runs`, `Callbacks`, `Direct` (neither). `Direct` hides
the callbacks.

### Job page

- A callback: `Callback of #42`, a link, and its mode (`a deleted job` when the job that made it
  is gone).
- A job with a callback: the callback's URL, mode, retry and timeout (`callback.headers` as
  the job's own headers: names, and the values of the open ones), and its callback jobs with
  their status.

## Security

- **Signed deliveries.** The receiver checks the signature (see Signature) and needs no secret
  in the job. Without a signing key, a receiver can check a secret header that the job brings in
  `callback.headers` / `Irisqo-Callback-*`.
- `relay` sends the response body and its three body headers, plus `callback.headers` and the
  `Irisqo-*` delivery headers; no other header of the response leaves irisqo.
- `webhook` sends the `meta` of the result, no header or body of the response: a receiver that
  needs them reads `data.result.url` with a token of the API, after it checks that the link
  starts with the address of irisqo it knows.
- `webhook` sends the URL of the job whole, its query included (`data.job.url`): a secret in
  the query of a target (`?api_key=…`) reaches the receiver. Put secrets of a target in its
  headers, which are not sent.
- The values of `callback.headers` are never given back by the API or the UI, except the open
  ones; they are not written to the log.

## Limits

- A response body over `--max-response-size` (`IRISQO_MAX_RESPONSE_SIZE`, 64 KiB by default)
  fails the job and no body is kept (see Success), so a body that `relay` sends always fits.
  A `webhook` carries no body of the response and stays small, as the standard advises.
