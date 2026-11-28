use std::io;
use std::sync::Arc;

use arrow::array::{ArrayRef, BooleanBuilder, Float64Builder, Int64Builder, StringBuilder};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;

#[derive(Clone, Copy)]
enum JsonArrowKind {
    Bool,
    Int64,
    Float64,
    Utf8,
}

impl JsonArrowKind {
    fn from_value(value: &serde_json::Value) -> io::Result<Self> {
        match value {
            serde_json::Value::Bool(_) => Ok(Self::Bool),
            serde_json::Value::Number(n) if n.is_i64() || n.is_u64() => Ok(Self::Int64),
            serde_json::Value::Number(_) => Ok(Self::Float64),
            serde_json::Value::String(_) => Ok(Self::Utf8),
            serde_json::Value::Null => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "MotherDuck JSON null cannot choose a column type",
            )),
            serde_json::Value::Array(_) | serde_json::Value::Object(_) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "MotherDuck JSON nested arrays and objects are not Arrow primitives",
            )),
        }
    }

    fn data_type(&self) -> DataType {
        match self {
            Self::Bool => DataType::Boolean,
            Self::Int64 => DataType::Int64,
            Self::Float64 => DataType::Float64,
            Self::Utf8 => DataType::Utf8,
        }
    }

    fn widen(self, other: Self) -> io::Result<Self> {
        use JsonArrowKind::*;
        match (self, other) {
            (Bool, Bool) => Ok(Bool),
            (Int64, Int64) => Ok(Int64),
            (Float64, Float64) | (Float64, Int64) | (Int64, Float64) => Ok(Float64),
            (Utf8, Utf8) => Ok(Utf8),
            (left, right) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "MotherDuck JSON column mixed {} with {}",
                    left.name(),
                    right.name()
                ),
            )),
        }
    }

    fn name(&self) -> &'static str {
        match self {
            Self::Bool => "boolean",
            Self::Int64 => "int64",
            Self::Float64 => "float64",
            Self::Utf8 => "utf8",
        }
    }
}

/// Frozen JSON→Arrow schema for one MotherDuck query (all snapshot chunks).
#[derive(Clone, Default)]
pub struct JsonTypedEncoder {
    keys: Option<Vec<String>>,
    kinds: Option<Vec<JsonArrowKind>>,
}

impl JsonTypedEncoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn encode(
        &mut self,
        rows: &[serde_json::Map<String, serde_json::Value>],
    ) -> io::Result<RecordBatch> {
        if self.keys.is_none() {
            let (keys, kinds) = infer_json_kinds(rows)?;
            self.keys = Some(keys);
            self.kinds = Some(kinds);
        }
        encode_json_maps(
            self.keys
                .as_ref()
                .ok_or_else(|| io::Error::other("MotherDuck JSON encoder missing frozen keys"))?,
            self.kinds
                .as_ref()
                .ok_or_else(|| io::Error::other("MotherDuck JSON encoder missing frozen types"))?,
            rows,
        )
    }
}

fn infer_json_kinds(
    rows: &[serde_json::Map<String, serde_json::Value>],
) -> io::Result<(Vec<String>, Vec<JsonArrowKind>)> {
    let first = rows.first().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "json objects to Arrow requires rows",
        )
    })?;
    let keys: Vec<String> = first.keys().cloned().collect();
    let mut kinds: Vec<JsonArrowKind> = keys.iter().map(|_| JsonArrowKind::Utf8).collect();
    for (i, key) in keys.iter().enumerate() {
        let mut kind: Option<JsonArrowKind> = None;
        for row in rows {
            match row.get(key) {
                None | Some(serde_json::Value::Null) => {}
                Some(value) => {
                    let next = JsonArrowKind::from_value(value)?;
                    kind = Some(match kind {
                        None => next,
                        Some(cur) => cur.widen(next)?,
                    });
                }
            }
        }
        kinds[i] = kind.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("MotherDuck column {key} has no typed values"),
            )
        })?;
    }
    Ok((keys, kinds))
}

