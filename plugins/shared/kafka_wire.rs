//! One Kafka payload codec for the source and the sink.
//!
//! Sink YAML `format` is [`KafkaSinkFormat`]. Source YAML `format` is
//! [`KafkaSourceFormat`], which wraps the sink codecs plus source-only `csv` /
//! `xml`. Illegal sink formats cannot be constructed.

use std::sync::OnceLock;

use arrow::array::RecordBatch;
use arrow::datatypes::{DataType, SchemaRef};
use serde_derive::{Deserialize as DeriveDeserialize, Serialize as DeriveSerialize};
use skippr_runtime_sdk::plugins::cdc::{BeforeImage, MutationKind, WalRowMeta};
use skippr_runtime_sdk::serdes::avro;

/// Producer batching. Fixed in code; not an env knob.
pub const LINGER_MS: i32 = 5;
pub const PRODUCER_BATCH_SIZE_BYTES: i32 = 1_048_576;
pub const MAX_PRODUCERS: usize = 8;
pub const MAX_INFLIGHT_DELIVERIES: usize = 4096;
const CONFLUENT_MAGIC: u8 = 0;

pub use skippr_runtime_sdk::serdes::kafka_format::{KafkaSinkFormat, KafkaSourceFormat};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KafkaWireError(pub String);

impl std::fmt::Display for KafkaWireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for KafkaWireError {}

impl From<KafkaWireError> for std::io::Error {
    fn from(err: KafkaWireError) -> Self {
        std::io::Error::other(err.0)
    }
}

impl KafkaWireError {
    fn new(msg: impl Into<String>) -> Self {
        Self(msg.into())
    }
}

/// Debezium `source` block. Connector identity is always Skippr.
#[derive(Debug, Clone, PartialEq, Eq, DeriveSerialize, DeriveDeserialize)]
pub struct DebeziumSource {
    pub version: String,
    pub connector: String,
    pub name: String,
    pub ts_ms: i64,
    pub snapshot: Option<String>,
    pub db: String,
    pub schema: String,
    pub table: String,
    #[serde(rename = "txId")]
    pub tx_id: Option<String>,
}

impl DebeziumSource {
    pub fn skippr(name: String, schema: String, table: String, ts_ms: i64) -> Self {
        Self {
            version: env!("CARGO_PKG_VERSION").to_string(),
            connector: "skippr".to_string(),
            name,
            ts_ms,
            snapshot: None,
            db: String::new(),
            schema,
            table,
            tx_id: None,
        }
    }
}

/// Printable UTF-8 is emitted verbatim; anything else is lowercase hex.
pub fn encode_tx_id(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) if !text.is_empty() && text.chars().all(|c| !c.is_control()) => text.to_string(),
        _ => hex::encode(bytes),
    }
}

/// One decoded Kafka value, ready for WAL ingest or a sink roundtrip check.
#[derive(Debug, Clone, PartialEq)]
pub struct DecodedEvent {
    pub mutation: MutationKind,
    pub row: serde_json::Value,
    pub before: Option<serde_json::Value>,
    pub source_transaction_id: Option<Vec<u8>>,
    pub ts_ms: Option<i64>,
}

impl DecodedEvent {
    pub fn into_wal_row(self, event_id: Vec<u8>) -> Result<(String, WalRowMeta), KafkaWireError> {
        let mut meta = WalRowMeta::new(self.mutation, event_id.clone(), event_id);
        if let Some(tx) = self.source_transaction_id {
            meta = meta.with_source_transaction_id(tx);
        }
        if let Some(before) = self.before.as_ref() {
            let row =
                serde_json::to_vec(before).map_err(|err| KafkaWireError::new(err.to_string()))?;
            let key = before_business_key(before)?;
            meta = meta.with_before(BeforeImage { key, row });
        }
        let data =
            serde_json::to_string(&self.row).map_err(|err| KafkaWireError::new(err.to_string()))?;
        Ok((data, meta))
    }
}

