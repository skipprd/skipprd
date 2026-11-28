#!/usr/bin/env python3
"""Product e2e correctness + performance matrix (release skipprd + local plugins)."""

from __future__ import annotations

import argparse
import gzip
import json
import os
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Any

HARNESS_DIR = Path(__file__).resolve().parent
REPO_ROOT = HARNESS_DIR.parents[1]
sys.path.insert(0, str(HARNESS_DIR))
sys.path.insert(0, str(REPO_ROOT / "tests"))
sys.path.insert(0, str(REPO_ROOT / ".github" / "scripts"))

from analyze import fold_perf_script  # noqa: E402
from catalog import load_catalog, required_perf_for, scenario_kind  # noqa: E402
from skipprd_cli import log_args  # noqa: E402
from fixtures import (  # noqa: E402
    expected_amount_sum,
    exact_arrow_record,
    kafka_payload_bytes,
    source_ext as fixture_ext,
    write_csv,
    write_insert_sql,
    write_json_array,
    write_ndjson,
    write_records,
)
from matrix import (  # noqa: E402
    ALTER_SQL,
    COMPUTE_YAML,
    PY_YAML,
    SQL_YAML,
    alter_sql,
    expected_amount_sum_range,
    expected_filter_rows,
)
from parse import events_by_phase, missing_phases, parse_perf_events  # noqa: E402

PIPELINE = "perf_cell"
STORE_TABLE = "skippr-perf-catalog"
DDB_PORT = 18021
DDB_CONTAINER = "skippr-perf-ddb"
KAFKA_PORT = 19092
KAFKA_CONTAINER = "skippr-perf-kafka"
KAFKA_TOPIC = "events"
KAFKA_TABLE = "kafka_events"
PG_APPEND_PORT = 15433
PG_SNAPSHOT_PORT = 15434
PG_SNAPSHOT_CONTAINER = "skippr-perf-pg-src"
CH_HTTP_PORT = 18123
CH_CONTAINER = "skippr-perf-ch"
KAFKA_SINK_TOPIC = "events"
COMMAND_TIMEOUT_SECONDS = 600


class PerfError(RuntimeError):
    pass


def log(message: str) -> None:
    print(f"[skippr-perf] {message}", flush=True)


def skipprd_bin() -> Path:
    raw = os.environ.get("SKIPPRD_BIN", "").strip()
    if raw:
        path = Path(raw)
        if not path.is_file():
            raise PerfError(f"SKIPPRD_BIN is not a file: {path}")
        return path
    for candidate in (
        REPO_ROOT / "target" / "release" / "skipprd",
        REPO_ROOT / "target" / "debug" / "skipprd",
    ):
        if candidate.is_file():
            return candidate
    raise PerfError("SKIPPRD_BIN unset and target/{release,debug}/skipprd missing")


def row_count(scenario: dict[str, Any], scale: str) -> int:
    defaults = load_catalog().get("defaults", {})
    if scale == "smoke":
        return int(scenario.get("smoke_rows", defaults.get("smoke_rows", 200)))
    if scale == "linux":
        return int(scenario.get("linux_rows", defaults.get("linux_rows", 50000)))
    return int(scenario.get("rows", defaults.get("rows", 10000)))


def r2_ready() -> bool:
    return all(
        os.environ.get(name, "").strip()
        for name in ("R2_ACCOUNT_ID", "R2_ACCESS_KEY_ID", "R2_SECRET_ACCESS_KEY")
    )


def docker_ready() -> bool:
    docker = shutil.which("docker")
    if not docker:
        return False
    probe = subprocess.run([docker, "info"], capture_output=True, text=True)
    return probe.returncode == 0


def duckdb_bin() -> str:
    found = shutil.which("duckdb")
    if found:
        return found
    home = Path.home() / ".duckdb" / "cli" / "latest" / "duckdb"
    if home.is_file():
        return str(home)
    raise PerfError("duckdb CLI is required for Iceberg and parquet scan cells")


def stage_plugins(config: Path, pipeline: str, manifests: Path) -> None:
    cmd = [
        sys.executable,
        str(REPO_ROOT / ".github" / "scripts" / "local_runtime_plugins.py"),
        "--config",
        str(config),
        "--pipeline",
        pipeline,
        "--output-dir",
        str(manifests),
        "--release",
    ]
    if os.environ.get("PLUGIN_BINARIES_DIR", "").strip() or os.environ.get(
        "SKIP_CARGO_PLUGIN_BUILD", ""
    ).strip():
        cmd.append("--skip-cargo-build")
        binaries = os.environ.get("PLUGIN_BINARIES_DIR", "").strip()
        if binaries:
            cmd.extend(["--copy-from", binaries])
    subprocess.run(cmd, cwd=REPO_ROOT, check=True)


def base_env(config: Path, data_dir: Path, manifests: Path) -> dict[str, str]:
    env = os.environ.copy()
    env.update(
        {
            "SKIPPR_CONFIG_FILE": str(config),
            "SKIPPRD_EL_STORAGE_MODE": "local",
            "DATA_DIR": str(data_dir),
            "DATA_DIR_MIN_FREE_BYTES": "0",
            "DATA_DIR_HIGH_WATERMARK_PCT": "0",
            "USE_LOCAL_PLUGIN_CODE": "1",
            "SKIPPR_LOCAL_RUNTIME_PLUGIN_MANIFEST_DIR": str(manifests),
            "SKIPPR_LOG_LEVEL": "perf",
            "SKIPPR_RUNTIME_LOG_LEVEL": "warn",
            "AWS_EC2_METADATA_DISABLED": "true",
            "AWS_REGION": "us-east-1",
            "AWS_DEFAULT_REGION": "us-east-1",
        }
    )
    env.pop("RUST_LOG", None)
    return env


def _linux_perf() -> str:
    perf = shutil.which("perf")
    if not perf:
        raise PerfError("perf is required for linux profile cells")
    subprocess.run(
        ["sudo", "sysctl", "-w", "kernel.perf_event_paranoid=-1"],
        check=False,
    )
    return perf


PERF_STAT_EVENTS = (
    "task-clock",
    "context-switches",
    "cpu-migrations",
    "page-faults",
    "cycles",
    "instructions",
    "branches",
    "branch-misses",
)


def wrap_profile(cmd: list[str], profile: str, work: Path) -> list[str]:
    if profile in {"", "none"}:
        return cmd
    if profile == "heaptrack":
        heaptrack = shutil.which("heaptrack")
        if not heaptrack:
            raise PerfError("heaptrack is required for profile=heaptrack")
        return [heaptrack, "-o", str(work / "heaptrack"), "--", *cmd]
    if profile == "perf-stat":
        perf = _linux_perf()
        return [
            perf,
            "stat",
            "-e",
            ",".join(PERF_STAT_EVENTS),
            "-o",
            str(work / "perf-stat.txt"),
            "--",
            *cmd,
        ]
    if profile != "flamegraph":
        raise PerfError(f"unknown profile {profile!r}")
    if sys.platform.startswith("linux"):
        perf = _linux_perf()
        return [perf, "record", "-g", "-o", str(work / "perf.data"), "--", *cmd]
    samply = shutil.which("samply")
    if samply:
        return [samply, "record", "-o", str(work / "profile.json.gz"), "--save-only", "--", *cmd]
    log("samply not on PATH; running unprofiled")
    return cmd


def time_prefix() -> list[str]:
    time_bin = Path("/usr/bin/time")
    if not time_bin.is_file():
        return []
    if sys.platform == "darwin":
        return [str(time_bin), "-l"]
    return [str(time_bin), "-v"]


def command_error_detail(text: str) -> str:
    """Keep skipprd/plugin lines. Drop `/usr/bin/time -v` tab-indented stats."""
    body = [ln for ln in text.splitlines() if ln.strip() and not ln.startswith("\t")]
    return "\n".join(body[-20:])[:2000]


def run_logged(
    cmd: list[str],
    *,
    env: dict[str, str],
    cwd: Path | None = None,
    stdin_data: bytes | None = None,
    timeout: int | None = COMMAND_TIMEOUT_SECONDS,
) -> str:
    log("+ " + " ".join(cmd))
    proc = subprocess.Popen(
        cmd,
        cwd=cwd or REPO_ROOT,
        env=env,
        stdin=subprocess.PIPE if stdin_data is not None else subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        start_new_session=True,
    )
    try:
        stdout, stderr = proc.communicate(
            input=stdin_data if stdin_data is not None else None,
            timeout=timeout,
        )
    except subprocess.TimeoutExpired:
        try:
            os.killpg(os.getpgid(proc.pid), signal.SIGKILL)
        except (ProcessLookupError, PermissionError, OSError):
            proc.kill()
        proc.wait()
        raise PerfError(f"command timed out after {timeout}s: {' '.join(cmd)}") from None
    combined = (stdout or b"") + b"\n" + (stderr or b"")
    text = combined.decode("utf-8", errors="replace")
    sys.stdout.write(text)
    if proc.returncode != 0:
        raise PerfError(f"command failed ({proc.returncode}): {' '.join(cmd)}\n{command_error_detail(text)}")
    return text


def wrap_skippr_yml(script: Path) -> Path:
    if script.name == "run_s3_sink.py":
        return script.parent / "skippr_s3_sink.yml"
    return script.parent / "skippr.yml"


def transform_py_of(scenario: dict[str, Any]) -> str:
    raw = scenario.get("transform_py")
    if raw:
        return str(raw)
    return ""


def stage_py_files(config: Path, py_key: str) -> None:
    dest = config.parent
    if py_key == "stamp":
        shutil.copy(HARNESS_DIR / "py_stamp" / "stamp.py", dest / "stamp.py")
        return
    if py_key == "site":
        src = HARNESS_DIR / "py_site_lookup"
        shutil.copy(src / "enrich.py", dest / "enrich.py")
        shutil.copy(src / "lookup.py", dest / "lookup.py")
        return
    raise PerfError(py_key)


