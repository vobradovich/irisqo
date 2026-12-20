# Flow control v1

How irisqo limits how many jobs of one key run at once and how fast they start. Tables and SQL:
[`sql.md`](sql.md); job fields: [`json-v1.md`](json-v1.md).

> **Beta.** Flow control is new: its design and logic may change in a later release.

## Flows

A **flow** is a key on a job, `flow_key`. It limits concurrency and start rate; it **promises no order**.

- A `flow_key` is 1-128 characters `a-z 0-9 . _ : -`, the first a letter or a digit (`payments`,
  `host:api.example.com`, `order-42`). A job without one has no flow.
- A **declared** flow has a row in `flows`:

  | field | meaning | default |
  |---|---|---|
  | `concurrency` | jobs of the flow running at once, 1-100000 | 1 |
  | `rate` | starts per `rate_period`, 1-1000000 | no limit |
  | `rate_period` | whole seconds, 1-31536000 | 1 |
  | `paused` | the flow promotes nothing; set by `…/pause` and `…/resume` | false |

- An **undeclared** flow is any other name: concurrency 1, no rate, never paused (one job per key at a time).

The class of a name is read at each promotion, not stored on the job.

## API

| request | what it does |
|---|---|
| `PUT /api/v1/flows/{id}` | declares a flow or replaces its limits; the pause and the spent part of the rate stay |
| `GET /api/v1/flows/{id}` | one declared flow |
| `GET /api/v1/flows` | a page of declared flows by name, with `waiting`, `processing` and `rate_left` |
| `DELETE /api/v1/flows/{id}` | removes the declaration; the name becomes undeclared |
| `POST /api/v1/flows/{id}/pause`, `…/resume` | stops or resumes the promotion of a declared flow |
| `GET /api/v1/undeclared-flows` | a page of the names that waiting or running jobs use without a declaration |

A job gets its flow from `flow_key` (`POST /api/v1/jobs`, `/to/?_flow_key=`, `enqueue_v1`, a callback). The UI Flows
page shows the waiting and processing jobs of each flow, the rate (`10 per 1 min · 6 left`) and the next free start.

## Where a job waits

`scheduled -> waiting -> enqueued -> claimed -> processed`; `flow_key` and `priority` go along.

- `scheduled`: not due yet (`delay`, `at`, runs of a schedule, retries with a delay).
- `waiting`: due, a job of a flow without a free place.
- `enqueued`: due and has its place; a job without a flow comes here directly.
- `claimed`: running.

A flow has `concurrency` places (1 if undeclared); a job of the flow in `enqueued` or `claimed` holds one. The claim
checks no limit. It takes the jobs with a flow and without one as two classes of `enqueued`, each by `priority DESC`,
`attempt`, `id`: a coin (50/50) picks the class that goes first, the other fills the rest of the batch. A backlog of one
class does not hold the other. Flow control is the **promotion** `waiting -> enqueued`: the head of a flow (`priority DESC`, `attempt`,
`id`) moves while the flow has a free place.

## Promotion

`promote_flows_v1(keys)` takes `pg_try_advisory_xact_lock` of each flow, skips a flow locked by another promotion,
counts the free places and moves that many jobs. `promote_flow_v1(key)` does it for one flow whose lock the caller
holds. Free places: `least(concurrency - (claimed + enqueued), remaining)` (`remaining`: the rate, below); a paused flow
has none. A transaction moves at most 1000 jobs (`PROMOTE_MAX`), whatever the concurrency: the promoter repeats a batch
that hit it, the scheduler's pass and a change of a flow leave the rest to the next pass.

Three callers promote:

- **The promoter**, on notify: a task of every process with the `worker`, `api` or `ui` role. The worker's completer
  hands it the flows of the jobs that ended or were retried and of their callbacks, the API and the UI the flow of a
  new job, a cancel and a retry. Neither waits: the keys collect in the process, and the promoter moves them 100 flows
  per call, up to 10 calls per pass, then wakes the workers of its process. A flow skipped on a lock is tried again
  50 ms later, before any new key: the holder may have counted before the place was freed. Keys do not cross processes.
- **The scheduler**, on its timer: each tick after the reaper and `enqueue_due` (up to `poll_interval`, so a stream of
  due jobs does not hold it back), `promote_sweep_v1`, repeated while a pass moves jobs, up to `poll_interval`. It
  catches what no key was handed for: jobs of `enqueue_v1`, a run a schedule takes back, raised limits, a refilled
  rate, keys a process lost (an error, a stop).
- **The flows API**, in its own transaction: a declaration, a resume and a deletion promote under the new settings.