fn encode_json_maps(
    keys: &[String],
    kinds: &[JsonArrowKind],
    rows: &[serde_json::Map<String, serde_json::Value>],
) -> io::Result<RecordBatch> {
    if rows.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "json objects to Arrow requires rows",
        ));
    }
    for row in rows {
        for extra in row.keys() {
            if !keys.iter().any(|known| known == extra) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("MotherDuck JSON extra column {extra} is not in the frozen schema"),
                ));
            }
        }
    }
    let fields: Vec<Field> = keys
        .iter()
        .zip(kinds.iter())
        .map(|(name, kind)| Field::new(name, kind.data_type(), true))
        .collect();
    let mut builders: Vec<JsonCol> = kinds
        .iter()
        .map(JsonCol::new)
        .collect::<io::Result<Vec<_>>>()?;
    for row in rows {
        for (i, key) in keys.iter().enumerate() {
            builders[i].append(row.get(key))?;
        }
    }
    let columns: Vec<ArrayRef> = builders.iter_mut().map(|b| b.finish()).collect();
    RecordBatch::try_new(Arc::new(Schema::new(fields)), columns)
        .map_err(|err| io::Error::other(err.to_string()))
}

enum JsonCol {
    Bool(BooleanBuilder),
    Int64(Int64Builder),
    Float64(Float64Builder),
    Utf8(StringBuilder),
}

impl JsonCol {
    fn new(kind: &JsonArrowKind) -> io::Result<Self> {
        Ok(match kind {
            JsonArrowKind::Bool => Self::Bool(BooleanBuilder::new()),
            JsonArrowKind::Int64 => Self::Int64(Int64Builder::new()),
            JsonArrowKind::Float64 => Self::Float64(Float64Builder::new()),
            JsonArrowKind::Utf8 => Self::Utf8(StringBuilder::new()),
        })
    }

    fn append(&mut self, value: Option<&serde_json::Value>) -> io::Result<()> {
        match value {
            None | Some(serde_json::Value::Null) => {
                self.append_null();
                Ok(())
            }
            Some(v) => self.append_value(v),
        }
    }

    fn append_null(&mut self) {
        match self {
            Self::Bool(b) => b.append_null(),
            Self::Int64(b) => b.append_null(),
            Self::Float64(b) => b.append_null(),
            Self::Utf8(b) => b.append_null(),
        }
    }

    fn append_value(&mut self, value: &serde_json::Value) -> io::Result<()> {
        match self {
            Self::Bool(b) => match value {
                serde_json::Value::Bool(v) => b.append_value(*v),
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "MotherDuck JSON boolean column requires a boolean",
                    ));
                }
            },
            Self::Int64(b) => match value {
                serde_json::Value::Number(n) => {
                    if let Some(v) = n.as_i64() {
                        b.append_value(v);
                    } else if let Some(v) = n.as_u64().filter(|v| *v <= i64::MAX as u64) {
                        b.append_value(v as i64);
                    } else {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "MotherDuck JSON int64 column requires an integer",
                        ));
                    }
                }
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "MotherDuck JSON int64 column requires an integer",
                    ));
                }
            },
            Self::Float64(b) => match value {
                serde_json::Value::Number(n) => {
                    if let Some(v) = n.as_f64() {
                        b.append_value(v);
                    } else {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "MotherDuck JSON float64 column requires a number",
                        ));
                    }
                }
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "MotherDuck JSON float64 column requires a number",
                    ));
                }
            },
            Self::Utf8(b) => match value {
                serde_json::Value::String(s) => b.append_value(s),
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "MotherDuck JSON utf8 column requires a string",
                    ));
                }
            },
        }
        Ok(())
    }

    fn finish(&mut self) -> ArrayRef {
        match self {
            Self::Bool(b) => Arc::new(b.finish()),
            Self::Int64(b) => Arc::new(b.finish()),
            Self::Float64(b) => Arc::new(b.finish()),
            Self::Utf8(b) => Arc::new(b.finish()),
        }
    }
}

/// Incremental parser for `{ "data": [ obj, obj, ... ] }` HTTP JSON envelopes.
pub struct JsonDataArrayDecoder {
    buf: Vec<u8>,
    state: JsonDataState,
}

enum JsonDataState {
    Envelope,
    Array,
    Done,
}

