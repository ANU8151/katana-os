use clap::Subcommand;

use crate::client::KatanaClient;
use crate::error::{KatanaError, Result};
use crate::output::OutputFormat;

#[derive(Subcommand)]
pub enum LogsCmd {
    /// Stream node logs
    Node {
        /// Follow (stream) logs
        #[arg(long, short)]
        follow: bool,

        /// Filter by severity
        #[arg(long, value_parser = ["error", "warn", "info", "debug"])]
        severity: Option<String>,

        /// Number of recent lines to show
        #[arg(long, default_value = "100")]
        tail: i32,
    },

    /// Stream tenant-specific logs
    Tenant {
        /// Tenant name
        name: String,

        /// Follow (stream) logs
        #[arg(long, short)]
        follow: bool,

        /// Number of recent lines to show
        #[arg(long, default_value = "100")]
        tail: i32,
    },
}

pub async fn handle(cmd: LogsCmd, client: &mut KatanaClient, _fmt: OutputFormat) -> Result<()> {
    match cmd {
        LogsCmd::Node {
            follow,
            severity,
            tail,
        } => {
            let severity_level = match severity.as_deref() {
                Some("error") => Some(4),
                Some("warn") => Some(3),
                Some("info") => Some(2),
                Some("debug") => Some(1),
                _ => None,
            };

            let mut stream = client
                .machine
                .logs(katana_proto::machine::LogsRequest {
                    service: String::new(), // all services
                    follow,
                    tail,
                })
                .await
                .map_err(KatanaError::from)?
                .into_inner();

            let ctrl_c = tokio::signal::ctrl_c();
            tokio::pin!(ctrl_c);

            loop {
                tokio::select! {
                    msg = stream.message() => {
                        match msg {
                            Ok(Some(event)) => {
                                // Client-side severity filter.
                                if let Some(min_level) = severity_level {
                                    if event.level < min_level {
                                        continue;
                                    }
                                }

                                let level_str = match event.level {
                                    4 => "ERROR",
                                    3 => "WARN",
                                    2 => "INFO",
                                    1 => "DEBUG",
                                    _ => "TRACE",
                                };

                                println!(
                                    "{}  {}  {}  {}",
                                    event.timestamp_ns, event.service, level_str, event.message
                                );
                            }
                            Ok(None) => break,
                            Err(e) => {
                                eprintln!("Stream error: {e}");
                                break;
                            }
                        }
                    }
                    _ = &mut ctrl_c => {
                        break;
                    }
                }
            }
        }

        LogsCmd::Tenant { name, follow, tail } => {
            let mut stream = client
                .machine
                .logs(katana_proto::machine::LogsRequest {
                    service: format!("tenant:{name}"),
                    follow,
                    tail,
                })
                .await
                .map_err(KatanaError::from)?
                .into_inner();

            let ctrl_c = tokio::signal::ctrl_c();
            tokio::pin!(ctrl_c);

            loop {
                tokio::select! {
                    msg = stream.message() => {
                        match msg {
                            Ok(Some(event)) => {
                                let level_str = match event.level {
                                    4 => "ERROR",
                                    3 => "WARN",
                                    2 => "INFO",
                                    1 => "DEBUG",
                                    _ => "TRACE",
                                };
                                println!(
                                    "{}  {}  {}  {}",
                                    event.timestamp_ns, event.service, level_str, event.message
                                );
                            }
                            Ok(None) => break,
                            Err(e) => {
                                eprintln!("Stream error: {e}");
                                break;
                            }
                        }
                    }
                    _ = &mut ctrl_c => {
                        break;
                    }
                }
            }
        }
    }

    Ok(())
}
