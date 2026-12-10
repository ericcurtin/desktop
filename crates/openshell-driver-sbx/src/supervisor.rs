// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The host `openshell-supervisor` of one sandbox.
//!
//! The supervisor owns the gateway session, the policy, the credentials and
//! the network proxy. It runs on the host, never in the microVM, and reaches
//! the runtime in the guest over the authenticated boundary channel.

use std::fs;
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use openshell_core::proto::compute::v1::DriverSandbox;
use openshell_sandbox_backend::boundary_protocol::SandboxRuntimeDescriptor;
use tokio::process::Command;
use tonic::Status;

use crate::request::{WORKLOAD_GID, WORKLOAD_UID};

const AUTH_BUNDLE_FILE: &str = "supervisor-auth.json";
const DESCRIPTOR_FILE: &str = "runtime-descriptor.json";
const MAIN_EXIT_FILE: &str = "main-process-exited";
const STDOUT_LOG: &str = "supervisor.log";
const STDERR_LOG: &str = "supervisor.err.log";
/// Longest path a Unix socket can bind (`sun_path`, with margin).
const MAX_SOCKET_PATH: usize = 100;
/// Names the guest uses for the host. The supervisor runs on the host, so
/// they all mean loopback to it.
const HOST_ALIASES: [&str; 3] = [
    "host.openshell.internal",
    "host.containers.internal",
    "host.docker.internal",
];

/// A short, stable directory name for a sandbox: Unix socket paths are
/// limited to about 100 bytes, which a long `state_dir` and a UUID would exceed.
fn short_key(sandbox_id: &str) -> String {
    use sha2::{Digest as _, Sha256};
    use std::fmt::Write as _;
    Sha256::digest(sandbox_id.as_bytes())
        .iter()
        .take(6)
        .fold(String::new(), |mut key, byte| {
            let _ = write!(key, "{byte:02x}");
            key
        })
}

/// Host-side files and directories of one sandbox.
#[derive(Debug, Clone)]
pub struct SandboxPaths {
    /// Private to the driver: secrets and logs.
    pub dir: PathBuf,
    /// Holds the supervisor's SSH socket.
    pub run: PathBuf,
}

impl SandboxPaths {
    pub fn new(state_dir: &Path, sandbox_id: &str) -> Self {
        Self {
            dir: state_dir.join("sandboxes").join(sandbox_id),
            run: state_dir.join("run").join(short_key(sandbox_id)),
        }
    }

    pub fn auth_bundle(&self) -> PathBuf {
        self.dir.join(AUTH_BUNDLE_FILE)
    }

    pub fn descriptor(&self) -> PathBuf {
        self.dir.join(DESCRIPTOR_FILE)
    }

    pub fn main_exit_marker(&self) -> PathBuf {
        self.dir.join(MAIN_EXIT_FILE)
    }

    pub fn stdout_log(&self) -> PathBuf {
        self.dir.join(STDOUT_LOG)
    }

    pub fn stderr_log(&self) -> PathBuf {
        self.dir.join(STDERR_LOG)
    }

    pub fn proxy_tls_dir(&self) -> PathBuf {
        self.dir.join("proxy-tls")
    }

    pub fn ssh_socket(&self) -> PathBuf {
        self.run.join("ssh.sock")
    }

    /// Create the private directories.
    pub fn create(&self) -> Result<(), Status> {
        if self.ssh_socket().as_os_str().len() > MAX_SOCKET_PATH {
            return Err(Status::failed_precondition(format!(
                "state_dir is too deep: the socket path {} would exceed {MAX_SOCKET_PATH} bytes",
                self.ssh_socket().display()
            )));
        }
        for dir in [&self.dir, &self.run] {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .map_err(|error| Status::internal(format!("create {}: {error}", dir.display())))?;
        }
        Ok(())
    }

    pub fn remove(&self) {
        let _ = fs::remove_dir_all(&self.dir);
        let _ = fs::remove_dir_all(&self.run);
    }

    /// Forget what the previous generation left behind.
    pub fn clear_generation_state(&self) {
        let _ = fs::remove_file(self.main_exit_marker());
        let _ = fs::remove_file(self.ssh_socket());
    }
}

