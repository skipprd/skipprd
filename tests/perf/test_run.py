#!/usr/bin/env python3
from __future__ import annotations

import json
import re
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

HARNESS_DIR = Path(__file__).resolve().parent
REPO_ROOT = HARNESS_DIR.parents[1]
sys.path.insert(0, str(HARNESS_DIR))

from catalog import (  # noqa: E402
    OUT_OF_SUITE,
    SCENARIO_KINDS,
    load_catalog,
    required_perf_for,
    scenario_ids,
    validate_scenario_asserts,
)
from fixtures import (  # noqa: E402
    EXACT_ARROW_AVRO_SCHEMA,
    encode_avro_ocf_bytes,
    exact_arrow_record,
    is_exact_arrow_eligible_record,
    kafka_payload_bytes,
    nested_flatten_record,
    source_ext,
    write_avro_ocf,
)
from parse import PREFIX, PerfParseError, missing_phases, parse_perf_events  # noqa: E402


class PerfCatalogTests(unittest.TestCase):
    def test_postgres_cdc_is_out_of_the_perf_matrix(self) -> None:
        ids = scenario_ids()
        self.assertNotIn("cdc-postgres-skipprlake", ids)
        workflow = (REPO_ROOT / ".github" / "workflows" / "skippr-regression.yml").read_text(encoding="utf-8")
        self.assertNotIn("cdc-postgres-skipprlake", workflow)
        self.assertNotIn("cdc_postgres_skipprlake", (HARNESS_DIR / "run.py").read_text(encoding="utf-8"))

    def test_catalog_includes_a_and_b_and_excludes_import(self) -> None:
        catalog = load_catalog()
        ids = scenario_ids(catalog)
        self.assertIn("ingest-a-duckdb", ids)
        self.assertIn("ingest-a-skipprlake", ids)
        self.assertIn("copy-b-json-json", ids)
        self.assertIn("ingest-json-parquet", ids)
        joined = " ".join(ids).lower()
        for banned in OUT_OF_SUITE:
            self.assertNotIn(banned, joined)
        text = (HARNESS_DIR / "catalog.yaml").read_text(encoding="utf-8").lower()
        self.assertIn("wal leftover import is out of suite", text)
        self.assertNotRegex(text, r"(?m)^  import:")
        self.assertNotIn("ingest-ops-", text)
        self.assertNotIn("q-ops-", text)
        self.assertNotIn("ingest-aggregates-", text)

    def test_smoke_group_is_a_and_b(self) -> None:
        catalog = load_catalog()
        smoke = [
            name
            for name, spec in catalog["scenarios"].items()
            if spec.get("group") == "smoke"
            and spec["kind"] not in {"query_after_ingest", "query_after_cdc"}
        ]
        self.assertEqual(
            sorted(smoke),
            [
                "copy-b-json-json",
                "duckdb-csv",
                "duckdb-ndjson",
                "ingest-a-duckdb",
                "ingest-a-skipprlake",
                "ingest-csv-duckdb",
                "ingest-json-parquet",
            ],
        )

    def test_duckdb_ingest_baselines_cover_fast_and_slow_patterns(self) -> None:
        catalog = load_catalog()
        fast = catalog["scenarios"]["duckdb-ndjson"]
        csv_fast = catalog["scenarios"]["duckdb-csv"]
        nested = catalog["scenarios"]["duckdb-json-array"]
        inserts = catalog["scenarios"]["duckdb-insert-values"]
        skipprd_csv = catalog["scenarios"]["ingest-csv-duckdb"]
        self.assertEqual(fast["kind"], "duckdb_ingest")
        self.assertEqual(fast["duckdb_pattern"], "ndjson")
        self.assertEqual(csv_fast["duckdb_pattern"], "csv")
        self.assertEqual(nested["duckdb_pattern"], "json_array")
        self.assertEqual(inserts["duckdb_pattern"], "insert_values")
        self.assertEqual(skipprd_csv["kind"], "ingest")
        self.assertEqual(skipprd_csv["source_format"], "csv")
        self.assertEqual(skipprd_csv["sink"], "duckdb")
        csv_lake = catalog["scenarios"]["ingest-csv-skipprlake"]
        self.assertEqual(csv_lake["kind"], "ingest")
        self.assertEqual(csv_lake["source_format"], "csv")
        self.assertEqual(csv_lake["sink"], "skipprlake")
        avro_duck = catalog["scenarios"]["ingest-avro-duckdb"]
        self.assertEqual(avro_duck["source_format"], "avro")
        self.assertEqual(avro_duck["sink"], "duckdb")
        self.assertGreaterEqual(int(fast.get("rows") or 0), 100000)
        self.assertGreaterEqual(int(csv_fast.get("rows") or 0), 100000)
        self.assertLess(int(inserts.get("rows") or 0), int(fast.get("rows") or 0))
        workflow = (REPO_ROOT / ".github" / "workflows" / "skippr-regression.yml").read_text(encoding="utf-8")
        for name in (
            "duckdb-ndjson",
            "duckdb-csv",
            "duckdb-json-array",
            "duckdb-insert-values",
            "ingest-csv-duckdb",
        ):
            self.assertIn(name, workflow)
            self.assertTrue((catalog["scenarios"][name].get("asserts") or {}).get("row_count"))

    def test_ingest_json_parquet_is_stable_schema_file_ingest(self) -> None:
        catalog = load_catalog()
        spec = catalog["scenarios"]["ingest-json-parquet"]
        self.assertEqual(spec["kind"], "ingest")
        self.assertEqual(spec["sink"], "file")
        self.assertEqual(spec["sink_format"], "parquet")
        self.assertEqual(spec["fixture"], "exact_arrow_ts")
        asserts = spec.get("asserts") or {}
        self.assertTrue(asserts.get("exact_arrow_eq_total"))
        self.assertEqual(int(asserts["exact_fallback_rows"]), 0)
        self.assertTrue(asserts.get("bronze_count"))
        self.assertTrue(asserts.get("amount_sum"))
        phases = required_perf_for(catalog, spec)
        for phase in (
            "ingest_profile",
            "plugin_ipc",
            "sync",
            "wal_persist",
            "wal_compact",
            "wal_reclaim",
        ):
            self.assertIn(phase, phases)
        workflow = (REPO_ROOT / ".github" / "workflows" / "skippr-regression.yml").read_text(encoding="utf-8")
        self.assertIn("ingest-json-parquet", workflow)
        self.assertRegex(
            workflow,
            r"- scenario: ingest-json-parquet\n\s+profile: flamegraph",
        )

    def test_file_s3_kafka_format_matrix_covers_json_csv_avro(self) -> None:
        catalog = load_catalog()
        expected = {
            ("ingest-csv-skipprlake", "ingest", "csv", "skipprlake"),
            ("ingest-avro-duckdb", "ingest", "avro", "duckdb"),
            ("ingest-avro-skipprlake", "ingest", "avro", "skipprlake"),
            ("ingest-s3-skipprlake", "ingest_s3", "json", "skipprlake"),
            ("ingest-s3-duckdb", "ingest_s3", "json", "duckdb"),
            ("ingest-s3-csv-duckdb", "ingest_s3", "csv", "duckdb"),
            ("ingest-s3-csv-skipprlake", "ingest_s3", "csv", "skipprlake"),
            ("ingest-s3-avro-duckdb", "ingest_s3", "avro", "duckdb"),
            ("ingest-s3-avro-skipprlake", "ingest_s3", "avro", "skipprlake"),
            ("ingest-kafka-json-duckdb", "ingest_kafka", "json", "duckdb"),
            ("ingest-kafka-avro-duckdb", "ingest_kafka", "avro", "duckdb"),
            ("ingest-kafka-debezium-json-duckdb", "ingest_kafka", "debezium_json", "duckdb"),
            ("ingest-parquet-duckdb", "ingest", "parquet", "duckdb"),
            ("ingest-parquet-skipprlake", "ingest", "parquet", "skipprlake"),
            ("ingest-parquet-clickhouse", "ingest", "parquet", "clickhouse"),
        }
        for name, kind, fmt, sink in expected:
            spec = catalog["scenarios"][name]
            self.assertEqual(spec["kind"], kind, name)
            self.assertEqual(spec["source_format"], fmt, name)
            self.assertEqual(spec["sink"], sink, name)
            self.assertNotEqual(spec.get("group"), "smoke", name)
            asserts = spec.get("asserts") or {}
            self.assertTrue(asserts.get("bronze_count"), name)
            self.assertTrue(asserts.get("amount_sum"), name)
        runner = (HARNESS_DIR / "run.py").read_text(encoding="utf-8")
        self.assertIn('kind == "ingest_s3"', runner)
        self.assertIn('kind == "ingest_kafka"', runner)
        self.assertNotIn("ingest_s3_skipprlake", runner)
        workflow = (REPO_ROOT / ".github" / "workflows" / "skippr-regression.yml").read_text(encoding="utf-8")
        self.assertIn("skippr-plugin-data-source-kafka", workflow)
        self.assertIn("skippr-plugin-data-sink-kafka", workflow)
        self.assertIn("skippr-plugin-data-sink-clickhouse", workflow)

    def test_snapshot_ingest_cells_cover_clickhouse_kafka_and_postgres(self) -> None:
        catalog = load_catalog()
        json_ch = catalog["scenarios"]["ingest-a-clickhouse"]
        self.assertEqual(json_ch["kind"], "ingest")
        self.assertEqual(json_ch["sink"], "clickhouse")
        self.assertEqual(json_ch.get("requires"), "docker")
        self.assertNotEqual(json_ch.get("group"), "smoke")
        kafka_sink = catalog["scenarios"]["ingest-file-kafka"]
        self.assertEqual(kafka_sink["kind"], "ingest")
        self.assertEqual(kafka_sink["sink"], "kafka")
        self.assertEqual(kafka_sink["fixture"], "exact_arrow_ts")
        self.assertEqual(kafka_sink.get("requires"), "docker")
        pg_lake = catalog["scenarios"]["ingest-pg-snapshot-skipprlake"]
        self.assertEqual(pg_lake["kind"], "ingest_pg_snapshot")
        self.assertEqual(pg_lake["sink"], "skipprlake")
        pg_ch = catalog["scenarios"]["ingest-pg-snapshot-clickhouse"]
        self.assertEqual(pg_ch["kind"], "ingest_pg_snapshot")
        self.assertEqual(pg_ch["sink"], "clickhouse")
        runner = (HARNESS_DIR / "run.py").read_text(encoding="utf-8")
        self.assertIn('kind == "ingest_pg_snapshot"', runner)
        self.assertIn("cdc_mode: snapshot", runner)
        self.assertIn("Clickhouse:", runner)
        self.assertNotIn("bitnami/kafka:3.7", runner)
        self.assertIn("bitnamilegacy/kafka:3.7", runner)
        self.assertIn("CLICKHOUSE_SKIP_USER_SETUP=1", runner)
        self.assertNotIn("api_version_auto_timeout_ms", runner)
        workflow = (REPO_ROOT / ".github" / "workflows" / "skippr-regression.yml").read_text(
            encoding="utf-8"
        )
        for name in (
            "ingest-a-clickhouse",
            "ingest-file-kafka",
            "ingest-pg-snapshot-skipprlake",
            "ingest-pg-snapshot-clickhouse",
            "ingest-parquet-duckdb",
        ):
            self.assertIn(name, workflow)
        self.assertRegex(
            workflow,
            r"- scenario: ingest-parquet-duckdb\n\s+profile: flamegraph",
        )
        self.assertRegex(
            workflow,
            r"- scenario: ingest-a-clickhouse\n\s+profile: flamegraph",
        )
        self.assertRegex(
            workflow,
            r"- scenario: ingest-file-kafka\n\s+profile: flamegraph",
        )

    def test_every_scenario_has_typed_kind_and_requires_sync(self) -> None:
        catalog = load_catalog()
        for name, spec in catalog["scenarios"].items():
            self.assertIn(spec["kind"], SCENARIO_KINDS, name)
            phases = required_perf_for(catalog, spec)
            self.assertIn("sync", phases, name)
            self.assertTrue(phases, name)

    def test_linux_profile_rows_outweigh_plugin_spawn(self) -> None:
        catalog = load_catalog()
        defaults = catalog["defaults"]
        self.assertGreaterEqual(int(defaults["linux_rows"]), 50000)
        for name in (
            "ingest-a-duckdb",
            "copy-b-json-json",
            "ingest-json-parquet",
            "ingest-sql-compose-duckdb",
            "ingest-sql-compose-stream-duckdb",
            "ingest-create-table-both-duckdb",
            "ingest-create-table-both-stream-duckdb",
            "ingest-migrate-rename-duckdb",
            "ingest-migrate-rename-stream-duckdb",
            "ingest-slow-flatten-duckdb",
        ):
            spec = catalog["scenarios"][name]
            rows = int(spec.get("linux_rows", defaults["linux_rows"]))
            self.assertGreaterEqual(rows, 50000, name)

    def test_linux_matrix_uses_linux_scale(self) -> None:
        text = (REPO_ROOT / ".github" / "workflows" / "skippr-regression.yml").read_text(encoding="utf-8")
        matrix = text.split("\n  linux_matrix:")[1].split("\n  build_linux_profile:")[0]
        self.assertIn("scale: linux", matrix)
        self.assertNotIn("scale: ci", matrix)
        profile = text.split("\n  linux_profile:")[1].split("\n  linux_analyze:")[0]
        self.assertIn("scale: linux", profile)
        self.assertNotIn("scale: ci", profile)

    def test_file_once_batch_holds_linux_rows(self) -> None:
        catalog = load_catalog()
        linux_rows = int(catalog["defaults"]["linux_rows"])
        source = Path(HARNESS_DIR / "run.py").read_text(encoding="utf-8")
        marker = "source_kind == \"File\""
        block = source.split(marker, 1)[1].split("elif source_kind", 1)[0]
        match = re.search(r"batch_size_bytes:\s*(\d+)", block)
        self.assertIsNotNone(match, "File source YAML must set batch_size_bytes")
        self.assertGreaterEqual(
            int(match.group(1)),
            linux_rows * 200,
            "File --once only emits one plugin batch; it must hold linux_rows",
        )

    def test_ingest_a_requires_wal_and_exact_arrow_phases(self) -> None:
        catalog = load_catalog()
        for name in ("ingest-a-duckdb", "ingest-a-skipprlake"):
            phases = required_perf_for(catalog, catalog["scenarios"][name])
            for phase in (
                "ingest_profile",
                "plugin_ipc",
                "sync",
                "wal_persist",
                "wal_compact",
                "wal_reclaim",
            ):
                self.assertIn(phase, phases, f"{name} missing {phase}")

    def test_unknown_catalog_assert_is_rejected(self) -> None:
        with self.assertRaises(ValueError):
            validate_scenario_asserts("x", {"asserts": {"min_sync_event": 12}})

    def test_copy_identity_assert_is_catalogued(self) -> None:
        catalog = load_catalog()
        for name in ("copy-b-json-json", "copy-stdin-file", "copy-socket-file"):
            self.assertTrue((catalog["scenarios"][name].get("asserts") or {}).get("identity"), name)

    def test_copy_b_requires_copy_profile_phases(self) -> None:
        catalog = load_catalog()
        for name in ("copy-b-json-json", "copy-stdin-file", "copy-socket-file"):
            phases = required_perf_for(catalog, catalog["scenarios"][name])
            self.assertIn("copy_profile", phases, name)
            self.assertIn("copy_ingest", phases, name)

    def test_count_jsonl_reads_gzip_identity_objects(self) -> None:
        import gzip

        from run import count_jsonl

        with tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp) / "ns" / "part.jsonl.gz"
            dest.parent.mkdir(parents=True)
            dest.write_bytes(gzip.compress(b'{"id":1}\n{"id":2}\n'))
            rows, ids = count_jsonl(Path(tmp))
        self.assertEqual(rows, 2)
        self.assertEqual(ids, {"1", "2"})

    def test_count_jsonl_still_reads_plain_jsonl(self) -> None:
        from run import count_jsonl

        with tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp) / "ns" / "part.jsonl"
            dest.parent.mkdir(parents=True)
            dest.write_text('{"id":1}\n{"id":2}\n', encoding="utf-8")
            rows, ids = count_jsonl(Path(tmp))
        self.assertEqual(rows, 2)
        self.assertEqual(ids, {"1", "2"})

    def test_socket_copy_caps_once_idle_timeout(self) -> None:
        source = Path(HARNESS_DIR / "run.py").read_text(encoding="utf-8")
        fn = source.split("def run_copy_socket", 1)[1].split("\ndef ", 1)[0]
        self.assertIn("SKIPPR_RUNTIME_ONCE_IDLE_TIMEOUT_SECONDS", fn)

    def test_wrap_cells_require_sync_and_wal_persist_per_matrix(self) -> None:
        catalog = load_catalog()
        for name in ("copy-format-matrix", "copy-s3-file", "copy-file-s3", "copy-s3-s3"):
            spec = catalog["scenarios"][name]
            phases = required_perf_for(catalog, spec)
            self.assertEqual(phases, ["sync", "wal_persist"], name)
            asserts = spec.get("asserts") or {}
            self.assertGreaterEqual(int(asserts["min_sync_events"]), 12, name)
            self.assertGreaterEqual(int(asserts["min_wal_persist_events"]), 12, name)


