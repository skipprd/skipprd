use skippr_runtime_sdk::SkipprConfig;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::io::{copy, Read as IoRead};
use std::net::TcpStream;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

static SFTP_SPOOL_SEQ: AtomicU64 = AtomicU64::new(0);

use async_trait::async_trait;
use serde_derive::Deserialize;
use ssh2::Session;
use tracing::info;

use crate::helpers::plugin_config::PluginConfigEntry;
use skippr_runtime_sdk::helpers::configuration::runtime_child_config;
use skippr_runtime_sdk::helpers::snapshot_chunk::snapshot_batch_rows;
use skippr_runtime_sdk::plugins::DataSource;
use skippr_runtime_sdk::progress::OffsetKey;
use skippr_runtime_sdk::serdes::input_format::InputFormat;
use skippr_runtime_sdk::snapshot::ParquetSnapshotEmitter;
use skippr_runtime_sdk::source_compat::{submit_payload_batches, IngestBatch, SourceSyncContext};

#[derive(Debug, Deserialize, SkipprConfig, Clone)]
pub struct DataSourceSftpPluginConfig {
    pub host: String,
    pub port: Option<u16>,
    pub username: String,
    #[skippr(secret)]
    pub password: Option<String>,
    #[skippr(secret_path)]
    pub private_key_path: Option<String>,
    pub remote_path: String,
    pub format: Option<String>,
    pub batch_size_bytes: Option<i64>,
    pub batch_size_seconds: Option<i64>,
}

impl TryFrom<PluginConfigEntry> for DataSourceSftpPluginConfig {
    type Error = String;

    fn try_from(plugin_config: PluginConfigEntry) -> Result<Self, Self::Error> {
        plugin_config.decode_for_plugin("Sftp")
    }
}

pub struct DataSourceSftpPlugin {
    config: DataSourceSftpPluginConfig,
}

impl DataSourceSftpPlugin {
    pub fn with_runtime_config(config: DataSourceSftpPluginConfig) -> Self {
        Self { config }
    }

    fn file_ingest_batches(
        host: &str,
        file_path: &str,
        contents: Vec<u8>,
        format: InputFormat,
    ) -> Result<Vec<IngestBatch>, std::io::Error> {
        let mut out = Vec::new();
        Self::emit_file_batches(host, file_path, contents, format, &mut |batch| {
            out.push(batch);
            Ok(())
        })?;
        Ok(out)
    }

    fn emit_file_batches<F>(
        host: &str,
        file_path: &str,
        contents: Vec<u8>,
        _format: InputFormat,
        emit: &mut F,
    ) -> Result<(), std::io::Error>
    where
        F: FnMut(IngestBatch) -> Result<(), std::io::Error>,
    {
        if contents.is_empty() {
            return Ok(());
        }
        let filename = std::path::Path::new(file_path)
            .file_name()
            .map(|f| f.to_string_lossy().to_string())
            .unwrap_or_else(|| "file".to_string());
        let namespace = format!("sftp.{filename}");
        let source_uri = format!("sftp://{host}{file_path}");
        let file_key = OffsetKey {
            namespace: namespace.clone(),
            partition: file_path.to_string(),
        };
        let bytes = contents.len();
        emit(IngestBatch {
            offset_key: file_key,
            data: contents,
            bytes,
            offset_pos: None,
            source_uri,
            namespace: Some(namespace),
            cdc_rows: None,
        })
    }

    fn parquet_spool_path(filename: &str) -> std::path::PathBuf {
        let seq = SFTP_SPOOL_SEQ.fetch_add(1, Ordering::Relaxed);
        let mut hasher = DefaultHasher::new();
        filename.hash(&mut hasher);
        std::env::temp_dir().join(format!(
            "skippr-sftp-parquet-{}-{:x}-{}",
            std::process::id(),
            hasher.finish(),
            seq
        ))
    }