/// Resolve the `endpoint` the supervisor dials. Guest-facing host aliases
/// become loopback, keeping the alias as the TLS server name.
pub fn host_control_endpoint(endpoint: &str) -> Result<(String, Option<String>), String> {
    if endpoint.trim().is_empty() {
        return Err("grpc_endpoint is not set".to_string());
    }
    let uri: http::Uri = endpoint
        .parse()
        .map_err(|error| format!("grpc_endpoint {endpoint:?} is not a valid URL: {error}"))?;
    let scheme = uri.scheme_str().unwrap_or_default();
    if scheme != "http" && scheme != "https" {
        return Err(format!(
            "grpc_endpoint {endpoint:?} must use the http:// or https:// scheme"
        ));
    }
    let host = uri
        .host()
        .filter(|host| !host.is_empty())
        .ok_or_else(|| format!("grpc_endpoint {endpoint:?} has no host"))?;
    if !HOST_ALIASES.contains(&host) {
        return Ok((endpoint.to_string(), None));
    }
    let port = uri
        .port_u16()
        .map(|port| format!(":{port}"))
        .unwrap_or_default();
    let path = uri.path_and_query().map_or("", |path| path.as_str());
    let path = if path == "/" && !endpoint.ends_with('/') {
        ""
    } else {
        path
    };
    Ok((
        format!("{scheme}://127.0.0.1{port}{path}"),
        Some(host.to_string()),
    ))
}

/// What the supervisor needs besides the sandbox itself.
pub struct SupervisorSettings<'a> {
    pub binary: &'a Path,
    pub endpoint: &'a str,
    pub tls_ca: Option<&'a Path>,
    pub log_level: &'a str,
}

/// Write the files the supervisor reads: the auth bundle (gateway tokens) and
/// the runtime descriptor (the pinned CA). Both are private to the driver and
/// never reach the guest or an argument list.
pub fn write_secret_files(
    paths: &SandboxPaths,
    auth_bundle: &[u8],
    descriptor: &SandboxRuntimeDescriptor,
) -> Result<(), Status> {
    let payload = descriptor
        .backend_descriptor()
        .map_err(|error| Status::internal(error.to_string()))?
        .payload;
    write_private(&paths.auth_bundle(), auth_bundle)?;
    write_private(&paths.descriptor(), &payload)
}

fn write_private(path: &Path, contents: &[u8]) -> Result<(), Status> {
    let _ = fs::remove_file(path);
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|error| Status::internal(format!("create {}: {error}", path.display())))?;
    file.write_all(contents)
        .map_err(|error| Status::internal(format!("write {}: {error}", path.display())))
}

/// The supervisor command, ready to spawn.
pub fn command(
    settings: &SupervisorSettings<'_>,
    sandbox: &DriverSandbox,
    paths: &SandboxPaths,
) -> Result<Command, Status> {
    let (endpoint, tls_server_name) =
        host_control_endpoint(settings.endpoint).map_err(Status::failed_precondition)?;
    let main_process_spec =
        openshell_core::sandbox_env::MainProcessConfig::encode_driver_spec(sandbox.spec.as_ref())
            .map_err(|error| Status::internal(format!("encode main process spec: {error}")))?;
    let log_level = openshell_core::driver_utils::sandbox_log_level(sandbox, settings.log_level);

    let mut command = Command::new(settings.binary);
    // The supervisor starts with nothing from the driver's environment.
    command.env_clear();
    command
        .kill_on_drop(true)
        .arg("--backend-descriptor-file")
        .arg(paths.descriptor())
        .arg("--auth-bundle-file")
        .arg(paths.auth_bundle())
        .arg("--workdir")
        .arg("/sandbox")
        .arg("--main-exit-marker")
        .arg(paths.main_exit_marker())
        .arg("--parent-liveness-stdin")
        .env(
            openshell_core::sandbox_env::ADMITTED_ISOLATION_BACKEND,
            openshell_sandbox_backend::BACKEND_NAME,
        )
        .env(
            openshell_core::sandbox_env::MAIN_PROCESS_SPEC,
            main_process_spec,
        )
        .env(openshell_core::sandbox_env::ENDPOINT, endpoint)
        .env(openshell_core::sandbox_env::SANDBOX_ID, &sandbox.id)
        .env(openshell_core::sandbox_env::SANDBOX, &sandbox.name)
        .env(
            openshell_core::sandbox_env::SSH_SOCKET_PATH,
            paths.ssh_socket(),
        )
        .env(
            openshell_core::sandbox_env::PROXY_TLS_DIR,
            paths.proxy_tls_dir(),
        )
        .env(
            openshell_core::sandbox_env::SANDBOX_UID,
            WORKLOAD_UID.to_string(),
        )
        .env(
            openshell_core::sandbox_env::SANDBOX_GID,
            WORKLOAD_GID.to_string(),
        )
        .env(openshell_core::sandbox_env::OCI_IMAGE_USER, "")
        .env(openshell_core::sandbox_env::LOG_LEVEL, log_level)
        .env(
            openshell_core::sandbox_env::TELEMETRY_ENABLED,
            openshell_core::telemetry::enabled_env_value(),
        );
    if let Some(server_name) = tls_server_name {
        command.env(
            openshell_core::sandbox_env::GATEWAY_TLS_SERVER_NAME,
            server_name,
        );
    }
    if let Some(ca) = settings.tls_ca {
        command.env(openshell_core::sandbox_env::TLS_CA, ca);
    }
    Ok(command)
}

