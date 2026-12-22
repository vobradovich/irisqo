//! Sends the messages of the `kafka` jobs. The client library is behind `client::Client`: nothing
//! else names a type of it, so another library is another file with the same functions.

use std::{
    collections::BTreeMap,
    fmt,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use bytes::Bytes;
use hyper::HeaderMap;
use tokio::time;

use crate::{
    features::results::KafkaAck,
    models::{ConfigError, KafkaClusters, KafkaSettings, KafkaUrl},
};

#[cfg(feature = "kafka")]
#[path = "confluent.rs"]
mod client;
#[cfg(not(feature = "kafka"))]
#[path = "none.rs"]
mod client;

use client::Client;

/// What a job sends: the body byte for byte, an empty one too. No `value` is a tombstone.
#[derive(Debug)]
pub struct Message<'a> {
    pub url: &'a KafkaUrl,
    pub headers: &'a HeaderMap,
    pub value: Option<Bytes>,
}

/// Why a message was not acknowledged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KafkaErrorKind {
    /// The worker has no such `--kafka`: the settings are being rolled out.
    UnknownCluster,
    /// The brokers did not answer or acknowledge in time.
    Unavailable,
    /// The brokers refuse the login or the client: the settings are wrong, or it has to start anew.
    Client,
    /// The brokers refuse this message: its topic, its size.
    Refused,
}

impl KafkaErrorKind {
    /// `error.type` of the metric.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UnknownCluster => "unknown_cluster",
            Self::Unavailable => "unavailable",
            Self::Client => "client",
            Self::Refused => "refused",
        }
    }

    /// Only a message at fault is not worth another attempt.
    pub fn is_retryable(self) -> bool {
        match self {
            Self::UnknownCluster | Self::Unavailable | Self::Client => true,
            Self::Refused => false,
        }
    }
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("Kafka: {message}")]
pub struct KafkaError {
    pub kind: KafkaErrorKind,
    message: String,
}

impl KafkaError {
    fn new(kind: KafkaErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

/// The clusters of `--kafka` with a client of each, made for its first message.
pub struct Kafka(BTreeMap<String, Cluster>);

struct Cluster {
    settings: KafkaSettings,
    client: Mutex<Option<Arc<Client>>>,
}

impl fmt::Debug for Kafka {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.0.keys()).finish()
    }
}

impl Kafka {
    /// Refuses settings that no client takes, without a connection: the brokers may be down.
    pub fn check(clusters: &KafkaClusters) -> Result<(), ConfigError> {
        clusters.iter().try_for_each(|(name, settings)| {
            Client::new(settings)
                .map(drop)
                .map_err(|err| ConfigError::new(format!("the Kafka cluster {name}: {err}")))
        })
    }

    pub fn new(clusters: &KafkaClusters) -> Self {
        let cluster = |settings: &KafkaSettings| Cluster {
            settings: settings.clone(),
            client: Mutex::default(),
        };
        Self(
            clusters
                .iter()
                .map(|(name, settings)| (name.clone(), cluster(settings)))
                .collect(),
        )
    }

    /// Writes the message and waits until every in-sync replica has it.
    ///
    /// Dropping the future does not call the message back: it may still be written.
    pub async fn send(&self, message: Message<'_>) -> Result<KafkaAck, KafkaError> {
        let name = message.url.cluster();
        let cluster = self.0.get(name).ok_or_else(|| {
            KafkaError::new(
                KafkaErrorKind::UnknownCluster,
                format!("unknown cluster {name:?}, see --kafka"),
            )
        })?;
        let client = cluster.client()?;
        // the client has shorter limits of its own: this one frees the worker should they not hold
        let sent = time::timeout(cluster.settings.send_limit(), client.send(message))
            .await
            .unwrap_or_else(|_| {
                Err(KafkaError::new(
                    KafkaErrorKind::Client,
                    "the client did not answer",
                ))
            });
        if sent
            .as_ref()
            .is_err_and(|err| err.kind == KafkaErrorKind::Client)
        {
            cluster.forget(&client);
        }
        sent
    }
}

impl Cluster {
    fn slot(&self) -> MutexGuard<'_, Option<Arc<Client>>> {
        self.client.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn client(&self) -> Result<Arc<Client>, KafkaError> {
        let mut slot = self.slot();
        if let Some(client) = slot.as_ref() {
            return Ok(Arc::clone(client));
        }
        let client = Client::new(&self.settings)
            .map(Arc::new)
            .map_err(|err| KafkaError::new(KafkaErrorKind::Client, err))?;
        *slot = Some(Arc::clone(&client));
        Ok(client)
    }