    fn emit_parquet_spool<F>(
        spool: &Path,
        file_key: OffsetKey,
        source_uri: String,
        emit: &mut F,
    ) -> Result<(), std::io::Error>
    where
        F: FnMut(IngestBatch) -> Result<(), std::io::Error>,
    {
        let ingest_config = runtime_child_config();
        let result = (|| {
            let batch_namespace = Some(file_key.namespace.clone());
            let mut emitter =
                ParquetSnapshotEmitter::new(&ingest_config, file_key, source_uri, batch_namespace);
            skippr_runtime_sdk::serdes::parquet::visit_parquet_path(
                spool,
                snapshot_batch_rows(None),
                |group, batch| {
                    emitter
                        .push(group, batch, emit)
                        .map_err(|err| parquet::errors::ParquetError::General(err.to_string()))
                },
            )
            .map_err(|err| std::io::Error::other(err.to_string()))?;
            emitter.finish(emit)
        })();
        let _ = std::fs::remove_file(spool);
        result
    }

    fn connect(&self) -> Result<Session, std::io::Error> {
        let port = self.config.port.unwrap_or(22);
        let tcp = TcpStream::connect(format!("{}:{}", self.config.host, port))?;
        let mut sess = Session::new().map_err(|e| std::io::Error::other(e.to_string()))?;
        sess.set_tcp_stream(tcp);
        sess.handshake()
            .map_err(|e| std::io::Error::other(e.to_string()))?;

        if let Some(ref key_path) = self.config.private_key_path {
            sess.userauth_pubkey_file(
                &self.config.username,
                None,
                std::path::Path::new(key_path),
                None,
            )
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        } else if let Some(ref password) = self.config.password {
            sess.userauth_password(&self.config.username, password)
                .map_err(|e| std::io::Error::other(e.to_string()))?;
        }

        Ok(sess)
    }
}

#[async_trait]
impl DataSource for DataSourceSftpPlugin {
    async fn sync(&mut self, ctx: Arc<dyn SourceSyncContext>) -> Result<(), std::io::Error> {
        let sess = self.connect()?;
        let sftp = sess
            .sftp()
            .map_err(|e| std::io::Error::other(e.to_string()))?;

        let remote_path = std::path::Path::new(&self.config.remote_path);
        let entries: Vec<String> = if self.config.remote_path.contains('*') {
            let parent = remote_path.parent().unwrap_or(std::path::Path::new("/"));
            let pattern = remote_path
                .file_name()
                .map(|f| f.to_string_lossy().to_string())
                .unwrap_or_default();
            let dir_entries = sftp
                .readdir(parent)
                .map_err(|e| std::io::Error::other(e.to_string()))?;
            dir_entries
                .into_iter()
                .filter(|(path, _)| {
                    let name = path
                        .file_name()
                        .map(|f| f.to_string_lossy().to_string())
                        .unwrap_or_default();
                    glob::Pattern::new(&pattern)
                        .map(|p| p.matches(&name))
                        .unwrap_or(false)
                })
                .map(|(path, _)| path.to_string_lossy().to_string())
                .collect()
        } else {
            vec![self.config.remote_path.clone()]
        };

        info!("SFTP: found {} file(s) to download", entries.len());

        for file_path in entries {
            let mut remote_file = sftp
                .open(std::path::Path::new(&file_path))
                .map_err(|e| std::io::Error::other(e.to_string()))?;
            let format = InputFormat::from_option(self.config.format.as_deref())
                .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidInput, err))?;
            let mut emit = |batch| submit_payload_batches(ctx.as_ref(), vec![batch]).map(|_| ());
            if format == InputFormat::Parquet {
                let filename = std::path::Path::new(&file_path)
                    .file_name()
                    .map(|f| f.to_string_lossy().to_string())
                    .unwrap_or_else(|| "file".to_string());
                let spool = Self::parquet_spool_path(&filename);
                let copied = (|| {
                    let mut file = std::fs::File::create(&spool)?;
                    copy(&mut remote_file, &mut file)?;
                    drop(file);
                    Ok::<(), std::io::Error>(())
                })();
                if copied.is_err() {
                    let _ = std::fs::remove_file(&spool);
                }
                copied?;
                let namespace = format!("sftp.{filename}");
                let source_uri = format!("sftp://{}{file_path}", self.config.host);
                let file_key = OffsetKey {
                    namespace,
                    partition: file_path,
                };
                Self::emit_parquet_spool(&spool, file_key, source_uri, &mut emit)?;
            } else {
                let mut contents = Vec::new();
                remote_file
                    .read_to_end(&mut contents)
                    .map_err(|e| std::io::Error::other(e.to_string()))?;
                DataSourceSftpPlugin::emit_file_batches(
                    &self.config.host,
                    &file_path,
                    contents,
                    format,
                    &mut emit,
                )?;
            }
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

