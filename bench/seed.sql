-- Fills an empty irisqo schema with n jobs of the last 6 days (retention deletes after 7).
-- For a database made for it (seed.sh, run.sh): the ids start from 1 and the sequences are set.
-- live=1 (default): 3 % of the jobs are scheduled, waiting, enqueued or claimed, the rest finished.
-- live=0: all finished, no flows or schedules: the history behind a benchmark.
\set ON_ERROR_STOP on
\if :{?live} \else \set live 1 \endif
\if :{?schema} \else \set schema irisqo \endif
SET search_path = :"schema";
SET synchronous_commit = off;
SET work_mem = '256MB';
SELECT is_called OR EXISTS (SELECT 1 FROM jobs) OR EXISTS (SELECT 1 FROM flows)
    OR EXISTS (SELECT 1 FROM schedules) OR EXISTS (SELECT 1 FROM instances) AS used FROM jobs_id_seq \gset
\if :used
    \echo 'the schema was used already: seed.sql fills a new one only'
    SELECT 1 / 0;
\endif
-- the schema of a release before 0.6.0 has no batches, before 0.5.0 no statistics either: enough for live=0
SELECT to_regclass('batches') IS NOT NULL AS has_batches, to_regclass('stats') IS NOT NULL AS has_stats \gset
SELECT :live = 1 AND NOT :'has_batches'::boolean AS too_old \gset
\if :too_old
    \echo 'live=1 needs the schema of irisqo 0.6.0 or later'
    SELECT 1 / 0;
\endif
\set new_columns ''
\set new_values ''
\if :has_batches
    \set new_columns ', batch_id, scheduled_at'
    \set new_values ', s.batch_id, CASE WHEN s.schedule_id IS NOT NULL THEN s.at END'
\endif
\set started_column ''
\set started_value ''
\if :has_stats
    \set started_column ', started_at'
    \set started_value ', CASE WHEN status <> ''cancelled'' THEN at END'
\endif
SELECT setseed(0.42);
BEGIN;

-- One row a job. The jobs with id > :done are live, the last 5 are the next runs of the schedules.
SELECT CASE WHEN :live = 1 THEN (:n * 0.97)::bigint ELSE :n END AS done \gset

CREATE TEMP TABLE src ON COMMIT DROP AS
SELECT b.*,
    CASE status WHEN 'failed' THEN 3 WHEN 'cancelled' THEN 0
        WHEN 'live' THEN (state = 'scheduled' AND r2 < 0.2)::int
        ELSE CASE WHEN r2 < 0.01 THEN 2 WHEN r2 < 0.06 THEN 1 ELSE 0 END END AS attempt,
    -- the duration of an attempt, seconds: most are short, a few take 3 s
    (0.015 + r3 ^ 8 * 3)::float8 AS dur,
    (ARRAY['worker-1:01kd0000000000000000000001', 'worker-2:01kd0000000000000000000002',
           'worker-3:01kd0000000000000000000003'])[1 + id % 3] AS instance_id,
    (ARRAY['http://billing.shop.internal/invoices', 'http://mail.shop.internal/send',
           'http://crm.shop.internal/contacts', 'http://partner.shop.internal/v2/orders',
           'http://reports.shop.internal/daily'])[1 + kind] AS url,
    CASE WHEN :live = 1 THEN CASE
        WHEN state IN ('enqueued', 'claimed') THEN NULL
        WHEN state = 'waiting' THEN (ARRAY['billing', 'emails', 'crm', 'partner-api', 'customer-' || id % 97])[1 + kind]
        WHEN id % 10 < 4 THEN (ARRAY['billing', 'emails', 'crm', 'partner-api', NULL])[1 + kind]
    END END AS flow_key
