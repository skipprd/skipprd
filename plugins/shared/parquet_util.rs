use std::collections::HashSet;
use std::io;
use std::sync::Arc;

use arrow::array::RecordBatch;
use arrow::compute::cast;
use arrow::datatypes::{DataType, Field, Schema, TimeUnit};
use bytes::Bytes;
use datafusion::physical_plan::SendableRecordBatchStream;
use futures::StreamExt;
use parquet::arrow::ArrowWriter;
use parquet::file::metadata::ParquetMetaData;

pub struct ParquetBytes {
    pub bytes: Bytes,
    pub size_bytes: u64,
    pub num_rows: u64,
    pub meta_data: ParquetMetaData,
}

pub fn coerce_timestamp_dates_to_date32(
    batch: RecordBatch,
    date_field_names: &HashSet<String>,
) -> Result<RecordBatch, io::Error> {
    if date_field_names.is_empty() {
        return Ok(batch);
    }

    let schema = batch.schema();
    let mut new_columns = batch.columns().to_vec();
    let mut new_fields: Vec<Arc<Field>> = schema.fields().iter().cloned().collect();
    let mut changed = false;

    for (idx, field) in schema.fields().iter().enumerate() {
        if !date_field_names.contains(field.name()) {
            continue;
        }
        if field.data_type() == &DataType::Timestamp(TimeUnit::Millisecond, None) {
            let casted = cast(new_columns[idx].as_ref(), &DataType::Date32)
                .map_err(|err| io::Error::other(err.to_string()))?;
            new_columns[idx] = casted;
            new_fields[idx] = Arc::new(
                Field::new(field.name(), DataType::Date32, field.is_nullable())
                    .with_metadata(field.metadata().clone()),
            );
            changed = true;
        }
    }

    if !changed {
        return Ok(batch);
    }

    RecordBatch::try_new(Arc::new(Schema::new(new_fields)), new_columns)
        .map_err(|err| io::Error::other(err.to_string()))
}

/// Iceberg timestamp is microseconds. skipprd Arrow is millisecond.
pub fn coerce_timestamps_to_microseconds(batch: RecordBatch) -> Result<RecordBatch, io::Error> {
    let schema = batch.schema();
    let mut new_columns = batch.columns().to_vec();
    let mut new_fields: Vec<Arc<Field>> = schema.fields().iter().cloned().collect();
    let mut changed = false;
    for (idx, field) in schema.fields().iter().enumerate() {
        if field.data_type() != &DataType::Timestamp(TimeUnit::Millisecond, None) {
            continue;
        }
        let target = DataType::Timestamp(TimeUnit::Microsecond, None);
        let casted = cast(new_columns[idx].as_ref(), &target)
            .map_err(|err| io::Error::other(err.to_string()))?;
        new_columns[idx] = casted;
        new_fields[idx] = Arc::new(
            Field::new(field.name(), target, field.is_nullable())
                .with_metadata(field.metadata().clone()),
        );
        changed = true;
    }
    if !changed {
        return Ok(batch);
    }
    RecordBatch::try_new(Arc::new(Schema::new(new_fields)), new_columns)
        .map_err(|err| io::Error::other(err.to_string()))
}

async fn serialize_to_parquet_inner(
    mut batches: SendableRecordBatchStream,
    date_field_names: Option<&HashSet<String>>,
    iceberg_timestamps: bool,
    configured_order_fields: &[String],
) -> Result<ParquetBytes, io::Error> {
    let first_batch = match batches.next().await {
        Some(batch) => batch.map_err(|err| io::Error::other(err.to_string()))?,
        None => return Err(io::Error::other("No rows to write to parquet")),
    };
    let first_batch = match date_field_names {
        Some(names) => coerce_timestamp_dates_to_date32(first_batch, names)?,
        None => first_batch,
    };
    let first_batch = if iceberg_timestamps {
        coerce_timestamps_to_microseconds(first_batch)?
    } else {
        first_batch
    };
    let schema = first_batch.schema();
    let order_fields =
        skippr_runtime_sdk::converters::parquet_ordering::resolve_effective_order_from_fields(
            &schema,
            configured_order_fields,
        );
    let props = skippr_runtime_sdk::converters::parquet_ordering::build_writer_properties(
        &schema,
        &order_fields,
        skippr_runtime_sdk::converters::parquet_ordering::default_streaming_row_group_size(),
    );
    let mut bytes = Vec::new();
    let mut writer = ArrowWriter::try_new(&mut bytes, schema, Some(props))?;
    let first_batch =
        skippr_runtime_sdk::converters::parquet_ordering::sort_batch(&first_batch, &order_fields)?;
    writer.write(&first_batch)?;

    while let Some(batch) = batches.next().await {
        let batch = batch.map_err(|err| io::Error::other(err.to_string()))?;
        let batch = match date_field_names {
            Some(names) => coerce_timestamp_dates_to_date32(batch, names)?,
            None => batch,
        };
        let batch = if iceberg_timestamps {
            coerce_timestamps_to_microseconds(batch)?
        } else {
            batch
        };
        let batch =
            skippr_runtime_sdk::converters::parquet_ordering::sort_batch(&batch, &order_fields)?;
        writer.write(&batch)?;
    }

    let writer_meta = writer.close()?;
    let num_rows = writer_meta.file_metadata().num_rows() as u64;
    if num_rows == 0 {
        return Err(io::Error::other("No rows to write to parquet"));
    }

    Ok(ParquetBytes {
        size_bytes: bytes.len() as u64,
        bytes: Bytes::from(bytes),
        num_rows,
        meta_data: writer_meta,
    })
}

