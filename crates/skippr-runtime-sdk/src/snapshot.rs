use std::collections::BTreeMap;
use std::io;

use crate::source_compat::{
    partition_already_closed, submit_payload_batches_durable, SourceSyncContext,
};
use arrow::buffer::Buffer;
use arrow::ipc::reader::StreamDecoder;
use arrow::record_batch::RecordBatch;
use bytes::BytesMut;
use skippr_core::helpers::configuration::Config;
use skippr_core::helpers::offsets::OffsetKey;
use skippr_core::helpers::snapshot_chunk::{snapshot_row_windows, SnapshotChunkId};
use skippr_core::ingest_work::IngestBatch;
use skippr_core::plugins::cdc::WalRowMeta;
use skippr_core::runtime_plugins::sdk::encode_record_batches;

pub fn encode_arrow_ipc(batch: &RecordBatch) -> io::Result<Vec<u8>> {
    encode_record_batches(std::slice::from_ref(batch))
        .map_err(|err| io::Error::other(err.to_string()))
}

/// Build the opaque snapshot offset key. Table identity lives in `namespace`.
pub fn snapshot_offset_key(namespace: impl Into<String>, chunk: SnapshotChunkId) -> OffsetKey {
    OffsetKey::new(namespace, chunk.partition_token())
}

/// One durable snapshot submit: Arrow IPC payload + unique chunk OffsetKey.
/// Snapshot chunks never set `offset_pos`; Closed skip is the partition token.
pub fn snapshot_arrow_batch(
    config: &Config,
    namespace: String,
    chunk: SnapshotChunkId,
    source_uri: String,
    batch: &RecordBatch,
    cdc_rows: Option<Vec<WalRowMeta>>,
) -> io::Result<IngestBatch> {
    if batch.num_rows() == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "snapshot Arrow batch must contain rows",
        ));
    }
    if let Some(rows) = cdc_rows.as_ref() {
        if rows.len() != batch.num_rows() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "snapshot CDC sidecar has {} entries for {} Arrow rows",
                    rows.len(),
                    batch.num_rows()
                ),
            ));
        }
    }
    let data = encode_arrow_ipc(batch)?;
    ingest_from_ipc(config, namespace, chunk, source_uri, data, cdc_rows)
}

fn ingest_from_ipc(
    config: &Config,
    namespace: String,
    chunk: SnapshotChunkId,
    source_uri: String,
    data: Vec<u8>,
    cdc_rows: Option<Vec<WalRowMeta>>,
) -> io::Result<IngestBatch> {
    if data.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "snapshot Arrow IPC payload must contain bytes",
        ));
    }
    let bytes = data.len();
    let offset_key = snapshot_offset_key(namespace.clone(), chunk);
    Ok(IngestBatch::new(
        config,
        offset_key,
        data,
        bytes,
        source_uri,
        Some(namespace),
        cdc_rows,
    ))
}

pub fn replicate_snapshot_meta(meta: &WalRowMeta, rows: usize) -> Vec<WalRowMeta> {
    vec![meta.clone(); rows]
}

/// Encode skipprd Arrow and durably submit one snapshot chunk, skipping Closed partitions.
pub fn submit_snapshot_chunk(
    ctx: &dyn SourceSyncContext,
    config: &Config,
    namespace: String,
    chunk: SnapshotChunkId,
    source_uri: String,
    batch: &RecordBatch,
    cdc_rows: Option<Vec<WalRowMeta>>,
) -> io::Result<()> {
    let ingest = snapshot_arrow_batch(config, namespace, chunk, source_uri, batch, cdc_rows)?;
    submit_snapshot_ingest(ctx, config, ingest)
}

