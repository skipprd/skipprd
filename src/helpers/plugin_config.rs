use std::collections::HashMap;
use std::str::FromStr;

use serde::de::DeserializeOwned;
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::serdes::input_format::InputFormat;
use crate::serdes::output_format::OutputFormat;

/// Host-owned keys in a plugin YAML/JSON block. Plugins never see these.
const HOST_PLUGIN_CONFIG_KEYS: &[&str] = &["version"];

/// One JSON decode for host YAML (after `to_string`) and runtime IPC envelopes.
pub fn decode_plugin_config_json<T: DeserializeOwned>(
    plugin_name: &str,
    json: &str,
) -> Result<T, String> {
    serde_json::from_str(json)
        .map_err(|err| format!("Failed to decode config for plugin '{plugin_name}': {err}"))
}

pub fn config_without_host_pins(config: &Value) -> Value {
    match config {
        Value::Object(map) => {
            let mut filtered = map.clone();
            for key in HOST_PLUGIN_CONFIG_KEYS {
                filtered.remove(*key);
            }
            Value::Object(filtered)
        }
        other => other.clone(),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PluginConfigEntry {
    pub plugin_name: String,
    pub config: Value,
}

impl PluginConfigEntry {
    pub fn plugin_name(&self) -> Option<String> {
        Some(self.plugin_name.clone())
    }

    pub fn input_format(&self) -> InputFormat {
        InputFormat::for_source_plugin_yaml(
            &self.plugin_name,
            self.string_field("format").as_deref(),
        )
    }

    pub fn resolved_output_format(
        &self,
        pipeline: crate::pipeline_type::PipelineType,
        source: Option<InputFormat>,
    ) -> Result<Option<OutputFormat>, String> {
        match crate::plugins::cdc::sink_capabilities::by_name(&self.plugin_name) {
            Some(capability) => {
                capability.resolve_format(self.string_field("format").as_deref(), pipeline, source)
            }
            None => Ok(None),
        }
    }

    pub fn format(&self, pipeline: crate::pipeline_type::PipelineType) -> String {
        if crate::connect::DataSink::parse(&self.plugin_name)
            == Some(crate::connect::DataSink::Kafka)
        {
            return match self.string_field("format").as_deref() {
                None | Some("") => crate::serdes::kafka_format::KafkaSinkFormat::Json
                    .as_str()
                    .to_string(),
                Some(raw) => crate::serdes::kafka_format::KafkaSinkFormat::from_str(raw)
                    .map(|format| format.as_str().to_string())
                    .unwrap_or_else(|err| err),
            };
        }
        if crate::connect::DataSink::parse(&self.plugin_name).is_some() {
            return match self.resolved_output_format(pipeline, None) {
                Ok(Some(format)) => format.to_string(),
                Ok(None) | Err(_) => String::new(),
            };
        }
        self.input_format().as_str().to_string()
    }

    pub fn batch_size_bytes(&self) -> Option<i64> {
        self.i64_field("batch_size_bytes")
    }

    pub fn batch_size_seconds(&self) -> Option<i64> {
        self.i64_field("batch_size_seconds")
    }

    pub fn version(&self) -> Option<String> {
        self.string_field("version")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    }

    pub fn config_for_plugin(&self) -> Value {
        config_without_host_pins(&self.config)
    }

    pub fn deserialize<T: DeserializeOwned>(&self) -> Result<T, String> {
        let json = serde_json::to_string(&self.config_for_plugin()).map_err(|err| {
            format!(
                "Failed to encode config for plugin '{}': {}",
                self.plugin_name, err
            )
        })?;
        decode_plugin_config_json(&self.plugin_name, &json)
    }

    pub fn decode_for_plugin<T: DeserializeOwned>(&self, expected: &str) -> Result<T, String> {
        if self.plugin_name != expected {
            return Err(format!(
                "config targets plugin '{}' but '{}' was expected",
                self.plugin_name, expected
            ));
        }
        self.deserialize()
    }

    pub fn with_json_field(mut self, key: &str, value: Value) -> Self {
        match &mut self.config {
            Value::Object(map) => {
                map.insert(key.to_string(), value);
            }
            Value::Null => {
                let mut map = Map::new();
                map.insert(key.to_string(), value);
                self.config = Value::Object(map);
            }
            Value::Array(_) | Value::Bool(_) | Value::Number(_) | Value::String(_) => {
                let mut map = Map::new();
                map.insert(key.to_string(), value);
                self.config = Value::Object(map);
            }
        }
        self
    }

    fn string_field(&self, key: &str) -> Option<String> {
        self.config
            .as_object()
            .and_then(|config| config.get(key))
            .and_then(Value::as_str)
            .map(str::to_string)
    }

    fn i64_field(&self, key: &str) -> Option<i64> {
        self.config.as_object().and_then(|config| {
            config.get(key).and_then(|value| match value {
                Value::Number(num) => num.as_i64(),
                Value::String(raw) => raw.parse::<i64>().ok(),
                _ => None,
            })
        })
    }
}

impl Serialize for PluginConfigEntry {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(1))?;
        map.serialize_entry(&self.plugin_name, &self.config)?;
        map.end()
    }
}