fn before_business_key(before: &serde_json::Value) -> Result<Vec<u8>, KafkaWireError> {
    let Some(object) = before.as_object() else {
        return Ok(skippr_cdc::encode_business_key(&[]));
    };
    if object.is_empty() {
        return Ok(skippr_cdc::encode_business_key(&[]));
    }
    let mut stored: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(object.len());
    for (name, value) in object {
        let value_bytes = match value {
            serde_json::Value::String(text) => text.as_bytes().to_vec(),
            serde_json::Value::Null => Vec::new(),
            other => {
                serde_json::to_vec(other).map_err(|err| KafkaWireError::new(err.to_string()))?
            }
        };
        stored.push((name.as_bytes().to_vec(), value_bytes));
    }
    let parts: Vec<(&[u8], &[u8])> = stored
        .iter()
        .map(|(name, value)| (name.as_slice(), value.as_slice()))
        .collect();
    Ok(skippr_cdc::encode_business_key(&parts))
}

/// Encoded Kafka record. Partition is set when the caller supplied a partition count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireRecord {
    pub topic: String,
    pub key: Vec<u8>,
    pub payload: Vec<u8>,
    pub headers: Vec<(String, Vec<u8>)>,
    pub partition: Option<i32>,
}

#[derive(Debug, Clone)]
pub struct EncodeRow<'a> {
    pub mutation: MutationKind,
    pub after: Option<&'a serde_json::Value>,
    pub before: Option<&'a serde_json::Value>,
    pub key_fields: &'a [String],
    pub ts_ms: i64,
    pub source: DebeziumSource,
    pub compaction_id: Option<&'a str>,
    pub event_id: Option<&'a [u8]>,
    pub source_transaction_id: Option<&'a [u8]>,
    pub schema: Option<&'a SchemaRef>,
    pub schema_id: Option<i32>,
    pub num_partitions: Option<i32>,
    pub arrow_row: Option<&'a RecordBatch>,
}

pub fn split_namespace(namespace: &str) -> (String, String) {
    match namespace.rsplit_once('.') {
        Some((schema, table)) if !schema.is_empty() && !table.is_empty() => {
            (schema.to_string(), table.to_string())
        }
        _ => (String::new(), namespace.to_string()),
    }
}

/// Debezium topic: `<prefix>.<schema>.<table>`. Native: `<prefix>.<namespace>`.
pub fn topic_for(
    format: KafkaSinkFormat,
    prefix: &str,
    namespace: &str,
    topic_override: Option<&str>,
) -> String {
    if let Some(topic) = topic_override.filter(|t| !t.is_empty()) {
        return topic.to_string();
    }
    let prefix = if prefix.is_empty() { "skippr" } else { prefix };
    if format.is_debezium() {
        let (schema, table) = split_namespace(namespace);
        let schema = if schema.is_empty() {
            "default"
        } else {
            schema.as_str()
        };
        format!("{prefix}.{schema}.{table}")
    } else {
        format!("{prefix}.{namespace}")
    }
}

/// Kafka murmur2 then positive-mod. Same key always lands on the same partition.
pub fn partition_for_key(key: &[u8], num_partitions: i32) -> Result<i32, KafkaWireError> {
    if num_partitions <= 0 {
        return Err(KafkaWireError::new(
            "Kafka partition count must be positive",
        ));
    }
    let hash = kafka_murmur2(key);
    Ok((hash & 0x7fff_ffff) % num_partitions)
}

