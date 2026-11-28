use skippr_runtime_sdk::SkipprConfig;
use std::fs;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use flate2::read::GzDecoder;
use serde_derive::Deserialize;
use tar::Archive;
use zip::ZipArchive;

use crate::helpers::plugin_config::PluginConfigEntry;
use crate::helpers::snapshot_chunk::{snapshot_batch_rows, SnapshotChunkId};
use crate::serdes::input_format::InputFormat;
use crate::serdes::parquet::visit_parquet_path;
use skippr_runtime_sdk::helpers::configuration::runtime_child_config;
use skippr_runtime_sdk::plugins::DataSource;
use skippr_runtime_sdk::progress::OffsetKey;
use skippr_runtime_sdk::snapshot::ParquetSnapshotEmitter;
use skippr_runtime_sdk::source_compat::{
    partition_already_closed, source_payload_task, IngestBatch, SourcePayloadTask,
    SourceSyncContext,
};

const FILE_CHANNEL_CAPACITY: usize = 8;
const FILE_PENDING_BYTES_CEILING: usize = 512 * 1024 * 1024;

fn file_ingest_concurrency() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(1, 8)
}

fn file_source_namespace(source_dir: &str) -> String {
    Path::new(source_dir)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or(source_dir)
        .to_string()
}

fn collect_source_files(source: &Path) -> io::Result<Vec<PathBuf>> {
    if source.is_file() {
        return Ok(vec![source.to_path_buf()]);
    }
    if !source.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("file source path does not exist: {}", source.display()),
        ));
    }
    let mut out = Vec::new();
    let mut stack = vec![source.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.is_file() {
                out.push(path);
            }
        }
    }
    out.sort();
    Ok(out)
}

#[derive(Debug, Deserialize, SkipprConfig, Clone)]
pub struct DataSourceLocalFilePluginConfig {
    pub format: Option<String>,
    pub batch_size_seconds: Option<i64>,
    pub batch_size_bytes: Option<i64>,
    path: String,
}

impl TryFrom<PluginConfigEntry> for DataSourceLocalFilePluginConfig {
    type Error = String;

    fn try_from(plugin_config: PluginConfigEntry) -> Result<Self, Self::Error> {
        plugin_config.decode_for_plugin("File")
    }
}

pub struct DataSourceLocalFilePlugin {
    #[allow(dead_code)]
    temp_dir: String,
    config: DataSourceLocalFilePluginConfig,
}

fn chunk_offset_key(file_key: &OffsetKey, chunk: SnapshotChunkId) -> OffsetKey {
    OffsetKey::new(
        file_key.namespace.clone(),
        format!("{}:{}", file_key.partition, chunk.partition_token()),
    )
}

fn emit_file_chunk<F>(
    emit: &mut F,
    file_key: &OffsetKey,
    chunk: SnapshotChunkId,
    last: bool,
    data: Vec<u8>,
) -> io::Result<()>
where
    F: FnMut(IngestBatch) -> io::Result<()>,
{
    if data.is_empty() {
        return Ok(());
    }
    let bytes = data.len();
    emit(IngestBatch {
        offset_key: if last {
            file_key.clone()
        } else {
            chunk_offset_key(file_key, chunk)
        },
        data,
        bytes,
        offset_pos: None,
        source_uri: String::new(),
        namespace: None,
        cdc_rows: None,
    })
}

fn read_whole_payload<R, F>(mut reader: R, offset_key: &OffsetKey, emit: &mut F) -> io::Result<()>
where
    R: Read,
    F: FnMut(IngestBatch) -> io::Result<()>,
{
    let mut ingest_data = Vec::new();
    reader.read_to_end(&mut ingest_data)?;
    if ingest_data.is_empty() {
        return Ok(());
    }
    emit_file_chunk(
        emit,
        offset_key,
        SnapshotChunkId::first_in_range(0),
        true,
        ingest_data,
    )
}

