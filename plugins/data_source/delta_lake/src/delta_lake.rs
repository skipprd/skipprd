use skippr_runtime_sdk::SkipprConfig;
use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use serde_derive::Deserialize;
use tracing::info;

use crate::helpers::plugin_config::PluginConfigEntry;
use skippr_runtime_sdk::helpers::configuration::runtime_child_config;
use skippr_runtime_sdk::helpers::snapshot_chunk::{
    snapshot_batch_rows, snapshot_row_windows, SnapshotChunkId,
};
use skippr_runtime_sdk::plugins::DataSource;
use skippr_runtime_sdk::snapshot::submit_snapshot_ipc;
use skippr_runtime_sdk::source_compat::SourceSyncContext;

#[derive(Debug, Deserialize, SkipprConfig, Clone)]
pub struct DataSourceDeltaLakePluginConfig {
    pub table_uri: String,
    #[serde(default)]
    pub storage_options: Option<HashMap<String, String>>,
    pub version: Option<i64>,
    pub filter: Option<String>,
    pub batch_size_rows: Option<usize>,
    pub format: Option<String>,
    pub batch_size_bytes: Option<i64>,
    pub batch_size_seconds: Option<i64>,
}

impl TryFrom<PluginConfigEntry> for DataSourceDeltaLakePluginConfig {
    type Error = String;

    fn try_from(plugin_config: PluginConfigEntry) -> Result<Self, Self::Error> {
        plugin_config.decode_for_plugin("DeltaLake")
    }
}

pub struct DataSourceDeltaLakePlugin {
    config: DataSourceDeltaLakePluginConfig,
}

impl DataSourceDeltaLakePlugin {
    pub fn with_runtime_config(config: DataSourceDeltaLakePluginConfig) -> Self {
        Self { config }
    }
}

fn slice_delta_batch(
    batch: &deltalake::arrow::record_batch::RecordBatch,
    max_rows: usize,
) -> Vec<deltalake::arrow::record_batch::RecordBatch> {
    snapshot_row_windows(batch.num_rows(), max_rows)
        .map(|(offset, len)| batch.slice(offset, len))
        .collect()
}

/// Delta Lake depends on Arrow 58; skipprd is Arrow 59, so this crate cannot
/// pass `deltalake::arrow::RecordBatch` into `encode_arrow_ipc`. StreamWriter
/// here produces Arrow IPC bytes; the host decodes them via `submit_snapshot_ipc`.
fn encode_delta_arrow_ipc(
    batch: &deltalake::arrow::record_batch::RecordBatch,
) -> Result<Vec<u8>, std::io::Error> {
    let mut bytes = Vec::new();
    {
        let mut writer = deltalake::arrow::ipc::writer::StreamWriter::try_new(
            &mut bytes,
            batch.schema().as_ref(),
        )
        .map_err(|err| std::io::Error::other(err.to_string()))?;
        writer
            .write(batch)
            .map_err(|err| std::io::Error::other(err.to_string()))?;
        writer
            .finish()
            .map_err(|err| std::io::Error::other(err.to_string()))?;
    }
    Ok(bytes)
}

#[async_trait]
impl DataSource for DataSourceDeltaLakePlugin {
    async fn sync(&mut self, sync_ctx: Arc<dyn SourceSyncContext>) -> Result<(), std::io::Error> {
        let storage_options = self.config.storage_options.clone().unwrap_or_default();

        let table_url = deltalake::ensure_table_uri(&self.config.table_uri)
            .map_err(|e| std::io::Error::other(format!("Delta Lake URI: {}", e)))?;

        let table = if let Some(version) = self.config.version {
            deltalake::open_table_with_version(table_url, version as u64)
                .await
                .map_err(|e| std::io::Error::other(format!("Delta Lake open: {}", e)))?
        } else {
            deltalake::open_table_with_storage_options(table_url, storage_options)
                .await
                .map_err(|e| std::io::Error::other(format!("Delta Lake open: {}", e)))?
        };

        info!(
            "Delta Lake: opened table {} (version {:?})",
            self.config.table_uri,
            table.version()
        );

        let df_ctx = deltalake::datafusion::prelude::SessionContext::new();
        let provider = table
            .table_provider()
            .await
            .map_err(|e| std::io::Error::other(format!("Delta table provider: {}", e)))?;
        df_ctx
            .register_table("delta_source", provider)
            .map_err(|e| std::io::Error::other(format!("Delta register: {}", e)))?;

        let sql = if let Some(ref filter) = self.config.filter {
            format!("SELECT * FROM delta_source WHERE {}", filter)
        } else {
            "SELECT * FROM delta_source".to_string()
        };

        let df = df_ctx
            .sql(&sql)
            .await
            .map_err(|e| std::io::Error::other(format!("Delta query: {}", e)))?;

        let mut stream = df
            .execute_stream()
            .await
            .map_err(|e| std::io::Error::other(format!("Delta execute: {}", e)))?;

        let namespace = format!("delta_lake.{}", self.config.table_uri);
        let ingest_config = runtime_child_config();
        let mut chunk = SnapshotChunkId::first_in_range(0);
        let source_uri = format!("delta://{}", self.config.table_uri);
        let batch_rows = snapshot_batch_rows(self.config.batch_size_rows);

        while let Some(batch_result) = stream.next().await {
            let batch =
                batch_result.map_err(|e| std::io::Error::other(format!("Delta stream: {}", e)))?;
            if batch.num_rows() == 0 {
                continue;
            }
            for slice in slice_delta_batch(&batch, batch_rows) {
                let data = encode_delta_arrow_ipc(&slice)?;
                submit_snapshot_ipc(
                    sync_ctx.as_ref(),
                    &ingest_config,
                    namespace.clone(),
                    chunk,
                    source_uri.clone(),
                    data,
                    None,
                )?;
                chunk = chunk.next_seq();
            }
        }

        info!("Delta Lake: sync complete for {}", self.config.table_uri);
        Ok(())
    }

    fn execution_contract(&self) -> skippr_runtime_sdk::plugins::SourceExecutionContract {
        skippr_runtime_sdk::plugins::SourceExecutionContract::finite()
    }
}

#[cfg(test)]
mod tests {
    use super::slice_delta_batch;
    use deltalake::arrow::array::Int32Array;
    use deltalake::arrow::datatypes::{DataType, Field, Schema};
    use deltalake::arrow::record_batch::RecordBatch;
    use std::sync::Arc;

    #[test]
    fn delta_slices_honor_batch_row_ceiling() {
        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int32, true)]));
        let batch = RecordBatch::try_new(
            schema,
            vec![Arc::new(Int32Array::from((0..5).map(Some).collect::<Vec<_>>())) as _],
        )
        .unwrap();
        let slices = slice_delta_batch(&batch, 2);
        assert_eq!(slices.len(), 3);
        assert_eq!(slices[0].num_rows(), 2);
        assert_eq!(slices[2].num_rows(), 1);
    }
}
