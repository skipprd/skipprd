use skippr_runtime_sdk::SkipprConfig;
use std::collections::HashMap;
use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::StreamExt;
use mysql_async::consts::ColumnType;
use mysql_async::prelude::*;
use mysql_async::{BinlogStreamRequest, Pool, Row, Value as MysqlValue};
use serde_derive::Deserialize;
use serde_json::{json, Map, Value};
use tracing::{error, info, warn};

use crate::arrow_rows::MysqlArrowBuilder;
use crate::helpers::plugin_config::PluginConfigEntry;
use skippr_runtime_sdk::helpers::configuration::runtime_child_config;
use skippr_runtime_sdk::helpers::snapshot_chunk::{
    plan_integer_ranges, snapshot_batch_rows, snapshot_range_count, SnapshotChunkId,
};
use skippr_runtime_sdk::helpers::sql_ident::quote_mysql_ident;
use skippr_runtime_sdk::plugins::cdc::{
    before_image, source_capabilities, BeforeImage, MutationKind, MysqlCheckpoint, WalRowMeta,
};
use skippr_runtime_sdk::plugins::{
    DataSource, SourceCdcMode, SourceExecutionContract, SourceOnceContract,
};
use skippr_runtime_sdk::progress::OffsetKey;
use skippr_runtime_sdk::snapshot::{
    encode_arrow_ipc, replicate_snapshot_meta, submit_snapshot_chunk,
};
use skippr_runtime_sdk::source_compat::{
    load_checkpoint_payload, store_checkpoint_payload, submit_payload_batches_durable,
    take_row_count_batch, IngestBatch, SourceSyncContext,
};

#[derive(Debug, Deserialize, SkipprConfig, Clone)]
pub struct DataSourceMysqlPluginConfig {
    #[skippr(secret)]
    pub connection_string: String,
    pub tables: Option<Vec<String>>,
    pub batch_size_rows: Option<usize>,
    pub format: Option<String>,
    pub batch_size_bytes: Option<i64>,
    pub batch_size_seconds: Option<i64>,
    #[serde(default)]
    pub cdc_mode: SourceCdcMode,
    pub server_id: Option<u32>,
    #[serde(default)]
    pub cdc_idle_timeout_seconds: Option<u64>,
}

impl TryFrom<PluginConfigEntry> for DataSourceMysqlPluginConfig {
    type Error = String;

    fn try_from(plugin_config: PluginConfigEntry) -> Result<Self, Self::Error> {
        plugin_config.decode_for_plugin("Mysql")
    }
}

pub struct DataSourceMysqlPlugin {
    pub(crate) config: DataSourceMysqlPluginConfig,
}

impl DataSourceMysqlPlugin {
    pub fn with_runtime_config(config: DataSourceMysqlPluginConfig) -> Self {
        Self { config }
    }

    async fn connect_pool(
        config: &DataSourceMysqlPluginConfig,
    ) -> Result<(Pool, mysql_async::Conn), mysql_async::Error> {
        let pool = Pool::new(config.connection_string.as_str());
        let conn = pool.get_conn().await?;
        Ok((pool, conn))
    }

    async fn discover_tables(
        conn: &mut mysql_async::Conn,
    ) -> Result<Vec<String>, mysql_async::Error> {
        let sql = "SELECT TABLE_SCHEMA, TABLE_NAME FROM INFORMATION_SCHEMA.TABLES \
                   WHERE TABLE_TYPE = 'BASE TABLE' ORDER BY TABLE_SCHEMA, TABLE_NAME";
        let rows: Vec<Row> = conn.query(sql).await?;
        let mut tables = Vec::new();
        for row in rows {
            let schema: String = row.get(0).unwrap_or_else(|| "".to_string());
            let table: String = row.get(1).unwrap_or_else(|| "".to_string());
            if !table.is_empty() {
                tables.push(format!("{}.{}", schema, table));
            }
        }
        Ok(tables)
    }

    async fn get_database_name(conn: &mut mysql_async::Conn) -> std::io::Result<String> {
        let sql = "SELECT DATABASE()";
        let row: Row = conn
            .query_first(sql)
            .await
            .map_err(|err| std::io::Error::other(format!("SELECT DATABASE() failed: {err}")))?
            .ok_or_else(|| std::io::Error::other("SELECT DATABASE() returned no row"))?;
        match row.get::<Option<String>, _>(0) {
            Some(Some(s)) if !s.is_empty() => Ok(s),
            _ => Err(std::io::Error::other(
                "MySQL session has no current database; set DATABASE() before snapshot",
            )),
        }
    }

    async fn copy_snapshot_table(
        pool: &Pool,
        schema: &str,
        table: &str,
        table_fq: &str,
        db_name: &str,
        ctx: Arc<dyn SourceSyncContext>,
        cdc_meta: Option<WalRowMeta>,
        batch_rows: usize,
    ) -> std::io::Result<()> {
        let ingest_config = runtime_child_config();
        let namespace = mysql_table_namespace(table);
        let source_uri = format!("mysql://{}/{}", db_name, table_fq);
        let q_schema = quote_mysql_ident(schema);
        let q_table = quote_mysql_ident(table);
        let mut conn = pool
            .get_conn()
            .await
            .map_err(|err| std::io::Error::other(err.to_string()))?;
        conn.query_drop("START TRANSACTION WITH CONSISTENT SNAPSHOT")
            .await
            .map_err(|err| std::io::Error::other(err.to_string()))?;
        let predicates = if cdc_meta.is_some() {
            vec![None]
        } else {
            let preds = Self::integer_pk_predicates(&mut conn, schema, table).await?;
            if preds.is_empty() {
                vec![None]
            } else {
                preds.into_iter().map(Some).collect()
            }
        };
        for (range, predicate) in predicates.into_iter().enumerate() {
            let sql = match predicate {
                Some(pred) => format!("SELECT * FROM {q_schema}.{q_table} WHERE {pred}"),
                None => format!("SELECT * FROM {q_schema}.{q_table}"),
            };
            Self::stream_select(
                &mut conn,
                &sql,
                range as u32,
                &ingest_config,
                ctx.as_ref(),
                &namespace,
                &source_uri,
                cdc_meta.clone(),
                batch_rows,
            )
            .await?;
        }
        conn.query_drop("COMMIT")
            .await
            .map_err(|err| std::io::Error::other(err.to_string()))?;
        Ok(())
    }

