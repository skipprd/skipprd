use std::path::PathBuf;

use clap::{Parser, Subcommand};
use serde::Serialize;
use serde_json::Value;

use crate::discover::metadata_apply::{apply_namespace_field_rows, MetadataFieldRow};
use crate::discover::{Metadata, OutputMetadata, PipelineMetadata};
use crate::helpers::configuration::Config;

#[derive(Subcommand, Debug, Clone, PartialEq)]
pub enum MetadataAction {
    /// Show persisted pipeline metadata (per-namespace field list).
    Show(MetadataShowArgs),
    /// Apply reviewed schema fields for one namespace.
    Apply(MetadataApplyArgs),
}

#[derive(Parser, Debug, Clone, PartialEq)]
pub struct MetadataShowArgs {
    /// The pipeline to use.
    #[arg(short, long)]
    pub pipeline: String,
    /// Output mode: json or text.
    #[arg(long, default_value = "json")]
    pub output: String,
}

#[derive(Parser, Debug, Clone, PartialEq)]
pub struct MetadataApplyArgs {
    /// The pipeline to use.
    #[arg(short, long)]
    pub pipeline: String,
    /// Namespace to update.
    #[arg(long)]
    pub namespace: String,
    /// Path to JSON file `{ "fields": [ { "name", "field_type", "nullable" } ] }`, or `-` for stdin.
    #[arg(long)]
    pub schema: Option<PathBuf>,
    /// Inline schema JSON (same shape as `--schema` file).
    #[arg(long = "schema-json")]
    pub schema_json: Option<String>,
    /// Mark schema as evolved so the next compact publishes dest columns (default: true).
    #[arg(long, default_value_t = true)]
    pub evolved: bool,
    /// Output mode: json or text.
    #[arg(long, default_value = "json")]
    pub output: String,
}

#[derive(Serialize)]
struct MetadataShowResponse {
    ok: bool,
    pipeline: String,
    namespaces: Vec<MetadataNamespaceJson>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Serialize)]
struct MetadataNamespaceJson {
    namespace: String,
    fields: Value,
    source_fields: Value,
    dest_fields: Value,
}

#[derive(Serialize)]
struct MetadataApplyResponse {
    ok: bool,
    namespace: String,
    fields_written: usize,
    evolved: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

fn schema_fields_json(metadata: &Metadata) -> Value {
    let mut fields = metadata.field_details();
    fields.sort_by(|a, b| a.0.cmp(&b.0));
    serde_json::json!(fields
        .into_iter()
        .map(|(name, field_type, nullable)| {
            serde_json::json!({
                "name": name,
                "field_type": field_type,
                "nullable": nullable
            })
        })
        .collect::<Vec<_>>())
}

fn source_tree_json(metadata: &Metadata) -> Value {
    serde_json::json!(walk_source_fields(metadata, ""))
}

fn walk_source_fields(metadata: &Metadata, prefix: &str) -> Vec<Value> {
    let mut keys: Vec<_> = metadata.fields.keys().cloned().collect();
    keys.sort();
    let mut rows = Vec::new();
    for key in keys {
        let Some(child) = metadata.fields.get(&key) else {
            continue;
        };
        let name = if child.out_field_name.is_empty() {
            key.clone()
        } else {
            child.out_field_name.clone()
        };
        let path = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}.{name}")
        };
        let field_type = child.determined_type.as_str().to_string();
        rows.push(serde_json::json!({
            "name": path,
            "source_field_name": child.source_field_name,
            "out_field_name": child.out_field_name,
            "field_type": field_type,
            "nullable": child.nullable
        }));
        if !child.fields.is_empty() {
            rows.extend(walk_source_fields(child, &path));
        }
    }
    rows
}

fn dest_fields_json(pipeline: &PipelineMetadata, namespace: &str) -> Value {
    let Ok(output) = pipeline.output_metadata(namespace) else {
        return serde_json::json!([]);
    };
    let mut fields = Vec::new();
    collect_dest_fields(&output, "", &mut fields);
    fields.sort_by(|a, b| {
        a.get("name")
            .and_then(Value::as_str)
            .cmp(&b.get("name").and_then(Value::as_str))
    });
    serde_json::json!(fields)
}

fn collect_dest_fields(output: &OutputMetadata, prefix: &str, fields: &mut Vec<Value>) {
    for (key, field) in output.child_fields() {
        let name = if field.out_field_name().is_empty() {
            key.clone()
        } else {
            field.out_field_name().to_string()
        };
        let path = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}.{name}")
        };
        fields.push(serde_json::json!({
            "name": path,
            "field_type": field.determined_type().as_str(),
            "nullable": field.nullable()
        }));
        if field.child_fields().next().is_some() {
            collect_dest_fields(field, &path, fields);
        }
    }
}

fn emit_metadata_json<T: Serialize>(value: &T) {
    println!(
        "{}",
        serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".to_string())
    );
}

