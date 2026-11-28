//! Engine preflight: config, env refs, sources, optional sinks, WAL.

use serde::Serialize;

use crate::helpers::configuration::{Config, Pipeline};

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum DoctorSeverity {
    Info,
    Error,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct DoctorCheck {
    pub ok: bool,
    pub severity: DoctorSeverity,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggested_fix_command: Option<String>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct DoctorResult {
    pub ok: bool,
    pub checks: Vec<DoctorCheck>,
}

/// Check `config`. `pipeline = None` is the whole file; `Some(name)` is that
/// pipeline only. Live source/sink probes are not part of doctor.
pub fn run(config: &Config, pipeline: Option<&str>) -> DoctorResult {
    let mut checks = Vec::new();
    let selected: Vec<(&String, &Pipeline)> = match pipeline {
        Some(name) => match config.pipelines.get_key_value(name) {
            Some(pair) => vec![pair],
            None => {
                checks.push(fail(&format!("pipeline '{name}' is not defined")));
                Vec::new()
            }
        },
        None => {
            if config.pipelines.is_empty() {
                checks.push(fail("no pipelines configured"));
            } else {
                checks.push(pass(&format!(
                    "{} pipeline(s) configured",
                    config.pipelines.len()
                )));
            }

            if config
                .data_sources
                .as_ref()
                .map(|s| s.is_empty())
                .unwrap_or(true)
            {
                checks.push(fail("data_sources is empty"));
            } else {
                checks.push(pass("data_sources configured"));
            }

            let sinks = config.data_sinks.as_ref();
            if sinks.map(|s| !s.is_empty()).unwrap_or(false) {
                checks.push(pass("data_sinks configured (optional)"));
            } else {
                checks.push(info("no data_sink; WAL is the dataset"));
            }
            config.pipelines.iter().collect()
        }
    };

    for (name, selected_pipeline) in selected {
        let bound = config.bind_pipeline(name);
        let violations = bound.pipeline_dependency_violations();
        if violations.is_empty() {
            let sink = if selected_pipeline.data_sink.is_some() {
                "source+sink"
            } else {
                "source, WAL-only"
            };
            checks.push(pass(&format!("pipeline '{name}' ({sink})")));
        } else {
            for line in violations.into_iter().filter(|line| !line.is_empty()) {
                checks.push(fail(&line));
            }
        }
        wal_checks(&mut checks, config, selected_pipeline);
    }
    for violation in config.whole_config_violations() {
        checks.push(fail(&violation));
    }

    let ok = checks
        .iter()
        .all(|c| c.ok || c.severity == DoctorSeverity::Info);
    DoctorResult { ok, checks }
}

fn wal_checks(checks: &mut Vec<DoctorCheck>, config: &Config, _pipeline: &Pipeline) {
    let mode = config.get_storage_mode();
    checks.push(pass(&format!("skipprd_el_storage_mode={mode}")));
}

fn pass(message: &str) -> DoctorCheck {
    DoctorCheck {
        ok: true,
        severity: DoctorSeverity::Info,
        message: message.to_string(),
        suggested_fix_command: None,
    }
}

fn info(message: &str) -> DoctorCheck {
    DoctorCheck {
        ok: true,
        severity: DoctorSeverity::Info,
        message: message.to_string(),
        suggested_fix_command: None,
    }
}

fn fail(message: &str) -> DoctorCheck {
    DoctorCheck {
        ok: false,
        severity: DoctorSeverity::Error,
        message: message.to_string(),
        suggested_fix_command: None,
    }
}

impl DoctorResult {
    pub fn print_text(&self) {
        for c in &self.checks {
            if c.ok {
                println!("  [ok]   {}", c.message);
            } else {
                println!("  [FAIL] {}", c.message);
            }
        }
        if self.ok {
            println!("\nAll checks passed.");
        } else {
            println!("\nSome checks failed.");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::run;
    use crate::helpers::configuration::Config;
    use serde_json::json;
    use serial_test::serial;

    fn clear_transform_env() {
        std::env::remove_var("TRANSFORM_BATCH_TIME_UNIT");
        std::env::remove_var("TRANSFORM_BATCH_TIME_FIELDS");
        std::env::remove_var("TRANSFORM_IDENTITY_DATE_COLUMNS");
        Config::reset_envcache();
    }

    fn two_pipelines_one_dangling() -> Config {
        serde_json::from_value(json!({
            "skippr": { "workspace": "quickstart", "skipprd_el_storage_mode": "local" },
            "pipelines": {
                "p1": { "data_source": "data_sources.sample" },
                "p2": { "data_source": "data_sources.foo" }
            },
            "data_sources": {
                "sample": { "S3": { "s3_bucket": "b", "s3_prefix": "p" } }
            }
        }))
        .unwrap()
    }

    #[test]
    #[serial]
    fn doctor_accepts_wal_only_pipeline() {
        clear_transform_env();
        let config: Config = serde_json::from_value(json!({
            "skippr": { "workspace": "quickstart", "skipprd_el_storage_mode": "local" },
            "pipelines": {
                "bikehire": { "data_source": "data_sources.sample" }
            },
            "data_sources": {
                "sample": { "S3": { "s3_bucket": "b", "s3_prefix": "p" } }
            }
        }))
        .unwrap();
        let result = run(&config, None);
        assert!(result.ok, "{:?}", result.checks);
    }

    #[test]
    fn doctor_fails_without_source() {
        let config: Config = serde_json::from_value(json!({
            "skippr": { "workspace": "quickstart" },
            "pipelines": {
                "bikehire": {}
            }
        }))
        .unwrap();
        let result = run(&config, None);
        assert!(!result.ok);
    }

    #[test]
    fn doctor_fails_when_skippr_yml_is_missing() {
        let result = run(&Config::new(), None);
        assert!(!result.ok);
        assert!(
            result
                .checks
                .iter()
                .any(|c| !c.ok && c.message.contains("no pipelines configured")),
            "{:?}",
            result.checks
        );
        assert!(
            result
                .checks
                .iter()
                .any(|c| !c.ok && c.message.contains("data_sources is empty")),
            "{:?}",
            result.checks
        );
    }

    #[test]
    fn doctor_fails_on_a_dangling_source_ref() {
        let config = two_pipelines_one_dangling();
        let result = run(&config, None);
        assert!(!result.ok);
        assert!(
            result.checks.iter().any(|c| {
                !c.ok && c.message.contains("data_sources.foo") && c.message.contains("not defined")
            }),
            "{:?}",
            result.checks
        );
    }

    #[test]
    #[serial]
    fn doctor_scopes_to_named_pipeline() {
        clear_transform_env();
        let config = two_pipelines_one_dangling();
        let whole = run(&config, None);
        assert!(!whole.ok, "{:?}", whole.checks);

        let p1 = run(&config, Some("p1"));
        assert!(p1.ok, "{:?}", p1.checks);
        assert!(
            p1.checks
                .iter()
                .any(|c| c.ok && c.message.contains("pipeline 'p1'")),
            "{:?}",
            p1.checks
        );
        assert!(
            !p1.checks
                .iter()
                .any(|c| c.message.contains("pipeline 'p2'")),
            "{:?}",
            p1.checks
        );

        let p2 = run(&config, Some("p2"));
        assert!(!p2.ok, "{:?}", p2.checks);
        assert!(
            p2.checks.iter().any(|c| {
                !c.ok && c.message.contains("data_sources.foo") && c.message.contains("not defined")
            }),
            "{:?}",
            p2.checks
        );
    }

    #[test]
    fn doctor_fails_on_kafka_sink_format_csv() {
        let config: Config = serde_json::from_value(json!({
            "skippr": { "workspace": "quickstart", "skipprd_el_storage_mode": "local" },
            "pipelines": {
                "p": {
                    "data_source": "data_sources.pipe",
                    "data_sink": "data_sinks.k"
                }
            },
            "data_sources": {
                "pipe": { "Stdin": { "format": "json" } }
            },
            "data_sinks": {
                "k": { "Kafka": { "brokers": "localhost:9092", "topic": "t", "format": "csv" } }
            }
        }))
        .unwrap();
        let result = run(&config, None);
        assert!(!result.ok, "{:?}", result.checks);
        assert!(
            result
                .checks
                .iter()
                .any(|c| !c.ok && c.message.contains("Kafka sink format")),
            "{:?}",
            result.checks
        );
    }

    #[test]
    fn doctor_fails_on_stdin_mode_line() {
        let config: Config = serde_json::from_value(json!({
            "skippr": { "workspace": "quickstart", "skipprd_el_storage_mode": "local" },
            "pipelines": {
                "pipe": { "data_source": "data_sources.pipe" }
            },
            "data_sources": {
                "pipe": { "Stdin": { "mode": "line", "format": "json" } }
            }
        }))
        .unwrap();
        let result = run(&config, None);
        assert!(!result.ok, "{:?}", result.checks);
        assert!(
            result.checks.iter().any(|c| {
                !c.ok && (c.message.contains("stream") || c.message.contains("batch"))
            }),
            "{:?}",
            result.checks
        );
    }

    #[test]
    fn doctor_fails_when_named_pipeline_is_missing() {
        let config = two_pipelines_one_dangling();
        let result = run(&config, Some("nope"));
        assert!(!result.ok);
        assert!(
            result
                .checks
                .iter()
                .any(|c| !c.ok && c.message.contains("pipeline 'nope' is not defined")),
            "{:?}",
            result.checks
        );
    }

    #[test]
    fn unresolved_env_fails_at_config_load_not_as_a_doctor_check() {
        let path = std::env::temp_dir().join(format!(
            "skipprd-doctor-missing-env-{}.yml",
            std::process::id()
        ));
        std::fs::write(
            &path,
            "skippr:\n  workspace: quickstart\n  skipprd_el_storage_mode: local\npipelines:\n  p1:\n    data_source: data_sources.sample\ndata_sources:\n  sample:\n    S3:\n      s3_bucket: ${SKIPPR_DOCTOR_MISSING_BUCKET}\n      s3_prefix: p\n",
        )
        .unwrap();
        std::env::remove_var("SKIPPR_DOCTOR_MISSING_BUCKET");
        let err = Config::load_path(&path).expect_err("missing ${NAME} must fail closed");
        let _ = std::fs::remove_file(&path);
        assert!(err.contains("SKIPPR_DOCTOR_MISSING_BUCKET"), "{err}");
    }
}