/// Durably submit pre-encoded Arrow IPC (foreign Arrow crates, already-sliced batches).
pub fn submit_snapshot_ipc(
    ctx: &dyn SourceSyncContext,
    config: &Config,
    namespace: String,
    chunk: SnapshotChunkId,
    source_uri: String,
    data: Vec<u8>,
    cdc_rows: Option<Vec<WalRowMeta>>,
) -> io::Result<()> {
    let ingest = ingest_from_ipc(config, namespace, chunk, source_uri, data, cdc_rows)?;
    submit_snapshot_ingest(ctx, config, ingest)
}

fn submit_snapshot_ingest(
    ctx: &dyn SourceSyncContext,
    config: &Config,
    ingest: IngestBatch,
) -> io::Result<()> {
    let key = IngestBatch::runtime_roundtrip_offset_key(
        config,
        ingest.offset_key.namespace.clone(),
        ingest.offset_key.partition.clone(),
    );
    if partition_already_closed(ctx, &key)? {
        return Ok(());
    }
    submit_payload_batches_durable(ctx, vec![ingest]).map(|_| ())
}

/// Stream Parquet row-group Arrow batches as snapshot ingest chunks.
/// At most one `RecordBatch` is held pending so the last chunk can keep `file_key`
/// (list-time Closed skip still matches the object/file identity).
pub struct ParquetSnapshotEmitter<'a> {
    config: &'a Config,
    file_key: OffsetKey,
    source_uri: String,
    batch_namespace: Option<String>,
    pending: Option<(SnapshotChunkId, RecordBatch)>,
    seq_by_group: BTreeMap<u32, u32>,
}

impl<'a> ParquetSnapshotEmitter<'a> {
    pub fn new(
        config: &'a Config,
        file_key: OffsetKey,
        source_uri: String,
        batch_namespace: Option<String>,
    ) -> Self {
        Self {
            config,
            file_key,
            source_uri,
            batch_namespace,
            pending: None,
            seq_by_group: BTreeMap::new(),
        }
    }

    pub fn push<F>(&mut self, group: u32, batch: RecordBatch, emit: &mut F) -> io::Result<()>
    where
        F: FnMut(IngestBatch) -> io::Result<()>,
    {
        let seq = self.seq_by_group.entry(group).or_insert(0);
        let chunk = SnapshotChunkId::new(group, *seq);
        *seq = seq.saturating_add(1);
        if let Some((id, prev)) = self.pending.take() {
            emit(self.encode_chunk(id, &prev, false)?)?;
        }
        self.pending = Some((chunk, batch));
        Ok(())
    }

    pub fn finish<F>(mut self, emit: &mut F) -> io::Result<()>
    where
        F: FnMut(IngestBatch) -> io::Result<()>,
    {
        if let Some((id, batch)) = self.pending.take() {
            emit(self.encode_chunk(id, &batch, true)?)?;
        }
        Ok(())
    }

    fn encode_chunk(
        &self,
        id: SnapshotChunkId,
        batch: &RecordBatch,
        last: bool,
    ) -> io::Result<IngestBatch> {
        if batch.num_rows() == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "snapshot Arrow batch must contain rows",
            ));
        }
        let data = encode_arrow_ipc(batch)?;
        if data.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "snapshot Arrow IPC payload must contain bytes",
            ));
        }
        let bytes = data.len();
        let offset_key = if last {
            IngestBatch::runtime_roundtrip_offset_key(
                self.config,
                self.file_key.namespace.clone(),
                self.file_key.partition.clone(),
            )
        } else {
            OffsetKey::new(
                self.file_key.namespace.clone(),
                format!("{}:{}", self.file_key.partition, id.partition_token()),
            )
        };
        Ok(IngestBatch::new(
            self.config,
            offset_key,
            data,
            bytes,
            self.source_uri.clone(),
            self.batch_namespace.clone(),
            None,
        ))
    }
}

/// Split a RecordBatch into slices of at most `max_rows` (at least 1).
pub fn slice_record_batch(batch: &RecordBatch, max_rows: usize) -> Vec<RecordBatch> {
    snapshot_row_windows(batch.num_rows(), max_rows)
        .map(|(offset, len)| batch.slice(offset, len))
        .collect()
}

