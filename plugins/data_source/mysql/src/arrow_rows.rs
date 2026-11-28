use std::io;

use mysql_async::consts::{ColumnFlags, ColumnType};
use mysql_async::{Column, Row, Value as MysqlValue};
use skippr_runtime_sdk::converters::skippr_arrow::skippr_decimal_i128_from_text;
use skippr_runtime_sdk::snapshot_builder::{
    SnapshotColumnKind, SnapshotColumnSpec, SnapshotRecordBuilder,
};

pub struct MysqlArrowBuilder {
    kinds: Vec<SnapshotColumnKind>,
    inner: SnapshotRecordBuilder,
}

impl MysqlArrowBuilder {
    pub fn from_columns(columns: &[Column]) -> io::Result<Self> {
        let kinds: Vec<SnapshotColumnKind> =
            columns.iter().map(mysql_kind).collect::<io::Result<_>>()?;
        let specs = columns
            .iter()
            .zip(kinds.iter().copied())
            .map(|(col, kind)| SnapshotColumnSpec::new(col.name_str().as_ref(), kind))
            .collect();
        Ok(Self {
            kinds,
            inner: SnapshotRecordBuilder::new(specs)?,
        })
    }

    pub fn from_types(names: Vec<String>, types: Vec<ColumnType>) -> io::Result<Self> {
        let kinds: Vec<SnapshotColumnKind> = types
            .iter()
            .copied()
            .map(mysql_kind_from_type)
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

    pub fn rows(&self) -> usize {
        self.inner.rows()
    }

    pub fn append_row(&mut self, row: &Row) -> io::Result<()> {
        if row.len() != self.inner.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "MySQL snapshot row has {} columns, schema has {}",
                    row.len(),
                    self.inner.len()
                ),
            ));
        }
        for i in 0..self.inner.len() {
            let value = row.as_ref(i).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("MySQL snapshot row is missing column {i}"),
                )
            })?;
            append_mysql_value(&mut self.inner, self.kinds[i], i, value)?;
        }
        self.inner.finish_row();
        Ok(())
    }

    pub fn append_value(&mut self, i: usize, value: &MysqlValue) -> io::Result<()> {
        append_mysql_value(&mut self.inner, self.kinds[i], i, value)
    }

    pub fn finish_row(&mut self) {
        self.inner.finish_row();
    }

    pub fn finish(&mut self) -> io::Result<arrow::record_batch::RecordBatch> {
        self.inner.finish()
    }
}

fn mysql_kind(col: &Column) -> io::Result<SnapshotColumnKind> {
    match col.column_type() {
        ColumnType::MYSQL_TYPE_LONGLONG if col.flags().contains(ColumnFlags::UNSIGNED_FLAG) => {
            Ok(SnapshotColumnKind::UInt64)
        }
        other => mysql_kind_from_type(other),
    }
}