/// A running supervisor and the pipe that keeps it alive.
#[derive(Debug)]
pub struct SupervisorProcess {
    child: tokio::process::Child,
    liveness: Option<std::io::PipeWriter>,
}

/// Start the supervisor. It dies with the driver: its stdin is a pipe the
/// driver holds, and it is killed if the driver process goes away.
pub fn spawn(
    settings: &SupervisorSettings<'_>,
    sandbox: &DriverSandbox,
    paths: &SandboxPaths,
) -> Result<SupervisorProcess, Status> {
    let mut command = command(settings, sandbox, paths)?;
    let log = |path: PathBuf| {
        fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&path)
            .map_err(|error| Status::internal(format!("create {}: {error}", path.display())))
    };
    command.stdout(Stdio::from(log(paths.stdout_log())?));
    command.stderr(Stdio::from(log(paths.stderr_log())?));
    // Both ends are close-on-exec, so only the stdin duplicate reaches the child.
    let (liveness_read, liveness_write) = std::io::pipe()
        .map_err(|error| Status::internal(format!("create supervisor liveness pipe: {error}")))?;
    command.stdin(Stdio::from(liveness_read));
    set_parent_death_signal(&mut command);
    let child = spawn_retrying(&mut command).map_err(|error| {
        Status::internal(format!(
            "start host supervisor '{}': {error}",
            settings.binary.display()
        ))
    })?;
    Ok(SupervisorProcess {
        child,
        liveness: Some(liveness_write),
    })
}

/// A binary written a moment ago can fail to start with `ETXTBSY` while a
/// concurrent fork still holds its descriptor; that clears in milliseconds.
fn spawn_retrying(command: &mut Command) -> std::io::Result<tokio::process::Child> {
    const TEXT_FILE_BUSY: i32 = 26;
    let mut attempts = 0;
    loop {
        match command.spawn() {
            Err(error) if error.raw_os_error() == Some(TEXT_FILE_BUSY) && attempts < 10 => {
                attempts += 1;
                std::thread::sleep(Duration::from_millis(20));
            }
            result => return result,
        }
    }
}

#[allow(unsafe_code)]
fn set_parent_death_signal(command: &mut Command) {
    // SAFETY: the closure runs between fork and exec and only makes one
    // async-signal-safe prctl call.
    unsafe {
        command.pre_exec(|| {
            nix::sys::prctl::set_pdeathsig(nix::sys::signal::Signal::SIGKILL)
                .map_err(std::io::Error::other)
        });
    }
}

impl SupervisorProcess {
    pub fn id(&self) -> Option<u32> {
        self.child.id()
    }

    pub fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    /// Let go of the liveness pipe so the supervisor shuts down, then make
    /// sure it is gone.
    pub async fn terminate(&mut self) {
        drop(self.liveness.take());
        if tokio::time::timeout(Duration::from_secs(3), self.child.wait())
            .await
            .is_err()
        {
            let _ = self.child.start_kill();
            let _ = self.child.wait().await;
        }
    }
}