/// Kafka-compatible Murmur2 (seed 0x9747b28c), matching librdkafka / Debezium keys.
pub fn kafka_murmur2(data: &[u8]) -> i32 {
    const SEED: u32 = 0x9747b28c;
    const M: u32 = 0x5bd1e995;
    const R: u32 = 24;
    let mut h: u32 = SEED ^ (data.len() as u32);
    let mut chunks = data.chunks_exact(4);
    for chunk in chunks.by_ref() {
        let mut k = u32::from_le_bytes(chunk.try_into().expect("4-byte chunk"));
        k = k.wrapping_mul(M);
        k ^= k >> R;
        k = k.wrapping_mul(M);
        h = h.wrapping_mul(M);
        h ^= k;
    }
    let rem = chunks.remainder();
    if !rem.is_empty() {
        if rem.len() >= 3 {
            h ^= (rem[2] as u32) << 16;
        }
        if rem.len() >= 2 {
            h ^= (rem[1] as u32) << 8;
        }
        h ^= rem[0] as u32;
        h = h.wrapping_mul(M);
    }
    h ^= h >> 13;
    h = h.wrapping_mul(M);
    h ^= h >> 15;
    h as i32
}

pub fn mutation_as_debezium_op(kind: MutationKind) -> &'static str {
    kind.as_debezium_op()
}

pub fn mutation_from_debezium_op(op: &str) -> Result<MutationKind, KafkaWireError> {
    MutationKind::try_from_debezium_op(op).map_err(KafkaWireError::new)
}

pub fn batch_rows_json(batch: &RecordBatch) -> Result<Vec<serde_json::Value>, KafkaWireError> {
    let mut buf = Vec::new();
    {
        let mut writer = arrow::json::LineDelimitedWriter::new(&mut buf);
        writer
            .write_batches(&[batch])
            .map_err(|err| KafkaWireError::new(err.to_string()))?;
        writer
            .finish()
            .map_err(|err| KafkaWireError::new(err.to_string()))?;
    }
    let text = String::from_utf8(buf).map_err(|err| KafkaWireError::new(err.to_string()))?;
    let mut values = Vec::new();
    for line in text.lines().filter(|line| !line.is_empty()) {
        values
            .push(serde_json::from_str(line).map_err(|err| KafkaWireError::new(err.to_string()))?);
    }
    if values.len() != batch.num_rows() {
        return Err(KafkaWireError::new(format!(
            "Arrow JSON encode wrote {} rows, batch has {}",
            values.len(),
            batch.num_rows()
        )));
    }
    Ok(values)
}

pub fn message_key(
    key_fields: &[String],
    row: &serde_json::Value,
    fallback: Option<&serde_json::Value>,
) -> Result<Vec<u8>, KafkaWireError> {
    let object = row
        .as_object()
        .or_else(|| fallback.and_then(|v| v.as_object()));
    let Some(object) = object else {
        return serde_json::to_vec(row).map_err(|err| KafkaWireError::new(err.to_string()));
    };
    if key_fields.is_empty() {
        return serde_json::to_vec(row).map_err(|err| KafkaWireError::new(err.to_string()));
    }
    let mut key = serde_json::Map::new();
    for field in key_fields {
        match object.get(field) {
            Some(value) => {
                key.insert(field.clone(), value.clone());
            }
            None => {
                return Err(KafkaWireError::new(format!(
                    "Kafka message key field {field:?} missing from row"
                )));
            }
        }
    }
    serde_json::to_vec(&serde_json::Value::Object(key))
        .map_err(|err| KafkaWireError::new(err.to_string()))
}