fn read_line_chunks<R, F>(
    reader: R,
    offset_key: &OffsetKey,
    emit: &mut F,
    chunk_size: i64,
) -> io::Result<()>
where
    R: Read,
    F: FnMut(IngestBatch) -> io::Result<()>,
{
    let reader = BufReader::new(reader);
    let mut ingest_data = String::new();
    let mut batch_bytes = 0i64;
    let mut pending: Option<(SnapshotChunkId, Vec<u8>)> = None;
    let mut chunk = SnapshotChunkId::first_in_range(0);

    for line in reader.lines() {
        let line = line?;

        if batch_bytes > 0 {
            ingest_data.push('\n');
            batch_bytes += 1;
        }

        ingest_data.push_str(&line);
        batch_bytes += line.len() as i64;

        if batch_bytes >= chunk_size {
            let data = std::mem::take(&mut ingest_data).into_bytes();
            if let Some((id, prev)) = pending.take() {
                emit_file_chunk(emit, offset_key, id, false, prev)?;
            }
            pending = Some((chunk, data));
            chunk = chunk.next_seq();
            batch_bytes = 0;
        }
    }

    if !ingest_data.is_empty() {
        let data = ingest_data.into_bytes();
        if let Some((id, prev)) = pending.take() {
            emit_file_chunk(emit, offset_key, id, false, prev)?;
        }
        pending = Some((chunk, data));
    }
    if let Some((id, data)) = pending {
        emit_file_chunk(emit, offset_key, id, true, data)?;
    }
    Ok(())
}

fn process_parquet_path<F>(path: &Path, offset_key: &OffsetKey, emit: &mut F) -> io::Result<()>
where
    F: FnMut(IngestBatch) -> io::Result<()>,
{
    let ingest_config = runtime_child_config();
    let mut emitter =
        ParquetSnapshotEmitter::new(&ingest_config, offset_key.clone(), String::new(), None);
    visit_parquet_path(path, snapshot_batch_rows(None), |group, batch| {
        emitter
            .push(group, batch, emit)
            .map_err(|err| parquet::errors::ParquetError::General(err.to_string()))
    })
    .map_err(|err| io::Error::other(err.to_string()))?;
    emitter.finish(emit)
}

fn process_reader<R, F>(
    reader: R,
    offset_key: &OffsetKey,
    emit: &mut F,
    input_format: InputFormat,
    chunk_size: i64,
) -> io::Result<()>
where
    R: Read,
    F: FnMut(IngestBatch) -> io::Result<()>,
{
    if input_format == InputFormat::Parquet {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "parquet requires a seekable file; refusing archive or stream for {}",
                offset_key.partition
            ),
        ));
    }
    if input_format.requires_whole_payload() {
        read_whole_payload(reader, offset_key, emit)
    } else {
        read_line_chunks(reader, offset_key, emit, chunk_size)
    }
}

impl DataSourceLocalFilePlugin {
    pub fn with_runtime_config(config: DataSourceLocalFilePluginConfig, data_dir: &str) -> Self {
        let temp_dir = format!("{}/source", data_dir);
        let _ = fs::create_dir(&temp_dir);
        DataSourceLocalFilePlugin { temp_dir, config }
    }

    pub async fn run_sync(
        &mut self,
        ctx: Arc<dyn SourceSyncContext>,
    ) -> Result<(), std::io::Error> {
        let input_format = InputFormat::from_option(self.config.format.as_deref())
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
        let chunk_size = self.config.batch_size_bytes.unwrap_or(1_000_000);
        let source_dir = self.config.path.clone();
        let (tx, mut rx) = tokio::sync::mpsc::channel::<IngestBatch>(FILE_CHANNEL_CAPACITY);
        let closed_ctx = Arc::clone(&ctx);
        let producer = tokio::task::spawn_blocking(move || {
            produce_file_batches(
                &source_dir,
                input_format,
                chunk_size,
                closed_ctx.as_ref(),
                tx,
            )
        });

        let total_cpus = file_ingest_concurrency();
        let mut pending_tasks: Vec<SourcePayloadTask> = Vec::with_capacity(total_cpus);
        let mut pending_bytes: usize = 0;
        let mut accepted = Vec::new();

        while let Some(batch) = rx.recv().await {
            pending_bytes = pending_bytes.saturating_add(batch.bytes);
            pending_tasks.push(source_payload_task(vec![batch]));
            if pending_tasks.len() >= total_cpus || pending_bytes >= FILE_PENDING_BYTES_CEILING {
                let submission =
                    ctx.submit_payload_tasks_accepted(std::mem::take(&mut pending_tasks))?;
                accepted.push(submission);
                pending_bytes = 0;
            }
        }
        producer
            .await
            .map_err(|err| io::Error::other(err.to_string()))??;
        if !pending_tasks.is_empty() {
            accepted.push(ctx.submit_payload_tasks_accepted(pending_tasks)?);
        }
        if !accepted.is_empty() {
            ctx.wait_payload_acks(&accepted)?;
        }
        ctx.drain_payload_acks()?;
        Ok(())
    }
}

