SET LOCAL lock_timeout = '5s';

CREATE TABLE batches (
    id          bigint PRIMARY KEY GENERATED ALWAYS AS IDENTITY,
    key         text NULL,
    created_at  timestamptz NOT NULL DEFAULT now(),
    meta        jsonb NOT NULL,
    total       int NOT NULL CHECK (total > 0),
    finished_at timestamptz NULL,
    completed   int NULL,
    failed      int NULL,
    cancelled   int NULL,
    callback_job_id bigint NULL
);
CREATE UNIQUE INDEX ux_batches_key  ON batches (key) WHERE key IS NOT NULL;
CREATE INDEX ix_batches_open        ON batches (id) WHERE finished_at IS NULL;
CREATE INDEX ix_batches_finished_at ON batches (finished_at, id) WHERE finished_at IS NOT NULL;

ALTER TABLE jobs ADD COLUMN IF NOT EXISTS batch_id bigint NULL;

CREATE FUNCTION validate_retry_v1(p_retry jsonb, p_field text) RETURNS text
LANGUAGE plpgsql IMMUTABLE AS $$
DECLARE
    c_retry_fields CONSTANT text[] := ARRAY['policy', 'count', 'delay', 'max_delay'];
    v_policy text := p_retry->>'policy';
BEGIN
    RETURN CASE
        WHEN jsonb_typeof(p_retry) <> 'object'
            THEN p_field || ' must be an object'
        WHEN coalesce(v_policy, '') NOT IN ('fixed', 'fibonacci', 'exponential')
            THEN p_field || '.policy must be fixed, fibonacci or exponential'
        WHEN EXISTS (SELECT 1 FROM jsonb_object_keys(p_retry) k WHERE k <> ALL (c_retry_fields))
            THEN p_field || ' may have policy, count, delay and max_delay only'
        WHEN CASE
                WHEN jsonb_typeof(p_retry->'count') = 'number' AND p_retry->>'count' ~ '^[0-9]{1,4}$'
                    THEN (p_retry->>'count')::int > 9999
                ELSE true END
            THEN p_field || '.count must be a number up to 9999'
        WHEN CASE
                WHEN coalesce(jsonb_typeof(p_retry->'delay'), 'null') = 'null'
                    THEN v_policy IN ('fibonacci', 'exponential')
                WHEN jsonb_typeof(p_retry->'delay') = 'number' AND p_retry->>'delay' ~ '^[0-9]{1,7}$'
                    THEN (p_retry->>'delay')::bigint > 604800
                ELSE true END
            THEN p_field || '.delay must be a number of seconds up to 604800'
        WHEN CASE
                WHEN coalesce(jsonb_typeof(p_retry->'max_delay'), 'null') = 'null' THEN false
                WHEN jsonb_typeof(p_retry->'max_delay') = 'number' AND p_retry->>'max_delay' ~ '^[0-9]{1,7}$'
                    THEN (p_retry->>'max_delay')::bigint > 604800
                ELSE true END
            THEN p_field || '.max_delay must be a number of seconds up to 604800'
        WHEN v_policy = 'fixed' AND p_retry->'max_delay' IS NOT NULL
            THEN p_field || '.max_delay is for fibonacci and exponential'
    END;
END $$;

CREATE FUNCTION validate_url_v1(p_url text, p_field text) RETURNS text
LANGUAGE sql IMMUTABLE AS $$
    SELECT CASE WHEN coalesce(p_url, '') !~*
            '^https?://([a-z0-9._~%!$&''()*+,;=:-]+@)?([a-z0-9._-]+|\[[0-9a-f:.]+\])(:([0-9]{1,4}|[0-5][0-9]{4}|6[0-4][0-9]{3}|65[0-4][0-9]{2}|655[0-2][0-9]|6553[0-5]))?'
            '([/?#][]a-z0-9._~%!$&''()*+,;=:@/?#[-]*)?$'
        THEN p_field || ' must be an http or https URL of URL characters only (percent-encode the others)'
    END
$$;

