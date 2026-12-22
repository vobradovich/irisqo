# Kafka

A job may be a Kafka message instead of an HTTP request:

```bash
curl -X POST 'http://localhost:8102/to/kafka://orders-cluster/order-events?key=order-42&_retry=10|exponential|2|300' \
  -H 'content-type: application/json' -d '{"order_id": 42, "version": 7}'
```

```sql
SELECT irisqo.enqueue_v1('{
  "url": "kafka://orders-cluster/order-events?key=order-42",
  "key": "order-42-paid-v7",
  "body": { "order_id": 42, "version": 7 },
  "retry": { "policy": "exponential", "count": 10, "delay": 2, "max_delay": 300 }
}');
```

With `enqueue_v1` it is an [outbox](outbox.md) for Kafka: the message exists if and only if the transaction commits.
Delays, schedules, batches, flows, retries, callbacks and the UI work as for an HTTP job. A callback is an HTTP request.

## The address

`kafka://{cluster}/{topic}?key={key}`

The URL says where the message goes: the cluster, the topic and the key. The other fields say what it is: `body`, `body_base64`
or [`tombstone`](#a-tombstone) is its value, `headers` its headers.

- `cluster`: a name from [`--kafka`](#clusters), 1 to 63 characters of `a-z 0-9 . _ -`. No port and no login: a job shows
  its URL to everybody who reads the job.
- `topic`: 1 to 249 characters of `a-z A-Z 0-9 . _ -`.
- `key`: the key of the message, UTF-8 text up to 4096 bytes (`%FF` is refused). Without it the message has no key. An empty or a second `key`,
  and any other parameter, are refused.

The key is encoded as a query: a space is `%20` or `+`, so **a plus is `%2B`** (`?key=%2B79991234567`), and `#` is `%23`. It is
seen where the URL is: no secrets or personal data in it. The API encodes for you what is not a character of a URL,
but refuses control characters, a space at the end and `.` or `..` in the path;
`enqueue_v1` refuses it, and takes a URL of up to 4096 characters.

Three keys, only the first is of the message:

| Field | What for |
|---|---|
| `?key=` | the key of the message: it picks the partition |
| `key` (`_key`) | keeps a job from being queued twice |
| `flow_key` (`_flow_key`) | limits how many jobs run at once |

`method` is not used. `timeout` is refused: a message on its way cannot be called back, and giving up early would only
write it twice. Set `delivery.timeout.ms` of the [cluster](#clusters).

## The message

| Part | What |
|---|---|
| key | the `key` of the URL, or null |
| value | the body byte for byte; no body is an empty value, [a tombstone](#a-tombstone) a null one |
| headers | the `headers` of the job and the [`Irisqo-*` headers](../README.md#headers) of a delivery, lowercase, with `traceparent` |
| partition | by the key as the Java clients do (murmur2) |

**At least once.** A job is completed when all the in-sync replicas have the message (`acks=all`). An attempt after a crash or a
timeout may write it again: tell a repeat by `irisqo-job-id`.

**No order.** The messages of a key share a partition, but retries and parallel workers mix them. Compare a version in the
body, as in the [outbox](outbox.md#order).

The result of the job is `{ "result": "kafka", "partition": 3, "offset": 1042 }`; there is no `offset` when the broker knew the
message as a repeat and did not say.

| Error | The job |
|---|---|
| the brokers do not answer, or too few replicas do; no such topic; a wrong login; a cluster this worker does not know | is retried by its `retry` |
| no right to the topic, a message too large, a wrong topic name | fails at once |

### A tombstone

A null value deletes its key from a compacted topic. Ask for it by `tombstone`; the form of the UI has no such field.

```json
{ "url": "kafka://orders-cluster/order-events?key=order-42", "tombstone": true }
```

```bash
curl -X POST 'http://localhost:8102/to/kafka://orders-cluster/order-events?key=order-42&_tombstone=true'
```

It needs a `?key=` and takes no `body` or `body_base64`. Without `tombstone` an absent or null `body` is an empty value.

**A late or repeated tombstone deletes a newer value of the key.** It has no body for a version: put it in a header. Its
signature is that of an empty body.

## Clusters

```bash
irisqo --kafka orders-cluster=/etc/irisqo/orders.properties,logs=/etc/irisqo/logs.properties   # IRISQO_KAFKA
```

A file has the format of the Java `client.properties`:

```properties
bootstrap.servers=b1:9092,b2:9092
security.protocol=SASL_SSL
sasl.mechanism=PLAIN
sasl.jaas.config=org.apache.kafka.common.security.plain.PlainLoginModule required username="irisqo" password="…";
```

- Login: `PLAIN`, or a client certificate (`ssl.keystore.type=PEM`, `ssl.keystore.location`: a file with the key and the
  chain). The client has no SCRAM, OAUTHBEARER or Kerberos yet.
- TLS trusts the system store, or only `ssl.truststore.location` with `ssl.truststore.type=PEM`. Not `--ca-file`.
- Also: `client.id` (`irisqo`), `compression.type`, `linger.ms`, `max.request.size` (1 MiB).
- Any other setting is refused, and so are `ssl.*` and `sasl.*` that `security.protocol` does not use: the messages would go in
  plain text. So is an escape other than `\\`, a backslash.

| Limit | Default, ms | Of what |
|---|---:|---|
| `max.block.ms` | 5000 | finding the topic, a place in the buffer |
| `request.timeout.ms` | 5000 | one request to a broker |
| `delivery.timeout.ms` | 10000 | the acknowledgement, with the repeated requests |

Keep `max.block.ms` + `delivery.timeout.ms` + 1 s below `--shutdown-timeout`, or a stop may write messages twice.

In Kubernetes mount the files from a Secret (`volumes` and `volumeMounts` of the [chart](deploy.md#the-chart)) and set
`IRISQO_KAFKA` in `env`.

A setting that cannot work stops the start. Brokers that are down and a wrong password do not: they show at the first message, and
the job is retried. A change of a file needs a restart.

Give irisqo a user of its own with `Write` on its topics, and **without `Create`**: the client asks the brokers to create a topic
that is missing, so with `auto.create.topics.enable=true` a misspelled topic becomes a real one, and the job is `completed`.

A cluster that is down holds a place of a worker for up to 16 s per attempt, and the HTTP jobs share the places: let `retry`
back off.

The option needs the `kafka` feature, on by default: the image and the binaries for Linux and macOS have it. The client does
not support Windows: there build with `--no-default-features --features rustls --features tzdb-bundled`.

## Rolling it out

**A worker of an older version fails a Kafka job at once, without a retry.** So:

1. Upgrade every instance, without `--kafka`.
2. Give the same `--kafka` to all the workers, then to `api` and `ui`, which check the name of the cluster.
3. Only then queue `kafka://` jobs with `enqueue_v1`. SQL does not know the clusters: a job for a cluster that does not
   exist is retried, then fails.

Before a rollback let the Kafka jobs finish and delete their schedules, the paused ones too: with one left, the schedules page
of the older version answers 500. So do the page and the result of a finished Kafka job, until the retention deletes it.
