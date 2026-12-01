# Changelog

All notable changes to this project will be documented in this file.

## [Unreleased]

## [16.0.16] - 2026-12-01

### Fixed

- Identity `RENAME COLUMN` is a no-op when replaying the alter log on ingest, so a flattened dest column like `detail_truck_reg` is not treated as a collision.

## [16.0.15] - 2026-11-30

### Changed

- Runtime plugin crate patches (immutable CDN version paths). 16.0.14 rebuilt binaries that did not match the 16.0.13 checksums at the same crate versions.

## [16.0.14] - 2026-11-30

### Fixed

- MySQL CDC SkipprLake e2e queries `mysql_orders` (the `mysql.<table>` namespace). Schema-evolution e2e treats store `decimal` as Iceberg `DECIMAL`.

## [16.0.13] - 2026-11-30

### Added

- Kafka destination. Each WAL commit is one Kafka transaction (`transactional.id` `skippr.{sink}.{table}`). Formats are JSON, Avro, Debezium JSON, and Debezium Avro. Concurrent compact shares that producer so a second `init_transactions` cannot fence the id.

### Changed

- Runtime protocol 30. `identity_date_columns` on `RuntimeOutputLayout` is a bincode field; host Arrow IPC is split at a 4 MiB transport chunk. Protocol 28 plugins cannot decode a 16.0.13 host. CDN plugin crate patches bump so version paths stay immutable.
- MySQL snapshot and binlog namespaces are `mysql.<table>` (`orders` → `mysql.orders`).
- Flatten dest names follow nested source paths (`detail.jobsite_code` → `detail_jobsite_code`). Dest names are not persisted as source keys.
- Postgres CDC creates the logical slot with `pg_create_logical_replication_slot` on a normal connection.

### Fixed

- Ingest schema evolution persists the Skippr Store schema family before dest Arrow is installed, so compact and the data sink publish that same backward-compatible schema. `updated_schema` is `SchemaUpdate::{Unchanged, Evolved}`. A failed commit does not install dest Arrow. The S3 schema-evolution e2e checks the committed `firmware_revision` type against the SkipprLake column.
- Kafka dest creates the topic before looking up partitions. A one-broker cluster can commit transactions. File-to-Kafka WAL event time comes from `occurred_at`; Kafka dest WAL time is stamped by day.
- Postgres and MySQL CDC idle only on row mutations, so `sync --once` can return (heartbeats do not reset idle).
- A blank Postgres `connection_string` falls through to `host` / `port` / `user` / `database`.
- MySQL CDC e2e waits for five consecutive `SELECT 1` successes so container init restart cannot look ready then fail on `CREATE TABLE`.
- Flattened schema ALTER e2e merges `detail_record_geofence_id` into `detail_geofence_id` (underscore names). Dotted SQL fail-closes on flattened pipelines.
- DuckDB Iceberg compact drops unmanaged `_skippr_*` CDC columns instead of failing when dest schema omits them (`can_manage_skippr_columns` is false). DuckDB e2e asserts user columns, not order tokens.

## [16.0.12] - 2026-11-24

### Added

- Iceberg `transform.identity_date_columns` (env `TRANSFORM_IDENTITY_DATE_COLUMNS`, default false) materializes UTC `year`/`month`/`day` (and `hour`) int columns and identity-partitions them so `WHERE year = 2026 AND month = 11` works. Default stays one hidden `year|month|day|hour` transform on the event-time column. File sinks ignore the flag. Recreate existing Iceberg tables when switching.

### Changed

- Runtime plugin crate patches (immutable CDN version paths) after DynamoDB dest namespace and Iceberg `identity_date_columns` changed the linked plugin binaries.

### Fixed

- DynamoDB ingest batches omit dest namespace again so Iceberg/Glue tables use the pipeline name. Offset and stream checkpoints stay keyed by `dynamodb:{table}` / `dynamodb-stream:{table}:{shard}`.
- MySQL CDC e2e waits until `mysql` accepts `SELECT 1`. `mysqladmin ping` can succeed before root SQL auth is ready.
- DynamoDB CDC e2e treats DuckDB Iceberg `event_ts` timestamps as the same instant as the source epoch seconds.
- Schema ALTER e2e `price_string` is a non-numeric JSON string so MERGE string→long fail-closed is typed as String (digit strings discover as Integer).

