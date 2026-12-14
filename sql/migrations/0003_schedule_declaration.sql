SET LOCAL lock_timeout = '5s';
ALTER TABLE schedules
    ADD COLUMN start_at timestamptz NULL,
    ADD COLUMN delay    int NULL,
    ADD COLUMN meta     jsonb NULL,
    ADD COLUMN headers  jsonb NULL,
    ADD COLUMN body     bytea NULL;

CREATE TABLE schedule_runs (
    schedule_id text PRIMARY KEY REFERENCES schedules ON DELETE CASCADE,
    next_id     bigint NULL,
    next_at     timestamptz NULL,
    last_id     bigint NULL,
    paused      boolean NOT NULL DEFAULT false
);

UPDATE schedules AS s SET meta = j.meta, headers = j.headers, body = j.body
FROM jobs AS j WHERE j.id = s.next_id;
DELETE FROM schedules WHERE meta IS NULL;
INSERT INTO schedule_runs (schedule_id, next_id, next_at, last_id, paused)
SELECT schedule_id, next_id, next_at, next_id, paused FROM schedules;
UPDATE schedule_runs AS r SET next_id = NULL, next_at = NULL
FROM schedules AS s
WHERE s.schedule_id = r.schedule_id
    AND (s.until < now()
        OR (NOT r.paused AND EXISTS (
            SELECT 1 FROM processed WHERE id = r.next_id AND status IN ('completed', 'failed'))))
    AND NOT EXISTS (SELECT 1 FROM scheduled WHERE id = r.next_id)
    AND NOT EXISTS (SELECT 1 FROM enqueued WHERE id = r.next_id)
    AND NOT EXISTS (SELECT 1 FROM waiting WHERE id = r.next_id)
    AND NOT EXISTS (SELECT 1 FROM claimed WHERE id = r.next_id);
ALTER TABLE schedules ALTER COLUMN meta SET NOT NULL;
CREATE INDEX ix_jobs_schedule_runs ON jobs (schedule_id, id) WHERE schedule_id IS NOT NULL;
DROP INDEX ix_jobs_schedule_id;