pub fn encode_row(
    format: KafkaSinkFormat,
    topic: String,
    row: EncodeRow<'_>,
) -> Result<WireRecord, KafkaWireError> {
    let key_row = match row.mutation {
        MutationKind::Delete => row.before.or(row.after),
        _ => row.after.or(row.before),
    }
    .ok_or_else(|| KafkaWireError::new("Kafka encode needs a before or after row"))?;
    let key = message_key(row.key_fields, key_row, row.before)?;
    let partition = match row.num_partitions {
        Some(n) => Some(partition_for_key(&key, n)?),
        None => None,
    };
    let mut headers = vec![
        (
            "skippr.op".to_string(),
            mutation_as_debezium_op(row.mutation).as_bytes().to_vec(),
        ),
        (
            "__debezium.source.table".to_string(),
            row.source.table.as_bytes().to_vec(),
        ),
        (
            "__debezium.source.schema".to_string(),
            row.source.schema.as_bytes().to_vec(),
        ),
    ];
    if let Some(compaction_id) = row.compaction_id {
        headers.push((
            "skippr.compaction_id".to_string(),
            compaction_id.as_bytes().to_vec(),
        ));
    }
    if let Some(event_id) = row.event_id {
        headers.push(("skippr.event_id".to_string(), event_id.to_vec()));
    }

    let payload = match format {
        KafkaSinkFormat::DebeziumJson => encode_debezium_json(&row)?,
        KafkaSinkFormat::DebeziumAvro => encode_debezium_avro(&row)?,
        KafkaSinkFormat::Json => encode_json(&row)?,
        KafkaSinkFormat::Avro => encode_avro(&row)?,
    };
    Ok(WireRecord {
        topic,
        key,
        payload,
        headers,
        partition,
    })
}

fn encode_debezium_json(row: &EncodeRow<'_>) -> Result<Vec<u8>, KafkaWireError> {
    let envelope = debezium_envelope_json(row)?;
    serde_json::to_vec(&envelope).map_err(|err| KafkaWireError::new(err.to_string()))
}

fn encode_json(row: &EncodeRow<'_>) -> Result<Vec<u8>, KafkaWireError> {
    let payload = match row.mutation {
        MutationKind::Delete => row
            .before
            .cloned()
            .or_else(|| row.after.cloned())
            .ok_or_else(|| KafkaWireError::new("json encode needs a before or after row"))?,
        _ => row
            .after
            .cloned()
            .or_else(|| row.before.cloned())
            .ok_or_else(|| KafkaWireError::new("json encode needs a before or after row"))?,
    };
    serde_json::to_vec(&payload).map_err(|err| KafkaWireError::new(err.to_string()))
}

fn encode_avro(row: &EncodeRow<'_>) -> Result<Vec<u8>, KafkaWireError> {
    let batch = row
        .arrow_row
        .ok_or_else(|| KafkaWireError::new("avro encode needs an Arrow row slice"))?;
    if batch.num_rows() != 1 {
        return Err(KafkaWireError::new(format!(
            "avro encode needs a one-row Arrow slice, got {}",
            batch.num_rows()
        )));
    }
    avro::encode_avro(batch).map_err(|err| KafkaWireError::new(err.to_string()))
}

fn encode_debezium_avro(row: &EncodeRow<'_>) -> Result<Vec<u8>, KafkaWireError> {
    let schema_id = row
        .schema_id
        .ok_or_else(|| KafkaWireError::new("debezium_avro requires a schema registry id"))?;
    let envelope = debezium_avro_envelope(row)?;
    let schema = debezium_avro_schema();
    let avro_value =
        apache_avro::to_value(&envelope).map_err(|err| KafkaWireError::new(err.to_string()))?;
    let datum = apache_avro::to_avro_datum(schema, avro_value)
        .map_err(|err| KafkaWireError::new(err.to_string()))?;
    let mut out = Vec::with_capacity(5 + datum.len());
    out.push(CONFLUENT_MAGIC);
    out.extend_from_slice(&schema_id.to_be_bytes());
    out.extend_from_slice(&datum);
    Ok(out)
}

