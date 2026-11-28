use std::io;

use skippr_runtime_sdk::converters::skippr_arrow::{
    skippr_decimal_i128_from_text, SKIPPR_DECIMAL_SCALE,
};
use skippr_runtime_sdk::snapshot_builder::{
    SnapshotColumnKind, SnapshotColumnSpec, SnapshotRecordBuilder,
};
use tokio_postgres::types::{FromSql, Type, WrongType};
use tokio_postgres::{Column, Row};

use crate::pgoutput::PgColumn;

pub struct PgArrowBuilder {
    kinds: Vec<SnapshotColumnKind>,
    inner: SnapshotRecordBuilder,
}

impl PgArrowBuilder {
    pub fn from_pg_columns(columns: &[Column]) -> io::Result<Self> {
        Self::from_names_and_oids(
            columns
                .iter()
                .map(|col| (col.name().to_string(), col.type_().oid()))
                .collect(),
        )
    }

    pub fn from_logical_columns(columns: &[PgColumn]) -> io::Result<Self> {
        Self::from_names_and_oids(
            columns
                .iter()
                .map(|col| (col.name.clone(), col.type_oid))
                .collect(),
        )
    }

    fn from_names_and_oids(cols: Vec<(String, u32)>) -> io::Result<Self> {
        let kinds: Vec<SnapshotColumnKind> = cols
            .iter()
            .map(|(_, oid)| pg_kind(*oid))
            .collect::<io::Result<_>>()?;
        let specs = cols
            .into_iter()
            .zip(kinds.iter().copied())
            .map(|((name, _), kind)| SnapshotColumnSpec::new(name, kind))
            .collect();
        Ok(Self {
            kinds,
            inner: SnapshotRecordBuilder::new(specs)?,
        })
    }

    pub fn rows(&self) -> usize {
        self.inner.rows()
    }

    pub fn append_pg_row(&mut self, row: &Row) -> io::Result<()> {
        if row.len() != self.inner.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "Postgres snapshot row has {} columns, schema has {}",
                    row.len(),
                    self.inner.len()
                ),
            ));
        }
        for i in 0..self.inner.len() {
            append_pg_cell(&mut self.inner, self.kinds[i], row, i)?;
        }
        self.inner.finish_row();
        Ok(())
    }

    pub fn append_text_tuple(&mut self, tuple: &[Option<String>]) -> io::Result<()> {
        if tuple.len() != self.inner.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "Postgres CDC tuple has {} columns, schema has {}",
                    tuple.len(),
                    self.inner.len()
                ),
            ));
        }
        for i in 0..self.inner.len() {
            match tuple[i].as_ref() {
                None => self.inner.append_null(i)?,
                Some(text) => append_text_cell(&mut self.inner, self.kinds[i], i, text)?,
            }
        }
        self.inner.finish_row();
        Ok(())
    }

    pub fn finish(&mut self) -> io::Result<arrow::record_batch::RecordBatch> {
        self.inner.finish()
    }
}

fn pg_kind(oid: u32) -> io::Result<SnapshotColumnKind> {
    Ok(match oid {
        16 => SnapshotColumnKind::Bool,
        21 | 23 | 20 | 26 => SnapshotColumnKind::Int64,
        700 => SnapshotColumnKind::Float32,
        701 => SnapshotColumnKind::Float64,
        17 => SnapshotColumnKind::Binary,
        1700 => SnapshotColumnKind::Decimal,
        1082 => SnapshotColumnKind::Date32,
        1114 | 1184 => SnapshotColumnKind::TimestampMs,
        18 | 19 | 25 | 114 | 142 | 1042 | 1043 | 2950 | 3802 => SnapshotColumnKind::Utf8,
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Postgres type oid {other} is not a mapped snapshot type"),
            ));
        }
    })
}

struct PgNumeric(i128);

impl<'a> FromSql<'a> for PgNumeric {
    fn from_sql(ty: &Type, raw: &[u8]) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        if ty != &Type::NUMERIC {
            return Err(Box::new(WrongType::new::<Self>(ty.clone())));
        }
        pg_numeric_i128(raw)
            .map(PgNumeric)
            .map_err(|err| err.to_string().into())
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::NUMERIC
    }
}

