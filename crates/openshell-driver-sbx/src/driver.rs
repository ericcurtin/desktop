// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The compute driver: sandbox lifecycle on top of sbx.
//!
//! Bringing a sandbox up is a fixed sequence, all of it before the gateway
//! sees the sandbox as Ready: create and start the microVM, publish the
//! runtime port, install the runtime, stage its bootstrap material, start it,
//! and start the host supervisor that dials it. The gateway promotes the
//! sandbox once the supervisor's session connects. Any failure removes what
//! this attempt created and reports the reason.

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use openshell_core::proto::compute::v1::{
    CpuResourceCapabilities, CreateSandboxResponse, DriverCondition as Condition,
    DriverPlatformEvent as PlatformEvent, DriverSandbox, DriverSandboxStatus as Status_,
    GetCapabilitiesResponse, GpuResourceCapabilities, MemoryResourceCapabilities,
    ResolvedWorkloadIdentity, ResourceCapabilities, StartSandboxRequest,
    WatchSandboxesDeletedEvent, WatchSandboxesEvent, WatchSandboxesPlatformEvent,
    WatchSandboxesSandboxEvent, watch_sandboxes_event,
};
use openshell_sandbox_backend::boundary_protocol::{
    GatewayVerificationKey, SandboxTlsClientConfig, generate_sandbox_tls_material,
};
use tokio::sync::{Mutex, Semaphore, broadcast};
use tokio::task::JoinHandle;
use tonic::Status;
use tracing::{info, warn};

use crate::boundary::{
    GUEST_PORT, SbxBoundarySpec, bootstrap_file_name, certificate_file_name, key_file_name,
};
use crate::config::SbxConfig;
use crate::guest::{Guest, StagedFiles};
use crate::names::{owned_id, sbx_name};
use crate::request::{CreatePlan, WORKLOAD_GID, WORKLOAD_UID, merged_environment, plan};
use crate::sbx::{CreateOptions, Sbx, SbxError, SbxState, host_port_for};
use crate::supervisor::{
    SandboxPaths, SupervisorProcess, SupervisorSettings, read_tail, spawn, write_secret_files,
};

const DRIVER_NAME: &str = "openshell-driver-sbx";
const EXTENSION_NAME: &str = "openshell/sbx";
const WATCH_BUFFER: usize = 256;
const SUPERVISOR_LOG_TAIL_BYTES: u64 = 4 * 1024;
const PORT_ATTEMPTS: u32 = 40;
const PORT_RETRY: Duration = Duration::from_millis(250);

/// Everything the driver knows about one sandbox.
struct Record {
    /// What the gateway observes.
    snapshot: DriverSandbox,
    /// The request the sandbox was created from; absent for one adopted after
    /// a driver restart, until the gateway sends its copy with a start.
    request: Option<DriverSandbox>,
    sbx_name: String,
    paths: SandboxPaths,
    generation: Option<String>,
    process: Option<SupervisorProcess>,
    task: Option<JoinHandle<()>>,
    deleting: bool,
}

struct Inner {
    config: SbxConfig,
    sbx: Arc<dyn Sbx>,
    log_level: String,
    registry: Mutex<HashMap<String, Record>>,
    events: broadcast::Sender<WatchSandboxesEvent>,
    starts: Semaphore,
}

#[derive(Clone)]
pub struct SbxDriver {
    inner: Arc<Inner>,
}

/// What a finished launch hands back.
struct Launched {
    process: SupervisorProcess,
    generation: String,
    identity: ResolvedWorkloadIdentity,
    host_port: u16,
}

impl SbxDriver {
    pub fn new(config: SbxConfig, sbx: Arc<dyn Sbx>, log_level: &str) -> Self {
        let (events, _) = broadcast::channel(WATCH_BUFFER);
        let starts = Semaphore::new(config.max_concurrent_starts);
        Self {
            inner: Arc::new(Inner {
                config,
                sbx,
                log_level: log_level.to_string(),
                registry: Mutex::new(HashMap::new()),
                events,
                starts,
            }),
        }
    }

    pub fn config(&self) -> &SbxConfig {
        &self.inner.config
    }

    pub fn paths_of(&self, sandbox_id: &str) -> SandboxPaths {
        SandboxPaths::new(&self.inner.config.state_dir, sandbox_id)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<WatchSandboxesEvent> {
        self.inner.events.subscribe()
    }

    /// Check that sbx answers.
    pub async fn check_backend(&self) -> Result<(), SbxError> {
        self.inner.sbx.list().await.map(drop)
    }

    pub fn capabilities(&self) -> GetCapabilitiesResponse {
        let mut extension = openshell_core::extension_protocol::extension_metadata(
            openshell_core::extension_protocol::ExtensionFamily::Compute,
            EXTENSION_NAME,
            openshell_core::VERSION,
            [],
        );
        extension
            .required_capabilities
            .push(openshell_core::extension_protocol::COMPUTE_LAUNCH_AUTHENTICATION.to_string());
        GetCapabilitiesResponse {
            resource_admission_policy: self.inner.config.admission().acknowledgement(),
            driver_name: DRIVER_NAME.to_string(),
            driver_version: openshell_core::VERSION.to_string(),
            default_image: self.inner.config.default_image().to_string(),
            gateway_manages_lifecycle: true,
            supports_sandbox_authentication: false,
            // The gateway waits for the supervisor session: when it connects,
            // the runtime has been attached, confirmed and started.
            driver_reports_runtime_readiness: false,
            resource_capabilities: Some(ResourceCapabilities {
                cpu: Some(CpuResourceCapabilities {
                    limit_supported: true,
                }),
                memory: Some(MemoryResourceCapabilities {
                    limit_supported: true,
                }),
                gpu: Some(GpuResourceCapabilities {
                    default_selection_supported: false,
                    count_selection_supported: false,
                }),
            }),
            rootfs_tar_staging_dir: String::new(),
            rootfs_tar_max_bytes: 0,
            extension: Some(extension),
        }
    }

    /// Check a request without provisioning anything.
    pub fn validate_sandbox(&self, sandbox: &DriverSandbox) -> Result<CreatePlan, Status> {
        plan(&self.inner.config, sandbox)
    }

    fn binaries(&self) -> Result<(PathBuf, PathBuf), Status> {
        let config = &self.inner.config;
        let supervisor = config.supervisor_path.clone().ok_or_else(|| {
            Status::failed_precondition("supervisor_path is not configured for the sbx driver")
        })?;
        let metadata = std::fs::metadata(&supervisor).map_err(|error| {
            Status::failed_precondition(format!(
                "supervisor binary {}: {error}",
                supervisor.display()
            ))
        })?;
        if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
            return Err(Status::failed_precondition(format!(
                "supervisor binary {} is not an executable file",
                supervisor.display()
            )));
        }
        let runtime = config.sandbox_runtime_path.clone().ok_or_else(|| {
            Status::failed_precondition("sandbox_runtime_path is not configured for the sbx driver")
        })?;
        if !runtime.is_file() {
            return Err(Status::failed_precondition(format!(
                "sandbox runtime {} is not a file",
                runtime.display()
            )));
        }
        Ok((supervisor, runtime))
    }

    // Lifecycle.