class PerfFixtureTests(unittest.TestCase):
    def test_exact_arrow_fixture_is_eligible(self) -> None:
        record = exact_arrow_record(1)
        self.assertTrue(is_exact_arrow_eligible_record(record, flatten=False))
        self.assertFalse(is_exact_arrow_eligible_record(record, flatten=True))

    def test_flatten_fixture_is_not_eligible(self) -> None:
        record = nested_flatten_record(1)
        self.assertFalse(is_exact_arrow_eligible_record(record, flatten=False))
        self.assertFalse(is_exact_arrow_eligible_record(record, flatten=True))
        self.assertIsInstance(record["user"], dict)

    def test_timestamp_fixture_stays_flat_and_carries_rfc3339(self) -> None:
        from fixtures import exact_arrow_ts_record, write_ndjson

        record = exact_arrow_ts_record(3)
        self.assertTrue(is_exact_arrow_eligible_record(record, flatten=False))
        self.assertEqual(record["occurred_at"], "2024-01-15T12:34:56Z")
        self.assertEqual(record["id"], 3)
        self.assertEqual(record["amount"], 30)
        with tempfile.TemporaryDirectory() as tmp:
            path = write_ndjson(Path(tmp) / "events.json", "exact_arrow_ts", 2)
            lines = path.read_text(encoding="utf-8").splitlines()
        self.assertEqual(len(lines), 2)
        self.assertIn("2024-01-15T12:34:56Z", lines[0])

    def test_csv_and_json_array_and_insert_sql_are_generated_not_checked_in(self) -> None:
        from fixtures import write_csv, write_insert_sql, write_json_array

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            csv_path = write_csv(root / "events.csv", "exact_arrow", 3)
            array_path = write_json_array(root / "events.json", "nested_flatten", 2)
            sql_path = write_insert_sql(root / "insert.sql", 2)
            csv_text = csv_path.read_text(encoding="utf-8")
            array = json.loads(array_path.read_text(encoding="utf-8"))
            sql = sql_path.read_text(encoding="utf-8")
        self.assertIn("id,name,amount", csv_text)
        self.assertIn("user_3", csv_text)
        self.assertEqual(len(array), 2)
        self.assertIsInstance(array[0]["user"], dict)
        self.assertIn("INSERT INTO events VALUES", sql)
        self.assertEqual(sql.count("INSERT INTO events VALUES"), 2)
        fixtures_dir = HARNESS_DIR / "testdata"
        self.assertFalse(fixtures_dir.exists())

    def test_avro_ocf_is_object_container_file_of_exact_arrow_rows(self) -> None:
        self.assertEqual(source_ext("avro"), "avro")
        self.assertEqual(source_ext("json"), "json")
        self.assertEqual(source_ext("parquet"), "parquet")
        payload = encode_avro_ocf_bytes("exact_arrow", 3)
        self.assertTrue(payload.startswith(b"Obj\x01"))
        self.assertIn(EXACT_ARROW_AVRO_SCHEMA.encode("utf-8"), payload)
        with tempfile.TemporaryDirectory() as tmp:
            path = write_avro_ocf(Path(tmp) / "events.avro", "exact_arrow", 2)
            self.assertEqual(path.read_bytes()[:4], b"Obj\x01")
        json_msg = kafka_payload_bytes("json", exact_arrow_record(1))
        self.assertEqual(json_msg, b'{"id":1,"name":"user_1","amount":10}')
        envelope = kafka_payload_bytes("debezium_json", exact_arrow_record(1))
        self.assertIn(b'"op":"c"', envelope)
        self.assertIn(b'"after"', envelope)
        avro_msg = kafka_payload_bytes("avro", exact_arrow_record(4))
        self.assertTrue(avro_msg.startswith(b"Obj\x01"))


