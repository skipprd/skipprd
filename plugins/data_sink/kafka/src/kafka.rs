use crate::helpers::configuration::DataSinkPluginConfig;
use crate::kafka_wire::{
    assert_flat_schema, batch_rows_json, debezium_avro_schema_text, encode_row, topic_for,
    value_subject, DebeziumSource, EncodeRow, KafkaSinkFormat, WireRecord, LINGER_MS,
    MAX_INFLIGHT_DELIVERIES, MAX_PRODUCERS, PRODUCER_BATCH_SIZE_BYTES,
};
use async_trait::async_trait;
use datafusion::arrow::record_batch::RecordBatch;
use datafusion::execution::SendableRecordBatchStream;
use futures::stream::FuturesUnordered;
use futures::StreamExt;
use rdkafka::config::ClientConfig;
use rdkafka::error::{KafkaError, RDKafkaErrorCode};
use rdkafka::message::{Header, OwnedHeaders};
use rdkafka::producer::{DeliveryFuture, FutureProducer, FutureRecord, Producer};
use rdkafka::util::Timeout;
use serde_derive::Deserialize;
use skippr_runtime_sdk::plugins::cdc::{MutationKind, WalRowMeta};
use skippr_runtime_sdk::plugins::{
    AtLeastOnceMessageDelivery, DataSink, GroupedBatchReader, GroupedSinkWriteContext,
    SinkWriteContext, SinkWriteOutcome,
};
use skippr_runtime_sdk::SkipprConfig;
use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};
use tracing::info;

const INIT_TXN_TIMEOUT: Timeout = Timeout::After(Duration::from_secs(10));
const QUEUE_FULL_BACKOFF: Duration = Duration::from_millis(5);

#[derive(Debug, Deserialize, SkipprConfig, Clone)]
pub struct DataSinkKafkaPluginConfig {
    pub brokers: String,
    pub topic: Option<String>,
    pub topic_prefix: Option<String>,
    pub format: Option<KafkaSinkFormat>,
    pub schema_registry_url: Option<String>,
    pub security_protocol: Option<String>,
    pub sasl_mechanism: Option<String>,
    pub sasl_username: Option<String>,
    #[skippr(secret)]
    pub sasl_password: Option<String>,
}

impl TryFrom<DataSinkPluginConfig> for DataSinkKafkaPluginConfig {
    type Error = String;

    fn try_from(entry: DataSinkPluginConfig) -> Result<Self, Self::Error> {
        entry.decode_for_plugin("Kafka")
    }
}

impl DataSinkKafkaPluginConfig {
    fn payload_format(&self) -> KafkaSinkFormat {
        self.format.unwrap_or_default()
    }

    fn topic_prefix(&self) -> &str {
        self.topic_prefix.as_deref().unwrap_or("skippr")
    }
}

#[async_trait]
trait KafkaTxn: Send {
    async fn begin(&mut self, compaction_id: &str) -> io::Result<()>;
    async fn send(&mut self, record: WireRecord) -> io::Result<()>;
    async fn commit(&mut self) -> io::Result<()>;
    async fn abort(&mut self) -> io::Result<()>;
    async fn partition_count(&mut self, topic: &str) -> io::Result<i32>;
}

#[async_trait]
trait KafkaFactory: Send + Sync {
    async fn open(&self, table: &str) -> io::Result<Box<dyn KafkaTxn>>;
}

struct SlotState {
    producer: Arc<Mutex<Box<dyn KafkaTxn>>>,
    last_used: u64,
    refcount: usize,
}

struct ProducerPool {
    factory: Arc<dyn KafkaFactory>,
    slots: Arc<std::sync::Mutex<HashMap<String, SlotState>>>,
    clock: AtomicU64,
    leases: Arc<Semaphore>,
    /// Kafka fences a live producer when a second `init_transactions` runs on
    /// the same `transactional.id`. Open is therefore one-at-a-time; the table
    /// slot is the sole owner of that id.
    open_lock: tokio::sync::Mutex<()>,
}

struct ProducerLease {
    producer: Arc<Mutex<Box<dyn KafkaTxn>>>,
    table: String,
    slots: Arc<std::sync::Mutex<HashMap<String, SlotState>>>,
    _permit: OwnedSemaphorePermit,
}

impl Drop for ProducerLease {
    fn drop(&mut self) {
        if let Ok(mut slots) = self.slots.lock() {
            if let Some(slot) = slots.get_mut(&self.table) {
                slot.refcount = slot.refcount.saturating_sub(1);
            }
        }
    }
}

impl ProducerLease {
    async fn lock(&self) -> tokio::sync::MutexGuard<'_, Box<dyn KafkaTxn>> {
        self.producer.lock().await
    }
}

impl ProducerPool {
    fn new(factory: Arc<dyn KafkaFactory>) -> Self {
        Self {
            factory,
            slots: Arc::new(std::sync::Mutex::new(HashMap::new())),
            clock: AtomicU64::new(1),
            leases: Arc::new(Semaphore::new(MAX_PRODUCERS)),
            open_lock: tokio::sync::Mutex::new(()),
        }
    }

    fn lease(
        &self,
        table: &str,
        producer: Arc<Mutex<Box<dyn KafkaTxn>>>,
        permit: OwnedSemaphorePermit,
    ) -> ProducerLease {
        ProducerLease {
            producer,
            table: table.to_string(),
            slots: Arc::clone(&self.slots),
            _permit: permit,
        }
    }

    fn bump_existing(&self, table: &str) -> io::Result<Option<Arc<Mutex<Box<dyn KafkaTxn>>>>> {
        let mut slots = self
            .slots
            .lock()
            .map_err(|_| io::Error::other("Kafka producer pool lock"))?;
        let now = self.clock.fetch_add(1, Ordering::Relaxed);
        match slots.get_mut(table) {
            Some(slot) => {
                slot.refcount = slot.refcount.saturating_add(1);
                slot.last_used = now;
                Ok(Some(Arc::clone(&slot.producer)))
            }
            None => Ok(None),
        }
    }

    fn evict_idle_if_full(slots: &mut HashMap<String, SlotState>) -> io::Result<()> {
        if slots.len() < MAX_PRODUCERS {
            return Ok(());
        }
        let victim = slots
            .iter()
            .filter(|(_, slot)| slot.refcount == 0)
            .min_by_key(|(_, slot)| slot.last_used)
            .map(|(name, _)| name.clone());
        match victim {
            Some(name) => {
                slots.remove(&name);
                Ok(())
            }
            None => Err(io::Error::other(
                "Kafka producer pool has no idle slot to evict; lease accounting bug",
            )),
        }
    }