## [16.0.11] - 2026-11-22

### Changed

- `/skippr-release` publishes `skippr==<tag>` and host artifacts for that git tag. Tag `16.0.10` is `skippr-16.0.10-…`, not a PEP 427 build on dummy `16.0.0`. Already-published filenames are skipped; bump the engine patch to publish again.
- Anonymous usage rollups identify a host `deployment_id` in `~/.skippr/deployment_id` (one machine, many pipelines). `install` is the method (`brew`, `github`, `install.sh`, `pip`, `cargo`, `docker`, `other`). CI still posts, tagged `origin=ci`. Opt out with `SKIPPR_TELEMETRY=0` or `skippr.telemetry: false`.
- Flush compact width is leftover cores (or the whole machine when ingest is idle, Drain, or `--once`) on that tick. Dest upload/multipart stay at cap while ingest is busy. A full COPY queue is not ingest pressure. RSS / run-queue / S3-retry still half the current budget; leftover occupancy is not CPU saturation.

### Fixed

- Warehouse-sinks cutover YAML examples no longer include deleted `schema_sinks`; `Config.load` on those docs matches dest schema as the data plugin.

## [16.0.10] - 2026-11-20

### Changed

- Dest schema is the data plugin. `schema_sinks` YAML, `schema_sink` on a data sink, SchemaSink plugins, and `skipprd connect schema-sink` are deleted. Runtime protocol 28. Tables are created on first compact from published output metadata.
- Runtime plugin crate patches (immutable CDN version paths) after the 16.0.9 host event-time filter changed the linked plugin binaries.
- DynamoDB CDC regression and tag e2e use one continuous `sync` and wait for snapshot rows (not plugin log substrings). Stream Remove rows encode `OldImage`. Plugin crate **0.1.20**.

### Removed

- DynamoDB source plugin no longer injects `_skippr_event_time`. Day partitioning is opt-in via a timestamp attribute on items and `transform.batch_time_fields`.

### Added

- DynamoDB CDC e2e and `skippr-regression` coverage for user `event_ts` day partitions and unpartitioned CDC (SkipprLake and DuckDB).

### Fixed

- Unknown and null event-time fields on dest promote to timestamp when `batch_time_fields` names a user column that discover left untyped.

## [16.0.9] - 2026-11-18

### Fixed

- Ingest event-time filter resolves Skippr-cleaned `skippr_event_time` when YAML names `_skippr_event_time`, so DynamoDB CDC compact writes parquet.
- Flattened `ALTER TABLE DROP COLUMN detail.pour_location` fail-closed e2e accepts the flattened-path error.

## [16.0.8] - 2026-11-18

### Changed

