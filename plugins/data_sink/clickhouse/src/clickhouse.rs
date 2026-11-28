use std::sync::Arc;

use async_trait::async_trait;
use datafusion::arrow::array::{Array, ArrayRef, UInt64Array, UInt8Array};
use datafusion::arrow::datatypes::{DataType, Field, Schema};
use datafusion::arrow::record_batch::RecordBatch;
use datafusion::execution::SendableRecordBatchStream;
use datafusion::physical_plan::stream::RecordBatchStreamAdapter;
use futures::StreamExt;
use reqwest::{Client, Url};
use serde_derive::Deserialize;
use skippr_runtime_sdk::SkipprConfig;
use tracing::{error, info};

use crate::helpers::configuration::DataSinkPluginConfig;
use crate::parquet_util::{coerce_timestamp_dates_to_date32, serialize_to_parquet_with_date32};
use skippr_runtime_sdk::converters::skippr_arrow::EMPTY_STRUCT_MARKER_FIELD;
use skippr_runtime_sdk::discover::{OutputMetadata, SkipprDataType};
use skippr_runtime_sdk::helpers::sql_ident::quote_ch_ident;
use skippr_runtime_sdk::plugins::alter_ddl::{
    dest_table_name, reject_unpublished_batch_columns, DestPublishCache, InstalledDestSchema,
};
use skippr_runtime_sdk::plugins::cdc::MutationKind;
use skippr_runtime_sdk::plugins::DataSink;
use skippr_runtime_sdk::sink_compat::BufferChunker;

const VERSION_COL: &str = "_skippr_version";
const DELETED_COL: &str = "_skippr_is_deleted";

#[derive(Debug, Deserialize, SkipprConfig, Clone)]
pub struct DataSinkClickhousePluginConfig {
    pub url: String,
    pub database: Option<String>,
    pub user: Option<String>,
    #[skippr(secret)]
    pub password: Option<String>,
    pub table: Option<String>,
}

impl TryFrom<DataSinkPluginConfig> for DataSinkClickhousePluginConfig {
    type Error = String;

    fn try_from(entry: DataSinkPluginConfig) -> Result<Self, Self::Error> {
        entry.decode_for_plugin("Clickhouse")
    }
}

pub struct DataSinkClickhousePlugin {
    config: DataSinkClickhousePluginConfig,
    client: Client,
    installed: tokio::sync::RwLock<InstalledDestSchema>,
    table_cache: DestPublishCache,
}

struct InFlightGuard;

impl InFlightGuard {
    fn enter() -> Self {
        skippr_runtime_sdk::metrics::counters::inc_uploads_in_flight();
        Self
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        skippr_runtime_sdk::metrics::counters::dec_uploads_in_flight();
    }
}

skippr_runtime_sdk::declare_sink_spec!(
    ClickhouseSinkSpec,
    DataSinkClickhousePlugin,
    skippr_runtime_sdk::plugins::cdc::sink_capabilities::CLICKHOUSE,
    skippr_runtime_sdk::plugins::AtLeastOnceMessageDelivery
);

fn column_name(key: &str, child: &OutputMetadata) -> String {
    if child.out_field_name().is_empty() {
        key.to_string()
    } else {
        child.out_field_name().to_string()
    }
}

fn sql_type(ty: &SkipprDataType) -> Result<&'static str, std::io::Error> {
    Ok(match ty {
        SkipprDataType::Boolean => "Bool",
        SkipprDataType::Byte => "Int8",
        SkipprDataType::Short => "Int16",
        SkipprDataType::Integer => "Int32",
        SkipprDataType::Long => "Int64",
        SkipprDataType::Float => "Float32",
        SkipprDataType::Double => "Float64",
        SkipprDataType::Decimal => "Decimal(38, 9)",
        SkipprDataType::Date => "Date32",
        SkipprDataType::Timestamp | SkipprDataType::TimestampMilli => "DateTime64(3)",
        SkipprDataType::String
        | SkipprDataType::Uuid
        | SkipprDataType::Json
        | SkipprDataType::Time => "String",
        SkipprDataType::Binary | SkipprDataType::Fixed => "String",
        other => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("ClickHouse publish has no SQL type for {other}"),
            ))
        }
    })
}

fn child_named<'a>(container: &'a OutputMetadata, name: &str) -> Option<&'a OutputMetadata> {
    container
        .child_fields()
        .find(|(key, _)| key.as_str() == name)
        .map(|(_, child)| child)
}

fn clickhouse_tuple(field: &OutputMetadata) -> Result<String, std::io::Error> {
    let mut parts = Vec::new();
    for (key, child) in field.child_fields() {
        parts.push(format!(
            "{} {}",
            quote_ch_ident(&column_name(key, child)),
            clickhouse_type(child)?
        ));
    }
    if parts.is_empty() {
        parts.push(format!(
            "{} Nullable(Bool)",
            quote_ch_ident(EMPTY_STRUCT_MARKER_FIELD)
        ));
    }
    Ok(format!("Tuple({})", parts.join(", ")))
}