def write_skippr_yml(
    path: Path,
    *,
    kind: str,
    source_kind: str,
    source_path: str,
    sink: str,
    warehouse: Path | None,
    flatten: bool,
    extra_source: dict[str, str] | None = None,
    sql: bool | str = False,
    compute: bool | str = False,
    py: bool | str = False,
    partition_fields: str = "",
) -> None:
    """SkipprLake Iceberg catalog is `catalog_table`, never `skippr.store.type`."""
    py_key = "stamp" if py is True else (str(py) if py else "")
    if py_key:
        stage_py_files(path, py_key)
    if kind.startswith("copy"):
        flatten_yaml = ""
        extra_transform = ""
        compute_items: list[str] = []
        if py_key:
            compute_items.append(PY_YAML[py_key])
        if compute_items:
            extra_transform += "      compute:\n" + "".join(compute_items)
        if partition_fields:
            extra_transform += f"      batch_partition_fields: {partition_fields}\n"
        transform_yaml = f"    transform:\n{extra_transform}" if extra_transform else ""
        pipeline_type = "    type: copy\n"
    else:
        flatten_yaml = "      flatten_events: yes\n" if flatten else "      flatten_events: no\n"
        extra_transform = ""
        compute_items: list[str] = []
        sql_key = "compose" if sql is True else (str(sql) if sql else "")
        compute_key = "both" if compute is True else (str(compute) if compute else "")
        if py_key:
            compute_items.append(PY_YAML[py_key])
        if sql_key:
            compute_items.append(SQL_YAML[sql_key])
        if compute_key:
            compute_items.append(COMPUTE_YAML[compute_key])
        if compute_items:
            extra_transform += "      compute:\n" + "".join(compute_items)
        if sink == "kafka":
            extra_transform += "      batch_time_fields: occurred_at\n"
            extra_transform += "      batch_time_unit: day\n"
        transform_yaml = f"    transform:\n{flatten_yaml}{extra_transform}"
        pipeline_type = ""
    if source_kind == "File":
        extra = extra_source or {}
        file_format = extra.get("source_format") or "json"
        source_block = f"""    File:
      path: {source_path}
      format: {file_format}
      batch_size_bytes: 20000000
"""
    elif source_kind == "Stdin":
        source_block = """    Stdin:
      format: json
      mode: batch
      batch_size_bytes: 1048576
"""
    elif source_kind == "Socket":
        source_block = f"""    Socket:
      mode: tcp
      address: {source_path}
      framing: line
      format: json
      batch_size_bytes: 1048576
"""
    elif source_kind == "S3":
        extra = extra_source or {}
        s3_format = extra.get("source_format") or "json"
        source_block = f"""    S3:
      s3_bucket: {extra["s3_bucket"]}
      s3_prefix: {extra["s3_prefix"]}
      endpoint_url: {extra["endpoint_url"]}
      region: auto
      format: {s3_format}
      batch_size_bytes: 2048000
"""
    elif source_kind == "Kafka":
        extra = extra_source or {}
        kafka_format = extra.get("source_format") or "json"
        idle = extra.get("idle_timeout_seconds") or "15"
        source_block = f"""    Kafka:
      brokers: {extra["brokers"]}
      topic: {extra["topic"]}
      group_id: {extra["group_id"]}
      auto_offset_reset: earliest
      security_protocol: PLAINTEXT
      mode: batch
      idle_timeout_seconds: {idle}
      format: {kafka_format}
      batch_size_bytes: 1048576
"""
    elif source_kind == "Postgres":
        extra = extra_source or {}
        source_block = f"""    Postgres:
      host: 127.0.0.1
      port: {extra.get("port") or PG_SNAPSHOT_PORT}
      user: postgres
      password: postgres
      database: {extra.get("database") or "skippr_src"}
      tables:
      - events
      cdc_mode: snapshot
"""
    else:
        raise PerfError(source_kind)
    if sink == "duckdb":
        uri = f"file://{warehouse}"
        sink_block = f"""    Duckdb:
      warehouse: {uri}
      table_namespace: bronze
"""
    elif sink == "skipprlake":
        uri = f"file://{warehouse}"
        sink_block = f"""    SkipprLake:
      warehouse: {uri}
      catalog_table: {STORE_TABLE}
      region: us-east-1
      table_namespace: bronze
      object_store:
        type: file
"""
    elif sink == "postgres":
        sink_block = f"""    Postgres:
      host: 127.0.0.1
      port: {PG_APPEND_PORT}
      user: postgres
      password: postgres
      database: skippr_sink
      schema: public
      sslmode: disable
"""
    elif sink == "file":
        output_dir = (extra_source or {}).get("output_dir", "")
        file_format = (extra_source or {}).get("format") or "jsonl"
        sink_block = f"""    File:
      output_dir: {output_dir}
      format: {file_format}
"""
    elif sink == "clickhouse":
        sink_block = f"""    Clickhouse:
      url: http://127.0.0.1:{CH_HTTP_PORT}
      database: default
      user: default
"""
    elif sink == "kafka":
        extra = extra_source or {}
        brokers = extra.get("kafka_brokers") or f"127.0.0.1:{KAFKA_PORT}"
        topic = extra.get("kafka_topic") or KAFKA_SINK_TOPIC
        sink_block = f"""    Kafka:
      brokers: {brokers}
      topic: {topic}
      format: json
      security_protocol: PLAINTEXT
"""
    else:
        raise PerfError(sink)
    path.write_text(
        f"""skippr:
  workspace: perf
  skipprd_el_storage_mode: local
pipelines:
  {PIPELINE}:
    auto_approve: yes
    env: test
{pipeline_type}    buffer_threshold_bytes: 20000000
    buffer_threshold_seconds: 60
    data_source: data_sources.src
    data_sink: data_sinks.dst
{transform_yaml}
data_sources:
  src:
{source_block}
data_sinks:
  dst:
{sink_block}
""",
        encoding="utf-8",
    )


def start_ddb() -> None:
    from e2e_support import dynamodb_local as ddb_local

    ddb_local.start(port=DDB_PORT, tables=[STORE_TABLE], container=DDB_CONTAINER)


def stop_ddb() -> None:
    from e2e_support import dynamodb_local as ddb_local

    ddb_local.stop(port=DDB_PORT, container=DDB_CONTAINER)


def ddb_local_env(port: int, skipprlake_token: str) -> dict[str, str]:
    """DynamoDB Local for SkipprLake. Do not set AWS_ENDPOINT_URL: that hijacks S3."""
    return {
        "AWS_ENDPOINT_URL_DYNAMODB": f"http://127.0.0.1:{port}",
        "AWS_REGION": "us-east-1",
        "AWS_DEFAULT_REGION": "us-east-1",
        "AWS_EC2_METADATA_DISABLED": "true",
        "SKIPPRLAKE_TOKEN": skipprlake_token,
    }


def apply_ddb_local_env(env: dict[str, str], port: int, skipprlake_token: str) -> None:
    env.update(ddb_local_env(port, skipprlake_token))
    env.setdefault("AWS_ACCESS_KEY_ID", "local")
    env.setdefault("AWS_SECRET_ACCESS_KEY", "local")


def start_kafka() -> str:
    docker = shutil.which("docker")
    if not docker:
        raise PerfError("docker is required")
    subprocess.run([docker, "rm", "-f", KAFKA_CONTAINER], check=False, capture_output=True)
    cmd = [
        docker,
        "run",
        "-d",
        "--name",
        KAFKA_CONTAINER,
        "-p",
        f"{KAFKA_PORT}:9094",
        "-e",
        "KAFKA_CFG_NODE_ID=0",
        "-e",
        "KAFKA_CFG_PROCESS_ROLES=controller,broker",
        "-e",
        "KAFKA_CFG_LISTENERS=PLAINTEXT://:9092,CONTROLLER://:9093,EXTERNAL://:9094",
        "-e",
        "KAFKA_CFG_ADVERTISED_LISTENERS=PLAINTEXT://localhost:9092,EXTERNAL://127.0.0.1:19092",
        "-e",
        "KAFKA_CFG_LISTENER_SECURITY_PROTOCOL_MAP=CONTROLLER:PLAINTEXT,PLAINTEXT:PLAINTEXT,EXTERNAL:PLAINTEXT",
        "-e",
        "KAFKA_CFG_CONTROLLER_QUORUM_VOTERS=0@localhost:9093",
        "-e",
        "KAFKA_CFG_CONTROLLER_LISTENER_NAMES=CONTROLLER",
        "-e",
        "KAFKA_CFG_INTER_BROKER_LISTENER_NAME=PLAINTEXT",
        "-e",
        "KAFKA_CFG_OFFSETS_TOPIC_REPLICATION_FACTOR=1",
        "-e",
        "KAFKA_CFG_TRANSACTION_STATE_LOG_REPLICATION_FACTOR=1",
        "-e",
        "KAFKA_CFG_TRANSACTION_STATE_LOG_MIN_ISR=1",
        "bitnamilegacy/kafka:3.7",
    ]
    subprocess.run(cmd, check=True)
    try:
        from kafka import KafkaProducer
    except ImportError as err:
        raise PerfError("kafka-python is required for Kafka ingest cells") from err
    brokers = f"127.0.0.1:{KAFKA_PORT}"
    last_err = ""
    for _ in range(60):
        try:
            producer = KafkaProducer(
                bootstrap_servers=brokers,
                request_timeout_ms=5000,
            )
            producer.close()
            break
        except Exception as err:
            last_err = str(err)
            time.sleep(1)
    else:
        raise PerfError(f"kafka {KAFKA_CONTAINER} did not become ready: {last_err}")
    ensure_kafka_topic(brokers, KAFKA_SINK_TOPIC)
    return brokers