    async fn integer_pk_predicates(
        conn: &mut mysql_async::Conn,
        schema: &str,
        table: &str,
    ) -> std::io::Result<Vec<String>> {
        let sql = "SELECT k.COLUMN_NAME, c.DATA_TYPE \
                   FROM information_schema.KEY_COLUMN_USAGE k \
                   JOIN information_schema.COLUMNS c \
                     ON c.TABLE_SCHEMA = k.TABLE_SCHEMA \
                    AND c.TABLE_NAME = k.TABLE_NAME \
                    AND c.COLUMN_NAME = k.COLUMN_NAME \
                   WHERE k.TABLE_SCHEMA = ? AND k.TABLE_NAME = ? AND k.CONSTRAINT_NAME = 'PRIMARY' \
                   ORDER BY k.ORDINAL_POSITION";
        let rows: Vec<Row> = conn
            .exec(sql, (schema, table))
            .await
            .map_err(|err| std::io::Error::other(err.to_string()))?;
        if rows.len() != 1 {
            return Ok(Vec::new());
        }
        let name: String = rows[0].get(0).unwrap_or_default();
        let data_type: String = rows[0]
            .get::<String, _>(1)
            .unwrap_or_default()
            .to_lowercase();
        if !matches!(
            data_type.as_str(),
            "int" | "bigint" | "mediumint" | "smallint" | "tinyint"
        ) {
            return Ok(Vec::new());
        }
        let q_name = quote_mysql_ident(&name);
        let q_schema = quote_mysql_ident(schema);
        let q_table = quote_mysql_ident(table);
        let bounds: Option<Row> = conn
            .query_first(format!(
                "SELECT MIN({q_name}), MAX({q_name}) FROM {q_schema}.{q_table}"
            ))
            .await
            .map_err(|err| std::io::Error::other(err.to_string()))?;
        let Some(bounds) = bounds else {
            return Ok(Vec::new());
        };
        let min: Option<i64> = bounds.get(0);
        let max: Option<i64> = bounds.get(1);
        let (Some(min), Some(max)) = (min, max) else {
            return Ok(Vec::new());
        };
        let estimated: Option<u64> = conn
            .exec_first(
                "SELECT TABLE_ROWS FROM information_schema.TABLES WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ?",
                (schema, table),
            )
            .await
            .ok()
            .flatten();
        let estimated = estimated.unwrap_or(0);
        let ranges = snapshot_range_count(estimated);
        if ranges <= 1 {
            return Ok(Vec::new());
        }
        let planned = plan_integer_ranges(i128::from(min), i128::from(max), ranges);
        let mut out = Vec::new();
        for (lo, hi) in planned {
            match hi {
                None => out.push(format!("{q_name} >= {lo}")),
                Some(hi) => out.push(format!("{q_name} >= {lo} AND {q_name} < {hi}")),
            }
        }
        Ok(out)
    }

    async fn stream_select(
        conn: &mut mysql_async::Conn,
        sql: &str,
        range: u32,
        ingest_config: &skippr_runtime_sdk::helpers::configuration::Config,
        ctx: &dyn SourceSyncContext,
        namespace: &str,
        source_uri: &str,
        cdc_meta: Option<WalRowMeta>,
        batch_rows: usize,
    ) -> std::io::Result<()> {
        let mut result = conn
            .query_iter(sql)
            .await
            .map_err(|err| std::io::Error::other(err.to_string()))?;
        let mut builder: Option<MysqlArrowBuilder> = None;
        let mut chunk = SnapshotChunkId::first_in_range(range);
        while let Some(row) = result
            .next()
            .await
            .map_err(|err| std::io::Error::other(err.to_string()))?
        {
            if builder.is_none() {
                builder = Some(MysqlArrowBuilder::from_columns(row.columns_ref())?);
            }
            let sink = builder.as_mut().ok_or_else(|| {
                std::io::Error::other("MySQL snapshot Arrow builder missing after first row")
            })?;
            sink.append_row(&row)?;
            if sink.rows() >= batch_rows {
                Self::flush_arrow(
                    ingest_config,
                    ctx,
                    namespace,
                    source_uri,
                    chunk,
                    sink,
                    cdc_meta.as_ref(),
                )?;
                chunk = chunk.next_seq();
            }
        }
        if let Some(sink) = builder.as_mut() {
            if sink.rows() > 0 {
                Self::flush_arrow(
                    ingest_config,
                    ctx,
                    namespace,
                    source_uri,
                    chunk,
                    sink,
                    cdc_meta.as_ref(),
                )?;
            }
        }
        Ok(())
    }

    fn flush_arrow(
        ingest_config: &skippr_runtime_sdk::helpers::configuration::Config,
        ctx: &dyn SourceSyncContext,
        namespace: &str,
        source_uri: &str,
        chunk: SnapshotChunkId,
        builder: &mut MysqlArrowBuilder,
        cdc_meta: Option<&WalRowMeta>,
    ) -> std::io::Result<()> {
        let batch = builder.finish()?;
        let cdc_rows = cdc_meta.map(|meta| replicate_snapshot_meta(meta, batch.num_rows()));
        submit_snapshot_chunk(
            ctx,
            ingest_config,
            namespace.to_string(),
            chunk,
            source_uri.to_string(),
            &batch,
            cdc_rows,
        )
    }

