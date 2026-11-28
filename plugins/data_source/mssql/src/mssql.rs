use skippr_runtime_sdk::SkipprConfig;
use std::collections::HashMap;
use std::sync::Arc;

use futures::TryStreamExt;
use serde_derive::Deserialize;
use tiberius::{Client, Config as TiberiusConfig, QueryItem, Row};
use tokio::net::TcpStream;
use tokio_util::compat::TokioAsyncWriteCompatExt;
use tracing::info;

use crate::arrow_rows::MssqlArrowBuilder;
use crate::helpers::configuration::DataSourcePluginConfig;
use async_trait::async_trait;
use skippr_runtime_sdk::helpers::configuration::runtime_child_config;
use skippr_runtime_sdk::helpers::snapshot_chunk::{
    plan_integer_ranges, snapshot_batch_rows, snapshot_range_count, SnapshotChunkId,
};
use skippr_runtime_sdk::helpers::sql_ident::quote_mssql_ident;
use skippr_runtime_sdk::plugins::DataSource;
use skippr_runtime_sdk::snapshot::submit_snapshot_chunk;
use skippr_runtime_sdk::source_compat::SourceSyncContext;

#[derive(Debug, Deserialize, SkipprConfig, Clone)]
pub struct DataSourceMssqlPluginConfig {
    #[skippr(secret)]
    pub connection_string: String,
    pub tables: Option<Vec<String>>,
    pub batch_size_rows: Option<usize>,
    pub query_timeout_seconds: Option<u64>,
    pub format: Option<String>,
    pub batch_size_bytes: Option<i64>,
    pub batch_size_seconds: Option<i64>,
}

impl TryFrom<DataSourcePluginConfig> for DataSourceMssqlPluginConfig {
    type Error = String;

    fn try_from(plugin_config: DataSourcePluginConfig) -> Result<Self, Self::Error> {
        plugin_config.decode_for_plugin("Mssql")
    }
}

pub struct DataSourceMssqlPlugin {
    pub(crate) config: DataSourceMssqlPluginConfig,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct MssqlColumnSchema {
    name: String,
    data_type: String,
    /// When set, this column is a fixed-scale SQL decimal type and float wire values must be formatted as decimal strings.
    decimal_scale: Option<u8>,
}

impl DataSourceMssqlPlugin {
    pub fn with_runtime_config(config: DataSourceMssqlPluginConfig) -> Self {
        Self { config }
    }

    async fn connect(
        config: &DataSourceMssqlPluginConfig,
    ) -> Result<Client<tokio_util::compat::Compat<TcpStream>>, Box<dyn std::error::Error>> {
        let tib_config = TiberiusConfig::from_ado_string(&config.connection_string)?;

        let tcp = TcpStream::connect(tib_config.get_addr()).await?;
        tcp.set_nodelay(true)?;

        let client = Client::connect(tib_config, tcp.compat_write()).await?;
        Ok(client)
    }

    async fn discover_tables(
        client: &mut Client<tokio_util::compat::Compat<TcpStream>>,
    ) -> Result<Vec<String>, Box<dyn std::error::Error>> {
        let sql = "SELECT TABLE_SCHEMA, TABLE_NAME \
                    FROM INFORMATION_SCHEMA.TABLES \
                    WHERE TABLE_TYPE = 'BASE TABLE' \
                    ORDER BY TABLE_SCHEMA, TABLE_NAME";
        let stream = client.simple_query(sql).await?;
        let rows: Vec<Row> = stream.into_first_result().await?;
        let mut tables = Vec::new();
        for row in rows {
            let schema: &str = row.get(0).unwrap_or("dbo");
            let table: &str = row.get(1).unwrap_or("");
            if !table.is_empty() {
                tables.push(format!("{}.{}", schema, table));
            }
        }
        Ok(tables)
    }