impl<'de> Deserialize<'de> for PluginConfigEntry {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let map = HashMap::<String, Value>::deserialize(deserializer)?;
        plugin_entry_from_map(map, &[])
            .map_err(|err| <D::Error as serde::de::Error>::custom(err.to_string()))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct DataSinkEntry {
    pub config: PluginConfigEntry,
}

impl Serialize for DataSinkEntry {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(1))?;
        map.serialize_entry(&self.config.plugin_name, &self.config.config)?;
        map.end()
    }
}

impl<'de> Deserialize<'de> for DataSinkEntry {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let map = HashMap::<String, Value>::deserialize(deserializer)?;
        if map.contains_key("schema_sink") {
            return Err(<D::Error as serde::de::Error>::custom(
                "unknown field `schema_sink`; dest schema is the data plugin",
            ));
        }
        let config = plugin_entry_from_map(map, &[])
            .map_err(|err| <D::Error as serde::de::Error>::custom(err.to_string()))?;
        Ok(Self { config })
    }
}

fn plugin_entry_from_map(
    map: HashMap<String, Value>,
    reserved_keys: &[&str],
) -> Result<PluginConfigEntry, String> {
    let plugin_entries: Vec<(String, Value)> = map
        .into_iter()
        .filter(|(key, _)| !reserved_keys.contains(&key.as_str()))
        .collect();
    match plugin_entries.as_slice() {
        [(plugin_name, config)] => Ok(PluginConfigEntry {
            plugin_name: plugin_name.clone(),
            config: config.clone(),
        }),
        [] => Err("Expected exactly one plugin entry but found none".to_string()),
        _ => Err("Expected exactly one plugin entry but found multiple".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::serdes::input_format::InputFormat;
    use crate::serdes::output_format::OutputFormat;

    use super::PluginConfigEntry;

    #[test]
    fn version_reads_optional_plugin_field() {
        let entry = PluginConfigEntry {
            plugin_name: "Athena".to_string(),
            config: json!({
                "version": "0.1.1",
                "s3_bucket": "bucket"
            }),
        };

        assert_eq!(entry.version().as_deref(), Some("0.1.1"));
    }

    #[test]
    fn deserialize_strips_host_version_pin() {
        let entry = PluginConfigEntry {
            plugin_name: skippr_iceberg_catalog::SkipprLakeConfig::PLUGIN_NAME.to_string(),
            config: json!({
                "version": "0.2.6",
                "warehouse": "file:///tmp/warehouse",
                "catalog_table": "cat",
                "object_store": { "type": "file" },
                "table_namespace": "bronze"
            }),
        };

        let cfg: skippr_iceberg_catalog::SkipprLakeConfig = entry
            .deserialize()
            .expect("YAML version is a host pin, not a SkipprLake field");
        assert_eq!(cfg.catalog_table, "cat");
        assert_eq!(entry.version().as_deref(), Some("0.2.6"));
    }

    #[test]
    fn version_ignores_blank_values() {
        let entry = PluginConfigEntry {
            plugin_name: "Athena".to_string(),
            config: json!({
                "version": "   "
            }),
        };

        assert_eq!(entry.version(), None);
    }

    #[test]
    fn file_s3_sftp_parquet_yaml_stays_on_disk_parquet() {
        for plugin in ["File", "S3", "Sftp"] {
            let entry = PluginConfigEntry {
                plugin_name: plugin.to_string(),
                config: serde_json::json!({ "format": "parquet" }),
            };
            assert_eq!(entry.input_format(), InputFormat::Parquet, "{plugin}");
            assert_eq!(
                InputFormat::ingest_wire_for_plugin(plugin, entry.input_format()),
                InputFormat::ArrowIpc,
                "{plugin}"
            );
        }
    }

    #[test]
    fn omitted_otlp_format_is_arrow_ipc() {
        let entry = PluginConfigEntry {
            plugin_name: "Otlp".to_string(),
            config: serde_json::json!({
                "listen_address_grpc": "0.0.0.0:4317",
                "listen_address_http": "0.0.0.0:4318",
                "signals": ["logs"]
            }),
        };
        assert_eq!(entry.input_format(), InputFormat::ArrowIpc);
        assert_eq!(
            entry.format(crate::pipeline_type::PipelineType::Ingest),
            "arrow_ipc"
        );
    }

    #[test]
    fn relational_yaml_format_json_is_rejected() {
        for plugin in [
            "Postgres",
            "Mysql",
            "Mssql",
            "DeltaLake",
            "Clickhouse",
            "Motherduck",
            "Redshift",
        ] {
            let entry = PluginConfigEntry {
                plugin_name: plugin.to_string(),
                config: serde_json::json!({ "format": "json" }),
            };
            let err = InputFormat::reject_unpinned_yaml(&entry.plugin_name, &entry.config)
                .expect_err(plugin);
            assert!(err.contains("arrow_ipc"), "{plugin}: {err}");
            assert_eq!(entry.input_format(), InputFormat::ArrowIpc, "{plugin}");
        }
    }

    #[test]
    fn skipprlake_does_not_accept_format() {
        let src = include_str!("plugin_config.rs");
        assert!(
            !src.contains("is_plugin_name(name) => \"parquet\""),
            "SkipprLake must not default format to parquet"
        );
        let entry = PluginConfigEntry {
            plugin_name: skippr_iceberg_catalog::SkipprLakeConfig::PLUGIN_NAME.to_string(),
            config: serde_json::json!({
                "warehouse": "file:///tmp/warehouse",
                "catalog_table": "cat",
                "object_store": { "type": "file" },
                "table_namespace": "bronze"
            }),
        };
        assert_eq!(
            entry
                .resolved_output_format(crate::pipeline_type::PipelineType::Ingest, None)
                .unwrap(),
            None
        );
        assert_eq!(entry.format(crate::pipeline_type::PipelineType::Ingest), "");
    }

    #[test]
    fn athena_defaults_parquet_and_rejects_jsonl() {
        let entry = PluginConfigEntry {
            plugin_name: crate::plugins::cdc::sink_capabilities::ATHENA
                .name
                .to_string(),
            config: serde_json::json!({
                "s3_bucket": "output",
                "s3_prefix": "warehouse",
                "athena_workgroup_name": "primary",
                "athena_results_s3_bucket": "results"
            }),
        };
        assert_eq!(
            entry
                .resolved_output_format(crate::pipeline_type::PipelineType::Ingest, None)
                .unwrap(),
            Some(OutputFormat::Parquet)
        );

        let parquet = PluginConfigEntry {
            plugin_name: crate::plugins::cdc::sink_capabilities::ATHENA
                .name
                .to_string(),
            config: serde_json::json!({ "format": "parquet" }),
        };
        assert_eq!(
            parquet
                .resolved_output_format(crate::pipeline_type::PipelineType::Ingest, None)
                .unwrap(),
            Some(OutputFormat::Parquet)
        );

        let rejected = PluginConfigEntry {
            plugin_name: crate::plugins::cdc::sink_capabilities::ATHENA
                .name
                .to_string(),
            config: serde_json::json!({ "format": "jsonl" }),
        };
        let err = rejected
            .resolved_output_format(crate::pipeline_type::PipelineType::Ingest, None)
            .unwrap_err();
        assert!(err.contains("does not support format 'jsonl'"));
    }

    #[test]
    fn kafka_host_wire_follows_source_format() {
        for (format, expected) in [
            ("json", InputFormat::Json),
            ("debezium_json", InputFormat::Json),
            ("debezium_avro", InputFormat::Json),
            ("avro", InputFormat::Avro),
            ("csv", InputFormat::Csv),
            ("xml", InputFormat::Xml),
        ] {
            let entry = PluginConfigEntry {
                plugin_name: "Kafka".to_string(),
                config: serde_json::json!({ "format": format }),
            };
            assert_eq!(entry.input_format(), expected, "{format}");
        }
        let omitted = PluginConfigEntry {
            plugin_name: "Kafka".to_string(),
            config: serde_json::json!({}),
        };
        assert_eq!(omitted.input_format(), InputFormat::Json);
        let prod = include_str!("plugin_config.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production source");
        assert!(prod.contains("InputFormat::for_source_plugin_yaml"));
        assert!(!prod.contains("if self.plugin_name == \"Kafka\""));
        assert!(prod.contains("decode_plugin_config_json"));
        assert!(!prod.contains("serde_json::from_value(config)"));
    }

    #[test]
    fn kafka_sink_metrics_format_is_kafka_sink_format() {
        let avro = PluginConfigEntry {
            plugin_name: crate::plugins::cdc::sink_capabilities::KAFKA
                .name
                .to_string(),
            config: serde_json::json!({ "format": "avro" }),
        };
        assert_eq!(
            avro.format(crate::pipeline_type::PipelineType::Ingest),
            "avro"
        );
        assert_eq!(
            avro.resolved_output_format(crate::pipeline_type::PipelineType::Ingest, None)
                .unwrap(),
            Some(OutputFormat::Jsonl)
        );
        let omitted = PluginConfigEntry {
            plugin_name: crate::plugins::cdc::sink_capabilities::KAFKA
                .name
                .to_string(),
            config: serde_json::json!({}),
        };
        assert_eq!(
            omitted.format(crate::pipeline_type::PipelineType::Ingest),
            "json"
        );
    }

    #[test]
    fn athena_iceberg_does_not_accept_format() {
        let entry = PluginConfigEntry {
            plugin_name: crate::plugins::cdc::sink_capabilities::ATHENA_ICEBERG
                .name
                .to_string(),
            config: serde_json::json!({
                "warehouse": "s3://lake/",
                "glue_database_name": "analytics",
                "athena_workgroup_name": "primary",
                "athena_results_s3_bucket": "results"
            }),
        };
        assert_eq!(
            entry
                .resolved_output_format(crate::pipeline_type::PipelineType::Ingest, None)
                .unwrap(),
            None
        );
        assert_eq!(entry.format(crate::pipeline_type::PipelineType::Ingest), "");
    }

    #[test]
    fn duckdb_does_not_accept_format() {
        let entry = PluginConfigEntry {
            plugin_name: crate::plugins::cdc::sink_capabilities::DUCKDB
                .name
                .to_string(),
            config: serde_json::json!({
                "warehouse": "file:///tmp/lake",
                "table_namespace": "bronze"
            }),
        };
        assert_eq!(
            entry
                .resolved_output_format(crate::pipeline_type::PipelineType::Ingest, None)
                .unwrap(),
            None
        );
        assert_eq!(entry.format(crate::pipeline_type::PipelineType::Ingest), "");
    }

    #[test]
    fn file_omitted_format_is_parquet() {
        let entry = PluginConfigEntry {
            plugin_name: "File".to_string(),
            config: json!({}),
        };
        assert_eq!(
            entry
                .resolved_output_format(crate::pipeline_type::PipelineType::Ingest, None)
                .unwrap(),
            Some(OutputFormat::Parquet)
        );
    }

    #[test]
    fn file_accepts_jsonl() {
        let entry = PluginConfigEntry {
            plugin_name: "File".to_string(),
            config: json!({ "format": "jsonl" }),
        };
        assert_eq!(
            entry
                .resolved_output_format(crate::pipeline_type::PipelineType::Ingest, None)
                .unwrap(),
            Some(OutputFormat::Jsonl)
        );
    }

    #[test]
    fn file_copy_csv_format_follows_pipeline_type() {
        let entry = PluginConfigEntry {
            plugin_name: "File".to_string(),
            config: json!({ "format": "csv" }),
        };
        assert_eq!(
            entry.format(crate::pipeline_type::PipelineType::Copy),
            "csv"
        );
        assert_eq!(entry.format(crate::pipeline_type::PipelineType::Ingest), "");
        assert_eq!(
            entry
                .resolved_output_format(crate::pipeline_type::PipelineType::Copy, None)
                .unwrap(),
            Some(OutputFormat::Csv)
        );
    }

    #[test]
    fn postgres_rejects_configured_format() {
        let entry = PluginConfigEntry {
            plugin_name: "Postgres".to_string(),
            config: json!({ "format": "jsonl" }),
        };
        let err = entry
            .resolved_output_format(crate::pipeline_type::PipelineType::Ingest, None)
            .unwrap_err();
        assert!(err.contains("writes rows into tables"));
        assert!(err.contains("Remove `format: jsonl`"));
    }

    #[test]
    fn schema_sink_on_a_data_sink_fails_load() {
        let err = serde_yaml::from_str::<super::DataSinkEntry>(
            "schema_sink: schema_sinks.lake\nDuckdb:\n  warehouse: file:///tmp/w\n  table_namespace: main\n",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("unknown field `schema_sink`"), "{err}");
    }
}
