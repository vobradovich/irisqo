SET LOCAL lock_timeout = '5s';
ALTER TABLE schedules
    ADD COLUMN start_at timestamptz NULL,
    ADD COLUMN delay    int NULL,
    ADD COLUMN meta     jsonb NULL,
    ADD COLUMN headers  jsonb NULL,
    ADD COLUMN body     bytea NULL,
    ADD COLUMN last_id  bigint NULL;

UPDATE schedules AS s SET meta = j.meta, headers = j.headers, body = j.body, last_id = s.next_id
FROM jobs AS j WHERE j.id = s.next_id;
DELETE FROM schedules WHERE meta IS NULL;
UPDATE schedules AS s SET next_id = NULL, next_at = NULL
WHERE (s.until < now()
        OR (NOT s.paused AND EXISTS (
            SELECT 1 FROM processed WHERE id = s.next_id AND status IN ('completed', 'failed'))))
    AND NOT EXISTS (SELECT 1 FROM scheduled WHERE id = s.next_id)
    AND NOT EXISTS (SELECT 1 FROM enqueued WHERE id = s.next_id)
    AND NOT EXISTS (SELECT 1 FROM waiting WHERE id = s.next_id)
    AND NOT EXISTS (SELECT 1 FROM claimed WHERE id = s.next_id);
ALTER TABLE schedules ALTER COLUMN meta SET NOT NULL;
CREATE INDEX ix_jobs_schedule_runs ON jobs (schedule_id, id) WHERE schedule_id IS NOT NULL;
DROP INDEX ix_jobs_schedule_id;
