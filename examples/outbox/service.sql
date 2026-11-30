-- The service: an order and its job in one transaction, so the job exists only if the order does.
CREATE TABLE IF NOT EXISTS orders (id bigint PRIMARY KEY, item text NOT NULL);

BEGIN;
INSERT INTO orders VALUES (1, 'book') ON CONFLICT DO NOTHING;
SELECT irisqo.enqueue_v1('{
  "url": "http://receiver:8080/orders/1/confirm",
  "body": {"order_id": 1},
  "key": "order-1-confirm",
  "retry": {"policy": "exponential", "count": 5, "delay": 2}
}') AS job_id;  -- a repeated key (a second run) returns the same job
COMMIT;

-- The same, rolled back: neither order 2 nor its job is left.
BEGIN;
INSERT INTO orders VALUES (2, 'pen');
SELECT irisqo.enqueue_v1('{
  "url": "http://receiver:8080/orders/2/confirm",
  "body": {"order_id": 2},
  "key": "order-2-confirm"
}') AS job_id;
ROLLBACK;