    /// The next message makes a new client, unless another one did already.
    fn forget(&self, client: &Arc<Client>) {
        let mut slot = self.slot();
        if slot.as_ref().is_some_and(|c| Arc::ptr_eq(c, client)) {
            *slot = None;
        }
    }
}

#[cfg(all(test, feature = "kafka"))]
mod tests {
    use super::*;
    use crate::models::Options;
    use krafka::{
        error::ErrorCode,
        testing::{ApiKey, Control, FakeBroker},
    };

    /// `lines` more settings for the cluster `c` at `servers`, with short limits.
    fn clusters(servers: &str, lines: &str) -> KafkaClusters {
        let text = format!(
            "bootstrap.servers={servers}\nmax.block.ms=300\nrequest.timeout.ms=300\n\
             delivery.timeout.ms=400\n{lines}"
        );
        let settings = KafkaSettings::parse(&text).expect("settings");
        KafkaClusters::from([("c".to_owned(), settings)])
    }

    fn kafka(servers: &str, lines: &str) -> Kafka {
        let clusters = clusters(servers, lines);
        Kafka::check(&clusters).expect("settings of a client");
        Kafka::new(&clusters)
    }

    async fn broker() -> FakeBroker {
        let broker = FakeBroker::start().await.expect("a broker");
        broker.create_topic("t", 8);
        broker
    }

    async fn send(kafka: &Kafka, url: &str, value: &'static [u8]) -> Result<KafkaAck, KafkaError> {
        let url = KafkaUrl::try_from(url.to_owned()).expect("url");
        let headers = HeaderMap::from_iter([(
            hyper::header::CONTENT_TYPE,
            hyper::header::HeaderValue::from_static("text/plain"),
        )]);
        kafka
            .send(Message {
                url: &url,
                headers: &headers,
                value: Some(Bytes::from_static(value)),
            })
            .await
    }

    #[tokio::test]
    async fn send_writes_key_body_and_headers() {
        let broker = broker().await;
        let kafka = kafka(&broker.bootstrap_servers(), "");
        let ack = send(&kafka, "kafka://c/t?key=order-42", b"\x00\xff\n")
            .await
            .expect("written");
        // the partition of the Java client for this key, of 8 (checked against Kafka 4.1)
        let expected = KafkaAck {
            partition: 0,
            offset: Some(0),
        };
        assert_eq!(ack, expected);
        send(&kafka, "kafka://c/t?key=order-42", b"")
            .await
            .expect("written");

        let records = broker.all_records("t").expect("records");
        let [first, empty] = records.as_slice() else {
            panic!("{records:?}");
        };
        assert_eq!(first.key.as_deref(), Some(&b"order-42"[..]));
        assert_eq!(first.value.as_deref(), Some(&b"\x00\xff\n"[..]));
        assert_eq!(first.headers.get_str("content-type"), Some("text/plain"));
        assert_eq!(empty.value.as_deref(), Some(&b""[..]), "no tombstone");
    }

    #[tokio::test]
    async fn message_without_key_has_null_key() {
        let broker = broker().await;
        let kafka = kafka(&broker.bootstrap_servers(), "");
        send(&kafka, "kafka://c/t", b"x").await.expect("written");
        let records = broker.all_records("t").expect("records");
        assert_eq!(records.first().map(|r| r.key.clone()), Some(None));
    }

    #[tokio::test]
    async fn errors_tell_whose_fault_they_are() {
        for (code, kind) in [
            (ErrorCode::TopicAuthorizationFailed, KafkaErrorKind::Refused),
            (ErrorCode::MessageTooLarge, KafkaErrorKind::Refused),
            (
                ErrorCode::NotLeaderForPartition,
                KafkaErrorKind::Unavailable,
            ),
            (ErrorCode::NotEnoughReplicas, KafkaErrorKind::Unavailable),
        ] {
            let broker = broker().await;
            let kafka = kafka(&broker.bootstrap_servers(), "");
            let _fault = broker.on(ApiKey::Produce, move |_| Control::Error(code));
            let err = send(&kafka, "kafka://c/t", b"x")
                .await
                .expect_err("refused");
            assert_eq!(err.kind, kind, "{code:?}: {err}");
        }
        let kafka = kafka("127.0.0.1:1", "");
        let err = send(&kafka, "kafka://c/t", b"x").await.expect_err("down");
        assert_eq!(err.kind, KafkaErrorKind::Unavailable, "{err}");
        let err = send(&kafka, "kafka://other/t", b"x")
            .await
            .expect_err("no such cluster");
        assert_eq!(err.kind, KafkaErrorKind::UnknownCluster, "{err}");
        assert!(err.kind.is_retryable());
    }

