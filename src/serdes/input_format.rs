use std::str::FromStr;

use crate::connect::DataSource;
use crate::serdes::kafka_format::KafkaSourceFormat;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum InputFormat {
    ArrowIpc,
    Parquet,
    Avro,
    Csv,
    Xml,
    #[default]
    Json,
}

impl InputFormat {
    pub fn from_option(value: Option<&str>) -> Result<Self, String> {
        match value {
            None => Ok(Self::Json),
            Some(value) => Self::parse(value),
        }
    }

    pub fn parse(value: &str) -> Result<Self, String> {
        value.parse()
    }

    /// Sources whose wire is Arrow IPC. YAML `format` cannot select JSON for these.
    pub fn pinned_for_source(source: DataSource) -> Option<Self> {
        match source {
            DataSource::Otlp
            | DataSource::Postgres
            | DataSource::Mysql
            | DataSource::Mssql
            | DataSource::DeltaLake
            | DataSource::Clickhouse
            | DataSource::Motherduck
            | DataSource::Redshift => Some(Self::ArrowIpc),
            DataSource::AdRollAds
            | DataSource::Amqp
            | DataSource::AppleSearchAds
            | DataSource::BingWebmasterTools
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
            | DataSource::Kafka
            | DataSource::Kinesis
            | DataSource::LinkedInAds
            | DataSource::MetaAds
            | DataSource::MetaInstagramAds
            | DataSource::Mongodb
            | DataSource::Mqtt
            | DataSource::Pcap
            | DataSource::RevolutBusiness
            | DataSource::S3
            | DataSource::Sftp
            | DataSource::ShopifyAdmin
            | DataSource::Sns
            | DataSource::Socket
            | DataSource::Sqs
            | DataSource::Statsd
            | DataSource::Stdin
            | DataSource::Stripe
            | DataSource::SumUp
            | DataSource::Websocket
            | DataSource::XAds
            | DataSource::XeroAccounting => None,
        }
    }

    pub fn pinned_for_source_plugin(plugin_name: &str) -> Option<Self> {
        DataSource::parse(plugin_name).and_then(Self::pinned_for_source)
    }

    /// Reject YAML `format` that disagrees with [`Self::pinned_for_source_plugin`].
    pub fn reject_unpinned_yaml(
        plugin_name: &str,
        config: &serde_json::Value,
    ) -> Result<(), String> {
        if DataSource::parse(plugin_name) == Some(DataSource::Kafka) {
            return match config.get("format") {
                None | Some(serde_json::Value::Null) => Ok(()),
                Some(serde_json::Value::String(value)) => {
                    value.parse::<KafkaSourceFormat>().map(|_| ())
                }
                Some(other) => Err(format!("Kafka format must be a string; YAML set {other}")),
            };
        }
        let Some(pinned) = Self::pinned_for_source_plugin(plugin_name) else {
            return match config.get("format") {
                None | Some(serde_json::Value::Null) => Ok(()),
                Some(serde_json::Value::String(value)) => Self::parse(value).map(|_| ()),
                Some(other) => Err(format!(
                    "{plugin_name} format must be a string; YAML set {other}"
                )),
            };
        };
        match config.get("format") {
            None | Some(serde_json::Value::Null) => Ok(()),
            Some(serde_json::Value::String(value)) if Self::parse(value)? == pinned => Ok(()),
            Some(other) => Err(format!(
                "{plugin_name} format must be {} (or omitted); YAML set {other}",
                pinned.as_str()
            )),
        }
    }

    /// Omitted `format` on a source plugin. Relational snapshots and Otlp emit Arrow IPC.
    pub fn default_for_source_plugin(plugin_name: &str) -> Self {
        Self::pinned_for_source_plugin(plugin_name).unwrap_or(Self::Json)
    }

    /// Host ingest codec from a source plugin YAML `format` field.
    pub fn for_source_plugin_yaml(plugin_name: &str, configured: Option<&str>) -> Self {
        if let Some(pinned) = Self::pinned_for_source_plugin(plugin_name) {
            return pinned;
        }
        if DataSource::parse(plugin_name) == Some(DataSource::Kafka) {
            return configured
                .and_then(|value| value.parse::<KafkaSourceFormat>().ok())
                .map(Self::from_kafka_source)
                .unwrap_or(Self::Json);
        }
        configured
            .and_then(|value| Self::parse(value).ok())
            .unwrap_or(Self::Json)
    }