/// Avro envelope keeps `before` / `after` as JSON strings so the registered
/// schema is stable across tables. JSON consumers still see objects; Avro
/// consumers decode these two fields as strings then parse JSON.
const DEBEZIUM_AVRO_SCHEMA: &str = r#"{
  "type": "record",
  "name": "Envelope",
  "namespace": "skippr.kafka",
  "fields": [
    {"name": "before", "type": ["null", "string"], "default": null},
    {"name": "after", "type": ["null", "string"], "default": null},
    {"name": "source", "type": {
      "type": "record",
      "name": "Source",
      "fields": [
        {"name": "version", "type": "string"},
        {"name": "connector", "type": "string"},
        {"name": "name", "type": "string"},
        {"name": "ts_ms", "type": "long"},
        {"name": "snapshot", "type": ["null", "string"], "default": null},
        {"name": "db", "type": "string"},
        {"name": "schema", "type": "string"},
        {"name": "table", "type": "string"},
        {"name": "txId", "type": ["null", "string"], "default": null}
      ]
    }},
    {"name": "op", "type": "string"},
    {"name": "ts_ms", "type": "long"}
  ]
}"#;

fn debezium_avro_schema() -> &'static apache_avro::Schema {
    static SCHEMA: OnceLock<apache_avro::Schema> = OnceLock::new();
    SCHEMA.get_or_init(|| {
        apache_avro::Schema::parse_str(DEBEZIUM_AVRO_SCHEMA)
            .expect("static Debezium Avro schema parses")
    })
}

#[derive(DeriveSerialize)]
struct DebeziumAvroEnvelope {
    before: Option<String>,
    after: Option<String>,
    source: DebeziumSource,
    op: String,
    ts_ms: i64,
}

fn filled_source(row: &EncodeRow<'_>) -> DebeziumSource {
    let mut source = row.source.clone();
    source.snapshot = match row.mutation {
        MutationKind::Snapshot => Some("true".to_string()),
        _ => Some("false".to_string()),
    };
    if let Some(tx) = row.source_transaction_id {
        source.tx_id = Some(encode_tx_id(tx));
    } else if let Some(compaction_id) = row.compaction_id {
        source.tx_id = Some(compaction_id.to_string());
    }
    source
}

fn json_opt_string(value: Option<&serde_json::Value>) -> Result<Option<String>, KafkaWireError> {
    match value {
        Some(json) => Ok(Some(
            serde_json::to_string(json).map_err(|err| KafkaWireError::new(err.to_string()))?,
        )),
        None => Ok(None),
    }
}

fn debezium_avro_envelope(row: &EncodeRow<'_>) -> Result<DebeziumAvroEnvelope, KafkaWireError> {
    Ok(DebeziumAvroEnvelope {
        before: json_opt_string(row.before)?,
        after: json_opt_string(row.after)?,
        source: filled_source(row),
        op: mutation_as_debezium_op(row.mutation).to_string(),
        ts_ms: row.ts_ms,
    })
}

fn debezium_envelope_json(row: &EncodeRow<'_>) -> Result<serde_json::Value, KafkaWireError> {
    let source = filled_source(row);
    Ok(serde_json::json!({
        "before": row.before.cloned(),
        "after": row.after.cloned(),
        "source": source,
        "op": mutation_as_debezium_op(row.mutation),
        "ts_ms": row.ts_ms,
    }))
}

pub fn decode_payload(
    format: KafkaSourceFormat,
    payload: &[u8],
) -> Result<DecodedEvent, KafkaWireError> {
    match format {
        KafkaSourceFormat::DebeziumJson => {
            let text = std::str::from_utf8(payload)
                .map_err(|_| KafkaWireError::new("debezium_json payload is not UTF-8"))?;
            decode_debezium_json(text)
        }
        KafkaSourceFormat::DebeziumAvro => decode_debezium_avro(payload),
        KafkaSourceFormat::Json => {
            let text = std::str::from_utf8(payload)
                .map_err(|_| KafkaWireError::new("json payload is not UTF-8"))?;
            decode_json(text)
        }
        KafkaSourceFormat::Avro => decode_avro(payload),
        KafkaSourceFormat::Csv | KafkaSourceFormat::Xml => Err(KafkaWireError::new(format!(
            "{} is a source ingest format; Kafka decode_payload does not unwrap it",
            format.as_str()
        ))),
    }
}

