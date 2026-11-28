use std::io;
use std::sync::Arc;

use arrow::array::{
    ArrayRef, BinaryBuilder, BooleanBuilder, Date32Builder, Decimal128Builder, Float32Builder,
    Float64Builder, Int64Builder, StringBuilder, TimestampMillisecondBuilder, UInt64Builder,
};
use arrow::datatypes::{DataType, Field, Schema, TimeUnit};
use arrow::record_batch::RecordBatch;
use skippr_core::converters::skippr_arrow::{SKIPPR_DECIMAL_PRECISION, SKIPPR_DECIMAL_SCALE};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SnapshotColumnKind {
    Bool,
    Int64,
    UInt64,
    Float32,
    Float64,
    Utf8,
    Binary,
    Decimal,
    Date32,
    TimestampMs,
}

impl SnapshotColumnKind {
    pub fn data_type(self) -> DataType {
        match self {
            Self::Bool => DataType::Boolean,
            Self::Int64 => DataType::Int64,
            Self::UInt64 => DataType::UInt64,
            Self::Float32 => DataType::Float32,
            Self::Float64 => DataType::Float64,
            Self::Utf8 => DataType::Utf8,
            Self::Binary => DataType::Binary,
            Self::Decimal => DataType::Decimal128(SKIPPR_DECIMAL_PRECISION, SKIPPR_DECIMAL_SCALE),
            Self::Date32 => DataType::Date32,
            Self::TimestampMs => DataType::Timestamp(TimeUnit::Millisecond, None),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Bool => "bool",
            Self::Int64 => "int64",
            Self::UInt64 => "uint64",
            Self::Float32 => "float32",
            Self::Float64 => "float64",
            Self::Utf8 => "utf8",
            Self::Binary => "binary",
            Self::Decimal => "decimal",
            Self::Date32 => "date32",
            Self::TimestampMs => "timestamp_ms",
        }
    }
}

#[derive(Clone, Debug)]
pub struct SnapshotColumnSpec {
    pub name: String,
    pub kind: SnapshotColumnKind,
}

impl SnapshotColumnSpec {
    pub fn new(name: impl Into<String>, kind: SnapshotColumnKind) -> Self {
        Self {
            name: name.into(),
            kind,
        }
    }
}

enum SnapshotColumn {
    Bool(BooleanBuilder),
    Int64(Int64Builder),
    UInt64(UInt64Builder),
    Float32(Float32Builder),
    Float64(Float64Builder),
    Utf8(StringBuilder),
    Binary(BinaryBuilder),
    Decimal(Decimal128Builder),
    Date32(Date32Builder),
    TimestampMs(TimestampMillisecondBuilder),
}

impl SnapshotColumn {
    fn new(kind: SnapshotColumnKind) -> io::Result<Self> {
        Ok(match kind {
            SnapshotColumnKind::Bool => Self::Bool(BooleanBuilder::new()),
            SnapshotColumnKind::Int64 => Self::Int64(Int64Builder::new()),
            SnapshotColumnKind::UInt64 => Self::UInt64(UInt64Builder::new()),
            SnapshotColumnKind::Float32 => Self::Float32(Float32Builder::new()),
            SnapshotColumnKind::Float64 => Self::Float64(Float64Builder::new()),
            SnapshotColumnKind::Utf8 => Self::Utf8(StringBuilder::new()),
            SnapshotColumnKind::Binary => Self::Binary(BinaryBuilder::new()),
            SnapshotColumnKind::Decimal => Self::Decimal(
                Decimal128Builder::new()
                    .with_precision_and_scale(SKIPPR_DECIMAL_PRECISION, SKIPPR_DECIMAL_SCALE)
                    .map_err(|err| io::Error::other(err.to_string()))?,
            ),
            SnapshotColumnKind::Date32 => Self::Date32(Date32Builder::new()),
            SnapshotColumnKind::TimestampMs => {
                Self::TimestampMs(TimestampMillisecondBuilder::new())
            }
        })
    }

    fn kind(&self) -> SnapshotColumnKind {
        match self {
            Self::Bool(_) => SnapshotColumnKind::Bool,
            Self::Int64(_) => SnapshotColumnKind::Int64,
            Self::UInt64(_) => SnapshotColumnKind::UInt64,
            Self::Float32(_) => SnapshotColumnKind::Float32,
            Self::Float64(_) => SnapshotColumnKind::Float64,
            Self::Utf8(_) => SnapshotColumnKind::Utf8,
            Self::Binary(_) => SnapshotColumnKind::Binary,
            Self::Decimal(_) => SnapshotColumnKind::Decimal,
            Self::Date32(_) => SnapshotColumnKind::Date32,
            Self::TimestampMs(_) => SnapshotColumnKind::TimestampMs,
        }
    }