fn mysql_kind_from_type(ty: ColumnType) -> io::Result<SnapshotColumnKind> {
    Ok(match ty {
        ColumnType::MYSQL_TYPE_TINY
        | ColumnType::MYSQL_TYPE_SHORT
        | ColumnType::MYSQL_TYPE_LONG
        | ColumnType::MYSQL_TYPE_LONGLONG
        | ColumnType::MYSQL_TYPE_INT24
        | ColumnType::MYSQL_TYPE_YEAR => SnapshotColumnKind::Int64,
        ColumnType::MYSQL_TYPE_FLOAT => SnapshotColumnKind::Float32,
        ColumnType::MYSQL_TYPE_DOUBLE => SnapshotColumnKind::Float64,
        ColumnType::MYSQL_TYPE_DECIMAL | ColumnType::MYSQL_TYPE_NEWDECIMAL => {
            SnapshotColumnKind::Decimal
        }
        ColumnType::MYSQL_TYPE_DATE | ColumnType::MYSQL_TYPE_NEWDATE => SnapshotColumnKind::Date32,
        ColumnType::MYSQL_TYPE_TIMESTAMP
        | ColumnType::MYSQL_TYPE_DATETIME
        | ColumnType::MYSQL_TYPE_TIMESTAMP2
        | ColumnType::MYSQL_TYPE_DATETIME2 => SnapshotColumnKind::TimestampMs,
        ColumnType::MYSQL_TYPE_TINY_BLOB
        | ColumnType::MYSQL_TYPE_BLOB
        | ColumnType::MYSQL_TYPE_MEDIUM_BLOB
        | ColumnType::MYSQL_TYPE_LONG_BLOB
        | ColumnType::MYSQL_TYPE_BIT
        | ColumnType::MYSQL_TYPE_GEOMETRY => SnapshotColumnKind::Binary,
        ColumnType::MYSQL_TYPE_STRING
        | ColumnType::MYSQL_TYPE_VAR_STRING
        | ColumnType::MYSQL_TYPE_VARCHAR
        | ColumnType::MYSQL_TYPE_JSON
        | ColumnType::MYSQL_TYPE_ENUM
        | ColumnType::MYSQL_TYPE_SET
        | ColumnType::MYSQL_TYPE_TIME
        | ColumnType::MYSQL_TYPE_TIME2 => SnapshotColumnKind::Utf8,
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("MySQL column type {other:?} is not a mapped snapshot type"),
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

fn append_mysql_value(
    builder: &mut SnapshotRecordBuilder,
    kind: SnapshotColumnKind,
    i: usize,
    value: &MysqlValue,
) -> io::Result<()> {
    if matches!(value, MysqlValue::NULL) {
        return builder.append_null(i);
    }
    let col = builder.column_name(i)?.to_string();
    match kind {
        SnapshotColumnKind::Int64 => match value {
            MysqlValue::Int(v) => builder.append_i64(i, *v),
            MysqlValue::UInt(v) if *v <= i64::MAX as u64 => builder.append_i64(i, *v as i64),
            MysqlValue::UInt(v) => Err(decode_err(
                &col,
                format!("BIGINT UNSIGNED {v} does not fit in int64"),
            )),
            MysqlValue::Bytes(raw) => {
                let text = std::str::from_utf8(raw).map_err(|err| decode_err(&col, err))?;
                let v = text.parse::<i64>().map_err(|err| decode_err(&col, err))?;
                builder.append_i64(i, v)
            }
            other => Err(decode_err(&col, format!("expected int64, got {other:?}"))),
        },
        SnapshotColumnKind::UInt64 => match value {
            MysqlValue::UInt(v) => builder.append_u64(i, *v),
            MysqlValue::Int(v) if *v >= 0 => builder.append_u64(i, *v as u64),
            MysqlValue::Bytes(raw) => {
                let text = std::str::from_utf8(raw).map_err(|err| decode_err(&col, err))?;
                let v = text.parse::<u64>().map_err(|err| decode_err(&col, err))?;
                builder.append_u64(i, v)
            }
            other => Err(decode_err(&col, format!("expected uint64, got {other:?}"))),
        },
        SnapshotColumnKind::Float32 => match value {
            MysqlValue::Float(v) => builder.append_f32(i, *v),
            MysqlValue::Double(v) => builder.append_f32(i, *v as f32),
            other => Err(decode_err(&col, format!("expected float32, got {other:?}"))),
        },
        SnapshotColumnKind::Float64 => match value {
            MysqlValue::Double(v) => builder.append_f64(i, *v),
            MysqlValue::Float(v) => builder.append_f64(i, f64::from(*v)),
            other => Err(decode_err(&col, format!("expected float64, got {other:?}"))),
        },
        SnapshotColumnKind::Utf8 => builder.append_str(i, &mysql_value_utf8(&col, value)?),
        SnapshotColumnKind::Binary => match value {
            MysqlValue::Bytes(raw) => builder.append_bytes(i, raw),
            other => Err(decode_err(&col, format!("expected bytes, got {other:?}"))),
        },
        SnapshotColumnKind::Decimal => {
            let text = mysql_value_utf8(&col, value)?;
            let v = skippr_decimal_i128_from_text(&text)
                .ok_or_else(|| decode_err(&col, format!("invalid decimal {text:?}")))?;
            builder.append_decimal(i, v)
        }
        SnapshotColumnKind::Date32 => match value {
            MysqlValue::Date(y, mo, d, _, _, _, _) => {
                let days = ymd_to_date32(*y, *mo, *d)
                    .ok_or_else(|| decode_err(&col, format!("invalid date {y}-{mo}-{d}")))?;
                builder.append_date32(i, days)
            }
            other => Err(decode_err(&col, format!("expected date, got {other:?}"))),
        },
        SnapshotColumnKind::TimestampMs => match value {
            MysqlValue::Date(y, mo, d, h, mi, s, micro) => {
                let ms = datetime_to_millis(*y, *mo, *d, *h, *mi, *s, *micro).ok_or_else(|| {
                    decode_err(&col, format!("invalid datetime {y}-{mo}-{d} {h}:{mi}:{s}"))
                })?;
                builder.append_timestamp_ms(i, ms)
            }
            other => Err(decode_err(
                &col,
                format!("expected timestamp, got {other:?}"),
            )),
        },
        SnapshotColumnKind::Bool => Err(decode_err(&col, "MySQL snapshots do not emit bool")),
    }
}

fn mysql_value_utf8(col: &str, value: &MysqlValue) -> io::Result<String> {
    match value {
        MysqlValue::NULL => Ok(String::new()),
        MysqlValue::Bytes(b) => String::from_utf8(b.clone())
            .map_err(|err| decode_err(col, format!("invalid UTF-8: {err}"))),
        MysqlValue::Int(i) => Ok(i.to_string()),
        MysqlValue::UInt(u) => Ok(u.to_string()),
        MysqlValue::Float(f) => Ok(f.to_string()),
        MysqlValue::Double(d) => Ok(d.to_string()),
        MysqlValue::Date(y, mo, d, h, mi, s, micro) => Ok(format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:06}",
            y, mo, d, h, mi, s, micro
        )),
        MysqlValue::Time(neg, days, h, mi, s, micro) => {
            let sign = if *neg { "-" } else { "" };
            Ok(format!("{sign}{days} {h}:{mi:02}:{s:02}.{micro:06}"))
        }
    }
}

fn ymd_to_date32(year: u16, month: u8, day: u8) -> Option<i32> {
    chrono::NaiveDate::from_ymd_opt(i32::from(year), u32::from(month), u32::from(day)).map(|date| {
        date.signed_duration_since(chrono::NaiveDate::from_ymd_opt(1970, 1, 1).expect("epoch"))
            .num_days() as i32
    })
}

fn datetime_to_millis(
    year: u16,
    month: u8,
    day: u8,
    hour: u8,
    min: u8,
    sec: u8,
    micro: u32,
) -> Option<i64> {
    let date = chrono::NaiveDate::from_ymd_opt(i32::from(year), u32::from(month), u32::from(day))?;
    let time = chrono::NaiveTime::from_hms_micro_opt(
        u32::from(hour),
        u32::from(min),
        u32::from(sec),
        micro,
    )?;
    Some(
        chrono::NaiveDateTime::new(date, time)
            .and_utc()
            .timestamp_millis(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::Int64Array;

    #[test]
    fn int_values_become_int64() {
        let mut builder =
            MysqlArrowBuilder::from_types(vec!["id".into()], vec![ColumnType::MYSQL_TYPE_LONG])
                .unwrap();
        builder.append_value(0, &MysqlValue::Int(7)).unwrap();
        builder.finish_row();
        let batch = builder.finish().unwrap();
        let col = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap();
        assert_eq!(col.value(0), 7);
    }

    #[test]
    fn unsigned_overflow_fails_closed() {
        let mut builder =
            MysqlArrowBuilder::from_types(vec!["id".into()], vec![ColumnType::MYSQL_TYPE_LONGLONG])
                .unwrap();
        let err = builder
            .append_value(0, &MysqlValue::UInt(u64::MAX))
            .unwrap_err();
        assert!(err.to_string().contains("BIGINT UNSIGNED"));
    }

    #[test]
    fn decimal_bytes_use_skippr_scale() {
        let mut builder = MysqlArrowBuilder::from_types(
            vec!["amt".into()],
            vec![ColumnType::MYSQL_TYPE_NEWDECIMAL],
        )
        .unwrap();
        builder
            .append_value(0, &MysqlValue::Bytes(b"123.45".to_vec()))
            .unwrap();
        builder.finish_row();
        let batch = builder.finish().unwrap();
        let col = batch
            .column(0)
            .as_any()
            .downcast_ref::<arrow::array::Decimal128Array>()
            .unwrap();
        assert_eq!(col.value(0), 123_450_000_000);
    }

    #[test]
    fn invalid_utf8_bytes_fail_closed() {
        let mut builder =
            MysqlArrowBuilder::from_types(vec!["name".into()], vec![ColumnType::MYSQL_TYPE_STRING])
                .unwrap();
        let err = builder
            .append_value(0, &MysqlValue::Bytes(vec![0xff, 0xfe]))
            .unwrap_err();
        assert!(err.to_string().contains("UTF-8"), "{err}");
    }

    #[test]
    fn append_row_does_not_invent_null() {
        let prod = include_str!("arrow_rows.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production source");
        assert!(!prod.contains("unwrap_or(&MysqlValue::NULL)"));
        assert!(prod.contains("row.len() != self.inner.len()"));
        assert!(!prod.contains("_ => SnapshotColumnKind::Utf8"));
    }
}
