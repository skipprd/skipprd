use std::io;
use std::sync::Arc;

use futures::StreamExt;
use skippr_runtime_sdk::helpers::configuration::Config;
use skippr_runtime_sdk::helpers::snapshot_chunk::{
    snapshot_range_count, SnapshotChunkId, SNAPSHOT_RANGE_PARALLELISM,
};
use skippr_runtime_sdk::helpers::sql_ident::quote_pg_ident;
use skippr_runtime_sdk::plugins::cdc::WalRowMeta;
use skippr_runtime_sdk::snapshot::{replicate_snapshot_meta, submit_snapshot_chunk};
use skippr_runtime_sdk::source_compat::SourceSyncContext;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio_postgres::{Client, NoTls};

use crate::arrow_rows::PgArrowBuilder;

pub struct SnapshotSubmit {
    pub namespace: String,
    pub source_uri: String,
    pub cdc_meta: Option<WalRowMeta>,
    pub batch_rows: usize,
}

/// Holds the coordinator transaction that exported `name` so worker
/// `SET TRANSACTION SNAPSHOT` stays valid until drop.
pub struct ExportedSnapshot {
    pub name: String,
    _hold: Client,
}

impl ExportedSnapshot {
    pub fn hold(name: String, client: Client) -> Self {
        Self {
            name,
            _hold: client,
        }
    }
}

