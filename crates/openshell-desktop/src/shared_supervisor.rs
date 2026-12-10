// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! In-process multi-tenant shared supervisor host for `openshelld`.
//!
//! Runs a single [`SharedHost`] inside `openshelld` bound to a gateway-owned
//! Unix domain socket (`$XDG_STATE_HOME/openshell/supervisor/sock/runtime.sock`).
//! Desktop drivers bind-mount only that socket into `network_mode=none`
//! sandboxes, so sandboxes speak only the generation-pinned Sandbox Protocol
//! and never connect directly to the gateway.

use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use openshell_core::{Error, Result};
use openshell_supervisor::shared_host::{
    GatewayLink, PoolIdentity, RuntimeListen, SharedHost, SharedHostConfig, attach_to_gateway,
};
use openshell_supervisor_control::{
    DEFAULT_MAX_INSTANCES_PER_MEMBER, DEFAULT_MAX_MEMBERS_PER_GATEWAY, INSTANCE_REMOVAL_GRACE,
    PoolLimits, SharedSupervision, SupervisorCredential, deliver_credentials,
};
use tokio::sync::watch;
use tracing::{info, warn};

const ATTACH_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const TOKEN_WRITE_RETRY: Duration = Duration::from_secs(2);
const LOCAL_POOL_MEMBER_ID: &str = "openshelld-local";

/// Running in-process multi-tenant shared supervisor host.
pub struct DesktopSharedSupervisor {
    socket_path: PathBuf,
    _stop: watch::Sender<bool>,
    _host: Arc<SharedHost>,
}

impl DesktopSharedSupervisor {
    /// Start the in-process [`SharedHost`] bound to a Unix domain socket and
    /// attach it to the local gateway's `SupervisorHost` service.
    pub fn start(supervision: &SharedSupervision, gateway_endpoint: String) -> Result<Self> {
        let base_dir = supervisor_state_root();
        let sock_dir = base_dir.join("sock");
        let private_dir = base_dir.join("private");
        let instance_root = private_dir.join("instances");
        let token_file = private_dir.join("token");
        let socket_path = sock_dir.join("runtime.sock");

        ensure_dir_mode(&base_dir, 0o711)?;
        ensure_dir_mode(&sock_dir, 0o711)?;
        ensure_dir_mode(&private_dir, 0o700)?;
        ensure_dir_mode(&instance_root, 0o700)?;

        let limits = PoolLimits::new(
            DEFAULT_MAX_INSTANCES_PER_MEMBER,
            DEFAULT_MAX_MEMBERS_PER_GATEWAY,
        )
        .map_err(|error| Error::config(format!("shared supervisor pool limits: {error}")))?;
        let pool = PoolIdentity {
            member_id: LOCAL_POOL_MEMBER_ID.to_string(),
            // Pool membership requires a syntactically valid socket address,
            // while local desktop runtimes dial `runtime.sock` directly.
            runtime_address: SocketAddr::from(([127, 0, 0, 1], 1)),
        };

        let host = SharedHost::start(SharedHostConfig {
            gateway_endpoint: gateway_endpoint.clone(),
            instance_root,
            runtime_listen: RuntimeListen::Unix(socket_path.clone()),
            removal_grace: INSTANCE_REMOVAL_GRACE,
            attach_request_timeout: ATTACH_REQUEST_TIMEOUT,
            pool,
            limits,
            policy_dns_ipv6_egress: openshell_supervisor_network::run::PolicyDnsIpv6Egress::Auto,
            nat64_prefixes: Vec::new(),
        })
        .map_err(|error| {
            Error::execution(format!("start in-process shared supervisor: {error}"))
        })?;

        let (stop, stopped) = watch::channel(false);

        let token_path = token_file.clone();
        let token_rx = supervision.credentials();
        let token_shutdown = stopped.clone();
        tokio::spawn(deliver_credentials(
            token_rx,
            token_shutdown,
            TOKEN_WRITE_RETRY,
            move |credential: SupervisorCredential| {
                let token_path = token_path.clone();
                async move {
                    if let Err(error) =
                        write_token_file(&token_path, credential.token.expose_secret().as_bytes())
                    {
                        warn!(
                            path = %token_path.display(),
                            %error,
                            "failed to write in-process shared supervisor token"
                        );
                        return Err(error);
                    }
                    Ok(())
                }
            },
        ));

        let link = GatewayLink {
            endpoint: gateway_endpoint,
            token_file,
            limits,
            identity_token_file: None,
        };
        let attach_host = host.clone();
        let mut attach_stopped = stopped;
        tokio::spawn(async move {
            attach_to_gateway(attach_host, link, async move {
                let _ = attach_stopped.wait_for(|stop| *stop).await;
            })
            .await;
        });

        info!(
            socket = %socket_path.display(),
            "In-process multi-tenant shared supervisor ready"
        );

        Ok(Self {
            socket_path,
            _stop: stop,
            _host: host,
        })
    }

    /// Host path of the Unix domain socket owned by this shared supervisor.
    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }
}

/// Returns a short, user-owned runtime directory for the shared supervisor's
/// Unix domain sockets (`runtime.sock` and per-instance `ssh.sock`).
///
/// Using `XDG_RUNTIME_DIR` keeps socket paths well below the 108-byte Linux
/// `sockaddr_un.sun_path` limit even when `HOME` or `XDG_STATE_HOME` is long.
fn supervisor_state_root() -> PathBuf {
    if let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(runtime_dir).join("openshell-sup");
    }
    std::env::temp_dir().join("openshell-sup")
}

fn ensure_dir_mode(path: &Path, mode: u32) -> Result<()> {
    std::fs::create_dir_all(path)
        .map_err(|error| Error::execution(format!("create {}: {error}", path.display())))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .map_err(|error| Error::execution(format!("chmod {}: {error}", path.display())))?;
    Ok(())
}

fn write_token_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}
