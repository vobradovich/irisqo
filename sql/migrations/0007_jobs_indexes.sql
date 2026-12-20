SET LOCAL lock_timeout = '5s';
CREATE INDEX IF NOT EXISTS ix_jobs_batch_id ON jobs (batch_id, id) WHERE batch_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS ix_jobs_callbacks ON jobs (id) WHERE meta ? 'callback_as';