- `/skippr-regression` is one GitHub workflow (`skippr-regression.yml`): one host build and one frame-pointer build for ingest/copy and Iceberg∪WAL query. Cells are one composite action (`e2e/regression`) and one script (`run_regression_cell.sh`) calling `tests/perf/run.py`. Scenario kind in one `tests/perf/catalog.yaml` owns ingest vs query. SQL SELECT cells are `ingest-sql-*` / `q-sql-compose-*`, CREATE TABLE cells are `ingest-create-table-*` / `q-create-table-*`, and Python cells name the handler (`stamp` / `site`). GitHub job titles are the scenario id. `tests/perf_db`, `perf.yml`, `perf-db.yml`, `e2e/perf`, `e2e/perf-db`, `e2e/heaptrack`, `run_perf_cell.sh`, and `run_perf_db_cell.sh` are gone.
- Declared compute is bound `ComputeKind` in the Skippr Store journal, a map keyed by compute name. YAML/Python `transform.compute` (`type: sql`, `type: sdl`, or `type: py`) serialize `CREATE VIEW` / `CREATE TABLE AS SELECT` (or ingest `SELECT` filter/derive) or a Python file (`path` + `handler`). `skipprd sync` admits new names before ingest (including WAL-only); an existing name whose canonical hash changed requires `ALTER COMPUTE` (View / keyed / windowed also accept `ALTER TABLE` sugar; Latest, stream-table joins, and `type: py` are `DROP` then `CREATE`). Schema is `ALTER TABLE`. The former ingest op/aggregate lists and `transform.sql` / `compute/*.sql` are unknown fields. Copy still forbids flatten/inject/sort and sql/sdl compute; `type: py` maps raw JSON and becomes the copy identity. Inline `value:` on `type: py` is an unknown field.
- `ALTER TABLE` / `skipprd migrate` rewrite live WAL (`segs/alter-{seq}/`), apply destination DDL keyed by Iceberg table property `skippr.alter-seq` or warehouse table `skippr_alter_seq`, then append the output log (`PipelineMetadata.alters`). Source discover metadata is not rewritten. Project, rename, and cast are ALTER (not ingest SQL). Copy forbids `transform.compute` sql/sdl. `RENAME COLUMN TO` is one identifier; string into long MERGE fails closed. `down()` is Rename only.
- `skipprd serve` Flight and `skipprd query` share Iceberg ∪ WAL registration; WAL-absent falls through to Iceberg history.
- Ingest ACKs plugins after WAL catalog commit. Live resume is an in-process overlay. The Skippr Store `offsets` family is filled only by startup `republish_all`, not during ingest.
- Compile cache in GitHub Actions is R2 sccache (`skippr-web-rust-cache`). GitHub Actions cache (`Swatinem/rust-cache`) is gone. Intra-run artifacts expire in one day.
- Iceberg destinations (SkipprLake, Athena Iceberg, DuckDB Iceberg) map `batch_time_unit` 1:1 to a hidden `year|month|day|hour` transform on the event-time column, and identity-partition `batch_partition_fields`. Calendar `year`/`month`/`day` ints are no longer table columns. `minute` fail-closes on Iceberg. File sinks keep Hive `year=` / `month=` / `day=` folders. Recreate existing Iceberg tables that still identity-partition those ints. SkipprLake e2e filters `WHERE event_ts >= TIMESTAMP … AND event_ts < TIMESTAMP …`. File smoke now includes `e2e_skipprlake_local` on `skippr-linux-x64-32`.
- Bump catalog plugin crate patches whose checksum inputs changed since 16.0.7 so CDN version paths stay immutable. DynamoDB source stays 0.1.17.

### Fixed

- Iceberg dest schema accepts Skippr `Decimal128(38, 9)` and Arrow `List` / `Struct` / `Map`, so SkipprLake compact of decimal and nested columns no longer fail-closes as `unsupported Arrow type`. Dest schema keeps the Skippr empty-struct marker so compact batches match the table. File JSON discover repairs nested `field_id` 0 before schema persist. Compact of mixed JSON keeps committed Iceberg field types after the first snapshot and only merges missing names.
- DynamoDB CDC `sync` without `--once` keeps polling the stream. Five empty GetRecords polls still end `--once`.
- FlightSQL re-register of Iceberg `namespace.table` on the shared QueryRuntime catalog no longer fails with `The table … already exists` when GetFlightInfo and DoGet overlap (dbt `dim_shop` after `stg_bronze_shop`).

## [16.0.7] - 2026-11-12

### Fixed

- Grouped compact does not send a 0-row object write when WAL is missing or empty. Missing payload keeps the catalog row and other groups still schedule. Readable empty slices Ack without a sink object.
- Hive Glue no longer attaches partition indexes on unpartitioned deadletter `_dl_*` tables, so first compact can create them.
- WAL catalog hydrate latches so a metrics tick cannot start a second walk while startup is still loading; compact and ingest wait until `manifests_loaded`.
- Dynamo `snapshot_then_cdc` writes a 16-byte `_skippr_order_token` (zeros for the snapshot, then the stream sequence) so Iceberg MergeByKey can upsert on business keys.
- Deadlettered-into-WAL WARNs coalesce: the first line fires, later hits in 30s become one count line, so one-row ingest tasks cannot flood the log.
- Default `--log` / `--log info` turns `skipprd::perf` off, so `PERF_EVENT` stays on `--log perf` only.

### Changed

- WAL catalog commits have no `TXN_MAX_OPS` or `ROW_MAX_BYTES` ceiling. Fjall is the store; bulk COPY segment-index rows and large compaction JSON are not fail-closed on Dynamo leftover limits.
- Source plugins accept payloads before WAL persist so ingest threads can fan out. Persist still gates origin commit, delete, and checkpoint. S3 fetch is a byte-capped prefetch plus host WAL/outstanding admission.
- Disk WAL persist and compact use 1 MiB `O_DIRECT` I/O. Disk ingest admission is 25% of RAM and does not scale with ingest thread count.
- Bump every catalog plugin crate patch so CDN version paths pick up SDK prefetch and Dynamo CDC encode.

