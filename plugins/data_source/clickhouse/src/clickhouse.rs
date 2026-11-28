use skippr_runtime_sdk::SkipprConfig;
use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use reqwest::Client;
use serde_derive::Deserialize;
use tracing::info;

use crate::helpers::plugin_config::PluginConfigEntry;
use skippr_runtime_sdk::helpers::configuration::runtime_child_config;
use skippr_runtime_sdk::helpers::snapshot_chunk::{snapshot_batch_rows, SnapshotChunkId};
use skippr_runtime_sdk::plugins::DataSource;
use skippr_runtime_sdk::snapshot::{slice_record_batch, submit_snapshot_chunk, ArrowIpcDecoder};
use skippr_runtime_sdk::source_compat::SourceSyncContext;

#[derive(Debug, Deserialize, SkipprConfig, Clone)]
pub struct DataSourceClickhousePluginConfig {
    pub url: String,
    pub database: Option<String>,
    pub user: Option<String>,
    #[skippr(secret)]
    pub password: Option<String>,
    pub tables: Option<Vec<String>>,
    pub query: Option<String>,
    pub batch_size_rows: Option<usize>,
    pub format: Option<String>,
    pub batch_size_bytes: Option<i64>,
    pub batch_size_seconds: Option<i64>,
}

impl TryFrom<PluginConfigEntry> for DataSourceClickhousePluginConfig {
    type Error = String;

    fn try_from(plugin_config: PluginConfigEntry) -> Result<Self, Self::Error> {
        plugin_config.decode_for_plugin("Clickhouse")
    }
}

pub struct DataSourceClickhousePlugin {
    config: DataSourceClickhousePluginConfig,
    client: Client,
}

impl DataSourceClickhousePlugin {
    pub fn with_runtime_config(config: DataSourceClickhousePluginConfig) -> Self {
        Self {
            config,
            client: Client::new(),
        }
    }

    async fn stream_arrow(
        &self,
        sql: &str,
        ingest_config: &skippr_runtime_sdk::helpers::configuration::Config,
        ctx: &dyn SourceSyncContext,
        namespace: &str,
        source_uri: &str,
        batch_rows: usize,
    ) -> Result<(), std::io::Error> {
        let full_query = arrow_stream_sql(sql);
        let mut req = self.client.post(&self.config.url).body(full_query);
        if let Some(ref user) = self.config.user {
            req = req.header("X-ClickHouse-User", user.as_str());
        }
        if let Some(ref password) = self.config.password {
            req = req.header("X-ClickHouse-Key", password.as_str());
        }
        if let Some(ref db) = self.config.database {
            req = req.header("X-ClickHouse-Database", db.as_str());
        }

        let resp = req
            .send()
            .await
            .map_err(|e| std::io::Error::other(format!("ClickHouse request failed: {e}")))?;

        if !resp.status().is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(std::io::Error::other(format!(
                "ClickHouse query error: {body}"
            )));
        }

        let mut stream = resp.bytes_stream();
        let mut decoder = ArrowIpcDecoder::new();
        let mut chunk = SnapshotChunkId::first_in_range(0);
        while let Some(item) = stream.next().await {
            let bytes = item.map_err(|err| std::io::Error::other(err.to_string()))?;
            for batch in decoder.push(&bytes)? {
                chunk = submit_sliced(
                    ctx,
                    ingest_config,
                    namespace,
                    source_uri,
                    batch_rows,
                    chunk,
                    &batch,
                )?;
            }
        }
        decoder.finish()?;
        Ok(())
    }
}

fn arrow_stream_sql(sql: &str) -> String {
    let sql = sql.trim().trim_end_matches(';').trim();
    format!("{sql} FORMAT ArrowStream")
}

fn submit_sliced(
    ctx: &dyn SourceSyncContext,
    ingest_config: &skippr_runtime_sdk::helpers::configuration::Config,
    namespace: &str,
    source_uri: &str,
    batch_rows: usize,
    mut chunk: SnapshotChunkId,
    batch: &arrow::record_batch::RecordBatch,
) -> Result<SnapshotChunkId, std::io::Error> {
    for slice in slice_record_batch(batch, batch_rows) {
        submit_snapshot_chunk(
            ctx,
            ingest_config,
            namespace.to_string(),
            chunk,
            source_uri.to_string(),
            &slice,
            None,
        )?;
        chunk = chunk.next_seq();
    }
    Ok(chunk)
}

#[async_trait]
impl DataSource for DataSourceClickhousePlugin {
    async fn sync(&mut self, ctx: Arc<dyn SourceSyncContext>) -> Result<(), std::io::Error> {
        let queries: Vec<(String, String)> = if let Some(ref q) = self.config.query {
            vec![("query".to_string(), q.clone())]
        } else if let Some(ref tables) = self.config.tables {
            tables
                .iter()
                .map(|t| {
                    (
                        t.clone(),
                        format!(
                            "SELECT * FROM {}",
                            skippr_runtime_sdk::helpers::sql_ident::quote_ch_ident(t)
                        ),
                    )
                })
                .collect()
        } else {
            return Err(std::io::Error::other(
                "ClickHouse: must specify either 'tables' or 'query'",
            ));
        };

        let batch_rows = snapshot_batch_rows(self.config.batch_size_rows);
        let db = self.config.database.as_deref().unwrap_or("default");
        let ingest_config = runtime_child_config();

        for (table_name, query) in queries {
            let namespace = format!("clickhouse.{db}.{table_name}");
            let source_uri = format!("clickhouse://{db}/{table_name}");
            info!("ClickHouse input: querying {table_name}");
            self.stream_arrow(
                &query,
                &ingest_config,
                ctx.as_ref(),
                &namespace,
                &source_uri,
                batch_rows,
            )
            .await?;
        }

        Ok(())
    }

    fn execution_contract(&self) -> skippr_runtime_sdk::plugins::SourceExecutionContract {
        skippr_runtime_sdk::plugins::SourceExecutionContract::finite()
    }
}

#[cfg(test)]
mod tests {
    use super::arrow_stream_sql;

    #[test]
    fn snapshot_sql_uses_arrow_stream_not_json_each_row() {
        let sql = arrow_stream_sql("SELECT * FROM orders;");
        assert_eq!(sql, "SELECT * FROM orders FORMAT ArrowStream");
        assert!(!sql.contains("JSONEachRow"));
    }
}