    fn append_null(&mut self) {
        match self {
            Self::Bool(b) => b.append_null(),
            Self::Int64(b) => b.append_null(),
            Self::UInt64(b) => b.append_null(),
            Self::Float32(b) => b.append_null(),
            Self::Float64(b) => b.append_null(),
            Self::Utf8(b) => b.append_null(),
            Self::Binary(b) => b.append_null(),
            Self::Decimal(b) => b.append_null(),
            Self::Date32(b) => b.append_null(),
            Self::TimestampMs(b) => b.append_null(),
        }
    }

    fn finish(&mut self) -> ArrayRef {
        match self {
            Self::Bool(b) => Arc::new(b.finish()),
            Self::Int64(b) => Arc::new(b.finish()),
            Self::UInt64(b) => Arc::new(b.finish()),
            Self::Float32(b) => Arc::new(b.finish()),
            Self::Float64(b) => Arc::new(b.finish()),
            Self::Utf8(b) => Arc::new(b.finish()),
            Self::Binary(b) => Arc::new(b.finish()),
            Self::Decimal(b) => Arc::new(b.finish()),
            Self::Date32(b) => Arc::new(b.finish()),
            Self::TimestampMs(b) => Arc::new(b.finish()),
        }
    }
}

pub struct SnapshotRecordBuilder {
    names: Vec<String>,
    columns: Vec<SnapshotColumn>,
    rows: usize,
}