class FileParquetYamlTests(unittest.TestCase):
    def test_ingest_file_sink_writes_parquet_format(self) -> None:
        from run import write_skippr_yml

        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "skippr.yml"
            write_skippr_yml(
                path,
                kind="ingest",
                source_kind="File",
                source_path="/src",
                sink="file",
                warehouse=None,
                flatten=False,
                extra_source={"output_dir": "/out", "format": "parquet"},
            )
            text = path.read_text(encoding="utf-8")
        self.assertIn("format: parquet", text)
        self.assertIn("output_dir: /out", text)
        self.assertNotIn("type: copy", text)
        self.assertNotIn("schema_sink:", text)

    def test_csv_file_source_writes_csv_format(self) -> None:
        from run import write_skippr_yml

        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "skippr.yml"
            write_skippr_yml(
                path,
                kind="ingest",
                source_kind="File",
                source_path="/src",
                sink="duckdb",
                warehouse=Path("/warehouse"),
                flatten=False,
                extra_source={"source_format": "csv"},
            )
            text = path.read_text(encoding="utf-8")
        self.assertIn("format: csv", text)
        self.assertIn("path: /src", text)

    def test_avro_file_and_s3_and_kafka_write_format(self) -> None:
        from run import write_skippr_yml

        with tempfile.TemporaryDirectory() as tmp:
            file_yml = Path(tmp) / "file.yml"
            write_skippr_yml(
                file_yml,
                kind="ingest",
                source_kind="File",
                source_path="/src",
                sink="duckdb",
                warehouse=Path("/warehouse"),
                flatten=False,
                extra_source={"source_format": "avro"},
            )
            s3_yml = Path(tmp) / "s3.yml"
            write_skippr_yml(
                s3_yml,
                kind="ingest",
                source_kind="S3",
                source_path="",
                sink="skipprlake",
                warehouse=Path("/warehouse"),
                flatten=False,
                extra_source={
                    "s3_bucket": "b",
                    "s3_prefix": "p/",
                    "endpoint_url": "https://example",
                    "source_format": "csv",
                },
            )
            kafka_yml = Path(tmp) / "kafka.yml"
            write_skippr_yml(
                kafka_yml,
                kind="ingest",
                source_kind="Kafka",
                source_path="",
                sink="duckdb",
                warehouse=Path("/warehouse"),
                flatten=False,
                extra_source={
                    "brokers": "127.0.0.1:19092",
                    "topic": "events",
                    "group_id": "g",
                    "source_format": "debezium_json",
                },
            )
            self.assertIn("format: avro", file_yml.read_text(encoding="utf-8"))
            s3_text = s3_yml.read_text(encoding="utf-8")
            self.assertIn("format: csv", s3_text)
            self.assertNotIn("format: json", s3_text)
            kafka_text = kafka_yml.read_text(encoding="utf-8")
            self.assertIn("format: debezium_json", kafka_text)
            self.assertIn("mode: batch", kafka_text)
            parquet_yml = Path(tmp) / "parquet.yml"
            write_skippr_yml(
                parquet_yml,
                kind="ingest",
                source_kind="File",
                source_path="/src",
                sink="clickhouse",
                warehouse=None,
                flatten=False,
                extra_source={"source_format": "parquet"},
            )
            parquet_text = parquet_yml.read_text(encoding="utf-8")
            self.assertIn("format: parquet", parquet_text)
            self.assertIn("Clickhouse:", parquet_text)
            self.assertIn("url: http://127.0.0.1:18123", parquet_text)
            kafka_sink_yml = Path(tmp) / "kafka_sink.yml"
            write_skippr_yml(
                kafka_sink_yml,
                kind="ingest",
                source_kind="File",
                source_path="/src",
                sink="kafka",
                warehouse=None,
                flatten=False,
                extra_source={"kafka_brokers": "127.0.0.1:19092", "kafka_topic": "events"},
            )
            kafka_sink_text = kafka_sink_yml.read_text(encoding="utf-8")
            self.assertIn("brokers: 127.0.0.1:19092", kafka_sink_text)
            self.assertIn("topic: events", kafka_sink_text)
            self.assertIn("format: json", kafka_sink_text)
            self.assertIn("batch_time_fields: occurred_at", kafka_sink_text)
            self.assertIn("batch_time_unit: day", kafka_sink_text)
            pg_yml = Path(tmp) / "pg.yml"
            write_skippr_yml(
                pg_yml,
                kind="ingest",
                source_kind="Postgres",
                source_path="",
                sink="skipprlake",
                warehouse=Path("/warehouse"),
                flatten=False,
                extra_source={"port": "15434", "database": "skippr_src"},
            )
            pg_text = pg_yml.read_text(encoding="utf-8")
            self.assertIn("cdc_mode: snapshot", pg_text)
            self.assertIn("tables:\n      - events", pg_text)
            self.assertIn("port: 15434", pg_text)

    def test_socket_copy_batches_ndjson_instead_of_one_line_per_ingest(self) -> None:
        from run import write_skippr_yml

        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "skippr.yml"
            write_skippr_yml(
                path,
                kind="copy",
                source_kind="Socket",
                source_path="127.0.0.1:9",
                sink="file",
                warehouse=None,
                flatten=False,
                extra_source={"output_dir": "/out"},
            )
            text = path.read_text(encoding="utf-8")
        self.assertIn("mode: tcp", text)
        self.assertIn("batch_size_bytes: 1048576", text)
        self.assertIn("type: copy", text)