pub fn decode_debezium_json(payload: &str) -> Result<DecodedEvent, KafkaWireError> {
    let envelope: serde_json::Value = serde_json::from_str(payload)
        .map_err(|err| KafkaWireError::new(format!("Debezium JSON envelope: {err}")))?;
    decode_debezium_value(&envelope)
}

fn decode_debezium_value(envelope: &serde_json::Value) -> Result<DecodedEvent, KafkaWireError> {
    let op = envelope
        .get("op")
        .and_then(|v| v.as_str())
        .ok_or_else(|| KafkaWireError::new("Debezium envelope missing op"))?;
    let mutation = mutation_from_debezium_op(op)?;
    let before = match envelope.get("before") {
        None | Some(serde_json::Value::Null) => None,
        Some(value) => Some(parse_maybe_json_string(value)?),
    };
    let after = match envelope.get("after") {
        None | Some(serde_json::Value::Null) => None,
        Some(value) => Some(parse_maybe_json_string(value)?),
    };
    let row = match mutation {
        MutationKind::Delete => before
            .clone()
            .ok_or_else(|| KafkaWireError::new("Debezium delete envelope missing before"))?,
        _ => after
            .clone()
            .ok_or_else(|| KafkaWireError::new("Debezium envelope missing after"))?,
    };
    let ts_ms = envelope.get("ts_ms").and_then(|v| v.as_i64());
    let source_transaction_id = envelope
        .get("source")
        .and_then(|source| source.get("txId"))
        .and_then(json_to_bytes);
    Ok(DecodedEvent {
        mutation,
        row,
        before,
        source_transaction_id,
        ts_ms,
    })
}

fn parse_maybe_json_string(value: &serde_json::Value) -> Result<serde_json::Value, KafkaWireError> {
    match value {
        serde_json::Value::String(text) => {
            let trimmed = text.trim_start();
            if trimmed.starts_with('{') || trimmed.starts_with('[') {
                serde_json::from_str(text).map_err(|err| KafkaWireError::new(err.to_string()))
            } else {
                Ok(serde_json::Value::String(text.clone()))
            }
        }
        other => Ok(other.clone()),
    }
}

fn json_to_bytes(value: &serde_json::Value) -> Option<Vec<u8>> {
    match value {
        serde_json::Value::Null => None,
        serde_json::Value::String(s) if s.is_empty() => None,
        serde_json::Value::String(s) => Some(s.as_bytes().to_vec()),
        serde_json::Value::Number(n) => Some(n.to_string().into_bytes()),
        other => Some(other.to_string().into_bytes()),
    }
}

fn decode_debezium_avro(payload: &[u8]) -> Result<DecodedEvent, KafkaWireError> {
    if payload.len() < 5 || payload[0] != CONFLUENT_MAGIC {
        return Err(KafkaWireError::new(
            "debezium_avro payload is not Confluent-framed (magic 0 + schema id)",
        ));
    }
    let datum = &payload[5..];
    let schema = debezium_avro_schema();
    let mut cursor = datum;
    let value = apache_avro::from_avro_datum(schema, &mut cursor, None)
        .map_err(|err| KafkaWireError::new(format!("Debezium Avro datum: {err}")))?;
    let json = apache_avro::from_value::<serde_json::Value>(&value)
        .map_err(|err| KafkaWireError::new(err.to_string()))?;
    decode_debezium_value(&json)
}

fn decode_json(payload: &str) -> Result<DecodedEvent, KafkaWireError> {
    let row: serde_json::Value = serde_json::from_str(payload)
        .map_err(|err| KafkaWireError::new(format!("json payload: {err}")))?;
    Ok(DecodedEvent {
        mutation: MutationKind::Insert,
        row,
        before: None,
        source_transaction_id: None,
        ts_ms: None,
    })
}

