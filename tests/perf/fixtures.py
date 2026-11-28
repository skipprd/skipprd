"""Consistent-schema NDJSON for exact-Arrow, plus nested JSON for the slow path."""

from __future__ import annotations

import json
import os
import shutil
import subprocess
from pathlib import Path
from typing import Any


def exact_arrow_record(index: int) -> dict[str, Any]:
    return {"id": index, "name": f"user_{index}", "amount": index * 10}


def exact_arrow_ts_record(index: int) -> dict[str, Any]:
    record = exact_arrow_record(index)
    record["occurred_at"] = "2024-01-15T12:34:56Z"
    return record


def exact_arrow_merge_record(index: int) -> dict[str, Any]:
    record = exact_arrow_record(index)
    record["amount_string"] = str(record["amount"])
    return record


def nested_flatten_record(index: int) -> dict[str, Any]:
    return {
        "id": index,
        "user": {"name": f"user_{index}"},
        "amount": index * 10,
    }


def site_lookup_hit_record(index: int) -> dict[str, Any]:
    record = exact_arrow_record(index)
    record["device_id"] = "dev-1"
    record["event_time"] = 0
    return record


def site_lookup_record(index: int) -> dict[str, Any]:
    record = exact_arrow_record(index)
    if index % 3 == 1:
        record["device_id"] = "dev-1"
        record["event_time"] = 0 if index % 2 else 100
    elif index % 3 == 2:
        record["truck"] = {"id": "asset-9"}
    return record


def is_exact_arrow_eligible_record(record: dict[str, Any], flatten: bool) -> bool:
    if flatten:
        return False
    for value in record.values():
        if isinstance(value, (dict, list)):
            return False
    return True


def expected_amount_sum(rows: int) -> int:
    return 10 * rows * (rows + 1) // 2


def _factory(kind: str):
    factories = {
        "exact_arrow": exact_arrow_record,
        "exact_arrow_ts": exact_arrow_ts_record,
        "exact_arrow_merge": exact_arrow_merge_record,
        "nested_flatten": nested_flatten_record,
        "site_lookup": site_lookup_record,
        "site_lookup_hit": site_lookup_hit_record,
    }
    factory = factories.get(kind)
    if factory is None:
        raise ValueError(f"unknown fixture kind {kind!r}")
    return factory


def write_ndjson(path: Path, kind: str, rows: int, *, start: int = 1) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    factory = _factory(kind)
    with path.open("w", encoding="utf-8") as handle:
        for index in range(start, start + rows):
            handle.write(json.dumps(factory(index), separators=(",", ":")) + "\n")
    return path


def write_csv(path: Path, kind: str, rows: int) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    factory = _factory(kind)
    with path.open("w", encoding="utf-8") as handle:
        handle.write("id,name,amount\n")
        for index in range(1, rows + 1):
            record = factory(index)
            handle.write(f"{record['id']},{record['name']},{record['amount']}\n")
    return path


def write_json_array(path: Path, kind: str, rows: int) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    factory = _factory(kind)
    payload = [factory(index) for index in range(1, rows + 1)]
    path.write_text(json.dumps(payload, separators=(",", ":")), encoding="utf-8")
    return path


def write_insert_sql(path: Path, rows: int) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    lines = [
        "CREATE TABLE events (id BIGINT, name VARCHAR, amount BIGINT);",
    ]
    for index in range(1, rows + 1):
        record = exact_arrow_record(index)
        name = str(record["name"]).replace("'", "''")
        lines.append(
            f"INSERT INTO events VALUES ({record['id']}, '{name}', {record['amount']});"
        )
    path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    return path


def source_ext(fmt: str) -> str:
    if fmt in {"json", "ndjson"}:
        return "json"
    if fmt in {"csv", "avro", "parquet"}:
        return fmt
    raise ValueError(f"unknown fixture format {fmt!r}")


def _duckdb_bin() -> str:
    found = shutil.which("duckdb")
    if found:
        return found
    home = Path.home() / ".duckdb" / "cli" / "latest" / "duckdb"
    if home.is_file():
        return str(home)
    raise ValueError("duckdb CLI is required to write parquet fixtures")