fn clickhouse_type(field: &OutputMetadata) -> Result<String, std::io::Error> {
    match field.determined_type() {
        SkipprDataType::Record => clickhouse_tuple(field),
        SkipprDataType::Array => {
            let inner = field.determined_type_values().ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!(
                        "array field '{}' is missing an element type",
                        field.out_field_name()
                    ),
                )
            })?;
            Ok(format!(
                "Array({})",
                clickhouse_container_element(field, inner)?
            ))
        }
        SkipprDataType::Map => {
            let inner = field.determined_type_values().ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!(
                        "map field '{}' is missing a value type",
                        field.out_field_name()
                    ),
                )
            })?;
            Ok(format!(
                "Map(String, {})",
                clickhouse_container_element(field, inner)?
            ))
        }
        other => Ok(sql_type(other)?.to_string()),
    }
}

fn clickhouse_container_element(
    container: &OutputMetadata,
    dtv: &SkipprDataType,
) -> Result<String, std::io::Error> {
    match dtv {
        SkipprDataType::Record => {
            if let Some(child) = child_named(container, "0") {
                return clickhouse_type(child);
            }
            clickhouse_tuple(container)
        }
        SkipprDataType::Map | SkipprDataType::Array => {
            let child = child_named(container, "0").ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!(
                        "field '{}' is missing nested metadata for {}",
                        container.out_field_name(),
                        dtv.as_str()
                    ),
                )
            })?;
            clickhouse_type(child)
        }
        other => Ok(sql_type(other)?.to_string()),
    }
}

fn is_composite(ty: &SkipprDataType) -> bool {
    matches!(
        ty,
        SkipprDataType::Record | SkipprDataType::Array | SkipprDataType::Map
    )
}

fn clickhouse_column_type(
    meta: &OutputMetadata,
    is_order_key: bool,
) -> Result<String, std::io::Error> {
    let inner = clickhouse_type(meta)?;
    if is_composite(meta.determined_type()) {
        if is_order_key {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "ClickHouse ORDER BY key '{}' cannot be Array/Map/Tuple",
                    meta.out_field_name()
                ),
            ));
        }
        return Ok(inner);
    }
    if is_order_key {
        return Ok(inner);
    }
    Ok(format!("Nullable({inner})"))
}

fn published_clickhouse_columns(
    metadata: &OutputMetadata,
    order_keys: &[String],
) -> Result<Vec<(String, String)>, std::io::Error> {
    let mut columns = Vec::new();
    for (key, child) in metadata.child_fields() {
        let name = column_name(key, child);
        if name.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("published column '{key}' has an empty name"),
            ));
        }
        let is_order_key = order_keys.iter().any(|k| k == &name);
        columns.push((name, clickhouse_column_type(child, is_order_key)?));
    }
    if columns.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "published dest schema has no columns",
        ));
    }
    columns.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(columns)
}

fn publish_sql(
    table_name: &str,
    metadata: &OutputMetadata,
    existing: &[String],
) -> Result<Vec<String>, std::io::Error> {
    let columns = published_clickhouse_columns(metadata, &[])?;
    let table = quote_ch_ident(table_name);
    if existing.is_empty() {
        let defs = columns
            .iter()
            .map(|(name, ty)| format!("{} {}", quote_ch_ident(name), ty))
            .collect::<Vec<_>>();
        return Ok(vec![format!(
            "CREATE TABLE IF NOT EXISTS {} ({}) ENGINE = MergeTree() ORDER BY tuple()",
            table,
            defs.join(", ")
        )]);
    }
    let have: Vec<String> = existing.iter().map(|name| name.to_string()).collect();
    Ok(columns
        .iter()
        .filter(|(name, _)| !have.iter().any(|have| have == name))
        .map(|(name, ty)| {
            format!(
                "ALTER TABLE {} ADD COLUMN IF NOT EXISTS {} {}",
                table,
                quote_ch_ident(name),
                ty
            )
        })
        .collect())
}

fn cdc_create_sql(
    table_name: &str,
    metadata: &OutputMetadata,
    business_keys: &[String],
) -> Result<String, std::io::Error> {
    if business_keys.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "ClickHouse CDC requires a business key for ReplacingMergeTree ORDER BY",
        ));
    }
    let published: Vec<String> = published_clickhouse_columns(metadata, &[])?
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    for key in business_keys {
        if key == VERSION_COL || key == DELETED_COL {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("ClickHouse ORDER BY key '{key}' collides with a reserved _skippr column"),
            ));
        }
        if !published.iter().any(|name| name == key) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("ClickHouse ORDER BY key '{key}' is not in the published schema"),
            ));
        }
    }
    let columns = published_clickhouse_columns(metadata, business_keys)?;
    let mut defs = columns
        .iter()
        .map(|(name, ty)| format!("{} {}", quote_ch_ident(name), ty))
        .collect::<Vec<_>>();
    defs.push(format!("{} UInt64", quote_ch_ident(VERSION_COL)));
    defs.push(format!("{} UInt8", quote_ch_ident(DELETED_COL)));
    let order = business_keys
        .iter()
        .map(|name| quote_ch_ident(name))
        .collect::<Vec<_>>()
        .join(", ");
    Ok(format!(
        "CREATE TABLE IF NOT EXISTS {} ({}) ENGINE = ReplacingMergeTree({}, {}) ORDER BY ({})",
        quote_ch_ident(table_name),
        defs.join(", "),
        quote_ch_ident(VERSION_COL),
        quote_ch_ident(DELETED_COL),
        order
    ))
}

