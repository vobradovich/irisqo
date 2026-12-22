use std::{sync::Arc, time::Duration};

use confluent_kafka::{
    common::{
        Error,
        header::{RecordHeader, RecordHeaders},
        serialization::ByteArraySerializer,
    },
    producer::{KafkaProducer, Producer, ProducerConfig, ProducerRecord},
};

use super::{KafkaError, KafkaErrorKind, Message};
use crate::{
    features::results::KafkaAck,
    models::{KafkaSettings, error::with_causes},
};

/// Fixed: `completed` means a durable write, once per attempt. A timeout moves the DNS query out of the
/// constructor, which would block on it.
const FIXED: [(&str, &str); 4] = [
    (ProducerConfig::BOOTSTRAP_RESOLVE_TIMEOUT_MS_CONFIG, "5000"),
    ("acks", "all"),
    ("enable.idempotence", "true"),
    // the client defaults to CRC32, the Java clients use murmur2: a key must go to the same partition
    (
        ProducerConfig::PARTITIONER_TYPE_CONFIG,
        ProducerConfig::MURMUR2_RANDOM_PARTITIONER,
    ),
];

pub struct Client(Arc<KafkaProducer<Vec<u8>, Vec<u8>>>);

/// Closes the producer when its last user is gone: only dropped, it may retry forever.
impl Drop for Client {
    fn drop(&mut self) {
        let producer = Arc::clone(&self.0);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move { producer.close_with_timeout(Duration::ZERO).await });
        }
    }
}

impl Client {
    /// Refuses wrong settings. It does not wait for a connection: the brokers may be down.
    pub fn new(settings: &KafkaSettings) -> Result<Self, String> {
        let mut settings = settings.as_map().clone();
        settings.extend(FIXED.map(|(name, value)| (name.to_owned(), value.to_owned())));
        ProducerConfig::new(&settings)
            .and_then(|config| {
                KafkaProducer::new(
                    config,
                    ByteArraySerializer::new(),
                    ByteArraySerializer::new(),
                )
            })
            .map(|producer| Self(Arc::new(producer)))
            .map_err(|err| with_causes(&err))
    }

    pub async fn send(&self, message: Message<'_>) -> Result<KafkaAck, KafkaError> {
        let Message {
            url,
            headers,
            value,
        } = message;
        let headers = headers.iter().map(|(name, value)| {
            RecordHeader::new(name.as_str().to_owned(), Some(value.as_bytes().to_vec()))
        });
        let record = ProducerRecord::with_partition_key_headers(
            url.topic().to_owned(),
            None,
            url.key().map(str::as_bytes),
            value.as_deref(),
            RecordHeaders::with_header_iter(headers),
        )
        .map_err(|err| KafkaError::new(KafkaErrorKind::Refused, err.to_string()))?;
        // `max.block.ms` for the topic and the buffer, then `delivery.timeout.ms` for the brokers
        let written = async { self.0.send(record, None).await?.get().await }
            .await
            .map_err(|err| KafkaError::new(kind(&err), with_causes(&err)))?;
        Ok(KafkaAck {
            partition: written.partition(),
            offset: written.has_offset().then(|| written.offset()),
        })
    }
}

/// Whose fault an error is, for the retries of the job. `is_retriable_error` alone does not say: a wrong
/// password is fatal for the client, but no fault of the job.
fn kind(err: &Error) -> KafkaErrorKind {
    match err {
        Error::TopicAuthorization(_)
        | Error::InvalidTopic(_)
        | Error::RecordTooLarge(_)
        | Error::RecordBatchTooLarge(_)
        | Error::InvalidRecord(_)
        | Error::PolicyViolation(_)
        | Error::UnsupportedForMessageFormat(_)
        | Error::UnsupportedCompressionType(_) => KafkaErrorKind::Refused,
        err if err.is_retriable_error() => KafkaErrorKind::Unavailable,
        // the login, a producer in a fatal state, and what is not known
        _ => KafkaErrorKind::Client,
    }
}