## [16.0.6] - 2026-11-09

### Fixed

- Iceberg identity time partitions stamp POSIX millis (and micros) in numeric `time` columns, including dictionary-encoded values. Deadletter Iceberg tables stay unpartitioned, so compact no longer fail-closes on `batch_time_fields` when rows were deadlettered.

## [16.0.5] - 2026-11-09

### Added

- Iceberg tables (Athena Iceberg, SkipprLake, DuckDB Iceberg) materialize UTC `year`/`month`/`day` (and hour/minute) int columns plus identity partitions from `transform.batch_time_fields` and `transform.batch_time_unit`. Recreate existing unpartitioned tables to pick this up. SkipprLake File e2e asserts Hive-parity `WHERE year/month/day` and `SUM(amount)` on `skipprd query` and Flight.

### Fixed

- Iceberg parquet writes follow table schema field order, and `skipprd query` / Flight keep column values on those names when parquet physical order differs, so identity date partitions cannot swap `id` and `amount`.
- `pip install skippr==16.0.5` matches the engine tag. Moving the same tag stamps a PEP 427 build number on that version; committed `pyproject.toml` stays a dummy.

## [16.0.4] - 2026-11-09

### Fixed

- Runtime plugin publish compares each local CI artifact sha256 to the CDN before reusing a crate version path. Matching source checksum with divergent bytes fail-closes (bump the crate) instead of shipping stale CDN plugins. `build_checksum` also includes `src/serdes/output_format.rs` so COPY Identity `.jsonl.gz` naming changes force a new immutable path.
- Bump every catalog plugin crate patch so CDN version paths get rebuilt binaries (including S3 COPY Identity `.jsonl.gz`).

## [16.0.3] - 2026-11-08

### Added

- Anonymous usage rollups to skippr.io: command, catalog connectors, version, OS, error class, and counts. No pipeline names, field names, SQL, YAML, or cell values. Opt out with `SKIPPR_TELEMETRY=0` or `skippr.telemetry: false`. `CI=true` never posts.

### Fixed

- Schema flatten no longer prefixes a namespace node's `out_field_name`, so JSON, Arrow, and Iceberg column names match when `flatten_events=true`.
- Iceberg writer keeps prior schema ids instead of calling `remove_old_schemas()`, so Athena/Glue can still resolve snapshot schema id 0.
- Runtime plugin publish reuses an existing crate version path when the plugin checksum is unchanged, even if a host-only engine edit shifted the SDK fingerprint. Version paths stay immutable.

## [16.0.2] - 2026-11-07

### Fixed

- YAML `version:` on a plugin block is a host pin. Decode and the runtime envelope strip it before SkipprLake (and every other plugin) config, so a pin no longer fails with `unknown field version`.
- Republishing runtime plugins reuses linux/macos artifacts that are already on the CDN and skips triples this catalog never shipped (Windows). A partial `s3 sync` no longer fail-closes with `published … is missing x86_64-pc-windows-msvc`.

## [16.0.1] - 2026-11-07

### Fixed

- Quote-only `"`, `'`, or backtick datetime strings no longer panic COPY ingest on the wrapping-quote strip (`begin <= end`).
- COPY namespace fields are parsed per record. An empty or missing value no longer latches later records onto the pipeline name.

### Changed

- COPY Identity JSONL objects are gzip (`.jsonl.gz`). CSV and XML Identity PUTs stay plain. Ingest and CDC grouped objects are unchanged.
- COPY WAL codec 2 encodes on the ingest worker (`CopyPart` gzip members). The writer concatenates chunks and does not re-encode records. Codec 1 leftover parts still decode.
- File source submits multiple payload tasks the way S3 does, instead of waiting on one group at a time.
- COPY Instant timers and `copy_profile` / `copy_ingest` PERF_EVENT lines stay off unless `skippr.perf_profile`, `SKIPPR_PERF_PROFILE`, or `--log perf`.

## [16.0.0] - 2026-11-04

### Breaking