A pass of the scheduler looks at up to 100 flows: by chance (`p_declared_share`, 50 %) the declared ones first,
otherwise the undeclared ones; the other class gets the rest.

- **Declared**: not paused, a free start by the rate, a waiting job, a free place; the least loaded first
  (`(claimed + enqueued) / concurrency`, ties by chance).
- **Undeclared**: the names of `waiting` are walked over `ix_waiting_flow` from a cursor kept per instance
  (`instances.flow_cursor`), 4 names per place and 256 at least; a name is kept without a row in `flows` and without
  a job in `claimed` or `enqueued`.

A promotion is final for the attempt: its place and its rate are spent, and a change of the flow applies to the next
promotions only. A lowered `concurrency` or a deletion (1 place) lets the promoted jobs run and promotes again once
`claimed + enqueued` is below the new limit; a new rate applies to the next promotion. A **pause** promotes nothing
more: the jobs already promoted stay claimable and start when the claim reaches them in `enqueued`. A **resume**
promotes at once.

## Rate (GCRA)

The rate is a bucket kept in one timestamp, `next_at`: the time by which the starts so far are paid off.

- One start costs `T = rate_period / rate`.
- The debt is `D = max(next_at - now(), 0)`; `NULL` is no debt.
- Free starts now: `remaining = floor((rate_period - D) × rate / rate_period)`.
- A promotion of `n` jobs sets `next_at = greatest(next_at, now()) + n × T`.

After an idle period a flow promotes up to `rate` jobs at once, then one every `T`; within one period at most about
`2 × rate`. A new declaration keeps the spent share: `next_at = now() + D × new_period / old_period` (`NULL` without a
rate). `flow_rate_left_v1(rate, rate_period, next_at)` computes `remaining` for the promotion and for the flow list.

The rate limits the promotion, not the start: a promoted job starts after the older jobs of `enqueued`. With rate 10
per second and `concurrency` 5, 5 jobs are promoted first, then one per freed place. A burst of starts is at most
`concurrency`.

## Priority

`priority` orders the jobs of a flow for the promotion, then the jobs of each class of `enqueued` for the claim; equal
ones go by `attempt`, then `id`. It does not rank flows, nor a job with a flow against one without. A steady stream of
jobs with a higher priority delays the lower ones of its class without a bound, and a promoted job of a flow holds its
place meanwhile: a more urgent job of the same flow waits behind it.

## Release and retry

- A retry without a delay, a release (`unlock`), an ended lease: `claimed -> enqueued` (a job of a flow:
  `-> waiting`), `attempt + 1`.
- A stop of the instance (`kill`): the same, with the same attempt.
- A retry with a delay: `claimed -> scheduled`; when due, `waiting` or `enqueued`.

Each of them frees the place of the job's flow.

## Guarantees

- A declared flow promotes at most what its rate allows and runs at most `concurrency` jobs; after the limit is
  lowered, the jobs promoted before still run.
- An undeclared flow runs at most one job.
- A paused flow promotes nothing. The jobs it promoted before stay claimable, the running ones finish.
- After a declaration is removed while several jobs of the flow are promoted or run, the name promotes no job until
  they all end.
- No order within a flow beyond its priority.
- A freed place goes to the next job when the promoter of the process runs (about a millisecond; 50 ms more when
  another promotion holds the flow). A job written by SQL, a run a schedule takes back and a place freed while the
  process stops wait for the scheduler's pass (1 s by default).
- A job holds its place from its promotion, also in `enqueued` and in the instance's channel.
- The limits count the deliveries irisqo waits for, not the work at the target. A timeout frees the place; a target
  that goes on after the connection is closed (an overloaded listener or a proxy that already took the request, a
  handler that does not stop on a disconnect) may then run one more job of the flow for each timeout. A lease that
  ended frees the place too (the database or the instance out of reach for 30 s): the delivery of the instance that
  lost it may still run while the next job of the flow starts.

## Observability

- `irisqo.job.queue.duration{job.flow}` (histogram, s): from `enqueued.at` to the claim, by class `none`, `declared`,
  `undeclared`. A job of a flow counts from its promotion: the time in `waiting` is not in it. No metric is labelled by
  flow name.
- Stats: `waiting` and `enqueued` count their tables. `lag_seconds` is the age of the oldest row of `enqueued` or due
  row of `scheduled`; `waiting` is left out.
- Gauges: `irisqo.queue.depth{job.state=waiting|enqueued}`, `irisqo.queue.lag`, and `irisqo.queue.wait{flow.paused}`: the
  age of the oldest row of `waiting`, the paused flows apart.
- The Flows page and `GET /api/v1/flows` show waiting and processing jobs per flow and `rate_left`.
