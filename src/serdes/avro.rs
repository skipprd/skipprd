use std::io::Cursor;

use arrow::record_batch::RecordBatch;
use arrow_avro::reader::ReaderBuilder;
use arrow_avro::writer::AvroWriter;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct AvroError(String);

pub fn decode_avro(payload: &[u8]) -> Result<Vec<RecordBatch>, AvroError> {
    let reader = ReaderBuilder::new()
        .build(Cursor::new(payload.to_vec()))
        .map_err(|err| AvroError(err.to_string()))?;
    reader
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| AvroError(err.to_string()))
}

/// One Arrow batch as an Avro Object Container File. The Kafka sink and File-family
/// sources share this codec; each Kafka `format: avro` message is one OCF.
pub fn encode_avro(batch: &RecordBatch) -> Result<Vec<u8>, AvroError> {
    let schema = batch.schema().as_ref().clone();
    let mut writer =
        AvroWriter::new(Vec::new(), schema).map_err(|err| AvroError(err.to_string()))?;
    writer
        .write(batch)
        .map_err(|err| AvroError(err.to_string()))?;
    writer.finish().map_err(|err| AvroError(err.to_string()))?;
    Ok(writer.into_inner())
}

#[cfg(test)]
mod tests {
    use super::{decode_avro, encode_avro};
    use arrow::array::Int64Array;
    use arrow::datatypes::{DataType, Field, Schema};
    use arrow::record_batch::RecordBatch;
    use std::sync::Arc;

    #[test]
    fn truncated_avro_fails_closed() {
        let err = decode_avro(b"Obj\x01not-avro").unwrap_err();
        assert!(!err.to_string().is_empty());
    }

    #[test]
    fn ocf_roundtrip_one_row() {
        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, true)]));
        let batch =
            RecordBatch::try_new(schema, vec![Arc::new(Int64Array::from(vec![7i64]))]).unwrap();
        let bytes = encode_avro(&batch).unwrap();
        let out = decode_avro(&bytes).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].num_rows(), 1);
        let col = out[0]
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap();
        assert_eq!(col.value(0), 7);
    }
}