- Runtime protocol 24. `IngestBatch.data` is bytes; prepared IPC ingest frames are gone. Hosts must run skipprd with the matching plugin bundle.
- Clustered WAL, replica fencing, gossip membership, writer leases, and the DynamoDB pipeline lease store are removed. `WAL_STORAGE` is `disk` or `s3` only. `WAL_STORAGE=clustered` fails closed. Catalog OCC is a local `CatalogFence`, not a writer lease. HLA cluster work lives on the untested `poc/clustered-ha` branch.
- Skippr Store live impls are memory (tests) and fjall on `DATA_DIR`. Leftover `type: sled` maps to fjall; leftover `{DATA_DIR}/db` migrates without a sled write path. `skippr.store.type=dynamodb`, Python `DynamoDbStore` / `SledStore`, and `--features offset-store-dynamodb` as a store are gone. Lake Iceberg Dynamo catalog is `--features iceberg-catalog-dynamodb`. Schema is the shredded `schema` family; `metadata.json` is import-only. Kinesis resume is host Skippr Store checkpoints, not `{DATA_DIR}/kinesis_checkpoints/*.seq`. Deleting `DATA_DIR` deletes Skippr Store.
- WAL metadata lives in Skippr Store. `mutation.log`, completion bitmaps, and `.seg.commit` are gone. First start imports existing installs once and archives leftover files.
- Experimental `skippr.store.type=cloud-tables`, Python `CloudTablesStore`, and `--features offset-store-cloud-tables` are removed.
- Runtime plugin discovery uses `{skipprd-semver}/manifest-index.json`, not `/latest/`. Unstamped `0.1.0` workspace builds fail closed (`USE_LOCAL_PLUGIN_CODE=1`). YAML `version:` still pins a crate.
- Publishing a plugin crate version that already exists with a different protocol or sha256 is a hard failure. Protocol bumps must bump the plugin crate. `aws s3 sync --delete` is forbidden on the runtime-plugins prefix.
- Runtime protocol 23. SchemaSink handshake advertises `alter_support`; `HostFrame::ApplyAlter` is destination DDL. Hosts must run skipprd with the matching plugin bundle. Every runtime plugin crate patch is bumped so catalog paths stay immutable.
- Runtime protocol 22. `PipelineType` on the plugin bincode wire is a `u32` discriminant (`0=ingest`, `1=copy`, `2=cdc`), not a length-prefixed string. Protocol 21 could decode a string length or `PrepareSink.request_id` as a `HostFrame` variant (`invalid value: integer 54, expected variant index 0 <= i < 11`). YAML/JSON `type: copy` is unchanged.
- Runtime protocol 21: `RuntimeExecutionContext.pipeline_type` (bincode string `ingest`/`copy`/`cdc`) and `RuntimeSinkPayloadMode::RawBytes` Identity PUT on File, S3, GCS, Azure Blob, and SFTP.
- Python `skippr` builds configs with typed classes. `Config().workspace(...).storage(LocalStorage())`, then `cfg.data_source(name, DataSourceS3(...))`, `cfg.data_sink(...)`, `cfg.schema_sink(...)`, and `cfg.pipeline(name, Pipeline(data_source=ref, ...))`. Registration returns typed refs, and `Session(pipeline_ref)` is the only constructor. `Config.load` / `Config.discover` read YAML; `Config.save` merge-writes with the `skipprd connect` writer. Removed: `Session.connect()`, `Session(pipeline=..., config=..., config_file=...)`, `Session.config()`, `skippr.workspace()` / `tenant()` / `storage_mode()`, `SkipprRoot`, `StorageMode`, `OffsetStore`, `SkipprStore`, and the `DataSource` / `DataSink` / `SchemaSink` enums.
- Python plugin classes are always role-prefixed (`DataSourceOtlp`, not `Otlp`). Secret fields take `skippr.EnvRef`; plaintext is a type error. String enums are `Literal` types. Tagged fields take one class per variant (`DataSinkSkipprLakeWarehouseObjectStoreR2`). The wheel ships `skippr/__init__.pyi` and `py.typed`, and Linux wheels are `manylinux_2_28`.
- Python unit string enums (`PipelineType`, `OutputFormat`, `StreamProfile`, …) are frozen PyO3 classes, not `Literal[...]` strings. Pass `PipelineType.COPY`, not `"copy"`.
- `pipelines.*.reset_offsets` / `reset_metadata` and the `RESET_OFFSETS` / `RESET_METADATA` env vars are removed. Nothing read them.
- `skippr.yml` rejects unknown keys outside plugin blocks: root, `skippr`, `skippr.store`, pipelines, `transform`, `stats`, `semantic_layer`, and `dbt`. `schema_sink` belongs on the data sink entry, not the pipeline. In those engine blocks `${ENV}` references fill string fields only, so `sync_frequency_seconds: ${SYNC}` is a load error at runtime too; plugin blocks are read by their plugin. The aliases `input` / `output` / `deadletter(s)` on pipelines and `data_inputs` / `data_outputs` / `data_deadletters` / `schema_outputs` at the root are removed; use `data_source` / `data_sink` / `deadletter_sink` and `data_sources` / `data_sinks` / `deadletter_sinks` / `schema_sinks`.
- One merge rule for `skipprd connect`, Python registration, and `Config.save`: each top-level key you set replaces that key; keys you don't set are kept. A flattened nested CLI flag (`--object-store-type file`) replaces the whole `object_store` block. A new file starts empty, so `connect` no longer writes `skipprd_el_storage_mode: local` unless you pass it. `--store-name` requires `--store-type`.
- `skipprd connect`, `Config.save`, and Python registration check the whole merged file: every entry names a known plugin (kinds match case-insensitively and are written in canonical case), and every secret field is exactly `${NAME}`. They write YAML only and refuse `skipprd.json` / `skipprd.toml`. Entry names cannot contain `.`. Every pipeline that has a `data_source` must validate, no two sinks may share a SkipprLake or Duckdb namespace, and every sink must pair with the schema sink it links. A failing check leaves the file as it was, including `connect` root flags such as `--workspace`. An entry still being filled in one field at a time may be written; `discover`, `sync`, and a `Session` refuse it, and `skipprd doctor` reports it. A Duckdb, SkipprLake, or AthenaIceberg schema sink and every data or deadletter sink of that plugin that links it hold one config: the fields `connect` or Python `data_sink` / `deadletter_sink` registration passes go to all of them, a new or empty one starts as a copy, and a group that already differs is refused rather than overwritten. `Config.save` never rewrites a pair. A `Session` runs the same whole-config check before it narrows to its pipeline.
- A Python `Session` resolves and checks only its own pipeline's entries, so `query` and `df` see that pipeline's views. Startup checks (dependency violations, `WAL_STORAGE`, `SKIPPRD_EL_STORAGE_MODE`, `SKIPPR_STORE_TYPE`, reserved pipeline names, the data directory) raise `ValueError` instead of exiting the interpreter. `Session.doctor()` returns `ok` and `checks`; the `config_path` key is removed. `S3Storage`, `DynamoDbStore`, `CloudTablesStore`, `workspace`, `tenant`, and `wal_s3_bucket` reject empty values. Free-form fields (`inject_fields`, `filters`) keep integers exact and raise on integers outside 64 bits, non-finite floats, non-`str` keys, and values that are not JSON.
- `skipprd query` registers views only for pipelines the config defines; a pipeline still listed in the workspace registry but removed from `skippr.yml` is skipped instead of failing the query.
- `pipelines.*.cdc.business_key_columns` is removed; use `cdc.default.business_key_columns`. `cdc` and `cdc.default` / `cdc.namespaces.*` reject unknown keys.
- Rust `skipprd::api::Session::from_config` returns `Session`, not `Result`.
- `TRANSFORM_FLATTEN_EVENTS` applies wherever `transform.flatten_events` is read, including cluster pipeline views and discovered metadata.
- The deprecated `offset_store` / `offset_dynamodb_table` keys are rejected at load, and `SKIPPR_OFFSET_STORE` / `SKIPPR_OFFSET_DYNAMODB_TABLE` are a startup error. Use `skippr.store` and `SKIPPR_STORE_TYPE` / `SKIPPR_STORE_NAME`.