impl Default for JsonDataArrayDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl JsonDataArrayDecoder {
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            state: JsonDataState::Envelope,
        }
    }

    pub fn push(
        &mut self,
        bytes: &[u8],
    ) -> io::Result<Vec<serde_json::Map<String, serde_json::Value>>> {
        self.buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        loop {
            match self.state {
                JsonDataState::Envelope => {
                    if !self.enter_data_array()? {
                        break;
                    }
                }
                JsonDataState::Array => match self.next_array_object()? {
                    Some(map) => out.push(map),
                    None => break,
                },
                JsonDataState::Done => break,
            }
        }
        Ok(out)
    }

    pub fn finish(&mut self) -> io::Result<Vec<serde_json::Map<String, serde_json::Value>>> {
        let rest = self.push(&[])?;
        match self.state {
            JsonDataState::Done => Ok(rest),
            JsonDataState::Envelope if self.buf_is_trivial() => Ok(rest),
            JsonDataState::Array => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "MotherDuck JSON data array ended without a closing bracket",
            )),
            _ => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "MotherDuck JSON body ended before the data array",
            )),
        }
    }

    fn buf_is_trivial(&self) -> bool {
        std::str::from_utf8(&self.buf)
            .map(|s| s.trim().is_empty())
            .unwrap_or(false)
    }

    fn enter_data_array(&mut self) -> io::Result<bool> {
        let Some(open) = find_data_array_start(&self.buf)? else {
            return Ok(false);
        };
        self.buf.drain(..open + 1);
        self.state = JsonDataState::Array;
        Ok(true)
    }

    fn next_array_object(
        &mut self,
    ) -> io::Result<Option<serde_json::Map<String, serde_json::Value>>> {
        skip_ws_and_commas(&mut self.buf);
        if self.buf.is_empty() {
            return Ok(None);
        }
        if self.buf[0] == b']' {
            self.buf.drain(..1);
            skip_ws_and_commas(&mut self.buf);
            self.state = JsonDataState::Done;
            return Ok(None);
        }
        match parse_one_json_value(&self.buf)? {
            None => Ok(None),
            Some((value, n)) => {
                self.buf.drain(..n);
                match value {
                    serde_json::Value::Object(map) => Ok(Some(map)),
                    _ => Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "MotherDuck data array entries must be JSON objects",
                    )),
                }
            }
        }
    }
}

fn skip_ws_and_commas(buf: &mut Vec<u8>) {
    let n = buf
        .iter()
        .take_while(|b| b.is_ascii_whitespace() || **b == b',')
        .count();
    if n > 0 {
        buf.drain(..n);
    }
}

fn find_data_array_start(buf: &[u8]) -> io::Result<Option<usize>> {
    match std::str::from_utf8(buf) {
        Ok(_) => {}
        Err(err) if err.error_len().is_none() => return Ok(None),
        Err(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MotherDuck JSON body is not UTF-8",
            ));
        }
    }
    let mut depth: i32 = 0;
    let mut in_string = false;
    let mut escape = false;
    let mut i = 0usize;
    while i < buf.len() {
        let b = buf[i];
        if in_string {
            if escape {
                escape = false;
            } else if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => {
                if depth == 1 && buf[i..].starts_with(br#""data""#) {
                    let after_key = i + 6;
                    let rest = match std::str::from_utf8(&buf[after_key..]) {
                        Ok(s) => s,
                        Err(_) => return Ok(None),
                    };
                    let trimmed = rest.trim_start();
                    if trimmed.is_empty() {
                        return Ok(None);
                    }
                    if !trimmed.starts_with(':') {
                        i += 1;
                        continue;
                    }
                    let after_colon = trimmed[1..].trim_start();
                    if after_colon.is_empty() {
                        return Ok(None);
                    }
                    if !after_colon.starts_with('[') {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "MotherDuck JSON data field must be an array",
                        ));
                    }
                    let offset = after_key + (rest.len() - after_colon.len());
                    return Ok(Some(offset));
                }
                in_string = true;
            }
            b'{' => depth = depth.saturating_add(1),
            b'}' => depth = depth.saturating_sub(1),
            b'[' => depth = depth.saturating_add(1),
            b']' => depth = depth.saturating_sub(1),
            _ => {}
        }
        i += 1;
    }
    Ok(None)
}