FROM (
    SELECT a.*, CASE WHEN state IS NOT NULL THEN 'live'
        -- the crm fails more than the others
        WHEN r1 < CASE WHEN kind = 2 THEN 0.08 ELSE 0.012 END THEN 'failed'
        WHEN r1 > 0.99 THEN 'cancelled' ELSE 'completed' END AS status
    FROM (
        SELECT g AS id, random() AS r1, random() AS r2, random() AS r3, (hashint8(g) & 1023) % 5 AS kind,
            CASE WHEN g > :done THEN CASE
                WHEN g > :n - 5 THEN 'scheduled'
                WHEN g <= :done + 48 THEN 'claimed'
                WHEN g % 10 < 5 THEN 'scheduled'
                WHEN g % 10 < 8 THEN 'waiting'
                ELSE 'enqueued' END END AS state,
            -- finished: a daily wave up to 2 minutes ago; live: created in the last 2 minutes
            CASE WHEN g BETWEEN :done + 1 AND :done + 48 THEN now()
                WHEN g > :done THEN now() - interval '2 min' * ((:n - g)::float8 / greatest(:n - :done, 1))
                ELSE now() - interval '2 min' - interval '6 days'
                     * (1 - (x + 0.6 * sin(2 * pi() * 6 * x) / (2 * pi() * 6))) END AS at
        FROM (SELECT g, g::float8 / :done AS x FROM generate_series(1, :n::bigint) AS g) AS s
    ) AS a
) AS b;
ALTER TABLE src ADD COLUMN schedule_id text, ADD COLUMN batch_id bigint, ADD COLUMN parent_id bigint;
\if :live
    UPDATE src SET
        -- 10 % of the jobs are in batches of 50
        batch_id = CASE WHEN id % 1000 BETWEEN 100 AND 199 THEN id / 1000 * 2 + (id % 1000) / 50 - 1 END,
        -- 5 % are runs of a schedule
        schedule_id = CASE WHEN id > :n - 5 OR (id <= :done AND id % 20 = 7 AND id % 1000 NOT BETWEEN 100 AND 199)
            THEN (ARRAY['invoice-sweep', 'digest', 'crm-export', 'partner-sync', 'nightly-report'])[1 + kind] END,
        -- 2 % are the callbacks of the job before
        parent_id = CASE WHEN id <= :done AND id % 50 = 4 AND id % 1000 NOT BETWEEN 100 AND 199 THEN id - 1 END
    WHERE id > :n - 5 OR id % 20 = 7 OR id % 50 = 4 OR id % 1000 BETWEEN 100 AND 199;
    -- one next run a schedule
    UPDATE src SET flow_key = NULL, attempt = 0, kind = :n - id, url = u.url, schedule_id = u.schedule_id
    FROM (VALUES (0, 'http://billing.shop.internal/invoices', 'invoice-sweep'),
                 (1, 'http://mail.shop.internal/send', 'digest'),
                 (2, 'http://crm.shop.internal/contacts', 'crm-export'),
                 (3, 'http://partner.shop.internal/v2/orders', 'partner-sync'),
                 (4, 'http://reports.shop.internal/daily', 'nightly-report')) AS u(n, url, schedule_id)
    WHERE u.n = :n - id AND id > :n - 5;
\endif
CREATE INDEX ON src (id);
ANALYZE src;

INSERT INTO instances (instance_id, roles, version, started_at)
SELECT DISTINCT instance_id, ARRAY['api', 'ui', 'worker', 'scheduler', 'retention'], 'seed', now() - interval '6 days'
FROM src;

\if :live
    INSERT INTO flows (flow_id, concurrency, rate, rate_period, paused) VALUES
        ('billing', 8, NULL, 1, false), ('emails', 16, 100, 1, false),
        ('crm', 2, NULL, 1, false), ('partner-api', 4, 600, 60, true);
    INSERT INTO schedules (schedule_id, rule, meta)
    SELECT schedule_id, (518400 / greatest(count(*), 1))::int::text,
        jsonb_build_object('sink', 'http', 'method', 'POST', 'url', max(url),
                           'retry', '{"policy": "exponential", "count": 3, "delay": 2}'::jsonb)
    FROM src WHERE schedule_id IS NOT NULL GROUP BY schedule_id;
\endif

