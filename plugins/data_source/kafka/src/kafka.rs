use skippr_runtime_sdk::SkipprConfig;
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use rdkafka::config::ClientConfig;
use rdkafka::consumer::{CommitMode, Consumer, StreamConsumer};
use rdkafka::message::Message;
use rdkafka::{Offset, TopicPartitionList};
use serde_derive::Deserialize;
use tokio::time::{Duration, Instant};
use tracing::{error, info};

use crate::helpers::plugin_config::PluginConfigEntry;
use crate::kafka_wire::{decode_payload, KafkaSourceFormat};
use crate::RUNNING;
use skippr_runtime_sdk::plugins::cdc::{source_capabilities, MutationKind, WalRowMeta};
use skippr_runtime_sdk::plugins::{
    DataSource, SourceCdcMode, SourceExecutionContract, SourceOnceContract,
};
use skippr_runtime_sdk::progress::OffsetKey;
use skippr_runtime_sdk::serdes::stream_mode::StreamConsumerMode;
use skippr_runtime_sdk::source_compat::{
    submit_payload_batches_durable, IngestBatch, SourceSyncContext,
};

const DEFAULT_BATCH_SIZE_BYTES: i64 = 1_048_576;
const DEFAULT_BATCH_SIZE_SECONDS: i64 = 1;

struct CommitCursor {
    topic: String,
    partition: i32,
    offset: i64,
}

#[derive(Debug, Deserialize, SkipprConfig, Clone)]
pub struct DataSourceKafkaPluginConfig {
    pub brokers: String,
    pub topic: String,
    pub group_id: Option<String>,
    pub auto_offset_reset: Option<String>,
    pub security_protocol: Option<String>,
    pub sasl_mechanism: Option<String>,
    pub sasl_username: Option<String>,
    #[skippr(secret)]
    pub sasl_password: Option<String>,
    #[serde(default)]
    pub mode: StreamConsumerMode,
    pub idle_timeout_seconds: Option<u64>,
    pub format: Option<KafkaSourceFormat>,
    pub batch_size_bytes: Option<i64>,
    pub batch_size_seconds: Option<i64>,
    #[serde(default)]
    pub cdc_mode: SourceCdcMode,
}

impl TryFrom<PluginConfigEntry> for DataSourceKafkaPluginConfig {
    type Error = String;

    fn try_from(plugin_config: PluginConfigEntry) -> Result<Self, Self::Error> {
        plugin_config.decode_for_plugin("Kafka")
    }
}

pub struct DataSourceKafkaPlugin {
    config: DataSourceKafkaPluginConfig,
}

impl DataSourceKafkaPlugin {
    pub fn with_runtime_config(config: DataSourceKafkaPluginConfig) -> Self {
        Self { config }
    }

    fn cdc_mode(&self) -> SourceCdcMode {
        self.config.cdc_mode
    }

    fn make_event_id(topic: &str, partition: i32, offset: i64) -> Vec<u8> {
        format!("{}:{}:{}", topic, partition, offset).into_bytes()
    }

    fn payload_format(&self) -> KafkaSourceFormat {
        self.config.format.unwrap_or_default()
    }

    fn batch_size_bytes(&self) -> usize {
        self.config
            .batch_size_bytes
            .unwrap_or(DEFAULT_BATCH_SIZE_BYTES)
            .max(1) as usize
    }

    fn batch_window(&self) -> Duration {
        Duration::from_secs(
            self.config
                .batch_size_seconds
                .unwrap_or(DEFAULT_BATCH_SIZE_SECONDS)
                .max(1) as u64,
        )
    }

    fn decode_debezium(
        format: KafkaSourceFormat,
        payload: &[u8],
        topic: &str,
        partition: i32,
        offset: i64,
    ) -> Result<(Vec<u8>, WalRowMeta), std::io::Error> {
        let event_id = Self::make_event_id(topic, partition, offset);
        let decoded = decode_payload(format, payload).map_err(std::io::Error::from)?;
        let (data, meta) = decoded.into_wal_row(event_id)?;
        Ok((data.into_bytes(), meta))
    }

    fn flush_pending(
        consumer: &StreamConsumer,
        ctx: &dyn SourceSyncContext,
        pending: &mut Vec<IngestBatch>,
        pending_commits: &mut BTreeMap<i32, CommitCursor>,
    ) -> Result<(), std::io::Error> {
        if pending.is_empty() {
            return Ok(());
        }
        let batches = std::mem::take(pending);
        let commits = std::mem::take(pending_commits);
        let ack = submit_payload_batches_durable(ctx, batches)?;
        if ack.origin_commit_permitted() {
            let mut tpl = TopicPartitionList::new();
            for cursor in commits.into_values() {
                tpl.add_partition_offset(
                    &cursor.topic,
                    cursor.partition,
                    Offset::Offset(cursor.offset + 1),
                )
                .map_err(|e| std::io::Error::other(e.to_string()))?;
            }
            consumer
                .commit(&tpl, CommitMode::Async)
                .map_err(|e| std::io::Error::other(format!("Kafka consumer commit failed: {e}")))?;
        }
        Ok(())
    }
}

