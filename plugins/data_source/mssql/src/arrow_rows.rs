use std::collections::HashMap;
use std::io;

use skippr_runtime_sdk::converters::skippr_arrow::skippr_decimal_i128_from_text;
use skippr_runtime_sdk::snapshot_builder::{
    SnapshotColumnKind, SnapshotColumnSpec, SnapshotRecordBuilder,
};
use tiberius::{Column, ColumnData, ColumnType, Row};

pub struct MssqlArrowBuilder {
    kinds: Vec<SnapshotColumnKind>,
    inner: SnapshotRecordBuilder,
}

impl MssqlArrowBuilder {
    #[cfg(test)]
    pub fn from_column_types(names: Vec<String>, types: Vec<ColumnType>) -> io::Result<Self> {
        let kinds: Vec<SnapshotColumnKind> = types
            .into_iter()
            .map(mssql_kind)
            .collect::<io::Result<_>>()?;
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

    pub fn from_columns(columns: &[Column]) -> io::Result<Self> {
        let kinds: Vec<SnapshotColumnKind> = columns
            .iter()
            .map(|col| mssql_kind(col.column_type()))
            .collect::<io::Result<_>>()?;
        let specs = columns
            .iter()
            .zip(kinds.iter().copied())
            .map(|(col, kind)| SnapshotColumnSpec::new(col.name(), kind))
            .collect();
        Ok(Self {
            kinds,
            inner: SnapshotRecordBuilder::new(specs)?,
        })
    }

    pub fn rows(&self) -> usize {
        self.inner.rows()
    }

    #[cfg(test)]
    pub fn append_values(
        &mut self,
        values: &[ColumnData<'static>],
        scales: &[Option<u8>],
    ) -> io::Result<()> {
        if values.len() != self.inner.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "MSSQL snapshot row has {} columns, schema has {}",
                    values.len(),
                    self.inner.len()
                ),
            ));
        }
        for i in 0..self.inner.len() {
            let scale = scales.get(i).copied().flatten();
            append_cell(&mut self.inner, self.kinds[i], i, &values[i], scale)?;
        }
        self.inner.finish_row();
        Ok(())
    }

    pub fn append_row(
        &mut self,
        row: &Row,
        decimal_scales: &HashMap<String, u8>,
    ) -> io::Result<()> {
        let cells: Vec<_> = row.cells().collect();
        if cells.len() != self.inner.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "MSSQL snapshot row has {} columns, schema has {}",
                    cells.len(),
                    self.inner.len()
                ),
            ));
        }
        for (i, (col, data)) in cells.into_iter().enumerate() {
            let scale = decimal_scales
                .get(&col.name().to_ascii_lowercase())
                .copied();
            append_cell(&mut self.inner, self.kinds[i], i, data, scale)?;
        }
        self.inner.finish_row();
        Ok(())
    }

    pub fn finish(&mut self) -> io::Result<arrow::record_batch::RecordBatch> {
        self.inner.finish()
    }
}