fn require_replacing_merge_tree(engine: &str, engine_full: &str) -> Result<(), std::io::Error> {
    if engine != "ReplacingMergeTree" && !engine.contains("ReplacingMergeTree") {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "ClickHouse CDC requires ReplacingMergeTree, found engine {engine:?}; do not CDC onto a snapshot MergeTree table"
            ),
        ));
    }
    if !engine_full.contains(VERSION_COL) || !engine_full.contains(DELETED_COL) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "ClickHouse CDC requires ReplacingMergeTree({VERSION_COL}, {DELETED_COL}), found engine_full {engine_full:?}"
            ),
        ));
    }
    Ok(())
}

/// WAL `(seq, ordinal, row)` packed into ClickHouse's UInt64 version column.
/// Later WAL addresses win. Layout: seq[32] | ordinal[8] | row[24].
/// Overflow fails closed instead of saturating.
pub fn replacing_version(tie: skippr_cdc::Tie) -> Result<u64, std::io::Error> {
    if tie.seq > u64::from(u32::MAX) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("ClickHouse _skippr_version seq {} exceeds u32", tie.seq),
        ));
    }
    if tie.ordinal > u32::from(u8::MAX) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "ClickHouse _skippr_version ordinal {} exceeds u8",
                tie.ordinal
            ),
        ));
    }
    if tie.row > (1u64 << 24) - 1 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("ClickHouse _skippr_version row {} exceeds 24 bits", tie.row),
        ));
    }
    Ok((tie.seq << 32) | (u64::from(tie.ordinal) << 24) | tie.row)
}

fn date_field_names(metadata: &OutputMetadata) -> std::collections::HashSet<String> {
    metadata
        .child_fields()
        .filter(|(_, child)| *child.determined_type() == SkipprDataType::Date)
        .map(|(key, child)| column_name(key, child))
        .collect()
}

fn normalize_clickhouse_batch(
    batch: RecordBatch,
    metadata: &OutputMetadata,
) -> Result<RecordBatch, std::io::Error> {
    let dates = date_field_names(metadata);
    let batch = coerce_timestamp_dates_to_date32(batch, &dates)?;
    strip_empty_struct_markers(batch)
}

fn strip_empty_struct_markers(batch: RecordBatch) -> Result<RecordBatch, std::io::Error> {
    let schema = batch.schema();
    let mut new_columns = batch.columns().to_vec();
    let mut new_fields: Vec<Arc<Field>> = schema.fields().iter().cloned().collect();
    let mut changed = false;
    for (idx, field) in schema.fields().iter().enumerate() {
        let DataType::Struct(fields) = field.data_type() else {
            continue;
        };
        if fields.len() <= 1 {
            continue;
        }
        if !fields.iter().any(|f| f.name() == EMPTY_STRUCT_MARKER_FIELD) {
            continue;
        }
        let array = new_columns[idx]
            .as_any()
            .downcast_ref::<datafusion::arrow::array::StructArray>()
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("column '{}' is not a struct", field.name()),
                )
            })?;
        let keep: Vec<usize> = fields
            .iter()
            .enumerate()
            .filter(|(_, f)| f.name() != EMPTY_STRUCT_MARKER_FIELD)
            .map(|(i, _)| i)
            .collect();
        let kept_fields: Vec<Arc<Field>> = keep.iter().map(|i| Arc::clone(&fields[*i])).collect();
        let kept_cols: Vec<ArrayRef> = keep.iter().map(|i| array.column(*i).clone()).collect();
        let rebuilt = datafusion::arrow::array::StructArray::try_new(
            kept_fields.clone().into(),
            kept_cols,
            array.nulls().cloned(),
        )
        .map_err(|err| std::io::Error::other(err.to_string()))?;
        new_columns[idx] = Arc::new(rebuilt);
        new_fields[idx] = Arc::new(Field::new(
            field.name(),
            DataType::Struct(kept_fields.into()),
            field.is_nullable(),
        ));
        changed = true;
    }
    if !changed {
        return Ok(batch);
    }
    RecordBatch::try_new(Arc::new(Schema::new(new_fields)), new_columns)
        .map_err(|err| std::io::Error::other(err.to_string()))
}

fn normalize_clickhouse_stream(
    stream: SendableRecordBatchStream,
    metadata: OutputMetadata,
) -> SendableRecordBatchStream {
    let schema = stream.schema();
    Box::pin(RecordBatchStreamAdapter::new(
        schema,
        stream.map(move |item| {
            item.and_then(|batch| {
                normalize_clickhouse_batch(batch, &metadata)
                    .map_err(|err| datafusion::error::DataFusionError::External(Box::new(err)))
            })
        }),
    ))
}

fn record_batches_to_stream(
    batches: Vec<RecordBatch>,
) -> Result<SendableRecordBatchStream, std::io::Error> {
    let schema = batches
        .first()
        .ok_or_else(|| std::io::Error::other("No rows to write to parquet"))?
        .schema();
    Ok(Box::pin(RecordBatchStreamAdapter::new(
        schema,
        futures::stream::iter(batches.into_iter().map(Ok)),
    )))
}