#[async_trait]
impl DataSource for DataSourceKafkaPlugin {
    async fn sync(&mut self, ctx: Arc<dyn SourceSyncContext>) -> Result<(), std::io::Error> {
        let cdc_mode = self.cdc_mode();
        if cdc_mode == SourceCdcMode::SnapshotThenCdc {
            return Err(std::io::Error::other(
                "Kafka does not support cdc_mode=snapshot_then_cdc because it has no snapshot API; use cdc_mode=cdc_only for CDC metadata",
            ));
        }
        let cdc = cdc_mode.includes_cdc_stream();
        let format = self.payload_format();

        let group_id = self
            .config
            .group_id
            .clone()
            .unwrap_or_else(|| format!("skippr-{}", self.config.topic));
        let offset_reset = self
            .config
            .auto_offset_reset
            .as_deref()
            .unwrap_or("earliest");

        let mut kafka_config = ClientConfig::new();
        kafka_config
            .set("bootstrap.servers", &self.config.brokers)
            .set("group.id", &group_id)
            .set("auto.offset.reset", offset_reset)
            .set("enable.auto.commit", "false");

        if let Some(ref protocol) = self.config.security_protocol {
            kafka_config.set("security.protocol", protocol);
        }
        if let Some(ref mechanism) = self.config.sasl_mechanism {
            kafka_config.set("sasl.mechanism", mechanism);
        }
        if let Some(ref username) = self.config.sasl_username {
            kafka_config.set("sasl.username", username);
        }
        if let Some(ref password) = self.config.sasl_password {
            kafka_config.set("sasl.password", password);
        }

        let consumer: StreamConsumer = kafka_config
            .create()
            .map_err(|e| std::io::Error::other(e.to_string()))?;

        consumer
            .subscribe(&[&self.config.topic])
            .map_err(|e| std::io::Error::other(e.to_string()))?;

        let namespace = format!("kafka.{}", self.config.topic);
        let is_batch = self.config.mode.is_batch();
        let idle_timeout_dur = Duration::from_secs(self.config.idle_timeout_seconds.unwrap_or(5));
        let batch_bytes = self.batch_size_bytes();
        let batch_window = self.batch_window();
        let mut last_msg = Instant::now();
        let mut batch_started = Instant::now();
        let mut pending: Vec<IngestBatch> = Vec::new();
        let mut pending_bytes: usize = 0;
        let mut pending_commits: BTreeMap<i32, CommitCursor> = BTreeMap::new();

        info!(
            "Kafka: consuming from topic '{}' (mode: {}, cdc: {}, format: {})",
            self.config.topic,
            self.config.mode.as_str(),
            cdc,
            format.as_str(),
        );

        let mut stream = consumer.stream();

        while RUNNING.read().load(Ordering::SeqCst) {
            if !pending.is_empty() && batch_started.elapsed() >= batch_window {
                Self::flush_pending(&consumer, ctx.as_ref(), &mut pending, &mut pending_commits)?;
                pending_bytes = 0;
            }
            match tokio::time::timeout(Duration::from_secs(1), stream.next()).await {
                Ok(Some(Ok(msg))) => {
                    last_msg = Instant::now();
                    let payload_bytes = match msg.payload() {
                        Some(bytes) if !bytes.is_empty() => bytes.to_vec(),
                        _ => continue,
                    };
                    let offset_key = OffsetKey {
                        namespace: namespace.clone(),
                        partition: format!("{}:{}", msg.partition(), msg.offset()),
                    };
                    if format.is_text() {
                        if let Err(err) = std::str::from_utf8(&payload_bytes) {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::InvalidData,
                                format!(
                                    "Kafka format {} payload is not UTF-8: {err}",
                                    format.as_str()
                                ),
                            ));
                        }
                    }

                    let (data, decoded_meta) = if format.is_debezium() {
                        let (data, meta) = Self::decode_debezium(
                            format,
                            &payload_bytes,
                            &self.config.topic,
                            msg.partition(),
                            msg.offset(),
                        )?;
                        (data, Some(meta))
                    } else {
                        (payload_bytes, None)
                    };

                    let cdc_rows = if cdc {
                        let meta = match decoded_meta {
                            Some(meta) => meta,
                            None => {
                                let event_id = Self::make_event_id(
                                    &self.config.topic,
                                    msg.partition(),
                                    msg.offset(),
                                );
                                WalRowMeta::new(MutationKind::Insert, event_id.clone(), event_id)
                            }
                        };
                        Some(vec![meta])
                    } else {
                        None
                    };

                    let bytes = data.len();
                    if pending.is_empty() {
                        batch_started = Instant::now();
                    }
                    pending.push(IngestBatch {
                        offset_key,
                        data,
                        bytes,
                        offset_pos: None,
                        source_uri: format!(
                            "kafka://{}/{}",
                            self.config.brokers, self.config.topic
                        ),
                        namespace: Some(namespace.clone()),
                        cdc_rows,
                    });
                    pending_bytes = pending_bytes.saturating_add(bytes);
                    pending_commits.insert(
                        msg.partition(),
                        CommitCursor {
                            topic: msg.topic().to_string(),
                            partition: msg.partition(),
                            offset: msg.offset(),
                        },
                    );
                    if pending_bytes >= batch_bytes {
                        Self::flush_pending(
                            &consumer,
                            ctx.as_ref(),
                            &mut pending,
                            &mut pending_commits,
                        )?;
                        pending_bytes = 0;
                    }
                }
                Ok(Some(Err(e))) => {
                    error!("Kafka consumer error: {}", e);
                }
                Ok(None) => break,
                Err(_) => {
                    if is_batch && last_msg.elapsed() > idle_timeout_dur {
                        info!("Kafka batch mode: idle timeout reached, exiting");
                        break;
                    }
                }
            }
        }

        Self::flush_pending(&consumer, ctx.as_ref(), &mut pending, &mut pending_commits)?;

        Ok(())
    }

    fn execution_contract(&self) -> SourceExecutionContract {
        let once = if self.config.mode.is_batch() {
            SourceOnceContract::PluginIdleBounded
        } else {
            SourceOnceContract::HostIdleBounded
        };
        SourceExecutionContract::configurable_cdc(
            self.cdc_mode(),
            &source_capabilities::KAFKA,
            once,
        )
    }
}