    fn cdc_ingest_batch(
        offset_key: OffsetKey,
        names: Vec<String>,
        types: Vec<ColumnType>,
        values: &[MysqlValue],
        source_uri: String,
        namespace: Option<String>,
        cdc_rows: Option<Vec<WalRowMeta>>,
    ) -> io::Result<IngestBatch> {
        if names.len() != types.len() || names.len() != values.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "MySQL CDC row has {} names, {} types, {} values",
                    names.len(),
                    types.len(),
                    values.len()
                ),
            ));
        }
        let mut builder = MysqlArrowBuilder::from_types(names, types)?;
        for (i, value) in values.iter().enumerate() {
            builder.append_value(i, value)?;
        }
        builder.finish_row();
        let batch = builder.finish()?;
        let data = encode_arrow_ipc(&batch)?;
        let bytes = data.len();
        Ok(IngestBatch::new(
            &runtime_child_config(),
            offset_key,
            data,
            bytes,
            source_uri,
            namespace,
            cdc_rows,
        ))
    }

    fn binlog_mysql_values(
        values: &mysql_async::binlog::row::BinlogRow,
    ) -> io::Result<Vec<MysqlValue>> {
        (0..values.len())
            .map(|i| match values.as_ref(i) {
                None => Ok(MysqlValue::NULL),
                Some(bv) => MysqlValue::try_from(bv.clone()).map_err(|err| {
                    io::Error::other(format!("MySQL CDC value at column {i}: {err}"))
                }),
            })
            .collect()
    }

    fn binlog_column_names(columns: Option<&Vec<String>>, n: usize) -> io::Result<Vec<String>> {
        let cols = columns
            .ok_or_else(|| io::Error::other("MySQL CDC row event has no cached column names"))?;
        if cols.len() != n {
            return Err(io::Error::other(format!(
                "MySQL CDC row has {n} values and {} column names",
                cols.len()
            )));
        }
        Ok(cols.clone())
    }

    fn binlog_column_types(
        tme: &mysql_async::binlog::events::TableMapEvent<'_>,
        n: usize,
    ) -> io::Result<Vec<ColumnType>> {
        (0..n)
            .map(|i| {
                tme.get_column_type(i)
                    .map_err(|err| {
                        io::Error::other(format!("MySQL CDC TableMap column {i} type: {err}"))
                    })?
                    .ok_or_else(|| {
                        io::Error::other(format!("MySQL CDC TableMap is missing column {i} type"))
                    })
            })
            .collect()
    }

    fn mysql_value_to_json(v: &MysqlValue) -> std::io::Result<Value> {
        match v {
            MysqlValue::NULL => Ok(Value::Null),
            MysqlValue::Bytes(b) => {
                String::from_utf8(b.clone())
                    .map(Value::String)
                    .map_err(|err| {
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!("MySQL CDC value is not UTF-8: {err}"),
                        )
                    })
            }
            MysqlValue::Int(i) => Ok(json!(i)),
            MysqlValue::UInt(u) => Ok(json!(u)),
            MysqlValue::Float(f) => Ok(json!(f)),
            MysqlValue::Double(d) => Ok(json!(d)),
            MysqlValue::Date(y, mo, d, h, mi, s, micro) => Ok(Value::String(format!(
                "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:06}",
                y, mo, d, h, mi, s, micro
            ))),
            MysqlValue::Time(neg, days, h, mi, s, micro) => {
                let sign = if *neg { "-" } else { "" };
                Ok(Value::String(format!(
                    "{}{} {}:{:02}:{:02}.{:06}",
                    sign, days, h, mi, s, micro
                )))
            }
        }
    }

    fn cdc_mode(&self) -> SourceCdcMode {
        self.config.cdc_mode
    }

    /// Capture current binlog file and position from the primary.
    async fn get_binlog_position(
        conn: &mut mysql_async::Conn,
    ) -> Result<(String, u64), std::io::Error> {
        let row: Option<Row> = match conn.query_first("SHOW BINARY LOG STATUS").await {
            Ok(row) => row,
            Err(primary_err) => {
                warn!(
                    "SHOW BINARY LOG STATUS failed, falling back to SHOW MASTER STATUS: {}",
                    primary_err
                );
                conn.query_first("SHOW MASTER STATUS")
                    .await
                    .map_err(|fallback_err| {
                        std::io::Error::other(format!(
                            "SHOW BINARY LOG STATUS: {}; SHOW MASTER STATUS: {}",
                            primary_err, fallback_err
                        ))
                    })?
            }
        };
        let row = row.ok_or_else(|| {
            std::io::Error::other(
                "SHOW BINARY LOG STATUS/SHOW MASTER STATUS returned no rows; is binary logging enabled?",
            )
        })?;
        let file: String = row
            .get::<String, _>(0)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| std::io::Error::other("SHOW BINARY LOG STATUS File is missing"))?;
        let position: u64 = row
            .get::<u64, _>(1)
            .ok_or_else(|| std::io::Error::other("SHOW BINARY LOG STATUS Position is missing"))?;
        Ok((file, position))
    }

    /// Fetch column names for all user tables, keyed by `schema.table`.
    /// Ordered by ORDINAL_POSITION so indices match binlog row columns.
    async fn fetch_column_names(
        conn: &mut mysql_async::Conn,
    ) -> Result<HashMap<String, Vec<String>>, std::io::Error> {
        let sql = "SELECT TABLE_SCHEMA, TABLE_NAME, COLUMN_NAME \
                   FROM INFORMATION_SCHEMA.COLUMNS \
                   WHERE TABLE_SCHEMA NOT IN \
                     ('information_schema','performance_schema','mysql','sys') \
                   ORDER BY TABLE_SCHEMA, TABLE_NAME, ORDINAL_POSITION";
        let rows: Vec<Row> = conn
            .query(sql)
            .await
            .map_err(|e| std::io::Error::other(format!("Column names query: {}", e)))?;
        let mut map: HashMap<String, Vec<String>> = HashMap::new();
        for row in &rows {
            let schema: String = row.get(0).unwrap_or_default();
            let table: String = row.get(1).unwrap_or_default();
            let column: String = row.get(2).unwrap_or_default();
            map.entry(format!("{}.{}", schema, table))
                .or_default()
                .push(column);
        }
        Ok(map)
    }

    /// Primary-key column names keyed by `schema.table`, ordinal order.
    async fn fetch_primary_key_columns(
        conn: &mut mysql_async::Conn,
    ) -> Result<HashMap<String, Vec<String>>, std::io::Error> {
        let sql = "SELECT TABLE_SCHEMA, TABLE_NAME, COLUMN_NAME \
                   FROM INFORMATION_SCHEMA.KEY_COLUMN_USAGE \
                   WHERE CONSTRAINT_NAME = 'PRIMARY' \
                     AND TABLE_SCHEMA NOT IN \
                       ('information_schema','performance_schema','mysql','sys') \
                   ORDER BY TABLE_SCHEMA, TABLE_NAME, ORDINAL_POSITION";
        let rows: Vec<Row> = conn
            .query(sql)
            .await
            .map_err(|e| std::io::Error::other(format!("Primary key query: {}", e)))?;
        let mut map: HashMap<String, Vec<String>> = HashMap::new();
        for row in &rows {
            let schema: String = row.get(0).unwrap_or_default();
            let table: String = row.get(1).unwrap_or_default();
            let column: String = row.get(2).unwrap_or_default();
            map.entry(format!("{}.{}", schema, table))
                .or_default()
                .push(column);
        }
        Ok(map)
    }

    fn binlog_row_to_map(
        columns: Option<&Vec<String>>,
        values: &mysql_async::binlog::row::BinlogRow,
    ) -> std::io::Result<Map<String, Value>> {
        let mut map = Map::new();
        for i in 0..values.len() {
            let col_name = columns
                .and_then(|cols| cols.get(i).cloned())
                .ok_or_else(|| {
                    io::Error::other(format!("MySQL CDC before-image is missing column {i}"))
                })?;
            let json_val = match values.as_ref(i) {
                Some(bv) => {
                    let v = MysqlValue::try_from(bv.clone()).map_err(|err| {
                        std::io::Error::other(format!("MySQL CDC column {col_name}: {err}"))
                    })?;
                    Self::mysql_value_to_json(&v)?
                }
                None => Value::Null,
            };
            map.insert(col_name, json_val);
        }
        Ok(map)
    }

    fn json_scalar_bytes(value: &Value) -> Vec<u8> {
        match value {
            Value::Null => Vec::new(),
            Value::Bool(true) => b"true".to_vec(),
            Value::Bool(false) => b"false".to_vec(),
            Value::Number(n) => n.to_string().into_bytes(),
            Value::String(s) => s.as_bytes().to_vec(),
            other => other.to_string().into_bytes(),
        }
    }

    fn before_from_json_map(map: &Map<String, Value>, key_names: &[String]) -> Option<BeforeImage> {
        if key_names.is_empty() {
            return None;
        }
        let owned: Vec<(Vec<u8>, Vec<u8>)> = key_names
            .iter()
            .filter_map(|name| {
                let value = map.get(name)?;
                if value.is_null() {
                    return None;
                }
                Some((name.as_bytes().to_vec(), Self::json_scalar_bytes(value)))
            })
            .collect();
        if owned.is_empty() {
            return None;
        }
        let parts: Vec<(&[u8], &[u8])> = owned
            .iter()
            .map(|(name, value)| (name.as_slice(), value.as_slice()))
            .collect();
        let row = serde_json::to_vec(&Value::Object(map.clone())).ok()?;
        Some(before_image(&parts, row))
    }

    fn cdc_wal_rows(
        mutation: MutationKind,
        event_id: Vec<u8>,
        order_token: Vec<u8>,
        before: Option<BeforeImage>,
    ) -> Vec<WalRowMeta> {
        let mut meta = WalRowMeta::new(mutation, event_id, order_token);
        if let Some(before) = before {
            meta = meta.with_before(before);
        }
        vec![meta]
    }

    /// Build a lexicographically-sortable order token from binlog
    /// timestamp (seconds since epoch, upper 32 bits) and log position
    /// (lower 32 bits).
    fn binlog_order_token(timestamp: u32, position: u64) -> Vec<u8> {
        let combined = ((timestamp as u64) << 32) | (position & 0xFFFF_FFFF);
        combined.to_be_bytes().to_vec()
    }

    // -----------------------------------------------------------------------
    // CDC sync via binlog replication
    // -----------------------------------------------------------------------

    async fn sync_cdc(
        &mut self,
        ctx: Arc<dyn SourceSyncContext>,
        mode: SourceCdcMode,
    ) -> Result<(), std::io::Error> {
        info!("MySQL CDC: starting binlog replication");

        let server_id = self.config.server_id.unwrap_or(1);

        let (pool, mut conn) = Self::connect_pool(&self.config)
            .await
            .map_err(|e| std::io::Error::other(format!("MySQL connect: {}", e)))?;

        let db_name = Self::get_database_name(&mut conn).await?;

        // Check for stored checkpoint to enable resume
        let checkpoint_key = format!("mysql:{}:binlog", db_name);
        let stored_checkpoint =
            load_checkpoint_payload::<MysqlCheckpoint>(ctx.as_ref(), &checkpoint_key)?;
        let resume_mode = stored_checkpoint.is_some();

        let (binlog_file, binlog_pos) = if let Some(ref ckpt) = stored_checkpoint {
            info!(
                "MySQL CDC: resuming from stored binlog position {}:{}",
                ckpt.binlog_file, ckpt.binlog_position
            );
            (ckpt.binlog_file.clone(), ckpt.binlog_position)
        } else {
            // 1. Capture binlog position before snapshot
            let (file, pos) = Self::get_binlog_position(&mut conn).await?;
            info!("MySQL CDC: captured binlog position {}:{}", file, pos);
            (file, pos)
        };

        // 2. Pre-fetch column names for binlog row → JSON conversion
        let column_map = Self::fetch_column_names(&mut conn).await?;
        let pk_map = Self::fetch_primary_key_columns(&mut conn).await?;

        // 3. Discover tables
        let should_run_snapshot = mode.includes_initial_snapshot() && !resume_mode;
        let tables = if should_run_snapshot {
            match &self.config.tables {
                Some(t) => t.clone(),
                None => Self::discover_tables(&mut conn)
                    .await
                    .map_err(|e| std::io::Error::other(format!("Discover tables: {}", e)))?,
            }
        } else {
            match (resume_mode, mode) {
                (true, _) => {
                    info!("MySQL CDC: skipping snapshot (resuming from stored binlog position)")
                }
                (false, SourceCdcMode::CdcOnly) => {
                    info!("MySQL CDC: cdc_only mode skips initial snapshot")
                }
                _ => {}
            }
            Vec::new()
        };

        // 4. Initial snapshot anchored to binlog position
        let anchor_token = Self::binlog_order_token(0, binlog_pos);
        let anchor_event_id = format!("{}:{}", binlog_file, binlog_pos).into_bytes();

        let meta = WalRowMeta::new(MutationKind::Snapshot, anchor_event_id, anchor_token);
        for table_fq in &tables {
            let parts: Vec<&str> = table_fq.splitn(2, '.').collect();
            let (schema, table) = if parts.len() == 2 {
                (parts[0], parts[1])
            } else {
                (db_name.as_str(), parts[0])
            };
            info!("CDC snapshot: reading {}", table_fq);
            Self::copy_snapshot_table(
                &pool,
                schema,
                table,
                table_fq,
                &db_name,
                Arc::clone(&ctx),
                Some(meta.clone()),
                snapshot_batch_rows(self.config.batch_size_rows),
            )
            .await?;
        }

        if should_run_snapshot {
            store_checkpoint_payload(
                ctx.as_ref(),
                &checkpoint_key,
                &MysqlCheckpoint {
                    binlog_file: binlog_file.clone(),
                    binlog_position: binlog_pos,
                },
            )?;
        }

        info!("MySQL CDC: bootstrap complete, switching to binlog stream");

        // 5. Open binlog stream from captured position.
        //    get_binlog_stream() consumes the Conn, so acquire a fresh one.
        let conn2 = pool
            .get_conn()
            .await
            .map_err(|e| std::io::Error::other(format!("MySQL binlog connect: {}", e)))?;

        let request = BinlogStreamRequest::new(server_id)
            .with_filename(binlog_file.as_bytes())
            .with_pos(binlog_pos);

        let mut binlog_stream = conn2
            .get_binlog_stream(request)
            .await
            .map_err(|e| std::io::Error::other(format!("Binlog stream open: {}", e)))?;

        let idle_timeout = self
            .config
            .cdc_idle_timeout_seconds
            .filter(|seconds| *seconds > 0)
            .map(Duration::from_secs);
        let mut last_data = Instant::now();

        // 6. Process binlog events
        loop {
            let event_result = if let Some(idle_timeout) = idle_timeout {
                let Some(remaining) = idle_remaining(idle_timeout, last_data.elapsed()) else {
                    info!(
                        "MySQL CDC idle timeout reached after {}s; stopping binlog stream",
                        idle_timeout.as_secs()
                    );
                    break;
                };
                match tokio::time::timeout(remaining, binlog_stream.next()).await {
                    Ok(next) => next,
                    Err(_) => {
                        info!(
                            "MySQL CDC idle timeout reached after {}s; stopping binlog stream",
                            idle_timeout.as_secs()
                        );
                        break;
                    }
                }
            } else {
                binlog_stream.next().await
            };
            let Some(event_result) = event_result else {
                break;
            };
            let event = match event_result {
                Ok(e) => e,
                Err(e) => {
                    return Err(std::io::Error::other(format!(
                        "MySQL CDC: binlog event error: {e}"
                    )));
                }
            };

            let header = event.header();
            let timestamp = header.timestamp();
            let log_pos = header.log_pos();
            let evt_raw = header.event_type_raw();

            let mutation = match mysql_row_mutation(evt_raw) {
                Some(kind) => kind,
                None => continue,
            };
            last_data = Instant::now();

            let event_data = match event.read_data() {
                Ok(Some(d)) => d,
                Ok(None) => {
                    return Err(std::io::Error::other("MySQL CDC: row event has no payload"));
                }
                Err(e) => {
                    return Err(std::io::Error::other(format!(
                        "MySQL CDC: failed to parse binlog event: {e}"
                    )));
                }
            };

            // Extract the RowsEvent payload (all row-event variants collapse
            // into EventData::RowsEvent in mysql_common).
            let rows_data = match event_data {
                mysql_async::binlog::events::EventData::RowsEvent(r) => r,
                _ => {
                    return Err(std::io::Error::other(format!(
                        "MySQL CDC: event type {evt_raw} did not decode as RowsEvent"
                    )));
                }
            };

            let table_id = rows_data.table_id();
            let tme = require_table_map(binlog_stream.get_tme(table_id), table_id)?;

            let tme_db = tme.database_name().to_string();
            let tme_table = tme.table_name().to_string();
            let fq_table = format!("{}.{}", tme_db, tme_table);

            let columns = column_map.get(&fq_table);
            let order_token = Self::binlog_order_token(timestamp, log_pos as u64);
            let event_id = format!("{}:{}", binlog_file, log_pos).into_bytes();

            let offset_key = OffsetKey {
                namespace: mysql_table_namespace(&tme_table),
                partition: fq_table.clone(),
            };

            for row_result in rows_data.rows(tme) {
                let (before, after) = match row_result {
                    Ok(pair) => pair,
                    Err(e) => {
                        return Err(std::io::Error::other(format!(
                            "MySQL CDC: row parse error: {e}"
                        )));
                    }
                };

                let pk_names = pk_map.get(&fq_table).cloned().unwrap_or_default();
                let row_before = match mutation {
                    MutationKind::Update => {
                        let Some(old) = before.as_ref() else {
                            return Err(std::io::Error::other(
                                "MySQL CDC UPDATE is missing the binlog before-image (require binlog_row_image=FULL)",
                            ));
                        };
                        let old_map = Self::binlog_row_to_map(columns, old)?;
                        Some(
                            Self::before_from_json_map(&old_map, &pk_names).ok_or_else(|| {
                                std::io::Error::other(
                                    "MySQL CDC UPDATE before-image has no primary key",
                                )
                            })?,
                        )
                    }
                    MutationKind::Delete => {
                        let Some(old) = before.as_ref() else {
                            return Err(std::io::Error::other(
                                "MySQL CDC DELETE is missing the binlog before-image (require binlog_row_image=FULL)",
                            ));
                        };
                        Some(
                            Self::before_from_json_map(
                                &Self::binlog_row_to_map(columns, old)?,
                                &pk_names,
                            )
                            .ok_or_else(|| {
                                std::io::Error::other(
                                    "MySQL CDC DELETE before-image has no primary key",
                                )
                            })?,
                        )
                    }
                    _ => None,
                };

                // INSERT/UPDATE use the after-image; DELETE uses before-image.
                let values = match mutation {
                    MutationKind::Delete => before,
                    _ => after,
                };
                let Some(values) = values else {
                    return Err(std::io::Error::other(match mutation {
                        MutationKind::Update => {
                            "MySQL CDC UPDATE is missing the binlog after-image"
                        }
                        MutationKind::Delete => {
                            "MySQL CDC DELETE is missing the binlog before-image"
                        }
                        _ => "MySQL CDC row event is missing the payload image",
                    }));
                };

                let mysql_values = Self::binlog_mysql_values(&values)?;
                let n = mysql_values.len();
                let batch = Self::cdc_ingest_batch(
                    offset_key.clone(),
                    Self::binlog_column_names(columns, n)?,
                    Self::binlog_column_types(&tme, n)?,
                    &mysql_values,
                    format!("mysql://{}/{}", db_name, fq_table),
                    Some(offset_key.namespace.clone()),
                    Some(Self::cdc_wal_rows(
                        mutation,
                        event_id.clone(),
                        order_token.clone(),
                        row_before,
                    )),
                )?;

                submit_payload_batches_durable(ctx.as_ref(), vec![batch])?;
            }

            store_checkpoint_payload(
                ctx.as_ref(),
                &checkpoint_key,
                &MysqlCheckpoint {
                    binlog_file: binlog_file.clone(),
                    binlog_position: log_pos as u64,
                },
            )?;
        }

        info!("MySQL CDC: binlog stream ended");
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Snapshot/query path for non-CDC operation
    // -----------------------------------------------------------------------

    async fn sync_query(
        &mut self,
        ctx: Arc<dyn SourceSyncContext>,
        cdc_tag: bool,
    ) -> std::io::Result<()> {
        info!("MySQL input plugin starting sync");

        let (pool, mut conn) = Self::connect_pool(&self.config)
            .await
            .map_err(|e| std::io::Error::other(format!("MySQL connect: {e}")))?;

        let db_name = Self::get_database_name(&mut conn).await?;

        let tables = match &self.config.tables {
            Some(t) => t.clone(),
            None => {
                let t = Self::discover_tables(&mut conn).await.map_err(|e| {
                    std::io::Error::other(format!("Failed to discover MySQL tables: {e}"))
                })?;
                info!("Discovered {} tables from MySQL", t.len());
                t
            }
        };

        for table_fq in &tables {
            let parts: Vec<&str> = table_fq.splitn(2, '.').collect();
            let (schema, table) = if parts.len() == 2 {
                (parts[0], parts[1])
            } else {
                (db_name.as_str(), parts[0])
            };
            info!("Ingesting table: {}", table_fq);
            let meta = if cdc_tag {
                Some(WalRowMeta::new(
                    MutationKind::Snapshot,
                    table_fq.as_bytes().to_vec(),
                    table_fq.as_bytes().to_vec(),
                ))
            } else {
                None
            };
            Self::copy_snapshot_table(
                &pool,
                schema,
                table,
                table_fq,
                &db_name,
                Arc::clone(&ctx),
                meta,
                snapshot_batch_rows(self.config.batch_size_rows),
            )
            .await?;
        }

        info!("MySQL input plugin sync complete");
        Ok(())
    }
}