fn mssql_kind(ty: ColumnType) -> io::Result<SnapshotColumnKind> {
    Ok(match ty {
        ColumnType::Bit | ColumnType::Bitn => SnapshotColumnKind::Bool,
        ColumnType::Int1
        | ColumnType::Int2
        | ColumnType::Int4
        | ColumnType::Int8
        | ColumnType::Intn => SnapshotColumnKind::Int64,
        ColumnType::Float4 => SnapshotColumnKind::Float32,
        ColumnType::Float8 | ColumnType::Floatn => SnapshotColumnKind::Float64,
        ColumnType::Decimaln | ColumnType::Numericn | ColumnType::Money | ColumnType::Money4 => {
            SnapshotColumnKind::Decimal
        }
        ColumnType::BigVarBin | ColumnType::BigBinary | ColumnType::Image => {
            SnapshotColumnKind::Binary
        }
        ColumnType::Daten => SnapshotColumnKind::Date32,
        ColumnType::Datetime
        | ColumnType::Datetime4
        | ColumnType::Datetimen
        | ColumnType::Datetime2
        | ColumnType::DatetimeOffsetn => SnapshotColumnKind::TimestampMs,
        ColumnType::BigVarChar
        | ColumnType::NVarchar
        | ColumnType::Text
        | ColumnType::NText
        | ColumnType::Guid
        | ColumnType::Xml
        | ColumnType::Timen => SnapshotColumnKind::Utf8,
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("MSSQL column type {other:?} is not a mapped snapshot type"),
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

fn cell_is_null(data: &ColumnData<'_>) -> bool {
    matches!(
        data,
        ColumnData::U8(None)
            | ColumnData::I16(None)
            | ColumnData::I32(None)
            | ColumnData::I64(None)
            | ColumnData::F32(None)
            | ColumnData::F64(None)
            | ColumnData::Bit(None)
            | ColumnData::String(None)
            | ColumnData::Guid(None)
            | ColumnData::Binary(None)
            | ColumnData::Numeric(None)
            | ColumnData::Xml(None)
            | ColumnData::DateTime(None)
            | ColumnData::SmallDateTime(None)
            | ColumnData::Time(None)
            | ColumnData::DateTime2(None)
            | ColumnData::DateTimeOffset(None)
            | ColumnData::Date(None)
    )
}

fn append_cell(
    builder: &mut SnapshotRecordBuilder,
    kind: SnapshotColumnKind,
    i: usize,
    data: &ColumnData<'static>,
    decimal_scale: Option<u8>,
) -> io::Result<()> {
    let col = builder.column_name(i)?.to_string();
    if cell_is_null(data) {
        return builder.append_null(i);
    }
    match kind {
        SnapshotColumnKind::Bool => match data {
            ColumnData::Bit(Some(v)) => builder.append_bool(i, *v),
            other => Err(decode_err(&col, format!("expected bit, got {other:?}"))),
        },
        SnapshotColumnKind::Int64 => match data {
            ColumnData::U8(Some(v)) => builder.append_i64(i, i64::from(*v)),
            ColumnData::I16(Some(v)) => builder.append_i64(i, i64::from(*v)),
            ColumnData::I32(Some(v)) => builder.append_i64(i, i64::from(*v)),
            ColumnData::I64(Some(v)) => builder.append_i64(i, *v),
            other => Err(decode_err(&col, format!("expected integer, got {other:?}"))),
        },
        SnapshotColumnKind::Float32 => match data {
            ColumnData::F32(Some(v)) => builder.append_f32(i, *v),
            other => Err(decode_err(&col, format!("expected float32, got {other:?}"))),
        },
        SnapshotColumnKind::Float64 => match data {
            ColumnData::F64(Some(v)) => builder.append_f64(i, *v),
            ColumnData::F32(Some(v)) => builder.append_f64(i, f64::from(*v)),
            other => Err(decode_err(&col, format!("expected float64, got {other:?}"))),
        },
        SnapshotColumnKind::Utf8 => {
            let s = utf8_from_cell(data).ok_or_else(|| {
                decode_err(&col, format!("expected utf8-compatible cell, got {data:?}"))
            })?;
            builder.append_str(i, &s)
        }
        SnapshotColumnKind::Binary => match data {
            ColumnData::Binary(Some(v)) => builder.append_bytes(i, v.as_ref()),
            other => Err(decode_err(&col, format!("expected binary, got {other:?}"))),
        },
        SnapshotColumnKind::Decimal => {
            let v = decimal_from_cell(data, decimal_scale)
                .ok_or_else(|| decode_err(&col, format!("expected decimal, got {data:?}")))?;
            builder.append_decimal(i, v)
        }
        SnapshotColumnKind::Date32 => match data {
            ColumnData::Date(Some(date)) => builder.append_date32(i, tds_date_to_date32(*date)),
            other => Err(decode_err(&col, format!("expected date, got {other:?}"))),
        },
        SnapshotColumnKind::TimestampMs => {
            let ms = timestamp_millis(data)
                .ok_or_else(|| decode_err(&col, format!("expected timestamp, got {data:?}")))?;
            builder.append_timestamp_ms(i, ms)
        }
        SnapshotColumnKind::UInt64 => Err(decode_err(&col, "MSSQL snapshots do not emit uint64")),
    }
}

fn decimal_from_cell(data: &ColumnData<'static>, decimal_scale: Option<u8>) -> Option<i128> {
    match (data, decimal_scale) {
        (ColumnData::Numeric(Some(n)), _) => skippr_decimal_i128_from_text(&n.to_string()),
        (ColumnData::F64(Some(v)), Some(scale)) => {
            skippr_decimal_i128_from_text(&format_f64_as_decimal(*v, scale))
        }
        (ColumnData::F32(Some(v)), Some(scale)) => {
            skippr_decimal_i128_from_text(&format_f64_as_decimal(f64::from(*v), scale))
        }
        _ => None,
    }
}

fn format_f64_as_decimal(value: f64, scale: u8) -> String {
    let factor = 10f64.powi(i32::from(scale));
    let rounded = (value * factor).round() / factor;
    format!("{:.prec$}", rounded, prec = usize::from(scale))
}

fn utf8_from_cell(data: &ColumnData<'static>) -> Option<String> {
    match data {
        ColumnData::String(Some(v)) => Some(v.as_ref().to_string()),
        ColumnData::Guid(Some(v)) => Some(v.to_string()),
        ColumnData::Xml(Some(v)) => Some(v.as_ref().to_string()),
        ColumnData::Time(Some(v)) => Some(tds_time_to_chrono(*v).to_string()),
        _ => None,
    }
}

fn tds_date_to_chrono(date: tiberius::time::Date) -> chrono::NaiveDate {
    chrono::NaiveDate::from_ymd_opt(1, 1, 1).expect("year 1")
        + chrono::Duration::days(date.days() as i64)
}

fn tds_date_to_date32(date: tiberius::time::Date) -> i32 {
    tds_date_to_chrono(date)
        .signed_duration_since(chrono::NaiveDate::from_ymd_opt(1970, 1, 1).expect("epoch"))
        .num_days() as i32
}

fn tds_time_to_chrono(time: tiberius::time::Time) -> chrono::NaiveTime {
    let nanos_per_increment = 10_i64.pow(9 - u32::from(time.scale()));
    chrono::NaiveTime::from_hms_opt(0, 0, 0).expect("midnight")
        + chrono::Duration::nanoseconds(time.increments() as i64 * nanos_per_increment)
}

fn tds_datetime2_to_chrono(datetime: tiberius::time::DateTime2) -> chrono::NaiveDateTime {
    chrono::NaiveDateTime::new(
        tds_date_to_chrono(datetime.date()),
        tds_time_to_chrono(datetime.time()),
    )
}

fn timestamp_millis(data: &ColumnData<'static>) -> Option<i64> {
    match data {
        ColumnData::DateTime2(Some(v)) => {
            Some(tds_datetime2_to_chrono(*v).and_utc().timestamp_millis())
        }
        ColumnData::DateTime(Some(v)) => Some(
            tds_legacy_datetime(i64::from(v.days()), i64::from(v.seconds_fragments()))
                .and_utc()
                .timestamp_millis(),
        ),
        ColumnData::SmallDateTime(Some(v)) => Some(
            tds_smalldatetime(i64::from(v.days()), i64::from(v.seconds_fragments()))
                .and_utc()
                .timestamp_millis(),
        ),
        ColumnData::DateTimeOffset(Some(v)) => {
            let offset = chrono::FixedOffset::east_opt(i32::from(v.offset()) * 60)?;
            let datetime = tds_datetime2_to_chrono(v.datetime2());
            Some(
                chrono::DateTime::<chrono::FixedOffset>::from_naive_utc_and_offset(
                    datetime, offset,
                )
                .timestamp_millis(),
            )
        }
        _ => None,
    }
}

fn tds_legacy_datetime(days: i64, seconds_fragments: i64) -> chrono::NaiveDateTime {
    let date =
        chrono::NaiveDate::from_ymd_opt(1900, 1, 1).expect("1900") + chrono::Duration::days(days);
    let time = chrono::NaiveTime::from_hms_opt(0, 0, 0).expect("midnight")
        + chrono::Duration::nanoseconds(seconds_fragments * 1_000_000_000 / 300);
    chrono::NaiveDateTime::new(date, time)
}

fn tds_smalldatetime(days: i64, minute_fragments: i64) -> chrono::NaiveDateTime {
    let date =
        chrono::NaiveDate::from_ymd_opt(1900, 1, 1).expect("1900") + chrono::Duration::days(days);
    let time = chrono::NaiveTime::from_hms_opt(0, 0, 0).expect("midnight")
        + chrono::Duration::minutes(minute_fragments);
    chrono::NaiveDateTime::new(date, time)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tiberius::numeric::Numeric;

    #[test]
    fn numeric_uses_skippr_decimal_scale() {
        let n = Numeric::new_with_scale(12050, 2);
        let got = skippr_decimal_i128_from_text(&n.to_string()).unwrap();
        assert_eq!(got, 120_500_000_000);
    }

    #[test]
    fn numeric_cell_becomes_decimal128() {
        let mut builder =
            MssqlArrowBuilder::from_column_types(vec!["amt".into()], vec![ColumnType::Numericn])
                .unwrap();
        builder
            .append_values(
                &[ColumnData::Numeric(Some(Numeric::new_with_scale(12050, 2)))],
                &[None],
            )
            .unwrap();
        let batch = builder.finish().unwrap();
        let col = batch
            .column(0)
            .as_any()
            .downcast_ref::<arrow::array::Decimal128Array>()
            .unwrap();
        assert_eq!(col.value(0), 120_500_000_000);
    }

    #[test]
    fn type_mismatch_fails_closed() {
        let mut builder =
            MssqlArrowBuilder::from_column_types(vec!["id".into()], vec![ColumnType::Int8])
                .unwrap();
        let err = builder
            .append_values(&[ColumnData::String(Some("x".into()))], &[None])
            .unwrap_err();
        assert!(err.to_string().contains("id"), "{err}");
    }

    #[test]
    fn sql_null_stays_null() {
        let mut builder =
            MssqlArrowBuilder::from_column_types(vec!["id".into()], vec![ColumnType::Int8])
                .unwrap();
        builder
            .append_values(&[ColumnData::I64(None)], &[None])
            .unwrap();
        let batch = builder.finish().unwrap();
        assert!(batch.column(0).is_null(0));
    }

    #[test]
    fn append_values_rejects_short_rows() {
        let mut builder =
            MssqlArrowBuilder::from_column_types(vec!["id".into()], vec![ColumnType::Int8])
                .unwrap();
        let err = builder.append_values(&[], &[None]).unwrap_err();
        assert!(err.to_string().contains("0 columns"));
        let prod = include_str!("arrow_rows.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production source");
        assert!(!prod.contains("unwrap_or(ColumnData::I32(None))"));
        assert!(!prod.contains("_ => SnapshotColumnKind::Utf8"));
    }
}
