//! Stream vs bounded-batch consume loop. One type for Kafka, AMQP, MQTT, WebSocket, Kinesis, SQS, Stdin.

use std::str::FromStr;

use serde::{Deserialize, Deserializer};
use serde_derive::Serialize as DeriveSerialize;

use crate::connect::DataSource;

/// YAML `mode: stream` or `mode: batch`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, DeriveSerialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamConsumerMode {
    #[default]
    Stream,
    Batch,
}

impl StreamConsumerMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stream => "stream",
            Self::Batch => "batch",
        }
    }

    pub fn is_batch(self) -> bool {
        matches!(self, Self::Batch)
    }

    pub fn is_stream(self) -> bool {
        matches!(self, Self::Stream)
    }

    pub fn default_batch() -> Self {
        Self::Batch
    }

    /// YAML `mode` is a consume-loop field on these seven sources only.
    pub fn for_source(source: DataSource) -> bool {
        match source {
            DataSource::Amqp
            | DataSource::Kafka
            | DataSource::Kinesis
            | DataSource::Mqtt
            | DataSource::Sqs
            | DataSource::Stdin
            | DataSource::Websocket => true,
            DataSource::AdRollAds
            | DataSource::AppleSearchAds
            | DataSource::BingWebmasterTools
            | DataSource::Clickhouse
            | DataSource::DeltaLake
            | DataSource::Dynamodb
            | DataSource::Eventbridge
            | DataSource::File
            | DataSource::GoogleAds
            | DataSource::GoogleAnalytics
            | DataSource::GooglePageSpeed
            | DataSource::GoogleSearchConsole
            | DataSource::HttpClient
            | DataSource::HttpServer
            | DataSource::HubspotCrm
            | DataSource::LinkedInAds
            | DataSource::MetaAds
            | DataSource::MetaInstagramAds
            | DataSource::Mongodb
            | DataSource::Motherduck
            | DataSource::Mssql
            | DataSource::Mysql
            | DataSource::Otlp
            | DataSource::Pcap
            | DataSource::Postgres
            | DataSource::Redshift
            | DataSource::RevolutBusiness
            | DataSource::S3
            | DataSource::Sftp
            | DataSource::ShopifyAdmin
            | DataSource::Sns
            | DataSource::Socket
            | DataSource::Statsd
            | DataSource::Stripe
            | DataSource::SumUp
            | DataSource::XAds
            | DataSource::XeroAccounting => false,
        }
    }

    /// Host YAML admission: empty and unknown `mode` fail before plugin spawn.
    pub fn reject_unpinned_yaml(
        plugin_name: &str,
        config: &serde_json::Value,
    ) -> Result<(), String> {
        let Some(source) = DataSource::parse(plugin_name) else {
            return Ok(());
        };
        if !Self::for_source(source) {
            return Ok(());
        }
        match config.get("mode") {
            None | Some(serde_json::Value::Null) => Ok(()),
            Some(serde_json::Value::String(value)) => Self::from_str(value).map(|_| ()),
            Some(other) => Err(format!(
                "{plugin_name} mode must be a string; YAML set {other}"
            )),
        }
    }
}

impl FromStr for StreamConsumerMode {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "stream" => Ok(Self::Stream),
            "batch" => Ok(Self::Batch),
            other => Err(format!(
                "unknown consumer mode {other:?}; expected stream or batch"
            )),
        }
    }
}

impl<'de> Deserialize<'de> for StreamConsumerMode {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::from_str(&raw).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_and_batch_parse() {
        assert_eq!(
            StreamConsumerMode::from_str("BATCH").unwrap(),
            StreamConsumerMode::Batch
        );
        assert_eq!(
            serde_json::from_value::<StreamConsumerMode>(serde_json::json!("stream")).unwrap(),
            StreamConsumerMode::Stream
        );
        assert!(serde_json::from_value::<StreamConsumerMode>(serde_json::json!("once")).is_err());
        assert!(StreamConsumerMode::from_str("").is_err());
        assert_eq!(
            StreamConsumerMode::default_batch(),
            StreamConsumerMode::Batch
        );
    }

    #[test]
    fn stream_family_yaml_mode_fails_closed() {
        StreamConsumerMode::reject_unpinned_yaml("Stdin", &serde_json::json!({}))
            .expect("omitted mode");
        StreamConsumerMode::reject_unpinned_yaml("Stdin", &serde_json::json!({"mode": "batch"}))
            .expect("batch");
        StreamConsumerMode::reject_unpinned_yaml("Kafka", &serde_json::json!({"mode": "stream"}))
            .expect("stream");
        let err =
            StreamConsumerMode::reject_unpinned_yaml("Stdin", &serde_json::json!({"mode": "line"}))
                .expect_err("line");
        assert!(err.contains("stream") || err.contains("batch"), "{err}");
        assert!(StreamConsumerMode::reject_unpinned_yaml(
            "Stdin",
            &serde_json::json!({"mode": ""})
        )
        .is_err());
        StreamConsumerMode::reject_unpinned_yaml("File", &serde_json::json!({"mode": "line"}))
            .expect("non-stream sources ignore mode");
        for plugin in [
            "Kafka",
            "Amqp",
            "Mqtt",
            "Websocket",
            "Kinesis",
            "Sqs",
            "Stdin",
        ] {
            StreamConsumerMode::reject_unpinned_yaml(plugin, &serde_json::json!({"mode": "batch"}))
                .unwrap_or_else(|err| panic!("{plugin}: {err}"));
        }
        let err =
            StreamConsumerMode::reject_unpinned_yaml("Kafka", &serde_json::json!({"mode": 1}))
                .expect_err("non-string");
        assert!(err.contains("must be a string"), "{err}");
    }
}
