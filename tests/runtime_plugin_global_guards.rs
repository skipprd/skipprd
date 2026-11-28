use std::path::PathBuf;

use regex::Regex;
use walkdir::WalkDir;

#[test]
fn runtime_plugin_binaries_use_bounded_sdk_main() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let tokio_main = Regex::new(r"#\s*\[\s*tokio::main\b").unwrap();
    let mut main_count = 0;
    let mut violations = Vec::new();

    for relative_dir in ["plugins/data_source", "plugins/data_sink"] {
        for entry in WalkDir::new(root.join(relative_dir))
            .into_iter()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_file())
            .filter(|entry| entry.file_name() == "main.rs")
        {
            main_count += 1;
            let path = entry.path();
            let contents = std::fs::read_to_string(path)
                .unwrap_or_else(|err| panic!("failed to read {}: {}", path.display(), err));

            if tokio_main.is_match(&contents) {
                violations.push(format!("{} uses #[tokio::main]", path.display()));
            }
            if !contents.contains("skippr_runtime_sdk::runtime_main!(") {
                violations.push(format!(
                    "{} must use skippr_runtime_sdk::runtime_main!",
                    path.display()
                ));
            }
        }
    }

    assert!(main_count > 0, "no runtime plugin binaries were checked");
    assert!(
        violations.is_empty(),
        "runtime plugin binaries must use the bounded SDK main:\n{}",
        violations.join("\n")
    );
}

#[test]
fn runtime_sink_and_schema_plugins_do_not_reintroduce_host_globals() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    assert!(
        !root.join("plugins/skippr-plugin-runtime-link").exists(),
        "legacy runtime-link crate should be deleted"
    );
    let monitored_dirs = ["plugins/data_sink"];
    let banned_patterns = [
        ("Config::", Regex::new(r"\bConfig::").unwrap()),
        ("METADATA", Regex::new(r"\bMETADATA\b").unwrap()),
        ("PIPELINE_NAME", Regex::new(r"\bPIPELINE_NAME\b").unwrap()),
        ("std::env::var(", Regex::new(r"std::env::var\(").unwrap()),
    ];

    let mut violations = Vec::new();
    for relative_dir in monitored_dirs {
        for entry in WalkDir::new(root.join(relative_dir))
            .into_iter()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_file())
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "rs"))
        {
            let path = entry.path();
            let contents = std::fs::read_to_string(path)
                .unwrap_or_else(|err| panic!("failed to read {}: {}", path.display(), err));
            for (name, pattern) in &banned_patterns {
                if pattern.is_match(&contents) {
                    violations.push(format!("{} matched {}", path.display(), name));
                }
            }
        }
    }

    assert!(
        violations.is_empty(),
        "runtime sink/schema files must not use host-owned globals:\n{}",
        violations.join("\n")
    );
}

#[test]
fn runtime_source_plugins_do_not_reload_host_yaml_config() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let banned = Regex::new(r"\bConfig::").unwrap();
    let mut violations = Vec::new();
    for entry in WalkDir::new(root.join("plugins/data_source"))
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file())
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "rs"))
    {
        let path = entry.path();
        let contents = std::fs::read_to_string(path)
            .unwrap_or_else(|err| panic!("failed to read {}: {}", path.display(), err));
        if banned.is_match(&contents) {
            violations.push(path.display().to_string());
        }
    }
    assert!(
        violations.is_empty(),
        "data_source plugins must not call skippr Config:: (framed start.context is SoT):\n{}",
        violations.join("\n")
    );
}

#[test]
fn legacy_runtime_plugin_authoring_artifacts_are_deleted() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    assert!(
        !root.join("runtime_plugins/manifests").exists(),
        "legacy runtime plugin manifest templates should be deleted"
    );
}