fn produce_file_batches(
    source_dir: &str,
    input_format: InputFormat,
    chunk_size: i64,
    ctx: &dyn SourceSyncContext,
    tx: tokio::sync::mpsc::Sender<IngestBatch>,
) -> io::Result<()> {
    let ingest_config = runtime_child_config();
    let mut emit = |batch: IngestBatch| {
        tx.blocking_send(batch)
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "file ingest channel closed"))
    };
    for path in collect_source_files(Path::new(source_dir))? {
        let offset_key = OffsetKey {
            namespace: file_source_namespace(source_dir),
            partition: path
                .to_str()
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("file source path is not UTF-8: {}", path.display()),
                    )
                })?
                .to_string(),
        };
        let closed_key = IngestBatch::runtime_roundtrip_offset_key(
            &ingest_config,
            offset_key.namespace.clone(),
            offset_key.partition.clone(),
        );

        if partition_already_closed(ctx, &closed_key)? {
            continue;
        }

        if input_format == InputFormat::Parquet {
            let path_string = path.to_string_lossy();
            let file_ext = path.extension().and_then(|ext| ext.to_str()).unwrap_or("");
            if path_string.ends_with(".tar.gz") || matches!(file_ext, "gz" | "tar" | "zip") {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "parquet in archives is not seekable; unpack {} first",
                        path.display()
                    ),
                ));
            }
            process_parquet_path(&path, &offset_key, &mut emit)?;
            continue;
        }

        let file = File::open(&path)?;
        let path_string = path.to_string_lossy().to_string();
        if path_string.ends_with(".tar.gz") {
            let decoder = GzDecoder::new(file);
            let mut archive = Archive::new(decoder);
            for entry in archive.entries()? {
                let entry = entry?;
                let name = entry.path()?.to_string_lossy().into_owned();
                let entry_key = OffsetKey::new(
                    offset_key.namespace.clone(),
                    format!("{}:{name}", offset_key.partition),
                );
                process_reader(entry, &entry_key, &mut emit, input_format, chunk_size)?;
            }
            continue;
        }

        let file_ext = path.extension().and_then(|ext| ext.to_str()).unwrap_or("");
        match file_ext {
            "gz" => {
                let decoder = GzDecoder::new(file);
                process_reader(decoder, &offset_key, &mut emit, input_format, chunk_size)?;
            }
            "tar" => {
                let mut archive = Archive::new(file);
                for entry in archive.entries()? {
                    let entry = entry?;
                    let name = entry.path()?.to_string_lossy().into_owned();
                    let entry_key = OffsetKey::new(
                        offset_key.namespace.clone(),
                        format!("{}:{name}", offset_key.partition),
                    );
                    process_reader(entry, &entry_key, &mut emit, input_format, chunk_size)?;
                }
            }
            "zip" => {
                let mut archive =
                    ZipArchive::new(file).map_err(|err| io::Error::other(err.to_string()))?;
                for idx in 0..archive.len() {
                    let file = archive
                        .by_index(idx)
                        .map_err(|err| io::Error::other(err.to_string()))?;
                    let name = file.name().to_string();
                    let entry_key = OffsetKey::new(
                        offset_key.namespace.clone(),
                        format!("{}:{name}", offset_key.partition),
                    );
                    process_reader(file, &entry_key, &mut emit, input_format, chunk_size)?;
                }
            }
            _ => {
                process_reader(file, &offset_key, &mut emit, input_format, chunk_size)?;
            }
        }
    }
    Ok(())
}

#[async_trait]
impl DataSource for DataSourceLocalFilePlugin {
    async fn sync(&mut self, ctx: Arc<dyn SourceSyncContext>) -> Result<(), std::io::Error> {
        self.run_sync(ctx).await
    }

    fn execution_contract(&self) -> skippr_runtime_sdk::plugins::SourceExecutionContract {
        skippr_runtime_sdk::plugins::SourceExecutionContract::finite()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        chunk_offset_key, collect_source_files, file_source_namespace, process_reader, InputFormat,
        SnapshotChunkId,
    };
    use arrow::array::{Int64Array, StringArray};
    use arrow::datatypes::{DataType, Field, Schema};
    use arrow::record_batch::RecordBatch;
    use parquet::arrow::arrow_writer::ArrowWriter;
    use skippr_runtime_sdk::helpers::configuration::Config;
    use skippr_runtime_sdk::progress::OffsetKey;
    use skippr_runtime_sdk::source_compat::IngestBatch;
    use std::fs;
    use std::fs::File;
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn namespace_is_the_directory_name_not_the_absolute_path() {
        assert_eq!(file_source_namespace("/tmp/hla-e2e/events"), "events");
        assert_eq!(file_source_namespace("/tmp/hla-e2e/events/"), "events");
        assert_eq!(file_source_namespace("events"), "events");
    }

