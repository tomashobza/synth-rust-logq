//! logq HTTP server: NDJSON / logfmt / access-log ingest and a query API over a
//! [`logq_store::Store`].
//!
//! | method | path              | purpose                                   |
//! |--------|-------------------|-------------------------------------------|
//! | GET    | `/health`         | liveness                                  |
//! | POST   | `/api/v1/ingest`  | newline-delimited records, `?format=`     |
//! | GET/POST | `/api/v1/query` | run a query (`q`/`query`, `start`, `end`, `limit`) |
//! | GET    | `/api/v1/stats`   | store summary                             |
//! | GET    | `/api/v1/fields`  | field index                               |
//! | POST   | `/api/v1/compact` | seal and merge small segments             |

pub mod api;
pub mod engine;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use axum_server::Handle;
use axum_server::tls_rustls::RustlsConfig;
use logq_core::Timestamp;
use logq_store::StoreOptions;
use tokio::task::JoinHandle;

pub use engine::Engine;

#[derive(Debug, Clone)]
pub struct TlsConfig {
    pub cert: PathBuf,
    pub key: PathBuf,
}

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub listen: SocketAddr,
    pub data_dir: PathBuf,
    pub tls: Option<TlsConfig>,
    pub store: StoreOptions,
    pub max_body_bytes: usize,
    pub max_rows: usize,
    /// How often background maintenance (compaction, retention) runs.
    pub maintenance_interval: Duration,
    /// Delete segments whose newest record is older than this.
    pub retention: Option<Duration>,
    /// How long in-flight requests get to finish on shutdown.
    pub shutdown_grace: Duration,
}

impl ServerConfig {
    pub fn new(listen: SocketAddr, data_dir: impl Into<PathBuf>) -> Self {
        Self {
            listen,
            data_dir: data_dir.into(),
            tls: None,
            store: StoreOptions::default(),
            max_body_bytes: 16 << 20,
            max_rows: 10_000,
            maintenance_interval: Duration::from_secs(300),
            retention: None,
            shutdown_grace: Duration::from_secs(10),
        }
    }
}

/// Installs ring as the process-wide rustls provider (idempotent).
pub fn install_crypto_provider() {
    // note: Err only means a provider is already installed, which is fine
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// A server running on the current tokio runtime.
#[derive(Debug)]
pub struct RunningServer {
    pub addr: SocketAddr,
    pub engine: Arc<Engine>,
    handle: Handle<SocketAddr>,
    serve: JoinHandle<std::io::Result<()>>,
    maintenance: JoinHandle<()>,
    grace: Duration,
}

impl RunningServer {
    /// Stops accepting connections, waits for in-flight requests (up to the grace
    /// period), then flushes and seals the store.
    pub async fn shutdown(self) -> anyhow::Result<()> {
        tracing::info!("shutting down");
        self.handle.graceful_shutdown(Some(self.grace));
        self.maintenance.abort();
        self.serve.await.context("server task panicked")??;
        let engine = self.engine.clone();
        tokio::task::spawn_blocking(move || engine.close())
            .await
            .context("close task panicked")??;
        tracing::info!("store closed");
        Ok(())
    }
}

/// Opens the store, binds the listener and starts serving in the background.
pub async fn spawn(config: ServerConfig) -> anyhow::Result<RunningServer> {
    let dir = config.data_dir.clone();
    let store_opts = config.store;
    let engine = tokio::task::spawn_blocking(move || Engine::open(&dir, store_opts))
        .await?
        .with_context(|| format!("opening data dir {}", config.data_dir.display()))?;
    let engine = Arc::new(engine);
    let state = api::AppState {
        engine: engine.clone(),
        max_rows: config.max_rows,
    };
    let app = api::router(state, config.max_body_bytes);
    let handle: Handle<SocketAddr> = Handle::new();

    let serve = match &config.tls {
        None => {
            let server = axum_server::bind(config.listen).handle(handle.clone());
            tokio::spawn(server.serve(app.into_make_service()))
        }
        Some(tls) => {
            install_crypto_provider();
            let rustls = RustlsConfig::from_pem_file(&tls.cert, &tls.key)
                .await
                .with_context(|| {
                    format!(
                        "loading TLS cert {} / key {}",
                        tls.cert.display(),
                        tls.key.display()
                    )
                })?;
            let server = axum_server::bind_rustls(config.listen, rustls).handle(handle.clone());
            tokio::spawn(server.serve(app.into_make_service()))
        }
    };
    let Some(addr) = handle.listening().await else {
        let err = serve.await.context("server task panicked")?.err();
        anyhow::bail!("failed to bind {}: {err:?}", config.listen);
    };
    tracing::info!(%addr, tls = config.tls.is_some(), "listening");

    let maintenance = tokio::spawn(maintenance_loop(
        engine.clone(),
        config.maintenance_interval,
        config.retention,
    ));
    Ok(RunningServer {
        addr,
        engine,
        handle,
        serve,
        maintenance,
        grace: config.shutdown_grace,
    })
}

async fn maintenance_loop(engine: Arc<Engine>, every: Duration, retention: Option<Duration>) {
    let mut tick = tokio::time::interval(every);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tick.tick().await;
    loop {
        tick.tick().await;
        let engine = engine.clone();
        let res = tokio::task::spawn_blocking(move || -> Result<(), logq_store::StoreError> {
            let report = engine.compact()?;
            if !report.merged.is_empty() {
                tracing::info!(merged = ?report.merged, "background compaction");
            }
            if let Some(keep) = retention {
                let cutoff = Timestamp::now()
                    .saturating_add_nanos(-(keep.as_nanos().min(i64::MAX as u128) as i64));
                let removed = engine.drop_before(cutoff)?;
                if removed > 0 {
                    tracing::info!(removed, "retention removed records");
                }
            }
            Ok(())
        })
        .await;
        match res {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::error!(error = %e, "maintenance failed"),
            Err(e) => tracing::error!(error = %e, "maintenance task panicked"),
        }
    }
}

/// Resolves on Ctrl-C or, on Unix, SIGTERM.
pub async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            tracing::error!(error = %e, "failed to listen for ctrl-c");
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(e) => {
                tracing::error!(error = %e, "failed to listen for SIGTERM");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {}
        _ = term => {}
    }
}

/// Serves until a shutdown signal, then shuts down gracefully.
pub async fn run(config: ServerConfig) -> anyhow::Result<()> {
    let server = spawn(config).await?;
    shutdown_signal().await;
    server.shutdown().await
}