/// The last `max_bytes` of a log, for an error message.
pub fn read_tail(path: &Path, max_bytes: u64) -> Option<String> {
    let mut file = fs::File::open(path).ok()?;
    let length = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(length.saturating_sub(max_bytes)))
        .ok()?;
    let mut bytes = Vec::new();
    file.take(max_bytes).read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let text = text.trim_matches(['\0', '\n', '\r']);
    (!text.is_empty()).then(|| text.to_string())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;
    use crate::boundary;

    fn sandbox() -> DriverSandbox {
        DriverSandbox {
            id: "id-1".to_string(),
            name: "demo".to_string(),
            ..Default::default()
        }
    }

    fn settings<'a>(binary: &'a Path, ca: Option<&'a Path>) -> SupervisorSettings<'a> {
        SupervisorSettings {
            binary,
            endpoint: "http://host.openshell.internal:8080",
            tls_ca: ca,
            log_level: "info",
        }
    }

    fn environment(command: &Command) -> HashMap<String, String> {
        command
            .as_std()
            .get_envs()
            .filter_map(|(key, value)| {
                Some((
                    key.to_string_lossy().into_owned(),
                    value?.to_string_lossy().into_owned(),
                ))
            })
            .collect()
    }

    fn args(command: &Command) -> Vec<String> {
        command
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn host_aliases_become_loopback_and_keep_the_tls_name() {
        assert_eq!(
            host_control_endpoint("http://host.openshell.internal:8080").unwrap(),
            (
                "http://127.0.0.1:8080".to_string(),
                Some("host.openshell.internal".to_string())
            )
        );
        assert_eq!(
            host_control_endpoint("https://host.docker.internal/api").unwrap(),
            (
                "https://127.0.0.1/api".to_string(),
                Some("host.docker.internal".to_string())
            )
        );
        assert_eq!(
            host_control_endpoint("https://gateway.internal:8443").unwrap(),
            ("https://gateway.internal:8443".to_string(), None)
        );
        for bad in ["", "gateway:8080", "ftp://gateway", "http://", "not a url"] {
            assert!(host_control_endpoint(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_environment_is_cleared_and_names_the_builtin_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let paths = SandboxPaths::new(dir.path(), "id-1");
        let command = command(
            &settings(Path::new("/bin/supervisor"), None),
            &sandbox(),
            &paths,
        )
        .unwrap();
        let env = environment(&command);
        assert_eq!(
            env[openshell_core::sandbox_env::ADMITTED_ISOLATION_BACKEND],
            openshell_sandbox_backend::BACKEND_NAME
        );
        assert_eq!(
            env[openshell_core::sandbox_env::ENDPOINT],
            "http://127.0.0.1:8080"
        );
        assert_eq!(
            env[openshell_core::sandbox_env::GATEWAY_TLS_SERVER_NAME],
            "host.openshell.internal"
        );
        assert_eq!(env[openshell_core::sandbox_env::SANDBOX_ID], "id-1");
        assert_eq!(env[openshell_core::sandbox_env::SANDBOX_UID], "1000");
        assert!(!env.contains_key(openshell_core::sandbox_env::TLS_CA));
        // Nothing that could carry a credential is inherited or set.
        assert!(
            env.keys().all(|key| key.starts_with("OPENSHELL_")),
            "{env:?}"
        );
        assert!(env.values().all(|value| !value.contains("token")));
    }

    #[test]
    fn secrets_travel_in_files_not_arguments() {
        let dir = tempfile::tempdir().unwrap();
        let paths = SandboxPaths::new(dir.path(), "id-1");
        let command = command(
            &settings(Path::new("/bin/supervisor"), None),
            &sandbox(),
            &paths,
        )
        .unwrap();
        let args = args(&command);
        let position = |flag: &str| args.iter().position(|arg| arg == flag).unwrap();
        assert_eq!(
            Path::new(&args[position("--auth-bundle-file") + 1]),
            paths.auth_bundle()
        );
        assert_eq!(
            Path::new(&args[position("--backend-descriptor-file") + 1]),
            paths.descriptor()
        );
        assert!(args.contains(&"--parent-liveness-stdin".to_string()));
        assert_eq!(args[position("--workdir") + 1], "/sandbox");
        assert_eq!(
            Path::new(&args[position("--main-exit-marker") + 1]),
            paths.main_exit_marker()
        );
    }

    #[test]
    fn a_gateway_ca_is_passed_by_path() {
        let dir = tempfile::tempdir().unwrap();
        let paths = SandboxPaths::new(dir.path(), "id-1");
        let ca = PathBuf::from("/etc/openshell/ca.crt");
        let command = command(
            &settings(Path::new("/bin/supervisor"), Some(&ca)),
            &sandbox(),
            &paths,
        )
        .unwrap();
        assert_eq!(
            environment(&command)[openshell_core::sandbox_env::TLS_CA],
            "/etc/openshell/ca.crt"
        );
    }

    #[test]
    fn the_sandbox_log_level_wins_over_the_driver_default() {
        let dir = tempfile::tempdir().unwrap();
        let paths = SandboxPaths::new(dir.path(), "id-1");
        let mut request = sandbox();
        request.spec = Some(openshell_core::proto::compute::v1::DriverSandboxSpec {
            log_level: "trace".to_string(),
            ..Default::default()
        });
        let with = command(&settings(Path::new("/bin/s"), None), &request, &paths).unwrap();
        assert_eq!(
            environment(&with)[openshell_core::sandbox_env::LOG_LEVEL],
            "trace"
        );
        let without = command(&settings(Path::new("/bin/s"), None), &sandbox(), &paths).unwrap();
        assert_eq!(
            environment(&without)[openshell_core::sandbox_env::LOG_LEVEL],
            "info"
        );
    }

    #[test]
    fn paths_are_private_and_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let paths = SandboxPaths::new(dir.path(), "id-1");
        paths.create().unwrap();
        for path in [&paths.dir, &paths.run] {
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        paths.remove();
        assert!(!paths.dir.exists() && !paths.run.exists());

        let deep = dir.path().join("x".repeat(120));
        assert_eq!(
            SandboxPaths::new(&deep, "id-1")
                .create()
                .unwrap_err()
                .code(),
            tonic::Code::FailedPrecondition
        );
    }

    #[test]
    fn secret_files_are_private() {
        let dir = tempfile::tempdir().unwrap();
        let paths = SandboxPaths::new(dir.path(), "id-1");
        paths.create().unwrap();
        let descriptor = boundary::tests::spec(40000)
            .provision()
            .unwrap()
            .runtime_descriptor;
        write_secret_files(&paths, b"{\"bundle\":1}", &descriptor).unwrap();
        for path in [paths.auth_bundle(), paths.descriptor()] {
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert_eq!(fs::read(paths.auth_bundle()).unwrap(), b"{\"bundle\":1}");
        // Rewriting replaces the file, as a restart does.
        write_secret_files(&paths, b"{}", &descriptor).unwrap();
        assert_eq!(fs::read(paths.auth_bundle()).unwrap(), b"{}");
        assert!(
            fs::read_to_string(paths.descriptor())
                .unwrap()
                .contains("127.0.0.1:40000")
        );
    }

    #[test]
    fn stderr_tails_are_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("err.log");
        fs::write(&log, format!("{}\nlast line\n", "x".repeat(10_000))).unwrap();
        let tail = read_tail(&log, 64).unwrap();
        assert!(tail.len() <= 64);
        assert!(tail.ends_with("last line"));
        fs::write(&log, "\n\n").unwrap();
        assert_eq!(read_tail(&log, 64), None);
        assert_eq!(read_tail(&dir.path().join("none"), 64), None);
    }

    #[tokio::test]
    async fn a_supervisor_exits_when_the_driver_lets_go_of_the_liveness_pipe() {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("supervisor");
        fs::write(&binary, "#!/bin/sh\nexec cat >/dev/null\n").unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
        let paths = SandboxPaths::new(dir.path(), "id-1");
        paths.create().unwrap();
        let mut process = spawn(&settings(&binary, None), &sandbox(), &paths).unwrap();
        assert!(process.id().is_some());
        assert!(process.try_wait().unwrap().is_none());
        process.terminate().await;
        assert!(process.try_wait().unwrap().is_some());
    }

    #[tokio::test]
    async fn a_supervisor_that_ignores_the_pipe_is_killed() {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("supervisor");
        fs::write(&binary, "#!/bin/sh\nexec sleep 300\n").unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
        let paths = SandboxPaths::new(dir.path(), "id-1");
        paths.create().unwrap();
        let mut process = spawn(&settings(&binary, None), &sandbox(), &paths).unwrap();
        tokio::time::pause();
        process.terminate().await;
        assert!(process.try_wait().unwrap().is_some());
    }
}