def ensure_kafka_topic(brokers: str, topic: str) -> None:
    try:
        from kafka import KafkaConsumer
        from kafka.admin import KafkaAdminClient, NewTopic
        from kafka.errors import TopicAlreadyExistsError
    except ImportError as err:
        raise PerfError("kafka-python is required for Kafka destination cells") from err
    admin = KafkaAdminClient(bootstrap_servers=brokers, client_id="skippr-perf-topic")
    try:
        try:
            admin.create_topics(
                [NewTopic(name=topic, num_partitions=1, replication_factor=1)],
                validate_only=False,
            )
        except TopicAlreadyExistsError:
            pass
    finally:
        admin.close()
    last_err = ""
    for _ in range(30):
        consumer = KafkaConsumer(bootstrap_servers=brokers, consumer_timeout_ms=2000)
        try:
            parts = consumer.partitions_for_topic(topic)
            if parts:
                return
            last_err = f"topic {topic} has no partitions"
        except Exception as err:
            last_err = str(err)
        finally:
            consumer.close()
        time.sleep(1)
    raise PerfError(f"kafka topic {topic} was not ready: {last_err}")


def stop_kafka() -> None:
    docker = shutil.which("docker")
    if docker:
        subprocess.run([docker, "rm", "-f", KAFKA_CONTAINER], check=False, capture_output=True)


def clickhouse_http(sql: str) -> str:
    query = urllib.parse.urlencode({"query": sql, "user": "default"})
    url = f"http://127.0.0.1:{CH_HTTP_PORT}/?{query}"
    try:
        with urllib.request.urlopen(url, timeout=30) as resp:
            return resp.read().decode("utf-8")
    except urllib.error.HTTPError as err:
        detail = err.read().decode("utf-8", "replace")
        raise PerfError(f"clickhouse HTTP {err.code}: {detail}") from err


def start_clickhouse() -> None:
    docker = shutil.which("docker")
    if not docker:
        raise PerfError("docker is required")
    subprocess.run([docker, "rm", "-f", CH_CONTAINER], check=False, capture_output=True)
    subprocess.run(
        [
            docker,
            "run",
            "-d",
            "--name",
            CH_CONTAINER,
            "-p",
            f"{CH_HTTP_PORT}:8123",
            "-e",
            "CLICKHOUSE_SKIP_USER_SETUP=1",
            "clickhouse/clickhouse-server:24.8",
        ],
        check=True,
    )
    last_err = ""
    for _ in range(60):
        try:
            if clickhouse_http("SELECT 1").strip() == "1":
                return
        except Exception as err:  # noqa: BLE001 — probe until HTTP is up
            last_err = str(err)
        time.sleep(1)
    raise PerfError(f"clickhouse {CH_CONTAINER} did not become ready: {last_err}")


def stop_clickhouse() -> None:
    docker = shutil.which("docker")
    if docker:
        subprocess.run([docker, "rm", "-f", CH_CONTAINER], check=False, capture_output=True)


def clickhouse_ident(name: str) -> str:
    return "`" + name.replace("`", "``") + "`"


def clickhouse_count_sum() -> tuple[int, int]:
    tables = [line.strip() for line in clickhouse_http("SHOW TABLES").splitlines() if line.strip()]
    if not tables:
        raise PerfError("clickhouse: no tables after sync")
    name = clickhouse_ident(tables[0])
    count = int(clickhouse_http(f"SELECT count() FROM {name}").strip())
    summed = int(float(clickhouse_http(f"SELECT coalesce(sum(amount), 0) FROM {name}").strip()))
    return count, summed


def kafka_row_amount(obj: Any) -> int:
    if not isinstance(obj, dict):
        return 0
    if "amount" in obj:
        return int(obj["amount"])
    payload = obj.get("payload")
    if isinstance(payload, dict):
        after = payload.get("after") if isinstance(payload.get("after"), dict) else payload
        if isinstance(after, dict) and "amount" in after:
            return int(after["amount"])
    after = obj.get("after")
    if isinstance(after, dict) and "amount" in after:
        return int(after["amount"])
    return 0


def consume_kafka_json(brokers: str, topic: str, rows: int) -> tuple[int, int]:
    try:
        from kafka import KafkaConsumer
    except ImportError as err:
        raise PerfError("kafka-python is required for Kafka destination cells") from err
    consumer = KafkaConsumer(
        topic,
        bootstrap_servers=brokers,
        auto_offset_reset="earliest",
        enable_auto_commit=False,
        consumer_timeout_ms=30_000,
        isolation_level="read_committed",
        group_id=f"skippr-perf-sink-{os.getpid()}",
    )
    count = 0
    summed = 0
    try:
        for msg in consumer:
            obj = json.loads(msg.value)
            if isinstance(obj, list):
                count += len(obj)
                summed += sum(kafka_row_amount(item) for item in obj)
            else:
                count += 1
                summed += kafka_row_amount(obj)
            if count >= rows:
                break
    finally:
        consumer.close()
    return count, summed


def load_postgres_events(name: str, db: str, rows: int) -> None:
    docker = shutil.which("docker")
    if not docker:
        raise PerfError("docker is required")
    subprocess.run(
        [
            docker,
            "exec",
            name,
            "psql",
            "-U",
            "postgres",
            "-d",
            db,
            "-c",
            "CREATE TABLE events (id BIGINT PRIMARY KEY, name TEXT NOT NULL, amount BIGINT NOT NULL);",
        ],
        check=True,
    )
    lines = ["id,name,amount"]
    for index in range(1, rows + 1):
        rec = exact_arrow_record(index)
        lines.append(f"{rec['id']},{rec['name']},{rec['amount']}")
    payload = "\n".join(lines) + "\n"
    subprocess.run(
        [
            docker,
            "exec",
            "-i",
            name,
            "psql",
            "-U",
            "postgres",
            "-d",
            db,
            "-c",
            "COPY events FROM STDIN WITH (FORMAT csv, HEADER true)",
        ],
        input=payload,
        text=True,
        check=True,
    )


def bronze_scan_table(warehouse: Path) -> str:
    bronze = warehouse / "bronze"
    if not bronze.is_dir():
        raise PerfError(f"missing bronze dir {bronze}")
    tables: list[Path] = []
    for meta_dir in bronze.rglob("metadata"):
        if meta_dir.is_dir() and any(meta_dir.glob("*.json")):
            tables.append(meta_dir.parent)
    if len(tables) != 1:
        names = [str(path.relative_to(bronze)) for path in tables]
        raise PerfError(f"expected one bronze Iceberg table, got {names or 'none'}")
    return str(tables[0].relative_to(bronze))


def stop_postgres(name: str) -> None:
    docker = shutil.which("docker")
    if docker:
        subprocess.run([docker, "rm", "-f", name], check=False, capture_output=True)


def produce_kafka(brokers: str, topic: str, fmt: str, rows: int) -> None:
    try:
        from kafka import KafkaProducer
    except ImportError as err:
        raise PerfError("kafka-python is required for Kafka ingest cells") from err
    producer = KafkaProducer(
        bootstrap_servers=brokers,
        linger_ms=50,
        batch_size=1_048_576,
        acks="all",
    )
    try:
        for index in range(1, rows + 1):
            producer.send(topic, kafka_payload_bytes(fmt, exact_arrow_record(index)))
        producer.flush(30)
    finally:
        producer.close()


def start_postgres(name: str, port: int, db: str, extra_args: list[str]) -> None:
    docker = shutil.which("docker")
    if not docker:
        raise PerfError("docker is required")
    subprocess.run([docker, "rm", "-f", name], check=False, capture_output=True)
    cmd = [
        docker,
        "run",
        "-d",
        "--name",
        name,
        "-e",
        "POSTGRES_PASSWORD=postgres",
        "-e",
        f"POSTGRES_DB={db}",
        "-p",
        f"{port}:5432",
        "postgres:16-alpine",
        *extra_args,
    ]
    subprocess.run(cmd, check=True)
    for _ in range(60):
        probe = subprocess.run(
            [docker, "exec", name, "psql", "-U", "postgres", "-d", db, "-c", "SELECT 1"],
            capture_output=True,
        )
        if probe.returncode == 0:
            return
        time.sleep(1)
    raise PerfError(f"postgres {name} did not become ready")


def duckdb_scan(warehouse: Path, table: str, sql: str) -> str:
    scan = warehouse / "bronze" / table
    cmd = [
        duckdb_bin(),
        "-csv",
        "-c",
        f"SET unsafe_enable_version_guessing=true; INSTALL iceberg; LOAD iceberg; {sql.format(scan=scan)}",
    ]
    out = subprocess.check_output(cmd, text=True)
    return out.strip().splitlines()[-1]


def stop_skipprd(proc: subprocess.Popen[str], *, timeout: int = 10) -> str:
    if proc.poll() is None:
        try:
            os.killpg(os.getpgid(proc.pid), signal.SIGKILL)
        except (ProcessLookupError, PermissionError, OSError):
            proc.kill()
        try:
            out, _ = proc.communicate(timeout=timeout)
        except subprocess.TimeoutExpired:
            proc.kill()
            out, _ = proc.communicate(timeout=timeout)
        return out or ""
    if proc.stdout is None:
        return ""
    return proc.stdout.read() or ""


def leftover_segs(data_dir: Path) -> int:
    return sum(1 for _ in data_dir.rglob("*.seg"))


def transform_sql_of(scenario: dict[str, Any]) -> str:
    raw = scenario.get("transform_sql")
    if raw:
        return str(raw)
    return ""


def transform_compute_of(scenario: dict[str, Any]) -> str:
    raw = scenario.get("transform_compute")
    if raw is True:
        return "both"
    if raw:
        return str(raw)
    return ""


def expected_dest_rows(scenario: dict[str, Any], rows: int, warmup: bool) -> int:
    measured = expected_filter_rows(rows) if transform_sql_of(scenario) == "filter" else rows
    if not warmup:
        return measured
    if transform_sql_of(scenario) == "filter":
        return measured
    return measured + 1


def expected_dest_amount_sum(scenario: dict[str, Any], rows: int, warmup: bool) -> int:
    if transform_sql_of(scenario) == "filter":
        return expected_amount_sum_range(6, rows)
    return expected_amount_sum(rows) + (10 if warmup else 0)


