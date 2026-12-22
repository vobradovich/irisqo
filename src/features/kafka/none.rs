//! A build without the `kafka` feature: a cluster of `--kafka` is refused at the start.

use super::{KafkaError, Message};
use crate::{features::results::KafkaAck, models::KafkaSettings};

pub enum Client {}

impl Client {
    pub fn new(_: &KafkaSettings) -> Result<Self, String> {
        Err("this build has no Kafka client, it needs the kafka feature".to_owned())
    }

    pub async fn send(&self, _: Message<'_>) -> Result<KafkaAck, KafkaError> {
        match *self {}
    }
}