    fn insert_exclusive(
        &self,
        table: &str,
        producer: Arc<Mutex<Box<dyn KafkaTxn>>>,
    ) -> io::Result<()> {
        let mut slots = self
            .slots
            .lock()
            .map_err(|_| io::Error::other("Kafka producer pool lock"))?;
        if slots.contains_key(table) {
            return Err(io::Error::other(format!(
                "Kafka producer pool opened a second producer for table {table}"
            )));
        }
        if slots.len() >= MAX_PRODUCERS {
            return Err(io::Error::other(
                "Kafka producer pool is full after open; lease accounting bug",
            ));
        }
        let now = self.clock.fetch_add(1, Ordering::Relaxed);
        slots.insert(
            table.to_string(),
            SlotState {
                producer,
                last_used: now,
                refcount: 1,
            },
        );
        Ok(())
    }

    async fn for_table(&self, table: &str) -> io::Result<ProducerLease> {
        let permit = self
            .leases
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| io::Error::other("Kafka producer lease semaphore closed"))?;
        if let Some(producer) = self.bump_existing(table)? {
            return Ok(self.lease(table, producer, permit));
        }
        let _open = self.open_lock.lock().await;
        if let Some(producer) = self.bump_existing(table)? {
            return Ok(self.lease(table, producer, permit));
        }
        {
            let mut slots = self
                .slots
                .lock()
                .map_err(|_| io::Error::other("Kafka producer pool lock"))?;
            Self::evict_idle_if_full(&mut slots)?;
        }
        let opened = self.factory.open(table).await?;
        let producer = Arc::new(Mutex::new(opened));
        self.insert_exclusive(table, Arc::clone(&producer))?;
        Ok(self.lease(table, producer, permit))
    }
}

struct RdkafkaFactory {
    config: DataSinkKafkaPluginConfig,
    buffer_name: String,
}

#[async_trait]
impl KafkaFactory for RdkafkaFactory {
    async fn open(&self, table: &str) -> io::Result<Box<dyn KafkaTxn>> {
        let config = self.config.clone();
        let transactional_id = transactional_id(&self.buffer_name, table);
        let handle =
            tokio::task::spawn_blocking(move || open_rdkafka_producer(config, transactional_id));
        handle
            .await
            .map_err(|err| io::Error::other(err.to_string()))?
    }
}

fn open_rdkafka_producer(
    config: DataSinkKafkaPluginConfig,
    transactional_id: String,
) -> io::Result<Box<dyn KafkaTxn>> {
    let format = config.payload_format();
    let mut kafka_config = ClientConfig::new();
    kafka_config
        .set("bootstrap.servers", &config.brokers)
        .set("transactional.id", &transactional_id)
        .set("enable.idempotence", "true")
        .set("acks", "all")
        .set("linger.ms", LINGER_MS.to_string())
        .set("batch.size", PRODUCER_BATCH_SIZE_BYTES.to_string())
        .set("compression.type", format.compression())
        .set("max.in.flight.requests.per.connection", "5");
    apply_sasl(&mut kafka_config, &config);
    let producer: FutureProducer = kafka_config
        .create()
        .map_err(|err| io::Error::other(err.to_string()))?;
    producer
        .init_transactions(INIT_TXN_TIMEOUT)
        .map_err(|err| io::Error::other(err.to_string()))?;
    Ok(Box::new(RdkafkaTxn {
        producer,
        inflight: FuturesUnordered::new(),
    }))
}

fn apply_sasl(kafka_config: &mut ClientConfig, config: &DataSinkKafkaPluginConfig) {
    if let Some(ref protocol) = config.security_protocol {
        kafka_config.set("security.protocol", protocol);
    }
    if let Some(ref mechanism) = config.sasl_mechanism {
        kafka_config.set("sasl.mechanism", mechanism);
    }
    if let Some(ref username) = config.sasl_username {
        kafka_config.set("sasl.username", username);
    }
    if let Some(ref password) = config.sasl_password {
        kafka_config.set("sasl.password", password);
    }
}

/// One Kafka `transactional.id` per table. Concurrent compact sessions MUST
/// share the pooled producer; a second `init_transactions` on this id fences
/// the live producer and the plugin child dies on Broken pipe.
fn transactional_id(buffer: &str, table: &str) -> String {
    let raw = format!("skippr.{buffer}.{table}");
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(249)
        .collect()
}

struct RdkafkaTxn {
    producer: FutureProducer,
    inflight: FuturesUnordered<DeliveryFuture>,
}

#[async_trait]
impl KafkaTxn for RdkafkaTxn {
    async fn begin(&mut self, _compaction_id: &str) -> io::Result<()> {
        self.flush_inflight().await?;
        let producer = self.producer.clone();
        tokio::task::spawn_blocking(move || {
            producer
                .begin_transaction()
                .map_err(|err| io::Error::other(err.to_string()))
        })
        .await
        .map_err(|err| io::Error::other(err.to_string()))?
    }

    async fn send(&mut self, record: WireRecord) -> io::Result<()> {
        loop {
            while self.inflight.len() >= MAX_INFLIGHT_DELIVERIES {
                self.await_one_delivery().await?;
            }
            match enqueue_record(&self.producer, &record) {
                Ok(delivery) => {
                    self.inflight.push(delivery);
                    return Ok(());
                }
                Err(EnqueueError::QueueFull) => {
                    self.producer.poll(Duration::from_millis(0));
                    tokio::time::sleep(QUEUE_FULL_BACKOFF).await;
                }
                Err(EnqueueError::Other(err)) => return Err(err),
            }
        }
    }

    async fn commit(&mut self) -> io::Result<()> {
        self.flush_inflight().await?;
        let producer = self.producer.clone();
        tokio::task::spawn_blocking(move || {
            producer
                .commit_transaction(INIT_TXN_TIMEOUT)
                .map_err(|err| io::Error::other(err.to_string()))
        })
        .await
        .map_err(|err| io::Error::other(err.to_string()))?
    }

    async fn abort(&mut self) -> io::Result<()> {
        self.inflight = FuturesUnordered::new();
        let producer = self.producer.clone();
        tokio::task::spawn_blocking(move || {
            producer
                .abort_transaction(INIT_TXN_TIMEOUT)
                .map_err(|err| io::Error::other(err.to_string()))
        })
        .await
        .map_err(|err| io::Error::other(err.to_string()))?
    }