def parquet_column_names(output: Path) -> set[str]:
    files = list(output.rglob("*.parquet"))
    if not files:
        raise PerfError(f"no parquet files under {output}")
    glob = str(output / "**" / "*.parquet")
    cmd = [
        duckdb_bin(),
        "-csv",
        "-c",
        "SELECT column_name FROM (DESCRIBE SELECT * FROM "
        f"read_parquet('{glob}', union_by_name=true))",
    ]
    out = subprocess.check_output(cmd, text=True)
    return {
        line.strip()
        for line in out.splitlines()
        if line.strip() and line.strip() != "column_name"
    }


def iceberg_column_names(warehouse: Path, table: str) -> set[str]:
    scan = warehouse / "bronze" / table
    cmd = [
        duckdb_bin(),
        "-csv",
        "-c",
        "SET unsafe_enable_version_guessing=true; INSTALL iceberg; LOAD iceberg; "
        f"SELECT column_name FROM (DESCRIBE SELECT * FROM iceberg_scan('{scan}'))",
    ]
    out = subprocess.check_output(cmd, text=True)
    return {
        line.strip()
        for line in out.splitlines()
        if line.strip() and line.strip() != "column_name"
    }


def assert_dest_columns(
    scenario_id: str,
    scenario: dict[str, Any],
    warehouse: Path,
    output: Path | None = None,
) -> None:
    asserts = scenario.get("asserts") or {}
    has = asserts.get("dest_has") or []
    missing = asserts.get("dest_missing") or []
    if isinstance(has, str):
        has = [has]
    if isinstance(missing, str):
        missing = [missing]
    if not has and not missing:
        return
    sink = str(scenario.get("sink") or "")
    if sink == "file":
        if output is None:
            raise PerfError(f"{scenario_id}: file sink dest columns need output dir")
        names = parquet_column_names(output)
    else:
        names = iceberg_column_names(warehouse, PIPELINE)
    for col in has:
        if col not in names:
            raise PerfError(f"{scenario_id}: dest missing {col!r}; columns={sorted(names)}")
    for col in missing:
        if col in names:
            raise PerfError(f"{scenario_id}: dest still has {col!r}; columns={sorted(names)}")


def arm_compaction_hold(data_dir: Path, workspace: str, pipeline: str) -> Path:
    hold = data_dir / f"{workspace}_{pipeline}" / "failpoint"
    hold.parent.mkdir(parents=True, exist_ok=True)
    hold.write_text("hold_before_compaction_sink\n", encoding="utf-8")
    return hold


def disarm_compaction_hold(hold: Path | None) -> None:
    if hold is not None:
        hold.unlink(missing_ok=True)


def duckdb_sql(db: Path, sql: str) -> str:
    cmd = [duckdb_bin(), str(db), "-csv", "-c", sql]
    out = subprocess.check_output(cmd, text=True)
    return out.strip().splitlines()[-1] if out.strip() else ""


def parquet_scan(output: Path, sql: str) -> str:
    files = list(output.rglob("*.parquet"))
    if not files:
        raise PerfError(f"no parquet files under {output}")
    glob = str(output / "**" / "*.parquet")
    cmd = [
        duckdb_bin(),
        "-csv",
        "-c",
        sql.format(glob=glob),
    ]
    out = subprocess.check_output(cmd, text=True)
    return out.strip().splitlines()[-1]


def convert_flamegraph(work: Path) -> None:
    perf_data = work / "perf.data"
    if not perf_data.is_file():
        return
    script = subprocess.run(
        ["perf", "script", "-i", str(perf_data)],
        capture_output=True,
        check=False,
    )
    if script.returncode != 0:
        log("perf script failed; leaving perf.data")
        return
    text = script.stdout.decode("utf-8", errors="replace")
    stacks = fold_perf_script(text)
    collapsed = work / "perf.folded"
    if stacks:
        collapsed.write_text(
            "\n".join(f"{stack} {count}" for stack, count in stacks.items()) + "\n",
            encoding="utf-8",
        )
    svg = work / "flamegraph.svg"
    inferno_flame = shutil.which("inferno-flamegraph")
    if inferno_flame and collapsed.is_file():
        flame = subprocess.run(
            [inferno_flame],
            input=collapsed.read_bytes(),
            capture_output=True,
            check=False,
        )
        if flame.returncode == 0 and flame.stdout:
            svg.write_bytes(flame.stdout)
            return
    flamegraph = shutil.which("flamegraph.pl") or shutil.which("flamegraph")
    if flamegraph and collapsed.is_file():
        flame = subprocess.run(
            [flamegraph],
            input=collapsed.read_bytes(),
            capture_output=True,
            check=False,
        )
        if flame.returncode == 0 and flame.stdout:
            svg.write_bytes(flame.stdout)


def require_profile_outputs(work: Path, profile: str) -> None:
    if profile == "flamegraph" and sys.platform.startswith("linux"):
        if not (work / "perf.folded").is_file():
            raise PerfError("flamegraph produced no perf.folded")
        if not (work / "flamegraph.svg").is_file():
            raise PerfError("flamegraph produced no flamegraph.svg")
    if profile == "heaptrack" and not any(work.glob("heaptrack*")):
        raise PerfError("heaptrack produced no profile")
    if profile == "perf-stat":
        stat = work / "perf-stat.txt"
        if not stat.is_file() or stat.stat().st_size == 0:
            raise PerfError("perf-stat produced no output")


def write_report(path: Path, payload: dict[str, Any]) -> None:
    path.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
    log(f"wrote {path}")


def assert_copy_identity(
    scenario_id: str,
    scenario: dict[str, Any],
    rows: int,
    copied: int,
    ids: set[str],
) -> None:
    if copied != rows:
        raise PerfError(f"{scenario_id}: copied {copied} != {rows}")
    if (scenario.get("asserts") or {}).get("identity"):
        expect = {str(i) for i in range(1, rows + 1)}
        if ids != expect:
            raise PerfError(f"{scenario_id}: identity ids mismatch")


def nested_get(obj: Any, path: str) -> Any:
    cur = obj
    for part in path.split("."):
        if not isinstance(cur, dict) or part not in cur:
            return None
        cur = cur[part]
    return cur


def assert_copy_jsonl_fields(
    scenario_id: str, scenario: dict[str, Any], output: Path
) -> None:
    has = (scenario.get("asserts") or {}).get("dest_has") or []
    if isinstance(has, str):
        has = [has]
    if not has:
        return
    for path in jsonl_object_paths(output):
        for line in read_jsonl_text(path).splitlines():
            if not line.strip():
                continue
            obj = json.loads(line)
            for col in has:
                if nested_get(obj, col) is None:
                    raise PerfError(
                        f"{scenario_id}: copy jsonl missing {col!r} in {path}"
                    )


def assert_perf(events: list[dict[str, Any]], required: list[str]) -> None:
    missing = missing_phases(events, required)
    if missing:
        raise PerfError(f"missing PERF phases {missing}; events={events}")


def assert_scenario_perf(captured: str, scenario: dict[str, Any]) -> list[dict[str, Any]]:
    events = parse_perf_events(captured)
    assert_perf(events, required_perf_for(load_catalog(), scenario))
    asserts = scenario.get("asserts") or {}
    grouped = events_by_phase(events)
    for key, value in asserts.items():
        if not (key.startswith("min_") and key.endswith("_events")):
            continue
        phase = key[len("min_") : -len("_events")]
        got = len(grouped.get(phase) or [])
        need = int(value)
        if got < need:
            raise PerfError(f"expected at least {need} {phase} PERF events, got {got}")
    return events


def ingest_profile_totals(events: list[dict[str, Any]]) -> dict[str, int]:
    grouped = events_by_phase(events)
    profiles = grouped.get("ingest_profile") or []
    if not profiles:
        return {
            "exact_arrow_rows": 0,
            "exact_fallback_rows": 0,
            "legacy_rows": 0,
            "rows": 0,
        }
    last = profiles[-1]
    return {
        "exact_arrow_rows": int(last.get("exact_arrow_rows") or 0),
        "exact_fallback_rows": int(last.get("exact_fallback_rows") or 0),
        "legacy_rows": int(last.get("legacy_rows") or 0),
        "rows": int(last.get("rows") or 0),
    }


def jsonl_object_paths(output: Path) -> list[Path]:
    gzipped = list(output.rglob("*.jsonl.gz"))
    if gzipped:
        return gzipped
    return list(output.rglob("*.jsonl"))


def read_jsonl_text(path: Path) -> str:
    raw = path.read_bytes()
    if path.name.endswith(".jsonl.gz") or raw.startswith(b"\x1f\x8b"):
        raw = gzip.decompress(raw)
    return raw.decode()


def count_jsonl(output: Path) -> tuple[int, set[str]]:
    ids: set[str] = set()
    rows = 0
    for path in jsonl_object_paths(output):
        for line in read_jsonl_text(path).splitlines():
            if not line.strip():
                continue
            rows += 1
            ids.add(str(json.loads(line)["id"]))
    return rows, ids


def run_skipprd(
    skipprd: Path,
    args: list[str],
    *,
    env: dict[str, str],
    work: Path,
    profile: str,
    stdin_data: bytes | None = None,
) -> str:
    prefix = [] if stdin_data is not None else time_prefix()
    cmd = prefix + wrap_profile(
        [str(skipprd), *log_args(env), *args],
        profile,
        work,
    )
    text = run_logged(cmd, env=env, stdin_data=stdin_data)
    convert_flamegraph(work)
    require_profile_outputs(work, profile)
    return text