pub async fn export_repeatable_snapshot(conn_str: &str) -> io::Result<ExportedSnapshot> {
    let (client, conn) = connect(conn_str).await?;
    tokio::spawn(async move {
        if let Err(err) = conn.await {
            tracing::error!("Postgres snapshot coordinator connection error: {err}");
        }
    });
    client
        .batch_execute("BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .await
        .map_err(|err| io::Error::other(err.to_string()))?;
    let row = client
        .query_one("SELECT pg_export_snapshot()", &[])
        .await
        .map_err(|err| io::Error::other(err.to_string()))?;
    let name: String = row.get(0);
    validate_snapshot_name(&name)?;
    Ok(ExportedSnapshot {
        name,
        _hold: client,
    })
}

pub async fn copy_query(
    conn_str: &str,
    sql: &str,
    ingest_config: &Config,
    ctx: Arc<dyn SourceSyncContext>,
    batch_rows: usize,
) -> io::Result<()> {
    let submit = SnapshotSubmit {
        namespace: "postgres.query".to_string(),
        source_uri: "postgres://query".to_string(),
        cdc_meta: None,
        batch_rows,
    };
    copy_sql(conn_str, sql, 0, ingest_config, ctx.as_ref(), &submit, None).await
}

pub async fn copy_tables(
    conn_str: &str,
    tables: &[String],
    ingest_config: &Config,
    ctx: Arc<dyn SourceSyncContext>,
    cdc_meta: Option<WalRowMeta>,
    batch_rows: usize,
    snapshot: Option<&str>,
) -> io::Result<()> {
    if let Some(name) = snapshot {
        validate_snapshot_name(name)?;
    }
    for table_name in tables {
        let submit = SnapshotSubmit {
            namespace: format!("postgres.{table_name}"),
            source_uri: format!("postgres://{table_name}"),
            cdc_meta: cdc_meta.clone(),
            batch_rows,
        };
        copy_table(
            conn_str,
            table_name,
            ingest_config,
            Arc::clone(&ctx),
            &submit,
            snapshot,
        )
        .await?;
    }
    Ok(())
}

async fn copy_table(
    conn_str: &str,
    table_name: &str,
    ingest_config: &Config,
    ctx: Arc<dyn SourceSyncContext>,
    submit: &SnapshotSubmit,
    snapshot: Option<&str>,
) -> io::Result<()> {
    let (client, conn) = connect(conn_str).await?;
    tokio::spawn(async move {
        if let Err(err) = conn.await {
            tracing::error!("Postgres snapshot connection error: {err}");
        }
    });

    let (relpages, reltuples) = table_size(&client, table_name).await?;
    let ranges = snapshot_range_count(reltuples.max(0) as u64);
    let pages = relpages.max(1) as u64;
    let sem = Arc::new(Semaphore::new(SNAPSHOT_RANGE_PARALLELISM));
    let mut set = JoinSet::new();
    for range in 0..ranges {
        let sem = Arc::clone(&sem);
        let conn_str = conn_str.to_string();
        let table_name = table_name.to_string();
        let ingest_config = ingest_config.clone();
        let ctx = Arc::clone(&ctx);
        let snapshot = snapshot.map(str::to_string);
        let submit = SnapshotSubmit {
            namespace: submit.namespace.clone(),
            source_uri: submit.source_uri.clone(),
            cdc_meta: submit.cdc_meta.clone(),
            batch_rows: submit.batch_rows,
        };
        let (lo, hi) = ctid_bounds(range, ranges, pages);
        set.spawn(async move {
            let _permit = sem
                .acquire_owned()
                .await
                .map_err(|err| io::Error::other(err.to_string()))?;
            copy_range(
                &conn_str,
                &table_name,
                range,
                &lo,
                hi.as_deref(),
                &ingest_config,
                ctx.as_ref(),
                &submit,
                snapshot.as_deref(),
            )
            .await
        });
    }
    while let Some(res) = set.join_next().await {
        res.map_err(|err| io::Error::other(err.to_string()))??;
    }
    Ok(())
}

pub(crate) fn redact_libpq(conn_str: &str) -> String {
    conn_str
        .split_whitespace()
        .map(|part| {
            if part.starts_with("password=") && part.len() > "password=".len() {
                "password=***"
            } else {
                part
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) async fn connect(
    conn_str: &str,
) -> io::Result<(
    Client,
    impl std::future::Future<Output = Result<(), tokio_postgres::Error>> + Send,
)> {
    tokio_postgres::connect(conn_str, NoTls)
        .await
        .map_err(|err| {
            let cause = std::error::Error::source(&err)
                .map(|cause| format!(": {cause}"))
                .unwrap_or_default();
            io::Error::other(format!("{err}{cause}; libpq={}", redact_libpq(conn_str)))
        })
}

async fn copy_range(
    conn_str: &str,
    table_name: &str,
    range: u32,
    lo: &str,
    hi: Option<&str>,
    ingest_config: &Config,
    ctx: &dyn SourceSyncContext,
    submit: &SnapshotSubmit,
    snapshot: Option<&str>,
) -> io::Result<()> {
    let quoted = quote_pg_ident(table_name);
    let sql = match hi {
        Some(hi) => {
            format!("SELECT * FROM {quoted} WHERE ctid >= '{lo}'::tid AND ctid < '{hi}'::tid")
        }
        None => format!("SELECT * FROM {quoted} WHERE ctid >= '{lo}'::tid"),
    };
    copy_sql(conn_str, &sql, range, ingest_config, ctx, submit, snapshot).await
}

async fn copy_sql(
    conn_str: &str,
    sql: &str,
    range: u32,
    ingest_config: &Config,
    ctx: &dyn SourceSyncContext,
    submit: &SnapshotSubmit,
    snapshot: Option<&str>,
) -> io::Result<()> {
    let (client, conn) = connect(conn_str).await?;
    tokio::spawn(async move {
        if let Err(err) = conn.await {
            tracing::error!("Postgres snapshot range connection error: {err}");
        }
    });
    client
        .batch_execute("BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .await
        .map_err(|err| io::Error::other(err.to_string()))?;
    if let Some(name) = snapshot {
        validate_snapshot_name(name)?;
        client
            .batch_execute(&format!("SET TRANSACTION SNAPSHOT '{name}'"))
            .await
            .map_err(|err| io::Error::other(err.to_string()))?;
    }

    let stmt = client
        .prepare(sql)
        .await
        .map_err(|err| io::Error::other(err.to_string()))?;
    let stream = client
        .query_raw(&stmt, std::iter::empty::<i32>())
        .await
        .map_err(|err| io::Error::other(err.to_string()))?;
    let mut stream = std::pin::pin!(stream);
    let mut builder: Option<PgArrowBuilder> = None;
    let mut chunk = SnapshotChunkId::first_in_range(range);
    while let Some(row) = stream.next().await {
        let row = row.map_err(|err| io::Error::other(err.to_string()))?;
        if builder.is_none() {
            builder = Some(PgArrowBuilder::from_pg_columns(row.columns())?);
        }
        let sink = builder.as_mut().expect("builder");
        sink.append_pg_row(&row)?;
        if sink.rows() >= submit.batch_rows {
            flush_builder(sink, ingest_config, ctx, submit, chunk)?;
            chunk = chunk.next_seq();
        }
    }
    if let Some(sink) = builder.as_mut() {
        if sink.rows() > 0 {
            flush_builder(sink, ingest_config, ctx, submit, chunk)?;
        }
    }
    client
        .batch_execute("COMMIT")
        .await
        .map_err(|err| io::Error::other(err.to_string()))?;
    Ok(())
}

fn flush_builder(
    builder: &mut PgArrowBuilder,
    ingest_config: &Config,
    ctx: &dyn SourceSyncContext,
    submit: &SnapshotSubmit,
    chunk: SnapshotChunkId,
) -> io::Result<()> {
    let batch = builder.finish()?;
    let cdc_rows = submit
        .cdc_meta
        .as_ref()
        .map(|meta| replicate_snapshot_meta(meta, batch.num_rows()));
    submit_snapshot_chunk(
        ctx,
        ingest_config,
        submit.namespace.clone(),
        chunk,
        submit.source_uri.clone(),
        &batch,
        cdc_rows,
    )
}

async fn table_size(client: &Client, table_name: &str) -> io::Result<(i64, i64)> {
    let row = client
        .query_opt(
            "SELECT \
                (pg_relation_size($1::text::regclass) / current_setting('block_size')::bigint)::bigint, \
                GREATEST(reltuples, 0)::bigint \
             FROM pg_class \
             WHERE oid = $1::text::regclass",
            &[&table_name],
        )
        .await
        .map_err(|err| io::Error::other(err.to_string()))?;
    match row {
        Some(row) => Ok((row.get(0), row.get(1))),
        None => Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("Postgres relation {table_name} was not found for snapshot sizing"),
        )),
    }
}

fn ctid_bounds(range: u32, ranges: u32, pages: u64) -> (String, Option<String>) {
    let lo = u64::from(range).saturating_mul(pages) / u64::from(ranges.max(1));
    let hi = u64::from(range.saturating_add(1)).saturating_mul(pages) / u64::from(ranges.max(1));
    let start = format!("({lo},1)");
    if range + 1 >= ranges {
        (start, None)
    } else {
        (start, Some(format!("({hi},1)")))
    }
}

fn validate_snapshot_name(name: &str) -> io::Result<()> {
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Postgres snapshot name {name:?} is not a valid exported snapshot id"),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_libpq_hides_password_and_keeps_host() {
        assert_eq!(
            redact_libpq(
                "host=127.0.0.1 port=5435 user=postgres password=postgres dbname=skippr_cdc"
            ),
            "host=127.0.0.1 port=5435 user=postgres password=*** dbname=skippr_cdc"
        );
        let src = include_str!("snapshot.rs");
        let prod = src.split("#[cfg(test)]").next().expect("production source");
        assert!(prod.contains("libpq={}"));
        assert!(prod.contains("redact_libpq"));
        assert!(prod.contains("Error::source"));
    }

    #[test]
    fn last_range_has_no_upper_bound() {
        let (lo, hi) = ctid_bounds(0, 1, 10);
        assert_eq!(lo, "(0,1)");
        assert!(hi.is_none());
        let (lo, hi) = ctid_bounds(0, 2, 10);
        assert_eq!(lo, "(0,1)");
        assert_eq!(hi.as_deref(), Some("(5,1)"));
        let (lo, hi) = ctid_bounds(1, 2, 10);
        assert_eq!(lo, "(5,1)");
        assert!(hi.is_none());
    }

    #[test]
    fn snapshot_names_reject_sql() {
        assert!(validate_snapshot_name("00000003-00000028-1").is_ok());
        assert!(validate_snapshot_name("'; DROP TABLE").is_err());
        assert!(validate_snapshot_name("").is_err());
    }

    #[test]
    fn missing_relation_does_not_invent_one_page() {
        let src = include_str!("snapshot.rs");
        let prod = src.split("#[cfg(test)]").next().expect("production source");
        assert!(!prod.contains("Ok((1, 0))"));
        assert!(prod.contains("was not found for snapshot sizing"));
    }

    #[test]
    fn table_size_binds_table_name_as_text() {
        let src = include_str!("snapshot.rs");
        let prod = src.split("#[cfg(test)]").next().expect("production source");
        assert!(
            prod.contains("$1::text::regclass"),
            "tokio-postgres serializes &str as text, not oid/regclass"
        );
        assert!(!prod
            .replace("$1::text::regclass", "")
            .contains("$1::regclass"));
    }
}