class StreamTransformPerfTests(unittest.TestCase):
    def test_catalog_covers_every_sql_create_table_migrate_permutation(self) -> None:
        from matrix import (
            AGG_MEASURES,
            ALTERS,
            INGEST_MODES,
            SQL_SELECTS,
            ingest_create_table_id,
            ingest_migrate_id,
            ingest_sql_id,
        )

        catalog = load_catalog()
        ids = catalog["scenarios"]
        for op in SQL_SELECTS:
            for mode in INGEST_MODES:
                name = ingest_sql_id(op, mode)
                spec = ids[name]
                self.assertEqual(spec["kind"], "ingest", name)
                from matrix import SCHEMA_CHANGING_SQL

                if op in SCHEMA_CHANGING_SQL:
                    self.assertEqual(spec["sink"], "file", name)
                    self.assertEqual(spec.get("sink_format"), "parquet", name)
                else:
                    self.assertEqual(spec["sink"], "duckdb", name)
                self.assertEqual(spec.get("transform_sql"), op, name)
                if mode == "stream":
                    self.assertEqual(spec.get("source"), "stdin", name)
                else:
                    self.assertNotEqual(spec.get("source"), "stdin", name)
                self.assertIn("stream_transform", required_perf_for(catalog, spec), name)
        for measure in AGG_MEASURES:
            for mode in INGEST_MODES:
                name = ingest_create_table_id(measure, mode)
                spec = ids[name]
                self.assertEqual(spec["kind"], "ingest", name)
                self.assertEqual(spec.get("transform_compute"), measure, name)
                self.assertIn("stream_processor", required_perf_for(catalog, spec), name)
                if mode == "stream":
                    self.assertEqual(spec.get("source"), "stdin", name)
        for alter in ALTERS:
            for mode in INGEST_MODES:
                name = ingest_migrate_id(alter, mode)
                spec = ids[name]
                self.assertEqual(spec["kind"], "ingest_migrate", name)
                self.assertEqual(spec.get("alter"), alter, name)
                self.assertEqual(spec.get("mode"), mode, name)
                phases = required_perf_for(catalog, spec)
                if mode == "stream":
                    self.assertNotIn("wal_compact", phases, name)
                    self.assertFalse((spec.get("asserts") or {}).get("bronze_count"), name)
                else:
                    self.assertIn("wal_compact", phases, name)
                self.assertTrue(spec.get("continue_ingest"), name)
        self.assertEqual(len(SQL_SELECTS) * len(INGEST_MODES), 6)
        self.assertEqual(len(AGG_MEASURES) * len(INGEST_MODES), 6)
        self.assertEqual(len(ALTERS) * len(INGEST_MODES), 8)
        workflow = (REPO_ROOT / ".github" / "workflows" / "skippr-regression.yml").read_text(encoding="utf-8")
        self.assertRegex(
            workflow,
            r"- scenario: ingest-sql-compose-duckdb\n\s+profile: flamegraph",
        )
        self.assertRegex(
            workflow,
            r"- scenario: ingest-sql-compose-stream-duckdb\n\s+profile: flamegraph",
        )
        self.assertRegex(
            workflow,
            r"- scenario: ingest-create-table-both-duckdb\n\s+profile: flamegraph",
        )
        self.assertRegex(
            workflow,
            r"- scenario: ingest-create-table-both-stream-duckdb\n\s+profile: flamegraph",
        )
        self.assertRegex(
            workflow,
            r"- scenario: ingest-migrate-rename-duckdb\n\s+profile: flamegraph",
        )
        self.assertRegex(
            workflow,
            r"- scenario: ingest-migrate-rename-stream-duckdb\n\s+profile: flamegraph",
        )

    def test_exact_arrow_eq_total_counts_measured_sync_rows(self) -> None:
        source = (HARNESS_DIR / "run.py").read_text(encoding="utf-8")
        self.assertIn('totals["exact_arrow_rows"] != rows', source)
        self.assertNotIn('totals["exact_arrow_rows"] != dest_rows', source)

    def test_migrate_sql_is_written_after_ingest(self) -> None:
        source = (HARNESS_DIR / "run.py").read_text(encoding="utf-8")
        fn = source.split("def run_ingest_migrate", 1)[1].split("\ndef run_copy", 1)[0]
        write_sql = fn.find("write_migration_sql")
        self.assertGreater(write_sql, fn.find("write_records"))
        self.assertGreater(write_sql, fn.find('discover"'))
        self.assertLess(fn.find("write_skippr_yml"), fn.find("write_records"))
        self.assertNotIn("write_migration_sql(config, alter)\n    write_records", fn)

    def test_migrate_continues_ingest_after_alter(self) -> None:
        source = (HARNESS_DIR / "run.py").read_text(encoding="utf-8")
        fn = source.split("def run_ingest_migrate", 1)[1].split("\ndef run_copy", 1)[0]
        migrate_at = fn.find('["--config", str(config), "migrate"')
        continue_at = fn.find("continue_ingest")
        second_write = fn.find('start=rows + 1')
        if second_write < 0:
            second_write = fn.find("start=rows+")
        self.assertGreater(migrate_at, 0)
        self.assertGreater(continue_at, migrate_at)
        self.assertGreater(second_write, migrate_at)
        self.assertIn("events_b.json", fn)

    def test_stdin_ingest_discovers_file_sample_then_restages_stdin(self) -> None:
        source = (HARNESS_DIR / "run.py").read_text(encoding="utf-8")
        fn = source.split("def run_ingest", 1)[1].split("\ndef write_migration_sql", 1)[0]
        self.assertIn('write_ingest_yml("File" if source_kind == "Stdin"', fn)
        self.assertIn('write_ingest_yml("Stdin")', fn)
        self.assertIn('work / ("stdin" if source_kind == "Stdin"', fn)
        self.assertGreater(fn.find('write_ingest_yml("Stdin")'), fn.find("discover"))

    def test_non_warmup_file_events_exist_at_discover(self) -> None:
        source = (HARNESS_DIR / "run.py").read_text(encoding="utf-8")
        fn = source.split("def run_ingest", 1)[1].split("\ndef write_migration_sql", 1)[0]
        first = fn.find('write_records(source / f"events.{source_ext}"')
        discover = fn.find('["--config", str(config), "discover"')
        self.assertGreater(first, -1)
        self.assertGreater(discover, first)

    def test_stream_migrate_releases_store_before_cli_migrate(self) -> None:
        source = (HARNESS_DIR / "run.py").read_text(encoding="utf-8")
        fn = source.split("def run_ingest_migrate", 1)[1].split("\ndef run_copy", 1)[0]
        self.assertIn("stop_skipprd(ingest_proc)", fn)
        self.assertLess(fn.find("stop_skipprd"), fn.find("write_migration_sql"))
        self.assertIn('(source / "events.json").unlink', fn)
        self.assertIn("start_new_session=True", fn)
        self.assertIn("os.killpg", (HARNESS_DIR / "run.py").read_text(encoding="utf-8"))

    def test_ingest_yaml_writes_sql(self) -> None:
        from run import write_skippr_yml

        with tempfile.TemporaryDirectory() as tmp:
            ops_path = Path(tmp) / "ops.yml"
            write_skippr_yml(
                ops_path,
                kind="ingest",
                source_kind="File",
                source_path="/src",
                sink="duckdb",
                warehouse=Path("/warehouse"),
                flatten=False,
                sql="compose",
            )
            filter_path = Path(tmp) / "filter.yml"
            write_skippr_yml(
                filter_path,
                kind="ingest",
                source_kind="Stdin",
                source_path="",
                sink="duckdb",
                warehouse=Path("/warehouse"),
                flatten=False,
                sql="filter",
            )
            aggs_path = Path(tmp) / "aggs.yml"
            write_skippr_yml(
                aggs_path,
                kind="ingest",
                source_kind="File",
                source_path="/src",
                sink="duckdb",
                warehouse=Path("/warehouse"),
                flatten=False,
                compute="both",
            )
            copy_path = Path(tmp) / "copy.yml"
            write_skippr_yml(
                copy_path,
                kind="copy",
                source_kind="File",
                source_path="/src",
                sink="file",
                warehouse=None,
                flatten=False,
                extra_source={"output_dir": "/out"},
            )
            ops_text = ops_path.read_text(encoding="utf-8")
            filter_text = filter_path.read_text(encoding="utf-8")
            aggs_text = aggs_path.read_text(encoding="utf-8")
            copy_text = copy_path.read_text(encoding="utf-8")
        self.assertIn("compute:", ops_text)
        self.assertIn("amount_gbp", ops_text)
        self.assertIn("SELECT *", ops_text)
        self.assertIn("Stdin:", filter_text)
        self.assertIn("WHERE amount > 50", filter_text)
        self.assertNotIn("type: copy", filter_text)
        self.assertNotIn("aggregates:", ops_text)
        self.assertNotIn("ops:", ops_text)
        self.assertIn("CREATE TABLE perf_cell.name_totals", aggs_text)
        self.assertIn("SUM(amount)", aggs_text)
        self.assertNotIn("ops:", aggs_text)
        self.assertNotIn("aggregates:", aggs_text)
        self.assertNotIn("ops:", copy_text)
        self.assertNotIn("aggregates:", copy_text)
        self.assertNotIn("compute:", copy_text)

    def test_copy_py_yaml_writes_path_handler(self) -> None:
        from run import write_skippr_yml

        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "skippr.yml"
            write_skippr_yml(
                path,
                kind="copy",
                source_kind="File",
                source_path="/src",
                sink="file",
                warehouse=None,
                flatten=False,
                extra_source={"output_dir": "/out"},
                py="stamp",
            )
            text = path.read_text(encoding="utf-8")
            self.assertTrue((path.parent / "stamp.py").is_file())
        self.assertIn("type: copy", text)
        self.assertIn("type: py", text)
        self.assertIn("path: stamp.py", text)
        self.assertIn("handler: transform", text)
        self.assertNotIn("value:", text)

    def test_catalog_includes_py_cells(self) -> None:
        catalog = load_catalog()
        for name in (
            "copy-py-stamp-json-json",
            "copy-py-site-lookup",
            "ingest-py-site-duckdb",
            "ingest-py-site-stream-duckdb",
            "ingest-py-sql-compose-duckdb",
        ):
            self.assertIn(name, catalog["scenarios"], name)
        copy_py = catalog["scenarios"]["copy-py-stamp-json-json"]
        self.assertEqual(copy_py.get("transform_py"), "stamp")
        self.assertTrue((copy_py.get("asserts") or {}).get("identity"))
        self.assertIn("mapped", (copy_py.get("asserts") or {}).get("dest_has") or [])
        site = catalog["scenarios"]["copy-py-site-lookup"]
        self.assertEqual(site.get("transform_py"), "site")
        self.assertEqual(site.get("batch_partition_fields"), "detail.site")
        compose = catalog["scenarios"]["ingest-py-sql-compose-duckdb"]
        self.assertEqual(compose.get("transform_py"), "stamp")
        self.assertEqual(compose.get("transform_sql"), "compose")

    def test_skill_smoke_includes_stream_transform_cells(self) -> None:
        skill = (REPO_ROOT / ".cursor" / "skills" / "skippr-regression" / "SKILL.md").read_text(
            encoding="utf-8"
        )
        self.assertIn("ingest-sql-compose-duckdb", skill)
        self.assertIn("copy-py-stamp-json-json", skill)
        self.assertIn("copy-py-site-lookup", skill)
        self.assertIn("ingest-py-site-duckdb", skill)
        self.assertIn("ingest-py-sql-compose-duckdb", skill)
        self.assertIn("ingest-sql-compose-stream-duckdb", skill)
        self.assertIn("ingest-create-table-both-duckdb", skill)
        self.assertIn("ingest-create-table-both-stream-duckdb", skill)
        self.assertIn("ingest-migrate-rename-duckdb", skill)
        self.assertIn("ingest-migrate-rename-stream-duckdb", skill)
        self.assertIn("continue ingest", skill.lower())
        self.assertIn("q-cdc-union-update-mysql", skill)
        self.assertIn("q-cdc-union-update-ddb", skill)
        self.assertIn("q-cdc-migrate-rename-pg", skill)


