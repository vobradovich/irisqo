SET LOCAL lock_timeout = '5s';
CREATE INDEX IF NOT EXISTS ix_history_retried ON history (at) WHERE kind IN ('retried', 'released');