pub async fn serialize_to_parquet(
    batches: SendableRecordBatchStream,
    configured_order_fields: &[String],
) -> Result<ParquetBytes, io::Error> {
    serialize_to_parquet_inner(batches, None, false, configured_order_fields).await
}

pub async fn serialize_to_parquet_with_date32(
    batches: SendableRecordBatchStream,
    date_field_names: &HashSet<String>,
    configured_order_fields: &[String],
) -> Result<ParquetBytes, io::Error> {
    serialize_to_parquet_inner(
        batches,
        Some(date_field_names),
        false,
        configured_order_fields,
    )
    .await
}

pub async fn serialize_to_parquet_for_iceberg(
    batches: SendableRecordBatchStream,
    date_field_names: &HashSet<String>,
    configured_order_fields: &[String],
) -> Result<ParquetBytes, io::Error> {
    serialize_to_parquet_inner(
        batches,
        Some(date_field_names),
        true,
        configured_order_fields,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::{Date32Array, Int64Array, TimestampMillisecondArray};
    use parquet::arrow::PARQUET_FIELD_ID_META_KEY;
    use std::collections::HashMap;
    #[test]
    fn coerce_timestamp_date_column_to_date32() {
        let days = 19_872i32; // 2024-06-15
        let millis = i64::from(days) * 86_400_000;
        let schema = Arc::new(Schema::new(vec![Field::new(
            "date",
            DataType::Timestamp(TimeUnit::Millisecond, None),
            false,
        )]));
        let batch = RecordBatch::try_new(
            schema,
            vec![Arc::new(TimestampMillisecondArray::from(vec![millis]))],
        )
        .unwrap();

        let mut names = HashSet::new();
        names.insert("date".to_string());
        let coerced = coerce_timestamp_dates_to_date32(batch, &names).unwrap();
        assert_eq!(coerced.schema().field(0).data_type(), &DataType::Date32);
        let dates = coerced
            .column(0)
            .as_any()
            .downcast_ref::<Date32Array>()
            .unwrap();
        assert_eq!(dates.value(0), days);
    }

    #[test]
    fn coerce_timestamps_ms_to_us() {
        let schema = Arc::new(Schema::new(vec![Field::new(
            "ts",
            DataType::Timestamp(TimeUnit::Millisecond, None),
            false,
        )]));
        let batch = RecordBatch::try_new(
            schema,
            vec![Arc::new(TimestampMillisecondArray::from(vec![
                1_700_000_000_000i64,
            ]))],
        )
        .unwrap();
        let coerced = coerce_timestamps_to_microseconds(batch).unwrap();
        assert_eq!(
            coerced.schema().field(0).data_type(),
            &DataType::Timestamp(TimeUnit::Microsecond, None)
        );
    }

    #[test]
    fn coerce_skips_non_date_columns() {
        let schema = Arc::new(Schema::new(vec![Field::new(
            "count",
            DataType::Int64,
            false,
        )]));
        let batch = RecordBatch::try_new(schema.clone(), vec![Arc::new(Int64Array::from(vec![1]))])
            .unwrap();
        let names = HashSet::new();
        let coerced = coerce_timestamp_dates_to_date32(batch.clone(), &names).unwrap();
        assert_eq!(coerced.schema(), batch.schema());
    }

    #[test]
    fn coerce_timestamp_date_preserves_field_metadata() {
        let schema = Arc::new(Schema::new(vec![Field::new(
            "date",
            DataType::Timestamp(TimeUnit::Millisecond, None),
            false,
        )
        .with_metadata(HashMap::from([(
            PARQUET_FIELD_ID_META_KEY.to_string(),
            "10".to_string(),
        )]))]));
        let batch = RecordBatch::try_new(
            schema,
            vec![Arc::new(TimestampMillisecondArray::from(vec![0]))],
        )
        .unwrap();
        let mut names = HashSet::new();
        names.insert("date".to_string());

        let coerced = coerce_timestamp_dates_to_date32(batch, &names).unwrap();

        assert_eq!(
            coerced
                .schema()
                .field(0)
                .metadata()
                .get(PARQUET_FIELD_ID_META_KEY),
            Some(&"10".to_string())
        );
    }
}
