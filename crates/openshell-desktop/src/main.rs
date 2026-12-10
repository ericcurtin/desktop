// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! `openshelld` — all-in-one `OpenShell` desktop daemon.
//!
//! Invoking `openshelld` starts the gateway with the compiled desktop compute
//! drivers (`podman`, `docker`, `vm`) linked in-process and auto-bootstraps
//! local mTLS + JWT PKI on a fresh machine.
//!
//! Multicall entrypoints handled before gateway startup:
//! - `argv[0]` basename `openshell-supervisor` or `openshelld supervisor ...`:
//!   runs the bundled supervisor.
//! - `--internal-run-vm` / `--internal-prepare-image`:
//!   runs the VM driver's internal launcher / image-preparation workers.

#[cfg(feature = "supervisor")]
use std::path::Path;

use miette::{IntoDiagnostic, Result};

fn main() -> Result<()> {
    let raw_args: Vec<String> = std::env::args().collect();

    #[cfg(feature = "supervisor")]
    if is_supervisor_argv0(raw_args.first().map(String::as_str)) {
        let code = openshell_desktop::supervisor::run(&raw_args)?;
        std::process::exit(code);
    }

    #[cfg(feature = "supervisor")]
    if raw_args.get(1).map(String::as_str) == Some(openshell_desktop::SUPERVISOR_SUBCOMMAND) {
        let code = openshell_desktop::supervisor::run(&raw_args[1..])?;
        std::process::exit(code);
    }

    #[cfg(feature = "driver-vm")]
    if openshell_driver_vm::internal_worker::is_run_vm_invocation(&raw_args) {
        // Run before creating any Tokio threads so libkrun's `fork(2)` stays
        // strictly single-threaded.
        openshell_driver_vm::internal_worker::run_vm_from_args(&raw_args)
            .map_err(|error| miette::miette!("{error}"))?;
        return Ok(());
    }

    #[cfg(feature = "driver-vm")]
    if openshell_driver_vm::internal_worker::is_prepare_image_invocation(&raw_args) {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .into_diagnostic()?;
        return runtime.block_on(async move {
            openshell_driver_vm::internal_worker::run_prepare_image_from_args(&raw_args)
                .await
                .map_err(|error| miette::miette!("{error}"))
        });
    }

    openshell_desktop::bootstrap::ensure_local_pki_if_needed(&raw_args)?;
    ensure_local_tls_ca_env();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .into_diagnostic()?;
    runtime.block_on(openshell_server::cli::run_cli_with_compute_drivers(
        openshell_desktop::install_desktop_compute_drivers(),
    ))
}

#[cfg(feature = "supervisor")]
fn is_supervisor_argv0(argv0: Option<&str>) -> bool {
    let Some(argv0) = argv0 else {
        return false;
    };
    Path::new(argv0)
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        == Some("openshell-supervisor")
}

/// Expose the local gateway CA to the in-process shared supervisor before the
/// Tokio runtime spawns any threads.
#[allow(unsafe_code)]
fn ensure_local_tls_ca_env() {
    if std::env::var_os(openshell_core::sandbox_env::TLS_CA).is_some() {
        return;
    }
    if let Some(ca_path) = openshell_desktop::bootstrap::local_tls_ca_path()
        && ca_path.is_file()
    {
        // SAFETY: called in `main()` before starting the Tokio runtime or any
        // background threads.
        unsafe {
            std::env::set_var(openshell_core::sandbox_env::TLS_CA, &ca_path);
        }
    }
}