CREATE FUNCTION prepare_callback_v1(p_callback jsonb, OUT o_callback jsonb, OUT o_error text)
LANGUAGE plpgsql SET search_path FROM CURRENT AS $$
DECLARE
    c_cb_fields CONSTANT text[] := ARRAY['url', 'method', 'mode', 'types', 'headers', 'retry',
                           'timeout', 'flow_key', 'priority'];
    c_flow CONSTANT text := '^[a-z0-9][a-z0-9._:-]{0,127}$';
    v_cb         jsonb := nullif(p_callback, 'null'::jsonb);
    v_cb_url     text := v_cb->>'url';
    v_cb_mode    text := coalesce(v_cb->>'mode', 'webhook');
    v_cb_method  text := upper(v_cb->>'method');
    v_cb_retry   jsonb := nullif(v_cb->'retry', 'null'::jsonb);
    v_cb_flow    text := nullif(v_cb->>'flow_key', '');
    v_cb_headers jsonb := coalesce(nullif(v_cb->'headers', 'null'::jsonb), '{}');
BEGIN
    IF v_cb IS NULL THEN
        RETURN;
    END IF;
    o_error := CASE
        WHEN jsonb_typeof(v_cb) <> 'object'
            THEN 'callback must be an object'
        WHEN EXISTS (SELECT 1 FROM jsonb_object_keys(v_cb) k WHERE k <> ALL (c_cb_fields))
            THEN 'callback fields that are not known: '
                 || (SELECT string_agg(k, ', ' ORDER BY k)
                     FROM jsonb_object_keys(v_cb) k WHERE k <> ALL (c_cb_fields))
        WHEN validate_url_v1(v_cb_url, 'callback.url') IS NOT NULL
            THEN validate_url_v1(v_cb_url, 'callback.url')
        WHEN v_cb_mode NOT IN ('webhook', 'relay')
            THEN 'callback.mode must be webhook or relay'
        WHEN v_cb_method NOT IN ('POST', 'PUT')
            THEN 'callback.method must be POST or PUT'
        WHEN jsonb_typeof(v_cb->'types') NOT IN ('array', 'null')
            THEN 'callback.types must be an array'
        WHEN jsonb_typeof(v_cb->'types') = 'array'
             AND (jsonb_array_length(v_cb->'types') = 0
                  OR EXISTS (SELECT 1 FROM jsonb_array_elements(v_cb->'types') t
                             WHERE t.value NOT IN ('"irisqo.job.completed"'::jsonb,
                                                   '"irisqo.job.failed"'::jsonb,
                                                   '"irisqo.job.cancelled"'::jsonb)))
            THEN 'callback.types must list irisqo.job.completed, irisqo.job.failed or irisqo.job.cancelled'
        WHEN jsonb_typeof(v_cb->'headers') NOT IN ('object', 'null')
            THEN 'callback.headers must be an object'
        WHEN EXISTS (SELECT 1 FROM jsonb_each(v_cb_headers) h WHERE jsonb_typeof(h.value) <> 'string')
            THEN 'callback.headers values must be strings'
        WHEN EXISTS (SELECT 1
                     FROM jsonb_object_keys(v_cb_headers) k,
                          LATERAL (SELECT regexp_replace(lower(k), '^irisqo-forward-', '') AS n) x
                     WHERE n !~ '^[!#$%&''*+.^_`|~0-9a-z-]+$'
                        OR n IN ('host', 'content-length', 'transfer-encoding', 'connection',
                                 'traceparent', 'tracestate')
                        OR n LIKE 'irisqo-%'
                        OR lower(k) LIKE 'webhook-%')
            THEN 'callback.headers may not have a reserved name or one that is not a header name'
        WHEN (SELECT count(DISTINCT lower(k)) <> count(*) FROM jsonb_object_keys(v_cb_headers) k)
            THEN 'callback.headers names are case-insensitive and cannot repeat'
        WHEN EXISTS (SELECT 1 FROM jsonb_each_text(v_cb_headers) h
                     WHERE h.value ~ '[\x01-\x08\x0a-\x1f\x7f]')
            THEN 'callback.headers values may not have control characters other than tab'
        WHEN v_cb_flow !~ c_flow
            THEN 'callback.flow_key must be 1 to 128 characters of a-z, 0-9, . _ : - and start with a letter or a digit'
        WHEN v_cb->>'priority' !~ '^-?[0-9]{1,10}$'
            THEN 'callback.priority must be an integer'
        WHEN (v_cb->>'priority')::bigint NOT BETWEEN -2147483648 AND 2147483647
            THEN 'callback.priority must be from -2147483648 to 2147483647'
        WHEN v_cb->>'timeout' !~ '^[1-9][0-9]{0,8}$'
            THEN 'callback.timeout must be a positive number of milliseconds'
        WHEN v_cb_retry IS NOT NULL AND validate_retry_v1(v_cb_retry, 'callback.retry') IS NOT NULL
            THEN validate_retry_v1(v_cb_retry, 'callback.retry')
    END;
    IF o_error IS NOT NULL THEN
        RETURN;
    END IF;
    o_callback := jsonb_strip_nulls(jsonb_build_object(
        'url', v_cb_url,
        'method', v_cb_method,
        'mode', v_cb_mode,
        'types', nullif(v_cb->'types', 'null'::jsonb),
        'headers', nullif(v_cb->'headers', 'null'::jsonb),
        'retry', v_cb_retry,
        'timeout', (v_cb->>'timeout')::int,
        'flow_key', v_cb_flow,
        'priority', nullif(coalesce((v_cb->>'priority')::int, 0), 0)));