fn stamp_cdc_columns(
    batch: &RecordBatch,
    row_metadata: &[skippr_runtime_sdk::plugins::cdc::WalRowMeta],
    ties: &[skippr_cdc::Tie],
    source_offset: usize,
) -> Result<RecordBatch, std::io::Error> {
    if ties.len() != row_metadata.len() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "ClickHouse CDC ties and row metadata lengths differ",
        ));
    }
    let n = batch.num_rows();
    let mut versions = Vec::with_capacity(n);
    let mut deleted = Vec::with_capacity(n);
    for row in 0..n {
        let index = source_offset + row;
        let meta = row_metadata.get(index).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("ClickHouse CDC missing row metadata at {index}"),
            )
        })?;
        let tie = ties.get(index).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("ClickHouse CDC missing WAL tie at {index}"),
            )
        })?;
        versions.push(replacing_version(*tie)?);
        deleted.push(u8::from(meta.mutation == MutationKind::Delete));
    }
    let mut fields: Vec<Arc<Field>> = batch.schema().fields().iter().cloned().collect();
    fields.push(Arc::new(Field::new(VERSION_COL, DataType::UInt64, false)));
    fields.push(Arc::new(Field::new(DELETED_COL, DataType::UInt8, false)));
    let mut columns: Vec<ArrayRef> = batch.columns().to_vec();
    columns.push(Arc::new(UInt64Array::from(versions)));
    columns.push(Arc::new(UInt8Array::from(deleted)));
    RecordBatch::try_new(Arc::new(Schema::new(fields)), columns)
        .map_err(|err| std::io::Error::other(err.to_string()))
}

impl DataSinkClickhousePlugin {
    pub async fn new_with_config(
        _buffer_name: String,
        config: DataSinkClickhousePluginConfig,
    ) -> Self {
        Self {
            config,
            client: Client::new(),
            installed: tokio::sync::RwLock::new(InstalledDestSchema::default()),
            table_cache: DestPublishCache::default(),
        }
    }

    fn dest_table(&self, namespace: &str) -> String {
        self.config
            .table
            .clone()
            .unwrap_or_else(|| dest_table_name(namespace))
    }

    fn apply_auth(&self, mut req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if let Some(ref user) = self.config.user {
            req = req.header("X-ClickHouse-User", user.as_str());
        }
        if let Some(ref password) = self.config.password {
            req = req.header("X-ClickHouse-Key", password.as_str());
        }
        if let Some(ref db) = self.config.database {
            req = req.header("X-ClickHouse-Database", db.as_str());
        }
        req
    }

