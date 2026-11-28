use skippr_runtime_sdk::SkipprConfig;
use std::sync::Arc;

use async_trait::async_trait;
use aws_config::BehaviorVersion;
use aws_sdk_redshiftdata::types::StatusString;
use aws_sdk_redshiftdata::Client as RedshiftClient;
use serde_derive::Deserialize;
use tokio::time::{sleep, Duration};
use tracing::info;

use crate::arrow_rows::RedshiftArrowBuilder;
use crate::helpers::plugin_config::PluginConfigEntry;
use skippr_runtime_sdk::helpers::configuration::runtime_child_config;
use skippr_runtime_sdk::helpers::snapshot_chunk::{snapshot_batch_rows, SnapshotChunkId};
use skippr_runtime_sdk::plugins::DataSource;
use skippr_runtime_sdk::snapshot::submit_snapshot_chunk;
use skippr_runtime_sdk::source_compat::SourceSyncContext;

#[derive(Debug, Deserialize, SkipprConfig, Clone)]
pub struct DataSourceRedshiftPluginConfig {
    pub cluster_identifier: Option<String>,
    pub workgroup_name: Option<String>,
    pub database: String,
    pub db_user: Option<String>,
    pub tables: Option<Vec<String>>,
    pub query: Option<String>,
    pub batch_size_rows: Option<usize>,
    pub region: Option<String>,
    pub format: Option<String>,
    pub batch_size_bytes: Option<i64>,
    pub batch_size_seconds: Option<i64>,
}

impl TryFrom<PluginConfigEntry> for DataSourceRedshiftPluginConfig {
    type Error = String;

    fn try_from(plugin_config: PluginConfigEntry) -> Result<Self, Self::Error> {
        plugin_config.decode_for_plugin("Redshift")
    }
}

pub struct DataSourceRedshiftPlugin {
    config: DataSourceRedshiftPluginConfig,
    client: RedshiftClient,
}

impl DataSourceRedshiftPlugin {
    async fn from_config(config: DataSourceRedshiftPluginConfig) -> Self {
        let mut aws_builder = aws_config::defaults(BehaviorVersion::latest());
        if let Some(ref region) = config.region {
            aws_builder = aws_builder.region(aws_config::Region::new(region.clone()));
        }
        let aws_config = aws_builder.load().await;
        let client = RedshiftClient::new(&aws_config);

        Self { config, client }
    }

    pub async fn with_runtime_config(config: DataSourceRedshiftPluginConfig) -> Self {
        Self::from_config(config).await
    }

    async fn execute_and_stream(
        &self,
        sql: &str,
        ingest_config: &skippr_runtime_sdk::helpers::configuration::Config,
        ctx: &dyn SourceSyncContext,
        namespace: &str,
        source_uri: &str,
        batch_rows: usize,
    ) -> Result<(), std::io::Error> {
        let mut stmt = self
            .client
            .execute_statement()
            .database(&self.config.database)
            .sql(sql);
        if let Some(ref cluster) = self.config.cluster_identifier {
            stmt = stmt.cluster_identifier(cluster);
        }
        if let Some(ref wg) = self.config.workgroup_name {
            stmt = stmt.workgroup_name(wg);
        }
        if let Some(ref user) = self.config.db_user {
            stmt = stmt.db_user(user);
        }

        let result = stmt
            .send()
            .await
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        let statement_id = result
            .id()
            .filter(|id| !id.is_empty())
            .ok_or_else(|| std::io::Error::other("Redshift statement has no id"))?
            .to_string();

        loop {
            let desc = self
                .client
                .describe_statement()
                .id(&statement_id)
                .send()
                .await
                .map_err(|e| std::io::Error::other(e.to_string()))?;

            match desc.status() {
                Some(StatusString::Finished) => break,
                Some(StatusString::Failed | StatusString::Aborted) => {
                    return Err(std::io::Error::other(format!(
                        "Redshift statement {}: {}",
                        desc.status()
                            .map(|s| s.as_str().to_string())
                            .unwrap_or_default(),
                        desc.error().unwrap_or_default()
                    )));
                }
                Some(StatusString::Submitted | StatusString::Picked | StatusString::Started) => {
                    sleep(Duration::from_secs(1)).await;
                }
                Some(other) => {
                    return Err(std::io::Error::other(format!(
                        "Redshift statement has unknown status {other:?}"
                    )));
                }
                None => {
                    return Err(std::io::Error::other("Redshift statement has no status"));
                }
            }
        }

        let mut builder: Option<RedshiftArrowBuilder> = None;
        let mut chunk = SnapshotChunkId::first_in_range(0);
        let mut next_token: Option<String> = None;

        loop {
            let mut req = self.client.get_statement_result().id(&statement_id);
            if let Some(ref token) = next_token {
                req = req.next_token(token);
            }
            let page = req
                .send()
                .await
                .map_err(|e| std::io::Error::other(e.to_string()))?;

            if builder.is_none() {
                builder = Some(RedshiftArrowBuilder::from_metadata(page.column_metadata())?);
            }

            let sink = builder.as_mut().expect("builder");
            for record in page.records() {
                sink.append_record(record)?;
                if sink.rows() >= batch_rows {
                    flush_redshift(ctx, ingest_config, namespace, source_uri, chunk, sink)?;
                    chunk = chunk.next_seq();
                }
            }

            next_token = page.next_token().map(|s| s.to_string());
            if next_token.is_none() {
                break;
            }
        }

        if let Some(sink) = builder.as_mut() {
            if sink.rows() > 0 {
                flush_redshift(ctx, ingest_config, namespace, source_uri, chunk, sink)?;
            }
        }
        Ok(())
    }
}

fn flush_redshift(
    ctx: &dyn SourceSyncContext,
    ingest_config: &skippr_runtime_sdk::helpers::configuration::Config,
    namespace: &str,
    source_uri: &str,
    chunk: SnapshotChunkId,
    builder: &mut RedshiftArrowBuilder,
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

#[async_trait]
impl DataSource for DataSourceRedshiftPlugin {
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
                "Redshift: must specify either 'tables' or 'query'",
            ));
        };

        let ingest_config = runtime_child_config();
        let batch_rows = snapshot_batch_rows(self.config.batch_size_rows);
        for (table_name, query) in queries {
            let namespace = format!("redshift.{}.{}", self.config.database, table_name);
            let source_uri = format!("redshift://{}/{}", self.config.database, table_name);
            info!("Redshift: executing query for {table_name}");
            self.execute_and_stream(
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
    #[test]
    fn statement_status_is_typed() {
        let prod = include_str!("redshift.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production source");
        assert!(prod.contains("StatusString::Finished"));
        assert!(!prod.contains("unwrap_or_default().to_string()"));
        assert!(!prod.contains("\"FINISHED\""));
        assert!(!prod.contains("from_first_record"));
    }
}