/// Incremental Arrow IPC stream decoder for HTTP/object-store byte chunks.
pub struct ArrowIpcDecoder {
    inner: StreamDecoder,
    leftover: BytesMut,
    got_batch: bool,
}

impl Default for ArrowIpcDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl ArrowIpcDecoder {
    pub fn new() -> Self {
        Self {
            inner: StreamDecoder::new(),
            leftover: BytesMut::new(),
            got_batch: false,
        }
    }

    pub fn push(&mut self, bytes: &[u8]) -> io::Result<Vec<RecordBatch>> {
        if bytes.is_empty() && self.leftover.is_empty() {
            return Ok(Vec::new());
        }
        self.leftover.extend_from_slice(bytes);
        let mut buf = Buffer::from(self.leftover.split().freeze());
        let mut out = Vec::new();
        while !buf.is_empty() {
            let before = buf.len();
            match self.inner.decode(&mut buf) {
                Ok(Some(batch)) => {
                    if batch.num_rows() > 0 {
                        self.got_batch = true;
                        out.push(batch);
                    }
                }
                Ok(None) => {
                    if buf.len() == before {
                        self.leftover.extend_from_slice(buf.as_slice());
                        break;
                    }
                }
                Err(err) => {
                    if self.got_batch {
                        self.leftover.extend_from_slice(buf.as_slice());
                        break;
                    }
                    return Err(io::Error::other(err.to_string()));
                }
            }
        }
        Ok(out)
    }