    async fn publish_namespace(&self, namespace: &str) -> Result<(), std::io::Error> {
        let (version, metadata) = self.installed.read().await.get(namespace)?;
        self.table_cache
            .publish(namespace, version, || async {
                let table_name = self.dest_table(namespace);
                let existing = self.table_columns(&table_name).await?;
                for sql in publish_sql(&table_name, &metadata, &existing)? {
                    info!("ClickHouse DDL: {}", sql);
                    self.execute_ddl(&sql).await?;
                }
                let live = self.table_columns(&table_name).await?;
                let expected = published_clickhouse_columns(&metadata, &[])?;
                for (name, _) in &expected {
                    if !live.iter().any(|have| have == name) {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!(
                                "dest table is missing published column '{name}' after publish"
                            ),
                        ));
                    }
                }
                Ok(())
            })
            .await
    }

    async fn ensure_cdc_table(
        &self,
        namespace: &str,
        business_keys: &[String],
    ) -> Result<(), std::io::Error> {
        let (version, metadata) = self.installed.read().await.get(namespace)?;
        let keys = business_keys.to_vec();
        self.table_cache
            .publish(&format!("cdc:{namespace}"), version, || async {
                let table_name = self.dest_table(namespace);
                let existing = self.table_columns(&table_name).await?;
                if existing.is_empty() {
                    let sql = cdc_create_sql(&table_name, &metadata, &keys)?;
                    info!("ClickHouse CDC DDL: {sql}");
                    self.execute_ddl(&sql).await?;
                    return Ok(());
                }
                let (engine, engine_full) = self.table_engine(&table_name).await?;
                require_replacing_merge_tree(&engine, &engine_full)?;
                for sql in publish_sql(&table_name, &metadata, &existing)? {
                    self.execute_ddl(&sql).await?;
                }
                let have = self.table_columns(&table_name).await?;
                for (name, ty) in [(VERSION_COL, "UInt64"), (DELETED_COL, "UInt8")] {
                    if !have.iter().any(|have| have == name) {
                        let sql = format!(
                            "ALTER TABLE {} ADD COLUMN IF NOT EXISTS {} {}",
                            quote_ch_ident(&table_name),
                            quote_ch_ident(name),
                            ty
                        );
                        self.execute_ddl(&sql).await?;
                    }
                }
                Ok(())
            })
            .await
    }

    async fn sync_append(
        &self,
        stream: SendableRecordBatchStream,
        filename: &str,
    ) -> Result<(), std::io::Error> {
        use skippr_runtime_sdk::metrics::counters;
        let namespace = BufferChunker::decode_file_namespace(filename);
        let metadata = self.installed.read().await.metadata(&namespace)?.clone();
        reject_unpublished_batch_columns(&metadata, &stream.schema())?;
        let table_name = self.dest_table(&namespace);
        let _guard = InFlightGuard::enter();
        let dates = date_field_names(&metadata);
        let stream = normalize_clickhouse_stream(stream, metadata.clone());
        let parquet = serialize_to_parquet_with_date32(stream, &dates, &[]).await?;
        if let Err(err) = self.insert_parquet(&table_name, &parquet.bytes).await {
            error!("ClickHouse INSERT failed: {err}");
            return Err(err);
        }
        counters::add_parquet_rows(parquet.num_rows);
        counters::add_upload(1);
        info!(
            "ClickHouse sync complete: {} total rows into {}",
            parquet.num_rows, table_name
        );
        Ok(())
    }

    async fn query_text(&self, sql: &str) -> Result<String, std::io::Error> {
        let req = self.apply_auth(self.client.post(&self.config.url).body(sql.to_string()));
        let resp = req
            .send()
            .await
            .map_err(|e| std::io::Error::other(format!("ClickHouse query failed: {}", e)))?;
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(std::io::Error::other(format!(
                "ClickHouse query error: {}",
                body
            )));
        }
        Ok(body)
    }

    async fn execute_ddl(&self, sql: &str) -> Result<(), std::io::Error> {
        self.query_text(sql).await.map(|_| ())
    }

    async fn table_columns(&self, table_name: &str) -> Result<Vec<String>, std::io::Error> {
        let db_filter = match &self.config.database {
            Some(db) => format!(" AND database = '{}'", db.replace('\'', "''")),
            None => " AND database = currentDatabase()".to_string(),
        };
        let sql = format!(
            "SELECT name FROM system.columns WHERE table = '{}'{} FORMAT TabSeparated",
            table_name.replace('\'', "''"),
            db_filter
        );
        let body = self.query_text(&sql).await?;
        Ok(body
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect())
    }

    async fn table_engine(&self, table_name: &str) -> Result<(String, String), std::io::Error> {
        let db_filter = match &self.config.database {
            Some(db) => format!(" AND database = '{}'", db.replace('\'', "''")),
            None => " AND database = currentDatabase()".to_string(),
        };
        let sql = format!(
            "SELECT engine, engine_full FROM system.tables WHERE name = '{}'{} FORMAT TabSeparated",
            table_name.replace('\'', "''"),
            db_filter
        );
        let body = self.query_text(&sql).await?;
        body.lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .and_then(|line| {
                let mut parts = line.splitn(2, '\t');
                Some((
                    parts.next()?.to_string(),
                    parts.next().unwrap_or("").to_string(),
                ))
            })
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("ClickHouse table '{table_name}' has no engine"),
                )
            })
    }

    async fn insert_parquet(&self, table_name: &str, parquet: &[u8]) -> Result<(), std::io::Error> {
        let query = format!("INSERT INTO {} FORMAT Parquet", quote_ch_ident(table_name));
        let base = self.config.url.trim_end_matches('/');
        let url = Url::parse_with_params(base, &[("query", query.as_str())]).map_err(|err| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("ClickHouse url is not valid: {err}"),
            )
        })?;
        let req = self
            .apply_auth(self.client.post(url).body(parquet.to_vec()))
            .header("Content-Type", "application/octet-stream");
        let resp = req
            .send()
            .await
            .map_err(|e| std::io::Error::other(format!("ClickHouse insert failed: {}", e)))?;
        if !resp.status().is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(std::io::Error::other(format!(
                "ClickHouse insert error: {}",
                body
            )));
        }
        Ok(())
    }

    async fn sync_cdc(
        &self,
        mut stream: SendableRecordBatchStream,
        filename: String,
        ctx: &skippr_runtime_sdk::plugins::cdc::SyncContext,
    ) -> Result<(), std::io::Error> {
        use skippr_runtime_sdk::metrics::counters;

        let contract = ctx.require_contract()?;

        let namespace = BufferChunker::decode_file_namespace(&filename);
        let table_name = self.dest_table(&namespace);
        let metadata = self.installed.read().await.metadata(&namespace)?.clone();
        reject_unpublished_batch_columns(&metadata, &stream.schema())?;
        let _guard = InFlightGuard::enter();

        self.ensure_cdc_table(&namespace, &contract.business_key_columns)
            .await?;

        let ties = ctx.decoded_ties().map_err(|e| std::io::Error::other(e))?;
        let mut stamped = Vec::new();
        let mut row_offset = 0usize;
        let mut total_rows = 0usize;
        while let Some(batch_result) = stream.next().await {
            let batch =
                batch_result.map_err(|e| std::io::Error::other(format!("stream error: {}", e)))?;
            let num_rows = batch.num_rows();
            if num_rows == 0 {
                continue;
            }
            let batch = normalize_clickhouse_batch(batch, &metadata)?;
            let with_cdc = stamp_cdc_columns(&batch, &ctx.part_meta.rows, &ties, row_offset)?;
            row_offset += num_rows;
            total_rows += num_rows;
            stamped.push(with_cdc);
        }
        if stamped.is_empty() {
            counters::add_upload(1);
            return Ok(());
        }
        let dates = date_field_names(&metadata);
        let parquet =
            serialize_to_parquet_with_date32(record_batches_to_stream(stamped)?, &dates, &[])
                .await?;
        if let Err(e) = self.insert_parquet(&table_name, &parquet.bytes).await {
            error!("CDC parquet insert failed for {}: {}", table_name, e);
            return Err(e);
        }
        counters::add_parquet_rows(total_rows as u64);
        counters::add_upload(1);
        info!(
            "ClickHouse CDC sync complete: {} total rows into {}",
            total_rows, table_name
        );
        Ok(())
    }
}