class PerfParseTests(unittest.TestCase):
    def test_parses_perf_event_lines_and_detects_missing_phases(self) -> None:
        log = """
2026-10-22 INFO PERF_EVENT {"phase":"ingest_profile","elapsed_ms":12,"rows":10,"exact_arrow_rows":10,"exact_fallback_rows":0}
noise
PERF_EVENT {"phase":"sync","elapsed_ms":40,"rows":10,"bytes":100}
"""
        events = parse_perf_events(log)
        self.assertEqual([event["phase"] for event in events], ["ingest_profile", "sync"])
        self.assertEqual(missing_phases(events, ["ingest_profile", "sync", "plugin_ipc"]), ["plugin_ipc"])

    def test_invalid_perf_event_json_fails(self) -> None:
        with self.assertRaises(PerfParseError):
            parse_perf_events("PERF_EVENT {not-json")

    def test_perf_event_missing_phase_fails(self) -> None:
        with self.assertRaises(PerfParseError):
            parse_perf_events('PERF_EVENT {"rows": 1}')

    def test_perf_event_prefix_matches_rust(self) -> None:
        rust = (REPO_ROOT / "src" / "helpers" / "perf.rs").read_text(encoding="utf-8")
        self.assertIn(f'PREFIX: &str = "{PREFIX}"', rust)