    pub async fn create_sandbox(
        &self,
        sandbox: &DriverSandbox,
    ) -> Result<CreateSandboxResponse, Status> {
        let create_plan = self.validate_sandbox(sandbox)?;
        let auth = decode_launch_authentication(
            sandbox
                .spec
                .as_ref()
                .map_or(&[], |spec| spec.launch_authentication.as_slice()),
        )?;
        self.binaries()?;
        info!(
            sandbox_id = %sandbox.id,
            sbx_name = %create_plan.sbx_name,
            "sbx driver: create requested"
        );
        let paths = self.paths_of(&sandbox.id);
        let snapshot = {
            let mut registry = self.inner.registry.lock().await;
            if registry.contains_key(&sandbox.id) {
                return Err(Status::already_exists("sandbox already exists"));
            }
            let snapshot = snapshot_of(sandbox, starting("microVM is being created"), false);
            registry.insert(
                sandbox.id.clone(),
                Record {
                    snapshot: snapshot.clone(),
                    request: Some(sandbox.clone()),
                    sbx_name: create_plan.sbx_name.clone(),
                    paths: paths.clone(),
                    generation: None,
                    process: None,
                    task: None,
                    deleting: false,
                },
            );
            snapshot
        };
        if let Err(error) = paths.create() {
            self.inner.registry.lock().await.remove(&sandbox.id);
            return Err(error);
        }
        self.publish_snapshot(snapshot);
        self.spawn_launch(create_plan, sandbox.clone(), auth, true)
            .await;
        Ok(CreateSandboxResponse::default())
    }

    async fn spawn_launch(
        &self,
        create_plan: CreatePlan,
        sandbox: DriverSandbox,
        auth: openshell_core::jwt::SandboxLaunchAuthentication,
        fresh: bool,
    ) {
        let id = sandbox.id.clone();
        let driver = self.clone();
        let task = tokio::spawn(async move {
            driver.run_launch(create_plan, sandbox, auth, fresh).await;
        });
        let mut registry = self.inner.registry.lock().await;
        match registry.get_mut(&id) {
            Some(record) if !record.deleting => record.task = Some(task),
            _ => task.abort(),
        }
    }

    async fn run_launch(
        &self,
        create_plan: CreatePlan,
        sandbox: DriverSandbox,
        auth: openshell_core::jwt::SandboxLaunchAuthentication,
        fresh: bool,
    ) {
        let mut created = false;
        let result = self
            .launch(&create_plan, &sandbox, &auth, fresh, &mut created)
            .await;
        match result {
            Ok(launched) => self.finish_launch(&sandbox, launched).await,
            Err(error) => {
                self.fail_launch(&create_plan, &sandbox, &error, fresh, created)
                    .await;
            }
        }
    }