fn pg_numeric_i128(raw: &[u8]) -> io::Result<i128> {
    if raw.len() < 8 {
        return Err(invalid_numeric("NUMERIC header is shorter than 8 bytes"));
    }
    let ndigits = i16::from_be_bytes(
        raw[0..2]
            .try_into()
            .map_err(|_| invalid_numeric("ndigits"))?,
    );
    let ndigits =
        usize::try_from(ndigits).map_err(|_| invalid_numeric("NUMERIC ndigits is negative"))?;
    let weight = i16::from_be_bytes(
        raw[2..4]
            .try_into()
            .map_err(|_| invalid_numeric("weight"))?,
    );
    let sign = u16::from_be_bytes(raw[4..6].try_into().map_err(|_| invalid_numeric("sign"))?);
    let expected = 8 + ndigits.saturating_mul(2);
    if raw.len() != expected {
        return Err(invalid_numeric(&format!(
            "NUMERIC payload length {} does not match ndigits {ndigits} (expected {expected})",
            raw.len()
        )));
    }
    match sign {
        0x0000 | 0x4000 => {}
        0xC000 => return Err(invalid_numeric("NUMERIC NaN is not supported")),
        0xD000 => return Err(invalid_numeric("NUMERIC +Infinity is not supported")),
        0xF000 => return Err(invalid_numeric("NUMERIC -Infinity is not supported")),
        other => return Err(invalid_numeric(&format!("NUMERIC sign 0x{other:04x}"))),
    }
    let negative = sign == 0x4000;
    let mut mantissa: i128 = 0;
    for i in 0..ndigits {
        let start = 8 + i * 2;
        let digit = u16::from_be_bytes(
            raw[start..start + 2]
                .try_into()
                .map_err(|_| invalid_numeric("digit"))?,
        ) as i128;
        mantissa = mantissa
            .checked_mul(10_000)
            .and_then(|v| v.checked_add(digit))
            .ok_or_else(|| invalid_numeric("NUMERIC mantissa overflow"))?;
    }
    let extra10 = (i32::from(weight) - i32::try_from(ndigits).unwrap_or(i32::MAX) + 1) * 4;
    let mut scaled = mantissa;
    let delta = extra10 + i32::from(SKIPPR_DECIMAL_SCALE);
    if delta > 0 {
        for _ in 0..delta {
            scaled = scaled
                .checked_mul(10)
                .ok_or_else(|| invalid_numeric("NUMERIC scale overflow"))?;
        }
    } else {
        for _ in 0..(-delta) {
            scaled /= 10;
        }
    }
    Ok(if negative { -scaled } else { scaled })
}

fn invalid_numeric(reason: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn append_pg_cell(
    builder: &mut SnapshotRecordBuilder,
    kind: SnapshotColumnKind,
    row: &Row,
    i: usize,
) -> io::Result<()> {
    let col = builder.column_name(i)?.to_string();
    match kind {
        SnapshotColumnKind::Bool => match optional::<bool>(row, i, &col)? {
            Some(v) => builder.append_bool(i, v),
            None => builder.append_null(i),
        },
        SnapshotColumnKind::Int64 => match optional_i64(row, i, &col)? {
            Some(v) => builder.append_i64(i, v),
            None => builder.append_null(i),
        },
        SnapshotColumnKind::Float32 => match optional::<f32>(row, i, &col)? {
            Some(v) => builder.append_f32(i, v),
            None => builder.append_null(i),
        },
        SnapshotColumnKind::Float64 => match optional::<f64>(row, i, &col)? {
            Some(v) => builder.append_f64(i, v),
            None => builder.append_null(i),
        },
        SnapshotColumnKind::Utf8 => match optional::<String>(row, i, &col)? {
            Some(v) => builder.append_str(i, &v),
            None => builder.append_null(i),
        },
        SnapshotColumnKind::Binary => match optional::<Vec<u8>>(row, i, &col)? {
            Some(v) => builder.append_bytes(i, &v),
            None => builder.append_null(i),
        },
        SnapshotColumnKind::Decimal => match optional::<PgNumeric>(row, i, &col)? {
            Some(PgNumeric(v)) => builder.append_decimal(i, v),
            None => builder.append_null(i),
        },
        SnapshotColumnKind::Date32 => match optional::<chrono::NaiveDate>(row, i, &col)? {
            Some(v) => builder.append_date32(i, naive_date_to_date32(v)),
            None => builder.append_null(i),
        },
        SnapshotColumnKind::TimestampMs => match optional_timestamp_ms(row, i, &col)? {
            Some(v) => builder.append_timestamp_ms(i, v),
            None => builder.append_null(i),
        },
        SnapshotColumnKind::UInt64 => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("column {col}: Postgres snapshots do not emit uint64"),
        )),
    }
}