class PerfSkillTests(unittest.TestCase):
    def test_skill_mentions_smoke_first_custom_runner_and_no_docs(self) -> None:
        skill = REPO_ROOT / ".cursor" / "skills" / "skippr-regression" / "SKILL.md"
        self.assertTrue(skill.is_file(), skill)
        text = skill.read_text(encoding="utf-8")
        self.assertIn("name: skippr-regression", text)
        self.assertIn("disable-model-invocation: true", text)
        self.assertIn("Local smoke", text)
        self.assertIn("ubuntu-latest", text)
        self.assertNotIn("skippr-darwin-arm64", text)
        self.assertIn("Do **not** run skipprd-docs", text)
        self.assertIn("aws s3 sync --delete", text)
        self.assertIn("--log perf", text)
        self.assertIn("tests/perf/download.py", text)
        self.assertIn("tests/perf/analyze.py", text)
        self.assertIn("tests/perf/memo.py", text)
        self.assertIn("new code", text)
        self.assertIn("perf-stat", text)
        self.assertIn("paul@paulhudson.me", text)
        self.assertIn("send-afk-mail.py", text)
        self.assertIn("iterate", text)
        self.assertIn("exhausted", text)
        self.assertIn("duckdb-ndjson", text)
        self.assertIn("duckdb-csv", text)
        self.assertIn("ingest-csv-duckdb", text)
        self.assertIn("ingest-avro-duckdb", text)
        self.assertIn("ingest-s3-duckdb", text)
        self.assertIn("ingest-kafka-json-duckdb", text)
        self.assertIn("ingest-parquet-duckdb", text)
        self.assertIn("ingest-a-clickhouse", text)
        self.assertIn("ingest-file-kafka", text)
        self.assertIn("ingest-pg-snapshot-skipprlake", text)


class SkipprdCliTests(unittest.TestCase):
    def test_log_args_reads_skippr_log_level(self) -> None:
        sys.path.insert(0, str(REPO_ROOT / ".github" / "scripts"))
        from skipprd_cli import log_args

        self.assertEqual(log_args({"SKIPPR_LOG_LEVEL": "perf"}), ["--log", "perf"])
        self.assertEqual(log_args({}), ["--log", "info"])
        self.assertEqual(log_args({"SKIPPR_LOG_LEVEL": "  "}), ["--log", "info"])


class PerfRunnerContractTests(unittest.TestCase):
    def test_runner_uses_typed_kind_and_required_perf_for(self) -> None:
        text = (HARNESS_DIR / "run.py").read_text(encoding="utf-8")
        self.assertIn("required_perf_for", text)
        self.assertIn("scenario_kind", text)
        self.assertIn("assert_scenario_perf", text)
        self.assertIn("assert_copy_identity", text)
        self.assertIn("log_args(env)", text)
        self.assertIn("perf-stat", text)
        self.assertIn("require_profile_outputs", text)
        self.assertIn("mode: batch", text)
        self.assertNotIn("mode: line", text)
        self.assertIn("stdin_data", text)
        host = (REPO_ROOT / "src" / "runtime_plugins" / "host.rs").read_text(encoding="utf-8")
        self.assertIn("RuntimePluginStdin::Inherit", host)
        self.assertIn("source_capabilities::STDIN", host)
        self.assertIn("wrap_skippr_yml", text)
        self.assertIn("COMMAND_TIMEOUT_SECONDS", text)
        self.assertNotIn("run_cdc", text)
        self.assertIn("run_pg_snapshot_ingest", text)
        self.assertIn("run_duckdb_ingest", text)
        self.assertIn("duckdb_ingest", text)
        self.assertNotIn('list(scenario.get("required_perf") or [])', text)
        self.assertNotIn("collect_log_text", text)
        self.assertNotIn('"--log", "perf"', text)

    def test_catalog_wrap_scripts_use_shared_log_args(self) -> None:
        catalog = load_catalog()
        for name, spec in catalog["scenarios"].items():
            if spec.get("kind") != "wrap_existing":
                continue
            path = REPO_ROOT / str(spec["script"])
            text = path.read_text(encoding="utf-8")
            self.assertIn("from skipprd_cli import log_args", text, name)
            self.assertIn("*log_args(env)", text, name)
            self.assertNotRegex(text, r'"--log",\s*"--pipeline"', name)