    #[test]
    fn chunk_offset_key_keeps_file_namespace() {
        let file_key = OffsetKey::new("events", "/tmp/a.jsonl");
        let key = chunk_offset_key(&file_key, SnapshotChunkId::first_in_range(0));
        assert_eq!(key.namespace, "events");
        assert!(
            key.partition.starts_with("/tmp/a.jsonl:"),
            "{}",
            key.partition
        );
        let prod = include_str!("file.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production source");
        assert!(
            !prod.contains("OffsetKey::new(file_key.partition.clone(), chunk.partition_token())")
        );
    }

    #[test]
    fn collect_source_files_includes_jsonl_in_the_directory() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("skippr-file-source-{unique}"));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("batch1.jsonl");
        fs::write(&file, "{\"id\":\"evt-1\"}\n").unwrap();
        let nested = dir.join("nested");
        fs::create_dir_all(&nested).unwrap();
        let nested_file = nested.join("batch2.jsonl");
        fs::write(&nested_file, "{\"id\":\"evt-2\"}\n").unwrap();
        let found = collect_source_files(&dir).unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert!(found.iter().any(|path| path.ends_with("batch1.jsonl")));
        assert!(found.iter().any(|path| path.ends_with("batch2.jsonl")));
    }

    #[test]
    fn parquet_row_groups_are_arrow_ipc_chunks() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("skippr-file-parquet-{unique}"));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("people.parquet");
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("name", DataType::Utf8, false),
        ]));
        let first = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(Int64Array::from(vec![1, 2])),
                Arc::new(StringArray::from(vec!["a", "b"])),
            ],
        )
        .unwrap();
        let second = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(Int64Array::from(vec![3, 4])),
                Arc::new(StringArray::from(vec!["c", "d"])),
            ],
        )
        .unwrap();
        let file = File::create(&path).unwrap();
        let mut writer = ArrowWriter::try_new(file, schema, None).unwrap();
        writer.write(&first).unwrap();
        writer.flush().unwrap();
        writer.write(&second).unwrap();
        writer.close().unwrap();
        let offset_key = OffsetKey::new("people", path.to_str().unwrap());
        let mut batches = Vec::new();
        super::process_parquet_path(&path, &offset_key, &mut |batch| {
            batches.push(batch);
            Ok(())
        })
        .unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(batches.len(), 2);
        assert_ne!(batches[0].offset_key, batches[1].offset_key);
        assert_eq!(
            batches[1].offset_key,
            IngestBatch::runtime_roundtrip_offset_key(
                &Config::new(),
                offset_key.namespace.clone(),
                offset_key.partition.clone(),
            )
        );
        assert!(batches.iter().all(|batch| batch.namespace.is_none()));
        for batch in &batches {
            assert!(!batch.data.starts_with(b"PAR1"), "ingest wire is Arrow IPC");
            assert!(batch.offset_pos.is_none());
            assert!(batch.cdc_rows.is_none());
        }
    }

    #[test]
    fn parquet_streams_are_refused() {
        let offset_key = OffsetKey::new("people", "people.parquet");
        let err = process_reader(
            std::io::Cursor::new(b"PAR1"),
            &offset_key,
            &mut |_| Ok(()),
            InputFormat::Parquet,
            1_000_000,
        )
        .unwrap_err();
        assert!(err.to_string().contains("seekable"));
    }

    #[test]
    fn jsonl_byte_chunks_are_separate_submits_without_cdc_rows() {
        let offset_key = OffsetKey::new("events", "events.jsonl");
        let data = "{\"id\":1}\n{\"id\":2}\n{\"id\":3}\n";
        let mut batches = Vec::new();
        process_reader(
            std::io::Cursor::new(data),
            &offset_key,
            &mut |batch| {
                batches.push(batch);
                Ok(())
            },
            InputFormat::Json,
            10,
        )
        .unwrap();
        assert!(
            batches.len() >= 2,
            "byte chunks must split jsonl into more than one submit"
        );
        assert!(batches.iter().all(|batch| batch.cdc_rows.is_none()));
        let keys: Vec<&OffsetKey> = batches.iter().map(|batch| &batch.offset_key).collect();
        let unique = keys.iter().collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            unique.len(),
            keys.len(),
            "jsonl chunks must not share OffsetKey"
        );
        assert_eq!(batches.last().unwrap().offset_key, offset_key);
    }
}