def run_ingest(scenario_id: str, scenario: dict[str, Any], scale: str, work: Path, profile: str) -> dict[str, Any]:
    rows = row_count(scenario, scale)
    source_kind = "Stdin" if str(scenario.get("source") or "file") == "stdin" else "File"
    source = work / ("stdin" if source_kind == "Stdin" else "source")
    warehouse = work / "warehouse"
    data_dir = work / "data"
    manifests = work / "manifests"
    source.mkdir(parents=True, exist_ok=True)
    warehouse.mkdir(parents=True, exist_ok=True)
    data_dir.mkdir(parents=True, exist_ok=True)
    fixture_kind = str(scenario.get("fixture", "exact_arrow"))
    flatten = bool(scenario.get("flatten_events"))
    ops = transform_sql_of(scenario)
    aggregates = transform_compute_of(scenario)
    py = transform_py_of(scenario)
    source_format = str(scenario.get("source_format") or "json")
    source_ext = fixture_ext(source_format)
    warmup = (
        source_kind == "File"
        and not flatten
        and bool((scenario.get("asserts") or {}).get("exact_arrow_eq_total"))
    )
    sink = str(scenario["sink"])
    output = work / "output"
    extra_source: dict[str, str] = {"source_format": source_format}
    if sink == "file":
        output.mkdir(parents=True, exist_ok=True)
        extra_source["output_dir"] = str(output)
        extra_source["format"] = str(scenario.get("sink_format") or "parquet")
    stdin_payload = work / "stdin.json"
    if source_kind == "Stdin":
        write_records(stdin_payload, fixture_kind, rows, fmt="json")
        write_records(source / "events.json", fixture_kind, 1, fmt="json")
    elif warmup:
        write_records(source / f"warmup.{source_ext}", fixture_kind, 1, fmt=source_format)
    else:
        write_records(source / f"events.{source_ext}", fixture_kind, rows, fmt=source_format)
    config = work / "skippr.yml"

    def write_ingest_yml(kind: str) -> None:
        write_skippr_yml(
            config,
            kind="ingest",
            source_kind=kind,
            source_path=str(source),
            sink=sink,
            warehouse=warehouse,
            flatten=flatten,
            extra_source=extra_source,
            sql=ops or False,
            compute=aggregates or False,
            py=py or False,
        )

    if sink == "skipprlake":
        start_ddb()
    if sink == "postgres":
        start_postgres("skippr-perf-pg", PG_APPEND_PORT, "skippr_sink", [])
    if sink == "clickhouse":
        start_clickhouse()
    if sink == "kafka":
        extra_source["kafka_brokers"] = start_kafka()
        extra_source["kafka_topic"] = KAFKA_SINK_TOPIC
    write_ingest_yml("File" if source_kind == "Stdin" else source_kind)
    try:
        stage_plugins(config, PIPELINE, manifests)
        env = base_env(config, data_dir, manifests)
        if sink == "skipprlake":
            apply_ddb_local_env(env, DDB_PORT, "skippr-perf")
        skipprd = skipprd_bin()
        started = time.perf_counter()
        logs = ""
        stdin_data = stdin_payload.read_bytes() if source_kind == "Stdin" else None
        logs += run_skipprd(
            skipprd,
            ["--config", str(config), "discover", "--pipeline", PIPELINE],
            env=env,
            work=work,
            profile="none",
        )
        if source_kind == "Stdin":
            write_ingest_yml("Stdin")
            stage_plugins(config, PIPELINE, manifests)
            (source / "events.json").unlink(missing_ok=True)
        elif warmup:
            logs += run_skipprd(
                skipprd,
                ["--config", str(config), "sync", "--pipeline", PIPELINE, "--once"],
                env=env,
                work=work,
                profile="none",
            )
            (source / f"warmup.{source_ext}").unlink(missing_ok=True)
            write_records(source / f"events.{source_ext}", fixture_kind, rows, fmt=source_format)
        measured = run_skipprd(
            skipprd,
            ["--config", str(config), "sync", "--pipeline", PIPELINE, "--once"],
            env=env,
            work=work,
            profile=profile,
            stdin_data=stdin_data,
        )
        logs += measured
        wall_ms = int((time.perf_counter() - started) * 1000)
        events = assert_scenario_perf(measured, scenario)
        totals = ingest_profile_totals(events)
        asserts = scenario.get("asserts") or {}
        dest_rows = expected_dest_rows(scenario, rows, warmup)
        if asserts.get("exact_arrow_eq_total"):
            if totals["exact_arrow_rows"] != rows or totals["exact_fallback_rows"] != 0:
                raise PerfError(
                    f"{scenario_id}: exact-Arrow mismatch {totals} expected rows={rows}"
                )
        if "exact_fallback_rows" in asserts and totals["exact_fallback_rows"] != int(
            asserts["exact_fallback_rows"]
        ):
            raise PerfError(f"{scenario_id}: fallback {totals}")
        if "exact_arrow_rows" in asserts and totals["exact_arrow_rows"] != int(
            asserts["exact_arrow_rows"]
        ):
            raise PerfError(f"{scenario_id}: exact_arrow_rows {totals}")
        table = PIPELINE
        ch_count: int | None = None
        ch_sum: int | None = None
        kafka_count: int | None = None
        kafka_sum: int | None = None
        if sink == "clickhouse" and (asserts.get("bronze_count") or asserts.get("amount_sum")):
            ch_count, ch_sum = clickhouse_count_sum()
        if sink == "kafka" and (asserts.get("bronze_count") or asserts.get("amount_sum")):
            kafka_count, kafka_sum = consume_kafka_json(
                extra_source["kafka_brokers"], extra_source["kafka_topic"], dest_rows
            )
        if asserts.get("bronze_count"):
            expect_count = dest_rows
            if sink == "postgres":
                docker = shutil.which("docker")
                assert docker
                count = subprocess.check_output(
                    [
                        docker,
                        "exec",
                        "skippr-perf-pg",
                        "psql",
                        "-U",
                        "postgres",
                        "-d",
                        "skippr_sink",
                        "-Atc",
                        f"SELECT count(*) FROM public.{PIPELINE};",
                    ],
                    text=True,
                ).strip()
                if int(count) != expect_count:
                    raise PerfError(f"{scenario_id}: postgres count {count} != {expect_count}")
            elif sink == "file":
                count = parquet_scan(
                    output,
                    "SELECT count(*) FROM read_parquet('{glob}', union_by_name=true)",
                )
                if int(count) != expect_count:
                    raise PerfError(f"{scenario_id}: parquet count {count} != {expect_count}")
            elif sink == "clickhouse":
                if int(ch_count or 0) != expect_count:
                    raise PerfError(f"{scenario_id}: clickhouse count {ch_count} != {expect_count}")
            elif sink == "kafka":
                if int(kafka_count or 0) != expect_count:
                    raise PerfError(f"{scenario_id}: kafka count {kafka_count} != {expect_count}")
            else:
                count = duckdb_scan(warehouse, table, "SELECT count(*) FROM iceberg_scan('{scan}')")
                if int(count) != expect_count:
                    raise PerfError(f"{scenario_id}: bronze count {count} != {expect_count}")
        if asserts.get("amount_sum") and sink != "postgres":
            if sink == "file":
                summed = parquet_scan(
                    output,
                    "SELECT coalesce(sum(amount),0) FROM read_parquet('{glob}', union_by_name=true)",
                )
            elif sink == "clickhouse":
                summed = str(ch_sum or 0)
            elif sink == "kafka":
                summed = str(kafka_sum or 0)
            else:
                summed = duckdb_scan(
                    warehouse, table, "SELECT coalesce(sum(amount),0) FROM iceberg_scan('{scan}')"
                )
            expect = expected_dest_amount_sum(scenario, rows, warmup)
            if int(float(summed)) != expect:
                raise PerfError(f"{scenario_id}: amount sum {summed} != {expect}")
        if sink not in {"postgres", "clickhouse", "kafka"}:
            assert_dest_columns(scenario_id, scenario, warehouse, output)
        if asserts.get("leftover_seg_count") is not None:
            segs = leftover_segs(data_dir)
            if segs != int(asserts["leftover_seg_count"]):
                raise PerfError(f"{scenario_id}: leftover .seg count {segs}")
        return report_payload(scenario_id, rows, wall_ms, events, logs, work)
    finally:
        if sink == "skipprlake":
            stop_ddb()
        if sink == "postgres":
            stop_postgres("skippr-perf-pg")
        if sink == "clickhouse":
            stop_clickhouse()
        if sink == "kafka":
            stop_kafka()


def write_migration_sql(config: Path, alter: str, table: str = "perf_cell.perf_cell") -> Path:
    sql = alter_sql(alter, table) if table != "perf_cell.perf_cell" else ALTER_SQL[alter]
    directory = config.parent / "migrations"
    directory.mkdir(parents=True, exist_ok=True)
    path = directory / "001.sql"
    path.write_text(sql + "\n", encoding="utf-8")
    return path