class WrapSkipprYmlTests(unittest.TestCase):
    def test_file_to_s3_uses_sink_yaml(self) -> None:
        from run import wrap_skippr_yml

        sink = wrap_skippr_yml(
            REPO_ROOT / ".github" / "actions" / "e2e" / "s3_file_copy" / "run_s3_sink.py"
        )
        self.assertEqual(sink.name, "skippr_s3_sink.yml")
        self.assertTrue(sink.is_file(), sink)
        self.assertIn("file_s3_copy:", sink.read_text(encoding="utf-8"))

    def test_s3_to_file_keeps_skippr_yml(self) -> None:
        from run import wrap_skippr_yml

        yml = wrap_skippr_yml(
            REPO_ROOT / ".github" / "actions" / "e2e" / "s3_file_copy" / "run_matrix.py"
        )
        self.assertEqual(yml.name, "skippr.yml")
        self.assertIn("s3_file_copy:", yml.read_text(encoding="utf-8"))


class CommandTimeoutTests(unittest.TestCase):
    def test_run_logged_kills_hung_commands(self) -> None:
        import os

        from run import COMMAND_TIMEOUT_SECONDS, PerfError, run_logged

        self.assertEqual(COMMAND_TIMEOUT_SECONDS, 600)
        with self.assertRaises(PerfError) as ctx:
            run_logged(["sleep", "30"], env=os.environ.copy(), timeout=1)
        self.assertIn("timed out", str(ctx.exception).lower())


class MemoTests(unittest.TestCase):
    def test_memo_is_plain_english_and_names_next_ideas(self) -> None:
        from memo import MEMO_TO, ideas_from_report, write_memo

        self.assertEqual(MEMO_TO, "paul@paulhudson.me")
        report = {
            "profiles": [
                {
                    "path": "ingest-a/perf.folded",
                    "hot_leaves": [
                        {"symbol": "sha2::sha256::x86::digest_blocks", "pct": 59.23},
                        {"symbol": "read", "pct": 38.44},
                    ],
                }
            ],
            "summary": {"hottest_new_code": [{"symbol": "import_if_needed", "pct": 0.0}]},
        }
        reports = {
            "ingest-a-duckdb": {
                "scenario": "ingest-a-duckdb",
                "elapsed_ms": 403,
                "rows": 10000,
                "exact_arrow_rows": 10000,
            },
            "copy-b-json-json": {
                "scenario": "copy-b-json-json",
                "elapsed_ms": 152,
                "rows": 10000,
            },
            "copy-file-s3": {
                "scenario": "copy-file-s3",
                "error": "pipeline 'file_s3_copy' was not found",
            },
            "copy-stdin-file": {
                "scenario": "copy-stdin-file",
                "error": "missing PERF phases ['wal_persist']",
            },
        }
        ideas = ideas_from_report(report, reports)
        self.assertTrue(any("SHA-256" in idea or "sha2" in idea.lower() for idea in ideas))
        self.assertTrue(any("copy-file-s3" in idea for idea in ideas))
        body = write_memo(
            iteration=1,
            run_url="https://github.com/skipprd/skipprd/actions/runs/1",
            timings=["Ingest-A synced 10,000 rows in 403ms.", "Copy-B synced 10,000 rows in 152ms."],
            broke=["File-to-S3 used the wrong config, so the pipeline name did not match."],
            done=["Cap skipprd at ten minutes and kill the process group."],
            nxt=["See whether we hash each ingest batch more than once."],
        )
        self.assertIn("Iteration 1", body)
        self.assertIn("paul@paulhudson.me", body)
        self.assertNotIn("|", body)
        self.assertNotIn("```", body)
        self.assertIn("403ms", body)
        self.assertIn("ten minutes", body)
        self.assertIn("https://github.com/skipprd/skipprd/actions/runs/1", body)
        from memo import broke_from_reports

        broke_lines = broke_from_reports(reports)
        self.assertTrue(any("pipeline name" in line for line in broke_lines))
        self.assertFalse(any("hostedtoolcache" in line for line in broke_lines))

    def test_query_cell_timings_name_file_iceberg_and_duckdb(self) -> None:
        from memo import timings_from_reports

        lines = timings_from_reports(
            {
                "q-wal-count-iceberg": {
                    "scenario": "q-wal-count-iceberg",
                    "kind": "query_after_ingest",
                    "sink": "skipprlake",
                    "rows": 200,
                    "query_collect_ms": 17,
                    "elapsed_ms": 17,
                },
                "q-union-count-duckdb": {
                    "scenario": "q-union-count-duckdb",
                    "kind": "query_after_ingest",
                    "sink": "duckdb",
                    "rows": 200,
                    "query_collect_ms": 9,
                    "elapsed_ms": 9,
                },
            }
        )
        joined = " ".join(lines)
        self.assertIn("WAL+file Iceberg count", joined)
        self.assertIn("DuckDB UNION count", joined)
        self.assertIn("17ms", joined)
        self.assertIn("9ms", joined)


class WrapProfileTests(unittest.TestCase):
    def test_stage_plugins_does_not_copy_every_plugin_binary(self) -> None:
        src = (HARNESS_DIR / "run.py").read_text(encoding="utf-8")
        start = src.index("def stage_plugins")
        chunk = src[start : src.index("\ndef ", start + 1)]
        self.assertIn("--copy-from", chunk)
        self.assertNotIn("shutil.copy2", chunk)
        self.assertNotIn('startswith("skippr-plugin-")', chunk)

    def test_perf_stat_pins_portable_events(self) -> None:
        from run import PERF_STAT_EVENTS, wrap_profile

        work = Path("/tmp/skippr-perf-cell")
        with (
            patch("run.shutil.which", return_value="/usr/bin/perf"),
            patch("run.subprocess.run"),
        ):
            cmd = wrap_profile(["skipprd", "sync"], "perf-stat", work)
        self.assertEqual(
            cmd,
            [
                "/usr/bin/perf",
                "stat",
                "-e",
                ",".join(PERF_STAT_EVENTS),
                "-o",
                str(work / "perf-stat.txt"),
                "--",
                "skipprd",
                "sync",
            ],
        )
        self.assertEqual(
            PERF_STAT_EVENTS,
            (
                "task-clock",
                "context-switches",
                "cpu-migrations",
                "page-faults",
                "cycles",
                "instructions",
                "branches",
                "branch-misses",
            ),
        )
        self.assertNotIn("topdown", ",".join(PERF_STAT_EVENTS))


