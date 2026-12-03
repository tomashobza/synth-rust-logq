use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use clap::Parser;
use logq_server::{ServerConfig, TlsConfig};
use tracing_subscriber::EnvFilter;

fn parse_duration(s: &str) -> Result<Duration, String> {
    let nanos = logq_core::time::parse_duration(s).map_err(|e| e.to_string())?;
    Ok(Duration::from_nanos(nanos as u64))
}

/// logq HTTP ingest and query server.
#[derive(Debug, Parser)]
#[command(version, about)]
struct Args {
    /// Address to listen on.
    #[arg(long, env = "LOGQ_LISTEN", default_value = "127.0.0.1:8800")]
    listen: SocketAddr,
    /// Directory holding the segment files.
    #[arg(long, env = "LOGQ_DATA_DIR", default_value = "logq-data")]
    data_dir: PathBuf,
    /// PEM certificate chain; enables HTTPS together with --tls-key.
    #[arg(long, env = "LOGQ_TLS_CERT", requires = "tls_key")]
    tls_cert: Option<PathBuf>,
    /// PEM private key.
    #[arg(long, env = "LOGQ_TLS_KEY", requires = "tls_cert")]
    tls_key: Option<PathBuf>,
    /// Maximum ingest request body in bytes.
    #[arg(long, env = "LOGQ_MAX_BODY", default_value_t = 16 << 20)]
    max_body_bytes: usize,
    /// Maximum rows a query returns.
    #[arg(long, env = "LOGQ_MAX_ROWS", default_value_t = 10_000)]
    max_rows: usize,
    /// Interval for background compaction and retention.
    #[arg(long, env = "LOGQ_MAINTENANCE_INTERVAL", default_value = "5m", value_parser = parse_duration)]
    maintenance_interval: Duration,
    /// Drop data older than this (e.g. 7d). Keeps everything when unset.
    #[arg(long, env = "LOGQ_RETENTION", value_parser = parse_duration)]
    retention: Option<Duration>,
    /// Skip fsync after each block (faster, loses the most recent blocks on power loss).
    #[arg(long, env = "LOGQ_NO_FSYNC")]
    no_fsync: bool,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_env("LOGQ_LOG").unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();
    let args = Args::parse();
    let mut config = ServerConfig::new(args.listen, args.data_dir);
    config.tls = args
        .tls_cert
        .zip(args.tls_key)
        .map(|(cert, key)| TlsConfig { cert, key });
    config.max_body_bytes = args.max_body_bytes;
    config.max_rows = args.max_rows;
    config.maintenance_interval = args.maintenance_interval;
    config.retention = args.retention;
    config.store.fsync = !args.no_fsync;
    logq_server::run(config).await
}
