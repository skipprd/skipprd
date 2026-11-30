#!/usr/bin/env python3
"""Rust CI/CD must ship the host plus the full plugin catalog on linux x86 and darwin arm64."""

from __future__ import annotations

import subprocess
import textwrap
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
RUST = ROOT / ".github" / "workflows" / "rust.yml"
BUILD_RELEASE = ROOT / ".github" / "actions" / "rust-build-release" / "action.yaml"
RELEASE_DOCS = ROOT / "docs" / "docs" / "maintainers" / "release-workflow.md"


class ReleaseNotesTests(unittest.TestCase):
    def test_release_notes_are_the_tag_section_of_changelog_md(self) -> None:
        import sys

        sys.path.insert(0, str(ROOT / ".github" / "scripts"))
        from release_notes import section

        changelog = "# Changelog\n\n## [2.0.0]\n\n### Breaking\n\n- b\n\n## [1.0.0] - 2024-01-01\n\n- a\n"
        self.assertEqual(section(changelog, "2.0.0"), "### Breaking\n\n- b\n")
        self.assertEqual(section(changelog, "1.0.0"), "- a\n")
        with self.assertRaises(SystemExit):
            section(changelog, "3.0.0")
        with self.assertRaises(SystemExit):
            section("## [4.0.0]\n\n## [3.0.0]\n- c\n", "4.0.0")

    def test_beta_release_notes_fall_back_to_unreleased(self) -> None:
        import sys

        sys.path.insert(0, str(ROOT / ".github" / "scripts"))
        from release_notes import notes_for_tag

        changelog = "# Changelog\n\n## [Unreleased]\n\n- wip\n\n## [1.0.0]\n\n- a\n"
        self.assertEqual(notes_for_tag(changelog, "1.0.1-beta-1"), "- wip\n")
        self.assertEqual(notes_for_tag(changelog, "1.0.0"), "- a\n")

    def test_github_release_reads_changelog_md_only(self) -> None:
        text = RUST.read_text(encoding="utf-8")
        self.assertNotIn("CHANGELOG.txt", text)
        self.assertIn(
            'python3 .github/scripts/release_notes.py "${{ github.ref_name }}" > release-notes.md', text
        )
        self.assertEqual(text.count("--notes-file release-notes.md"), 2)
        self.assertFalse((ROOT / "CHANGELOG.txt").exists())

    def test_missing_release_notes_stop_every_publish_job(self) -> None:
        text = RUST.read_text(encoding="utf-8")
        self.assertEqual(text.count("release_notes.py"), 1)
        notes_job = text[text.index("  release_notes:") : text.index("  publish_runtime_plugins:")]
        self.assertIn("release_notes.py", notes_job)
        self.assertIn("github.ref != 'refs/tags/0.0.0'", notes_job)
        self.assertIn("name: release-notes", notes_job)
        for name in ("publish_runtime_plugins", "publish_skipprd"):
            start = text.index(f"  {name}:")
            job = text[start : text.index("    steps:", start)]
            self.assertIn("- release_notes", job, name)
        publish = text[text.index("  publish_skipprd:") :]
        self.assertIn("name: release-notes", publish)

        ci = (ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
        job = ci[ci.index("  python-publish:") :]
        notes = job.index('python3 .github/scripts/release_notes.py "${{ github.ref_name }}"')
        self.assertLess(notes, job.index("pypa/gh-action-pypi-publish"))
        self.assertLess(notes, job.index("actions/download-artifact"))


class RustCiTests(unittest.TestCase):
    def test_rust_workflow_exists_and_is_named(self) -> None:
        self.assertTrue(RUST.is_file(), "expected .github/workflows/rust.yml")
        self.assertEqual(RUST.name, "rust.yml")
        text = RUST.read_text(encoding="utf-8")
        self.assertTrue(text.startswith("name: Rust CI/CD Pipeline\n"))

    def test_rust_ci_builds_tests_and_chaos_on_github_linux_x86(self) -> None:
        text = RUST.read_text(encoding="utf-8")
        self.assertRegex(text, r"(?m)^    runs-on: ubuntu-latest$")
        self.assertNotIn("skippr-linux-x64-16", text)
        self.assertNotIn("macos-latest", text)
        self.assertNotIn("windows-latest", text)
        self.assertNotRegex(text, r"(?m)^  darwin:")
        self.assertNotRegex(text, r"(?m)^  windows_x86:")
        self.assertIn("linux_test_suite:", text)
        self.assertIn("linux_x86:", text)
        self.assertIn("macos_arm64:", text)
        self.assertIn("chaos_mode_test:", text)
        self.assertIn("publish_runtime_plugins:", text)
        self.assertIn("publish_skipprd:", text)
        self.assertIn("contains(github.ref_name, '-beta-')", text)
        self.assertNotIn("endsWith(github.ref_name, '-beta')", text)
        self.assertIn('"$TAG" == *-beta-*', text)
        self.assertIn("--prerelease", text)
        linux_test = text.split("\n  linux_test_suite:", 1)[1].split("\n  linux_x86:", 1)[0]
        linux_build = text.split("\n  linux_x86:", 1)[1].split("\n  macos_arm64:", 1)[0]
        self.assertNotIn("cargo test -p skipprd", linux_test)
        self.assertNotIn("cargo test -p skipprd", linux_build)
        self.assertIn("linux_dst:", text)
        self.assertIn("sqlrt::dst::", text)
        self.assertIn(
            'run: "cargo test -p skipprd --lib -- sqlrt::dst::"',
            text,
        )
        self.assertNotIn("cargo test -p skippr-lease", text)
        self.assertNotIn("cargo check --all-features", text)
        self.assertIn("test_runtime_e2e_harness.py", text)
        self.assertIn("test_local_runtime_plugins.py", text)
        self.assertIn("test_publish_runtime_plugins.py", text)
        self.assertIn("test_runtime_plugin_release_plan.py", text)
        self.assertIn("test_bump_changed_plugin_crates.py", text)
        self.assertIn("test_previous_protocol_compatible_release.py", text)
        self.assertIn("test_engine_tag.py", text)
        self.assertIn("tests/perf/test_run.py", text)
        self.assertIn("tests/perf/test_analyze.py", text)
        self.assertIn("tests/perf/test_query.py", text)
        self.assertIn("chaos_mode_published:", text)
        self.assertIn("e2e_prev_plugins:", text)
        self.assertIn("e2e_prev_host:", text)
        self.assertIn("test_host_dependency_boundaries.py", text)
        self.assertNotIn("check_host_dependency_boundaries.py", text)
        self.assertIn("rust-build-release", text)
        self.assertIn("architecture_name: linux_x86", text)
        self.assertIn("architecture_name: macos_arm64", text)
        self.assertIn("scenario: bike_hire_many", text)
        self.assertIn("e2e/runtime_scenario", text)
        linux_test = text.split("\n  linux_test_suite:", 1)[1].split("\n  linux_x86:", 1)[0]
        self.assertIn("test_release_sha_batteries.py", linux_test)
        self.assertIn("tests/tpc/test_run.py", linux_test)
        self.assertIn("tests/skipprlake_e2e/test_run.py", linux_test)
        self.assertIn("tests/perf/test_query.py", linux_test)
        self.assertIn("runs-on: ubuntu-latest", linux_test)
        self.assertNotIn("dtolnay/rust-toolchain", linux_test)
        linux_build = text.split("\n  linux_x86:", 1)[1].split("\n  macos_arm64:", 1)[0]
        self.assertIn("runs-on: [self-hosted, skippr-linux-x64-32]", linux_build)
        self.assertNotIn("ubuntu-latest", linux_build)
        self.assertNotIn("skippr-linux-x64-16", linux_build)
        self.assertIn('CARGO_BUILD_JOBS: "28"', linux_build)
        self.assertNotIn("linux_test_suite", linux_build)
        self.assertNotIn("runtime_plugin_packages_json", linux_build)
        macos_build = text.split("\n  macos_arm64:", 1)[1].split("\n  chaos_mode_test:", 1)[0]
        self.assertIn("runs-on: [self-hosted, skippr-darwin-arm64]", macos_build)
        self.assertNotIn("skippr-darwin-arm64-8", macos_build)
        self.assertNotIn("macos-14", macos_build)
        self.assertNotIn("runtime_plugin_packages_json", macos_build)
        chaos = text.split("\n  chaos_mode_test:", 1)[1].split("\n  e2e_file_duckdb:", 1)[0]
        self.assertIn("runs-on: ubuntu-latest", chaos)
        self.assertNotIn("ubuntu-latest-8-cores", chaos)
        self.assertNotIn("[self-hosted", chaos)
        self.assertIn("timeout-minutes: 240", chaos)
        self.assertIn("linux_x86", chaos)
        self.assertIn("github.ref == 'refs/tags/0.0.0'", chaos)
        self.assertIn("plugin_binaries_dir: ./runtime-plugin-binaries-linux_x86", chaos)
        self.assertNotIn("publish_runtime_plugins", chaos)
        self.assertNotIn("- cleanup", chaos)
        self.assertNotIn("secrets.AWS_ACCESS_KEY_ID", chaos)
        self.assertNotIn("secrets.AWS_SECRET_ACCESS_KEY", chaos)
        self.assertIn("secrets.R2_ACCOUNT_ID", chaos)
        self.assertIn("secrets.R2_ACCESS_KEY_ID", chaos)
        self.assertIn("secrets.R2_SECRET_ACCESS_KEY", chaos)
        published_chaos = text.split("\n  chaos_mode_published:", 1)[1].split(
            "\n  e2e_skipprlake:", 1
        )[0]
        self.assertIn("publish_runtime_plugins", published_chaos)
        self.assertIn("timeout-minutes: 240", published_chaos)
        self.assertNotIn("plugin_binaries_dir:", published_chaos)
        self.assertNotIn("runtime-plugin-binaries-linux_x86", published_chaos)
        self.assertNotIn("secrets.AWS_ACCESS_KEY_ID", published_chaos)
        self.assertIn("secrets.R2_ACCOUNT_ID", published_chaos)
        self.assertNotIn(
            "if: ${{ secrets.",
            text,
            "workflow_dispatch cannot parse secrets in if; map the secret to env first",
        )
        self.assertIn("e2e_file_duckdb:", text)
        self.assertIn("e2e_skipprlake_local:", text)
        self.assertIn("e2e_skipprlake:", text)
        self.assertIn("e2e_postgres_cdc:", text)
        self.assertIn("e2e_mysql_cdc:", text)
        self.assertIn("e2e_dynamodb_cdc:", text)
        self.assertIn("e2e_s3_schema_evolution:", text)
        self.assertIn("e2e_schema_lifecycle:", text)
        self.assertIn("e2e_file_postgres:", text)
        self.assertIn("e2e_file_copy:", text)
        self.assertIn("e2e_s3_file_copy:", text)
        self.assertIn("e2e_s3_s3_copy:", text)
        self.assertIn("s3_skipprlake_evolve", text)
        self.assertIn("s3_skipprlake_alter", text)
        self.assertIn("file_postgres_append", text)
        self.assertIn("file_copy", text)
        self.assertIn("s3_file_copy", text)
        self.assertIn("s3_s3_copy", text)
        self.assertNotIn(
            '["skippr-plugin-data-source-s3","skippr-plugin-data-source-file"',
            text,
        )
        skipprlake_local = text.split("\n  e2e_skipprlake_local:", 1)[1].split(
            "\n  linux_dst:", 1
        )[0]
        self.assertIn("[self-hosted, skippr-linux-x64-32]", skipprlake_local)
        self.assertIn("tests/skipprlake_e2e/run.py", skipprlake_local)
        self.assertIn("actions/setup-java@v4", skipprlake_local)
        self.assertIn('java-version: "17"', skipprlake_local)
        self.assertIn("SKIP_CARGO_BUILD", skipprlake_local)
        self.assertIn("runtime-plugin-binaries-linux_x86", skipprlake_local)
        self.assertNotIn("USE_PUBLISHED_PLUGINS", skipprlake_local)
        file_duckdb = text.split("\n  e2e_file_duckdb:", 1)[1].split("\n  e2e_file_copy:", 1)[0]
        self.assertIn("chmod +x target/release/skippr-plugin-*", file_duckdb)
        self.assertIn("unsafe_enable_version_guessing", file_duckdb)
        self.assertIn("DATA_DIR_HIGH_WATERMARK_PCT=0", file_duckdb)
        self.assertIn("skipprd query", file_duckdb)
        self.assertIn("hold_before_compaction_sink", file_duckdb)
        self.assertIn("AWS_EC2_METADATA_DISABLED=true", file_duckdb)
        self.assertNotIn('>> "${work}/source/people.csv"', file_duckdb)
        self.assertIn("people_overlap.csv", file_duckdb)
        self.assertIn("${work}/data/test_file_duckdb_append/failpoint", file_duckdb)
        self.assertNotIn('> "${work}/data/failpoint"', file_duckdb)
        self.assertIn('print(len({r[0] for r in d["rows"]}))\')"', file_duckdb)
        duckdb_script = textwrap.dedent(file_duckdb.split("run: |\n", 1)[1])
        parsed = subprocess.run(
            ["bash", "-n"],
            input=duckdb_script,
            text=True,
            capture_output=True,
        )
        self.assertEqual(parsed.returncode, 0, parsed.stderr)
        file_duckdb_action = (
            ROOT / ".github" / "actions" / "e2e" / "file_duckdb_append" / "action.yaml"
        ).read_text(encoding="utf-8")
        self.assertIn("skipprd migrate", file_duckdb_action)
        self.assertIn("skipprd query", file_duckdb_action)
        self.assertIn("hold_before_compaction_sink", file_duckdb_action)
        self.assertIn("SELECT id FROM file_duckdb_append.file_duckdb_append", file_duckdb_action)
        self.assertNotIn('>> "${work}/source/people.csv"', file_duckdb_action)
        self.assertIn("people_overlap.csv", file_duckdb_action)
        self.assertIn("${work}/data/test_file_duckdb_append/failpoint", file_duckdb_action)
        self.assertNotIn('> "${work}/data/failpoint"', file_duckdb_action)
        skipprlake = text.split("\n  e2e_skipprlake:", 1)[1].split("\n  e2e_postgres_cdc:", 1)[0]
        self.assertIn("USE_PUBLISHED_PLUGINS", skipprlake)
        self.assertNotIn("runtime-plugin-binaries-linux_x86", skipprlake)
        postgres_cdc = (
            ROOT / ".github" / "actions" / "e2e" / "postgres_skipprlake_cdc" / "action.yaml"
        ).read_text(encoding="utf-8")
        self.assertIn("UPDATE orders SET name = 'alpha-prime'", postgres_cdc)
        self.assertIn("DELETE FROM orders WHERE id = 2", postgres_cdc)
        self.assertIn("-p 5434:5432", postgres_cdc)
        self.assertIn("SELECT 1", postgres_cdc)
        self.assertIn("unsafe_enable_version_guessing", postgres_cdc)
        self.assertIn("bronze/postgres_orders", postgres_cdc)
        self.assertIn("count(DISTINCT id)", postgres_cdc)
        self.assertIn("WHERE id = 2", postgres_cdc)
        self.assertIn("_skippr_order_token", postgres_cdc)
        self.assertIn("timeout --signal=KILL 120", postgres_cdc)
        self.assertIn("query --plain", postgres_cdc)
        self.assertIn("hold_before_compaction_sink", postgres_cdc)
        self.assertIn("alpha-wal", postgres_cdc)
        self.assertIn("grep -qx '2'", postgres_cdc)
        dynamodb_cdc = (
            ROOT / ".github" / "actions" / "e2e" / "dynamodb_cdc_local" / "action.yaml"
        ).read_text(encoding="utf-8")
        dynamodb_cdc_run = (
            ROOT / ".github" / "actions" / "e2e" / "dynamodb_cdc_local" / "run.py"
        ).read_text(encoding="utf-8")
        dynamodb_cdc_lake = (
            ROOT / ".github" / "actions" / "e2e" / "dynamodb_cdc_local" / "skipprlake.yml"
        ).read_text(encoding="utf-8")
        dynamodb_cdc_duckdb = (
            ROOT / ".github" / "actions" / "e2e" / "dynamodb_cdc_local" / "duckdb.yml"
        ).read_text(encoding="utf-8")
        self.assertIn("run.py", dynamodb_cdc)
        self.assertIn("e2e_stage_plugins.sh", dynamodb_cdc)
        self.assertIn("SKIPPR_RUNTIME_PLUGIN_DIR", dynamodb_cdc)
        self.assertIn("e2e_assert_downloaded", dynamodb_cdc)
        self.assertIn("skippr-plugin-data-source-dynamodb", dynamodb_cdc)
        self.assertIn("_skippr_order_token", dynamodb_cdc_run)
        self.assertIn("event_ts", dynamodb_cdc_run)
        self.assertIn("run_skipprlake_unpartitioned", dynamodb_cdc_run)
        self.assertIn("assert_snapshot_day_partitions", dynamodb_cdc_run)
        self.assertIn("skipprlake_unpartitioned.yml", dynamodb_cdc_run)
        self.assertIn("alpha-prime", dynamodb_cdc_run)
        self.assertIn("gamma", dynamodb_cdc_run)
        self.assertIn("delete_item", dynamodb_cdc_run)
        self.assertIn("expected 2 distinct keys", dynamodb_cdc_run)
        self.assertIn("id=2 absent", dynamodb_cdc_run)
        self.assertIn("poll_stream_lake", dynamodb_cdc_run)
        self.assertIn("winning SkipprLake token is still the snapshot zeros", dynamodb_cdc_run)
        self.assertIn("DuckDB name=", dynamodb_cdc_run)
        self.assertNotIn("winning DuckDB token", dynamodb_cdc_run)
        self.assertIn("wait_snapshot_rows_in_lake", dynamodb_cdc_run)
        self.assertIn("follow_cdc", dynamodb_cdc_run)
        self.assertIn("ddb_cdc", dynamodb_cdc_run)
        self.assertIn("ddb_local.start", dynamodb_cdc_run)
        self.assertIn("ICEBERG_SNAPSHOT_COUNT_SQL", dynamodb_cdc_run)
        self.assertNotIn("amazon/dynamodb-local", dynamodb_cdc_run)
        self.assertNotIn("wait_sync_log", dynamodb_cdc_run)
        self.assertNotIn("--once", dynamodb_cdc_run)
        self.assertNotIn("wait_sync(", dynamodb_cdc_run)
        self.assertNotIn("time.sleep(0.5)", dynamodb_cdc_run)
        self.assertNotIn("_skippr_event_time", dynamodb_cdc_run)
        self.assertNotIn("year, month, day", dynamodb_cdc_run)
        self.assertNotIn("day partition columns missing", dynamodb_cdc_run)
        self.assertIn("snapshot_then_cdc", dynamodb_cdc_lake)
        self.assertIn("business_key_columns:\n        - id\n        - rmc", dynamodb_cdc_lake)
        self.assertIn("batch_time_fields: event_ts", dynamodb_cdc_lake)
        self.assertIn("SkipprLake:", dynamodb_cdc_lake)
        self.assertIn("snapshot_then_cdc", dynamodb_cdc_duckdb)
        self.assertIn("Duckdb:", dynamodb_cdc_duckdb)
        self.assertNotIn("batch_time_fields:", dynamodb_cdc_duckdb)
        mysql_cdc = (
            ROOT / ".github" / "actions" / "e2e" / "mysql_skipprlake_cdc" / "action.yaml"
        ).read_text(encoding="utf-8")
        mysql_cdc_yml = (
            ROOT / ".github" / "actions" / "e2e" / "mysql_skipprlake_cdc" / "skippr.yml"
        ).read_text(encoding="utf-8")
        self.assertIn("binlog-row-image=FULL", mysql_cdc)
        self.assertIn("UPDATE orders SET name = 'alpha-prime'", mysql_cdc)
        self.assertIn("DELETE FROM orders WHERE id = 2", mysql_cdc)
        self.assertIn("mysql_skipprlake_cdc.mysql_orders", mysql_cdc)
        self.assertIn("bronze/mysql_orders", mysql_cdc)
        self.assertNotIn("mysql_skipprlake_cdc.orders", mysql_cdc)
        self.assertIn("-p 3307:3306", mysql_cdc)
        self.assertIn("skippr-plugin-data-source-mysql", mysql_cdc)
        self.assertIn("mysql -uroot -pmysql -e 'SELECT 1'", mysql_cdc)
        self.assertNotIn("mysqladmin ping", mysql_cdc)
        self.assertIn("streak=$((streak + 1))", mysql_cdc)
        self.assertIn('[ "${streak}" -ge 5 ]', mysql_cdc)
        self.assertIn("snapshot_then_cdc", mysql_cdc_yml)
        self.assertIn("business_key_columns:\n        - id", mysql_cdc_yml)
        postgres_cdc_job = text.split("\n  e2e_postgres_cdc:", 1)[1].split(
            "\n  e2e_mysql_cdc:", 1
        )[0]
        mysql_cdc_job = text.split("\n  e2e_mysql_cdc:", 1)[1].split(
            "\n  e2e_dynamodb_cdc:", 1
        )[0]
        dynamodb_cdc_job = text.split("\n  e2e_dynamodb_cdc:", 1)[1].split(
            "\n  e2e_s3_schema_evolution:", 1
        )[0]
        self.assertIn(
            "plugin_binaries_dir: ./runtime-plugin-binaries-linux_x86", postgres_cdc_job
        )
        self.assertIn(
            "plugin_binaries_dir: ./runtime-plugin-binaries-linux_x86", mysql_cdc_job
        )
        self.assertIn(
            "plugin_binaries_dir: ./runtime-plugin-binaries-linux_x86", dynamodb_cdc_job
        )
        postgres_cdc_yml = (
            ROOT / ".github" / "actions" / "e2e" / "postgres_skipprlake_cdc" / "skippr.yml"
        ).read_text(encoding="utf-8")
        self.assertIn("buffer_threshold_seconds: 2", postgres_cdc_yml)
        self.assertNotIn("buffer_threshold_seconds: 60", postgres_cdc_yml)
        self.assertIn("cdc_idle_timeout_seconds: 5", postgres_cdc_yml)
        evolve = (
            ROOT / ".github" / "actions" / "e2e" / "s3_skipprlake_evolve" / "action.yaml"
        ).read_text(encoding="utf-8")
        self.assertIn("unsafe_enable_version_guessing", evolve)
        self.assertIn("firmware_revision IS NOT NULL", evolve)
        self.assertNotIn("firmware_revision_decimal", evolve)
        self.assertIn('"decimal": ("DECIMAL",)', evolve)
        self.assertIn("metadata show --pipeline bike_hire_evolve", evolve)
        self.assertIn("published store field", evolve)
        alter = (
            ROOT / ".github" / "actions" / "e2e" / "s3_skipprlake_alter" / "action.yaml"
        ).read_text(encoding="utf-8")
        self.assertIn("run_matrix.py", alter)
        alter_matrix = (
            ROOT / ".github" / "actions" / "e2e" / "s3_skipprlake_alter" / "run_matrix.py"
        ).read_text(encoding="utf-8")
        self.assertIn("ALTER TABLE", alter_matrix)
        self.assertIn('"migrate"', alter_matrix)
        self.assertLess(
            alter_matrix.find("for name, sql, expect_ok, needle in FAIL_CLOSED"),
            alter_matrix.find("20261020_rename_region.sql"),
            "fail-closed ALTER cases need column region before migrate renames it",
        )
        self.assertNotIn("DISABLE PIPELINE s3_alter", alter_matrix)
        self.assertIn("MERGE COLUMN", alter_matrix)
        self.assertIn("def sql_ident(", alter_matrix)
        self.assertIn('return f\'"{name}"\'', alter_matrix)
        self.assertIn(
            'table = f\'{sql_ident("s3_alter")}.{sql_ident(namespace)}\'',
            alter_matrix,
        )
        self.assertNotIn("if namespace !=", alter_matrix)
        file_postgres = (
            ROOT / ".github" / "actions" / "e2e" / "file_postgres_append" / "action.yaml"
        ).read_text(encoding="utf-8")
        self.assertIn("SELECT 1", file_postgres)
        self.assertIn("public.file_postgres_append", file_postgres)
        self.assertIn("migrate --pipeline file_postgres_append", file_postgres)
        self.assertNotIn("public.people", file_postgres)
        s3_copy = (
            ROOT / ".github" / "actions" / "e2e" / "s3_file_copy" / "action.yaml"
        ).read_text(encoding="utf-8")
        self.assertIn("run_matrix.py", s3_copy)
        self.assertIn("run_s3_sink.py", s3_copy)
        self.assertIn("skippr_s3_sink.yml", s3_copy)
        s3_s3 = (
            ROOT / ".github" / "actions" / "e2e" / "s3_s3_copy" / "action.yaml"
        ).read_text(encoding="utf-8")
        s3_s3_yaml = (
            ROOT / ".github" / "actions" / "e2e" / "s3_s3_copy" / "skippr.yml"
        ).read_text(encoding="utf-8")
        s3_s3_run = (
            ROOT / ".github" / "actions" / "e2e" / "s3_s3_copy" / "run.py"
        ).read_text(encoding="utf-8")
        self.assertIn("run.py", s3_s3)
        self.assertIn("type: copy", s3_s3_yaml)
        self.assertIn("data_sources.s3_src", s3_s3_yaml)
        self.assertIn("data_sinks.s3_dst", s3_s3_yaml)
        self.assertIn("SOURCE_PREFIX_PLACEHOLDER", s3_s3_yaml)
        self.assertIn("SINK_PREFIX_PLACEHOLDER", s3_s3_yaml)
        self.assertIn("runtime sink control frame read failed", s3_s3_run)
        self.assertIn("original NDJSON identity bytes", s3_s3_run)
        self.assertIn("namespace_fields", s3_s3_run)
        self.assertIn("detail-type", s3_s3_run)
        self.assertIn("expected variant index", s3_s3_run)
        self.assertIn("json_jsonl_namespace_burst", s3_s3_run)
        self.assertIn("SKIPPR_RUNTIME_LOG_LEVEL", s3_s3)
        self.assertNotRegex(text, r"(?m)^  cleanup:")
        plugins = text.split("\n  publish_runtime_plugins:", 1)[1].split(
            "\n  chaos_mode_published:", 1
        )[0]
        self.assertIn("runs-on: ubuntu-latest", plugins)
        self.assertIn("linux_x86", plugins)
        self.assertIn("macos_arm64", plugins)
        self.assertIn("e2e_file_duckdb", plugins)
        self.assertIn("e2e_file_copy", plugins)
        self.assertIn("e2e_skipprlake_local", plugins)
        self.assertIn("linux_dst", plugins)
        self.assertIn("publish_runtime_plugins.py", plugins)
        self.assertIn("runtime-plugin-binaries-linux_x86", plugins)
        self.assertIn("aws s3 sync", plugins)
        self.assertNotIn("--delete", plugins)
        self.assertIn("runtime-plugin-binaries-macos_arm64", plugins)
        self.assertIn("configure-r2-releases", plugins)
        self.assertIn("s3://${BUCKET}/releases/${RELEASE_SUBDIR}/", plugins)
        publish = text.split("\n  publish_skipprd:", 1)[1]
        self.assertIn("runs-on: ubuntu-latest", publish)
        self.assertNotIn("- chaos_mode_test", publish)
        self.assertIn("chaos_mode_published", publish)
        self.assertIn("e2e_prev_plugins", publish)
        self.assertIn("e2e_prev_host", publish)
        self.assertIn("e2e_file_duckdb", publish)
        self.assertIn("e2e_skipprlake", publish)
        self.assertIn("e2e_postgres_cdc", publish)
        self.assertIn("e2e_mysql_cdc", publish)
        self.assertIn("e2e_dynamodb_cdc", publish)
        self.assertIn("e2e_s3_schema_evolution", publish)
        self.assertIn("e2e_schema_lifecycle", publish)
        self.assertIn("e2e_file_postgres", publish)
        self.assertIn("e2e_file_copy", publish)
        self.assertIn("linux_dst", publish)
        self.assertIn("e2e_s3_file_copy", publish)
        self.assertIn("e2e_s3_s3_copy", publish)
        self.assertIn("macos_arm64", publish)
        self.assertIn("publish_runtime_plugins", publish)
        self.assertIn("refs/tags/", publish)
        self.assertIn("configure-r2-releases", publish)
        self.assertIn("skipprd-linux_x86.tar.gz", publish)
        self.assertIn("skipprd-macos_arm64.tar.gz", publish)
        self.assertIn("gh release", publish)
        self.assertIn("secrets.GITHUB_TOKEN", publish)

    def test_dynamodb_cdc_event_ts_matches_epoch_or_utc_timestamp(self) -> None:
        import sys

        sys.path.insert(
            0, str(ROOT / ".github" / "actions" / "e2e" / "dynamodb_cdc_local")
        )
        from event_ts import event_ts_equals_epoch

        epoch = 1_700_172_800
        self.assertTrue(event_ts_equals_epoch(str(epoch), epoch))
        self.assertTrue(event_ts_equals_epoch("'2023-11-16 22:13:20'", epoch))
        self.assertTrue(event_ts_equals_epoch("2023-11-16 22:13:20", epoch))
        self.assertFalse(event_ts_equals_epoch("2023-11-16 22:13:21", epoch))
        run_py = (
            ROOT / ".github" / "actions" / "e2e" / "dynamodb_cdc_local" / "run.py"
        ).read_text(encoding="utf-8")
        self.assertIn("event_ts_equals_epoch", run_py)
        self.assertNotIn("event_ts != str(EVENT_TS_STREAM_UPDATE)", run_py)
        duckdb_fn = run_py[run_py.index("def run_duckdb") : run_py.index("def main")]
        self.assertNotIn("_skippr_order_token", duckdb_fn)
        self.assertIn("SELECT name FROM iceberg_scan", duckdb_fn)

    def test_schema_alter_e2e_merge_string_stays_string_after_discover(self) -> None:
        wave1 = (
            ROOT
            / ".github"
            / "actions"
            / "e2e"
            / "s3_skipprlake_alter"
            / "testdata"
            / "wave1.jsonl"
        ).read_text(encoding="utf-8")
        self.assertRegex(wave1, r'"price_string"\s*:\s*"[^0-9"]+"')
        self.assertNotRegex(wave1, r'"price_string"\s*:\s*"\d+"')
        alter_matrix = (
            ROOT / ".github" / "actions" / "e2e" / "s3_skipprlake_alter" / "run_matrix.py"
        ).read_text(encoding="utf-8")
        self.assertIn("fail_closed_merge_string_into_long", alter_matrix)
        self.assertIn("price_string should remain", alter_matrix)
        self.assertNotIn("price_string should be merged away", alter_matrix)
        self.assertIn(
            "MERGE COLUMN detail_record_geofence_id INTO detail_geofence_id",
            alter_matrix,
        )
        self.assertNotIn(
            "MERGE COLUMN detail_record.geofence_id INTO detail.geofence_id",
            alter_matrix,
        )

    def test_composite_action_yaml_root_keys_only(self) -> None:
        allowed = {"name", "description", "inputs", "runs"}
        actions = list((ROOT / ".github" / "actions").rglob("action.yaml"))
        self.assertTrue(actions)
        for path in actions:
            for i, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
                if not line or line[0].isspace() or line.startswith("#"):
                    continue
                key = line.split(":", 1)[0]
                self.assertIn(
                    key,
                    allowed,
                    f"{path.relative_to(ROOT)}:{i}: flush-left {line!r} is not a composite root key",
                )

    def test_composite_action_descriptions_quote_embedded_colons(self) -> None:
        actions = list((ROOT / ".github" / "actions").rglob("action.yaml"))
        self.assertTrue(actions)
        for path in actions:
            for i, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
                if not line.startswith("description:"):
                    continue
                value = line[len("description:") :].lstrip()
                if ": " not in value.strip("'\""):
                    continue
                quoted = (value.startswith('"') and value.endswith('"')) or (
                    value.startswith("'") and value.endswith("'")
                )
                self.assertTrue(
                    quoted,
                    f"{path.relative_to(ROOT)}:{i}: quote description when it contains ': '",
                )

    def test_rust_ci_runs_only_on_engine_tags(self) -> None:
        text = RUST.read_text(encoding="utf-8")
        header = text.split("\njobs:", 1)[0]
        self.assertIn("tags:", header)
        self.assertIn('- "[0-9]*"', header)
        self.assertNotIn("branches:", header)
        self.assertNotIn("main", header)
        self.assertNotIn("master", header)
        self.assertNotIn("pull_request:", header)
        self.assertIn("workflow_dispatch:", header)

    def test_rust_build_release_accepts_skipprd_workspace_root(self) -> None:
        action = BUILD_RELEASE.read_text(encoding="utf-8")
        self.assertIn("workspace-root:", action)
        self.assertIn("catalog_package_names", action)
        self.assertRegex(action, r"(?m)^    default: catalog$")
        self.assertIn("if-no-files-found: error", action)
        workflow = RUST.read_text(encoding="utf-8")
        self.assertIn("workspace-root: skipprd", workflow)
        self.assertIn("path: skipprd", workflow)
        self.assertIn("path: cloud", workflow)
        self.assertIn("skipprd/cloud", workflow)

    def test_release_docs_describe_github_hosted_rust_ci(self) -> None:
        text = RELEASE_DOCS.read_text(encoding="utf-8")
        self.assertIn("`.github/workflows/rust.yml`", text)
        self.assertIn("Rust CI/CD Pipeline", text)
        self.assertIn("ubuntu-latest", text)
        self.assertIn("skippr-linux-x64-32", text)
        self.assertIn("skippr-darwin-arm64", text)
        self.assertIn("macos_arm64", text)
        self.assertIn("catalog", text)
        self.assertIn("chaos_mode_test", text)
        self.assertIn("bike_hire_many", text)
        self.assertIn("publish_runtime_plugins", text)
        self.assertIn("publish_skipprd", text)
        self.assertIn("engine tags", text)
        self.assertIn("not on `main`", text)
        self.assertIn("R2", text)
        self.assertIn("skipprlake", text)
        self.assertIn("file_duckdb", text)
        self.assertIn("chaos_mode_published", text)
        self.assertIn("0.0.0", text)
        self.assertIn("postgres", text)
        self.assertIn("5,100,000", text)
        self.assertIn("WAL_COMPACTION_GROUP_MAX_PARTS", text)
        self.assertIn("4 GiB", text)
        self.assertIn("schema evolution", text)
        self.assertIn("Python workflow contracts", text)
        self.assertIn("linux_dst", text)
        self.assertIn("skippr-beta-release", text)
        self.assertIn("-beta-N", text)
        self.assertNotIn("overwrite that tag", text)
        self.assertNotIn("Clobberable pre-release", text)
        self.assertNotIn("full `cargo test -p skipprd`", text)
        self.assertNotIn("commented out for now", text)
        self.assertNotIn("stay commented", text)

    def test_perf_workflow_skill_and_no_s3_delete(self) -> None:
        workflow = ROOT / ".github" / "workflows" / "skippr-regression.yml"
        text = workflow.read_text(encoding="utf-8")
        header = text.split("\njobs:", 1)[0]
        self.assertIn("workflow_dispatch:", header)
        self.assertNotIn("tags:", header)
        self.assertNotIn("pull_request:", header)
        self.assertIn("ingest-a-duckdb", text)
        self.assertIn("copy-b-json-json", text)
        import sys

        sys.path.insert(0, str(ROOT / "tests" / "perf"))
        from catalog import load_catalog, scenario_ids

        perf_catalog = load_catalog(ROOT / "tests" / "perf" / "catalog.yaml")
        matrix = text.split("\n  linux_matrix:")[1].split("\n  build_linux_profile:")[0]
        for scenario_id in scenario_ids(perf_catalog):
            self.assertIn(scenario_id, matrix, scenario_id)
        self.assertIn("ubuntu-latest", text)
        self.assertNotIn("skippr-darwin-arm64", text)
        self.assertNotIn("[self-hosted", text)
        self.assertIn("linux_x86", text)
        self.assertIn("flamegraph", text)
        self.assertIn("heaptrack", text)
        self.assertIn("perf-stat", text)
        self.assertIn("linux_analyze", text)
        self.assertIn("build_linux_profile", text)
        self.assertIn("perf.folded", text)
        analyze = text.split("\n  linux_analyze:")[1]
        self.assertNotIn("needs.linux_profile.result == 'success'", analyze)
        self.assertIn("needs.linux_profile.result != 'skipped'", analyze)
        self.assertIn("!cancelled()", analyze)
        self.assertIn(
            "linux_contracts",
            text.split("\n  linux_matrix:")[1].split("\n  build_linux_profile:")[0],
        )
        self.assertIn(
            "linux_contracts",
            text.split("\n  linux_profile:")[1].split("\n  linux_analyze:")[0],
        )
        self.assertIn("regression-*-linux-flamegraph", text)
        self.assertIn("analyze.py", text)
        self.assertIn("python3 -m pip install --quiet boto3", text)
        self.assertRegex(
            text,
            r"cargo build --profile profiling -p skipprd --bin skipprd[^\n]*\n\s+cargo build --profile profiling",
        )
        self.assertIn("target/profiling/", text)
        self.assertIn("perf", text)
        self.assertNotIn("--delete", text)
        self.assertNotIn("if: ${{ secrets.", text)
        self.assertIn("R2_ACCESS_KEY_ID: ${{ secrets.R2_ACCESS_KEY_ID }}", text)
        self.assertIn("if: env.R2_ACCESS_KEY_ID != ''", text)
        self.assertIn("actions/e2e/regression", text)
        self.assertNotIn("actions/e2e/perf/", text)
        self.assertNotIn("actions/e2e/perf-db", text)
        self.assertNotIn("actions/e2e/heaptrack", text)
        self.assertNotIn("python3 tests/perf/run.py", text)
        contracts = text.split("\n  linux_contracts:")[1].split("\n  build_linux:")[0]
        self.assertIn("test_release_sha_batteries.py", contracts)
        runner = (ROOT / "tests" / "perf" / "run.py").read_text(encoding="utf-8")
        self.assertIn("log_args", runner)
        self.assertIn('"perf"', runner)
        cli = (ROOT / ".github" / "scripts" / "skipprd_cli.py").read_text(encoding="utf-8")
        self.assertIn("--log", cli)
        self.assertIn("PERF_EVENT", (ROOT / "src" / "helpers" / "perf.rs").read_text(encoding="utf-8"))
        self.assertIn("skipprd::perf=info", (ROOT / "src" / "helpers" / "logging.rs").read_text(encoding="utf-8"))
        skill = ROOT / ".cursor" / "skills" / "skippr-regression" / "SKILL.md"
        skill_text = skill.read_text(encoding="utf-8")
        self.assertIn("name: skippr-regression", skill_text)
        self.assertIn("Local smoke", skill_text)
        self.assertIn("ubuntu-latest", skill_text)
        self.assertNotIn("skippr-darwin-arm64", skill_text)
        self.assertIn("Do **not** run skipprd-docs", skill_text)
        self.assertIn("--log perf", skill_text)
        self.assertIn("tests/perf/download.py", skill_text)
        self.assertIn("tests/perf/analyze.py", skill_text)
        self.assertIn("tests/perf/memo.py", skill_text)
        self.assertIn("paul@paulhudson.me", skill_text)
        self.assertIn("send-afk-mail.py", skill_text)
        self.assertIn("new code", skill_text)
        self.assertIn("perf-stat", skill_text)
        self.assertTrue((ROOT / ".github" / "scripts" / "skipprd_cli.py").is_file())
        self.assertFalse((ROOT / ".github" / "actions" / "e2e" / "heaptrack").exists())
        self.assertIn("profile: heaptrack", text)
        self.assertNotIn("bike_hire", text)

    def test_perf_db_workflow_skill_and_no_s3_delete(self) -> None:
        workflow = ROOT / ".github" / "workflows" / "skippr-regression.yml"
        text = workflow.read_text(encoding="utf-8")
        header = text.split("\njobs:", 1)[0]
        self.assertIn("workflow_dispatch:", header)
        self.assertNotIn("tags:", header)
        self.assertNotIn("pull_request:", header)
        self.assertIn("q-wal-count-iceberg", text)
        self.assertIn("q-wal-point-iceberg", text)
        self.assertIn("q-union-count-duckdb", text)
        self.assertIn("q-stream-tail-iceberg", text)
        self.assertIn("q-iceberg-only-iceberg", text)
        import sys

        sys.path.insert(0, str(ROOT / "tests" / "perf"))
        from catalog import load_catalog, scenario_kind

        catalog = load_catalog(ROOT / "tests" / "perf" / "catalog.yaml")
        matrix = text.split("\n  linux_matrix:")[1].split("\n  build_linux_profile:")[0]
        for scenario_id, spec in catalog["scenarios"].items():
            if scenario_kind(spec) not in {"query_after_ingest", "query_after_cdc"}:
                continue
            self.assertIn(scenario_id, matrix, scenario_id)
        self.assertNotIn("q-wal-count-file", text)
        self.assertNotIn("q-union-count-skipprlake", text)
        self.assertIn("ubuntu-latest", text)
        self.assertNotIn("skippr-darwin-arm64", text)
        self.assertNotIn("[self-hosted", text)
        self.assertIn("linux_x86", text)
        self.assertIn("flamegraph", text)
        self.assertIn("heaptrack", text)
        self.assertIn("perf-stat", text)
        self.assertIn("skippr-plugin-data-sink-skipprlake", text)
        self.assertIn("skippr-plugin-data-sink-file", text)
        self.assertIn("linux_analyze", text)
        self.assertIn("build_linux_profile", text)
        self.assertIn("perf.folded", text)
        analyze = text.split("\n  linux_analyze:")[1]
        self.assertNotIn("needs.linux_profile.result == 'success'", analyze)
        self.assertIn("needs.linux_profile.result != 'skipped'", analyze)
        self.assertIn("!cancelled()", analyze)
        self.assertIn(
            "linux_contracts",
            text.split("\n  linux_matrix:")[1].split("\n  build_linux_profile:")[0],
        )
        self.assertIn(
            "linux_contracts",
            text.split("\n  linux_profile:")[1].split("\n  linux_analyze:")[0],
        )
        self.assertIn("analyze.py", text)
        self.assertNotIn("--delete", text)
        self.assertNotIn("if: ${{ secrets.", text)
        self.assertIn("R2_ACCESS_KEY_ID: ${{ secrets.R2_ACCESS_KEY_ID }}", text)
        self.assertIn("if: env.R2_ACCESS_KEY_ID != ''", text)
        self.assertIn("actions/e2e/regression", text)
        self.assertGreaterEqual(
            text.count("python3 -m pip install --quiet boto3"),
            2,
            "linux_matrix and linux_profile both need boto3 for DynamoDB Local",
        )
        cell = (ROOT / ".github" / "scripts" / "run_regression_cell.sh").read_text(encoding="utf-8")
        self.assertNotIn("tests/perf_db", cell)
        self.assertIn("tests/perf/run.py", cell)
        self.assertNotIn("python3 tests/perf_db/run.py", text)
        contracts = text.split("\n  linux_contracts:")[1].split("\n  build_linux:")[0]
        self.assertIn("tests/perf/test_run.py", contracts)
        self.assertIn("tests/perf/test_query.py", contracts)
        self.assertIn("test_release_sha_batteries.py", contracts)
        runner = (ROOT / "tests" / "perf" / "query.py").read_text(encoding="utf-8")
        self.assertIn("log_args", runner)
        self.assertIn("query_after_ingest", runner)
        self.assertIn("skipprd query", runner)
        self.assertIn("--warmup", runner)
        self.assertIn("--repeat", runner)
        self.assertIn("PROFILE_QUERY_REPEAT", runner)
        skill = ROOT / ".cursor" / "skills" / "skippr-regression" / "SKILL.md"
        skill_text = skill.read_text(encoding="utf-8")
        self.assertIn("name: skippr-regression", skill_text)
        self.assertIn("Local smoke", skill_text)
        self.assertIn("ubuntu-latest", skill_text)
        self.assertNotIn("skippr-darwin-arm64", skill_text)
        self.assertIn("Do **not** run skipprd-docs", skill_text)
        self.assertIn("tests/perf/download.py", skill_text)
        self.assertIn("tests/perf/analyze.py", skill_text)
        self.assertIn("tests/perf/memo.py", skill_text)
        self.assertIn("paul@paulhudson.me", skill_text)
        self.assertIn("skippr-regression.yml", skill_text)
        self.assertIn("q-wal-count-iceberg", skill_text)
        self.assertIn("file parquet Iceberg", skill_text)
        self.assertIn("heaptrack", skill_text)
        self.assertIn("--warmup", skill_text)
        self.assertIn("query time", skill_text.lower())
        self.assertIn("ingest-a-duckdb", skill_text)
        self.assertNotIn("q-wal-count-file", skill_text)


def _github_yaml_files() -> list[Path]:
    return sorted(
        path
        for path in (ROOT / ".github").rglob("*")
        if path.suffix in {".yml", ".yaml"}
    )


class GithubActionsStorageTests(unittest.TestCase):
    def test_compile_cache_is_r2_sccache_not_github_actions_cache(self) -> None:
        for path in _github_yaml_files():
            text = path.read_text(encoding="utf-8")
            rel = path.relative_to(ROOT).as_posix()
            self.assertNotIn(
                "Swatinem/rust-cache",
                text,
                f"{rel} must not upload target/ to GitHub Actions cache",
            )
            self.assertNotIn(
                "actions/cache@",
                text,
                f"{rel} must not use GitHub Actions cache",
            )
        sccache = (
            ROOT / ".github" / "actions" / "configure-r2-sccache" / "action.yml"
        ).read_text(encoding="utf-8")
        self.assertIn("skippr-web-rust-cache", sccache)
        self.assertIn("mozilla-actions/sccache-action", sccache)
        self.assertIn("RUSTC_WRAPPER=sccache", sccache)
        self.assertNotIn(
            'echo "AWS_SESSION_TOKEN="',
            sccache,
            "empty AWS_SESSION_TOKEN makes sccache send X-Amz-Security-Token; R2 rejects it",
        )
        self.assertIn("unset AWS_SESSION_TOKEN", sccache)
        self.assertIn("sccache --start-server", sccache)
        secrets = (ROOT / ".github" / "R2_RELEASE_SECRETS.md").read_text(encoding="utf-8")
        self.assertIn("skippr-web-rust-cache", secrets)
        self.assertIn("GitHub Actions cache", secrets)

    def test_github_artifacts_expire_in_one_day(self) -> None:
        for path in _github_yaml_files():
            text = path.read_text(encoding="utf-8")
            rel = path.relative_to(ROOT).as_posix()
            self.assertNotIn(
                "retention-days: 30",
                text,
                f"{rel} must not keep GitHub artifacts for 30 days",
            )
            parts = text.split("uses: actions/upload-artifact")
            for part in parts[1:]:
                block = part.split("uses:", 1)[0]
                self.assertIn(
                    "retention-days: 1",
                    block,
                    f"{rel} upload-artifact must set retention-days: 1",
                )

    def test_release_and_dst_jobs_enable_r2_sccache_before_compile(self) -> None:
        rust = RUST.read_text(encoding="utf-8")
        for job in (
            rust.split("\n  linux_x86:", 1)[1].split("\n  macos_arm64:", 1)[0],
            rust.split("\n  macos_arm64:", 1)[1].split("\n  chaos_mode_test:", 1)[0],
            rust.split("\n  linux_dst:", 1)[1].split("\n  release_notes:", 1)[0],
        ):
            sccache = job.index("configure-r2-sccache")
            compile_at = min(
                i
                for i in (
                    job.find("rust-build-release"),
                    job.find("cargo test -p skipprd"),
                )
                if i >= 0
            )
            self.assertLess(sccache, compile_at)
        build = (
            ROOT / ".github" / "actions" / "rust-build-release" / "action.yaml"
        ).read_text(encoding="utf-8")
        self.assertNotIn("Swatinem/rust-cache", build)
        self.assertIn("retention-days: 1", build)


if __name__ == "__main__":
    unittest.main()