    async fn partition_count(&mut self, topic: &str) -> io::Result<i32> {
        let producer = self.producer.clone();
        let topic = topic.to_string();
        tokio::task::spawn_blocking(move || {
            let meta = producer
                .client()
                .fetch_metadata(Some(topic.as_str()), INIT_TXN_TIMEOUT)
                .map_err(|err| io::Error::other(err.to_string()))?;
            let found = meta
                .topics()
                .iter()
                .find(|entry| entry.name() == topic)
                .ok_or_else(|| io::Error::other(format!("Kafka metadata missing topic {topic}")))?;
            let n = i32::try_from(found.partitions().len()).map_err(|_| {
                io::Error::other(format!(
                    "Kafka topic {topic} partition count does not fit i32"
                ))
            })?;
            if n <= 0 {
                return Err(io::Error::other(format!(
                    "Kafka topic {topic} has no partitions"
                )));
            }
            Ok(n)
        })
        .await
        .map_err(|err| io::Error::other(err.to_string()))?
    }
}

impl RdkafkaTxn {
    async fn flush_inflight(&mut self) -> io::Result<()> {
        while let Some(result) = self.inflight.next().await {
            delivery_result(result)?;
        }
        Ok(())
    }

    async fn await_one_delivery(&mut self) -> io::Result<()> {
        match self.inflight.next().await {
            Some(result) => delivery_result(result),
            None => Ok(()),
        }
    }
}

fn delivery_result<E: std::fmt::Display>(
    result: Result<rdkafka::producer::future_producer::OwnedDeliveryResult, E>,
) -> io::Result<()> {
    match result {
        Ok(Ok(_)) => Ok(()),
        Ok(Err((err, _))) => Err(io::Error::other(err.to_string())),
        Err(err) => Err(io::Error::other(format!("Kafka delivery cancelled: {err}"))),
    }
}

enum EnqueueError {
    QueueFull,
    Other(io::Error),
}

fn enqueue_record(
    producer: &FutureProducer,
    record: &WireRecord,
) -> Result<DeliveryFuture, EnqueueError> {
    let mut headers = OwnedHeaders::new();
    for (key, value) in &record.headers {
        headers = headers.insert(Header {
            key,
            value: Some(value.as_slice()),
        });
    }
    let mut future = FutureRecord::to(&record.topic)
        .payload(&record.payload)
        .key(&record.key)
        .headers(headers);
    if let Some(partition) = record.partition {
        future = future.partition(partition);
    }
    match producer.send_result(future) {
        Ok(delivery) => Ok(delivery),
        Err((KafkaError::MessageProduction(RDKafkaErrorCode::QueueFull), _)) => {
            Err(EnqueueError::QueueFull)
        }
        Err((err, _)) => Err(EnqueueError::Other(io::Error::other(err.to_string()))),
    }
}

pub struct DataSinkKafkaPlugin {
    config: DataSinkKafkaPluginConfig,
    pool: ProducerPool,
    http: reqwest::Client,
    avro_ids: Mutex<HashMap<String, u32>>,
    partition_counts: Mutex<HashMap<String, i32>>,
}

skippr_runtime_sdk::declare_sink_spec!(
    KafkaSinkSpec,
    DataSinkKafkaPlugin,
    skippr_runtime_sdk::plugins::cdc::sink_capabilities::KAFKA,
    skippr_runtime_sdk::plugins::AtLeastOnceMessageDelivery
);

impl DataSinkKafkaPlugin {
    pub async fn new_with_config(
        buffer_name: String,
        config: DataSinkKafkaPluginConfig,
    ) -> io::Result<Self> {
        let format = config.payload_format();
        if format == KafkaSinkFormat::DebeziumAvro && config.schema_registry_url.is_none() {
            return Err(io::Error::other(
                "debezium_avro requires schema_registry_url",
            ));
        }
        let factory = Arc::new(RdkafkaFactory {
            config: config.clone(),
            buffer_name,
        });
        Ok(Self {
            config,
            pool: ProducerPool::new(factory),
            http: reqwest::Client::new(),
            avro_ids: Mutex::new(HashMap::new()),
            partition_counts: Mutex::new(HashMap::new()),
        })
    }

    #[cfg(test)]
    fn with_factory(config: DataSinkKafkaPluginConfig, factory: Arc<dyn KafkaFactory>) -> Self {
        Self {
            config,
            pool: ProducerPool::new(factory),
            http: reqwest::Client::new(),
            avro_ids: Mutex::new(HashMap::new()),
            partition_counts: Mutex::new(HashMap::new()),
        }
    }

    async fn write_stream(
        &self,
        mut stream: SendableRecordBatchStream,
        mut ctx: WriteCtx<'_>,
    ) -> io::Result<()> {
        let format = self.config.payload_format();
        let namespace = ctx.namespace;
        if namespace.is_empty() {
            return Err(io::Error::other(
                "Kafka sink requires a non-empty namespace",
            ));
        }
        let topic = topic_for(
            format,
            self.config.topic_prefix(),
            namespace,
            self.config.topic.as_deref(),
        );
        if ctx.compaction_id.is_empty() {
            return Err(io::Error::other(
                "Kafka sink requires a WAL compaction_id to begin a transaction",
            ));
        }
        let schema_id = self.avro_schema_id(format, &topic).await?;
        let lease = self.pool.for_table(namespace).await?;
        let mut session = lease.lock().await;
        let num_partitions = self
            .cached_partition_count(session.as_mut(), &topic)
            .await?;
        ctx.num_partitions = Some(num_partitions);
        let result = self
            .publish_grouped(
                session.as_mut(),
                &mut stream,
                format,
                &topic,
                schema_id,
                &ctx,
            )
            .await;
        match result {
            Ok(count) => {
                info!(
                    "Kafka: committed {count} messages on topic '{topic}' txn={}",
                    ctx.compaction_id
                );
                Ok(())
            }
            Err(err) => {
                let _ = session.abort().await;
                Err(err)
            }
        }
    }

    async fn cached_partition_count(
        &self,
        session: &mut dyn KafkaTxn,
        topic: &str,
    ) -> io::Result<i32> {
        {
            let cache = self.partition_counts.lock().await;
            if let Some(&count) = cache.get(topic) {
                return Ok(count);
            }
        }
        match session.partition_count(topic).await {
            Ok(count) => {
                self.partition_counts
                    .lock()
                    .await
                    .insert(topic.to_string(), count);
                Ok(count)
            }
            Err(err) => {
                self.partition_counts.lock().await.remove(topic);
                Err(err)
            }
        }
    }