def write_parquet(path: Path, kind: str, rows: int, *, start: int = 1) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    ndjson = path.with_suffix(".ndjson")
    write_ndjson(ndjson, kind, rows, start=start)
    subprocess.run(
        [
            _duckdb_bin(),
            "-c",
            "COPY (SELECT * FROM read_ndjson_auto('"
            + str(ndjson)
            + "')) TO '"
            + str(path)
            + "' (FORMAT PARQUET)",
        ],
        check=True,
        capture_output=True,
        text=True,
    )
    ndjson.unlink(missing_ok=True)
    return path


def encode_avro_long(value: int) -> bytes:
    zigzag = (value << 1) ^ (value >> 63)
    out = bytearray()
    while zigzag > 0x7F:
        out.append((zigzag & 0x7F) | 0x80)
        zigzag >>= 7
    out.append(zigzag)
    return bytes(out)


def encode_avro_bytes(payload: bytes) -> bytes:
    return encode_avro_long(len(payload)) + payload


def encode_avro_string(text: str) -> bytes:
    return encode_avro_bytes(text.encode("utf-8"))


EXACT_ARROW_AVRO_SCHEMA = json.dumps(
    {
        "type": "record",
        "name": "Row",
        "fields": [
            {"name": "id", "type": ["null", "long"], "default": None},
            {"name": "name", "type": ["null", "string"], "default": None},
            {"name": "amount", "type": ["null", "long"], "default": None},
        ],
    },
    separators=(",", ":"),
)


def encode_exact_arrow_avro_row(record: dict[str, Any]) -> bytes:
    # Union branch 1 is the non-null type in ["null", T].
    return (
        encode_avro_long(1)
        + encode_avro_long(int(record["id"]))
        + encode_avro_long(1)
        + encode_avro_string(str(record["name"]))
        + encode_avro_long(1)
        + encode_avro_long(int(record["amount"]))
    )


def encode_avro_ocf_bytes(kind: str, rows: int, *, start: int = 1) -> bytes:
    """One Object Container File of exact-Arrow rows. Same codec File/S3/Kafka `format: avro` ingest uses."""
    if kind != "exact_arrow":
        raise ValueError(f"avro fixtures are exact_arrow only, got {kind!r}")
    factory = _factory(kind)
    body = b"".join(
        encode_exact_arrow_avro_row(factory(index)) for index in range(start, start + rows)
    )
    sync = os.urandom(16)
    meta = (
        encode_avro_long(2)
        + encode_avro_string("avro.schema")
        + encode_avro_bytes(EXACT_ARROW_AVRO_SCHEMA.encode("utf-8"))
        + encode_avro_string("avro.codec")
        + encode_avro_bytes(b"null")
        + encode_avro_long(0)
    )
    header = b"Obj\x01" + meta + sync
    block = encode_avro_long(rows) + encode_avro_long(len(body)) + body + sync
    return header + block


def write_avro_ocf(path: Path, kind: str, rows: int, *, start: int = 1) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(encode_avro_ocf_bytes(kind, rows, start=start))
    return path


def kafka_payload_bytes(fmt: str, record: dict[str, Any]) -> bytes:
    if fmt == "json":
        return json.dumps(record, separators=(",", ":")).encode("utf-8")
    if fmt == "debezium_json":
        return json.dumps(debezium_create_envelope(record), separators=(",", ":")).encode("utf-8")
    if fmt == "avro":
        return encode_avro_ocf_bytes("exact_arrow", 1, start=int(record["id"]))
    raise ValueError(f"unknown kafka fixture format {fmt!r}")


def debezium_create_envelope(record: dict[str, Any], *, ts_ms: int = 0) -> dict[str, Any]:
    return {
        "op": "c",
        "after": record,
        "before": None,
        "source": {
            "version": "1",
            "connector": "skippr",
            "name": "perf",
            "ts_ms": ts_ms,
            "db": "",
            "schema": "public",
            "table": "perf_cell",
            "txId": None,
        },
        "ts_ms": ts_ms,
    }


def write_records(path: Path, kind: str, rows: int, *, fmt: str, start: int = 1) -> Path:
    if fmt in {"json", "ndjson"}:
        return write_ndjson(path, kind, rows, start=start)
    if fmt == "csv":
        return write_csv(path, kind, rows)
    if fmt == "json_array":
        return write_json_array(path, kind, rows)
    if fmt == "avro":
        return write_avro_ocf(path, kind, rows, start=start)
    if fmt == "parquet":
        return write_parquet(path, kind, rows, start=start)
    raise ValueError(f"unknown fixture format {fmt!r}")