fn parse_one_json_value(input: &[u8]) -> io::Result<Option<(serde_json::Value, usize)>> {
    let Some(n) = complete_json_value_len(input)? else {
        return Ok(None);
    };
    let value: serde_json::Value =
        serde_json::from_slice(&input[..n]).map_err(|err| io::Error::other(err.to_string()))?;
    Ok(Some((value, n)))
}

fn complete_json_value_len(input: &[u8]) -> io::Result<Option<usize>> {
    let mut i = 0usize;
    while i < input.len() && input[i].is_ascii_whitespace() {
        i += 1;
    }
    if i >= input.len() {
        return Ok(None);
    }
    match input[i] {
        b'{' | b'[' => complete_container_len(input, i),
        b'"' => complete_string_len(input, i),
        b't' => complete_literal_len(input, i, b"true"),
        b'f' => complete_literal_len(input, i, b"false"),
        b'n' => complete_literal_len(input, i, b"null"),
        b'-' | b'0'..=b'9' => complete_number_len(input, i),
        other => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("unexpected JSON byte {other}"),
        )),
    }
}

fn complete_literal_len(input: &[u8], start: usize, lit: &[u8]) -> io::Result<Option<usize>> {
    if input.len() < start + lit.len() {
        return Ok(None);
    }
    if &input[start..start + lit.len()] == lit {
        Ok(Some(start + lit.len()))
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid JSON literal",
        ))
    }
}

fn complete_string_len(input: &[u8], start: usize) -> io::Result<Option<usize>> {
    let mut i = start + 1;
    let mut escape = false;
    while i < input.len() {
        let b = input[i];
        if escape {
            escape = false;
        } else if b == b'\\' {
            escape = true;
        } else if b == b'"' {
            return Ok(Some(i + 1));
        }
        i += 1;
    }
    Ok(None)
}

fn complete_number_len(input: &[u8], start: usize) -> io::Result<Option<usize>> {
    let mut i = start + 1;
    while i < input.len() {
        match input[i] {
            b'0'..=b'9' | b'+' | b'-' | b'.' | b'e' | b'E' => i += 1,
            _ => return Ok(Some(i)),
        }
    }
    Ok(None)
}