def run_ingest_migrate(
    scenario_id: str, scenario: dict[str, Any], scale: str, work: Path, profile: str
) -> dict[str, Any]:
    rows = row_count(scenario, scale)
    source = work / "source"
    warehouse = work / "warehouse"
    data_dir = work / "data"
    manifests = work / "manifests"
    source.mkdir(parents=True, exist_ok=True)
    warehouse.mkdir(parents=True, exist_ok=True)
    data_dir.mkdir(parents=True, exist_ok=True)
    fixture_kind = str(scenario.get("fixture", "exact_arrow"))
    alter = str(scenario["alter"])
    mode = str(scenario.get("mode") or "historical")
    sink = str(scenario["sink"])
    config = work / "skippr.yml"
    write_skippr_yml(
        config,
        kind="ingest",
        source_kind="File",
        source_path=str(source),
        sink=sink,
        warehouse=warehouse,
        flatten=False,
    )
    write_records(source / "events.json", fixture_kind, rows, fmt="json")
    hold: Path | None = None
    ingest_proc: subprocess.Popen[str] | None = None
    try:
        stage_plugins(config, PIPELINE, manifests)
        env = base_env(config, data_dir, manifests)
        skipprd = skipprd_bin()
        started = time.perf_counter()
        logs = run_skipprd(
            skipprd,
            ["--config", str(config), "discover", "--pipeline", PIPELINE],
            env=env,
            work=work,
            profile="none",
        )
        sync_args = ["--config", str(config), "sync", "--pipeline", PIPELINE, "--once"]
        if mode == "stream":
            hold = arm_compaction_hold(data_dir, "perf", PIPELINE)
            cmd = wrap_profile(
                [str(skipprd), *log_args(env), *sync_args],
                profile,
                work,
            )
            log("+ " + " ".join(cmd))
            ingest_proc = subprocess.Popen(
                cmd,
                cwd=REPO_ROOT,
                env=env,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                start_new_session=True,
            )
            deadline = time.time() + 90
            while time.time() < deadline and ingest_proc.poll() is None:
                if leftover_segs(data_dir) > 0:
                    break
                time.sleep(0.2)
            if ingest_proc.poll() is not None:
                out = ingest_proc.stdout.read() if ingest_proc.stdout else ""
                raise PerfError(f"{scenario_id}: compaction hold never engaged: {out}")
            (source / "events.json").unlink(missing_ok=True)
            logs += stop_skipprd(ingest_proc)
            ingest_proc = None
            write_migration_sql(config, alter)
            logs += run_skipprd(
                skipprd,
                ["--config", str(config), "migrate", "--pipeline", PIPELINE],
                env=env,
                work=work,
                profile="none",
            )
            disarm_compaction_hold(hold)
            hold = None
            if leftover_segs(data_dir) == 0:
                raise PerfError(f"{scenario_id}: stream migrate expected leftover WAL")
            if scenario.get("continue_ingest"):
                write_records(
                    source / "events_b.json",
                    fixture_kind,
                    rows,
                    fmt="json",
                    start=rows + 1,
                )
            measured = run_skipprd(
                skipprd,
                sync_args,
                env=env,
                work=work,
                profile=profile,
            )
            logs += measured
        else:
            measured = run_skipprd(
                skipprd,
                sync_args,
                env=env,
                work=work,
                profile=profile,
            )
            logs += measured
            write_migration_sql(config, alter)
            logs += run_skipprd(
                skipprd,
                ["--config", str(config), "migrate", "--pipeline", PIPELINE],
                env=env,
                work=work,
                profile="none",
            )
            if scenario.get("continue_ingest"):
                (source / "events.json").unlink(missing_ok=True)
                write_records(
                    source / "events_b.json",
                    fixture_kind,
                    rows,
                    fmt="json",
                    start=rows + 1,
                )
                logs += run_skipprd(
                    skipprd,
                    sync_args,
                    env=env,
                    work=work,
                    profile="none",
                )
        wall_ms = int((time.perf_counter() - started) * 1000)
        events = assert_scenario_perf(logs if mode == "stream" else measured, scenario)
        asserts = scenario.get("asserts") or {}
        expect_rows = rows * 2 if scenario.get("continue_ingest") else rows
        if asserts.get("bronze_count"):
            count = duckdb_scan(warehouse, PIPELINE, "SELECT count(*) FROM iceberg_scan('{scan}')")
            if int(count) != expect_rows:
                raise PerfError(f"{scenario_id}: bronze count {count} != {expect_rows}")
        if asserts.get("amount_sum"):
            summed = duckdb_scan(
                warehouse, PIPELINE, "SELECT coalesce(sum(amount),0) FROM iceberg_scan('{scan}')"
            )
            if int(float(summed)) != expected_amount_sum(expect_rows):
                raise PerfError(f"{scenario_id}: amount sum {summed}")
        assert_dest_columns(scenario_id, scenario, warehouse)
        return report_payload(scenario_id, rows, wall_ms, events, logs, work)
    finally:
        disarm_compaction_hold(hold)
        if ingest_proc is not None:
            ingest_proc.kill()
            ingest_proc.communicate(timeout=30)


def run_copy(scenario_id: str, scenario: dict[str, Any], scale: str, work: Path, profile: str) -> dict[str, Any]:
    rows = row_count(scenario, scale)
    source = work / "source"
    output = work / "output"
    data_dir = work / "data"
    manifests = work / "manifests"
    source.mkdir(parents=True, exist_ok=True)
    output.mkdir(parents=True, exist_ok=True)
    data_dir.mkdir(parents=True, exist_ok=True)
    fixture_kind = str(scenario.get("fixture", "exact_arrow"))
    write_ndjson(source / "events.json", fixture_kind, rows)
    config = work / "skippr.yml"
    py = transform_py_of(scenario)
    write_skippr_yml(
        config,
        kind="copy",
        source_kind="File",
        source_path=str(source),
        sink="file",
        warehouse=None,
        flatten=False,
        extra_source={"output_dir": str(output)},
        py=py or False,
        partition_fields=str(scenario.get("batch_partition_fields") or ""),
    )
    stage_plugins(config, PIPELINE, manifests)
    env = base_env(config, data_dir, manifests)
    skipprd = skipprd_bin()
    started = time.perf_counter()
    logs = run_skipprd(
        skipprd,
        ["--config", str(config), "sync", "--pipeline", PIPELINE, "--once"],
        env=env,
        work=work,
        profile=profile,
    )
    wall_ms = int((time.perf_counter() - started) * 1000)
    events = assert_scenario_perf(logs, scenario)
    copied, ids = count_jsonl(output)
    assert_copy_identity(scenario_id, scenario, rows, copied, ids)
    assert_copy_jsonl_fields(scenario_id, scenario, output)
    return report_payload(scenario_id, rows, wall_ms, events, logs, work)


def run_copy_stdin(scenario_id: str, scenario: dict[str, Any], scale: str, work: Path, profile: str) -> dict[str, Any]:
    rows = row_count(scenario, scale)
    output = work / "output"
    data_dir = work / "data"
    manifests = work / "manifests"
    output.mkdir(parents=True, exist_ok=True)
    data_dir.mkdir(parents=True, exist_ok=True)
    payload_path = work / "stdin.json"
    write_ndjson(payload_path, "exact_arrow", rows)
    config = work / "skippr.yml"
    write_skippr_yml(
        config,
        kind="copy",
        source_kind="Stdin",
        source_path="",
        sink="file",
        warehouse=None,
        flatten=False,
        extra_source={"output_dir": str(output)},
    )
    stage_plugins(config, PIPELINE, manifests)
    env = base_env(config, data_dir, manifests)
    skipprd = skipprd_bin()
    started = time.perf_counter()
    logs = run_skipprd(
        skipprd,
        ["--config", str(config), "sync", "--pipeline", PIPELINE, "--once"],
        env=env,
        work=work,
        profile=profile,
        stdin_data=payload_path.read_bytes(),
    )
    wall_ms = int((time.perf_counter() - started) * 1000)
    events = assert_scenario_perf(logs, scenario)
    copied, ids = count_jsonl(output)
    assert_copy_identity(scenario_id, scenario, rows, copied, ids)
    return report_payload(scenario_id, rows, wall_ms, events, logs, work)


def run_copy_socket(scenario_id: str, scenario: dict[str, Any], scale: str, work: Path, profile: str) -> dict[str, Any]:
    rows = row_count(scenario, scale)
    output = work / "output"
    data_dir = work / "data"
    manifests = work / "manifests"
    output.mkdir(parents=True, exist_ok=True)
    data_dir.mkdir(parents=True, exist_ok=True)
    sock = socket.socket()
    sock.bind(("127.0.0.1", 0))
    port = sock.getsockname()[1]
    sock.close()
    address = f"127.0.0.1:{port}"
    payload_path = work / "socket.json"
    write_ndjson(payload_path, "exact_arrow", rows)
    config = work / "skippr.yml"
    write_skippr_yml(
        config,
        kind="copy",
        source_kind="Socket",
        source_path=address,
        sink="file",
        warehouse=None,
        flatten=False,
        extra_source={"output_dir": str(output)},
    )
    stage_plugins(config, PIPELINE, manifests)
    env = base_env(config, data_dir, manifests)
    env["SKIPPR_RUNTIME_ONCE_IDLE_TIMEOUT_SECONDS"] = "2"
    skipprd = skipprd_bin()
    cmd = time_prefix() + wrap_profile(
        [
            str(skipprd),
            *log_args(env),
            "--config",
            str(config),
            "sync",
            "--pipeline",
            PIPELINE,
            "--once",
        ],
        profile,
        work,
    )
    log("+ " + " ".join(cmd))
    proc = subprocess.Popen(
        cmd,
        cwd=REPO_ROOT,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
    )

    def send() -> None:
        deadline = time.time() + 30
        while time.time() < deadline:
            try:
                with socket.create_connection(("127.0.0.1", port), timeout=1) as conn:
                    conn.sendall(payload_path.read_bytes())
                return
            except OSError:
                time.sleep(0.2)
        raise PerfError("socket source never accepted a connection")

    sender = threading.Thread(target=send, daemon=True)
    sender.start()
    started = time.perf_counter()
    out, _ = proc.communicate(timeout=300)
    wall_ms = int((time.perf_counter() - started) * 1000)
    text = (out or b"").decode("utf-8", errors="replace")
    sys.stdout.write(text)
    if proc.returncode != 0:
        raise PerfError(f"socket copy failed: {proc.returncode}")
    sender.join(timeout=5)
    logs = text
    convert_flamegraph(work)
    events = assert_scenario_perf(logs, scenario)
    copied, ids = count_jsonl(output)
    assert_copy_identity(scenario_id, scenario, rows, copied, ids)
    return report_payload(scenario_id, rows, wall_ms, events, logs, work)