END $$;

CREATE FUNCTION insert_job_v1(job jsonb, p_batch_id bigint) RETURNS bigint
LANGUAGE plpgsql SET search_path FROM CURRENT AS $$
DECLARE
    c_job_fields CONSTANT text[] := ARRAY['method', 'url', 'retry', 'timeout', 'flow_key',
                           'priority', 'headers', 'body', 'body_base64', 'at', 'delay', 'key',
                           'callback', 'traceparent', 'tracestate'];
    c_flow CONSTANT text := '^[a-z0-9][a-z0-9._:-]{0,127}$';
    v_sink     text := CASE WHEN job->>'url' ~* '^noop:' THEN 'noop' ELSE 'http' END;
    v_retry    jsonb := nullif(job->'retry', 'null'::jsonb);
    v_flow     text := nullif(job->>'flow_key', '');
    v_key      text := job->>'key';
    v_priority int;
    v_timeout  int;
    v_body     bytea;
    v_headers  jsonb := nullif(job->'headers', 'null'::jsonb);
    v_at       timestamptz;
    v_meta     jsonb;
    v_error    text;
    new_id     bigint;
    v_callback jsonb;
BEGIN
    v_error := CASE
        WHEN jsonb_typeof(job) IS DISTINCT FROM 'object'
            THEN 'must be a JSON object'
        WHEN EXISTS (SELECT 1 FROM jsonb_object_keys(job) k WHERE k <> ALL (c_job_fields))
            THEN 'fields that are not known: '
                 || (SELECT string_agg(k, ', ' ORDER BY k)
                     FROM jsonb_object_keys(job) k WHERE k <> ALL (c_job_fields))
        WHEN v_sink = 'http' AND validate_url_v1(job->>'url', 'url') IS NOT NULL
            THEN validate_url_v1(job->>'url', 'url')
        WHEN v_sink = 'http' AND coalesce(job->>'method', 'POST') !~* '^[a-z]{1,16}$'
            THEN 'method must be an HTTP method'
        WHEN jsonb_typeof(job->'headers') NOT IN ('object', 'null')
            THEN 'headers must be an object'
        WHEN EXISTS (SELECT 1
                     FROM jsonb_each(coalesce(nullif(job->'headers', 'null'::jsonb), '{}')) h
                     WHERE jsonb_typeof(h.value) <> 'string')
            THEN 'header values must be strings'
        WHEN EXISTS (SELECT 1 FROM jsonb_object_keys(coalesce(v_headers, '{}')) k
                     WHERE lower(k) IN ('', 'host', 'content-length', 'transfer-encoding',
                                        'connection', 'traceparent', 'tracestate')
                        OR lower(k) LIKE 'irisqo-%')
            THEN 'headers may not have a reserved name'
        WHEN jsonb_typeof(job->'body') <> 'null' AND jsonb_typeof(job->'body_base64') <> 'null'
            THEN 'body and body_base64 are exclusive'
        WHEN jsonb_typeof(job->'body_base64') NOT IN ('string', 'null')
            THEN 'body_base64 must be a string'
        WHEN jsonb_typeof(job->'key') NOT IN ('string', 'null') OR v_key !~ '^[!-~]{1,255}$'
            THEN 'key must be 1 to 255 visible ASCII characters, no space'
        WHEN v_flow !~ c_flow
            THEN 'flow_key must be 1 to 128 characters of a-z, 0-9, . _ : - and start with a letter or a digit'
        WHEN job->>'priority' !~ '^-?[0-9]{1,10}$'
            THEN 'priority must be an integer'
        WHEN (job->>'priority')::bigint NOT BETWEEN -2147483648 AND 2147483647
            THEN 'priority must be from -2147483648 to 2147483647'
        WHEN job->>'timeout' !~ '^[1-9][0-9]{0,8}$'
            THEN 'timeout must be a positive number of milliseconds'
        WHEN v_retry IS NOT NULL AND validate_retry_v1(v_retry, 'retry') IS NOT NULL
            THEN validate_retry_v1(v_retry, 'retry')
        WHEN job->>'at' IS NOT NULL AND job->>'delay' IS NOT NULL
            THEN 'at and delay are exclusive'
        WHEN job->>'at' !~ '^([0-9]{1,12}|[0-9]{4}-[0-9]{2}-[0-9]{2}[Tt][0-9]{2}:[0-9]{2}:[0-9]{2}(\.[0-9]+)?([Zz]|[+-][0-9]{2}:[0-9]{2}))$'
            THEN 'at must be an RFC 3339 time or unix seconds'
        WHEN job->>'delay' !~ '^[0-9]{1,9}$'
            THEN 'delay must be a number of seconds'
    END;
    IF v_error IS NULL THEN
        SELECT c.o_callback, c.o_error INTO v_callback, v_error FROM prepare_callback_v1(job->'callback') AS c;
    END IF;
    IF v_error IS NOT NULL THEN
        RAISE EXCEPTION 'invalid job: %', v_error USING ERRCODE = 'invalid_parameter_value';
    END IF;
    v_priority := coalesce((job->>'priority')::int, 0);
    v_timeout  := (job->>'timeout')::int;
    v_body     := nullif(CASE
                      WHEN jsonb_typeof(job->'body') = 'string' THEN convert_to(job->>'body', 'UTF8')
                      WHEN jsonb_typeof(job->'body') NOT IN ('string', 'null') THEN convert_to((job->'body')::text, 'UTF8')
                      WHEN jsonb_typeof(job->'body_base64') = 'string' THEN decode(job->>'body_base64', 'base64')
                  END, ''::bytea);
    BEGIN
        v_at := CASE
                    WHEN job->>'at' ~ '^[0-9]+$' THEN to_timestamp((job->>'at')::bigint)
                    WHEN job->>'at' IS NOT NULL THEN (job->>'at')::timestamptz
                    WHEN job->>'delay' IS NOT NULL THEN clock_timestamp() + make_interval(secs => (job->>'delay')::int)
                END;
    EXCEPTION WHEN datetime_field_overflow OR invalid_datetime_format THEN
        v_at := '-infinity';
    END;
    IF v_at < 'epoch'::timestamptz OR v_at >= '10000-01-01T00:00:00Z'::timestamptz THEN
        RAISE EXCEPTION 'invalid job: at must be an RFC 3339 time or unix seconds from 1970 to 9999'
            USING ERRCODE = 'invalid_parameter_value';
    END IF;
    IF v_at <= clock_timestamp() THEN
        v_at := NULL;
    END IF;
    v_meta := jsonb_strip_nulls(jsonb_build_object(
        'sink', v_sink,
        'method', CASE WHEN v_sink = 'http' THEN upper(coalesce(job->>'method', 'POST')) END,
        'url', CASE WHEN v_sink = 'http' THEN job->>'url' END,
        'retry', v_retry,
        'timeout', v_timeout,
        'flow_key', v_flow,
        'priority', nullif(v_priority, 0),
        'traceparent', job->>'traceparent',
        'tracestate', job->>'tracestate',
        'callback', v_callback));
    IF jsonb_typeof(job->'body') NOT IN ('string', 'null')
       AND NOT EXISTS (SELECT 1 FROM jsonb_object_keys(coalesce(v_headers, '{}')) k
                       WHERE lower(k) = 'content-type') THEN
        v_headers := coalesce(v_headers, '{}') || '{"content-type": "application/json"}';
    END IF;
    LOOP
        INSERT INTO jobs (meta, headers, body, key, batch_id)
        VALUES (v_meta, v_headers, v_body, v_key, p_batch_id)
        ON CONFLICT (key) WHERE key IS NOT NULL DO NOTHING
        RETURNING jobs.id INTO new_id;
        EXIT WHEN new_id IS NOT NULL;
        SELECT j.id INTO new_id FROM jobs j WHERE j.key = v_key;
        IF new_id IS NOT NULL THEN
            IF p_batch_id IS NOT NULL THEN
                RAISE EXCEPTION 'key % is the key of job %', v_key, new_id USING ERRCODE = 'unique_violation';
            END IF;
            RETURN new_id;
        END IF;
    END LOOP;
    IF v_at IS NULL THEN
        IF v_flow IS NULL THEN
            INSERT INTO enqueued (id, priority) VALUES (new_id, v_priority);
        ELSE
            INSERT INTO waiting (id, flow_key, priority) VALUES (new_id, v_flow, v_priority);
        END IF;
        INSERT INTO history (id, attempt, kind)
        VALUES (new_id, 0, CASE WHEN v_flow IS NULL THEN 'enqueued' ELSE 'waiting' END);
    ELSE
        INSERT INTO scheduled (id, at, flow_key, priority) VALUES (new_id, v_at, v_flow, v_priority);
        INSERT INTO history (id, attempt, kind) VALUES (new_id, 0, 'scheduled');
    END IF;
    RETURN new_id;