#[test]
fn runtime_sink_and_schema_plugins_use_sdk_entrypoints() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let entrypoint_bans = [
        (
            "RuntimeSessionHello",
            Regex::new(r"\bRuntimeSessionHello\b").unwrap(),
        ),
        (
            "SKIPPR_RUNTIME_CONTROL_ADDR_ENV",
            Regex::new(r"\bSKIPPR_RUNTIME_CONTROL_ADDR_ENV\b").unwrap(),
        ),
        (
            "SKIPPR_RUNTIME_DATA_ADDR_ENV",
            Regex::new(r"\bSKIPPR_RUNTIME_DATA_ADDR_ENV\b").unwrap(),
        ),
        (
            "HostFrame::PrepareSink",
            Regex::new(r"\bHostFrame::PrepareSink\b").unwrap(),
        ),
        (
            "HostFrame::RunSchema",
            Regex::new(r"\bHostFrame::RunSchema\b").unwrap(),
        ),
    ];
    let mut violations = Vec::new();

    assert!(
        !root.join("plugins/schema_sink").exists(),
        "schema sink plugin crates must be deleted"
    );
    for (relative_dir, helper_call) in [("plugins/data_sink", "run_runtime_data_sink_plugin(")] {
        for entry in WalkDir::new(root.join(relative_dir))
            .into_iter()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_file())
            .filter(|entry| entry.file_name() == "main.rs")
        {
            let path = entry.path();
            let contents = std::fs::read_to_string(path)
                .unwrap_or_else(|err| panic!("failed to read {}: {}", path.display(), err));

            if !contents.contains("sink_runtime_entry") || !contents.contains(helper_call) {
                violations.push(format!(
                    "{} must use skippr_runtime_sdk::sink_runtime_entry::{}",
                    path.display(),
                    helper_call.trim_end_matches('(')
                ));
            }

            for (name, pattern) in &entrypoint_bans {
                if pattern.is_match(&contents) {
                    violations.push(format!("{} matched {}", path.display(), name));
                }
            }
        }
    }

    assert!(
        violations.is_empty(),
        "runtime sink/schema plugins must stay on SDK entrypoints:\n{}",
        violations.join("\n")
    );
}

#[test]
fn athena_data_upload_stays_on_the_shared_async_object_writer() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let path = root.join("plugins/data_sink/athena/src/athena.rs");
    let contents = std::fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("failed to read {}: {}", path.display(), err));

    for forbidden in [
        "struct MultipartWriter",
        "block_in_place",
        "Handle::current().block_on",
        "batches.extend(chunk.batches)",
        "record_batches_to_stream",
    ] {
        assert!(
            !contents.contains(forbidden),
            "Athena data uploads must not contain legacy token '{}'",
            forbidden
        );
    }
    assert!(
        contents.contains("ObjectWriteSession::new"),
        "Athena data uploads must use skippr-object-writer"
    );
    assert!(
        contents.contains("reader.into_stream()"),
        "Athena grouped writes must flatten chunks without precollection"
    );
}

#[test]
fn runtime_sdk_source_child_does_not_reload_host_yaml() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("crates/skippr-runtime-sdk/src/append_source_runtime.rs");
    let src = std::fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("failed to read {}: {}", path.display(), err));
    assert!(
        !src.contains("Config::build_config"),
        "plugin children must not reload skippr.yml; framed start is SoT"
    );
    assert!(
        !src.contains("bind_pipeline"),
        "plugin children must not bind a host yaml Config"
    );
}

#[test]
fn ingest_submit_contract_is_ingest_batch_only() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let forbidden = [
        "submit_arrow_ipc_batches",
        "PluginDataFrame::IngestBatches",
        "ingest_runtime_batches_into_core",
        "for_each_parquet_ipc_batch",
        "fn sync_parquet",
        "RuntimeIngestPartitionBatch",
        "RuntimeOffsetPosition",
        "fn decode_copy(",
    ];
    let mut violations = Vec::new();
    for relative in [
        "src",
        "crates/skippr-runtime-sdk/src",
        "plugins/data_source",
    ] {
        let dir = root.join(relative);
        if !dir.exists() {
            continue;
        }
        for entry in WalkDir::new(&dir)
            .into_iter()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_file())
        {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("rs")
                && path.extension().and_then(|ext| ext.to_str()) != Some("py")
            {
                continue;
            }
            if path.file_name().and_then(|name| name.to_str())
                == Some("runtime_plugin_global_guards.rs")
            {
                continue;
            }
            let contents = std::fs::read_to_string(path).unwrap_or_default();
            for needle in forbidden {
                if contents.contains(needle) {
                    violations.push(format!("{} contains {needle}", path.display()));
                }
            }
        }
    }
    assert!(
        violations.is_empty(),
        "IngestBatch is the only source submit contract:\n{}",
        violations.join("\n")
    );
}

#[test]
fn flatten_schema_arrow_uses_core_coerce_json() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/ingest_work.rs");
    let src = std::fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", path.display()));
    assert!(
        src.contains("fn schema_arrow_cdc_sidecars"),
        "schema Arrow ingest must zip CDC sidecars by row count"
    );
    assert!(
        !src.contains("cannot carry CDC row sidecars"),
        "Arrow IPC snapshot batches may carry Snapshot sidecars"
    );
    let flatten = src.find("if flatten {").expect("flatten arm must exist");
    let window = &src[flatten..flatten.saturating_add(2500).min(src.len())];
    assert!(
        window.contains("coerced_batches_to_json_values"),
        "flatten + schema'd must coerce then JSON: {window}"
    );
    assert!(
        !window.contains("record_batch_to_json_values("),
        "flatten must not skip coerce via record_batch_to_json_values: {window}"
    );
}