    async fn launch(
        &self,
        create_plan: &CreatePlan,
        sandbox: &DriverSandbox,
        auth: &openshell_core::jwt::SandboxLaunchAuthentication,
        fresh: bool,
        created: &mut bool,
    ) -> Result<Launched, Status> {
        let name = create_plan.sbx_name.as_str();
        let (supervisor_binary, runtime_binary) = self.binaries()?;
        // Bringing a microVM up is the heavy step; limit how many run at once.
        let _permit = self
            .inner
            .starts
            .acquire()
            .await
            .map_err(|_| Status::cancelled("the driver is shutting down"))?;
        let started = Instant::now();
        let sbx = &*self.inner.sbx;

        if fresh {
            sbx.create(&CreateOptions {
                name: name.to_string(),
                kit: create_plan.kit.clone(),
                template: create_plan.template.clone(),
                cpus: create_plan.cpus,
                memory_mib: create_plan.memory_mib,
            })
            .await?;
            *created = true;
            self.publish_event(&sandbox.id, "Normal", "Created", "Created the sbx microVM");
        }
        // A sandbox without an attached session stops after a short while;
        // a detached run keeps it up.
        sbx.start(name).await?;
        let inspect = sbx.inspect(name).await?;
        if inspect.state != SbxState::Running {
            return Err(Status::unavailable(format!(
                "sbx sandbox {name} is not running after start"
            )));
        }
        let image_digest = if inspect.image_digest.is_empty() {
            inspect.id.clone()
        } else {
            inspect.image_digest.clone()
        };
        info!(
            sbx_name = name,
            elapsed_ms = started.elapsed().as_millis(),
            "sbx driver: microVM running"
        );

        let host_port = self.runtime_host_port(name).await?;
        let guest = Guest::new(sbx, name);
        let copied = guest.ensure_runtime(&runtime_binary).await?;
        info!(
            sbx_name = name,
            copied,
            elapsed_ms = started.elapsed().as_millis(),
            "sbx driver: runtime installed"
        );

        let generation = auth.supervisor.runtime_generation.to_string();
        let session_id = auth.supervisor.session_id;
        let tls = generate_sandbox_tls_material(session_id)
            .map_err(|error| Status::internal(error.to_string()))?;
        let verification_keys = auth
            .verification_keys
            .iter()
            .map(|key| {
                String::from_utf8(key.public_key_pem.clone())
                    .map(|public_key_pem| GatewayVerificationKey {
                        key_id: key.key_id.clone(),
                        public_key_pem,
                    })
                    .map_err(|error| {
                        Status::failed_precondition(format!(
                            "gateway verification key is not UTF-8 PEM: {error}"
                        ))
                    })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let provisioning = SbxBoundarySpec {
            boundary_id: sandbox.id.clone(),
            generation: generation.clone(),
            session_id,
            session_rotation: auth.supervisor.session_rotation,
            auth_epoch: auth.supervisor.auth_epoch,
            gateway_id: auth.gateway_id.clone(),
            verification_keys,
            sbx_id: inspect.id,
            image_digest,
            host_port,
            supervisor_tls: SandboxTlsClientConfig {
                server_name: tls.server_name.clone(),
                trust_anchor_pem: tls.trust_anchor_pem.clone(),
            },
            child_env: merged_environment(sandbox),
        }
        .provision()
        .map_err(|error| Status::failed_precondition(error.to_string()))?;

        {
            let bootstrap = provisioning
                .boundary_config
                .encode()
                .map_err(|error| Status::internal(error.to_string()))?;
            let staged = StagedFiles::new(
                &self.inner.config.state_dir.join("stage"),
                &[
                    (bootstrap_file_name(&generation), bootstrap),
                    (
                        certificate_file_name(&generation),
                        tls.certificate_chain_pem.clone().into_bytes(),
                    ),
                    (
                        key_file_name(&generation),
                        tls.private_key_pem.clone().into_bytes(),
                    ),
                ],
            )?;
            guest
                .stage(&generation, WORKLOAD_UID, WORKLOAD_GID, &staged)
                .await?;
        }
        info!(
            sbx_name = name,
            elapsed_ms = started.elapsed().as_millis(),
            "sbx driver: bootstrap staged"
        );
        if !guest.install_resolver().await {
            self.publish_event(
                &sandbox.id,
                "Warning",
                "ResolverNotInstalled",
                "could not point the guest resolver at the sandbox DNS relay; workload name resolution will fail until it is",
            );
        }
        let log_level =
            openshell_core::driver_utils::sandbox_log_level(sandbox, &self.inner.log_level);
        guest
            .launch(&generation, WORKLOAD_UID, WORKLOAD_GID, &log_level)
            .await?;
        guest.wait_listening().await?;

        let paths = self.paths_of(&sandbox.id);
        paths.create()?;
        paths.clear_generation_state();
        let auth_bundle = serde_json::to_vec(&auth.supervisor)
            .map_err(|error| Status::internal(format!("encode supervisor auth bundle: {error}")))?;
        write_secret_files(&paths, &auth_bundle, &provisioning.runtime_descriptor)?;
        let process = spawn(
            &SupervisorSettings {
                binary: &supervisor_binary,
                endpoint: &self.inner.config.grpc_endpoint,
                tls_ca: self.inner.config.tls_ca.as_deref(),
                log_level: &self.inner.log_level,
            },
            sandbox,
            &paths,
        )?;
        info!(
            sandbox_id = %sandbox.id,
            sbx_name = name,
            host_port,
            elapsed_ms = started.elapsed().as_millis(),
            supervisor_pid = ?process.id(),
            generation = %generation,
            "sbx driver: sandbox launched"
        );
        let identity = &provisioning.runtime_descriptor.workload_identity;
        Ok(Launched {
            process,
            generation,
            identity: ResolvedWorkloadIdentity {
                uid: identity.uid,
                gid: identity.gid,
                supplementary_gids: identity.supplementary_gids.clone(),
                source: identity.source.clone(),
                resource_digest: identity.resource_digest.clone(),
            },
            host_port,
        })
    }

    /// The host port sbx forwards to the runtime, publishing it first if
    /// needed. A port keeps its publication across a stop but gets a new host
    /// port, so it is read back after every start.
    async fn runtime_host_port(&self, name: &str) -> Result<u16, Status> {
        let sbx = &*self.inner.sbx;
        let ports = sbx.ports(name).await?;
        if !ports.iter().any(|port| port.sandbox_port == GUEST_PORT) {
            match sbx.publish(name, GUEST_PORT).await {
                Ok(()) => {}
                Err(SbxError::Failed { message, .. }) if message.contains("already") => {}
                Err(error) => return Err(error.into()),
            }
        }
        for _ in 0..PORT_ATTEMPTS {
            if let Some(port) = host_port_for(&sbx.ports(name).await?, GUEST_PORT) {
                return Ok(port);
            }
            tokio::time::sleep(PORT_RETRY).await;
        }
        Err(Status::unavailable(format!(
            "sbx did not publish port {GUEST_PORT} of {name} on the host loopback"
        )))
    }

    async fn finish_launch(&self, sandbox: &DriverSandbox, launched: Launched) {
        let Launched {
            mut process,
            generation,
            identity,
            host_port,
        } = launched;
        let mut registry = self.inner.registry.lock().await;
        let snapshot = match registry.get_mut(&sandbox.id) {
            Some(record) if !record.deleting => {
                record.generation = Some(generation);
                record.snapshot.status = Some(Status_ {
                    resolved_identity: Some(identity),
                    ..status_with_condition(
                        &record.snapshot,
                        starting(
                            "microVM and supervisor are running; waiting for the supervisor session",
                        ),
                        false,
                    )
                });
                record.process = Some(process);
                record.snapshot.clone()
            }
            _ => {
                drop(registry);
                process.terminate().await;
                return;
            }
        };
        drop(registry);
        self.publish_event(
            &sandbox.id,
            "Normal",
            "Started",
            &format!(
                "Started the host supervisor; the runtime is published on 127.0.0.1:{host_port}"
            ),
        );
        self.publish_snapshot(snapshot);
    }

    async fn fail_launch(
        &self,
        create_plan: &CreatePlan,
        sandbox: &DriverSandbox,
        error: &Status,
        fresh: bool,
        created: bool,
    ) {
        warn!(
            sandbox_id = %sandbox.id,
            error = %error.message(),
            "sbx driver: launch failed"
        );
        if created {
            self.remove_sbx(&create_plan.sbx_name).await;
        } else if !fresh {
            // The microVM stays, stopped, so the gateway can retry the start.
            if let Err(stop) = self.inner.sbx.stop(&create_plan.sbx_name).await {
                warn!(sbx_name = %create_plan.sbx_name, error = %stop, "sbx driver: stop after failed start");
            }
        }
        if fresh {
            self.paths_of(&sandbox.id).remove();
        }
        let snapshot = {
            let mut registry = self.inner.registry.lock().await;
            registry.get_mut(&sandbox.id).map(|record| {
                record.task = None;
                record.snapshot.status = Some(status_with_condition(
                    &record.snapshot,
                    error_condition("ProvisioningFailed", error.message()),
                    false,
                ));
                record.snapshot.clone()
            })
        };
        if let Some(snapshot) = snapshot {
            self.publish_snapshot(snapshot);
        }
        self.publish_event(
            &sandbox.id,
            "Warning",
            "ProvisioningFailed",
            error.message(),
        );
    }

    async fn remove_sbx(&self, name: &str) {
        match self.inner.sbx.remove(name).await {
            Ok(()) | Err(SbxError::NotFound(_)) => {}
            Err(error) => warn!(sbx_name = name, %error, "sbx driver: remove failed"),
        }
    }

    pub async fn stop_sandbox(&self, sandbox_id: &str, sandbox_name: &str) -> Result<(), Status> {
        let (id, name, process, task) = {
            let mut registry = self.inner.registry.lock().await;
            let id = resolve_record_id(&registry, sandbox_id, sandbox_name)?
                .ok_or_else(|| Status::not_found("sandbox not found"))?;
            let record = registry
                .get_mut(&id)
                .ok_or_else(|| Status::not_found("sandbox not found"))?;
            (
                id,
                record.sbx_name.clone(),
                record.process.take(),
                record.task.take(),
            )
        };
        if let Some(task) = task {
            task.abort();
        }
        if let Some(mut process) = process {
            process.terminate().await;
        }
        let condition = match self.inner.sbx.stop(&name).await {
            Ok(()) => stopped(),
            Err(SbxError::NotFound(_)) => {
                error_condition("SandboxLost", "the sbx sandbox no longer exists")
            }
            Err(error) => {
                self.set_condition(
                    &id,
                    error_condition("StopFailed", &error.to_string()),
                    false,
                )
                .await;
                return Err(error.into());
            }
        };
        self.set_condition(&id, condition, false).await;
        Ok(())
    }

    pub async fn start_sandbox(&self, request: StartSandboxRequest) -> Result<(), Status> {
        let auth = decode_launch_authentication(&request.launch_authentication)?;
        let (id, sandbox) = {
            let mut registry = self.inner.registry.lock().await;
            let existing = resolve_record_id(&registry, &request.sandbox_id, &request.name)?;
            let id = existing.unwrap_or_else(|| request.sandbox_id.clone());
            let unknown = "the sandbox is not known to the driver; the start request must carry the gateway's copy of it";
            if let Some(record) = registry.get_mut(&id) {
                if record.deleting {
                    return Err(Status::failed_precondition("sandbox is being deleted"));
                }
                if record.process.is_some()
                    || record.task.as_ref().is_some_and(|task| !task.is_finished())
                {
                    // Already running or starting: starting is idempotent.
                    return Ok(());
                }
                if let Some(sandbox) = request.sandbox.clone() {
                    if sandbox.id != id {
                        return Err(Status::invalid_argument(
                            "the sandbox in the start request does not match sandbox_id",
                        ));
                    }
                    record.request = Some(sandbox);
                }
                let sandbox = record
                    .request
                    .clone()
                    .ok_or_else(|| Status::failed_precondition(unknown))?;
                (id, sandbox)
            } else {
                let sandbox = request
                    .sandbox
                    .clone()
                    .ok_or_else(|| Status::failed_precondition(unknown))?;
                if id.is_empty() || sandbox.id != id {
                    return Err(Status::invalid_argument("sandbox_id is required"));
                }
                let name = sbx_name(&self.inner.config.name_prefix, &id)?;
                registry.insert(
                    id.clone(),
                    Record {
                        snapshot: snapshot_of(&sandbox, stopped(), false),
                        request: Some(sandbox.clone()),
                        sbx_name: name,
                        paths: self.paths_of(&id),
                        generation: None,
                        process: None,
                        task: None,
                        deleting: false,
                    },
                );
                (id, sandbox)
            }
        };
        let create_plan = self.validate_sandbox(&sandbox)?;
        self.binaries()?;
        self.paths_of(&id).create()?;
        let snapshot = self
            .set_condition(&id, starting("microVM is starting"), false)
            .await;
        if let Some(snapshot) = snapshot {
            self.publish_snapshot(snapshot);
        }
        self.spawn_launch(create_plan, sandbox, auth, false).await;
        Ok(())
    }

    /// Remove a sandbox: its supervisor, its microVM and its host state.
    /// Returns whether there was anything to remove.
    pub async fn delete_sandbox(
        &self,
        sandbox_id: &str,
        sandbox_name: &str,
    ) -> Result<bool, Status> {
        let (id, name, process, task, snapshot) = {
            let mut registry = self.inner.registry.lock().await;
            let Some(id) = resolve_record_id(&registry, sandbox_id, sandbox_name)? else {
                return Ok(false);
            };
            let Some(record) = registry.get_mut(&id) else {
                return Ok(false);
            };
            record.deleting = true;
            record.snapshot.status =
                Some(status_with_condition(&record.snapshot, deleting(), true));
            (
                id,
                record.sbx_name.clone(),
                record.process.take(),
                record.task.take(),
                record.snapshot.clone(),
            )
        };
        self.publish_snapshot(snapshot);
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
        if let Some(mut process) = process {
            process.terminate().await;
        }
        match self.inner.sbx.remove(&name).await {
            Ok(()) | Err(SbxError::NotFound(_)) => {}
            Err(error) => {
                // Keep the record so the delete can be retried.
                if let Some(record) = self.inner.registry.lock().await.get_mut(&id) {
                    record.deleting = false;
                }
                return Err(error.into());
            }
        }
        self.paths_of(&id).remove();
        self.inner.registry.lock().await.remove(&id);
        let _ = self.inner.events.send(WatchSandboxesEvent {
            payload: Some(watch_sandboxes_event::Payload::Deleted(
                WatchSandboxesDeletedEvent { sandbox_id: id },
            )),
        });
        Ok(true)
    }

    pub async fn get_sandbox(
        &self,
        sandbox_id: &str,
        sandbox_name: &str,
    ) -> Result<DriverSandbox, Status> {
        if sandbox_id.is_empty() && sandbox_name.is_empty() {
            return Err(Status::invalid_argument(
                "sandbox_id or sandbox_name is required",
            ));
        }
        let registry = self.inner.registry.lock().await;
        let id = resolve_record_id(&registry, sandbox_id, sandbox_name)?
            .ok_or_else(|| Status::not_found("sandbox not found"))?;
        registry
            .get(&id)
            .map(|record| record.snapshot.clone())
            .ok_or_else(|| Status::not_found("sandbox not found"))
    }

    pub async fn list_sandboxes(&self) -> Vec<DriverSandbox> {
        let registry = self.inner.registry.lock().await;
        let mut snapshots: Vec<_> = registry.values().map(|r| r.snapshot.clone()).collect();
        snapshots.sort_by(|a, b| a.id.cmp(&b.id));
        snapshots
    }

    // Startup, supervision and shutdown.

    /// Adopt the sbx sandboxes this driver owns. Their supervisors died with
    /// the previous driver process, so a running one is stopped (fail closed)
    /// and reported Stopped; the gateway's start brings it back with a fresh
    /// generation. Host state of sandboxes that no longer exist is removed.
    pub async fn reconcile(&self) -> Result<(), Status> {
        let listing = self.inner.sbx.list().await?;
        let prefix = &self.inner.config.name_prefix;
        let mut adopted = Vec::new();
        for entry in listing {
            let Some(id) = owned_id(prefix, &entry.name) else {
                continue;
            };
            if entry.state == SbxState::Running {
                info!(sbx_name = %entry.name, "sbx driver: stopping a sandbox left running by a previous driver");
                if let Err(error) = self.inner.sbx.stop(&entry.name).await {
                    warn!(sbx_name = %entry.name, %error, "sbx driver: stop failed");
                }
            }
            adopted.push((id.to_string(), entry.name));
        }
        let mut registry = self.inner.registry.lock().await;
        for (id, name) in &adopted {
            registry.entry(id.clone()).or_insert_with(|| {
                let observed = DriverSandbox {
                    id: id.clone(),
                    name: id.clone(),
                    ..Default::default()
                };
                Record {
                    snapshot: snapshot_of(&observed, stopped(), false),
                    request: None,
                    sbx_name: name.clone(),
                    paths: self.paths_of(id),
                    generation: None,
                    process: None,
                    task: None,
                    deleting: false,
                }
            });
        }
        let known: Vec<_> = adopted.iter().map(|(id, _)| id.as_str()).collect();
        drop_unknown_state_dirs(&self.inner.config.state_dir, &known);
        Ok(())
    }

    pub fn spawn_monitor(&self) -> JoinHandle<()> {
        let driver = self.clone();
        tokio::spawn(async move {
            let mut tick = 0_u32;
            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;
                tick = tick.wrapping_add(1);
                driver.monitor_tick(tick.is_multiple_of(20)).await;
            }
        })
    }

    /// One supervision pass: a supervisor that exited, and (when asked) a
    /// microVM that stopped behind the driver's back.
    pub async fn monitor_tick(&self, check_sbx: bool) {
        let mut exited = Vec::new();
        {
            let mut registry = self.inner.registry.lock().await;
            for (id, record) in registry.iter_mut() {
                if record.deleting {
                    continue;
                }
                if let Some(process) = record.process.as_mut() {
                    match process.try_wait() {
                        Ok(Some(status)) => exited.push((id.clone(), status.to_string())),
                        Ok(None) => {}
                        Err(error) => {
                            warn!(sandbox_id = %id, %error, "sbx driver: supervisor poll failed");
                        }
                    }
                }
            }
        }
        for (id, status) in exited {
            self.supervisor_exited(&id, &status).await;
        }
        if check_sbx {
            self.check_microvms().await;
        }
    }

    async fn supervisor_exited(&self, id: &str, status: &str) {
        let (name, process, paths) = {
            let mut registry = self.inner.registry.lock().await;
            let Some(record) = registry.get_mut(id) else {
                return;
            };
            (
                record.sbx_name.clone(),
                record.process.take(),
                record.paths.clone(),
            )
        };
        if let Some(mut process) = process {
            process.terminate().await;
        }
        let mut message = format!("the host supervisor exited ({status})");
        if let Some(tail) = read_tail(&paths.stderr_log(), SUPERVISOR_LOG_TAIL_BYTES) {
            message.push_str("; stderr tail:\n");
            message.push_str(&tail);
        }
        // Nothing supervises the microVM any more.
        if let Err(error) = self.inner.sbx.stop(&name).await
            && !matches!(error, SbxError::NotFound(_))
        {
            warn!(sbx_name = %name, %error, "sbx driver: stop after supervisor exit");
        }
        if let Some(snapshot) = self
            .set_condition(id, error_condition("SupervisorExited", &message), false)
            .await
        {
            self.publish_snapshot(snapshot);
        }
        self.publish_event(id, "Warning", "SupervisorExited", &message);
    }

    async fn check_microvms(&self) {
        let listing = match self.inner.sbx.list().await {
            Ok(listing) => listing,
            Err(error) => {
                warn!(%error, "sbx driver: could not list sbx sandboxes");
                return;
            }
        };
        let supervised: Vec<(String, String)> = {
            let registry = self.inner.registry.lock().await;
            registry
                .iter()
                .filter(|(_, record)| record.process.is_some() && !record.deleting)
                .map(|(id, record)| (id.clone(), record.sbx_name.clone()))
                .collect()
        };
        for (id, name) in supervised {
            let running = listing
                .iter()
                .any(|entry| entry.name == name && entry.state == SbxState::Running);
            if running {
                continue;
            }
            let process = {
                let mut registry = self.inner.registry.lock().await;
                registry
                    .get_mut(&id)
                    .and_then(|record| record.process.take())
            };
            if let Some(mut process) = process {
                process.terminate().await;
            }
            let message = format!("the sbx sandbox {name} is no longer running");
            if let Some(snapshot) = self
                .set_condition(&id, error_condition("SandboxLost", &message), false)
                .await
            {
                self.publish_snapshot(snapshot);
            }
            self.publish_event(&id, "Warning", "SandboxLost", &message);
        }
    }

    /// Stop every supervised sandbox: their supervisors die with the driver,
    /// so leave no microVM running unsupervised.
    pub async fn shutdown(&self) {
        let work: Vec<_> = {
            let mut registry = self.inner.registry.lock().await;
            registry
                .values_mut()
                .map(|record| {
                    (
                        record.sbx_name.clone(),
                        record.process.take(),
                        record.task.take(),
                    )
                })
                .collect()
        };
        for (name, process, task) in work {
            if let Some(task) = task {
                task.abort();
            }
            let supervised = process.is_some();
            if let Some(mut process) = process {
                process.terminate().await;
            }
            if supervised && let Err(error) = self.inner.sbx.stop(&name).await {
                warn!(sbx_name = %name, %error, "sbx driver: stop at shutdown failed");
            }
        }
    }

    // Observation.

    async fn set_condition(
        &self,
        id: &str,
        condition: Condition,
        deleting: bool,
    ) -> Option<DriverSandbox> {
        let mut registry = self.inner.registry.lock().await;
        let record = registry.get_mut(id)?;
        record.snapshot.status = Some(Status_ {
            resolved_identity: record
                .snapshot
                .status
                .as_ref()
                .and_then(|status| status.resolved_identity.clone()),
            ..status_with_condition(&record.snapshot, condition, deleting)
        });
        let snapshot = record.snapshot.clone();
        drop(registry);
        self.publish_snapshot(snapshot.clone());
        Some(snapshot)
    }

    fn publish_snapshot(&self, sandbox: DriverSandbox) {
        let _ = self.inner.events.send(WatchSandboxesEvent {
            payload: Some(watch_sandboxes_event::Payload::Sandbox(
                WatchSandboxesSandboxEvent {
                    sandbox: Some(sandbox),
                },
            )),
        });
    }

    fn publish_event(&self, sandbox_id: &str, kind: &str, reason: &str, message: &str) {
        let _ = self.inner.events.send(WatchSandboxesEvent {
            payload: Some(watch_sandboxes_event::Payload::PlatformEvent(
                WatchSandboxesPlatformEvent {
                    sandbox_id: sandbox_id.to_string(),
                    event: Some(PlatformEvent {
                        event_time: openshell_core::time::timestamp_from_millis(
                            openshell_core::time::now_ms(),
                        )
                        .ok(),
                        source: "sbx".to_string(),
                        r#type: kind.to_string(),
                        reason: reason.to_string(),
                        message: message.to_string(),
                        metadata: HashMap::new(),
                    }),
                },
            )),
        });
    }
}

/// Resolve a request to a registry key. A non-empty ID is authoritative and
/// never falls back to the name; only a caller without an ID resolves by
/// name, and a name matching several sandboxes is refused.
fn resolve_record_id(
    registry: &HashMap<String, Record>,
    sandbox_id: &str,
    sandbox_name: &str,
) -> Result<Option<String>, Status> {
    if !sandbox_id.is_empty() {
        return Ok(registry
            .contains_key(sandbox_id)
            .then(|| sandbox_id.to_string()));
    }
    let mut matches = registry
        .iter()
        .filter(|(_, record)| record.snapshot.name == sandbox_name);
    let first = matches.next().map(|(id, _)| id.clone());
    if matches.next().is_some() {
        return Err(Status::failed_precondition(format!(
            "sandbox_name {sandbox_name} matched more than one sandbox; supply sandbox_id"
        )));
    }
    Ok(first)
}

fn decode_launch_authentication(
    encoded: &[u8],
) -> Result<openshell_core::jwt::SandboxLaunchAuthentication, Status> {
    if encoded.is_empty() {
        return Err(Status::failed_precondition(
            "sbx sandbox launch authentication is required; configure the gateway's \
             [openshell.gateway.gateway_jwt] signing bundle",
        ));
    }
    // Serde errors may quote a field or value from the secret bundle, so the
    // diagnostics are fixed.
    let authentication =
        serde_json::from_slice::<openshell_core::jwt::SandboxLaunchAuthentication>(encoded)
            .map_err(|_| {
                Status::failed_precondition("sbx sandbox launch authentication is malformed")
            })?;
    authentication.validate().map_err(|_| {
        Status::failed_precondition("sbx sandbox launch authentication has invalid fields")
    })?;
    Ok(authentication)
}

/// Remove per-sandbox host state of sandboxes that no longer exist.
fn drop_unknown_state_dirs(state_dir: &std::path::Path, known: &[&str]) {
    for kind in ["sandboxes", "run"] {
        let Ok(entries) = std::fs::read_dir(state_dir.join(kind)) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if !known.iter().any(|id| std::ffi::OsStr::new(id) == name) {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }
    let _ = std::fs::remove_dir_all(state_dir.join("stage"));
}

fn snapshot_of(sandbox: &DriverSandbox, condition: Condition, deleting: bool) -> DriverSandbox {
    DriverSandbox {
        id: sandbox.id.clone(),
        name: sandbox.name.clone(),
        namespace: sandbox.namespace.clone(),
        workspace: sandbox.workspace.clone(),
        status: Some(Status_ {
            name: sandbox.name.clone(),
            conditions: vec![condition],
            deleting,
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn status_with_condition(
    snapshot: &DriverSandbox,
    condition: Condition,
    deleting: bool,
) -> Status_ {
    Status_ {
        name: snapshot.name.clone(),
        conditions: vec![condition],
        deleting,
        ..snapshot.status.clone().unwrap_or_default()
    }
}

fn starting(message: &str) -> Condition {
    Condition {
        r#type: "Ready".to_string(),
        status: "False".to_string(),
        reason: "Starting".to_string(),
        message: message.to_string(),
        transition_time: None,
    }
}

fn deleting() -> Condition {
    Condition {
        r#type: "Ready".to_string(),
        status: "False".to_string(),
        reason: "Deleting".to_string(),
        message: "Sandbox is being deleted".to_string(),
        transition_time: None,
    }
}

fn stopped() -> Condition {
    Condition {
        r#type: "Stopped".to_string(),
        status: "True".to_string(),
        reason: "ComputeStopped".to_string(),
        message: "The microVM is stopped and its disk is retained".to_string(),
        transition_time: None,
    }
}

fn error_condition(reason: &str, message: &str) -> Condition {
    Condition {
        r#type: "Ready".to_string(),
        status: "False".to_string(),
        reason: reason.to_string(),
        message: message.to_string(),
        transition_time: None,
    }
}

#[cfg(test)]
mod tests {
    use openshell_core::proto::compute::v1::DriverSandboxSpec;

    use super::*;
    use crate::fake::FakeSbx;

    const ID: &str = "0d8e6c52-5d0f-4a39-8f3a-6c3a2f0f6a11";
    const SBX_NAME: &str = "osh-sbx-0d8e6c52-5d0f-4a39-8f3a-6c3a2f0f6a11";

    struct Harness {
        driver: SbxDriver,
        sbx: Arc<FakeSbx>,
        dir: tempfile::TempDir,
    }

    fn harness() -> Harness {
        harness_with(|_| {})
    }

    fn harness_with(edit: impl FnOnce(&mut SbxConfig)) -> Harness {
        let dir = tempfile::tempdir().unwrap();
        let supervisor = dir.path().join("supervisor");
        std::fs::write(&supervisor, "#!/bin/sh\nexec cat >/dev/null\n").unwrap();
        std::fs::set_permissions(&supervisor, std::fs::Permissions::from_mode(0o700)).unwrap();
        let runtime = dir.path().join("openshell-sandbox");
        std::fs::write(&runtime, b"runtime").unwrap();
        let mut config = SbxConfig {
            state_dir: dir.path().join("state"),
            grpc_endpoint: "http://127.0.0.1:1".to_string(),
            supervisor_path: Some(supervisor),
            sandbox_runtime_path: Some(runtime),
            ..SbxConfig::default()
        };
        edit(&mut config);
        let sbx = Arc::new(FakeSbx::default());
        let driver = SbxDriver::new(config, sbx.clone(), "info");
        Harness { driver, sbx, dir }
    }

    fn auth(generation: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "supervisor": {
                "session_id": "7a1c8b64-3f0e-4d52-9a55-0f6a8f0d7c11",
                "runtime_generation": generation,
                "session_rotation": 1,
                "auth_epoch": 1,
                "gateway_token": "gateway-token",
                "gateway_expires_at": 4_000_000_000_i64,
                "sandbox_token": "sandbox-token",
                "sandbox_expires_at": 4_000_000_000_i64
            },
            "gateway_id": "gw",
            "verification_keys": [{"key_id": "k1", "public_key_pem": [112, 101, 109]}]
        }))
        .unwrap()
    }

    fn sandbox(id: &str, generation: &str) -> DriverSandbox {
        DriverSandbox {
            id: id.to_string(),
            name: "demo".to_string(),
            spec: Some(DriverSandboxSpec {
                launch_authentication: auth(generation),
                sandbox_token: "sandbox-token".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    async fn reasons(driver: &SbxDriver, id: &str) -> (String, String) {
        let status = driver.get_sandbox(id, "").await.unwrap().status.unwrap();
        let first = status.conditions.into_iter().next().unwrap();
        (first.r#type, first.reason)
    }

    async fn settled(driver: &SbxDriver, id: &str) {
        for _ in 0..400 {
            let done = driver
                .inner
                .registry
                .lock()
                .await
                .get(id)
                .is_none_or(|record| record.task.as_ref().is_none_or(JoinHandle::is_finished));
            if done {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("the launch never finished");
    }

    async fn has_process(driver: &SbxDriver, id: &str) -> bool {
        driver
            .inner
            .registry
            .lock()
            .await
            .get(id)
            .is_some_and(|record| record.process.is_some())
    }

    async fn created(h: &Harness) {
        h.driver.create_sandbox(&sandbox(ID, "g1")).await.unwrap();
        settled(&h.driver, ID).await;
        assert!(has_process(&h.driver, ID).await);
    }

    #[tokio::test]
    async fn create_brings_up_the_microvm_runtime_and_supervisor_in_order() {
        let h = harness();
        let mut events = h.driver.subscribe();
        h.driver.create_sandbox(&sandbox(ID, "g1")).await.unwrap();
        assert_eq!(reasons(&h.driver, ID).await.1, "Starting");
        settled(&h.driver, ID).await;
        assert!(has_process(&h.driver, ID).await);

        assert_eq!(h.sbx.names(), [SBX_NAME]);
        let calls = h.sbx.calls().join("\n");
        let at = |needle: &str| {
            calls
                .find(needle)
                .unwrap_or_else(|| panic!("{needle} missing in\n{calls}"))
        };
        assert!(
            at(&format!("create --no-progress --name {SBX_NAME} shell"))
                < at(&format!("start {SBX_NAME}"))
        );
        assert!(at(&format!("start {SBX_NAME}")) < at(&format!("publish {SBX_NAME} 7443")));
        assert!(at("publish") < at("install -D -m 0755"));
        assert!(at("install -D -m 0755") < at("install -m 0600"));
        assert!(at("install -m 0600") < at("launch-capability-free"));
        assert!(at("launch-capability-free") < at("grep -Eq"));

        let paths = h.driver.paths_of(ID);
        assert!(paths.auth_bundle().is_file());
        assert!(paths.descriptor().is_file());
        // The host copies of the bootstrap files are gone once copied.
        assert_eq!(
            std::fs::read_dir(h.dir.path().join("state/stage"))
                .unwrap()
                .count(),
            0
        );

        let status = h.driver.get_sandbox(ID, "").await.unwrap().status.unwrap();
        let identity = status.resolved_identity.unwrap();
        assert_eq!((identity.uid, identity.gid), (1000, 1000));
        assert!(identity.supplementary_gids.is_empty());
        // Readiness is left to the supervisor session.
        assert_eq!(status.conditions[0].status, "False");
        assert_eq!(status.conditions[0].reason, "Starting");

        let mut saw_started = false;
        while let Ok(event) = events.try_recv() {
            if let Some(watch_sandboxes_event::Payload::PlatformEvent(event)) = event.payload {
                saw_started |= event.event.is_some_and(|event| event.reason == "Started");
            }
        }
        assert!(saw_started);
    }

    #[tokio::test]
    async fn the_descriptor_points_at_the_published_loopback_port() {
        let h = harness();
        created(&h).await;
        let descriptor = std::fs::read_to_string(h.driver.paths_of(ID).descriptor()).unwrap();
        assert!(descriptor.contains("127.0.0.1:40001"), "{descriptor}");
        assert!(descriptor.contains("\"kind\":\"tcp\""), "{descriptor}");
        assert!(!descriptor.contains("sandbox-token"));
        assert!(!descriptor.contains("gateway-token"));
        let bundle = std::fs::read_to_string(h.driver.paths_of(ID).auth_bundle()).unwrap();
        assert!(bundle.contains("gateway-token"));
    }

    #[tokio::test]
    async fn creating_twice_or_without_credentials_is_refused() {
        let h = harness();
        h.driver.create_sandbox(&sandbox(ID, "g1")).await.unwrap();
        assert_eq!(
            h.driver
                .create_sandbox(&sandbox(ID, "g1"))
                .await
                .unwrap_err()
                .code(),
            tonic::Code::AlreadyExists
        );
        let mut bare = sandbox("another", "g1");
        bare.spec.as_mut().unwrap().launch_authentication.clear();
        assert_eq!(
            h.driver.create_sandbox(&bare).await.unwrap_err().code(),
            tonic::Code::FailedPrecondition
        );
        let mut garbage = sandbox("third", "g1");
        garbage.spec.as_mut().unwrap().launch_authentication = b"{\"secret\":\"x\"}".to_vec();
        let error = h.driver.create_sandbox(&garbage).await.unwrap_err();
        assert_eq!(error.code(), tonic::Code::FailedPrecondition);
        assert!(!error.message().contains("secret"));
        h.driver.shutdown().await;
    }

    #[tokio::test]
    async fn unsupported_requests_never_reach_sbx() {
        let h = harness();
        let mut gpu = sandbox(ID, "g1");
        gpu.spec.as_mut().unwrap().resource_requirements =
            Some(openshell_core::proto::compute::v1::ResourceRequirements {
                gpu: Some(
                    openshell_core::proto::compute::v1::GpuResourceRequirements { count: None },
                ),
            });
        assert_eq!(
            h.driver.create_sandbox(&gpu).await.unwrap_err().code(),
            tonic::Code::FailedPrecondition
        );
        assert!(h.sbx.calls().is_empty());
        assert!(h.driver.list_sandboxes().await.is_empty());
    }

    #[tokio::test]
    async fn a_missing_supervisor_binary_fails_before_anything_is_created() {
        let h = harness_with(|config| {
            config.supervisor_path = Some(PathBuf::from("/nonexistent/supervisor"));
        });
        let error = h
            .driver
            .create_sandbox(&sandbox(ID, "g1"))
            .await
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::FailedPrecondition);
        assert!(h.sbx.calls().is_empty());

        let h = harness_with(|config| config.supervisor_path = None);
        assert_eq!(
            h.driver
                .create_sandbox(&sandbox(ID, "g1"))
                .await
                .unwrap_err()
                .code(),
            tonic::Code::FailedPrecondition
        );
    }

    #[tokio::test]
    async fn a_failed_create_removes_the_new_microvm_and_reports_the_error() {
        let h = harness();
        h.sbx.set_exec_result(3, "", "error: disk full");
        h.driver.create_sandbox(&sandbox(ID, "g1")).await.unwrap();
        settled(&h.driver, ID).await;
        assert!(h.sbx.names().is_empty());
        assert!(!has_process(&h.driver, ID).await);
        assert!(!h.driver.paths_of(ID).dir.exists());
        let status = h.driver.get_sandbox(ID, "").await.unwrap().status.unwrap();
        assert_eq!(status.conditions[0].reason, "ProvisioningFailed");
        assert!(
            status.conditions[0].message.contains("disk full"),
            "{:?}",
            status.conditions
        );
    }

    #[tokio::test]
    async fn a_name_collision_never_removes_the_sandbox_that_was_already_there() {
        let h = harness();
        h.sbx.add(SBX_NAME, "pre-existing", true);
        h.driver.create_sandbox(&sandbox(ID, "g1")).await.unwrap();
        settled(&h.driver, ID).await;
        assert_eq!(reasons(&h.driver, ID).await.1, "ProvisioningFailed");
        assert_eq!(h.sbx.names(), [SBX_NAME]);
        assert!(h.sbx.calls().iter().all(|call| !call.starts_with("rm ")));
    }

    #[tokio::test]
    async fn an_sbx_error_is_reported_with_its_reason() {
        let h = harness();
        h.sbx
            .fail_next("create", SbxError::Unavailable("daemon down".into()));
        h.driver.create_sandbox(&sandbox(ID, "g1")).await.unwrap();
        settled(&h.driver, ID).await;
        let status = h.driver.get_sandbox(ID, "").await.unwrap().status.unwrap();
        assert!(
            status.conditions[0].message.contains("daemon down"),
            "{:?}",
            status.conditions
        );
        // Nothing was created, so nothing is removed.
        assert!(h.sbx.calls().iter().all(|call| !call.starts_with("rm ")));
    }

    #[tokio::test]
    async fn delete_removes_the_microvm_and_only_that_one() {
        let h = harness();
        h.sbx.add("spike1", "other-id", true);
        created(&h).await;
        let mut events = h.driver.subscribe();
        assert!(h.driver.delete_sandbox(ID, "").await.unwrap());
        assert_eq!(h.sbx.names(), ["spike1"]);
        assert!(!h.driver.paths_of(ID).dir.exists());
        assert_eq!(
            h.driver.get_sandbox(ID, "").await.unwrap_err().code(),
            tonic::Code::NotFound
        );
        let mut saw_delete = false;
        while let Ok(event) = events.try_recv() {
            saw_delete |= matches!(
                event.payload,
                Some(watch_sandboxes_event::Payload::Deleted(_))
            );
        }
        assert!(saw_delete);
        // Deleting what is already gone is not an error.
        assert!(!h.driver.delete_sandbox(ID, "").await.unwrap());
        assert!(h.sbx.calls().iter().all(|call| !call.contains("spike1")));
    }

    #[tokio::test]
    async fn delete_tolerates_an_sbx_sandbox_that_is_already_gone() {
        let h = harness();
        created(&h).await;
        h.sbx.remove(SBX_NAME).await.unwrap();
        assert!(h.driver.delete_sandbox(ID, "").await.unwrap());
    }

    #[tokio::test]
    async fn a_failed_remove_keeps_the_record_so_the_delete_can_be_retried() {
        let h = harness();
        created(&h).await;
        h.sbx
            .fail_next("remove", SbxError::Unavailable("daemon down".into()));
        assert_eq!(
            h.driver.delete_sandbox(ID, "").await.unwrap_err().code(),
            tonic::Code::Unavailable
        );
        assert!(h.driver.get_sandbox(ID, "").await.is_ok());
        assert!(h.driver.delete_sandbox(ID, "").await.unwrap());
        assert!(h.sbx.names().is_empty());
    }

    #[tokio::test]
    async fn stop_then_start_relaunches_with_a_new_generation_and_port() {
        let h = harness();
        created(&h).await;
        h.driver.stop_sandbox(ID, "").await.unwrap();
        assert_eq!(h.sbx.is_running(SBX_NAME), Some(false));
        assert!(!has_process(&h.driver, ID).await);
        assert_eq!(
            reasons(&h.driver, ID).await,
            ("Stopped".to_string(), "ComputeStopped".to_string())
        );
        // Stopping twice is fine.
        h.driver.stop_sandbox(ID, "").await.unwrap();

        h.driver
            .start_sandbox(StartSandboxRequest {
                sandbox_id: ID.to_string(),
                launch_authentication: auth("g2"),
                generation_id: "g2".to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        settled(&h.driver, ID).await;
        assert!(has_process(&h.driver, ID).await);
        assert_eq!(h.sbx.is_running(SBX_NAME), Some(true));
        assert_eq!(
            h.driver.inner.registry.lock().await[ID]
                .generation
                .as_deref(),
            Some("g2")
        );
        let launches = h
            .sbx
            .calls()
            .iter()
            .filter(|c| c.contains("launch-capability-free"))
            .count();
        assert_eq!(launches, 2);
        // Only the first start creates the microVM and publishes the port.
        assert_eq!(
            h.sbx
                .calls()
                .iter()
                .filter(|c| c.starts_with("create "))
                .count(),
            1
        );
        assert_eq!(
            h.sbx
                .calls()
                .iter()
                .filter(|c| c.starts_with("publish "))
                .count(),
            1
        );
        let descriptor = std::fs::read_to_string(h.driver.paths_of(ID).descriptor()).unwrap();
        assert!(descriptor.contains("127.0.0.1:40002"), "{descriptor}");
    }

    #[tokio::test]
    async fn starting_a_running_sandbox_is_a_no_op() {
        let h = harness();
        created(&h).await;
        let before = h.sbx.calls().len();
        h.driver
            .start_sandbox(StartSandboxRequest {
                sandbox_id: ID.to_string(),
                launch_authentication: auth("g2"),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(h.sbx.calls().len(), before);
    }

    #[tokio::test]
    async fn a_failed_start_stops_the_microvm_and_keeps_it() {
        let h = harness();
        created(&h).await;
        h.driver.stop_sandbox(ID, "").await.unwrap();
        h.sbx
            .fail_next("start", SbxError::Unavailable("daemon down".into()));
        h.driver
            .start_sandbox(StartSandboxRequest {
                sandbox_id: ID.to_string(),
                launch_authentication: auth("g2"),
                ..Default::default()
            })
            .await
            .unwrap();
        settled(&h.driver, ID).await;
        assert_eq!(reasons(&h.driver, ID).await.1, "ProvisioningFailed");
        assert_eq!(h.sbx.is_running(SBX_NAME), Some(false));
        assert_eq!(h.sbx.names(), [SBX_NAME]);
    }

    #[tokio::test]
    async fn starting_an_unknown_sandbox_needs_the_gateways_copy_of_the_request() {
        let h = harness();
        h.sbx.add(SBX_NAME, "id-1", false);
        h.driver.reconcile().await.unwrap();
        let bare = StartSandboxRequest {
            sandbox_id: ID.to_string(),
            launch_authentication: auth("g2"),
            ..Default::default()
        };
        assert_eq!(
            h.driver
                .start_sandbox(bare.clone())
                .await
                .unwrap_err()
                .code(),
            tonic::Code::FailedPrecondition
        );
        h.driver
            .start_sandbox(StartSandboxRequest {
                sandbox: Some(sandbox(ID, "g2")),
                ..bare
            })
            .await
            .unwrap();
        settled(&h.driver, ID).await;
        assert!(has_process(&h.driver, ID).await);
        // The adopted microVM is started, not created again.
        assert!(
            h.sbx
                .calls()
                .iter()
                .all(|call| !call.starts_with("create "))
        );
    }

    #[tokio::test]
    async fn a_start_request_carrying_another_sandbox_is_refused() {
        let h = harness();
        created(&h).await;
        h.driver.stop_sandbox(ID, "").await.unwrap();
        let error = h
            .driver
            .start_sandbox(StartSandboxRequest {
                sandbox_id: ID.to_string(),
                launch_authentication: auth("g2"),
                sandbox: Some(sandbox("1d8e6c52-5d0f-4a39-8f3a-6c3a2f0f6a22", "g2")),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::InvalidArgument);
        assert_eq!(h.sbx.is_running(SBX_NAME), Some(false));
    }

    #[tokio::test]
    async fn reconcile_adopts_only_prefixed_sandboxes_and_stops_them() {
        let h = harness();
        h.sbx.add("spike1", "x", true);
        h.sbx.add("osh-sbx-aaa", "a", true);
        h.sbx.add("osh-sbx-bbb", "b", false);
        let stale = h.driver.paths_of("gone");
        stale.create().unwrap();
        h.driver.reconcile().await.unwrap();
        let ids: Vec<_> = h
            .driver
            .list_sandboxes()
            .await
            .into_iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(ids, ["aaa", "bbb"]);
        assert_eq!(h.sbx.is_running("osh-sbx-aaa"), Some(false));
        assert_eq!(h.sbx.is_running("spike1"), Some(true));
        assert_eq!(reasons(&h.driver, "aaa").await.0, "Stopped");
        assert!(h.sbx.calls().iter().all(|call| !call.contains("spike1")));
        assert!(
            !stale.dir.exists(),
            "state of a sandbox that is gone is removed"
        );
    }

    #[tokio::test]
    async fn a_dead_supervisor_stops_the_microvm() {
        let h = harness();
        created(&h).await;
        let mut process = h
            .driver
            .inner
            .registry
            .lock()
            .await
            .get_mut(ID)
            .unwrap()
            .process
            .take()
            .unwrap();
        process.terminate().await;
        h.driver
            .inner
            .registry
            .lock()
            .await
            .get_mut(ID)
            .unwrap()
            .process = Some(process);
        h.driver.monitor_tick(false).await;
        assert_eq!(reasons(&h.driver, ID).await.1, "SupervisorExited");
        assert_eq!(h.sbx.is_running(SBX_NAME), Some(false));
        assert!(!has_process(&h.driver, ID).await);
    }

    #[tokio::test]
    async fn a_microvm_stopped_behind_the_drivers_back_is_noticed() {
        let h = harness();
        created(&h).await;
        h.sbx.stop(SBX_NAME).await.unwrap();
        h.driver.monitor_tick(false).await;
        assert!(
            has_process(&h.driver, ID).await,
            "the periodic check is what notices it"
        );
        h.driver.monitor_tick(true).await;
        assert_eq!(reasons(&h.driver, ID).await.1, "SandboxLost");
        assert!(!has_process(&h.driver, ID).await);
    }

    #[tokio::test]
    async fn shutdown_stops_what_it_supervises() {
        let h = harness();
        created(&h).await;
        h.driver.shutdown().await;
        assert_eq!(h.sbx.is_running(SBX_NAME), Some(false));
        assert!(!has_process(&h.driver, ID).await);
    }

    #[tokio::test]
    async fn lookups_by_name_are_exact_and_ids_are_authoritative() {
        let h = harness();
        h.driver.create_sandbox(&sandbox(ID, "g1")).await.unwrap();
        assert_eq!(h.driver.get_sandbox("", "demo").await.unwrap().id, ID);
        assert_eq!(
            h.driver.get_sandbox("", "other").await.unwrap_err().code(),
            tonic::Code::NotFound
        );
        // A wrong ID never falls back to the name.
        assert_eq!(
            h.driver
                .get_sandbox("nope", "demo")
                .await
                .unwrap_err()
                .code(),
            tonic::Code::NotFound
        );
        assert_eq!(
            h.driver.get_sandbox("", "").await.unwrap_err().code(),
            tonic::Code::InvalidArgument
        );
        settled(&h.driver, ID).await;
        h.driver.shutdown().await;
    }

    #[tokio::test]
    async fn several_sandboxes_start_at_most_max_concurrent_starts_at_a_time() {
        let h = harness_with(|config| config.max_concurrent_starts = 1);
        let second = "1d8e6c52-5d0f-4a39-8f3a-6c3a2f0f6a22";
        h.driver.create_sandbox(&sandbox(ID, "g1")).await.unwrap();
        h.driver
            .create_sandbox(&sandbox(second, "g1"))
            .await
            .unwrap();
        settled(&h.driver, ID).await;
        settled(&h.driver, second).await;
        assert!(has_process(&h.driver, ID).await && has_process(&h.driver, second).await);
        // With one slot the two launches cannot interleave.
        let calls = h.sbx.calls();
        let first_launch = calls
            .iter()
            .position(|c| c.contains("launch-capability-free"))
            .unwrap();
        let second_create = calls
            .iter()
            .enumerate()
            .filter(|(_, c)| c.starts_with("create "))
            .nth(1)
            .map(|(index, _)| index)
            .unwrap();
        assert!(second_create > first_launch, "{calls:#?}");
        h.driver.shutdown().await;
    }

    #[test]
    fn capabilities_negotiate_launch_authentication_and_acknowledge_admission() {
        let h = harness();
        let capabilities = h.driver.capabilities();
        assert!(!capabilities.driver_reports_runtime_readiness);
        assert!(!capabilities.supports_sandbox_authentication);
        assert_eq!(
            capabilities.resource_admission_policy,
            h.driver.config().admission().acknowledgement()
        );
        assert_eq!(capabilities.default_image, "shell");
        let extension = capabilities.extension.unwrap();
        assert!(extension.required_capabilities.contains(
            &openshell_core::extension_protocol::COMPUTE_LAUNCH_AUTHENTICATION.to_string()
        ));
        assert!(
            !extension.supported_capabilities.contains(
                &openshell_core::extension_protocol::COMPUTE_ISOLATION_BACKEND.to_string()
            )
        );
        let resources = capabilities.resource_capabilities.unwrap();
        assert!(resources.cpu.unwrap().limit_supported);
        assert!(resources.memory.unwrap().limit_supported);
        assert!(!resources.gpu.unwrap().default_selection_supported);
        assert_eq!(capabilities.rootfs_tar_max_bytes, 0);
    }
}
