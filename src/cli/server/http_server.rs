use std::ops::Deref;
use std::sync::Arc;

use anyhow::Result;
use tokio::sync::oneshot::{self};

use super::http_1::start_http_1;
use super::http_2::start_http_2;
use super::server_config::ServerConfig;
use crate::cli::telemetry::init_opentelemetry;
use crate::core::Errata;
use crate::core::blueprint::{Blueprint, Http};
use crate::core::config::ConfigModule;

pub struct Server {
    config_module: ConfigModule,
    server_up_sender: Option<oneshot::Sender<()>>,
}

impl Server {
    #[must_use]
    pub fn new(config_module: ConfigModule) -> Self {
        Self { config_module, server_up_sender: None }
    }

    pub fn server_up_receiver(&mut self) -> oneshot::Receiver<()> {
        let (tx, rx) = oneshot::channel();

        self.server_up_sender = Some(tx);

        rx
    }

    /// Starts the server in the current Runtime
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    pub async fn start(self) -> Result<()> {
        let blueprint = Blueprint::try_from(&self.config_module).map_err(Errata::from)?;
        let endpoints = self.config_module.extensions().endpoint_set.clone();
        let s3_configs = self.config_module.extensions().s3_configs.clone();
        let server_config =
            Arc::new(ServerConfig::new(blueprint.clone(), endpoints, &s3_configs).await?);

        let telemetry =
            init_opentelemetry(blueprint.telemetry.clone(), &server_config.app_ctx.runtime).await?;

        let server_up_sender = self.server_up_sender;
        let server = async move {
            match blueprint.server.http.clone() {
                Http::HTTP2 { cert, key } => {
                    start_http_2(server_config, cert, key, server_up_sender).await
                }
                Http::HTTP1 => start_http_1(server_config, server_up_sender).await,
            }
        };

        // without an exporter there is nothing to flush, so termination
        // signals keep their default behavior
        let Some(telemetry) = telemetry else {
            return server.await;
        };

        // handlers are installed before the server is polled, so that a signal
        // received right after start up is not lost
        let signal = shutdown_signal()?;
        let result = tokio::select! {
            result = server => result,
            () = signal => Ok(()),
        };
        telemetry.shutdown().await;

        result
    }

    /// Starts the server in its own multithreaded Runtime
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    pub async fn fork_start(self) -> Result<()> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(self.config_module.deref().server.get_workers())
            .enable_all()
            .build()?;

        let result = runtime
            .spawn(async { Box::pin(self.start()).await })
            .await?;
        runtime.shutdown_background();

        result
    }
}

/// Resolves on SIGTERM or SIGINT. The handlers are installed on call.
#[cfg(unix)]
fn shutdown_signal() -> std::io::Result<impl Future<Output = ()>> {
    use tokio::signal::unix::{SignalKind, signal};

    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;

    Ok(async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
    })
}

/// Resolves on Ctrl+C. The handler is installed on call.
#[cfg(windows)]
fn shutdown_signal() -> std::io::Result<impl Future<Output = ()>> {
    let mut interrupt = tokio::signal::windows::ctrl_c()?;

    Ok(async move {
        interrupt.recv().await;
    })
}
