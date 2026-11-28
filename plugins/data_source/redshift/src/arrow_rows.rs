use std::io;

use aws_sdk_redshiftdata::types::{ColumnMetadata, Field as RedshiftField};
use skippr_runtime_sdk::converters::skippr_arrow::skippr_decimal_i128_from_text;
use skippr_runtime_sdk::snapshot_builder::{
    SnapshotColumnKind, SnapshotColumnSpec, SnapshotRecordBuilder,
};

pub struct RedshiftArrowBuilder {
    kinds: Vec<SnapshotColumnKind>,
    inner: SnapshotRecordBuilder,
}

impl RedshiftArrowBuilder {
    pub fn from_metadata(columns: &[ColumnMetadata]) -> io::Result<Self> {
        if columns.is_empty() {
            return Err(io::Error::other(
                "Redshift statement result has no column metadata",
            ));
        }
        let mut names = Vec::with_capacity(columns.len());
        let mut kinds = Vec::with_capacity(columns.len());
        for column in columns {
            let name = column
                .name()
                .filter(|name| !name.is_empty())
                .ok_or_else(|| io::Error::other("Redshift column has no name"))?;
            names.push(name.to_string());
            let type_name = column
                .type_name()
                .filter(|name| !name.is_empty())
                .ok_or_else(|| io::Error::other("Redshift column has no type name"))?;
            kinds.push(redshift_kind_from_type_name(type_name)?);
        }
        Self::from_names_kinds(names, kinds)
    }

    #[cfg(test)]
    pub fn from_first_record(record: &[RedshiftField]) -> io::Result<Self> {
        let names: Vec<String> = (0..record.len()).map(|i| format!("col_{i}")).collect();
        let kinds: Vec<SnapshotColumnKind> = record
            .iter()
            .map(redshift_kind_from_field)
            .collect::<io::Result<_>>()?;
        Self::from_names_kinds(names, kinds)
    }

    fn from_names_kinds(names: Vec<String>, kinds: Vec<SnapshotColumnKind>) -> io::Result<Self> {
        let specs = names
            .into_iter()
            .zip(kinds.iter().copied())
            .map(|(name, kind)| SnapshotColumnSpec::new(name, kind))
            .collect();
        Ok(Self {
            kinds,
            inner: SnapshotRecordBuilder::new(specs)?,
        })
    }

    pub fn rows(&self) -> usize {
        self.inner.rows()
    }

    pub fn append_record(&mut self, record: &[RedshiftField]) -> io::Result<()> {
        if record.len() != self.inner.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "Redshift record has {} columns, schema has {}",
                    record.len(),
                    self.inner.len()
                ),
            ));
        }
        for i in 0..self.inner.len() {
            match &record[i] {
                RedshiftField::IsNull(true) => self.inner.append_null(i)?,
                field => append_field(&mut self.inner, self.kinds[i], i, field)?,
            }
        }
        self.inner.finish_row();
        Ok(())
    }

    pub fn finish(&mut self) -> io::Result<arrow::record_batch::RecordBatch> {
        self.inner.finish()
    }
}

fn redshift_kind_from_type_name(name: &str) -> io::Result<SnapshotColumnKind> {
    Ok(match name.to_ascii_lowercase().as_str() {
        "int2" | "int4" | "int8" | "int" | "integer" | "bigint" | "smallint" => {
            SnapshotColumnKind::Int64
        }
        "float4" | "float8" | "real" | "float" | "double" | "double precision" => {
            SnapshotColumnKind::Float64
        }
        "bool" | "boolean" => SnapshotColumnKind::Bool,
        "numeric" | "decimal" => SnapshotColumnKind::Decimal,
        "date" => SnapshotColumnKind::Date32,
        "timestamp"
        | "timestamptz"
        | "timestamp without time zone"
        | "timestamp with time zone" => SnapshotColumnKind::TimestampMs,
        "varbyte" | "binary" | "geometry" => SnapshotColumnKind::Binary,
        "varchar" | "char" | "character" | "character varying" | "nvarchar" | "text" | "super"
        | "name" | "bpchar" => SnapshotColumnKind::Utf8,
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Redshift type {other:?} is not a mapped snapshot type"),
            ));
        }
    })
}