fn parse_schema_fields(raw: &str) -> Result<Vec<MetadataFieldRow>, String> {
    let value: Value =
        serde_json::from_str(raw).map_err(|e| format!("invalid schema JSON: {e}"))?;
    let fields_value = match value.get("fields") {
        Some(fields) => fields,
        _ if value.is_array() => &value,
        _ => {
            return Err("schema JSON must contain a \"fields\" array".to_string());
        }
    };
    let fields_array = fields_value
        .as_array()
        .ok_or_else(|| "schema \"fields\" must be an array".to_string())?;
    let mut rows = Vec::with_capacity(fields_array.len());
    for item in fields_array {
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "each field must have a non-empty \"name\"".to_string())?;
        let field_type = item
            .get("field_type")
            .or_else(|| item.get("type"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("field '{name}' must have \"field_type\""))?;
        let nullable = item
            .get("nullable")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        rows.push(MetadataFieldRow {
            name: name.to_string(),
            field_type: field_type.to_string(),
            nullable,
        });
    }
    Ok(rows)
}

async fn load_schema_fields(args: &MetadataApplyArgs) -> Result<Vec<MetadataFieldRow>, String> {
    if let Some(inline) = args.schema_json.as_ref().filter(|s| !s.trim().is_empty()) {
        return parse_schema_fields(inline);
    }
    let Some(path) = args.schema.as_ref() else {
        return Err("one of --schema or --schema-json is required".to_string());
    };
    let raw = if path.as_os_str() == "-" {
        let mut buf = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf)
            .map_err(|e| format!("failed to read schema from stdin: {e}"))?;
        buf
    } else {
        std::fs::read_to_string(path)
            .map_err(|e| format!("failed to read schema file '{}': {e}", path.display()))?
    };
    parse_schema_fields(&raw)
}

pub async fn run_metadata_show(config: &Config) {
    let pipeline_name = config.get_pipeline_name();
    let response = match config.get_metadata().await {
        Ok(pipeline_metadata) => metadata_show_ok(&pipeline_metadata),
        Err(_) => MetadataShowResponse {
            ok: true,
            pipeline: pipeline_name,
            namespaces: Vec::new(),
            error: None,
        },
    };
    emit_metadata_json(&response);
    if !response.ok {
        std::process::exit(1);
    }
}

fn metadata_show_ok(pipeline_metadata: &PipelineMetadata) -> MetadataShowResponse {
    let mut namespaces: Vec<MetadataNamespaceJson> = pipeline_metadata
        .metadata
        .iter()
        .map(|(namespace, metadata)| MetadataNamespaceJson {
            namespace: namespace.clone(),
            fields: schema_fields_json(metadata),
            source_fields: source_tree_json(metadata),
            dest_fields: dest_fields_json(pipeline_metadata, namespace),
        })
        .collect();
    namespaces.sort_by(|a, b| a.namespace.cmp(&b.namespace));
    MetadataShowResponse {
        ok: true,
        pipeline: pipeline_metadata.name.clone(),
        namespaces,
        error: None,
    }
}

pub async fn run_metadata_apply(config: &Config, args: &MetadataApplyArgs) {
    let namespace = args.namespace.clone();
    let evolved = args.evolved;
    let fields = match load_schema_fields(args).await {
        Ok(fields) => fields,
        Err(error) => {
            emit_metadata_json(&MetadataApplyResponse {
                ok: false,
                namespace,
                fields_written: 0,
                evolved,
                error: Some(error),
            });
            std::process::exit(1);
        }
    };
    match apply_namespace_field_rows(config, &args.namespace, &fields, evolved).await {
        Ok(fields_written) => {
            emit_metadata_json(&MetadataApplyResponse {
                ok: true,
                namespace: args.namespace.clone(),
                fields_written,
                evolved,
                error: None,
            });
        }
        Err(error) => {
            emit_metadata_json(&MetadataApplyResponse {
                ok: false,
                namespace: args.namespace.clone(),
                fields_written: 0,
                evolved,
                error: Some(error),
            });
            std::process::exit(1);
        }
    }
}

pub fn pipeline_for_action(action: &MetadataAction) -> &str {
    match action {
        MetadataAction::Show(args) => args.pipeline.as_str(),
        MetadataAction::Apply(args) => args.pipeline.as_str(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discover::{Metadata, PipelineMetadata, SkipprDataType};
    use crate::helpers::configuration::Config;

    #[test]
    fn show_includes_nested_source_tree_and_dest_fold() {
        let mut pipeline = PipelineMetadata::new(&Config::new());
        pipeline.flattened = true;
        let mut root = Metadata::new_with_type(SkipprDataType::Record, "orders");
        let mut detail = Metadata::new_with_type(SkipprDataType::Record, "detail");
        detail.set_field(
            "jobsite_code",
            Metadata::new_with_type(SkipprDataType::String, "jobsite_code"),
        );
        root.set_field("detail", detail);
        pipeline.metadata.insert("orders".into(), root);
        let show = metadata_show_ok(&pipeline);
        let ns = &show.namespaces[0];
        let source = ns.source_fields.as_array().expect("source_fields");
        assert!(
            source
                .iter()
                .any(|field| field["name"] == "detail.jobsite_code"),
            "{source:?}"
        );
        let fields = ns.fields.as_array().expect("fields");
        assert!(
            fields
                .iter()
                .any(|field| field["name"] == "detail.jobsite_code"),
            "{fields:?}"
        );
        let dest = ns.dest_fields.as_array().expect("dest_fields");
        assert!(
            dest.iter().any(|field| {
                field["name"] == "detail_jobsite_code" && field["field_type"] == "string"
            }),
            "{dest:?}"
        );
    }
}