### Added

- `ALTER TABLE` is the only schema DDL: `RENAME COLUMN`, `MERGE COLUMN`, `DROP COLUMN`, and widening `ALTER COLUMN ... TYPE`. Iceberg and skippr metadata stay in sync. The pipeline must be `DISABLED`.
- Enumerated `ALTER TABLE` matrix in Rust (`rename` / `merge` / `drop` / `promote`, matching and sequential Iceberg ids, nested `TO` paths) and an S3 → SkipprLake e2e job that runs the same statements against a real lake table.
- `skipprd migrate` and Python `Migration` / `Session.migrate()` apply `migrations/*.sql` in-stream: skippr metadata, live WAL, and native destination DDL. The skippr store journals each file so a retry is idempotent. Iceberg (SkipprLake, Athena Iceberg, DuckDB) plus Snowflake, Postgres, BigQuery, Redshift, and MotherDuck. Glue/Hive and ClickHouse fail closed. `DISABLE PIPELINE` still freezes ingest; it is not the ALTER gate.
- `pipelines.*.type` is a closed enum (`ingest` | `copy` | `cdc`). `type: copy` is decode × encode (json/csv/xml → jsonl/csv/xml) through format-agnostic WAL frames; compact encodes the sink `format`. Copy CSV columns are top-level scalars; nested objects and arrays are compact JSON strings.
- Logs, metrics envelopes, and config snapshots label `pipeline_type` (`ingest` | `copy` | `cdc`) from YAML `pipelines.*.type`. `PIPELINE_TYPE` does not override it.

