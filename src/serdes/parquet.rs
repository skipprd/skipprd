use std::fs::File;
use std::path::Path;
use std::sync::Arc;

use arrow::record_batch::RecordBatch;
use bytes::Bytes;
use parquet::arrow::arrow_reader::{
    ArrowReaderMetadata, ArrowReaderOptions, ParquetRecordBatchReaderBuilder,
};
use parquet::errors::ParquetError;
use parquet::file::reader::ChunkReader;

use crate::helpers::snapshot_chunk::SNAPSHOT_BATCH_ROWS;

pub const PARQUET_ARROW_ROWS: usize = 16_384;

/// Walk one Parquet file by row group, yielding Arrow batches of at most `max_rows`.
/// Callers must not `read_to_end` the file first.
pub fn visit_parquet_path<F, E>(path: &Path, max_rows: usize, mut visit: F) -> Result<(), E>
where
    F: FnMut(u32, RecordBatch) -> Result<(), E>,
    E: From<ParquetError>,
{
    let file = File::open(path).map_err(|err| ParquetError::General(err.to_string()))?;
    let metadata = ArrowReaderMetadata::load(&file, ArrowReaderOptions::new())?;
    visit_parquet_metadata(
        || {
            file.try_clone()
                .map_err(|err| ParquetError::General(err.to_string()))
        },
        &metadata,
        max_rows,
        &mut visit,
    )
}

/// Walk an in-memory Parquet payload by row group. Prefer [`visit_parquet_path`]
/// on a spool file so the compressed object is not kept in RAM.
pub fn visit_parquet_bytes<F, E>(bytes: Bytes, max_rows: usize, mut visit: F) -> Result<(), E>
where
    F: FnMut(u32, RecordBatch) -> Result<(), E>,
    E: From<ParquetError>,
{
    let metadata = ArrowReaderMetadata::load(&bytes, ArrowReaderOptions::new())?;
    visit_parquet_metadata(|| Ok(bytes.clone()), &metadata, max_rows, &mut visit)
}

fn visit_parquet_metadata<R, Open, F, E>(
    mut open: Open,
    metadata: &ArrowReaderMetadata,
    max_rows: usize,
    visit: &mut F,
) -> Result<(), E>
where
    R: ChunkReader + 'static,
    Open: FnMut() -> Result<R, ParquetError>,
    F: FnMut(u32, RecordBatch) -> Result<(), E>,
    E: From<ParquetError>,
{
    let max_rows = max_rows.max(1).min(SNAPSHOT_BATCH_ROWS);
    let num_row_groups = metadata.metadata().num_row_groups();
    for group in 0..num_row_groups {
        let reader = ParquetRecordBatchReaderBuilder::new_with_metadata(open()?, metadata.clone())
            .with_row_groups(vec![group])
            .with_batch_size(max_rows)
            .build()?;
        for batch in reader {
            let batch = batch.map_err(|err| ParquetError::General(err.to_string()))?;
            if batch.num_rows() == 0 {
                continue;
            }
            visit(group as u32, batch)?;
        }
    }
    Ok(())
}

pub fn decode_parquet(payload: &[u8]) -> Result<Vec<RecordBatch>, ParquetError> {
    let mut batches = Vec::new();
    visit_parquet_bytes(
        Bytes::copy_from_slice(payload),
        PARQUET_ARROW_ROWS,
        |_, batch| {
            batches.push(batch);
            Ok::<(), ParquetError>(())
        },
    )?;
    Ok(batches)
}

pub fn encode_parquet(batches: &[RecordBatch]) -> Result<Vec<u8>, ParquetError> {
    use parquet::arrow::arrow_writer::ArrowWriter;
    let schema = batches
        .first()
        .map(|batch| batch.schema())
        .unwrap_or_else(|| Arc::new(arrow::datatypes::Schema::empty()));
    let mut buf = Vec::new();
    let mut writer = ArrowWriter::try_new(&mut buf, schema, None)?;
    for batch in batches {
        writer.write(batch)?;
    }
    writer.close()?;
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::{Decimal128Array, Int64Array};
    use arrow::datatypes::{DataType, Field, Schema};
    use std::sync::Arc;

    #[test]
    fn round_trip_int64() {
        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, true)]));
        let batch =
            RecordBatch::try_new(schema, vec![Arc::new(Int64Array::from(vec![1i64, 2, 3]))])
                .unwrap();
        let bytes = encode_parquet(&[batch]).unwrap();
        let decoded = decode_parquet(&bytes).unwrap();
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].num_rows(), 3);
    }

    #[test]
    fn round_trip_decimal_15_2() {
        let arr = Decimal128Array::from(vec![Some(12345i128)])
            .with_precision_and_scale(15, 2)
            .unwrap();
        let schema = Arc::new(Schema::new(vec![Field::new(
            "price",
            DataType::Decimal128(15, 2),
            true,
        )]));
        let batch = RecordBatch::try_new(schema, vec![Arc::new(arr)]).unwrap();
        let bytes = encode_parquet(&[batch]).unwrap();
        let decoded = decode_parquet(&bytes).unwrap();
        let col = decoded[0]
            .column(0)
            .as_any()
            .downcast_ref::<Decimal128Array>()
            .unwrap();
        assert_eq!(col.value(0), 12345);
        assert_eq!(col.scale(), 2);
    }

    #[test]
    fn truncated_payload_fails() {
        let err = decode_parquet(b"PAR1not-a-file").unwrap_err();
        assert!(!err.to_string().is_empty());
    }

    #[test]
    fn visit_path_yields_one_batch_per_row_group() {
        use parquet::arrow::arrow_writer::ArrowWriter;
        use std::fs;
        use std::time::{SystemTime, UNIX_EPOCH};

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("skippr-parquet-visit-{unique}"));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("two.parquet");
        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, true)]));
        let first =
            RecordBatch::try_new(schema.clone(), vec![Arc::new(Int64Array::from(vec![1i64]))])
                .unwrap();
        let second =
            RecordBatch::try_new(schema.clone(), vec![Arc::new(Int64Array::from(vec![2i64]))])
                .unwrap();
        let file = File::create(&path).unwrap();
        let mut writer = ArrowWriter::try_new(file, schema, None).unwrap();
        writer.write(&first).unwrap();
        writer.flush().unwrap();
        writer.write(&second).unwrap();
        writer.close().unwrap();

        let mut seen = Vec::new();
        visit_parquet_path(&path, 16_384, |group, batch| {
            seen.push((group, batch.num_rows()));
            Ok::<(), ParquetError>(())
        })
        .unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(seen, vec![(0, 1), (1, 1)]);
    }
}