INSERT INTO jobs (id, created_at, meta, headers, body, key, schedule_id, parent_id :new_columns)
SELECT s.id, s.at - (s.attempt * 4 + 0.05) * interval '1 s',
    jsonb_strip_nulls(jsonb_build_object('sink', 'http', 'method', 'POST', 'url', s.url, 'flow_key', s.flow_key,
        'retry', '{"policy": "exponential", "count": 3, "delay": 2}'::jsonb,
        'callback_as', CASE WHEN s.parent_id IS NOT NULL THEN 'webhook' END)),
    '{"content-type": "application/json"}',
    convert_to(format('{"order_id": %s, "customer": "c-%s", "amount": %s, "currency": "EUR"}',
                      s.id, s.id % 9973, (s.r1 * 1000)::int), 'UTF8'),
    CASE WHEN s.schedule_id IS NOT NULL THEN s.schedule_id || '-' || lpad(s.id::text, 26, '0')
         WHEN s.id % 5 = 0 THEN 'order-' || s.id END,
    s.schedule_id, s.parent_id :new_values
FROM src AS s ORDER BY s.id;
SELECT setval(pg_get_serial_sequence('jobs', 'id'), :n) \g /dev/null

INSERT INTO processed (id, attempt, instance_id, at, status, outcome, headers, body :started_column)
SELECT id, attempt, instance_id, at + dur * interval '1 s', status,
    CASE status WHEN 'completed' THEN '{"result": "http", "version": "HTTP/1.1", "status_code": 200}'::jsonb
                WHEN 'failed' THEN '{"result": "http", "version": "HTTP/1.1", "status_code": 503}'::jsonb END,
    CASE WHEN status <> 'cancelled' THEN '{"content-type": "application/json"}'::jsonb END,
    CASE WHEN status = 'completed' THEN '{"ok":true}'::bytea END :started_value
FROM src WHERE state IS NULL ORDER BY id;

\if :live
    -- a flow job is due later, or its flow would take it at once; a retry waits for its backoff
    INSERT INTO scheduled (id, at, attempt, flow_key)
    SELECT id, now() + interval '1 min' + r3 * interval '1 day', attempt, flow_key FROM src WHERE state = 'scheduled';
    INSERT INTO waiting (id, at, flow_key) SELECT id, at, flow_key FROM src WHERE state = 'waiting';
    INSERT INTO enqueued (id, at) SELECT id, at FROM src WHERE state = 'enqueued';
    INSERT INTO claimed (id, attempt, instance_id, at, until)
    SELECT id, attempt, instance_id, now(), now() + interval '30 s' FROM src WHERE state = 'claimed';
    INSERT INTO schedule_runs (schedule_id, next_id, next_at, last_id)
    SELECT s.schedule_id, s.id, q.at, s.id FROM src AS s JOIN scheduled AS q USING (id) WHERE s.id > :n - 5;
    INSERT INTO batches (id, key, created_at, meta, total, finished_at, completed, failed, cancelled)
    OVERRIDING SYSTEM VALUE
    SELECT batch_id, 'import-' || batch_id, min(at), '{}', count(*),
        CASE WHEN bool_and(state IS NULL) THEN max(at + dur * interval '1 s') END,
        CASE WHEN bool_and(state IS NULL) THEN count(*) FILTER (WHERE status = 'completed') END,
        CASE WHEN bool_and(state IS NULL) THEN count(*) FILTER (WHERE status = 'failed') END,
        CASE WHEN bool_and(state IS NULL) THEN count(*) FILTER (WHERE status = 'cancelled') END
    FROM src WHERE batch_id IS NOT NULL GROUP BY batch_id;
    SELECT setval(pg_get_serial_sequence('batches', 'id'), max(id)) FROM batches \g /dev/null
\endif

