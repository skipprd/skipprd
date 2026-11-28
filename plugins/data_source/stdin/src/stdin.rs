use skippr_runtime_sdk::SkipprConfig;
use std::io::{self, BufRead, BufReader, Read};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_derive::Deserialize;
use tracing::error;

use crate::helpers::plugin_config::PluginConfigEntry;
use crate::helpers::Helpers;
use crate::serdes::input_format::InputFormat;
use crate::RUNNING;
use skippr_runtime_sdk::plugins::{DataSource, SourceExecutionContract, SourceOnceContract};
use skippr_runtime_sdk::progress::OffsetKey;
use skippr_runtime_sdk::serdes::stream_mode::StreamConsumerMode;
use skippr_runtime_sdk::source_compat::{
    submit_payload_batches_durable, IngestBatch, SourceSyncContext,
};

#[derive(Debug, Deserialize, SkipprConfig, Clone)]
pub struct DataSourceStdinPluginConfig {
    #[serde(default = "StreamConsumerMode::default_batch")]
    pub mode: StreamConsumerMode,
    pub format: Option<String>,
    pub batch_size_bytes: Option<i64>,
    pub batch_size_seconds: Option<i64>,
}

impl TryFrom<PluginConfigEntry> for DataSourceStdinPluginConfig {
    type Error = String;

    fn try_from(plugin_config: PluginConfigEntry) -> Result<Self, Self::Error> {
        plugin_config.decode_for_plugin("Stdin")
    }
}

pub struct DataSourceStdinPlugin {
    config: DataSourceStdinPluginConfig,
}

impl DataSourceStdinPlugin {
    pub fn with_runtime_config(config: DataSourceStdinPluginConfig) -> Self {
        Self { config }
    }

    fn dispatch_batch(
        &self,
        ctx: &dyn SourceSyncContext,
        buffer: Vec<u8>,
    ) -> Result<(), io::Error> {
        let bytes = buffer.len();
        let batch = IngestBatch {
            offset_key: OffsetKey {
                namespace: "stdin".to_string(),
                partition: Helpers::random_str(10),
            },
            data: buffer,
            bytes,
            offset_pos: None,
            source_uri: String::new(),
            namespace: None,
            cdc_rows: None,
        };
        submit_payload_batches_durable(ctx, vec![batch]).map(|_| ())
    }
}

#[async_trait]
impl DataSource for DataSourceStdinPlugin {
    async fn sync(&mut self, ctx: Arc<dyn SourceSyncContext>) -> Result<(), std::io::Error> {
        let (tx, rx) = mpsc::channel::<Vec<u8>>();

        let buffer_size = self.config.batch_size_bytes.unwrap_or(1) as usize;
        let buffer_timeout =
            Duration::from_secs(self.config.batch_size_seconds.unwrap_or(1).max(0) as u64);
        let format = InputFormat::from_option(self.config.format.as_deref())
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidInput, err))?;

        thread::spawn(move || {
            let stdin = io::stdin();
            if format.requires_whole_payload() {
                let mut buffer = Vec::new();
                if let Err(e) = stdin.lock().read_to_end(&mut buffer) {
                    error!("Error reading from stdin: {}", e);
                    return;
                }
                if !buffer.is_empty() {
                    if let Err(e) = tx.send(buffer) {
                        error!("Error sending to buffer channel: {}", e);
                    }
                }
                return;
            }
            let reader = BufReader::new(stdin.lock());
            let mut buffer = Vec::new();
            let mut last_flush = Instant::now();

            for line_result in reader.lines() {
                match line_result {
                    Ok(line) => {
                        buffer.extend(line.into_bytes());
                        buffer.push(b'\n');

                        if buffer.len() >= buffer_size || last_flush.elapsed() >= buffer_timeout {
                            if let Err(e) = tx.send(buffer.clone()) {
                                error!("Error sending to buffer channel: {}", e);
                                break;
                            }
                            buffer.clear();
                            last_flush = Instant::now();
                        }
                    }
                    Err(e) => {
                        error!("Error reading from stdin: {}", e);
                        break;
                    }
                }
            }

            if !buffer.is_empty() {
                if let Err(e) = tx.send(buffer) {
                    error!("Error sending to buffer channel: {}", e);
                }
            }
        });

        let poll = Duration::from_millis(500);

        if self.config.mode.is_stream() {
            while RUNNING.read().load(Ordering::SeqCst) {
                match rx.recv_timeout(poll) {
                    Ok(buffer) => {
                        self.dispatch_batch(ctx.as_ref(), buffer)?;
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        } else {
            loop {
                match rx.recv() {
                    Ok(buffer) => {
                        self.dispatch_batch(ctx.as_ref(), buffer)?;
                    }
                    Err(_) => break,
                }
            }
        }

        Ok(())
    }

    fn execution_contract(&self) -> SourceExecutionContract {
        if self.config.mode.is_stream() {
            SourceExecutionContract::stream(SourceOnceContract::HostIdleBounded)
        } else {
            SourceExecutionContract::finite()
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn stdin_stream_mode_is_sdk_path() {
        let impl_src = include_str!("stdin.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production source");
        assert!(impl_src.contains("skippr_runtime_sdk::serdes::stream_mode::StreamConsumerMode"));
        assert!(!impl_src.contains("crate::serdes::stream_mode::StreamConsumerMode"));
    }
}