#[async_trait]
impl DataSource for DataSourceMysqlPlugin {
    async fn sync(&mut self, ctx: Arc<dyn SourceSyncContext>) -> Result<(), std::io::Error> {
        match self.cdc_mode() {
            SourceCdcMode::Snapshot => {
                self.sync_query(ctx, false).await?;
                Ok(())
            }
            mode @ (SourceCdcMode::SnapshotThenCdc | SourceCdcMode::CdcOnly) => {
                self.sync_cdc(ctx, mode).await
            }
        }
    }

    fn execution_contract(&self) -> SourceExecutionContract {
        let mode = self.cdc_mode();
        if mode.includes_cdc_stream() {
            let once = if self
                .config
                .cdc_idle_timeout_seconds
                .filter(|s| *s > 0)
                .is_some()
            {
                SourceOnceContract::PluginIdleBounded
            } else {
                SourceOnceContract::HostIdleBounded
            };
            SourceExecutionContract::configurable_cdc(mode, &source_capabilities::MYSQL, once)
        } else {
            SourceExecutionContract::configurable_cdc(
                mode,
                &source_capabilities::MYSQL,
                SourceOnceContract::Finite,
            )
        }
    }
}

const WRITE_ROWS_V1: u8 = 23;
const UPDATE_ROWS_V1: u8 = 24;
const DELETE_ROWS_V1: u8 = 25;
const WRITE_ROWS_V2: u8 = 30;
const UPDATE_ROWS_V2: u8 = 31;
const DELETE_ROWS_V2: u8 = 32;