#[cfg(test)]
fn redshift_kind_from_field(field: &RedshiftField) -> io::Result<SnapshotColumnKind> {
    Ok(match field {
        RedshiftField::BooleanValue(_) => SnapshotColumnKind::Bool,
        RedshiftField::LongValue(_) => SnapshotColumnKind::Int64,
        RedshiftField::DoubleValue(_) => SnapshotColumnKind::Float64,
        RedshiftField::BlobValue(_) => SnapshotColumnKind::Binary,
        RedshiftField::StringValue(_) => SnapshotColumnKind::Utf8,
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unsupported Redshift field for test builder: {other:?}"),
            ));
        }
    })
}

fn decode_err(col: &str, reason: impl std::fmt::Display) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("column {col}: {reason}"),
    )
}

fn append_field(
    builder: &mut SnapshotRecordBuilder,
    kind: SnapshotColumnKind,
    i: usize,
    field: &RedshiftField,
) -> io::Result<()> {
    let col = builder.column_name(i)?.to_string();
    if matches!(field, RedshiftField::IsNull(true)) {
        return builder.append_null(i);
    }
    match kind {
        SnapshotColumnKind::Bool => match field {
            RedshiftField::BooleanValue(v) => builder.append_bool(i, *v),
            other => Err(decode_err(&col, format!("expected boolean, got {other:?}"))),
        },
        SnapshotColumnKind::Int64 => match field {
            RedshiftField::LongValue(v) => builder.append_i64(i, *v),
            RedshiftField::StringValue(s) => {
                let v = s
                    .parse::<i64>()
                    .map_err(|err| decode_err(&col, format!("invalid int64 {s:?}: {err}")))?;
                builder.append_i64(i, v)
            }
            other => Err(decode_err(&col, format!("expected int64, got {other:?}"))),
        },
        SnapshotColumnKind::Float64 => match field {
            RedshiftField::DoubleValue(v) => builder.append_f64(i, *v),
            RedshiftField::LongValue(v) => builder.append_f64(i, *v as f64),
            RedshiftField::StringValue(s) => {
                let v = s
                    .parse::<f64>()
                    .map_err(|err| decode_err(&col, format!("invalid float64 {s:?}: {err}")))?;
                builder.append_f64(i, v)
            }
            other => Err(decode_err(&col, format!("expected float64, got {other:?}"))),
        },
        SnapshotColumnKind::Utf8 => builder.append_str(i, &field_utf8(field)?),
        SnapshotColumnKind::Binary => match field {
            RedshiftField::BlobValue(blob) => builder.append_bytes(i, blob.as_ref()),
            RedshiftField::StringValue(s) => {
                let raw = hex::decode(s)
                    .map_err(|err| decode_err(&col, format!("invalid hex binary {s:?}: {err}")))?;
                builder.append_bytes(i, &raw)
            }
            other => Err(decode_err(&col, format!("expected binary, got {other:?}"))),
        },
        SnapshotColumnKind::Decimal => {
            let text = field_utf8(field)?;
            let v = skippr_decimal_i128_from_text(&text)
                .ok_or_else(|| decode_err(&col, format!("invalid decimal {text:?}")))?;
            builder.append_decimal(i, v)
        }
        SnapshotColumnKind::Date32 => {
            let text = field_utf8(field)?;
            let days = parse_date32(&text)
                .ok_or_else(|| decode_err(&col, format!("invalid date {text:?}")))?;
            builder.append_date32(i, days)
        }
        SnapshotColumnKind::TimestampMs => {
            let text = field_utf8(field)?;
            let ms = parse_timestamp_ms(&text)
                .ok_or_else(|| decode_err(&col, format!("invalid timestamp {text:?}")))?;
            builder.append_timestamp_ms(i, ms)
        }
        SnapshotColumnKind::UInt64 | SnapshotColumnKind::Float32 => Err(decode_err(
            &col,
            format!("unsupported Redshift snapshot kind {kind:?}"),
        )),
    }
}

