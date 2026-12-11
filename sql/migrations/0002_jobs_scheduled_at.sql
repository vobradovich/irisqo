SET LOCAL lock_timeout = '5s';
ALTER TABLE jobs ADD COLUMN scheduled_at timestamptz NULL;