    async fn get_database_name(
        client: &mut Client<tokio_util::compat::Compat<TcpStream>>,
    ) -> std::io::Result<String> {
        let stream = client
            .simple_query("SELECT DB_NAME()")
            .await
            .map_err(|err| std::io::Error::other(format!("SELECT DB_NAME() failed: {err}")))?;
        let rows = stream
            .into_first_result()
            .await
            .map_err(|err| std::io::Error::other(format!("SELECT DB_NAME() rows failed: {err}")))?;
        let name = rows
            .first()
            .and_then(|row| row.get::<&str, _>(0))
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                std::io::Error::other(
                    "MSSQL session has no current database; set DB_NAME() before snapshot",
                )
            })?;
        Ok(name.to_string())
    }

    fn sql_string_literal(value: &str) -> String {
        format!("'{}'", value.replace('\'', "''"))
    }

    async fn table_columns(
        client: &mut Client<tokio_util::compat::Compat<TcpStream>>,
        schema: &str,
        table: &str,
    ) -> Result<Vec<MssqlColumnSchema>, Box<dyn std::error::Error>> {
        let sql = format!(
            "SELECT COLUMN_NAME, DATA_TYPE, NUMERIC_SCALE \
             FROM INFORMATION_SCHEMA.COLUMNS \
             WHERE TABLE_SCHEMA = {} AND TABLE_NAME = {} \
             ORDER BY ORDINAL_POSITION",
            Self::sql_string_literal(schema),
            Self::sql_string_literal(table)
        );
        let stream = client.simple_query(sql).await?;
        let rows: Vec<Row> = stream.into_first_result().await?;
        let mut columns = Vec::new();
        for row in rows {
            let name: &str = row.get(0).unwrap_or("");
            let data_type: &str = row.get(1).unwrap_or("");
            let numeric_scale: Option<i32> = row.try_get::<i32, _>(2).ok().flatten();
            if !name.is_empty() && !data_type.is_empty() {
                let data_type = data_type.to_ascii_lowercase();
                let decimal_scale = Self::effective_decimal_scale(&data_type, numeric_scale);
                columns.push(MssqlColumnSchema {
                    name: name.to_string(),
                    data_type,
                    decimal_scale,
                });
            }
        }
        Ok(columns)
    }

    /// SQL Server `money` / `smallmoney` use scale 4; `decimal` / `numeric` use `NUMERIC_SCALE`.
    fn effective_decimal_scale(data_type: &str, numeric_scale: Option<i32>) -> Option<u8> {
        match data_type {
            "money" | "smallmoney" => Some(4),
            "decimal" | "numeric" => {
                let s = numeric_scale.unwrap_or(0);
                if s > 0 {
                    Some((s as u8).min(38))
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    fn catalog_decimal_scales(columns: &[MssqlColumnSchema]) -> HashMap<String, u8> {
        let mut m = HashMap::new();
        for c in columns {
            if let Some(scale) = c.decimal_scale {
                m.insert(c.name.to_ascii_lowercase(), scale);
            }
        }
        m
    }

    async fn integer_pk_predicates(
        client: &mut Client<tokio_util::compat::Compat<TcpStream>>,
        schema: &str,
        table: &str,
    ) -> Result<Vec<String>, std::io::Error> {
        let sql = format!(
            "SELECT c.name, t.name \
             FROM sys.indexes i \
             JOIN sys.index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id \
             JOIN sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id \
             JOIN sys.types t ON t.user_type_id = c.user_type_id \
             JOIN sys.tables tb ON tb.object_id = i.object_id \
             JOIN sys.schemas s ON s.schema_id = tb.schema_id \
             WHERE i.is_primary_key = 1 AND s.name = N{} AND tb.name = N{} \
             ORDER BY ic.key_ordinal",
            Self::sql_string_literal(schema),
            Self::sql_string_literal(table)
        );
        let stream = client.simple_query(&sql).await.map_err(|err| {
            std::io::Error::other(format!("MSSQL primary-key discovery failed: {err}"))
        })?;
        let rows = stream.into_first_result().await.map_err(|err| {
            std::io::Error::other(format!("MSSQL primary-key discovery failed: {err}"))
        })?;
        if rows.len() != 1 {
            return Ok(Vec::new());
        }
        let name: &str = rows[0].get(0).unwrap_or("");
        let data_type: &str = rows[0].get(1).unwrap_or("");
        if !matches!(
            data_type.to_ascii_lowercase().as_str(),
            "int" | "bigint" | "smallint" | "tinyint"
        ) {
            return Ok(Vec::new());
        }
        let q_name = quote_mssql_ident(name);
        let q_table = quote_mssql_ident(&format!("{schema}.{table}"));
        let bounds_sql = format!(
            "SELECT CAST(MIN({q_name}) AS BIGINT), CAST(MAX({q_name}) AS BIGINT) FROM {q_table}"
        );
        let stream = client.simple_query(&bounds_sql).await.map_err(|err| {
            std::io::Error::other(format!("MSSQL primary-key bounds failed: {err}"))
        })?;
        let rows = stream.into_first_result().await.map_err(|err| {
            std::io::Error::other(format!("MSSQL primary-key bounds failed: {err}"))
        })?;
        let Some(row) = rows.first() else {
            return Ok(Vec::new());
        };
        let min: Option<i64> = row.get(0);
        let max: Option<i64> = row.get(1);
        let (Some(min), Some(max)) = (min, max) else {
            return Ok(Vec::new());
        };
        let estimate_sql = format!(
            "SELECT SUM(ps.row_count) FROM sys.dm_db_partition_stats ps \
             JOIN sys.tables t ON t.object_id = ps.object_id \
             JOIN sys.schemas s ON s.schema_id = t.schema_id \
             WHERE s.name = N{} AND t.name = N{} AND ps.index_id IN (0, 1)",
            Self::sql_string_literal(schema),
            Self::sql_string_literal(table)
        );
        let estimated = match client.simple_query(&estimate_sql).await {
            Ok(stream) => stream
                .into_first_result()
                .await
                .ok()
                .and_then(|rows| rows.first().and_then(|row| row.get::<i64, _>(0)))
                .unwrap_or(0)
                .max(0) as u64,
            Err(_) => 0,
        };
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
        client: &mut Client<tokio_util::compat::Compat<TcpStream>>,
        sql: &str,
        range: u32,
        ingest_config: &skippr_runtime_sdk::helpers::configuration::Config,
        ctx: &dyn SourceSyncContext,
        namespace: &str,
        source_uri: &str,
        decimal_scales: &HashMap<String, u8>,
        batch_rows: usize,
    ) -> Result<(), std::io::Error> {
        let mut stream = client
            .simple_query(sql)
            .await
            .map_err(|err| std::io::Error::other(err.to_string()))?;
        let mut builder: Option<MssqlArrowBuilder> = None;
        let mut chunk = SnapshotChunkId::first_in_range(range);
        while let Some(item) = stream
            .try_next()
            .await
            .map_err(|err| std::io::Error::other(err.to_string()))?
        {
            match item {
                QueryItem::Metadata(meta) => {
                    builder = Some(MssqlArrowBuilder::from_columns(meta.columns())?);
                }
                QueryItem::Row(row) => {
                    let sink = builder.as_mut().ok_or_else(|| {
                        std::io::Error::other("MSSQL row arrived before result metadata")
                    })?;
                    sink.append_row(&row, decimal_scales)?;
                    if sink.rows() >= batch_rows {
                        Self::flush_arrow(ingest_config, ctx, namespace, source_uri, chunk, sink)?;
                        chunk = chunk.next_seq();
                    }
                }
            }
        }
        if let Some(sink) = builder.as_mut() {
            if sink.rows() > 0 {
                Self::flush_arrow(ingest_config, ctx, namespace, source_uri, chunk, sink)?;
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
        builder: &mut MssqlArrowBuilder,
    ) -> Result<(), std::io::Error> {
        let batch = builder.finish()?;
        submit_snapshot_chunk(
            ctx,
            ingest_config,
            namespace.to_string(),
            chunk,
            source_uri.to_string(),
            &batch,
            None,
        )
    }

    pub async fn run_sync(
        &mut self,
        ctx: Arc<dyn SourceSyncContext>,
    ) -> Result<(), std::io::Error> {
        info!("MSSQL input plugin starting sync");

        let mut client = Self::connect(&self.config)
            .await
            .map_err(|err| std::io::Error::other(format!("Failed to connect to MSSQL: {err}")))?;

        let db_name = Self::get_database_name(&mut client).await?;

        let tables = match &self.config.tables {
            Some(t) => t.clone(),
            None => {
                let discovered = Self::discover_tables(&mut client).await.map_err(|err| {
                    std::io::Error::other(format!("Failed to discover MSSQL tables: {err}"))
                })?;
                info!("Discovered {} tables from MSSQL", discovered.len());
                discovered
            }
        };

        let ingest_config = runtime_child_config();
        let batch_rows = snapshot_batch_rows(self.config.batch_size_rows);
        {
            let stream = client
                .simple_query("SET TRANSACTION ISOLATION LEVEL SNAPSHOT; BEGIN TRANSACTION;")
                .await
                .map_err(|err| {
                    std::io::Error::other(format!(
                        "MSSQL SET TRANSACTION ISOLATION LEVEL SNAPSHOT failed: {err}"
                    ))
                })?;
            stream.into_first_result().await.map_err(|err| {
                std::io::Error::other(format!("MSSQL BEGIN TRANSACTION SNAPSHOT failed: {err}"))
            })?;
        }
        for table_fq in &tables {
            let parts: Vec<&str> = table_fq.splitn(2, '.').collect();
            let (schema, table) = if parts.len() == 2 {
                (parts[0], parts[1])
            } else {
                ("dbo", parts[0])
            };

            let namespace = format!("mssql.{}.{}.{}", db_name, schema, table);
            info!("Ingesting table: {} -> namespace: {}", table_fq, namespace);

            let columns = Self::table_columns(&mut client, schema, table)
                .await
                .map_err(|err| {
                    std::io::Error::other(format!("Failed to read schema for {table_fq}: {err}"))
                })?;
            let decimal_scales = Self::catalog_decimal_scales(&columns);
            let predicates = Self::integer_pk_predicates(&mut client, schema, table).await?;
            let source_uri = format!("mssql://{}/{}", db_name, table_fq);
            if predicates.is_empty() {
                let query_sql = format!(
                    "SELECT * FROM {}",
                    quote_mssql_ident(&format!("{schema}.{table}"))
                );
                Self::stream_select(
                    &mut client,
                    &query_sql,
                    0,
                    &ingest_config,
                    ctx.as_ref(),
                    &namespace,
                    &source_uri,
                    &decimal_scales,
                    batch_rows,
                )
                .await
                .map_err(|err| {
                    std::io::Error::other(format!("Failed to query table {table_fq}: {err}"))
                })?;
            } else {
                for (range, pred) in predicates.into_iter().enumerate() {
                    let query_sql = format!(
                        "SELECT * FROM {} WHERE {}",
                        quote_mssql_ident(&format!("{schema}.{table}")),
                        pred
                    );
                    Self::stream_select(
                        &mut client,
                        &query_sql,
                        range as u32,
                        &ingest_config,
                        ctx.as_ref(),
                        &namespace,
                        &source_uri,
                        &decimal_scales,
                        batch_rows,
                    )
                    .await
                    .map_err(|err| {
                        std::io::Error::other(format!("Failed to query table {table_fq}: {err}"))
                    })?;
                }
            }
        }

        {
            let stream = client
                .simple_query("COMMIT TRANSACTION;")
                .await
                .map_err(|err| {
                    std::io::Error::other(format!("MSSQL COMMIT TRANSACTION failed: {err}"))
                })?;
            stream.into_first_result().await.map_err(|err| {
                std::io::Error::other(format!("MSSQL COMMIT TRANSACTION rows failed: {err}"))
            })?;
        }

        info!("MSSQL input plugin sync complete");
        Ok(())
    }
}

#[async_trait]
impl DataSource for DataSourceMssqlPlugin {
    async fn sync(&mut self, ctx: Arc<dyn SourceSyncContext>) -> Result<(), std::io::Error> {
        self.run_sync(ctx).await
    }

    fn execution_contract(&self) -> skippr_runtime_sdk::plugins::SourceExecutionContract {
        skippr_runtime_sdk::plugins::SourceExecutionContract::finite()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integer_pk_bounds_cast_to_bigint() {
        let prod = include_str!("mssql.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production source");
        assert!(prod.contains("CAST(MIN({q_name}) AS BIGINT)"));
        assert!(prod.contains("CAST(MAX({q_name}) AS BIGINT)"));
        assert!(!prod.contains("s.name = N'{schema}'"));
    }

    #[test]
    fn snapshot_uses_one_consistent_transaction() {
        let prod = include_str!("mssql.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production source");
        assert!(prod.contains("SET TRANSACTION ISOLATION LEVEL SNAPSHOT"));
        assert!(prod.contains("BEGIN TRANSACTION"));
        assert!(prod.contains("COMMIT TRANSACTION"));
        assert!(!prod.contains("JoinSet"));
        assert!(!prod.contains("SNAPSHOT_RANGE_PARALLELISM"));
    }

    #[test]
    fn snapshot_database_name_does_not_invent_unknown() {
        let src = include_str!("mssql.rs");
        let prod = src.split("#[cfg(test)]").next().expect("production source");
        assert!(!prod.contains("\"unknown\""));
        assert!(prod.contains("set DB_NAME() before snapshot"));
    }

    #[test]
    fn effective_decimal_scale_matches_sql_server_rules() {
        assert_eq!(
            DataSourceMssqlPlugin::effective_decimal_scale("decimal", Some(2)),
            Some(2)
        );
        assert_eq!(
            DataSourceMssqlPlugin::effective_decimal_scale("numeric", Some(9)),
            Some(9)
        );
        assert_eq!(
            DataSourceMssqlPlugin::effective_decimal_scale("decimal", Some(0)),
            None
        );
        assert_eq!(
            DataSourceMssqlPlugin::effective_decimal_scale("money", None),
            Some(4)
        );
        assert_eq!(
            DataSourceMssqlPlugin::effective_decimal_scale("nvarchar", None),
            None
        );
    }

    #[test]
    fn catalog_decimal_scales_is_case_insensitive_lookup_ready() {
        let cols = [
            MssqlColumnSchema {
                name: "Unit_Price".to_string(),
                data_type: "decimal".to_string(),
                decimal_scale: Some(2),
            },
            MssqlColumnSchema {
                name: "name".to_string(),
                data_type: "nvarchar".to_string(),
                decimal_scale: None,
            },
        ];
        let m = DataSourceMssqlPlugin::catalog_decimal_scales(&cols);
        assert_eq!(m.get("unit_price"), Some(&2u8));
        assert_eq!(m.get("name"), None);
    }

    #[cfg(feature = "mssql_integration")]
    #[tokio::test]
    async fn feature_decodes_seeded_mssql_dates_and_prices() {
        let connection_string = std::env::var("MSSQL_CONNECTION_STRING").unwrap_or_else(|_| {
            "server=tcp:127.0.0.1,1433;database=testdb;user id=sa;password=Skippr!Test123;TrustServerCertificate=true".to_string()
        });
        let config = DataSourceMssqlPluginConfig {
            connection_string,
            tables: None,
            batch_size_rows: None,
            query_timeout_seconds: None,
            format: None,
            batch_size_bytes: None,
            batch_size_seconds: None,
        };
        let mut client = DataSourceMssqlPlugin::connect(&config).await.unwrap();
        let mut stream = client
            .simple_query(
                "SELECT o.order_id, o.total_amount, o.placed_at, i.unit_price \
                 FROM dbo.orders o \
                 JOIN dbo.order_items i ON i.order_id = o.order_id \
                 WHERE o.order_id = 'o1' AND i.order_item_id = 'oi1'",
            )
            .await
            .unwrap();
        let mut builder: Option<MssqlArrowBuilder> = None;
        let mut scales = HashMap::new();
        scales.insert("total_amount".into(), 2u8);
        scales.insert("unit_price".into(), 2u8);
        while let Some(item) = stream.try_next().await.unwrap() {
            match item {
                QueryItem::Metadata(meta) => {
                    builder = Some(MssqlArrowBuilder::from_columns(meta.columns()).unwrap());
                }
                QueryItem::Row(row) => {
                    builder
                        .as_mut()
                        .expect("metadata")
                        .append_row(&row, &scales)
                        .unwrap();
                }
            }
        }
        let batch = builder
            .as_mut()
            .expect("seeded MSSQL row should exist")
            .finish()
            .unwrap();
        let order_id = batch.schema().index_of("order_id").unwrap();
        let total = batch.schema().index_of("total_amount").unwrap();
        let price = batch.schema().index_of("unit_price").unwrap();
        let placed = batch.schema().index_of("placed_at").unwrap();
        let ids = batch
            .column(order_id)
            .as_any()
            .downcast_ref::<arrow::array::StringArray>()
            .unwrap();
        assert_eq!(ids.value(0), "o1");
        let totals = batch
            .column(total)
            .as_any()
            .downcast_ref::<arrow::array::Decimal128Array>()
            .unwrap();
        assert_eq!(totals.value(0), 120_500_000_000);
        let prices = batch
            .column(price)
            .as_any()
            .downcast_ref::<arrow::array::Decimal128Array>()
            .unwrap();
        assert_eq!(prices.value(0), 50_000_000_000);
        let placed_at = batch
            .column(placed)
            .as_any()
            .downcast_ref::<arrow::array::TimestampMillisecondArray>()
            .unwrap();
        let expected = chrono::NaiveDate::from_ymd_opt(2025, 1, 3)
            .unwrap()
            .and_hms_opt(9, 15, 0)
            .unwrap()
            .and_utc()
            .timestamp_millis();
        assert_eq!(placed_at.value(0), expected);
    }
}