    #[test]
    fn one_file_is_one_submit_without_cdc_rows() {
        let batches = DataSourceSftpPlugin::file_ingest_batches(
            "example.test",
            "/data/orders.jsonl",
            b"{\"id\":1}\n".to_vec(),
            InputFormat::Json,
        )
        .unwrap();
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].offset_key.partition, "/data/orders.jsonl");
        assert!(batches[0].cdc_rows.is_none());
    }

    #[test]
    fn parquet_files_emit_arrow_ipc_per_row_group() {
        use arrow::array::Int64Array;
        use arrow::datatypes::{DataType, Field, Schema};
        use arrow::record_batch::RecordBatch;
        use parquet::arrow::arrow_writer::ArrowWriter;
        use std::sync::Arc;

        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, true)]));
        let first =
            RecordBatch::try_new(schema.clone(), vec![Arc::new(Int64Array::from(vec![1i64]))])
                .unwrap();
        let second =
            RecordBatch::try_new(schema.clone(), vec![Arc::new(Int64Array::from(vec![2i64]))])
                .unwrap();
        let mut buf = Vec::new();
        let mut writer = ArrowWriter::try_new(&mut buf, schema, None).unwrap();
        writer.write(&first).unwrap();
        writer.flush().unwrap();
        writer.write(&second).unwrap();
        writer.close().unwrap();
        let file_key = OffsetKey {
            namespace: "sftp.people.parquet".into(),
            partition: "/data/people.parquet".into(),
        };
        let spool = DataSourceSftpPlugin::parquet_spool_path("/data/people.parquet");
        std::fs::write(&spool, &buf).unwrap();
        let mut batches = Vec::new();
        DataSourceSftpPlugin::emit_parquet_spool(
            &spool,
            file_key.clone(),
            "sftp://example.test/data/people.parquet".into(),
            &mut |batch| {
                batches.push(batch);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(batches.len(), 2);
        assert_ne!(batches[0].offset_key, batches[1].offset_key);
        assert_eq!(
            batches[1].offset_key,
            IngestBatch::runtime_roundtrip_offset_key(
                &skippr_runtime_sdk::helpers::configuration::Config::new(),
                file_key.namespace.clone(),
                file_key.partition.clone(),
            )
        );
        assert!(batches.iter().all(|batch| !batch.data.starts_with(b"PAR1")));
        assert!(batches
            .iter()
            .all(|batch| batch.namespace.as_deref() == Some("sftp_people_parquet")));
    }

    #[test]
    fn parquet_spool_paths_do_not_collide_on_slash_underscore() {
        let a = DataSourceSftpPlugin::parquet_spool_path("a/b_c");
        let b = DataSourceSftpPlugin::parquet_spool_path("a_b/c");
        assert_ne!(a, b);
        let prod = include_str!("sftp.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production source");
        assert!(!prod.contains("filename.replace('/', \"_\")"));
        assert!(!prod.contains("std::fs::write(&spool, &contents)"));
    }

    #[test]
    fn empty_file_is_not_submitted() {
        assert!(DataSourceSftpPlugin::file_ingest_batches(
            "h",
            "/empty",
            Vec::new(),
            InputFormat::Json
        )
        .unwrap()
        .is_empty());
    }
}