impl SnapshotRecordBuilder {
    pub fn new(specs: Vec<SnapshotColumnSpec>) -> io::Result<Self> {
        if specs.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "snapshot record builder requires columns",
            ));
        }
        let mut names = Vec::with_capacity(specs.len());
        let mut columns = Vec::with_capacity(specs.len());
        for spec in specs {
            names.push(spec.name);
            columns.push(SnapshotColumn::new(spec.kind)?);
        }
        Ok(Self {
            names,
            columns,
            rows: 0,
        })
    }

    pub fn rows(&self) -> usize {
        self.rows
    }

    pub fn len(&self) -> usize {
        self.columns.len()
    }

    pub fn column_name(&self, i: usize) -> io::Result<&str> {
        self.names
            .get(i)
            .map(String::as_str)
            .ok_or_else(|| self.oob(i))
    }

    pub fn finish_row(&mut self) {
        self.rows = self.rows.saturating_add(1);
    }

    pub fn append_null(&mut self, i: usize) -> io::Result<()> {
        self.column_mut(i)?.append_null();
        Ok(())
    }

    pub fn append_bool(&mut self, i: usize, value: bool) -> io::Result<()> {
        self.append_typed(i, SnapshotColumnKind::Bool, |col| {
            if let SnapshotColumn::Bool(b) = col {
                b.append_value(value);
                true
            } else {
                false
            }
        })
    }

    pub fn append_i64(&mut self, i: usize, value: i64) -> io::Result<()> {
        self.append_typed(i, SnapshotColumnKind::Int64, |col| {
            if let SnapshotColumn::Int64(b) = col {
                b.append_value(value);
                true
            } else {
                false
            }
        })
    }

    pub fn append_u64(&mut self, i: usize, value: u64) -> io::Result<()> {
        self.append_typed(i, SnapshotColumnKind::UInt64, |col| {
            if let SnapshotColumn::UInt64(b) = col {
                b.append_value(value);
                true
            } else {
                false
            }
        })
    }

    pub fn append_f32(&mut self, i: usize, value: f32) -> io::Result<()> {
        self.append_typed(i, SnapshotColumnKind::Float32, |col| {
            if let SnapshotColumn::Float32(b) = col {
                b.append_value(value);
                true
            } else {
                false
            }
        })
    }

    pub fn append_f64(&mut self, i: usize, value: f64) -> io::Result<()> {
        self.append_typed(i, SnapshotColumnKind::Float64, |col| {
            if let SnapshotColumn::Float64(b) = col {
                b.append_value(value);
                true
            } else {
                false
            }
        })
    }

    pub fn append_str(&mut self, i: usize, value: &str) -> io::Result<()> {
        self.append_typed(i, SnapshotColumnKind::Utf8, |col| {
            if let SnapshotColumn::Utf8(b) = col {
                b.append_value(value);
                true
            } else {
                false
            }
        })
    }

    pub fn append_bytes(&mut self, i: usize, value: &[u8]) -> io::Result<()> {
        self.append_typed(i, SnapshotColumnKind::Binary, |col| {
            if let SnapshotColumn::Binary(b) = col {
                b.append_value(value);
                true
            } else {
                false
            }
        })
    }

    pub fn append_decimal(&mut self, i: usize, value: i128) -> io::Result<()> {
        self.append_typed(i, SnapshotColumnKind::Decimal, |col| {
            if let SnapshotColumn::Decimal(b) = col {
                b.append_value(value);
                true
            } else {
                false
            }
        })
    }

    pub fn append_date32(&mut self, i: usize, value: i32) -> io::Result<()> {
        self.append_typed(i, SnapshotColumnKind::Date32, |col| {
            if let SnapshotColumn::Date32(b) = col {
                b.append_value(value);
                true
            } else {
                false
            }
        })
    }

    pub fn append_timestamp_ms(&mut self, i: usize, value: i64) -> io::Result<()> {
        self.append_typed(i, SnapshotColumnKind::TimestampMs, |col| {
            if let SnapshotColumn::TimestampMs(b) = col {
                b.append_value(value);
                true
            } else {
                false
            }
        })
    }

    pub fn finish(&mut self) -> io::Result<RecordBatch> {
        if self.rows == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "no snapshot rows to encode",
            ));
        }
        let fields: Vec<Field> = self
            .names
            .iter()
            .zip(self.columns.iter())
            .map(|(name, col)| Field::new(name, col.kind().data_type(), true))
            .collect();
        let arrays: Vec<ArrayRef> = self.columns.iter_mut().map(|col| col.finish()).collect();
        self.rows = 0;
        RecordBatch::try_new(Arc::new(Schema::new(fields)), arrays)
            .map_err(|err| io::Error::other(err.to_string()))
    }

    fn append_typed(
        &mut self,
        i: usize,
        expected: SnapshotColumnKind,
        append: impl FnOnce(&mut SnapshotColumn) -> bool,
    ) -> io::Result<()> {
        let got = match self.columns.get_mut(i) {
            Some(col) => {
                if append(col) {
                    return Ok(());
                }
                col.kind()
            }
            None => return Err(self.oob(i)),
        };
        Err(self.mismatch(i, got, expected))
    }

    fn column_mut(&mut self, i: usize) -> io::Result<&mut SnapshotColumn> {
        let len = self.columns.len();
        self.columns.get_mut(i).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("snapshot column {i} is out of range ({len} columns)"),
            )
        })
    }

    fn oob(&self, i: usize) -> io::Error {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "snapshot column {i} is out of range ({} columns)",
                self.columns.len()
            ),
        )
    }

    fn mismatch(
        &self,
        i: usize,
        got: SnapshotColumnKind,
        expected: SnapshotColumnKind,
    ) -> io::Error {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "column {} is {} not {}",
                self.names.get(i).map(String::as_str).unwrap_or("?"),
                got.name(),
                expected.name()
            ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::{Array, Int64Array, StringArray};

    #[test]
    fn typed_appends_build_a_batch() {
        let mut builder = SnapshotRecordBuilder::new(vec![
            SnapshotColumnSpec::new("id", SnapshotColumnKind::Int64),
            SnapshotColumnSpec::new("name", SnapshotColumnKind::Utf8),
        ])
        .unwrap();
        builder.append_i64(0, 7).unwrap();
        builder.append_str(1, "a").unwrap();
        builder.finish_row();
        builder.append_null(0).unwrap();
        builder.append_str(1, "b").unwrap();
        builder.finish_row();
        let batch = builder.finish().unwrap();
        assert_eq!(batch.num_rows(), 2);
        let ids = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap();
        assert_eq!(ids.value(0), 7);
        assert!(ids.is_null(1));
        let names = batch
            .column(1)
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        assert_eq!(names.value(0), "a");
        assert_eq!(names.value(1), "b");
    }

    #[test]
    fn kind_mismatch_fails_closed() {
        let mut builder = SnapshotRecordBuilder::new(vec![SnapshotColumnSpec::new(
            "id",
            SnapshotColumnKind::Int64,
        )])
        .unwrap();
        let err = builder.append_str(0, "nope").unwrap_err();
        assert!(err.to_string().contains("id"));
        assert!(err.to_string().contains("int64"));
    }

    #[test]
    fn empty_finish_fails_closed() {
        let mut builder = SnapshotRecordBuilder::new(vec![SnapshotColumnSpec::new(
            "id",
            SnapshotColumnKind::Int64,
        )])
        .unwrap();
        assert!(builder.finish().is_err());
    }
}
