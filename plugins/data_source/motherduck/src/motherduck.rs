use skippr_runtime_sdk::SkipprConfig;
use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use reqwest::Client;
use serde_derive::Deserialize;
use tracing::info;

use crate::helpers::plugin_config::PluginConfigEntry;
use crate::json_arrow::{JsonDataArrayDecoder, JsonTypedEncoder};
use skippr_runtime_sdk::helpers::configuration::runtime_child_config;
use skippr_runtime_sdk::helpers::snapshot_chunk::{snapshot_batch_rows, SnapshotChunkId};
use skippr_runtime_sdk::plugins::DataSource;
use skippr_runtime_sdk::snapshot::submit_snapshot_chunk;
use skippr_runtime_sdk::source_compat::SourceSyncContext;

#[derive(Debug, Deserialize, SkipprConfig, Clone)]
pub struct DataSourceMotherduckPluginConfig {
    #[skippr(secret)]
    pub motherduck_token: String,
    pub database: Option<String>,
    pub tables: Option<Vec<String>>,
    pub query: Option<String>,
    pub batch_size_rows: Option<usize>,
    pub format: Option<String>,
    pub batch_size_bytes: Option<i64>,
    pub batch_size_seconds: Option<i64>,
}

impl TryFrom<PluginConfigEntry> for DataSourceMotherduckPluginConfig {
    type Error = String;

    fn try_from(plugin_config: PluginConfigEntry) -> Result<Self, Self::Error> {
        plugin_config.decode_for_plugin("Motherduck")
    }
}

pub struct DataSourceMotherduckPlugin {
    config: DataSourceMotherduckPluginConfig,
    client: Client,
}

const MOTHERDUCK_SQL_ENDPOINT: &str = "https://api.motherduck.com/v1/sql";

impl DataSourceMotherduckPlugin {
    pub fn with_runtime_config(config: DataSourceMotherduckPluginConfig) -> Self {
        Self {
            config,
            client: Client::new(),
        }
    }

    async fn stream_sql(
        &self,
        sql: &str,
        ingest_config: &skippr_runtime_sdk::helpers::configuration::Config,
        ctx: &dyn SourceSyncContext,
        namespace: &str,
        source_uri: &str,
        batch_rows: usize,
    ) -> Result<(), std::io::Error> {
        let mut payload = serde_json::json!({ "sql": sql });
        if let Some(ref db) = self.config.database {
            payload["database"] = serde_json::json!(db);
        }

        let resp = self
            .client
            .post(MOTHERDUCK_SQL_ENDPOINT)
            .header(
                "Authorization",
                format!("Bearer {}", self.config.motherduck_token),
            )
            .header("Content-Type", "application/json")
            .json(&payload)
            .send()
            .await
            .map_err(|e| std::io::Error::other(format!("MotherDuck request: {e}")))?;

        let status = resp.status();
        if !status.is_success() {
            let body: serde_json::Value = resp
                .json()
                .await
                .map_err(|e| std::io::Error::other(format!("MotherDuck response parse: {e}")))?;
            let msg = body["message"]
                .as_str()
                .or_else(|| body["error"].as_str())
                .unwrap_or("unknown error");
            return Err(std::io::Error::other(format!(
                "MotherDuck API HTTP {status}: {msg}"
            )));
        }

        let mut stream = resp.bytes_stream();
        let mut decoder = JsonDataArrayDecoder::new();
        let mut encoder = JsonTypedEncoder::new();
        let mut maps = Vec::new();
        let mut chunk = SnapshotChunkId::first_in_range(0);
        while let Some(item) = stream.next().await {
            let bytes = item.map_err(|err| std::io::Error::other(err.to_string()))?;
            for map in decoder.push(&bytes)? {
                maps.push(map);
                if maps.len() >= batch_rows {
                    submit_typed_maps(
                        ctx,
                        ingest_config,
                        namespace,
                        source_uri,
                        chunk,
                        &mut encoder,
                        &maps,
                    )?;
                    maps.clear();
                    chunk = chunk.next_seq();
                }
            }
        }
        for map in decoder.finish()? {
            maps.push(map);
            if maps.len() >= batch_rows {
                submit_typed_maps(
                    ctx,
                    ingest_config,
                    namespace,
                    source_uri,
                    chunk,
                    &mut encoder,
                    &maps,
                )?;
                maps.clear();
                chunk = chunk.next_seq();
            }
        }
        if !maps.is_empty() {
            submit_typed_maps(
                ctx,
                ingest_config,
                namespace,
                source_uri,
                chunk,
                &mut encoder,
                &maps,
            )?;
        }
        Ok(())
    }
}

fn submit_typed_maps(
    ctx: &dyn SourceSyncContext,
    ingest_config: &skippr_runtime_sdk::helpers::configuration::Config,
    namespace: &str,
    source_uri: &str,
    chunk: SnapshotChunkId,
    encoder: &mut JsonTypedEncoder,
    maps: &[serde_json::Map<String, serde_json::Value>],
) -> Result<(), std::io::Error> {
    let batch = encoder.encode(maps)?;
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

#[async_trait]
impl DataSource for DataSourceMotherduckPlugin {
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
                            skippr_runtime_sdk::helpers::sql_ident::quote_pg_ident(t)
                        ),
                    )
                })
                .collect()
        } else {
            return Err(std::io::Error::other(
                "MotherDuck: must specify either 'tables' or 'query'",
            ));
        };

        let batch_rows = snapshot_batch_rows(self.config.batch_size_rows);
        let db_label = self.config.database.as_deref().unwrap_or("motherduck");
        let ingest_config = runtime_child_config();

        for (table_name, query) in &queries {
            let namespace = format!("motherduck.{db_label}.{table_name}");
            let source_uri = format!("motherduck://{db_label}/{table_name}");
            info!("MotherDuck input: querying {table_name}");
            self.stream_sql(
                query,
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
    use super::*;
    use arrow::datatypes::DataType;

    #[test]
    fn http_envelope_chunks_share_frozen_schema() {
        let body = br#"{"data":[{"id":1},{"id":2},{"id":3}]}"#;
        let mut decoder = JsonDataArrayDecoder::new();
        let mut encoder = JsonTypedEncoder::new();
        let mut maps = decoder.push(body).unwrap();
        maps.extend(decoder.finish().unwrap());
        assert_eq!(maps.len(), 3);
        let first = encoder.encode(&maps[..1]).unwrap();
        let rest = encoder.encode(&maps[1..]).unwrap();
        assert_eq!(
            first
                .schema()
                .field(first.schema().index_of("id").unwrap())
                .data_type(),
            &DataType::Int64
        );
        assert_eq!(
            rest.schema()
                .field(rest.schema().index_of("id").unwrap())
                .data_type(),
            &DataType::Int64
        );
        assert_eq!(rest.num_rows(), 2);
    }

    #[test]
    fn snapshot_sql_quotes_table_idents() {
        let prod = include_str!("motherduck.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production source");
        assert!(prod.contains("quote_pg_ident(t)"));
        assert!(!prod.contains("SELECT * FROM {t}"));
    }
}