class PerfWorkflowContractTests(unittest.TestCase):
    def test_perf_yml_lists_every_catalog_scenario_and_one_runner(self) -> None:
        text = (REPO_ROOT / ".github" / "workflows" / "skippr-regression.yml").read_text(encoding="utf-8")
        matrix = text.split("\n  linux_matrix:")[1].split("\n  build_linux_profile:")[0]
        for scenario_id in scenario_ids():
            self.assertIn(scenario_id, matrix, scenario_id)
        self.assertIn("actions/e2e/regression", text)
        self.assertNotIn("actions/e2e/perf/", text)
        self.assertNotIn("actions/e2e/perf-db", text)
        self.assertNotIn("actions/e2e/heaptrack", text)
        self.assertNotIn("python3 tests/perf/run.py", text)
        self.assertIn("ubuntu-latest", text)
        self.assertNotIn("skippr-darwin-arm64", text)
        self.assertNotIn("[self-hosted", text)
        self.assertIn("linux_x86", text)
        self.assertIn("perf-stat", text)
        self.assertIn("linux_analyze", text)
        self.assertIn("build_linux_profile", text)
        self.assertIn("perf.folded", text)
        analyze = text.split("\n  linux_analyze:")[1]
        self.assertNotIn("needs.linux_profile.result == 'success'", analyze)
        self.assertIn("needs.linux_profile.result != 'skipped'", analyze)
        self.assertIn("!cancelled()", analyze)
        self.assertIn("regression-*-linux-flamegraph", text)
        self.assertNotIn("if: always() && needs.linux_profile.result != 'skipped'", text)
        self.assertIn("ingest-slow-flatten-duckdb", text)
        self.assertIn("analyze.py", text)
        self.assertIn("python3 -m pip install --quiet boto3 kafka-python lz4", text)
        self.assertIn("-p skippr-plugin-data-source-file", text)
        self.assertIn("-p skippr-plugin-data-source-stdin", text)
        self.assertRegex(
            text,
            r"cargo build --profile profiling -p skipprd --bin skipprd[^\n]*\n\s+cargo build --profile profiling",
        )
        self.assertIn("target/profiling/", text)
        self.assertNotIn("if-no-files-found: warn", text)
        self.assertIn("if-no-files-found: error", text)
        cell = (REPO_ROOT / ".github" / "scripts" / "run_regression_cell.sh").read_text(
            encoding="utf-8"
        )
        self.assertIn("tests/perf/run.py", cell)
        self.assertNotIn("tests/perf_db", cell)
        self.assertNotIn("q-*", cell)
        regression_action = (
            REPO_ROOT / ".github" / "actions" / "e2e" / "regression" / "action.yaml"
        ).read_text(encoding="utf-8")
        self.assertIn("run_regression_cell.sh", regression_action)
        self.assertNotIn("python3 tests/perf/run.py", regression_action)
        self.assertNotIn("python3 tests/perf_db/run.py", regression_action)
        self.assertFalse((REPO_ROOT / ".github" / "scripts" / "run_perf_cell.sh").exists())
        self.assertFalse((REPO_ROOT / ".github" / "scripts" / "run_perf_db_cell.sh").exists())
        self.assertFalse((REPO_ROOT / ".github" / "actions" / "e2e" / "perf").exists())
        self.assertFalse((REPO_ROOT / ".github" / "actions" / "e2e" / "perf-db").exists())
        self.assertFalse((REPO_ROOT / ".github" / "actions" / "e2e" / "heaptrack").exists())
        self.assertFalse((REPO_ROOT / "tests" / "perf_db").exists())
        workflow = (REPO_ROOT / ".github" / "workflows" / "skippr-regression.yml").read_text(encoding="utf-8")
        matrix_job = workflow.split("\n  linux_matrix:")[1].split("\n  build_linux_profile:")[0]
        self.assertIn("linux_contracts", matrix_job)
        self.assertIn("name: ${{ matrix.scenario }}", matrix_job.split("\n    needs:", 1)[0])
        self.assertNotRegex(workflow, r"(?m)^    name: regression ")
        self.assertNotIn("ingest-ops-", workflow)
        self.assertNotIn("q-ops-", workflow)
        profile_job = workflow.split("\n  linux_profile:")[1].split("\n  linux_analyze:")[0]
        self.assertIn("linux_contracts", profile_job)
        self.assertIn(
            "name: ${{ matrix.scenario }} ${{ matrix.profile }}",
            profile_job.split("\n    needs:", 1)[0],
        )
        contracts = workflow.split("\n  linux_contracts:")[1].split("\n  build_linux:")[0]
        self.assertIn("tests/perf/test_run.py", contracts)
        self.assertIn("tests/perf/test_query.py", contracts)
        self.assertIn("test_release_sha_batteries.py", contracts)

    def test_linux_profile_apt_uses_generic_kernel_tools(self) -> None:
        text = (REPO_ROOT / ".github" / "workflows" / "skippr-regression.yml").read_text(encoding="utf-8")
        profile = text.split("\n  linux_profile:")[1].split("\n  linux_analyze:")[0]
        self.assertNotIn("linux-tools-$(uname -r)", profile)
        self.assertIn("linux-tools-generic", profile)
        self.assertIn("heaptrack", profile)

    def test_ci_does_not_skip_r2_cells(self) -> None:
        src = (HARNESS_DIR / "run.py").read_text(encoding="utf-8")
        start = src.index('scenario.get("secrets") == "r2"')
        chunk = src[start : start + 700]
        self.assertIn("GITHUB_ACTIONS", chunk)
        self.assertIn("R2 secrets required on CI", chunk)
        self.assertLess(chunk.index("GITHUB_ACTIONS"), chunk.index("missing_r2_secrets"))

    def test_base_env_disables_imds(self) -> None:
        src = (HARNESS_DIR / "run.py").read_text(encoding="utf-8")
        start = src.index("def base_env")
        chunk = src[start : src.index("\n\ndef ", start)]
        self.assertIn('"AWS_EC2_METADATA_DISABLED": "true"', chunk)
        self.assertIn('"AWS_DEFAULT_REGION": "us-east-1"', chunk)

    def test_ddb_local_env_does_not_hijack_s3(self) -> None:
        src = (HARNESS_DIR / "run.py").read_text(encoding="utf-8")
        start = src.index("def ddb_local_env")
        chunk = src[start : src.index("\n\ndef ", start)]
        self.assertIn("AWS_ENDPOINT_URL_DYNAMODB", chunk)
        self.assertNotIn('"AWS_ENDPOINT_URL"', chunk)
        self.assertNotIn('"AWS_ACCESS_KEY_ID"', chunk)
        self.assertIn("def apply_ddb_local_env", src)
        self.assertIn("env.setdefault", src)
        query = (HARNESS_DIR / "query.py").read_text(encoding="utf-8")
        self.assertIn("apply_ddb_local_env", query)
        self.assertNotIn("env.update(perf_run.ddb_local_env", query)

    def test_start_kafka_enables_single_broker_transactions(self) -> None:
        src = (HARNESS_DIR / "run.py").read_text(encoding="utf-8")
        start = src.index("def start_kafka")
        chunk = src[start : src.index("\n\ndef ", start)]
        self.assertIn("KAFKA_CFG_OFFSETS_TOPIC_REPLICATION_FACTOR=1", chunk)
        self.assertIn("KAFKA_CFG_TRANSACTION_STATE_LOG_REPLICATION_FACTOR=1", chunk)
        self.assertIn("KAFKA_CFG_TRANSACTION_STATE_LOG_MIN_ISR=1", chunk)
        self.assertIn("ensure_kafka_topic", chunk)
        self.assertIn("KAFKA_SINK_TOPIC", chunk)

    def test_ensure_kafka_topic_is_one_partition(self) -> None:
        src = (HARNESS_DIR / "run.py").read_text(encoding="utf-8")
        start = src.index("def ensure_kafka_topic")
        chunk = src[start : src.index("\n\ndef ", start)]
        self.assertIn("NewTopic", chunk)
        self.assertIn("num_partitions=1", chunk)
        self.assertIn("replication_factor=1", chunk)
        self.assertIn("partitions_for_topic", chunk)

    def test_run_logged_includes_stderr_in_perf_error(self) -> None:
        import os

        from run import PerfError, command_error_detail, run_logged

        with self.assertRaises(PerfError) as ctx:
            run_logged(
                ["/bin/sh", "-c", "echo kafka-sink-wal-event-time >&2; exit 1"],
                env=os.environ.copy(),
                timeout=5,
            )
        self.assertIn("kafka-sink-wal-event-time", str(ctx.exception))
        mixed = (
            "skippr-plugin-data-sink-kafka: Kafka sink row has no WAL event time\n"
            "\tMajor (requiring I/O) page faults: 0\n"
            "\tExit status: 1\n"
        )
        self.assertIn("WAL event time", command_error_detail(mixed))
        self.assertNotIn("page faults", command_error_detail(mixed))


if __name__ == "__main__":
    unittest.main()