fn optional<'a, T: FromSql<'a>>(row: &'a Row, i: usize, col: &str) -> io::Result<Option<T>> {
    row.try_get(i)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, format!("column {col}: {err}")))
}

fn optional_i64(row: &Row, i: usize, col: &str) -> io::Result<Option<i64>> {
    match row.try_get::<_, Option<i64>>(i) {
        Ok(v) => Ok(v),
        Err(_) => match row.try_get::<_, Option<i32>>(i) {
            Ok(v) => Ok(v.map(i64::from)),
            Err(_) => match row.try_get::<_, Option<i16>>(i) {
                Ok(v) => Ok(v.map(i64::from)),
                Err(_) => match row.try_get::<_, Option<u32>>(i) {
                    Ok(v) => Ok(v.map(i64::from)),
                    Err(err) => Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("column {col}: {err}"),
                    )),
                },
            },
        },
    }
}

fn optional_timestamp_ms(row: &Row, i: usize, col: &str) -> io::Result<Option<i64>> {
    match row.try_get::<_, Option<chrono::NaiveDateTime>>(i) {
        Ok(Some(ts)) => Ok(Some(naive_datetime_to_millis(ts))),
        Ok(None) => Ok(None),
        Err(_) => match row.try_get::<_, Option<chrono::DateTime<chrono::Utc>>>(i) {
            Ok(Some(ts)) => Ok(Some(ts.timestamp_millis())),
            Ok(None) => Ok(None),
            Err(err) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("column {col}: {err}"),
            )),
        },
    }
}

fn append_text_cell(
    builder: &mut SnapshotRecordBuilder,
    kind: SnapshotColumnKind,
    i: usize,
    text: &str,
) -> io::Result<()> {
    let col = builder.column_name(i)?.to_string();
    match kind {
        SnapshotColumnKind::Bool => {
            let value = match text {
                "t" | "true" | "1" => true,
                "f" | "false" | "0" => false,
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("column {col}: invalid bool {text:?}"),
                    ))
                }
            };
            builder.append_bool(i, value)
        }
        SnapshotColumnKind::Int64 => {
            let v = text.parse::<i64>().map_err(|err| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("column {col}: invalid int64 {text:?}: {err}"),
                )
            })?;
            builder.append_i64(i, v)
        }
        SnapshotColumnKind::Float32 => {
            let v = text.parse::<f32>().map_err(|err| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("column {col}: invalid float32 {text:?}: {err}"),
                )
            })?;
            builder.append_f32(i, v)
        }
        SnapshotColumnKind::Float64 => {
            let v = text.parse::<f64>().map_err(|err| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("column {col}: invalid float64 {text:?}: {err}"),
                )
            })?;
            builder.append_f64(i, v)
        }
        SnapshotColumnKind::Utf8 => builder.append_str(i, text),
        SnapshotColumnKind::Binary => builder.append_bytes(i, text.as_bytes()),
        SnapshotColumnKind::Decimal => {
            let v = skippr_decimal_i128_from_text(text).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("column {col}: invalid decimal {text:?}"),
                )
            })?;
            builder.append_decimal(i, v)
        }
        SnapshotColumnKind::Date32 => {
            let v = chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d").map_err(|err| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("column {col}: invalid date {text:?}: {err}"),
                )
            })?;
            builder.append_date32(i, naive_date_to_date32(v))
        }
        SnapshotColumnKind::TimestampMs => {
            let millis = chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f")
                .ok()
                .or_else(|| {
                    chrono::DateTime::parse_from_rfc3339(text)
                        .ok()
                        .map(|ts| ts.naive_utc())
                })
                .map(naive_datetime_to_millis)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("column {col}: invalid timestamp {text:?}"),
                    )
                })?;
            builder.append_timestamp_ms(i, millis)
        }
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("column {col}: unsupported logical kind {other:?}"),
        )),
    }
}

fn naive_date_to_date32(date: chrono::NaiveDate) -> i32 {
    date.signed_duration_since(chrono::NaiveDate::from_ymd_opt(1970, 1, 1).expect("epoch"))
        .num_days() as i32
}