fn decode_avro(payload: &[u8]) -> Result<DecodedEvent, KafkaWireError> {
    let batches = avro::decode_avro(payload).map_err(|err| KafkaWireError::new(err.to_string()))?;
    let mut rows = Vec::new();
    for batch in batches {
        rows.extend(batch_rows_json(&batch)?);
    }
    match rows.len() {
        1 => Ok(DecodedEvent {
            mutation: MutationKind::Insert,
            row: rows.pop().expect("len 1"),
            before: None,
            source_transaction_id: None,
            ts_ms: None,
        }),
        n => Err(KafkaWireError::new(format!(
            "avro message must hold one row, got {n}"
        ))),
    }
}

/// Nested lists/structs fail closed. Flat scalars encode as JSON / Avro strings.
pub fn assert_flat_schema(schema: &SchemaRef) -> Result<(), KafkaWireError> {
    for field in schema.fields() {
        if matches!(
            field.data_type(),
            DataType::List(_)
                | DataType::LargeList(_)
                | DataType::Struct(_)
                | DataType::Map(_, _)
                | DataType::Union(_, _)
        ) {
            return Err(KafkaWireError::new(format!(
                "Kafka wire cannot encode nested Arrow type {} on {}",
                field.data_type(),
                field.name()
            )));
        }
    }
    Ok(())
}

/// Schema registry subject for a Debezium-style value schema.
pub fn value_subject(topic: &str) -> String {
    format!("{topic}-value")
}

pub fn key_subject(topic: &str) -> String {
    format!("{topic}-key")
}

pub fn debezium_avro_schema_text() -> &'static str {
    DEBEZIUM_AVRO_SCHEMA
}

/// In-memory schema id assigner for tests only.
#[cfg(test)]
#[derive(Default)]
pub struct MemorySchemaRegistry {
    by_subject: std::sync::Mutex<std::collections::BTreeMap<String, (i32, String)>>,
    by_id: std::sync::Mutex<std::collections::BTreeMap<i32, String>>,
    next_id: std::sync::atomic::AtomicI32,
}

#[cfg(test)]
impl MemorySchemaRegistry {
    pub fn new() -> Self {
        Self {
            next_id: std::sync::atomic::AtomicI32::new(1),
            ..Self::default()
        }
    }

    pub fn register(&self, subject: &str, schema: &str) -> Result<i32, KafkaWireError> {
        let mut by_subject = self
            .by_subject
            .lock()
            .map_err(|_| KafkaWireError::new("schema registry lock"))?;
        if let Some((id, existing)) = by_subject.get(subject) {
            if existing == schema {
                return Ok(*id);
            }
        }
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        by_subject.insert(subject.to_string(), (id, schema.to_string()));
        self.by_id
            .lock()
            .map_err(|_| KafkaWireError::new("schema registry lock"))?
            .insert(id, schema.to_string());
        Ok(id)
    }

    pub fn schema_by_id(&self, id: i32) -> Result<String, KafkaWireError> {
        self.by_id
            .lock()
            .map_err(|_| KafkaWireError::new("schema registry lock"))?
            .get(&id)
            .cloned()
            .ok_or_else(|| KafkaWireError::new(format!("unknown Avro schema id {id}")))
    }
}

#[cfg(test)]
mod format_tests {
    use super::{
        decode_payload, encode_tx_id, partition_for_key, DecodedEvent, KafkaSinkFormat,
        KafkaSourceFormat, KafkaWireError,
    };
    use skippr_runtime_sdk::plugins::cdc::MutationKind;
    use std::str::FromStr;

    #[test]
    fn sink_format_rejects_csv_and_xml_at_parse() {
        assert_eq!(
            KafkaSinkFormat::from_str("json").unwrap(),
            KafkaSinkFormat::Json
        );
        assert_eq!(
            KafkaSinkFormat::from_str("avro").unwrap(),
            KafkaSinkFormat::Avro
        );
        assert_eq!(
            KafkaSinkFormat::from_str("debezium_json").unwrap(),
            KafkaSinkFormat::DebeziumJson
        );
        assert_eq!(KafkaSinkFormat::default(), KafkaSinkFormat::Json);
        let err = KafkaSinkFormat::from_str("csv").unwrap_err();
        assert!(err.contains("sink format"));
        KafkaSinkFormat::from_str("xml").unwrap_err();
        KafkaSinkFormat::from_str("native_arrow").unwrap_err();
    }