### Fixed

- Leftover sled → fjall migrate ranges from the persist cursor and keeps sled open until the copy finishes. It no longer reopens the 2.8 GB file and scans from key 1 every 64 keys. Crash resume still uses the cursor; a missing cursor starts over (idempotent puts); a corrupt cursor fail-closes.
- `skipprd query` after migrate uses the two-part Iceberg name (`s3_alter.s3_alter`). A one-part name resolved as `datafusion.public.*` and missed the table.
- File-to-Postgres e2e keeps migration SQL inside the composite `run` block so GitHub Actions can load the action.
- DATA_DIR min-free (default 5 GB) is tuned down when it is larger than the free space left at the high watermark, so a small volume cannot pause at the floor and then fail to resume.
- `skipprd query` maps Iceberg column names by field id after a `replace_schema` rename, so `SELECT` uses the evolved name.
- `skipprd migrate` reuses the open skippr store instead of opening sled twice under the ingest lease.
- Compaction treats `buffer_threshold_bytes` as group bytes (same sink / namespace / partition / time), not per-slice. Partitioned COPY leftover WAL can drain without waiting `buffer_threshold_seconds`.
- WAL recover marks leftover committed slices ready once. Live ingest after recover still waits for group bytes or the time gate.
- Acked compaction manifests are terminal: they do not fence leftover slices or get reserved as new work. Recover deletes leftover Acked files. COPY removes the manifest after tombstone, same as Arrow.
- Dead Sent manifests whose segment files are gone are dropped instead of retrying forever.
- COPY Identity PUT uses the grouped compaction timeout (default 900s) instead of waiting forever.
- Runtime sink pool acquire no longer holds a `Notify` future across `maybe_grow_one()`.
- Durable `mutation.log` replay logs start and finish so a multi-GB open is visible at `info`.
- Runtime short-frame warnings fire only on the 6-byte omitted-length-prefix signature (`PrepareSink` tag 6 used as the next frame length). `PluginFrame::Installed` is a 4-byte unit variant (`prefix=[01,00,00,00]`) and no longer logs as a COPY desync.
- Runtime control frames reject trailing bincode bytes so a 4-byte-too-long admin frame cannot steal the next length prefix. A 6-byte payload that is `PrepareSink` tag `6` was read as a length, then `request_id=31` (`integer 31, expected variant index 0 <= i < 11; prefix=[1f, 00, 00, 00, 00, 00]`). Writes now put length and payload in one buffer.
- Host and sink plugins log control-frame names, request ids, and short-frame warnings. Python `Session` enables skipprd file/stderr logs (`SKIPPR_LOG_LEVEL`, default `info`) so Iceberg hosts no longer leave `skipprd.*.log` empty.
- S3 → S3 COPY e2e adds a namespace burst (16 `detail-type` objects, then Identity PUT) and fails on the desync markers.
- Copy Identity-PUT S3 (and other object sinks) no longer fail after handshake when the next control frame is `PrepareSink` / `RawBytes`.
- Runtime frame decode errors include the first payload bytes so a tag/layout mismatch is visible without a debugger.
- `RENAME COLUMN region TO detail.region` moves the field into the nested record and writes the flattened Iceberg name `detail_region`.
- Quoted hyphenated Iceberg namespaces (`s3_alter."skippr-e2e-sample-data"`) resolve for `ALTER TABLE`.
- `ALTER TABLE` matches Iceberg columns by name (including flattened `detail.truck_reg` → `detail_truck_reg`) when skippr's hashed `field_id` is not the Iceberg id. Glue tables created with sequential Iceberg ids can be renamed, promoted, merged, and dropped.
- `discover` no longer force-enables a `DISABLED` pipeline. `DISABLE PIPELINE` is freeze-only; it is not the `ALTER TABLE` gate.