fn naive_datetime_to_millis(ts: chrono::NaiveDateTime) -> i64 {
    ts.and_utc().timestamp_millis()
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::Int64Array;

    fn encode_numeric(ndigits: i16, weight: i16, sign: u16, digits: &[u16]) -> Vec<u8> {
        let mut raw = Vec::new();
        raw.extend_from_slice(&ndigits.to_be_bytes());
        raw.extend_from_slice(&weight.to_be_bytes());
        raw.extend_from_slice(&sign.to_be_bytes());
        raw.extend_from_slice(&0i16.to_be_bytes());
        for digit in digits {
            raw.extend_from_slice(&digit.to_be_bytes());
        }
        raw
    }

    #[test]
    fn numeric_12_34_uses_weight_not_dscale() {
        // 12.34 → digits [12, 3400], weight 0
        let raw = encode_numeric(2, 0, 0, &[12, 3400]);
        assert_eq!(pg_numeric_i128(&raw).unwrap(), 12_340_000_000);
    }

    #[test]
    fn numeric_negative_fraction_and_zero() {
        // -0.0001 → digit [1], weight -1
        let raw = encode_numeric(1, -1, 0x4000, &[1]);
        assert_eq!(pg_numeric_i128(&raw).unwrap(), -100_000);
        let zero = encode_numeric(0, 0, 0, &[]);
        assert_eq!(pg_numeric_i128(&zero).unwrap(), 0);
    }

    #[test]
    fn numeric_10000_and_nan_fail() {
        // 10000 → digit [1], weight 1
        let raw = encode_numeric(1, 1, 0, &[1]);
        assert_eq!(pg_numeric_i128(&raw).unwrap(), 10_000_000_000_000);
        let nan = encode_numeric(0, 0, 0xC000, &[]);
        assert!(pg_numeric_i128(&nan)
            .unwrap_err()
            .to_string()
            .contains("NaN"));
        let inf = encode_numeric(0, 0, 0xD000, &[]);
        assert!(pg_numeric_i128(&inf)
            .unwrap_err()
            .to_string()
            .contains("Infinity"));
    }

    #[test]
    fn logical_tuple_builds_arrow_ints() {
        let cols = [PgColumn {
            name: "id".into(),
            type_oid: 23,
        }];
        let mut builder = PgArrowBuilder::from_logical_columns(&cols).unwrap();
        builder.append_text_tuple(&[Some("7".into())]).unwrap();
        let batch = builder.finish().unwrap();
        assert_eq!(batch.num_rows(), 1);
        let col = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap();
        assert_eq!(col.value(0), 7);
    }

    #[test]
    fn short_tuple_and_invalid_bool_fail_closed() {
        let cols = [PgColumn {
            name: "id".into(),
            type_oid: 23,
        }];
        let mut builder = PgArrowBuilder::from_logical_columns(&cols).unwrap();
        let err = builder.append_text_tuple(&[]).unwrap_err();
        assert!(err.to_string().contains("tuple has 0 columns"));
        let bool_cols = [PgColumn {
            name: "ok".into(),
            type_oid: 16,
        }];
        let mut builder = PgArrowBuilder::from_logical_columns(&bool_cols).unwrap();
        let err = builder
            .append_text_tuple(&[Some("maybe".into())])
            .unwrap_err();
        assert!(err.to_string().contains("invalid bool"));
    }

    #[test]
    fn invalid_logical_int_fails_closed() {
        let cols = [PgColumn {
            name: "id".into(),
            type_oid: 23,
        }];
        let mut builder = PgArrowBuilder::from_logical_columns(&cols).unwrap();
        let err = builder
            .append_text_tuple(&[Some("not-a-number".into())])
            .unwrap_err();
        assert!(err.to_string().contains("id"));
    }

    #[test]
    fn unknown_type_oid_fails_closed() {
        let cols = [PgColumn {
            name: "id".into(),
            type_oid: 999_999,
        }];
        match PgArrowBuilder::from_logical_columns(&cols) {
            Err(err) => assert!(err.to_string().contains("999999")),
            Ok(_) => panic!("unknown oid must fail closed"),
        }
        let prod = include_str!("arrow_rows.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production source");
        assert!(!prod.contains("_ => SnapshotColumnKind::Utf8"));
        assert!(prod.contains("21 | 23 | 20 | 26"));
        assert!(prod.contains("Option<u32>"));
    }
}