    #[tokio::test]
    async fn lost_acknowledgement_writes_message_once() {
        let broker = broker().await;
        let kafka = kafka(&broker.bootstrap_servers(), "");
        let _fault = broker.on_once(ApiKey::Produce, |_| {
            Control::ApplyThen(Box::new(Control::Disconnect))
        });
        send(&kafka, "kafka://c/t", b"x").await.expect("written");
        assert_eq!(broker.all_records("t").expect("records").len(), 1);
    }

    #[tokio::test]
    async fn refused_login_does_not_stick() {
        let broker = broker().await;
        broker.require_sasl_plain("irisqo", "another");
        let kafka = kafka(
            &broker.bootstrap_servers(),
            "security.protocol=SASL_PLAINTEXT\nsasl.mechanism=PLAIN\n\
             sasl.jaas.config=org.apache.kafka.common.security.plain.PlainLoginModule \
             required username=\"irisqo\" password=\"s3cr3t\";",
        );
        let err = send(&kafka, "kafka://c/t", b"x").await.expect_err("login");
        assert_eq!(err.kind, KafkaErrorKind::Client, "{err}");
        assert!(!err.to_string().contains("s3cr3t"), "{err}");
        broker.require_sasl_plain("irisqo", "s3cr3t");
        send(&kafka, "kafka://c/t", b"x").await.expect("written");
    }

    #[tokio::test]
    async fn check_refuses_settings_of_no_client() {
        let garbage =
            std::env::temp_dir().join(format!("irisqo-{}.pem", crate::models::new_ulid()));
        std::fs::write(&garbage, "not a certificate").expect("pem");
        for lines in [
            "security.protocol=SASL_SSL\nsasl.mechanism=SCRAM-SHA-512",
            "security.protocol=SASL_SSL\nsasl.mechanism=PLAIN",
            "security.protocol=no-such",
            "linger.ms=1000",
            &format!(
                "security.protocol=SSL\nssl.truststore.type=PEM\nssl.truststore.location={}",
                garbage.display()
            ),
        ] {
            let clusters = clusters("127.0.0.1:1", lines);
            let err = Kafka::check(&clusters).expect_err(lines).to_string();
            assert!(err.contains("the Kafka cluster c: "), "{err}");
            // the options are validated before the database is touched
            let mut options = Options::new("postgres://x");
            options.kafka = clusters;
            let refused = options.validate().expect_err(lines).to_string();
            assert_eq!(refused, err);
        }
        std::fs::remove_file(&garbage).expect("pem");
        // the brokers may be down, or not in the DNS yet
        kafka("no-such-host.invalid:9092", "");
    }

    #[tokio::test]
    async fn brokers_not_in_dns_are_retried() {
        let kafka = kafka("no-such-host.invalid:9092", "");
        let err = send(&kafka, "kafka://c/t", b"x").await.expect_err("no DNS");
        assert!(err.kind.is_retryable(), "{err}");
    }

    /// The client would try this error forever, also after it is dropped.
    #[tokio::test]
    async fn client_that_does_not_answer_is_stopped() {
        let broker = broker().await;
        let _fault = broker.on(ApiKey::InitProducerId, |_| {
            Control::Error(ErrorCode::CoordinatorLoadInProgress)
        });
        let kafka = kafka(&broker.bootstrap_servers(), "");
        let err = send(&kafka, "kafka://c/t", b"x").await.expect_err("stuck");
        assert_eq!(err.kind, KafkaErrorKind::Client, "{err}");
        time::sleep(std::time::Duration::from_millis(300)).await;
        broker.clear_requests();
        time::sleep(std::time::Duration::from_millis(700)).await;
        let requests = broker.requests();
        assert!(requests.is_empty(), "{requests:?}");
    }
}