fn complete_container_len(input: &[u8], start: usize) -> io::Result<Option<usize>> {
    let mut depth: i32 = 0;
    let mut in_string = false;
    let mut escape = false;
    let mut i = start;
    while i < input.len() {
        let b = input[i];
        if in_string {
            if escape {
                escape = false;
            } else if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' | b'[' => depth += 1,
            b'}' | b']' => {
                depth -= 1;
                if depth == 0 {
                    return Ok(Some(i + 1));
                }
            }
            _ => {}
        }
        i += 1;
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::Int64Array;

    #[test]
    fn json_maps_keep_integers_as_int64() {
        let mut row = serde_json::Map::new();
        row.insert("id".into(), serde_json::json!(7));
        row.insert("ok".into(), serde_json::json!(true));
        row.insert("name".into(), serde_json::json!("ada"));
        let batch = JsonTypedEncoder::new().encode(&[row]).unwrap();
        let id = batch.schema().index_of("id").unwrap();
        let ok = batch.schema().index_of("ok").unwrap();
        let name = batch.schema().index_of("name").unwrap();
        assert_eq!(batch.schema().field(id).data_type(), &DataType::Int64);
        assert_eq!(batch.schema().field(ok).data_type(), &DataType::Boolean);
        assert_eq!(batch.schema().field(name).data_type(), &DataType::Utf8);
        let col = batch
            .column(id)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap();
        assert_eq!(col.value(0), 7);
    }

    #[test]
    fn json_maps_reject_mixed_column_types() {
        let mut a = serde_json::Map::new();
        a.insert("id".into(), serde_json::json!(7));
        let mut b = serde_json::Map::new();
        b.insert("id".into(), serde_json::json!("x"));
        let err = JsonTypedEncoder::new().encode(&[a, b]).unwrap_err();
        assert!(err.to_string().contains("mixed"));
    }

    #[test]
    fn json_maps_reject_nested_objects() {
        let mut row = serde_json::Map::new();
        row.insert("payload".into(), serde_json::json!({"k": 1}));
        let err = JsonTypedEncoder::new().encode(&[row]).unwrap_err();
        assert!(err.to_string().contains("nested"));
    }

    #[test]
    fn json_encoder_freezes_schema_across_chunks() {
        let mut encoder = JsonTypedEncoder::new();
        let mut first = serde_json::Map::new();
        first.insert("id".into(), serde_json::json!(1));
        let a = encoder.encode(&[first]).unwrap();
        assert_eq!(
            a.schema()
                .field(a.schema().index_of("id").unwrap())
                .data_type(),
            &DataType::Int64
        );
        let mut second = serde_json::Map::new();
        second.insert("id".into(), serde_json::json!("x"));
        let err = encoder.encode(&[second]).unwrap_err();
        assert!(err.to_string().contains("int64"));
    }

    #[test]
    fn json_encoder_rejects_extra_column_after_freeze() {
        let mut encoder = JsonTypedEncoder::new();
        let mut first = serde_json::Map::new();
        first.insert("id".into(), serde_json::json!(1));
        encoder.encode(&[first]).unwrap();
        let mut second = serde_json::Map::new();
        second.insert("id".into(), serde_json::json!(2));
        second.insert("extra".into(), serde_json::json!(true));
        let err = encoder.encode(&[second]).unwrap_err();
        assert!(err.to_string().contains("extra"));
    }

    #[test]
    fn json_encoder_rejects_scalar_mismatch_after_freeze() {
        let mut encoder = JsonTypedEncoder::new();
        let mut first = serde_json::Map::new();
        first.insert("ok".into(), serde_json::json!(true));
        encoder.encode(&[first]).unwrap();
        let mut second = serde_json::Map::new();
        second.insert("ok".into(), serde_json::json!(1));
        let err = encoder.encode(&[second]).unwrap_err();
        assert!(err.to_string().contains("boolean"));
    }

    #[test]
    fn json_data_array_streams_objects() {
        let mut decoder = JsonDataArrayDecoder::new();
        let mut rows = decoder
            .push(br#"{"sql":"select 1","data":[{"id":1},"#)
            .unwrap();
        rows.extend(decoder.push(br#"{"id":2}]}"#).unwrap());
        rows.extend(decoder.finish().unwrap());
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["id"], 1);
        assert_eq!(rows[1]["id"], 2);
    }

    #[test]
    fn json_data_array_ignores_data_inside_sql_string() {
        let mut decoder = JsonDataArrayDecoder::new();
        let rows = decoder
            .push(br#"{"sql":"select \"data\": 1","data":[{"id":3}]}"#)
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["id"], 3);
    }

    #[test]
    fn json_data_array_waits_for_split_utf8() {
        let mut decoder = JsonDataArrayDecoder::new();
        let mut first = br#"{"data":[{"n":""#.to_vec();
        first.push(0xc3);
        assert!(decoder.push(&first).unwrap().is_empty());
        let mut second = vec![0xa9];
        second.extend_from_slice(br#""}]}"#);
        let rows = decoder.push(&second).unwrap();
        let rest = decoder.finish().unwrap();
        let mut all = rows;
        all.extend(rest);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0]["n"], "é");
    }

    #[test]
    fn json_encoder_rejects_all_null_column() {
        let mut row = serde_json::Map::new();
        row.insert("id".into(), serde_json::Value::Null);
        let err = JsonTypedEncoder::new().encode(&[row]).unwrap_err();
        assert!(err.to_string().contains("no typed values"));
    }

    #[test]
    fn json_encoder_keeps_decimal_looking_strings_as_utf8() {
        let mut row = serde_json::Map::new();
        row.insert("amt".into(), serde_json::Value::String("12.34".into()));
        let batch = JsonTypedEncoder::new().encode(&[row]).unwrap();
        assert_eq!(batch.schema().field(0).data_type(), &DataType::Utf8);
        let prod = include_str!("json_arrow.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production source");
        assert!(!prod.contains("looks_like_decimal"));
        assert!(!prod.contains("JsonArrowKind::Decimal"));
    }
}
