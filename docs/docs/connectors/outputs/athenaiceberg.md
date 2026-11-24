---
title: Athena Iceberg
description: Land Skipprd pipelines as Apache Iceberg tables in S3, registered in Glue, and queryable from Athena and skipprd query.
---

# Athena Iceberg

Use Athena Iceberg when you want Iceberg tables that Athena can query: merge, replace a day, and schema evolution without rewriting Hive DDL yourself. The destination publishes the Iceberg table on the first compact.

For Hive tables on S3, use [Athena](/connectors/outputs/athena). For a Skippr-managed catalog, use [SkipprLake](/connectors/outputs/skipprlake).

## Before you begin

- An S3 warehouse prefix Skipprd can write (`s3://bucket/path/`).
- A Glue database and an Athena workgroup.
- A results bucket name for Athena.
- IAM for S3 on the warehouse prefix plus Glue Iceberg table APIs.

```bash
export AWS_ACCESS_KEY_ID="..."
export AWS_SECRET_ACCESS_KEY="..."
export AWS_DEFAULT_REGION="us-east-1"
```

## Configure

::: code-group

```python [Python]
from skippr import Config, DataSinkAthenaIceberg, Pipeline

cfg = Config.discover()
lake = cfg.data_sink(
    "lake",
    DataSinkAthenaIceberg(
        warehouse="s3://my-iceberg-warehouse/",
        glue_database_name="analytics",
        athena_workgroup_name="primary",
        athena_results_s3_bucket="my-athena-results",
        region="us-east-1",
    ),
)
cfg.pipeline("reports", Pipeline(data_source=cfg.get_data_source("sample"), data_sink=lake))
cfg.save()
```

```bash [CLI]
skipprd connect data-sink athenaiceberg \
  --pipeline reports \
  --name lake \
  --warehouse s3://my-iceberg-warehouse/ \
  --glue-database-name analytics \
  --athena-workgroup-name primary \
  --athena-results-s3-bucket my-athena-results \
  --region us-east-1
```

```yaml [YAML]
data_sinks:
  lake:
    AthenaIceberg:
      warehouse: s3://my-iceberg-warehouse/
      glue_database_name: analytics
      athena_workgroup_name: primary
      athena_results_s3_bucket: my-athena-results
      region: us-east-1
```

:::

## Options

| Key | Type | Required/Default | Description |
|---|---|---|---|
| `warehouse` | URI | Required | Iceberg warehouse root (`s3://…`) |
| `glue_database_name` | string | Required | Glue database |
| `athena_workgroup_name` | string | Required | Athena workgroup |
| `athena_results_s3_bucket` | string | Required | Athena results bucket name |
| `region` | string | Not set | AWS region |
| `catalog_id` | string | Not set | Glue catalog id when it is not the account default |
| `object_store` | object | AWS S3 | Override the file store (see SkipprLake for `s3` / `r2` shapes) |

## How data lands

Each source namespace becomes an Iceberg table in `glue_database_name` on the first compact. Ingest alone does not create the table. Skipprd maintains snapshots: recent commits are kept, older ones expire, and small files are rewritten. Do not rely on time travel to old snapshots.

With `transform.batch_time_fields` and `transform.batch_time_unit`, Skipprd adds one hidden Iceberg time transform (`year`, `month`, `day`, or `hour`) on the event-time column, plus identity partitions from `batch_partition_fields`. It does not write `year`/`month`/`day` int columns unless `transform.identity_date_columns` is true. Then it materializes UTC calendar ints and identity-partitions them at that depth (`day` → `year`,`month`,`day`) so Athena accepts `WHERE year = 2026 AND month = 11`. Do not use Iceberg’s `year()` transform as a column named `year` (that stores years since 1970). `minute` is rejected (Iceberg has no `minute()`). POSIX millis and micros in numeric columns resolve as event time, then the transform runs on the timestamp. Deadletter Iceberg tables stay unpartitioned. Default filter is `WHERE event_ts >= TIMESTAMP '2026-11-07 00:00:00' AND event_ts < TIMESTAMP '2026-11-08 00:00:00'`. Recreate an existing Iceberg table if the live spec does not match (hidden transform vs identity calendar ints). Snapshot present plus spec mismatch fail-closes; drop the table first.

Supports `append`, `merge_by_key`, `replace_partition`, and `replace_table`. `skipprd query` reads the Iceberg table plus in-flight WAL rows.

## Troubleshooting

| Symptom | Fix |
|---|---|
| Glue / Iceberg permission errors | Grant Iceberg table APIs on the database, not only Hive `CreateTable` |
| `AccessDenied` on the warehouse | Grant `s3:PutObject` and list on the warehouse prefix |
| Source refuses to start (`replace_partition`) | You are on Hive Athena by mistake — this page is the Iceberg destination |

## Next steps

- [Streamhouse](/concepts/datalake)
- [How sources land](/concepts/source-landing-semantics)