    async fn publish_grouped(
        &self,
        session: &mut dyn KafkaTxn,
        stream: &mut SendableRecordBatchStream,
        format: KafkaSinkFormat,
        topic: &str,
        schema_id: Option<i32>,
        ctx: &WriteCtx<'_>,
    ) -> io::Result<u64> {
        let mut count = 0u64;
        let mut row_offset = 0usize;
        let mut current_tx: Option<Option<Vec<u8>>> = None;
        let mut seen_named: HashSet<Vec<u8>> = HashSet::new();

        while let Some(batch_result) = stream.next().await {
            let batch = batch_result.map_err(|err| io::Error::other(err.to_string()))?;
            assert_flat_schema(&batch.schema())?;
            if !ctx.rows.is_empty() && row_offset.saturating_add(batch.num_rows()) > ctx.rows.len()
            {
                return Err(io::Error::other(format!(
                    "Kafka CDC rows {} do not cover arrow batch at offset {row_offset} ({} rows)",
                    ctx.rows.len(),
                    batch.num_rows()
                )));
            }
            for row_idx in 0..batch.num_rows() {
                let sliced = batch.slice(row_idx, 1);
                let json_rows = batch_rows_json(&sliced)?;
                let after = json_rows
                    .into_iter()
                    .next()
                    .ok_or_else(|| io::Error::other("Kafka Arrow JSON encode produced no row"))?;
                let meta = ctx.row_meta(row_offset + row_idx)?;
                let tx_id = named_tx_id(meta);
                if current_tx.as_ref().map(|open_id| open_id.as_deref()) != Some(tx_id) {
                    if let Some(id) = tx_id {
                        if seen_named.contains(id) {
                            return Err(io::Error::other(
                                "Kafka sink refused interleaved source_transaction_id; rows must be contiguous per source transaction",
                            ));
                        }
                        seen_named.insert(id.to_vec());
                    }
                    if current_tx.is_some() {
                        session.commit().await?;
                    }
                    session.begin(ctx.compaction_id).await?;
                    current_tx = Some(tx_id.map(ToOwned::to_owned));
                }
                let mutation = meta.map(|m| m.mutation).unwrap_or(MutationKind::Insert);
                let before = match meta {
                    Some(meta) => before_json(meta)?,
                    None => None,
                };
                let after_ref = match mutation {
                    MutationKind::Delete => None,
                    _ => Some(&after),
                };
                let before_ref = before.as_ref().or(match mutation {
                    MutationKind::Delete => Some(&after),
                    _ => None,
                });
                let (schema, table) = crate::kafka_wire::split_namespace(ctx.namespace);
                let ts_ms = event_ts_ms(ctx.wal_time)?;
                let source =
                    DebeziumSource::skippr(ctx.namespace.to_string(), schema, table, ts_ms);
                let record = encode_row(
                    format,
                    topic.to_string(),
                    EncodeRow {
                        mutation,
                        after: after_ref,
                        before: before_ref,
                        key_fields: ctx.key_fields,
                        ts_ms,
                        source,
                        compaction_id: Some(ctx.compaction_id),
                        event_id: meta.map(|m| m.event_id.as_slice()),
                        source_transaction_id: meta
                            .and_then(|m| m.source_transaction_id.as_deref()),
                        schema: Some(&batch.schema()),
                        schema_id,
                        num_partitions: ctx.num_partitions,
                        arrow_row: (format == KafkaSinkFormat::Avro).then_some(&sliced),
                    },
                )?;
                session.send(record).await?;
                count = count.saturating_add(1);
            }
            row_offset = row_offset.saturating_add(batch.num_rows());
        }
        if !ctx.rows.is_empty() && row_offset != ctx.rows.len() {
            return Err(io::Error::other(format!(
                "Kafka CDC rows {} do not match arrow rows {row_offset}",
                ctx.rows.len()
            )));
        }
        if current_tx.is_some() {
            session.commit().await?;
        }
        Ok(count)
    }

    async fn avro_schema_id(
        &self,
        format: KafkaSinkFormat,
        topic: &str,
    ) -> io::Result<Option<i32>> {
        if format != KafkaSinkFormat::DebeziumAvro {
            return Ok(None);
        }
        let url = self
            .config
            .schema_registry_url
            .as_deref()
            .ok_or_else(|| io::Error::other("debezium_avro requires schema_registry_url"))?;
        let schema = debezium_avro_schema_text();
        let subject = value_subject(topic);
        {
            let cache = self.avro_ids.lock().await;
            if let Some(&id) = cache.get(&subject) {
                return Ok(Some(id as i32));
            }
        }
        let id = register_schema_http(&self.http, url, &subject, schema).await?;
        let cached = u32::try_from(id)
            .map_err(|_| io::Error::other(format!("schema registry id {id} does not fit u32")))?;
        self.avro_ids.lock().await.insert(subject, cached);
        Ok(Some(id))
    }
}

struct WriteCtx<'a> {
    namespace: &'a str,
    compaction_id: &'a str,
    key_fields: &'a [String],
    rows: &'a [WalRowMeta],
    num_partitions: Option<i32>,
    wal_time: Option<i64>,
}

impl<'a> WriteCtx<'a> {
    fn from_sink_ctx(ctx: &'a SinkWriteContext<'_>, key_fields: &'a [String]) -> io::Result<Self> {
        let namespace = ctx
            .wal_refs
            .first()
            .map(|r| r.namespace.as_str())
            .or_else(|| ctx.source_contract.map(|c| c.namespace.as_str()))
            .unwrap_or("");
        if namespace.is_empty() {
            return Err(io::Error::other(
                "Kafka sink requires a non-empty namespace",
            ));
        }
        let wal_time = ctx.wal_refs.first().and_then(|r| r.time);
        Ok(Self {
            namespace,
            compaction_id: ctx.compaction_id.as_str(),
            key_fields,
            rows: ctx
                .cdc_ctx
                .map(|c| c.part_meta.rows.as_slice())
                .unwrap_or(&[]),
            num_partitions: None,
            wal_time,
        })
    }

    fn row_meta(&self, idx: usize) -> io::Result<Option<&WalRowMeta>> {
        if self.rows.is_empty() {
            return Ok(None);
        }
        self.rows.get(idx).map(Some).ok_or_else(|| {
            io::Error::other(format!(
                "Kafka CDC metadata has {} rows; arrow row {idx} is out of range",
                self.rows.len()
            ))
        })
    }
}

fn named_tx_id(meta: Option<&WalRowMeta>) -> Option<&[u8]> {
    meta.and_then(|m| m.source_transaction_id.as_deref())
        .filter(|id| !id.is_empty())
}