def run_wrap_existing(scenario_id: str, scenario: dict[str, Any], work: Path) -> dict[str, Any]:
    script = REPO_ROOT / str(scenario["script"])
    env = os.environ.copy()
    env["SKIPPRD_PATH"] = str(skipprd_bin())
    env["COPY_WORK"] = str(work)
    env["SKIPPR_LOG_LEVEL"] = "perf"
    env.pop("RUST_LOG", None)
    if "s3" in scenario_id:
        account = os.environ["R2_ACCOUNT_ID"]
        env["R2_S3_ENDPOINT"] = f"https://{account}.r2.cloudflarestorage.com"
        env["COPY_S3_PREFIX"] = f"perf/{os.environ.get('GITHUB_RUN_ID', 'local')}/{scenario_id}/"
        env["AWS_ACCESS_KEY_ID"] = os.environ["R2_ACCESS_KEY_ID"]
        env["AWS_SECRET_ACCESS_KEY"] = os.environ["R2_SECRET_ACCESS_KEY"]
        env["AWS_DEFAULT_REGION"] = "auto"
        env["AWS_EC2_METADATA_DISABLED"] = "true"
        manifests = work / "manifests"
        yml = wrap_skippr_yml(script)
        if yml.is_file():
            pipeline = {
                "run_matrix.py": "s3_file_copy",
                "run_s3_sink.py": "file_s3_copy",
                "run.py": "s3_s3_copy",
            }.get(script.name, "")
            if pipeline:
                stage_plugins(yml, pipeline, manifests)
                env["SKIPPR_LOCAL_RUNTIME_PLUGIN_MANIFEST_DIR"] = str(manifests)
                env["USE_LOCAL_PLUGIN_CODE"] = "1"
    else:
        manifests = work / "manifests"
        yml = REPO_ROOT / ".github" / "actions" / "e2e" / "file_copy" / "skippr.yml"
        stage_plugins(yml, "file_copy", manifests)
        env["SKIPPR_LOCAL_RUNTIME_PLUGIN_MANIFEST_DIR"] = str(manifests)
        env["USE_LOCAL_PLUGIN_CODE"] = "1"
    started = time.perf_counter()
    logs = run_logged([sys.executable, str(script)], env=env)
    wall_ms = int((time.perf_counter() - started) * 1000)
    events = assert_scenario_perf(logs, scenario)
    return report_payload(scenario_id, 0, wall_ms, events, logs, work)


def assert_iceberg_count_sum(
    scenario_id: str,
    scenario: dict[str, Any],
    warehouse: Path,
    table: str,
    rows: int,
) -> None:
    asserts = scenario.get("asserts") or {}
    if asserts.get("bronze_count"):
        count = duckdb_scan(warehouse, table, "SELECT count(*) FROM iceberg_scan('{scan}')")
        if int(count) != rows:
            raise PerfError(f"{scenario_id}: bronze count {count} != {rows}")
    if asserts.get("amount_sum"):
        summed = duckdb_scan(
            warehouse, table, "SELECT coalesce(sum(amount),0) FROM iceberg_scan('{scan}')"
        )
        expect = expected_amount_sum(rows)
        if int(float(summed)) != expect:
            raise PerfError(f"{scenario_id}: amount sum {summed} != {expect}")


def run_s3_ingest(scenario_id: str, scenario: dict[str, Any], scale: str, work: Path, profile: str) -> dict[str, Any]:
    import boto3
    from botocore.config import Config as BotoConfig

    rows = row_count(scenario, scale)
    sink = str(scenario.get("sink") or "skipprlake")
    source_format = str(scenario.get("source_format") or "json")
    ext = fixture_ext(source_format)
    warehouse = work / "warehouse"
    data_dir = work / "data"
    manifests = work / "manifests"
    warehouse.mkdir(parents=True, exist_ok=True)
    data_dir.mkdir(parents=True, exist_ok=True)
    payload = work / f"events.{ext}"
    write_records(payload, str(scenario.get("fixture", "exact_arrow")), rows, fmt=source_format)
    account = os.environ["R2_ACCOUNT_ID"]
    endpoint = f"https://{account}.r2.cloudflarestorage.com"
    prefix = f"perf-ingest/{os.environ.get('GITHUB_RUN_ID', 'local')}/{scenario_id}/"
    client = boto3.client(
        "s3",
        endpoint_url=endpoint,
        aws_access_key_id=os.environ["R2_ACCESS_KEY_ID"],
        aws_secret_access_key=os.environ["R2_SECRET_ACCESS_KEY"],
        region_name="auto",
        config=BotoConfig(signature_version="s3v4"),
    )
    key = prefix + f"events.{ext}"
    client.put_object(Bucket="skippr-e2e-sample-data", Key=key, Body=payload.read_bytes())
    if sink == "skipprlake":
        start_ddb()
    config = work / "skippr.yml"
    write_skippr_yml(
        config,
        kind="ingest",
        source_kind="S3",
        source_path="",
        sink=sink,
        warehouse=warehouse,
        flatten=False,
        extra_source={
            "s3_bucket": "skippr-e2e-sample-data",
            "s3_prefix": prefix,
            "endpoint_url": endpoint,
            "source_format": source_format,
        },
    )
    try:
        stage_plugins(config, PIPELINE, manifests)
        env = base_env(config, data_dir, manifests)
        env.update(
            {
                "AWS_ACCESS_KEY_ID": os.environ["R2_ACCESS_KEY_ID"],
                "AWS_SECRET_ACCESS_KEY": os.environ["R2_SECRET_ACCESS_KEY"],
                "AWS_DEFAULT_REGION": "auto",
                "AWS_EC2_METADATA_DISABLED": "true",
            }
        )
        if sink == "skipprlake":
            apply_ddb_local_env(env, DDB_PORT, "skippr-perf")
        skipprd = skipprd_bin()
        started = time.perf_counter()
        logs = run_skipprd(
            skipprd,
            ["--config", str(config), "discover", "--pipeline", PIPELINE],
            env=env,
            work=work,
            profile="none",
        )
        measured = run_skipprd(
            skipprd,
            ["--config", str(config), "sync", "--pipeline", PIPELINE, "--once"],
            env=env,
            work=work,
            profile=profile,
        )
        logs += measured
        wall_ms = int((time.perf_counter() - started) * 1000)
        events = assert_scenario_perf(measured, scenario)
        assert_iceberg_count_sum(scenario_id, scenario, warehouse, PIPELINE, rows)
        return report_payload(scenario_id, rows, wall_ms, events, logs, work)
    finally:
        if sink == "skipprlake":
            stop_ddb()
        client.delete_object(Bucket="skippr-e2e-sample-data", Key=key)


def run_kafka_ingest(
    scenario_id: str, scenario: dict[str, Any], scale: str, work: Path, profile: str
) -> dict[str, Any]:
    rows = row_count(scenario, scale)
    sink = str(scenario.get("sink") or "duckdb")
    source_format = str(scenario.get("source_format") or "json")
    warehouse = work / "warehouse"
    data_dir = work / "data"
    manifests = work / "manifests"
    warehouse.mkdir(parents=True, exist_ok=True)
    data_dir.mkdir(parents=True, exist_ok=True)
    brokers = start_kafka()
    if sink == "skipprlake":
        start_ddb()
    try:
        produce_kafka(brokers, KAFKA_TOPIC, source_format, rows)
        time.sleep(2)
        config = work / "skippr.yml"
        run_id = os.environ.get("GITHUB_RUN_ID", "local")

        def write_kafka_yml(group_id: str) -> None:
            write_skippr_yml(
                config,
                kind="ingest",
                source_kind="Kafka",
                source_path="",
                sink=sink,
                warehouse=warehouse,
                flatten=False,
                extra_source={
                    "brokers": brokers,
                    "topic": KAFKA_TOPIC,
                    "group_id": group_id,
                    "source_format": source_format,
                    "idle_timeout_seconds": "15",
                },
            )

        write_kafka_yml(f"{scenario_id}-{run_id}-discover")
        stage_plugins(config, PIPELINE, manifests)
        env = base_env(config, data_dir, manifests)
        if sink == "skipprlake":
            apply_ddb_local_env(env, DDB_PORT, "skippr-perf")
        skipprd = skipprd_bin()
        started = time.perf_counter()
        logs = run_skipprd(
            skipprd,
            ["--config", str(config), "discover", "--pipeline", PIPELINE],
            env=env,
            work=work,
            profile="none",
        )
        write_kafka_yml(f"{scenario_id}-{run_id}-sync")
        measured = run_skipprd(
            skipprd,
            ["--config", str(config), "sync", "--pipeline", PIPELINE, "--once"],
            env=env,
            work=work,
            profile=profile,
        )
        logs += measured
        wall_ms = int((time.perf_counter() - started) * 1000)
        events = assert_scenario_perf(measured, scenario)
        assert_iceberg_count_sum(scenario_id, scenario, warehouse, KAFKA_TABLE, rows)
        return report_payload(scenario_id, rows, wall_ms, events, logs, work)
    finally:
        if sink == "skipprlake":
            stop_ddb()
        stop_kafka()


def run_duckdb_ingest(
    scenario_id: str, scenario: dict[str, Any], scale: str, work: Path
) -> dict[str, Any]:
    rows = row_count(scenario, scale)
    pattern = str(scenario.get("duckdb_pattern") or "")
    fixture_kind = str(scenario.get("fixture", "exact_arrow"))
    source = work / "source"
    source.mkdir(parents=True, exist_ok=True)
    db = work / "duckdb-baseline.db"
    if pattern == "ndjson":
        path = write_ndjson(source / "events.json", fixture_kind, rows)
        sql = f"CREATE TABLE events AS SELECT * FROM read_ndjson('{path}');"
    elif pattern == "csv":
        path = write_csv(source / "events.csv", fixture_kind, rows)
        sql = f"CREATE TABLE events AS SELECT * FROM read_csv('{path}', header=true);"
    elif pattern == "json_array":
        path = write_json_array(source / "events.json", fixture_kind, rows)
        sql = f"CREATE TABLE events AS SELECT * FROM read_json('{path}', format='array');"
    elif pattern == "insert_values":
        sql_path = write_insert_sql(source / "insert.sql", rows)
        sql = f".read '{sql_path}'"
    else:
        raise PerfError(f"{scenario_id}: unknown duckdb_pattern {pattern!r}")
    env = os.environ.copy()
    started = time.perf_counter()
    captured = run_logged([duckdb_bin(), str(db), "-c", sql], env=env)
    wall_ms = int((time.perf_counter() - started) * 1000)
    logs = captured + f'\nPERF_EVENT {{"phase":"sync","elapsed_ms":{wall_ms},"rows":{rows},"bytes":0}}\n'
    events = assert_scenario_perf(logs, scenario)
    asserts = scenario.get("asserts") or {}
    if asserts.get("row_count"):
        count = duckdb_sql(db, "SELECT count(*) FROM events;")
        if int(count) != rows:
            raise PerfError(f"{scenario_id}: duckdb count {count} != {rows}")
    if asserts.get("amount_sum"):
        summed = duckdb_sql(db, "SELECT coalesce(sum(amount),0) FROM events;")
        expect = expected_amount_sum(rows)
        if int(float(summed)) != expect:
            raise PerfError(f"{scenario_id}: duckdb amount sum {summed} != {expect}")
    return report_payload(scenario_id, rows, wall_ms, events, logs, work)