fn mysql_row_mutation(evt_raw: u8) -> Option<MutationKind> {
    match evt_raw {
        WRITE_ROWS_V1 | WRITE_ROWS_V2 => Some(MutationKind::Insert),
        UPDATE_ROWS_V1 | UPDATE_ROWS_V2 => Some(MutationKind::Update),
        DELETE_ROWS_V1 | DELETE_ROWS_V2 => Some(MutationKind::Delete),
        _ => None,
    }
}

fn idle_remaining(idle: Duration, since_data: Duration) -> Option<Duration> {
    idle.checked_sub(since_data).filter(|left| !left.is_zero())
}

fn mysql_table_namespace(table: &str) -> String {
    format!("mysql.{table}")
}

fn require_table_map<T>(tme: Option<T>, table_id: u64) -> io::Result<T> {
    tme.ok_or_else(|| {
        io::Error::other(format!(
            "MySQL CDC: no cached TableMapEvent for table_id {table_id}"
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binlog_heartbeats_do_not_reset_cdc_idle() {
        assert!(mysql_row_mutation(2).is_none(), "QUERY");
        assert!(mysql_row_mutation(4).is_none(), "ROTATE");
        assert!(mysql_row_mutation(19).is_none(), "TABLE_MAP");
        assert!(mysql_row_mutation(27).is_none(), "HEARTBEAT");
        assert!(mysql_row_mutation(33).is_none(), "GTID");
        assert_eq!(mysql_row_mutation(23), Some(MutationKind::Insert));
        assert_eq!(mysql_row_mutation(24), Some(MutationKind::Update));
        assert_eq!(mysql_row_mutation(25), Some(MutationKind::Delete));
        assert_eq!(mysql_row_mutation(30), Some(MutationKind::Insert));
        assert_eq!(mysql_row_mutation(31), Some(MutationKind::Update));
        assert_eq!(mysql_row_mutation(32), Some(MutationKind::Delete));
        assert_eq!(
            idle_remaining(Duration::from_secs(5), Duration::from_secs(5)),
            None
        );
        let prod = include_str!("mysql.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production source");
        assert!(prod.contains("idle_remaining"));
        assert!(prod.contains("mysql_row_mutation"));
    }

    #[test]
    fn test_binlog_order_token_lexicographic_ordering() {
        let earlier = DataSourceMysqlPlugin::binlog_order_token(1, 100);
        let later = DataSourceMysqlPlugin::binlog_order_token(2, 50);
        assert!(
            earlier < later,
            "timestamp=1,pos=100 must sort before timestamp=2,pos=50"
        );
    }

    #[test]
    fn test_binlog_order_token_same_timestamp_orders_by_position() {
        let a = DataSourceMysqlPlugin::binlog_order_token(100, 200);
        let b = DataSourceMysqlPlugin::binlog_order_token(100, 300);
        assert!(a < b, "same timestamp: lower position must sort first");
    }

    #[test]
    fn test_binlog_order_token_is_8_bytes() {
        let token = DataSourceMysqlPlugin::binlog_order_token(42, 99);
        assert_eq!(
            token.len(),
            8,
            "order token must be 8 bytes (u64 big-endian)"
        );
    }

    #[test]
    fn snapshot_uses_one_consistent_transaction() {
        let src = include_str!("mysql.rs");
        let prod = src.split("#[cfg(test)]").next().expect("production source");
        assert!(prod.contains("START TRANSACTION WITH CONSISTENT SNAPSHOT"));
        assert!(!prod.contains(".expect(\"builder\")"));
        assert_eq!(mysql_table_namespace("orders"), "mysql.orders");
        assert!(prod.contains("mysql_table_namespace(table)"));
        assert!(prod.contains("mysql_table_namespace(&tme_table)"));
        assert!(
            !prod.contains("Some(tme_table.clone())"),
            "binlog IngestBatch namespace must be mysql.orders, not the table name"
        );
        assert!(prod.contains("Some(offset_key.namespace.clone())"));
        assert!(!prod.contains("mysql.{}.{}.{}"));
        assert!(!prod.contains("mysql:{}.{}.{}"));
        assert!(!prod.contains("JoinSet"));
        assert!(!prod.contains("consistent_snapshot: false"));
        assert!(!prod.contains("from_utf8_lossy"));
    }

    #[test]
    fn binlog_decode_does_not_invent_names_or_nulls() {
        assert!(DataSourceMysqlPlugin::binlog_column_names(None, 1).is_err());
        assert!(DataSourceMysqlPlugin::binlog_column_names(Some(&vec!["id".into()]), 2).is_err());
        let prod = include_str!("mysql.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production source");
        assert!(!prod.contains("unwrap_or(MysqlValue::NULL)"));
        assert!(!prod.contains("unwrap_or(ColumnType::MYSQL_TYPE_STRING)"));
        assert!(!prod.contains("format!(\"col_{i}\")"));
    }

    #[test]
    fn missing_table_map_fails_closed() {
        let err = require_table_map(None::<()>, 9).unwrap_err();
        assert!(err.to_string().contains("table_id 9"));
        let prod = include_str!("mysql.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production source");
        assert!(
            !prod.contains("MySQL CDC: no cached TableMapEvent for table_id {}"),
            "missing TableMapEvent must not warn-and-continue"
        );
        assert!(prod.contains("require_table_map(binlog_stream.get_tme(table_id), table_id)"));
    }

    #[test]
    fn test_binlog_order_token_encodes_big_endian() {
        let token = DataSourceMysqlPlugin::binlog_order_token(1, 0);
        let expected: u64 = 1u64 << 32;
        assert_eq!(token, expected.to_be_bytes().to_vec());
    }

    #[test]
    fn cdc_row_submit_is_one_batch_without_source_transaction_id() {
        let batch = DataSourceMysqlPlugin::cdc_ingest_batch(
            OffsetKey {
                namespace: "mysql:db.s.t".into(),
                partition: "s.t".into(),
            },
            vec!["id".into()],
            vec![ColumnType::MYSQL_TYPE_LONG],
            &[MysqlValue::Int(1)],
            "mysql://db/s.t".into(),
            Some("t".into()),
            Some(DataSourceMysqlPlugin::cdc_wal_rows(
                MutationKind::Insert,
                b"bin:1".to_vec(),
                vec![0, 0, 0, 1],
                None,
            )),
        )
        .unwrap();
        let rows = batch.cdc_rows.as_ref().unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].source_transaction_id.is_none());
        assert!(rows[0].before.is_none());
        let submit = vec![batch];
        assert_eq!(submit.len(), 1);
    }

    #[test]
    fn cdc_row_arrow_keeps_int64() {
        let batch = DataSourceMysqlPlugin::cdc_ingest_batch(
            OffsetKey {
                namespace: "mysql:db.s.t".into(),
                partition: "s.t".into(),
            },
            vec!["id".into()],
            vec![ColumnType::MYSQL_TYPE_LONG],
            &[MysqlValue::Int(1)],
            "mysql://db/s.t".into(),
            Some("t".into()),
            None,
        )
        .unwrap();
        let reader =
            arrow::ipc::reader::StreamReader::try_new(std::io::Cursor::new(batch.data), None)
                .unwrap();
        let rb = reader.into_iter().next().unwrap().unwrap();
        assert_eq!(
            rb.schema().field(0).data_type(),
            &arrow::datatypes::DataType::Int64
        );
    }

    #[test]
    fn update_stamps_binlog_before_on_primary_key() {
        let mut old = Map::new();
        old.insert("id".into(), json!(1));
        old.insert("name".into(), json!("alpha"));
        let before = DataSourceMysqlPlugin::before_from_json_map(&old, &["id".into()]).unwrap();
        let rows = DataSourceMysqlPlugin::cdc_wal_rows(
            MutationKind::Update,
            b"bin:9".to_vec(),
            vec![0, 0, 0, 9],
            Some(before.clone()),
        );
        assert_eq!(rows[0].mutation, MutationKind::Update);
        let stamped = rows[0].before.as_ref().expect("UPDATE stamps before");
        assert_eq!(stamped.key, before.key);
        let row: Value = serde_json::from_slice(&stamped.row).unwrap();
        assert_eq!(row["name"], "alpha");
        assert_eq!(row["id"], 1);
    }

    #[test]
    fn delete_stamps_binlog_before_on_primary_key() {
        let mut old = Map::new();
        old.insert("id".into(), json!(2));
        old.insert("name".into(), json!("beta"));
        let before = DataSourceMysqlPlugin::before_from_json_map(&old, &["id".into()]).unwrap();
        let rows = DataSourceMysqlPlugin::cdc_wal_rows(
            MutationKind::Delete,
            b"bin:10".to_vec(),
            vec![0, 0, 0, 10],
            Some(before.clone()),
        );
        assert_eq!(rows[0].mutation, MutationKind::Delete);
        assert_eq!(rows[0].before.as_ref().unwrap().key, before.key);
    }

    #[test]
    fn before_from_json_map_without_primary_key_is_none() {
        let mut old = Map::new();
        old.insert("name".into(), json!("alpha"));
        assert!(DataSourceMysqlPlugin::before_from_json_map(&old, &[]).is_none());
        assert!(DataSourceMysqlPlugin::before_from_json_map(&old, &["id".into()]).is_none());
    }

    #[test]
    fn snapshot_row_count_batches_do_not_invent_a_source_transaction_id() {
        let mut current = vec![DataSourceMysqlPlugin::cdc_ingest_batch(
            OffsetKey {
                namespace: "mysql:db.s.t".into(),
                partition: "s.t".into(),
            },
            vec!["id".into()],
            vec![ColumnType::MYSQL_TYPE_LONG],
            &[MysqlValue::Int(1)],
            "mysql://db/s.t".into(),
            Some("t".into()),
            Some(vec![WalRowMeta::new(
                MutationKind::Snapshot,
                b"snap".to_vec(),
                vec![0; 8],
            )]),
        )
        .unwrap()];
        let full = take_row_count_batch(&mut current, 1).unwrap();
        assert_eq!(full.len(), 1);
        assert!(full[0].cdc_rows.as_ref().unwrap()[0]
            .source_transaction_id
            .is_none());
        assert!(current.is_empty());
    }
}
