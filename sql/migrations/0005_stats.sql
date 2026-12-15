SET LOCAL lock_timeout = '5s';
CREATE TABLE stats (
    bucket    timestamptz PRIMARY KEY,
    span      interval NOT NULL,
    completed int NOT NULL,
    failed    int NOT NULL,
    cancelled int NOT NULL,
    retried   int NOT NULL,
    released  int NOT NULL,
    dur_sum   float8 NOT NULL,
    dur_count int NOT NULL,
    dur_max   float8 NOT NULL
);

CREATE TABLE stats_top (
    bucket   timestamptz NOT NULL,
    id       bigint NOT NULL,
    duration float8 NOT NULL,
    attempt  int NOT NULL,
    status   text NOT NULL,
    PRIMARY KEY (bucket, id)
);

ALTER TABLE processed ADD COLUMN started_at timestamptz NULL;