def report_payload(
    scenario_id: str,
    rows: int,
    wall_ms: int,
    events: list[dict[str, Any]],
    logs: str,
    work: Path,
) -> dict[str, Any]:
    grouped = events_by_phase(events)
    sync_events = grouped.get("sync") or []
    elapsed = int(sync_events[-1]["elapsed_ms"]) if sync_events else wall_ms
    persist = grouped.get("wal_persist") or []
    compact = grouped.get("wal_compact") or []
    reclaim = grouped.get("wal_reclaim") or []
    profile = ingest_profile_totals(events)
    bytes_total = 0
    if sync_events:
        bytes_total = int(sync_events[-1].get("bytes") or 0)
    ipc_events = grouped.get("plugin_ipc") or []
    ipc = ipc_events[-1] if ipc_events else {}
    payload = {
        "scenario": scenario_id,
        "rows": rows,
        "wall_ms": wall_ms,
        "elapsed_ms": elapsed,
        "rows_per_s": (rows / (elapsed / 1000.0)) if elapsed and rows else 0,
        "bytes_per_s": (bytes_total / (elapsed / 1000.0)) if elapsed and bytes_total else 0,
        "exact_arrow_rows": profile["exact_arrow_rows"],
        "exact_fallback_rows": profile["exact_fallback_rows"],
        "legacy_rows": profile["legacy_rows"],
        "plugin_spawn_ms": ipc.get("spawn_ms"),
        "plugin_apply_ms": ipc.get("apply_ms"),
        "wal_persist_events": len(persist),
        "wal_compact_events": len(compact),
        "wal_reclaim_events": len(reclaim),
        "perf_events": events,
    }
    (work / "perf.log").write_text(logs, encoding="utf-8")
    write_report(work / "perf-report.json", payload)
    return payload


def run_pg_snapshot_ingest(
    scenario_id: str, scenario: dict[str, Any], scale: str, work: Path, profile: str
) -> dict[str, Any]:
    rows = row_count(scenario, scale)
    warehouse = work / "warehouse"
    data_dir = work / "data"
    manifests = work / "manifests"
    warehouse.mkdir(parents=True, exist_ok=True)
    data_dir.mkdir(parents=True, exist_ok=True)
    sink = str(scenario["sink"])
    extra_source: dict[str, str] = {
        "port": str(PG_SNAPSHOT_PORT),
        "database": "skippr_src",
    }
    config = work / "skippr.yml"
    start_postgres(PG_SNAPSHOT_CONTAINER, PG_SNAPSHOT_PORT, "skippr_src", [])
    load_postgres_events(PG_SNAPSHOT_CONTAINER, "skippr_src", rows)
    if sink == "skipprlake":
        start_ddb()
    if sink == "clickhouse":
        start_clickhouse()
    write_skippr_yml(
        config,
        kind="ingest",
        source_kind="Postgres",
        source_path="",
        sink=sink,
        warehouse=warehouse,
        flatten=False,
        extra_source=extra_source,
    )
    try:
        stage_plugins(config, PIPELINE, manifests)
        env = base_env(config, data_dir, manifests)
        if sink == "skipprlake":
            apply_ddb_local_env(env, DDB_PORT, "skippr-perf")
        skipprd = skipprd_bin()
        started = time.perf_counter()
        logs = run_skipprd(
            skipprd,
            ["--config", str(config), "discover", "--pipeline", PIPELINE],
            env=env,
            work=work,
            profile="none",
        )
        measured = run_skipprd(
            skipprd,
            ["--config", str(config), "sync", "--pipeline", PIPELINE, "--once"],
            env=env,
            work=work,
            profile=profile,
        )
        logs += measured
        wall_ms = int((time.perf_counter() - started) * 1000)
        events = assert_scenario_perf(measured, scenario)
        asserts = scenario.get("asserts") or {}
        if sink == "clickhouse":
            ch_count, ch_sum = clickhouse_count_sum()
            if asserts.get("bronze_count") and int(ch_count) != rows:
                raise PerfError(f"{scenario_id}: clickhouse count {ch_count} != {rows}")
            if asserts.get("amount_sum") and int(ch_sum) != expected_amount_sum(rows):
                raise PerfError(f"{scenario_id}: clickhouse amount sum {ch_sum}")
        else:
            table = bronze_scan_table(warehouse)
            if asserts.get("bronze_count"):
                count = duckdb_scan(warehouse, table, "SELECT count(*) FROM iceberg_scan('{scan}')")
                if int(count) != rows:
                    raise PerfError(f"{scenario_id}: bronze count {count} != {rows}")
            if asserts.get("amount_sum"):
                summed = duckdb_scan(
                    warehouse, table, "SELECT coalesce(sum(amount),0) FROM iceberg_scan('{scan}')"
                )
                expect = expected_amount_sum(rows)
                if int(float(summed)) != expect:
                    raise PerfError(f"{scenario_id}: amount sum {summed} != {expect}")
        return report_payload(scenario_id, rows, wall_ms, events, logs, work)
    finally:
        stop_postgres(PG_SNAPSHOT_CONTAINER)
        if sink == "skipprlake":
            stop_ddb()
        if sink == "clickhouse":
            stop_clickhouse()


def run_scenario(scenario_id: str, scale: str, work: Path, profile: str) -> dict[str, Any]:
    catalog = load_catalog()
    scenario = catalog["scenarios"][scenario_id]
    if scenario.get("secrets") == "r2" and scenario.get("skip_if_missing_secrets") and not r2_ready():
        if os.environ.get("GITHUB_ACTIONS"):
            raise PerfError(f"{scenario_id}: R2 secrets required on CI")
        log(f"{scenario_id}: skipping; R2 secrets not present")
        payload = {"scenario": scenario_id, "skipped": "missing_r2_secrets"}
        write_report(work / "perf-report.json", payload)
        return payload
    if scenario.get("requires") == "docker" and not docker_ready():
        if os.environ.get("GITHUB_ACTIONS"):
            raise PerfError(f"{scenario_id}: docker required on CI")
        log(f"{scenario_id}: skipping; docker not available")
        payload = {"scenario": scenario_id, "skipped": "missing_docker"}
        write_report(work / "perf-report.json", payload)
        return payload
    kind = scenario_kind(scenario)
    if kind == "ingest":
        return run_ingest(scenario_id, scenario, scale, work, profile)
    if kind == "ingest_migrate":
        return run_ingest_migrate(scenario_id, scenario, scale, work, profile)
    if kind == "copy":
        return run_copy(scenario_id, scenario, scale, work, profile)
    if kind == "copy_stdin":
        return run_copy_stdin(scenario_id, scenario, scale, work, profile)
    if kind == "copy_socket":
        return run_copy_socket(scenario_id, scenario, scale, work, profile)
    if kind == "wrap_existing":
        return run_wrap_existing(scenario_id, scenario, work)
    if kind == "ingest_s3":
        return run_s3_ingest(scenario_id, scenario, scale, work, profile)
    if kind == "ingest_kafka":
        return run_kafka_ingest(scenario_id, scenario, scale, work, profile)
    if kind == "ingest_pg_snapshot":
        return run_pg_snapshot_ingest(scenario_id, scenario, scale, work, profile)
    if kind == "duckdb_ingest":
        return run_duckdb_ingest(scenario_id, scenario, scale, work)
    if kind == "query_after_ingest":
        from query import run_query_after_ingest

        return run_query_after_ingest(scenario_id, scenario, scale, work, profile)
    if kind == "query_after_cdc":
        from query import run_query_after_cdc

        return run_query_after_cdc(scenario_id, scenario, work, profile)
    raise PerfError(f"unknown kind {kind}")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="skippr-perf e2e correctness + timings")
    parser.add_argument("--scenario", required=True, help="Scenario id or comma-separated ids")
    parser.add_argument("--scale", choices=("smoke", "ci", "linux"), default="smoke")
    parser.add_argument(
        "--profile",
        choices=("none", "flamegraph", "heaptrack", "perf-stat"),
        default="none",
    )
    parser.add_argument("--work", default="")
    args = parser.parse_args(argv)
    catalog = load_catalog()
    ids = [part.strip() for part in args.scenario.split(",") if part.strip()]
    unknown = [item for item in ids if item not in catalog["scenarios"]]
    if unknown:
        raise SystemExit(f"unknown scenario(s): {unknown}")
    failures: list[str] = []
    for scenario_id in ids:
        work = Path(args.work) if args.work else Path(tempfile.mkdtemp(prefix=f"skippr-perf-{scenario_id}-"))
        work = work / scenario_id if args.work else work
        work.mkdir(parents=True, exist_ok=True)
        log(f"running {scenario_id} work={work}")
        try:
            run_scenario(scenario_id, args.scale, work, args.profile)
        except Exception as err:  # noqa: BLE001 — harness reports then continues comma-ids
            log(f"{scenario_id} FAILED: {err}")
            failures.append(scenario_id)
            (work / "perf-report.json").write_text(
                json.dumps({"scenario": scenario_id, "error": str(err)}, indent=2) + "\n",
                encoding="utf-8",
            )
            if len(ids) == 1:
                raise
    if failures:
        raise SystemExit(f"failed: {failures}")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except PerfError as err:
        print(f"skippr-perf failed: {err}", file=sys.stderr)
        raise SystemExit(1)
