//! Kafka YAML `format` is [`KafkaSourceFormat`] / [`KafkaSinkFormat`], not [`super::input_format::InputFormat`].

use std::str::FromStr;

use serde::{Deserialize, Deserializer};
use serde_derive::Serialize as DeriveSerialize;

use crate::connect::DataSink;

/// Formats the Kafka sink can encode. `csv` / `xml` are not representable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, DeriveSerialize)]
#[serde(rename_all = "snake_case")]
pub enum KafkaSinkFormat {
    Json,
    Avro,
    DebeziumJson,
    DebeziumAvro,
}

impl KafkaSinkFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Avro => "avro",
            Self::DebeziumJson => "debezium_json",
            Self::DebeziumAvro => "debezium_avro",
        }
    }

    pub fn is_debezium(self) -> bool {
        matches!(self, Self::DebeziumJson | Self::DebeziumAvro)
    }

    pub fn is_binary(self) -> bool {
        matches!(self, Self::Avro | Self::DebeziumAvro)
    }

    /// JSON payloads use lz4; Avro is already compact so zstd pays off.
    pub fn compression(self) -> &'static str {
        match self {
            Self::Json | Self::DebeziumJson => "lz4",
            Self::Avro | Self::DebeziumAvro => "zstd",
        }
    }

    /// Host YAML admission: Kafka sink `format` is [`KafkaSinkFormat`] only.
    pub fn reject_unpinned_yaml(
        plugin_name: &str,
        config: &serde_json::Value,
    ) -> Result<(), String> {
        if DataSink::parse(plugin_name) != Some(DataSink::Kafka) {
            return Ok(());
        }
        match config.get("format") {
            None | Some(serde_json::Value::Null) => Ok(()),
            Some(serde_json::Value::String(value)) => Self::from_str(value).map(|_| ()),
            Some(other) => Err(format!(
                "Kafka sink format must be a string; YAML set {other}"
            )),
        }
    }
}

impl Default for KafkaSinkFormat {
    fn default() -> Self {
        Self::Json
    }
}

impl FromStr for KafkaSinkFormat {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "json" => Ok(Self::Json),
            "avro" => Ok(Self::Avro),
            "debezium_json" => Ok(Self::DebeziumJson),
            "debezium_avro" => Ok(Self::DebeziumAvro),
            other => Err(format!(
                "unknown Kafka sink format {other:?}; expected json, avro, debezium_json, or debezium_avro"
            )),
        }
    }
}

impl<'de> Deserialize<'de> for KafkaSinkFormat {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::from_str(&raw).map_err(serde::de::Error::custom)
    }
}

/// Source ingest format. Sink codecs plus source-only `csv` / `xml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, DeriveSerialize)]
#[serde(rename_all = "snake_case")]
pub enum KafkaSourceFormat {
    Json,
    Avro,
    DebeziumJson,
    DebeziumAvro,
    Csv,
    Xml,
}

impl KafkaSourceFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Avro => "avro",
            Self::DebeziumJson => "debezium_json",
            Self::DebeziumAvro => "debezium_avro",
            Self::Csv => "csv",
            Self::Xml => "xml",
        }
    }

    pub fn is_debezium(self) -> bool {
        matches!(self, Self::DebeziumJson | Self::DebeziumAvro)
    }

    pub fn is_binary(self) -> bool {
        matches!(self, Self::Avro | Self::DebeziumAvro)
    }

    pub fn is_text(self) -> bool {
        !self.is_binary()
    }

    pub fn as_sink(self) -> Result<KafkaSinkFormat, String> {
        match self {
            Self::Json => Ok(KafkaSinkFormat::Json),
            Self::Avro => Ok(KafkaSinkFormat::Avro),
            Self::DebeziumJson => Ok(KafkaSinkFormat::DebeziumJson),
            Self::DebeziumAvro => Ok(KafkaSinkFormat::DebeziumAvro),
            Self::Csv | Self::Xml => Err(format!(
                "Kafka sink does not encode {}; use json, avro, debezium_json, or debezium_avro",
                self.as_str()
            )),
        }
    }
}

impl Default for KafkaSourceFormat {
    fn default() -> Self {
        Self::Json
    }
}

impl From<KafkaSinkFormat> for KafkaSourceFormat {
    fn from(format: KafkaSinkFormat) -> Self {
        match format {
            KafkaSinkFormat::Json => Self::Json,
            KafkaSinkFormat::Avro => Self::Avro,
            KafkaSinkFormat::DebeziumJson => Self::DebeziumJson,
            KafkaSinkFormat::DebeziumAvro => Self::DebeziumAvro,
        }
    }
}

impl FromStr for KafkaSourceFormat {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "csv" => Ok(Self::Csv),
            "xml" => Ok(Self::Xml),
            other => KafkaSinkFormat::from_str(other).map(Self::from),
        }
    }
}

impl<'de> Deserialize<'de> for KafkaSourceFormat {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::from_str(&raw).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debezium_yaml_parses() {
        assert_eq!(
            KafkaSourceFormat::from_str("debezium_json").unwrap(),
            KafkaSourceFormat::DebeziumJson
        );
        assert_eq!(
            KafkaSinkFormat::from_str("debezium_avro").unwrap(),
            KafkaSinkFormat::DebeziumAvro
        );
        assert_eq!(
            KafkaSinkFormat::from_str("debezium-json").unwrap(),
            KafkaSinkFormat::DebeziumJson
        );
        assert_eq!(
            serde_json::from_value::<KafkaSinkFormat>(serde_json::json!("JSON")).unwrap(),
            KafkaSinkFormat::Json
        );
        assert!(serde_json::from_value::<KafkaSinkFormat>(serde_json::json!("jsonl")).is_err());
        assert!(serde_json::from_value::<KafkaSinkFormat>(serde_json::json!("csv")).is_err());
        KafkaSinkFormat::reject_unpinned_yaml("Kafka", &serde_json::json!({}))
            .expect("omitted format");
        KafkaSinkFormat::reject_unpinned_yaml("Kafka", &serde_json::json!({"format": "json"}))
            .expect("json");
        let err =
            KafkaSinkFormat::reject_unpinned_yaml("Kafka", &serde_json::json!({"format": "csv"}))
                .expect_err("csv");
        assert!(err.contains("Kafka sink format"), "{err}");
        KafkaSinkFormat::reject_unpinned_yaml("File", &serde_json::json!({"format": "csv"}))
            .expect("non-Kafka sinks ignore KafkaSinkFormat");
    }
}