fn key_fields_from_ctx(ctx: &SinkWriteContext<'_>) -> Vec<String> {
    ctx.source_contract
        .map(|c| {
            c.primary_key
                .iter()
                .map(|path| path.dotted())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
}

fn before_json(meta: &WalRowMeta) -> io::Result<Option<serde_json::Value>> {
    let Some(before) = meta.before.as_ref() else {
        return Ok(None);
    };
    if before.row.is_empty() {
        return Ok(None);
    }
    serde_json::from_slice(&before.row)
        .map(Some)
        .map_err(|err| io::Error::other(format!("Kafka before-image JSON: {err}")))
}

fn event_ts_ms(wal_time: Option<i64>) -> io::Result<i64> {
    let ts = wal_time
        .filter(|t| *t > 0)
        .ok_or_else(|| io::Error::other("Kafka sink row has no WAL event time"))?;
    ts.checked_mul(1_000)
        .ok_or_else(|| io::Error::other("WAL event time overflow converting seconds to ms"))
}

async fn register_schema_http(
    client: &reqwest::Client,
    url: &str,
    subject: &str,
    schema: &str,
) -> io::Result<i32> {
    let endpoint = format!(
        "{}/subjects/{}/versions",
        url.trim_end_matches('/'),
        subject
    );
    let body = serde_json::json!({ "schema": schema });
    let response = client
        .post(endpoint)
        .json(&body)
        .send()
        .await
        .map_err(|err| io::Error::other(err.to_string()))?;
    let status = response.status();
    let text = response
        .text()
        .await
        .map_err(|err| io::Error::other(err.to_string()))?;
    if !status.is_success() {
        return Err(io::Error::other(format!("schema registry {status} {text}")));
    }
    let value: serde_json::Value =
        serde_json::from_str(&text).map_err(|err| io::Error::other(err.to_string()))?;
    value
        .get("id")
        .and_then(|id| id.as_i64())
        .and_then(|id| i32::try_from(id).ok())
        .ok_or_else(|| io::Error::other("schema registry response missing id"))
}

#[async_trait]
impl DataSink for DataSinkKafkaPlugin {
    async fn sync(
        &self,
        _stream: SendableRecordBatchStream,
        _filename: String,
        _cdc_ctx: Option<&skippr_runtime_sdk::plugins::cdc::SyncContext>,
    ) -> Result<(), std::io::Error> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Kafka sink requires sync_with_context so a WAL compaction_id can bound the transaction",
        ))
    }

    async fn sync_with_context(
        &self,
        stream: SendableRecordBatchStream,
        ctx: SinkWriteContext<'_>,
    ) -> Result<(), std::io::Error> {
        ctx.validate_grouped::<AtLeastOnceMessageDelivery>()
            .map_err(|error| io::Error::new(io::ErrorKind::Unsupported, error))?;
        let keys = key_fields_from_ctx(&ctx);
        let write = WriteCtx::from_sink_ctx(&ctx, keys.as_slice())?;
        self.write_stream(stream, write).await
    }

    async fn sync_grouped(
        &self,
        mut reader: GroupedBatchReader,
        ctx: GroupedSinkWriteContext<'_>,
    ) -> Result<SinkWriteOutcome, std::io::Error> {
        if ctx.grouping_key.namespace.is_empty() {
            return Err(io::Error::other(
                "Kafka sink requires a non-empty namespace",
            ));
        }
        let schema = reader.schema();
        while let Some(chunk) = reader.next_chunk().await? {
            let chunk_cdc = ctx.chunk_cdc_context(&chunk)?;
            if let Some(cdc) = chunk_cdc.as_ref() {
                if cdc.part_meta.kind == skippr_runtime_sdk::plugins::cdc::WalPartKind::Cdc
                    && cdc.part_meta.rows.len() as u64 != chunk.rows
                {
                    return Err(io::Error::other(format!(
                        "Kafka CDC rows {} do not match chunk arrow rows {}",
                        cdc.part_meta.rows.len(),
                        chunk.rows
                    )));
                }
            }
            let chunk_ctx = ctx.chunk_sink_write_context_with_cdc(
                chunk.chunk_index,
                chunk.chunk_index == 0 && chunk.final_chunk,
                chunk_cdc.as_ref(),
            );
            chunk_ctx
                .validate_grouped::<AtLeastOnceMessageDelivery>()
                .map_err(|error| io::Error::new(io::ErrorKind::Unsupported, error))?;
            let keys = key_fields_from_ctx(&chunk_ctx);
            let mut write = WriteCtx::from_sink_ctx(&chunk_ctx, keys.as_slice())?;
            write.namespace = ctx.grouping_key.namespace.as_str();
            write.compaction_id = chunk_ctx.compaction_id.as_str();
            self.write_stream(chunk.into_stream(schema.clone()), write)
                .await?;
        }
        Ok(SinkWriteOutcome::Applied)
    }

    fn capability(&self) -> &'static skippr_runtime_sdk::plugins::cdc::SinkCapability {
        &skippr_runtime_sdk::plugins::cdc::sink_capabilities::KAFKA
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kafka_wire::{
        decode_payload, encode_tx_id, kafka_murmur2, partition_for_key, KafkaSinkFormat,
        KafkaSourceFormat, MemorySchemaRegistry, MAX_PRODUCERS,
    };
    use arrow::{
        array::Int64Array,
        datatypes::{DataType, Field, Schema},
    };
    use datafusion::{
        arrow::datatypes::SchemaRef, error::DataFusionError, physical_plan::RecordBatchStream,
    };
    use skippr_runtime_sdk::{
        plugins::cdc::{MutationKind, SyncContext, WalPartMeta, WalRowMeta},
        protocol::RuntimeWalPartRef,
    };
    use std::{
        pin::Pin,
        sync::atomic::{AtomicUsize, Ordering},
        task::{Context, Poll},
    };

    struct TestBatchStream {
        schema: SchemaRef,
        batches: std::vec::IntoIter<RecordBatch>,
    }

    impl futures::Stream for TestBatchStream {
        type Item = Result<RecordBatch, DataFusionError>;

        fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Poll::Ready(self.batches.next().map(Ok))
        }
    }

    impl RecordBatchStream for TestBatchStream {
        fn schema(&self) -> SchemaRef {
            Arc::clone(&self.schema)
        }
    }

    fn batch(values: &[i64]) -> RecordBatch {
        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
        RecordBatch::try_new(schema, vec![Arc::new(Int64Array::from(values.to_vec()))]).unwrap()
    }

    fn stream(values: &[i64]) -> SendableRecordBatchStream {
        let batch = batch(values);
        Box::pin(TestBatchStream {
            schema: batch.schema(),
            batches: vec![batch].into_iter(),
        })
    }

    #[derive(Default)]
    struct FakeLog {
        ops: Vec<String>,
        records: Vec<WireRecord>,
        fail_send: bool,
    }

    struct FakeTxn {
        log: Arc<Mutex<FakeLog>>,
    }

    #[async_trait]
    impl KafkaTxn for FakeTxn {
        async fn begin(&mut self, compaction_id: &str) -> io::Result<()> {
            self.log
                .lock()
                .await
                .ops
                .push(format!("begin:{compaction_id}"));
            Ok(())
        }

        async fn send(&mut self, record: WireRecord) -> io::Result<()> {
            let mut log = self.log.lock().await;
            if log.fail_send {
                return Err(io::Error::other("injected send failure"));
            }
            log.ops.push("send".to_string());
            log.records.push(record);
            Ok(())
        }

        async fn commit(&mut self) -> io::Result<()> {
            self.log.lock().await.ops.push("commit".to_string());
            Ok(())
        }

        async fn abort(&mut self) -> io::Result<()> {
            self.log.lock().await.ops.push("abort".to_string());
            Ok(())
        }

        async fn partition_count(&mut self, _topic: &str) -> io::Result<i32> {
            Ok(8)
        }
    }

    struct FakeFactory {
        log: Arc<Mutex<FakeLog>>,
        opens: AtomicUsize,
        open_hold: Option<Arc<tokio::sync::Mutex<()>>>,
    }

    impl FakeFactory {
        fn new(log: Arc<Mutex<FakeLog>>) -> Arc<Self> {
            Arc::new(Self {
                log,
                opens: AtomicUsize::new(0),
                open_hold: None,
            })
        }
    }

    #[async_trait]
    impl KafkaFactory for FakeFactory {
        async fn open(&self, _table: &str) -> io::Result<Box<dyn KafkaTxn>> {
            self.opens.fetch_add(1, Ordering::SeqCst);
            if let Some(hold) = &self.open_hold {
                let _gate = hold.lock().await;
            }
            Ok(Box::new(FakeTxn {
                log: Arc::clone(&self.log),
            }))
        }
    }

    fn plugin(format: KafkaSinkFormat, factory: Arc<dyn KafkaFactory>) -> DataSinkKafkaPlugin {
        DataSinkKafkaPlugin::with_factory(
            DataSinkKafkaPluginConfig {
                brokers: "127.0.0.1:9092".to_string(),
                topic: None,
                topic_prefix: Some("dbserver1".to_string()),
                format: Some(format),
                schema_registry_url: None,
                security_protocol: None,
                sasl_mechanism: None,
                sasl_username: None,
                sasl_password: None,
            },
            factory,
        )
    }

    fn wal_ref(namespace: &str) -> RuntimeWalPartRef {
        RuntimeWalPartRef {
            segment_id: "seg".to_string(),
            source: "wal".to_string(),
            start: 0,
            len: 1,
            sink_ref: "kafka".to_string(),
            namespace: namespace.to_string(),
            partition: "0".to_string(),
            time: Some(1_700_000_000),
            schema_fingerprint: "fp".to_string(),
            cdc_meta_hash: None,
        }
    }

    fn write_ctx<'a>(
        compaction_id: &'a str,
        _namespace: &'a str,
        wal_refs: &'a [RuntimeWalPartRef],
        cdc: Option<&'a skippr_runtime_sdk::plugins::cdc::SyncContext>,
    ) -> SinkWriteContext<'a> {
        SinkWriteContext {
            filename: "part".to_string(),
            compaction_id: compaction_id.to_string(),
            idempotency_key: compaction_id.to_string(),
            wal_refs: wal_refs.to_vec(),
            write_semantics: skippr_runtime_sdk::plugins::SinkWriteSemantics::AtLeastOnce,
            schema_fingerprint: "fp".to_string(),
            cdc_ctx: cdc,
            source_contract: None,
            sync_phase: skippr_runtime_sdk::plugins::cdc::SyncPhase::LiveCdc,
        }
    }

    fn row_meta(event: &str, tx: Option<&[u8]>) -> WalRowMeta {
        let mut meta = WalRowMeta::new(MutationKind::Insert, event.as_bytes().to_vec(), vec![1]);
        if let Some(tx) = tx {
            meta = meta.with_source_transaction_id(tx.to_vec());
        }
        meta
    }

    fn cdc(rows: Vec<WalRowMeta>) -> SyncContext {
        let n = rows.len() as u64;
        let ties = (0..n).map(|i| (1u64, 0u32, i)).collect();
        SyncContext {
            part_meta: WalPartMeta::cdc(rows, n).unwrap(),
            contract: None,
            ties,
        }
    }

    #[tokio::test]
    async fn grouped_write_is_one_kafka_transaction() {
        let log = Arc::new(Mutex::new(FakeLog::default()));
        let factory = FakeFactory::new(Arc::clone(&log));
        let sink = plugin(KafkaSinkFormat::DebeziumJson, factory);
        let refs = vec![wal_ref("public.orders")];
        let ctx = write_ctx("wal-commit-1", "public.orders", &refs, None);
        sink.sync_with_context(stream(&[1, 2, 3]), ctx)
            .await
            .unwrap();
        let log = log.lock().await;
        assert_eq!(
            log.ops,
            vec![
                "begin:wal-commit-1".to_string(),
                "send".to_string(),
                "send".to_string(),
                "send".to_string(),
                "commit".to_string()
            ]
        );
        assert_eq!(log.records.len(), 3);
        assert_eq!(log.records[0].topic, "dbserver1.public.orders");
        assert_eq!(
            log.records[0].partition,
            Some(partition_for_key(&log.records[0].key, 8).unwrap())
        );
        let decoded =
            decode_payload(KafkaSourceFormat::DebeziumJson, &log.records[0].payload).unwrap();
        assert_eq!(decoded.mutation, MutationKind::Insert);
        assert_eq!(decoded.row.get("id").and_then(|v| v.as_i64()), Some(1));
        assert_eq!(
            decoded
                .source_transaction_id
                .as_deref()
                .map(|b| std::str::from_utf8(b).unwrap()),
            Some("wal-commit-1")
        );
        assert_eq!(decoded.ts_ms, Some(1_700_000_000_000));
    }

    #[tokio::test]
    async fn source_tx_id_groups_contiguous_rows() {
        let log = Arc::new(Mutex::new(FakeLog::default()));
        let factory = FakeFactory::new(Arc::clone(&log));
        let sink = plugin(KafkaSinkFormat::Json, factory);
        let refs = vec![wal_ref("public.orders")];
        let cdc_ctx = cdc(vec![
            row_meta("e1", Some(b"tx-a")),
            row_meta("e2", Some(b"tx-a")),
            row_meta("e3", Some(b"tx-b")),
        ]);
        let ctx = write_ctx("wal-commit-1", "public.orders", &refs, Some(&cdc_ctx));
        sink.sync_with_context(stream(&[1, 2, 3]), ctx)
            .await
            .unwrap();
        let log = log.lock().await;
        assert_eq!(
            log.ops,
            vec![
                "begin:wal-commit-1".to_string(),
                "send".to_string(),
                "send".to_string(),
                "commit".to_string(),
                "begin:wal-commit-1".to_string(),
                "send".to_string(),
                "commit".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn interleaved_source_tx_id_fails_closed() {
        let log = Arc::new(Mutex::new(FakeLog::default()));
        let factory = FakeFactory::new(log);
        let sink = plugin(KafkaSinkFormat::Json, factory);
        let refs = vec![wal_ref("public.orders")];
        let cdc_ctx = cdc(vec![
            row_meta("e1", Some(b"tx-a")),
            row_meta("e2", Some(b"tx-b")),
            row_meta("e3", Some(b"tx-a")),
        ]);
        let ctx = write_ctx("wal-commit-1", "public.orders", &refs, Some(&cdc_ctx));
        let err = sink
            .sync_with_context(stream(&[1, 2, 3]), ctx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("interleaved"));
    }

    #[tokio::test]
    async fn send_failure_aborts_transaction() {
        let log = Arc::new(Mutex::new(FakeLog {
            fail_send: true,
            ..FakeLog::default()
        }));
        let factory = FakeFactory::new(Arc::clone(&log));
        let sink = plugin(KafkaSinkFormat::Json, factory);
        let refs = vec![wal_ref("public.orders")];
        let ctx = write_ctx("wal-commit-2", "public.orders", &refs, None);
        let err = sink.sync_with_context(stream(&[1]), ctx).await.unwrap_err();
        assert!(err.to_string().contains("injected send failure"));
        let log = log.lock().await;
        assert_eq!(
            log.ops,
            vec!["begin:wal-commit-2".to_string(), "abort".to_string()]
        );
    }

    #[tokio::test]
    async fn missing_compaction_id_fails_closed() {
        let log = Arc::new(Mutex::new(FakeLog::default()));
        let factory = FakeFactory::new(log);
        let sink = plugin(KafkaSinkFormat::Json, factory);
        let refs = vec![wal_ref("public.orders")];
        let mut ctx = write_ctx("idem", "public.orders", &refs, None);
        ctx.compaction_id.clear();
        let err = sink.sync_with_context(stream(&[1]), ctx).await.unwrap_err();
        assert!(err.to_string().contains("compaction_id"));
    }

    #[tokio::test]
    async fn empty_namespace_fails_closed() {
        let log = Arc::new(Mutex::new(FakeLog::default()));
        let factory = FakeFactory::new(log);
        let sink = plugin(KafkaSinkFormat::Json, factory);
        let refs = vec![wal_ref("")];
        let ctx = write_ctx("c", "", &refs, None);
        let err = sink.sync_with_context(stream(&[1]), ctx).await.unwrap_err();
        assert!(err.to_string().contains("namespace"));
    }

    #[tokio::test]
    async fn producer_pool_reuses_table_and_evicts_idle_lru() {
        let log = Arc::new(Mutex::new(FakeLog::default()));
        let factory = FakeFactory::new(Arc::clone(&log));
        let sink = plugin(KafkaSinkFormat::Json, factory.clone());
        for i in 0..MAX_PRODUCERS {
            let ns = format!("public.t{i}");
            let refs = vec![wal_ref(&ns)];
            let ctx = write_ctx("c", &ns, &refs, None);
            sink.sync_with_context(stream(&[i as i64]), ctx)
                .await
                .unwrap();
        }
        assert_eq!(factory.opens.load(Ordering::SeqCst), MAX_PRODUCERS);
        let ns = "public.t0";
        let refs = vec![wal_ref(ns)];
        let ctx = write_ctx("c2", ns, &refs, None);
        sink.sync_with_context(stream(&[99]), ctx).await.unwrap();
        assert_eq!(factory.opens.load(Ordering::SeqCst), MAX_PRODUCERS);
        let ns = "public.overflow";
        let refs = vec![wal_ref(ns)];
        let ctx = write_ctx("c3", ns, &refs, None);
        sink.sync_with_context(stream(&[1]), ctx).await.unwrap();
        assert_eq!(factory.opens.load(Ordering::SeqCst), MAX_PRODUCERS + 1);
    }

    #[tokio::test]
    async fn producer_pool_single_flights_open_per_table() {
        let hold = Arc::new(tokio::sync::Mutex::new(()));
        let gate = hold.lock().await;
        let factory = Arc::new(FakeFactory {
            log: Arc::new(Mutex::new(FakeLog::default())),
            opens: AtomicUsize::new(0),
            open_hold: Some(Arc::clone(&hold)),
        });
        let sink = Arc::new(plugin(KafkaSinkFormat::Json, factory.clone()));
        let barrier = Arc::new(tokio::sync::Barrier::new(MAX_PRODUCERS + 1));
        let mut tasks = Vec::with_capacity(MAX_PRODUCERS);
        for i in 0..MAX_PRODUCERS {
            let sink = Arc::clone(&sink);
            let barrier = Arc::clone(&barrier);
            tasks.push(tokio::spawn(async move {
                barrier.wait().await;
                let compaction_id = format!("c{i}");
                let refs = vec![wal_ref("public.lineitem")];
                let ctx = write_ctx(&compaction_id, "public.lineitem", &refs, None);
                sink.sync_with_context(stream(&[i as i64]), ctx).await
            }));
        }
        barrier.wait().await;
        while factory.opens.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        for _ in 0..64 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            factory.opens.load(Ordering::SeqCst),
            1,
            "concurrent compact sessions must not init_transactions twice on skippr.{{buffer}}.{{table}}"
        );
        drop(gate);
        for task in tasks {
            task.await.unwrap().unwrap();
        }
        assert_eq!(factory.opens.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn transactional_id_is_one_per_table() {
        assert_eq!(
            transactional_id("output", "postgres_lineitem"),
            "skippr.output.postgres_lineitem"
        );
        assert_eq!(
            transactional_id("output", "public.orders"),
            "skippr.output.public.orders"
        );
        assert_ne!(
            transactional_id("output", "lineitem"),
            transactional_id("output", "orders")
        );
    }

    #[test]
    fn pk_hash_keeps_per_key_partition() {
        let a = partition_for_key(br#"{"id":1}"#, 8).unwrap();
        let b = partition_for_key(br#"{"id":1}"#, 8).unwrap();
        let c = partition_for_key(br#"{"id":2}"#, 8).unwrap();
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(kafka_murmur2(b"key") as u32, kafka_murmur2(b"key") as u32);
        assert!(partition_for_key(b"k", 0).is_err());
    }

    #[test]
    fn before_json_propagates_parse_errors() {
        let meta = WalRowMeta::new(MutationKind::Update, b"e".to_vec(), vec![1]).with_before(
            skippr_runtime_sdk::plugins::cdc::BeforeImage {
                key: b"k".to_vec(),
                row: b"not-json".to_vec(),
            },
        );
        let err = before_json(&meta).unwrap_err();
        assert!(err.to_string().contains("before-image JSON"));
    }

    #[test]
    fn debezium_json_roundtrip_and_unknown_op_fails() {
        let after = serde_json::json!({"id": 7, "name": "n"});
        let source = DebeziumSource::skippr(
            "dbserver1".to_string(),
            "public".to_string(),
            "orders".to_string(),
            1,
        );
        let encoded = encode_row(
            KafkaSinkFormat::DebeziumJson,
            "dbserver1.public.orders".to_string(),
            EncodeRow {
                mutation: MutationKind::Update,
                after: Some(&after),
                before: Some(&serde_json::json!({"id": 7, "name": "old"})),
                key_fields: &["id".to_string()],
                ts_ms: 42,
                source,
                compaction_id: Some("tx-9"),
                event_id: Some(b"e1"),
                source_transaction_id: Some(b"pg-12"),
                schema: None,
                schema_id: None,
                num_partitions: Some(8),
                arrow_row: None,
            },
        )
        .unwrap();
        assert_eq!(
            encoded.partition,
            Some(partition_for_key(&encoded.key, 8).unwrap())
        );
        let decoded = decode_payload(KafkaSourceFormat::DebeziumJson, &encoded.payload).unwrap();
        assert_eq!(decoded.mutation, MutationKind::Update);
        assert_eq!(decoded.row.get("name").and_then(|v| v.as_str()), Some("n"));
        assert_eq!(
            decoded
                .source_transaction_id
                .as_deref()
                .map(|b| std::str::from_utf8(b).unwrap()),
            Some("pg-12")
        );
        let err = crate::kafka_wire::decode_debezium_json(r#"{"op":"x","after":{}}"#).unwrap_err();
        assert!(err.to_string().contains("unknown Debezium op"));
        let err = crate::kafka_wire::decode_debezium_json("not-json").unwrap_err();
        assert!(err.to_string().contains("Debezium JSON envelope"));
    }

    #[test]
    fn binary_source_tx_id_is_hex_on_the_wire() {
        let after = serde_json::json!({"id": 1});
        let source =
            DebeziumSource::skippr("db".to_string(), "public".to_string(), "t".to_string(), 1);
        let raw = [0x00u8, 0x01, 0xff];
        let encoded = encode_row(
            KafkaSinkFormat::DebeziumJson,
            "db.public.t".to_string(),
            EncodeRow {
                mutation: MutationKind::Insert,
                after: Some(&after),
                before: None,
                key_fields: &["id".to_string()],
                ts_ms: 1,
                source,
                compaction_id: Some("c"),
                event_id: None,
                source_transaction_id: Some(&raw),
                schema: None,
                schema_id: None,
                num_partitions: Some(4),
                arrow_row: None,
            },
        )
        .unwrap();
        assert_eq!(
            encoded.partition,
            Some(partition_for_key(&encoded.key, 4).unwrap())
        );
        let decoded = decode_payload(KafkaSourceFormat::DebeziumJson, &encoded.payload).unwrap();
        assert_eq!(
            decoded
                .source_transaction_id
                .as_deref()
                .map(|b| std::str::from_utf8(b).unwrap()),
            Some(encode_tx_id(&raw).as_str())
        );
        assert_eq!(encode_tx_id(&raw), "0001ff");
        assert_eq!(encode_tx_id(b"pg-12"), "pg-12");
    }

    #[test]
    fn debezium_avro_roundtrip_uses_confluent_framing() {
        let registry = MemorySchemaRegistry::new();
        let id = registry
            .register("t-value", debezium_avro_schema_text())
            .unwrap();
        let after = serde_json::json!({"id": 1});
        let source =
            DebeziumSource::skippr("db".to_string(), "public".to_string(), "t".to_string(), 1);
        let encoded = encode_row(
            KafkaSinkFormat::DebeziumAvro,
            "db.public.t".to_string(),
            EncodeRow {
                mutation: MutationKind::Insert,
                after: Some(&after),
                before: None,
                key_fields: &["id".to_string()],
                ts_ms: 1,
                source,
                compaction_id: Some("c"),
                event_id: None,
                source_transaction_id: None,
                schema: None,
                schema_id: Some(id),
                num_partitions: None,
                arrow_row: None,
            },
        )
        .unwrap();
        assert_eq!(encoded.payload[0], 0);
        let decoded = decode_payload(KafkaSourceFormat::DebeziumAvro, &encoded.payload).unwrap();
        assert_eq!(decoded.row.get("id").and_then(|v| v.as_i64()), Some(1));
    }

    #[test]
    fn avro_ocf_roundtrip() {
        let batch = batch(&[5]);
        let after = &batch_rows_json(&batch).unwrap()[0];
        let sliced = batch.slice(0, 1);
        let source = DebeziumSource::skippr("n".to_string(), String::new(), "t".to_string(), 0);
        let encoded = encode_row(
            KafkaSinkFormat::Avro,
            "skippr.t".to_string(),
            EncodeRow {
                mutation: MutationKind::Insert,
                after: Some(after),
                before: None,
                key_fields: &["id".to_string()],
                ts_ms: 1,
                source,
                compaction_id: Some("c"),
                event_id: None,
                source_transaction_id: None,
                schema: Some(&batch.schema()),
                schema_id: None,
                num_partitions: None,
                arrow_row: Some(&sliced),
            },
        )
        .unwrap();
        let decoded = decode_payload(KafkaSourceFormat::Avro, &encoded.payload).unwrap();
        assert_eq!(decoded.row.get("id").and_then(|v| v.as_i64()), Some(5));
    }

    #[test]
    fn event_ts_ms_multiplies_epoch_seconds() {
        assert_eq!(event_ts_ms(Some(1_700_000_000)).unwrap(), 1_700_000_000_000);
        assert!(event_ts_ms(Some(i64::MAX)).is_err());
        assert!(event_ts_ms(None)
            .unwrap_err()
            .to_string()
            .contains("WAL event time"));
        assert!(event_ts_ms(Some(0))
            .unwrap_err()
            .to_string()
            .contains("WAL event time"));
        assert!(include_str!("kafka.rs").contains("checked_mul(1_000)"));
    }

    #[test]
    fn linger_is_fixed_code_constant() {
        assert_eq!(LINGER_MS, 5);
        assert_eq!(PRODUCER_BATCH_SIZE_BYTES, 1_048_576);
        assert_eq!(MAX_INFLIGHT_DELIVERIES, 4096);
        assert_eq!(KafkaSinkFormat::DebeziumJson.compression(), "lz4");
        assert_eq!(KafkaSinkFormat::DebeziumAvro.compression(), "zstd");
    }
}
