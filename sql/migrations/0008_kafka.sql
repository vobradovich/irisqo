CREATE FUNCTION validate_kafka_url_v1(p_url text) RETURNS text
LANGUAGE sql IMMUTABLE AS $$
    SELECT CASE WHEN p_url !~
            '^kafka://[a-z0-9][a-z0-9._-]{0,62}/[A-Za-z0-9._-]{1,249}'
            '([?]key=([A-Za-z0-9._~!$''()*+,;=:@/?-]'
           '|%[0-7][0-9A-Fa-f]'
           '|%([Cc][2-9A-Fa-f]|[Dd][0-9A-Fa-f])%[89ABab][0-9A-Fa-f]'
           '|%[Ee]0%[ABab][0-9A-Fa-f]%[89ABab][0-9A-Fa-f]'
           '|%[Ee][Dd]%[89][0-9A-Fa-f]%[89ABab][0-9A-Fa-f]'
           '|%[Ee][1-9ABCEFabcef](%[89ABab][0-9A-Fa-f]){2}'
           '|%[Ff]0%[9ABab][0-9A-Fa-f](%[89ABab][0-9A-Fa-f]){2}'
           '|%[Ff][1-3](%[89ABab][0-9A-Fa-f]){3}'
           '|%[Ff]4%8[0-9A-Fa-f](%[89ABab][0-9A-Fa-f]){2}'
           ')+)?$'
            OR length(p_url) > 4096
            OR p_url ~ '^kafka://[^/]+/[.]{1,2}([?]|$)'
        THEN 'url must be kafka://cluster/topic or kafka://cluster/topic?key=text of URL characters only (percent-encode the others, as UTF-8), up to 4096'
    END
$$;

CREATE OR REPLACE FUNCTION insert_job_v1(job jsonb, p_batch_id bigint) RETURNS bigint
LANGUAGE plpgsql SET search_path FROM CURRENT AS $$
DECLARE
    c_job_fields CONSTANT text[] := ARRAY['method', 'url', 'retry', 'timeout', 'flow_key',
                           'priority', 'headers', 'body', 'body_base64', 'tombstone', 'at', 'delay',
                           'key', 'callback', 'traceparent', 'tracestate'];
    c_flow CONSTANT text := '^[a-z0-9][a-z0-9._:-]{0,127}$';
    v_sink     text := CASE WHEN job->>'url' ~* '^noop:' THEN 'noop'
                            WHEN job->>'url' ~* '^kafka:' THEN 'kafka'
                            ELSE 'http' END;
    v_tombstone boolean := coalesce(job->'tombstone' = 'true'::jsonb, false);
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
        WHEN v_sink = 'kafka' AND validate_kafka_url_v1(job->>'url') IS NOT NULL
            THEN validate_kafka_url_v1(job->>'url')
        WHEN v_sink = 'kafka' AND job->>'timeout' IS NOT NULL
            THEN 'timeout is not for a kafka url: the cluster has delivery.timeout.ms'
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
        WHEN jsonb_typeof(job->'tombstone') NOT IN ('boolean', 'null')
            THEN 'tombstone must be a boolean'
        WHEN v_tombstone AND (v_sink <> 'kafka' OR job->>'url' NOT LIKE '%?key=%')
            THEN 'tombstone is only for a kafka url with a key'
        WHEN v_tombstone AND (jsonb_typeof(job->'body') <> 'null' OR jsonb_typeof(job->'body_base64') <> 'null')
            THEN 'tombstone cannot be set together with body or body_base64'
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
        'url', CASE WHEN v_sink <> 'noop' THEN job->>'url' END,
        'tombstone', CASE WHEN v_tombstone THEN true END,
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