#[async_trait]
impl DataSink for DataSinkClickhousePlugin {
    async fn sync(
        &self,
        stream: SendableRecordBatchStream,
        filename: String,
        cdc_ctx: Option<&skippr_runtime_sdk::plugins::cdc::SyncContext>,
    ) -> Result<(), std::io::Error> {
        let namespace = BufferChunker::decode_file_namespace(&filename);
        match cdc_ctx {
            Some(ctx) => self.sync_cdc(stream, filename, ctx).await,
            None => {
                self.publish_namespace(&namespace).await?;
                self.sync_append(stream, &filename).await
            }
        }
    }

    async fn sync_grouped(
        &self,
        mut reader: skippr_runtime_sdk::plugins::GroupedBatchReader,
        ctx: skippr_runtime_sdk::plugins::GroupedSinkWriteContext<'_>,
    ) -> Result<skippr_runtime_sdk::plugins::SinkWriteOutcome, std::io::Error> {
        ctx.validate_grouped::<skippr_runtime_sdk::plugins::AtLeastOnceMessageDelivery>()
            .map_err(|err| std::io::Error::other(err.to_string()))?;
        let schema = reader.schema();
        while let Some(chunk) = reader.next_chunk().await? {
            let chunk_cdc = ctx.chunk_cdc_context(&chunk)?;
            let chunk_ctx = ctx.chunk_sink_write_context_with_cdc(
                chunk.chunk_index,
                chunk.chunk_index == 0 && chunk.final_chunk,
                chunk_cdc.as_ref(),
            );
            self.sync(
                chunk.into_stream(schema.clone()),
                chunk_ctx.filename,
                chunk_ctx.cdc_ctx,
            )
            .await?;
        }
        Ok(skippr_runtime_sdk::plugins::SinkWriteOutcome::Applied)
    }