#[cfg(test)]
mod persist_before_commit_tests {
    #[test]
    fn kafka_waits_for_wal_persist_before_commit() {
        let src = include_str!("kafka.rs");
        let impl_src = src.split("#[cfg(test)]").next().expect("impl");
        assert!(impl_src.contains("submit_payload_batches_durable"));
        assert!(impl_src.contains("origin_commit_permitted"));
        let commit = impl_src.find("CommitMode::Async").expect("commit");
        let submit = impl_src
            .rfind("submit_payload_batches_durable")
            .expect("durable submit");
        let gate = impl_src
            .find("origin_commit_permitted")
            .expect("origin gate");
        assert!(
            submit < gate && gate < commit,
            "Kafka must persist WAL and only commit when origin_commit_permitted"
        );
        assert!(
            impl_src.contains("Kafka consumer commit failed"),
            "Kafka consumer commit must fail closed"
        );
        assert!(
            !impl_src.contains("Kafka commit error:"),
            "Kafka must not swallow consumer commit errors"
        );
        assert!(!impl_src.contains("as_deref() == Some(\"batch\")"));
        assert!(impl_src.contains("mode.is_batch()"));
        assert!(impl_src.contains("skippr_runtime_sdk::serdes::stream_mode::StreamConsumerMode"));
        assert!(!impl_src
            .contains("kafka_wire::{decode_payload, KafkaSourceFormat, StreamConsumerMode}"));
    }

    #[test]
    fn debezium_envelope_fails_closed() {
        use crate::kafka_wire::{decode_payload, KafkaSourceFormat};
        let err = decode_payload(
            KafkaSourceFormat::DebeziumJson,
            br#"{"op":"x","after":{"id":1}}"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("unknown Debezium op"));
        let err = decode_payload(KafkaSourceFormat::DebeziumJson, b"not-json").unwrap_err();
        assert!(err.to_string().contains("Debezium JSON envelope"));
        let decoded = decode_payload(
            KafkaSourceFormat::DebeziumJson,
            br#"{"op":"c","after":{"id":1},"source":{"txId":"42"}}"#,
        )
        .unwrap();
        assert_eq!(
            decoded
                .source_transaction_id
                .as_deref()
                .map(|b| std::str::from_utf8(b).unwrap()),
            Some("42")
        );
        let (data, meta) = decoded.into_wal_row(b"e".to_vec()).unwrap();
        assert!(data.contains("\"id\":1"));
        assert_eq!(
            meta.source_transaction_id.as_deref(),
            Some(b"42".as_slice())
        );
    }

    #[test]
    fn format_is_the_only_payload_key() {
        let src = include_str!("kafka.rs");
        let impl_src = src.split("#[cfg(test)]").next().expect("impl");
        assert!(
            !impl_src.contains("debezium_format"),
            "Kafka source and sink share KafkaSourceFormat; the bool is gone"
        );
        assert!(
            !impl_src.contains("wire_format"),
            "YAML format is the payload codec; the extra key is gone"
        );
        assert!(impl_src.contains("KafkaSourceFormat"));
        assert!(!impl_src.contains("KafkaWireFormat"));
    }
}