    /// On-disk `parquet` from File / S3 / Sftp is decoded as Arrow IPC after the
    /// source walks row groups. YAML `format: parquet` still names the files.
    pub fn ingest_wire_for_source(source: DataSource, on_disk: Self) -> Self {
        match source {
            DataSource::File | DataSource::S3 | DataSource::Sftp if on_disk == Self::Parquet => {
                Self::ArrowIpc
            }
            DataSource::AdRollAds
            | DataSource::Amqp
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
            | DataSource::Kafka
            | DataSource::Kinesis
            | DataSource::LinkedInAds
            | DataSource::MetaAds
            | DataSource::MetaInstagramAds
            | DataSource::Mongodb
            | DataSource::Motherduck
            | DataSource::Mqtt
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
            | DataSource::Sqs
            | DataSource::Statsd
            | DataSource::Stdin
            | DataSource::Stripe
            | DataSource::SumUp
            | DataSource::Websocket
            | DataSource::XAds
            | DataSource::XeroAccounting => on_disk,
        }
    }

    pub fn ingest_wire_for_plugin(plugin_name: &str, on_disk: Self) -> Self {
        match DataSource::parse(plugin_name) {
            Some(source) => Self::ingest_wire_for_source(source, on_disk),
            None => on_disk,
        }
    }

    /// Host decode after the Kafka plugin. Debezium is already JSON on the wire;
    /// Avro / CSV / XML stay the named codec.
    pub fn from_kafka_source(format: KafkaSourceFormat) -> Self {
        match format {
            KafkaSourceFormat::Avro => Self::Avro,
            KafkaSourceFormat::Csv => Self::Csv,
            KafkaSourceFormat::Xml => Self::Xml,
            KafkaSourceFormat::Json
            | KafkaSourceFormat::DebeziumJson
            | KafkaSourceFormat::DebeziumAvro => Self::Json,
        }
    }

    pub fn requires_whole_payload(self) -> bool {
        matches!(
            self,
            Self::ArrowIpc | Self::Parquet | Self::Avro | Self::Csv | Self::Xml
        )
    }

    pub fn is_text(self) -> bool {
        matches!(self, Self::Json | Self::Csv | Self::Xml)
    }

    pub fn is_schema_arrow(self) -> bool {
        matches!(self, Self::ArrowIpc | Self::Parquet | Self::Avro)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ArrowIpc => "arrow_ipc",
            Self::Parquet => "parquet",
            Self::Avro => "avro",
            Self::Csv => "csv",
            Self::Xml => "xml",
            Self::Json => "json",
        }
    }
}