    #[test]
    fn source_format_wraps_sink_and_allows_csv_xml() {
        assert_eq!(
            KafkaSourceFormat::from_str("json").unwrap(),
            KafkaSourceFormat::Json
        );
        assert_eq!(
            KafkaSourceFormat::from_str("csv").unwrap(),
            KafkaSourceFormat::Csv
        );
        assert_eq!(
            KafkaSourceFormat::from_str("xml").unwrap(),
            KafkaSourceFormat::Xml
        );
        KafkaSourceFormat::Csv.as_sink().unwrap_err();
        assert_eq!(
            KafkaSourceFormat::Avro.as_sink().unwrap(),
            KafkaSinkFormat::Avro
        );
        assert_eq!(KafkaSourceFormat::default().as_str(), "json");
    }

    #[test]
    fn tx_id_printable_utf8_is_verbatim_else_hex() {
        assert_eq!(encode_tx_id(b"pg-12"), "pg-12");
        assert_eq!(encode_tx_id(b"wal-commit-1"), "wal-commit-1");
        assert_eq!(encode_tx_id(&[0x00, 0x01, 0xff]), "0001ff");
        assert_eq!(encode_tx_id(b"has\0null"), "686173006e756c6c");
    }

    #[test]
    fn partition_for_key_requires_positive_count() {
        let a = partition_for_key(br#"{"id":1}"#, 8).unwrap();
        let b = partition_for_key(br#"{"id":1}"#, 8).unwrap();
        let c = partition_for_key(br#"{"id":2}"#, 8).unwrap();
        assert_eq!(a, b);
        assert_ne!(a, c);
        partition_for_key(b"k", 0).unwrap_err();
        partition_for_key(b"k", -1).unwrap_err();
    }

    #[test]
    fn into_wal_row_propagates_before_key_and_row() {
        let event = DecodedEvent {
            mutation: MutationKind::Update,
            row: serde_json::json!({"id": 1, "name": "n"}),
            before: Some(serde_json::json!({"id": 1, "name": "old"})),
            source_transaction_id: Some(b"tx-1".to_vec()),
            ts_ms: Some(9),
        };
        let (data, meta) = event.into_wal_row(b"e1".to_vec()).unwrap();
        assert!(data.contains("\"id\":1"));
        let before = meta.before.expect("before");
        assert!(!before.key.is_empty());
        assert_eq!(
            before.key,
            skippr_cdc::encode_business_key(&[(b"id", b"1"), (b"name", b"old")])
        );
        assert!(!before.row.is_empty());
        assert_eq!(
            meta.source_transaction_id.as_deref(),
            Some(b"tx-1".as_slice())
        );
    }

    #[test]
    fn decode_payload_csv_fails_closed() {
        let err = decode_payload(KafkaSourceFormat::Csv, b"a,b").unwrap_err();
        assert!(err.to_string().contains("source ingest format"));
    }

    #[test]
    fn kafka_wire_error_displays() {
        let err = KafkaWireError::new("boom");
        assert_eq!(err.to_string(), "boom");
    }

    #[test]
    fn debezium_truncated_json_string_after_fails_closed() {
        let err = super::decode_debezium_json(r#"{"op":"c","after":"{\"id\":1"}"#).unwrap_err();
        assert!(
            err.to_string().contains("EOF")
                || err.to_string().contains("expected")
                || err.to_string().contains("json"),
            "{err}"
        );
        let prod = include_str!("kafka_wire.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production source");
        assert!(prod.contains("serde_json::from_str(text)"));
        assert!(!prod.contains("Ok(serde_json::from_str(text).unwrap_or"));
    }
}