END $$;

CREATE OR REPLACE FUNCTION enqueue_v1(job jsonb) RETURNS bigint
LANGUAGE plpgsql SET search_path FROM CURRENT AS $$
BEGIN
    RETURN insert_job_v1(job, NULL);
END $$;

CREATE FUNCTION enqueue_batch_v1(batch jsonb) RETURNS bigint
LANGUAGE plpgsql SET search_path FROM CURRENT AS $$
DECLARE
    c_fields CONSTANT text[] := ARRAY['key', 'jobs', 'callback', 'traceparent', 'tracestate'];
    v_key      text := batch->>'key';
    v_callback jsonb;
    v_error    text;
    v_id       bigint;
    v_job      jsonb;
    v_index    bigint;
BEGIN
    v_error := CASE
        WHEN jsonb_typeof(batch) IS DISTINCT FROM 'object'
            THEN 'must be a JSON object'
        WHEN EXISTS (SELECT 1 FROM jsonb_object_keys(batch) k WHERE k <> ALL (c_fields))
            THEN 'fields that are not known: '
                 || (SELECT string_agg(k, ', ' ORDER BY k)
                     FROM jsonb_object_keys(batch) k WHERE k <> ALL (c_fields))
        WHEN jsonb_typeof(batch->'key') NOT IN ('string', 'null') OR v_key !~ '^[!-~]{1,255}$'
            THEN 'key must be 1 to 255 visible ASCII characters, no space'
    END;
    LOOP
        EXIT WHEN v_error IS NOT NULL;
        SELECT b.id INTO v_id FROM batches b WHERE b.key = v_key;
        IF v_id IS NOT NULL THEN
            RETURN v_id;
        END IF;
        v_error := CASE
            WHEN jsonb_typeof(batch->'jobs') IS DISTINCT FROM 'array'
                THEN 'jobs must be an array'
            WHEN jsonb_array_length(batch->'jobs') NOT BETWEEN 1 AND 1000
                THEN 'jobs must have 1 to 1000 jobs'
            WHEN jsonb_typeof(batch->'callback'->'types') <> 'null'
                THEN 'callback.types is not for a batch'
        END;
        EXIT WHEN v_error IS NOT NULL;
        SELECT c.o_callback, c.o_error INTO v_callback, v_error FROM prepare_callback_v1(batch->'callback') AS c;
        EXIT WHEN v_error IS NOT NULL;
        INSERT INTO batches (key, meta, total)
        VALUES (v_key,
                jsonb_strip_nulls(jsonb_build_object(
                    'callback', v_callback,
                    'traceparent', batch->>'traceparent',
                    'tracestate', batch->>'tracestate')),
                jsonb_array_length(batch->'jobs'))
        ON CONFLICT (key) WHERE key IS NOT NULL DO NOTHING
        RETURNING batches.id INTO v_id;
        EXIT WHEN v_id IS NOT NULL;
    END LOOP;
    IF v_error IS NOT NULL THEN
        RAISE EXCEPTION 'invalid batch: %', v_error USING ERRCODE = 'invalid_parameter_value';
    END IF;
    BEGIN
        FOR v_job, v_index IN
            SELECT t.job, t.n - 1 FROM jsonb_array_elements(batch->'jobs') WITH ORDINALITY AS t(job, n) ORDER BY t.n
        LOOP
            PERFORM insert_job_v1(v_job, v_id);
        END LOOP;
    EXCEPTION WHEN data_exception OR unique_violation THEN
        RAISE EXCEPTION 'jobs[%]: %', v_index, SQLERRM USING ERRCODE = SQLSTATE;
    END;
    RETURN v_id;
END $$;