impl FromStr for InputFormat {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "arrow" | "arrow_ipc" | "arrow-ipc" | "ipc" => Ok(Self::ArrowIpc),
            "parquet" => Ok(Self::Parquet),
            "avro" => Ok(Self::Avro),
            "csv" => Ok(Self::Csv),
            "xml" => Ok(Self::Xml),
            "json" | "jsonl" | "ndjson" => Ok(Self::Json),
            other => Err(format!(
                "unknown input format '{other}'. Use json, jsonl, csv, xml, parquet, avro, or arrow_ipc"
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::InputFormat;
    use crate::connect::DataSource;

    #[test]
    fn unknown_formats_fail_closed() {
        let err = InputFormat::parse("row").unwrap_err();
        assert!(err.contains("unknown input format"));
        assert!(InputFormat::parse("").unwrap_err().contains("unknown"));
        assert_eq!(InputFormat::parse("parquet").unwrap(), InputFormat::Parquet);
        assert_eq!(InputFormat::parse("avro").unwrap(), InputFormat::Avro);
        assert_eq!(InputFormat::parse("jsonl").unwrap(), InputFormat::Json);
        assert_eq!(InputFormat::from_option(None).unwrap(), InputFormat::Json);
    }

    #[test]
    fn csv_and_xml_require_whole_payloads() {
        assert!(InputFormat::ArrowIpc.requires_whole_payload());
        assert!(InputFormat::Parquet.requires_whole_payload());
        assert!(InputFormat::Avro.requires_whole_payload());
        assert!(InputFormat::Csv.requires_whole_payload());
        assert!(InputFormat::Xml.requires_whole_payload());
        assert!(!InputFormat::Json.requires_whole_payload());
        assert!(InputFormat::Parquet.is_schema_arrow());
        assert!(InputFormat::Avro.is_schema_arrow());
        assert!(InputFormat::Json.is_text());
        assert!(!InputFormat::Parquet.is_text());
    }

    #[test]
    fn omitted_otlp_format_is_arrow_ipc() {
        assert_eq!(
            InputFormat::default_for_source_plugin("Otlp"),
            InputFormat::ArrowIpc
        );
        assert_eq!(
            InputFormat::default_for_source_plugin("File"),
            InputFormat::Json
        );
    }

    #[test]
    fn omitted_relational_snapshot_format_is_arrow_ipc() {
        for plugin in [
            "Postgres",
            "Mysql",
            "Mssql",
            "DeltaLake",
            "Clickhouse",
            "Motherduck",
            "Redshift",
        ] {
            assert_eq!(
                InputFormat::default_for_source_plugin(plugin),
                InputFormat::ArrowIpc,
                "{plugin}"
            );
            assert_eq!(
                InputFormat::pinned_for_source_plugin(plugin),
                Some(InputFormat::ArrowIpc),
                "{plugin}"
            );
            InputFormat::reject_unpinned_yaml(plugin, &serde_json::json!({}))
                .unwrap_or_else(|err| panic!("{plugin}: {err}"));
            InputFormat::reject_unpinned_yaml(plugin, &serde_json::json!({"format": "arrow_ipc"}))
                .unwrap_or_else(|err| panic!("{plugin}: {err}"));
            let err =
                InputFormat::reject_unpinned_yaml(plugin, &serde_json::json!({"format": "json"}))
                    .unwrap_err();
            assert!(err.contains("arrow_ipc"), "{plugin}: {err}");
        }
    }

    #[test]
    fn file_s3_sftp_parquet_ingest_wire_is_arrow_ipc() {
        for source in [DataSource::File, DataSource::S3, DataSource::Sftp] {
            assert_eq!(
                InputFormat::ingest_wire_for_source(source, InputFormat::Parquet),
                InputFormat::ArrowIpc,
                "{source:?}"
            );
            assert_eq!(
                InputFormat::ingest_wire_for_source(source, InputFormat::Json),
                InputFormat::Json,
                "{source:?}"
            );
        }
        assert_eq!(
            InputFormat::ingest_wire_for_source(DataSource::Kafka, InputFormat::Parquet),
            InputFormat::Parquet
        );
    }

    #[test]
    fn kafka_yaml_format_is_kafka_source_format() {
        InputFormat::reject_unpinned_yaml("Kafka", &serde_json::json!({"format": "debezium_json"}))
            .unwrap();
        InputFormat::reject_unpinned_yaml("Kafka", &serde_json::json!({"format": "avro"})).unwrap();
        InputFormat::reject_unpinned_yaml("Kafka", &serde_json::json!({"format": "csv"})).unwrap();
        let err =
            InputFormat::reject_unpinned_yaml("Kafka", &serde_json::json!({"format": "parquet"}))
                .unwrap_err();
        assert!(err.contains("Kafka"), "{err}");
        InputFormat::reject_unpinned_yaml("File", &serde_json::json!({"format": "json"})).unwrap();
        let err = InputFormat::reject_unpinned_yaml(
            "File",
            &serde_json::json!({"format": "debezium_json"}),
        )
        .unwrap_err();
        assert!(err.contains("unknown input format"), "{err}");
        assert_eq!(
            InputFormat::from_kafka_source(crate::serdes::kafka_format::KafkaSourceFormat::Avro),
            InputFormat::Avro
        );
        assert_eq!(
            InputFormat::from_kafka_source(crate::serdes::kafka_format::KafkaSourceFormat::Csv),
            InputFormat::Csv
        );
        assert_eq!(
            InputFormat::from_kafka_source(crate::serdes::kafka_format::KafkaSourceFormat::Xml),
            InputFormat::Xml
        );
        assert_eq!(
            InputFormat::from_kafka_source(
                crate::serdes::kafka_format::KafkaSourceFormat::DebeziumAvro
            ),
            InputFormat::Json
        );
        let err = InputFormat::reject_unpinned_yaml("Kafka", &serde_json::json!({"format": 123}))
            .unwrap_err();
        assert!(err.contains("must be a string"), "{err}");
    }
}