### Changed

- SHA batteries for `/skippr-release` are rust File smoke + `linux_dst`, fuzz, skippr-perf, and skippr-perf-db. TPC-H SF10 stays `/skippr-tpc` and does not gate the tag.
- Runtime plugin `{semver}` and `latest` manifest indexes must list every workspace catalog plugin, including File source and sink. A three-plugin S3/Athena/Glue subset is a publish error.
- Catalog `ROW_MAX_BYTES` is 4 MiB (was 350 KiB, DynamoDB item headroom). Fjall is the live store; COPY segment-index rows at ~514 KiB no longer fail closed.
- Per-request runtime IPC frame names (`control write` / `control read`) are `debug`, not `info`. Handshake, decode errors, and the 6-byte PrepareSink desync warn stay. Staging with `SKIPPR_LOG_LEVEL=info` logged every PrepareSink/ack on the COPY hot path.
- Plugin crate patch versions are bumped so catalog paths pick up the SDK wire/logging change.

## [15.12.1]

### Fixed

- Runtime plugin discovery uses `{skipprd-semver}/manifest-index.json`, not `/latest/`. Tagged 15.12.1 hosts stay on the protocol-17 plugin bundle published with this tag.
- Release CI matches current rust.yml: GitHub-hosted runners and Cloudflare R2. No Depot, ECR, CodeArtifact, or AWS S3.

## 17.0.0 and earlier (not split by version)

### Breaking

- The `Iceberg` data-sink and schema-sink plugin is **`SkipprLake`**. Nested `catalog.type` / `query_engine` / `table_prefix` / `table_location_prefix` are removed. Flat keys: `warehouse`, `catalog_table`, `table_namespace`, `region`.
- Athena on Iceberg is a separate plugin **`AthenaIceberg`**. `Athena` stays Hive Parquet + Glue. `skipprd query` serves Iceberg ∪ WAL for SkipprLake, AthenaIceberg, and Duckdb; Hive Athena and other non-Iceberg sinks stay WAL-only.
- **`skipprd serve`** exposes Iceberg REST (`crates/skippr-iceberg-rest`) and local Flight SQL for one physical Iceberg catalog.
- **`Duckdb`** is a skipprd output plugin (filesystem Iceberg catalog). SDE does not treat DuckDB as a warehouse.
- SDE skipprd-binary env is **`SKIPPRD_BIN`** only.
- Plugin identity in `by_name` is generated `DataSource`/`DataSink`/`SchemaSink::parse` (case-insensitive). `Azure` is not `AzureBlob`.
- `skipprd query` / `SHOW DOCS` / `sql-help` statement copy comes from `sqlrt::docs::get_sql_docs()`. Checked-in `sql-docs.md` must match `get_sql_docs_formatted()`. Glue/Athena are not the engine query catalog.
- SkipprStore (`skippr.store.type` + `skippr.store.name`) replaced `offset_store` / `offset_dynamodb_table`. Current Skippr Store lock: [skippr-store-kv.md](docs/docs/maintainers/skippr-store-kv.md) (lake catalog is not Skippr Store).

## [5.7.2] - 2024-03-23

### Added
- Full support for `array` of `structs` data type
- New syntax support in configuration files
- Schema dump now outputs metadata structure for easier alter statements
- Automatic schema synchronization on startup

### Changed
- Improved CPU thread count handling
- Updated output plugin naming convention
- Code cleanup and optimization

### Fixed
- Various compilation issues
- Syntax-related bugs
- Performance issues with large record sets

### Technical Details
- Schema synchronization improvements
- Code structure optimization
- Build system enhancements

## [0.1.0] - 2024-03-23
- Initial development version