fn field_utf8(field: &RedshiftField) -> io::Result<String> {
    match field {
        RedshiftField::StringValue(s) => Ok(s.clone()),
        RedshiftField::LongValue(v) => Ok(v.to_string()),
        RedshiftField::DoubleValue(v) => Ok(v.to_string()),
        RedshiftField::BooleanValue(v) => Ok(v.to_string()),
        RedshiftField::BlobValue(b) => Ok(hex::encode(b.as_ref())),
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unsupported Redshift field {other:?}"),
        )),
    }
}

fn parse_date32(text: &str) -> Option<i32> {
    let date = chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d").ok()?;
    Some(
        date.signed_duration_since(chrono::NaiveDate::from_ymd_opt(1970, 1, 1).expect("epoch"))
            .num_days() as i32,
    )
}

fn parse_timestamp_ms(text: &str) -> Option<i64> {
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(text) {
        return Some(dt.timestamp_millis());
    }
    chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S")
        .ok()
        .or_else(|| chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f").ok())
        .map(|dt| dt.and_utc().timestamp_millis())
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::Int64Array;
    use arrow::datatypes::DataType;
    use aws_sdk_redshiftdata::types::Field as RedshiftField;

    #[test]
    fn missing_column_metadata_fails_closed() {
        match RedshiftArrowBuilder::from_metadata(&[]) {
            Err(err) => assert!(err.to_string().contains("no column metadata")),
            Ok(_) => panic!("empty metadata must fail closed"),
        }
        let prod = include_str!("arrow_rows.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production source");
        assert!(!prod.contains("_ => SnapshotColumnKind::Utf8"));
    }

    #[test]
    fn long_values_become_int64() {
        let mut builder =
            RedshiftArrowBuilder::from_first_record(&[RedshiftField::LongValue(9)]).unwrap();
        builder
            .append_record(&[RedshiftField::LongValue(9)])
            .unwrap();
        let batch = builder.finish().unwrap();
        let col = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap();
        assert_eq!(col.value(0), 9);
        assert_eq!(batch.schema().field(0).data_type(), &DataType::Int64);
    }

    #[test]
    fn boolean_values_stay_boolean() {
        let mut builder =
            RedshiftArrowBuilder::from_first_record(&[RedshiftField::BooleanValue(true)]).unwrap();
        builder
            .append_record(&[RedshiftField::BooleanValue(true)])
            .unwrap();
        let batch = builder.finish().unwrap();
        assert_eq!(batch.schema().field(0).data_type(), &DataType::Boolean);
    }

    #[test]
    fn int_parse_failure_fails_closed() {
        let mut builder =
            RedshiftArrowBuilder::from_first_record(&[RedshiftField::LongValue(1)]).unwrap();
        let err = builder
            .append_record(&[RedshiftField::StringValue("nope".into())])
            .unwrap_err();
        assert!(err.to_string().contains("col_0"), "{err}");
    }

    #[test]
    fn short_record_and_unknown_field_fail_closed() {
        let mut builder =
            RedshiftArrowBuilder::from_first_record(&[RedshiftField::LongValue(1)]).unwrap();
        let err = builder.append_record(&[]).unwrap_err();
        assert!(err.to_string().contains("record has 0 columns"));
        let err = field_utf8(&RedshiftField::IsNull(false)).unwrap_err();
        assert!(err.to_string().contains("unsupported Redshift field"));
    }

    #[test]
    fn sql_null_stays_null() {
        let mut builder =
            RedshiftArrowBuilder::from_first_record(&[RedshiftField::LongValue(1)]).unwrap();
        builder
            .append_record(&[RedshiftField::IsNull(true)])
            .unwrap();
        let batch = builder.finish().unwrap();
        assert!(batch.column(0).is_null(0));
    }
}