    fn capability(&self) -> &'static skippr_runtime_sdk::plugins::cdc::SinkCapability {
        &skippr_runtime_sdk::plugins::cdc::sink_capabilities::CLICKHOUSE
    }

    fn installed_dest_schema(&self) -> Option<&tokio::sync::RwLock<InstalledDestSchema>> {
        Some(&self.installed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skippr_runtime_sdk::plugins::cdc::WalRowMeta;

    fn output_with(columns: &[(&str, i32, SkipprDataType)]) -> OutputMetadata {
        let mut fields = serde_json::Map::new();
        for (name, id, ty) in columns {
            fields.insert(
                (*name).to_string(),
                serde_json::json!({
                    "out_field_name": name,
                    "source_field_name": name,
                    "determined_type": ty.as_str(),
                    "determined_type_values": "",
                    "field_id": id,
                    "nullable": true,
                    "fields": {}
                }),
            );
        }
        serde_json::from_value(serde_json::json!({
            "out_field_name": "",
            "source_field_name": "",
            "determined_type": "Unknown",
            "determined_type_values": "",
            "nullable": true,
            "fields": fields
        }))
        .expect("output metadata")
    }

    #[test]
    fn publish_sql_uses_metadata_and_does_not_retype() {
        let metadata = output_with(&[
            ("id", 1, SkipprDataType::Long),
            ("region", 2, SkipprDataType::String),
            ("amount", 3, SkipprDataType::Decimal),
        ]);
        let created = publish_sql("trips", &metadata, &[]).unwrap();
        assert_eq!(created.len(), 1);
        assert!(created[0].starts_with("CREATE TABLE IF NOT EXISTS `trips` ("));
        assert!(
            created[0].contains("`id` Nullable(Int64)"),
            "{}",
            created[0]
        );
        assert!(
            created[0].contains("`region` Nullable(String)"),
            "{}",
            created[0]
        );
        assert!(
            created[0].contains("`amount` Nullable(Decimal(38, 9))"),
            "{}",
            created[0]
        );
        assert!(
            created[0].ends_with(") ENGINE = MergeTree() ORDER BY tuple()"),
            "{}",
            created[0]
        );
        let added = publish_sql("trips", &metadata, &["id".to_string()]).unwrap();
        assert_eq!(added.len(), 2, "{added:?}");
        assert!(added.iter().any(|sql| {
            sql == "ALTER TABLE `trips` ADD COLUMN IF NOT EXISTS `region` Nullable(String)"
        }));
        assert!(added.iter().any(|sql| {
            sql == "ALTER TABLE `trips` ADD COLUMN IF NOT EXISTS `amount` Nullable(Decimal(38, 9))"
        }));
        assert!(added.iter().all(|sql| !sql.contains("CREATE TABLE")));
        let err = sql_type(&SkipprDataType::Record).unwrap_err();
        assert!(err.to_string().contains("no SQL type"), "{err}");
        assert_eq!(sql_type(&SkipprDataType::Binary).unwrap(), "String");
        assert_eq!(sql_type(&SkipprDataType::Fixed).unwrap(), "String");
        assert_eq!(
            sql_type(&SkipprDataType::Decimal).unwrap(),
            "Decimal(38, 9)"
        );
        assert_eq!(sql_type(&SkipprDataType::Time).unwrap(), "String");
        assert_eq!(
            sql_type(&SkipprDataType::Timestamp).unwrap(),
            "DateTime64(3)"
        );
        assert_eq!(
            sql_type(&SkipprDataType::TimestampMilli).unwrap(),
            "DateTime64(3)"
        );
        for ty in [SkipprDataType::Unknown, SkipprDataType::Null] {
            let err = sql_type(&ty).unwrap_err();
            assert!(err.to_string().contains("no SQL type"), "{ty:?} {err}");
        }
    }

    #[test]
    fn publish_sql_maps_nested_record_array_and_map() {
        let metadata: OutputMetadata = serde_json::from_value(serde_json::json!({
            "out_field_name": "",
            "source_field_name": "",
            "determined_type": "unknown",
            "determined_type_values": "",
            "nullable": true,
            "fields": {
                "geo": {
                    "out_field_name": "geo",
                    "source_field_name": "geo",
                    "determined_type": "record",
                    "determined_type_values": "",
                    "field_id": 1,
                    "nullable": true,
                    "fields": {
                        "lat": {
                            "out_field_name": "lat",
                            "source_field_name": "lat",
                            "determined_type": "double",
                            "determined_type_values": "",
                            "field_id": 2,
                            "nullable": true,
                            "fields": {}
                        },
                        "lon": {
                            "out_field_name": "lon",
                            "source_field_name": "lon",
                            "determined_type": "double",
                            "determined_type_values": "",
                            "field_id": 3,
                            "nullable": true,
                            "fields": {}
                        }
                    }
                },
                "tags": {
                    "out_field_name": "tags",
                    "source_field_name": "tags",
                    "determined_type": "array",
                    "determined_type_values": "string",
                    "field_id": 4,
                    "nullable": true,
                    "fields": {}
                },
                "attrs": {
                    "out_field_name": "attrs",
                    "source_field_name": "attrs",
                    "determined_type": "map",
                    "determined_type_values": "string",
                    "field_id": 5,
                    "nullable": true,
                    "fields": {}
                },
                "empty": {
                    "out_field_name": "empty",
                    "source_field_name": "empty",
                    "determined_type": "record",
                    "determined_type_values": "",
                    "field_id": 6,
                    "nullable": true,
                    "fields": {}
                }
            }
        }))
        .unwrap();
        let created = publish_sql("places", &metadata, &[]).unwrap();
        assert!(created[0].contains("Tuple("), "{}", created[0]);
        assert!(created[0].contains("`lat` Float64"), "{}", created[0]);
        assert!(created[0].contains("`lon` Float64"), "{}", created[0]);
        assert!(
            created[0].contains("`tags` Array(String)"),
            "{}",
            created[0]
        );
        assert!(
            created[0].contains("`attrs` Map(String, String)"),
            "{}",
            created[0]
        );
        assert!(
            created[0].contains(&format!(
                "`empty` Tuple(`{EMPTY_STRUCT_MARKER_FIELD}` Nullable(Bool))"
            )),
            "{}",
            created[0]
        );
        assert!(created[0].contains("ENGINE = MergeTree()"));
    }

    #[test]
    fn cdc_create_sql_is_replacing_merge_tree_not_alter_delete() {
        let metadata = output_with(&[("id", 1, SkipprDataType::Long)]);
        let sql = cdc_create_sql("users", &metadata, &["id".to_string()]).unwrap();
        assert!(
            sql.contains("ENGINE = ReplacingMergeTree(`_skippr_version`, `_skippr_is_deleted`)"),
            "{sql}"
        );
        assert!(sql.contains("`id` Int64"), "{sql}");
        assert!(!sql.contains("`id` Nullable(Int64)"), "{sql}");
        assert!(sql.contains("ORDER BY (`id`)"), "{sql}");
        assert!(sql.contains("`_skippr_version` UInt64"), "{sql}");
        assert!(sql.contains("`_skippr_is_deleted` UInt8"), "{sql}");
        assert!(!sql.contains("ALTER TABLE"));
        assert!(!sql.contains("DELETE"));
        assert!(!sql.contains("JSONEachRow"));
        require_replacing_merge_tree(
            "ReplacingMergeTree",
            "ReplacingMergeTree(_skippr_version, _skippr_is_deleted)",
        )
        .unwrap();
        require_replacing_merge_tree(
            "ReplicatedReplacingMergeTree",
            "ReplicatedReplacingMergeTree('/zk/path', '{replica}', _skippr_version, _skippr_is_deleted)",
        )
        .unwrap();
        let err = require_replacing_merge_tree("MergeTree", "MergeTree").unwrap_err();
        assert!(err.to_string().contains("ReplacingMergeTree"), "{err}");
        let missing_keys = cdc_create_sql("users", &metadata, &[]).unwrap_err();
        assert!(
            missing_keys.to_string().contains("business key"),
            "{missing_keys}"
        );
    }

    #[test]
    fn insert_and_cdc_paths_do_not_use_json_each_row_or_alter_delete() {
        let src = include_str!("clickhouse.rs");
        let prod = src.split("#[cfg(test)]").next().expect("production source");
        assert!(prod.contains("FORMAT Parquet"));
        assert!(!prod.contains("JSONEachRow"));
        assert!(!prod.contains("ALTER TABLE {fq_table} DELETE"));
        assert!(!prod.contains("ALTER TABLE {fq_table} UPDATE"));
        assert!(!prod.contains("ClickhouseCdcBackend"));
        assert!(!prod.contains("fn parquet_from_batches"));
        assert!(!prod.contains("DateTime64(6)"));
        assert!(prod.contains("INSERT INTO {} FORMAT Parquet"));
        assert!(!prod.contains("table_name.replace('`', \"``\")"));
        assert_eq!(quote_ch_ident("db.table"), "`db`.`table`");
        assert!(prod.contains("Some(ctx) => self.sync_cdc(stream, filename, ctx).await"));
        assert!(prod.contains("require_contract"));
        assert!(!prod.contains("falling back to append"));
    }

    #[tokio::test]
    async fn clickhouse_parquet_writes_par1() {
        use datafusion::arrow::array::Int64Array;
        use std::collections::HashSet;
        let schema = Schema::new(vec![Field::new("id", DataType::Int64, false)]);
        let batch = RecordBatch::try_new(
            Arc::new(schema),
            vec![Arc::new(Int64Array::from(vec![1i64, 2]))],
        )
        .unwrap();
        let parquet = serialize_to_parquet_with_date32(
            record_batches_to_stream(vec![batch]).unwrap(),
            &HashSet::new(),
            &[],
        )
        .await
        .unwrap();
        assert_eq!(&parquet.bytes[..4], b"PAR1");
    }

    #[test]
    fn stamp_cdc_columns_sets_version_and_delete_flag() {
        use datafusion::arrow::array::Int64Array;
        let schema = Schema::new(vec![Field::new("id", DataType::Int64, false)]);
        let batch = RecordBatch::try_new(
            Arc::new(schema),
            vec![Arc::new(Int64Array::from(vec![7i64, 8]))],
        )
        .unwrap();
        let metas = vec![
            WalRowMeta::new(MutationKind::Insert, b"a".to_vec(), b"1".to_vec()),
            WalRowMeta::new(MutationKind::Delete, b"b".to_vec(), b"2".to_vec()),
        ];
        let ties = vec![
            skippr_cdc::Tie {
                seq: 1,
                ordinal: 0,
                row: 0,
            },
            skippr_cdc::Tie {
                seq: 2,
                ordinal: 0,
                row: 1,
            },
        ];
        let stamped = stamp_cdc_columns(&batch, &metas, &ties, 0).unwrap();
        assert_eq!(stamped.num_columns(), 3);
        assert_eq!(stamped.schema().field(1).name(), VERSION_COL);
        assert_eq!(stamped.schema().field(2).name(), DELETED_COL);
        let versions = stamped
            .column(1)
            .as_any()
            .downcast_ref::<UInt64Array>()
            .unwrap();
        assert_eq!(versions.value(0), replacing_version(ties[0]).unwrap());
        assert_eq!(versions.value(1), replacing_version(ties[1]).unwrap());
        assert!(versions.value(1) > versions.value(0));
        let flags = stamped
            .column(2)
            .as_any()
            .downcast_ref::<UInt8Array>()
            .unwrap();
        assert_eq!(flags.value(0), 0);
        assert_eq!(flags.value(1), 1);
    }

    #[test]
    fn replacing_version_orders_later_wal_addresses_higher() {
        let earlier = skippr_cdc::Tie {
            seq: 10,
            ordinal: 0,
            row: 0,
        };
        let later = skippr_cdc::Tie {
            seq: 11,
            ordinal: 0,
            row: 0,
        };
        assert!(replacing_version(later).unwrap() > replacing_version(earlier).unwrap());
        let same_seq_later_row = skippr_cdc::Tie {
            seq: 10,
            ordinal: 0,
            row: 1,
        };
        assert!(
            replacing_version(same_seq_later_row).unwrap() > replacing_version(earlier).unwrap()
        );
        let same_seq_later_ordinal = skippr_cdc::Tie {
            seq: 10,
            ordinal: 1,
            row: 0,
        };
        assert!(
            replacing_version(same_seq_later_ordinal).unwrap()
                > replacing_version(earlier).unwrap()
        );
        let overflow = skippr_cdc::Tie {
            seq: u64::from(u32::MAX) + 1,
            ordinal: 0,
            row: 0,
        };
        assert!(replacing_version(overflow).is_err());
    }

    #[test]
    fn date_columns_are_date32_and_order_by_keys_are_not_nullable() {
        let metadata = output_with(&[
            ("id", 1, SkipprDataType::Long),
            ("created", 2, SkipprDataType::Date),
        ]);
        let created = publish_sql("events", &metadata, &[]).unwrap();
        assert!(
            created[0].contains("`created` Nullable(Date32)"),
            "{}",
            created[0]
        );
        let cdc = cdc_create_sql("events", &metadata, &["id".to_string()]).unwrap();
        assert!(cdc.contains("`id` Int64"), "{cdc}");
        assert!(cdc.contains("`created` Nullable(Date32)"), "{cdc}");
        let err =
            cdc_create_sql("events", &metadata, &["_skippr_version".to_string()]).unwrap_err();
        assert!(err.to_string().contains("reserved"), "{err}");
    }

    #[test]
    fn engine_full_must_declare_version_and_deleted() {
        let err =
            require_replacing_merge_tree("ReplacingMergeTree", "ReplacingMergeTree()").unwrap_err();
        assert!(err.to_string().contains("engine_full"), "{err}");
    }
}
