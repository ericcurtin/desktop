// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::path::PathBuf;
use std::sync::Arc;

use clap::{Parser, Subcommand};
use miette::{IntoDiagnostic, Result, miette};
use openshell_core::VERSION;
use openshell_core::proto::compute::v1::compute_driver_server::ComputeDriverServer;
use openshell_driver_sbx::sbx::SbxCli;
use openshell_driver_sbx::{ComputeDriverService, SbxConfig, SbxDriver};
use tracing::{info, warn};

#[derive(Debug, Parser)]
#[command(name = "openshell-driver-sbx", version = VERSION)]
struct Args {
    /// Gateway config file (its `[openshell.drivers.sbx]` table is used) or a
    /// file holding just the driver table.
    #[arg(long, env = "OPENSHELL_SBX_DRIVER_CONFIG", global = true)]
    config: Option<PathBuf>,

    /// Unix socket to serve on. Defaults to `socket_path` of the table.
    #[arg(long, env = "OPENSHELL_COMPUTE_DRIVER_SOCKET", global = true)]
    bind_socket: Option<PathBuf>,

    #[arg(
        long,
        env = "OPENSHELL_LOG_LEVEL",
        default_value = "info",
        global = true
    )]
    log_level: String,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Serve the compute driver (the default).
    Serve,
    /// Check the configuration and that sbx and the binaries it names are usable.
    Preflight,
}

fn load_config(args: &Args) -> Result<SbxConfig> {
    let config = args.config.as_ref().map_or_else(
        || SbxConfig::from_table(""),
        |path| SbxConfig::from_file(path),
    );
    config.map_err(|error| miette!("{error}"))
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_new(&args.log_level)
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_ansi(openshell_core::color::stderr_ansi())
        .with_writer(std::io::stderr)
        .init();
    let config = load_config(&args)?;
    let sbx = Arc::new(SbxCli::new(
        config.sbx_path.clone(),
        config.command_timeout(),
    ));
    let driver = SbxDriver::new(config.clone(), sbx, &args.log_level);
    match args.command.unwrap_or(Command::Serve) {
        Command::Preflight => preflight(&driver, &config).await,
        Command::Serve => {
            let socket = args
                .bind_socket
                .or_else(|| config.socket_path.clone())
                .ok_or_else(|| {
                    miette!("set socket_path in the driver table or pass --bind-socket")
                })?;
            serve(driver, &config, &socket).await
        }
    }
}

async fn preflight(driver: &SbxDriver, config: &SbxConfig) -> Result<()> {
    driver
        .check_backend()
        .await
        .map_err(|error| miette!("{error}"))?;
    config.check_ready().map_err(|error| miette!("{error}"))?;
    println!("ok");
    Ok(())
}

async fn serve(driver: SbxDriver, config: &SbxConfig, socket: &std::path::Path) -> Result<()> {
    config.check_ready().map_err(|error| miette!("{error}"))?;
    driver
        .check_backend()
        .await
        .map_err(|error| miette!("sbx is not usable: {error}"))?;
    driver
        .reconcile()
        .await
        .map_err(|error| miette!("{error}"))?;
    let monitor = driver.spawn_monitor();

    let listener = openshell_core::external_driver_socket::bind_private(socket)
        .map_err(|error| miette!("{error}"))?;
    let _cleanup = openshell_core::external_driver_socket::SocketCleanup::new(socket.to_path_buf());
    info!(socket = %socket.display(), "Starting sbx compute driver");
    let service = ComputeDriverService::new(driver.clone());
    let server = tonic::transport::Server::builder()
        .add_service(ComputeDriverServer::new(service))
        .serve_with_incoming(
            openshell_core::external_driver_socket::SameUidUnixIncoming::new(listener),
        );
    // The gateway holds a watch stream open, so a graceful drain would never
    // finish: stop serving as soon as the signal arrives.
    let result = tokio::select! {
        result = server => result.into_diagnostic(),
        () = shutdown_signal() => Ok(()),
    };
    monitor.abort();
    // The supervisors die with this process, so leave no sandbox running
    // unsupervised.
    warn!("sbx driver shutting down: stopping supervised sandboxes");
    driver.shutdown().await;
    result
}

async fn shutdown_signal() {
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        () = terminate => {}
    }
    info!("Received shutdown signal");
}