    pub fn finish(&mut self) -> io::Result<()> {
        if !self.leftover.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "trailing Arrow IPC bytes after stream end ({})",
                    self.leftover.len()
                ),
            ));
        }
        self.inner
            .finish()
            .map_err(|err| io::Error::other(err.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::Int32Array;
    use arrow::datatypes::{DataType, Field, Schema};
    use skippr_core::plugins::cdc::{MutationKind, WalRowMeta};
    use std::sync::Arc;

    fn batch(rows: i32) -> RecordBatch {
        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int32, true)]));
        RecordBatch::try_new(
            schema,
            vec![Arc::new(Int32Array::from(
                (0..rows).map(Some).collect::<Vec<_>>(),
            ))],
        )
        .unwrap()
    }

    #[test]
    fn distinct_chunks_distinct_partitions() {
        let a = snapshot_offset_key("postgres.orders", SnapshotChunkId::new(0, 0));
        let b = snapshot_offset_key("postgres.orders", SnapshotChunkId::new(0, 1));
        assert_eq!(a.namespace, b.namespace);
        assert_ne!(a.partition, b.partition);
    }

    #[test]
    fn sidecar_length_must_match_rows() {
        let cfg = Config::new();
        let meta = WalRowMeta::new(MutationKind::Snapshot, vec![1], vec![1]);
        let err = snapshot_arrow_batch(
            &cfg,
            "postgres.orders".into(),
            SnapshotChunkId::new(0, 0),
            "postgres://orders".into(),
            &batch(2),
            Some(vec![meta]),
        )
        .unwrap_err();
        assert!(err.to_string().contains("sidecar"));
    }

    #[test]
    fn parquet_emitter_last_chunk_keeps_file_key() {
        let cfg = Config::new();
        let file_key = OffsetKey::new("people", "/tmp/people.parquet");
        let mut emitter = ParquetSnapshotEmitter::new(
            &cfg,
            file_key.clone(),
            "file://people.parquet".into(),
            None,
        );
        let mut out = Vec::new();
        let mut emit = |ingest: IngestBatch| {
            out.push(ingest);
            Ok(())
        };
        emitter.push(0, batch(1), &mut emit).unwrap();
        emitter.push(0, batch(1), &mut emit).unwrap();
        emitter.push(1, batch(1), &mut emit).unwrap();
        emitter.finish(&mut emit).unwrap();
        assert_eq!(out.len(), 3);
        assert_ne!(out[0].offset_key, out[1].offset_key);
        assert_ne!(out[1].offset_key, out[2].offset_key);
        assert_eq!(
            out[2].offset_key,
            IngestBatch::runtime_roundtrip_offset_key(
                &cfg,
                file_key.namespace.clone(),
                file_key.partition.clone(),
            )
        );
        assert!(out.iter().all(|b| b.namespace.is_none()));
        assert_eq!(out[0].offset_key.namespace, "people");
        assert!(out[0].offset_key.partition.contains("c0_0"));
        assert!(out.iter().all(|batch| !batch.data.starts_with(b"PAR1")));
        assert!(out.iter().all(|batch| batch.offset_pos.is_none()));
    }

    #[test]
    fn parquet_emitter_forwards_batch_namespace() {
        let cfg = Config::new();
        let file_key = OffsetKey::new("sftp.people.parquet", "/data/people.parquet");
        let mut emitter = ParquetSnapshotEmitter::new(
            &cfg,
            file_key,
            "sftp://example.test/data/people.parquet".into(),
            Some("sftp.people.parquet".into()),
        );
        let mut out = Vec::new();
        let mut emit = |ingest: IngestBatch| {
            out.push(ingest);
            Ok(())
        };
        emitter.push(0, batch(1), &mut emit).unwrap();
        emitter.finish(&mut emit).unwrap();
        assert_eq!(out.len(), 1);
        assert!(out
            .iter()
            .all(|b| b.namespace.as_deref() == Some("sftp_people_parquet")));
    }

    #[test]
    fn ipc_decoder_rejects_trailing_garbage() {
        let encoded = encode_arrow_ipc(&batch(1)).unwrap();
        let mut decoder = ArrowIpcDecoder::new();
        decoder.push(&encoded).unwrap();
        decoder.push(b"not-ipc").unwrap();
        let err = decoder.finish().unwrap_err();
        assert!(err.to_string().contains("trailing"));
    }

    #[test]
    fn empty_batch_is_rejected() {
        let cfg = Config::new();
        let err = snapshot_arrow_batch(
            &cfg,
            "postgres.orders".into(),
            SnapshotChunkId::new(0, 0),
            "postgres://orders".into(),
            &batch(0),
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("must contain rows"));
    }

    #[test]
    fn snapshot_batch_does_not_set_offset_pos() {
        let ingest = snapshot_arrow_batch(
            &Config::new(),
            "postgres.orders".into(),
            SnapshotChunkId::new(0, 0),
            "postgres://orders".into(),
            &batch(1),
            None,
        )
        .unwrap();
        assert!(ingest.offset_pos.is_none());
    }

    #[test]
    fn snapshot_ipc_does_not_set_offset_pos() {
        let data = encode_arrow_ipc(&batch(1)).unwrap();
        let ingest = ingest_from_ipc(
            &Config::new(),
            "delta.orders".into(),
            SnapshotChunkId::new(1, 2),
            "delta://orders".into(),
            data,
            None,
        )
        .unwrap();
        assert!(ingest.offset_pos.is_none());
        assert_eq!(
            ingest.offset_key.partition,
            SnapshotChunkId::new(1, 2).partition_token()
        );
    }

    #[test]
    fn ipc_decoder_reassembles_split_buffers() {
        let encoded = encode_arrow_ipc(&batch(3)).unwrap();
        let mut decoder = ArrowIpcDecoder::new();
        let mut got = Vec::new();
        for byte in encoded.chunks(5) {
            got.extend(decoder.push(byte).unwrap());
        }
        decoder.finish().unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].num_rows(), 3);
    }

    #[test]
    fn slice_record_batch_caps_rows() {
        let slices = slice_record_batch(&batch(5), 2);
        assert_eq!(slices.len(), 3);
        assert_eq!(slices[0].num_rows(), 2);
        assert_eq!(slices[1].num_rows(), 2);
        assert_eq!(slices[2].num_rows(), 1);
    }
}