-- The rows a job leaves on its way: queued, then claimed and retried per attempt, then the outcome.
INSERT INTO history (id, attempt, at, kind, instance_id, message)
SELECT id, attempt, at, kind, instance_id, message FROM (
    SELECT id, 0 AS attempt, 0 AS step, at - (attempt * 4 + 0.05) * interval '1 s' AS at, NULL AS instance_id, NULL AS message,
        CASE WHEN state = 'scheduled' AND attempt = 0 THEN 'scheduled' WHEN flow_key IS NOT NULL THEN 'waiting' ELSE 'enqueued' END AS kind
    FROM src
    UNION ALL
    -- per attempt a.n: a place in the flow, the claim, the retry (it has the number of the next attempt), queued again after its delay
    SELECT s.id, a.n + (k.n > 2)::int, a.n * 4 + k.n,
        s.at - (s.attempt - a.n) * interval '4 s' + CASE k.n WHEN 1 THEN interval '-10 ms' WHEN 2 THEN interval '0'
            WHEN 3 THEN s.dur * interval '1 s' ELSE interval '3980 ms' END,
        CASE WHEN k.n IN (2, 3) THEN s.instance_id END, CASE WHEN k.n = 3 THEN 'HTTP 503' END,
        CASE k.n WHEN 1 THEN 'enqueued' WHEN 2 THEN 'claimed' WHEN 3 THEN 'retried'
            ELSE CASE WHEN s.flow_key IS NULL THEN 'enqueued' ELSE 'waiting' END END
    FROM src AS s, generate_series(0, s.attempt) AS a(n), generate_series(1, 4) AS k(n)
    WHERE (k.n > 1 OR s.flow_key IS NOT NULL)
        AND CASE WHEN s.state IS NULL AND s.status <> 'cancelled' THEN k.n <= 2 OR a.n < s.attempt
            WHEN s.state = 'claimed' THEN k.n <= 2
            -- a live retry was claimed once and waits for its delay
            WHEN s.state = 'scheduled' THEN a.n < s.attempt AND k.n <= 3 ELSE false END
    UNION ALL
    SELECT id, attempt, 100, at + dur * interval '1 s', instance_id,
        CASE status WHEN 'completed' THEN 'HTTP 200' WHEN 'failed' THEN 'HTTP 503' END, status
    FROM src WHERE state IS NULL
) AS h ORDER BY at, id, step;

\if :has_stats
-- The closed minutes behind the charts, as db::stats::close_bucket writes them.
INSERT INTO stats (bucket, span, completed, failed, cancelled, retried, released, dur_sum, dur_count, dur_max)
SELECT m.bucket, '1 min', coalesce(p.completed, 0), coalesce(p.failed, 0), coalesce(p.cancelled, 0),
    coalesce(h.retried, 0), 0, coalesce(p.dur_sum, 0), coalesce(p.dur_count, 0), coalesce(p.dur_max, 0)
FROM generate_series(date_bin('1 min', now() - interval '6 days 5 min', '2000-01-01'),
                     date_bin('1 min', now() - interval '90 s', '2000-01-01'), interval '1 min') AS m(bucket)
LEFT JOIN (
    SELECT date_bin('1 min', at, '2000-01-01') AS bucket, count(*) FILTER (WHERE status = 'completed') AS completed,
        count(*) FILTER (WHERE status = 'failed') AS failed, count(*) FILTER (WHERE status = 'cancelled') AS cancelled,
        sum(extract(epoch FROM at - started_at)) AS dur_sum, count(started_at) AS dur_count,
        max(extract(epoch FROM at - started_at)) AS dur_max
    FROM processed GROUP BY 1
) AS p USING (bucket)
LEFT JOIN (
    SELECT date_bin('1 min', at, '2000-01-01') AS bucket, count(*) AS retried FROM history WHERE kind = 'retried' GROUP BY 1
) AS h USING (bucket);
INSERT INTO stats_top (bucket, id, duration, attempt, status)
SELECT bucket, id, duration, attempt, status FROM (
    SELECT *, row_number() OVER (PARTITION BY bucket ORDER BY duration DESC, id) AS by_duration,
        row_number() OVER (PARTITION BY bucket ORDER BY attempt DESC, id) AS by_attempt
    FROM (
        SELECT date_bin('1 min', at, '2000-01-01') AS bucket, id, attempt, status,
            extract(epoch FROM at - started_at)::float8 AS duration
        FROM processed WHERE started_at IS NOT NULL AND at >= now() - interval '1 day'
    ) AS d
) AS r WHERE (by_duration <= 20 OR by_attempt <= 20)
    AND bucket <= date_bin('1 min', now() - interval '90 s', '2000-01-01');
\endif
COMMIT;
VACUUM (FREEZE, ANALYZE);
