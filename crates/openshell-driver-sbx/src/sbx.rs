// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The `sbx` command line, behind a small trait so the driver can be tested
//! against a fake.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::Deserialize;
use tokio::io::AsyncReadExt as _;
use tokio::process::Command;
use tonic::Status;

/// Longest message kept from sbx output.
const MAX_MESSAGE_LEN: usize = 400;
/// Output kept from one sbx command.
const MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SbxError {
    #[error("sbx sandbox not found: {0}")]
    NotFound(String),
    #[error("sbx sandbox already exists: {0}")]
    AlreadyExists(String),
    #[error("sbx is not usable: {0}")]
    Unavailable(String),
    #[error("sbx timed out after {0:?}")]
    Timeout(Duration),
    #[error("sbx failed: exit {code}: {message}")]
    Failed { code: i32, message: String },
    #[error("unexpected sbx output: {0}")]
    Parse(String),
}

impl From<SbxError> for Status {
    fn from(error: SbxError) -> Self {
        let message = error.to_string();
        match error {
            SbxError::NotFound(_) => Self::not_found(message),
            SbxError::AlreadyExists(_) => Self::already_exists(message),
            SbxError::Unavailable(_) => Self::unavailable(message),
            SbxError::Timeout(_) => Self::deadline_exceeded(message),
            SbxError::Failed { .. } | SbxError::Parse(_) => Self::internal(message),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SbxState {
    Running,
    Stopped,
    Other,
}

impl SbxState {
    fn parse(text: &str) -> Self {
        match text.trim().to_ascii_lowercase().as_str() {
            "running" => Self::Running,
            "stopped" | "exited" | "created" => Self::Stopped,
            _ => Self::Other,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PublishedPort {
    #[serde(default)]
    pub host_ip: String,
    #[serde(default)]
    pub host_port: u16,
    #[serde(default)]
    pub sandbox_port: u16,
    #[serde(default)]
    pub protocol: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SbxListing {
    pub name: String,
    pub id: String,
    pub state: SbxState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SbxInspect {
    pub name: String,
    pub id: String,
    pub state: SbxState,
    /// Digest of the image the microVM was built from.
    pub image_digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CreateOptions {
    pub name: String,
    pub kit: String,
    pub template: Option<String>,
    pub cpus: Option<u32>,
    pub memory_mib: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ExecOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl ExecOutput {
    pub const fn success(&self) -> bool {
        self.code == 0
    }

    /// Output worth showing in an error message.
    pub fn describe(&self) -> String {
        let text = if self.stderr.trim().is_empty() {
            &self.stdout
        } else {
            &self.stderr
        };
        clean_message(text)
    }
}

#[tonic::async_trait]
pub trait Sbx: Send + Sync + 'static {
    async fn list(&self) -> Result<Vec<SbxListing>, SbxError>;
    async fn inspect(&self, name: &str) -> Result<SbxInspect, SbxError>;
    async fn create(&self, options: &CreateOptions) -> Result<(), SbxError>;
    /// Start the sandbox and keep it running without an attached session.
    async fn start(&self, name: &str) -> Result<(), SbxError>;
    async fn stop(&self, name: &str) -> Result<(), SbxError>;
    async fn remove(&self, name: &str) -> Result<(), SbxError>;
    /// Run a command in the guest. A non-zero exit of the command itself is
    /// not an error; a failure of sbx is.
    async fn exec(
        &self,
        name: &str,
        account: &str,
        argv: &[String],
    ) -> Result<ExecOutput, SbxError>;
    async fn copy_in(&self, local: &Path, name: &str, dest: &str) -> Result<(), SbxError>;
    async fn publish(&self, name: &str, guest_port: u16) -> Result<(), SbxError>;
    async fn ports(&self, name: &str) -> Result<Vec<PublishedPort>, SbxError>;
}

/// The host port a guest TCP port is published on, on loopback.
pub fn host_port_for(ports: &[PublishedPort], guest_port: u16) -> Option<u16> {
    ports
        .iter()
        .find(|port| {
            port.sandbox_port == guest_port
                && port.host_port != 0
                && port.host_ip == "127.0.0.1"
                && port.protocol.starts_with("tcp")
        })
        .map(|port| port.host_port)
}

// Argument construction. Every command runs with `--no-input` so sbx never
// waits for an answer nobody can give.

fn base(rest: &[&str]) -> Vec<String> {
    std::iter::once("--no-input")
        .chain(rest.iter().copied())
        .map(str::to_string)
        .collect()
}

pub fn create_args(options: &CreateOptions) -> Vec<String> {
    let mut args = base(&["create", "--no-progress", "--name", &options.name]);
    if let Some(cpus) = options.cpus {
        args.extend(["--cpus".to_string(), cpus.to_string()]);
    }
    if let Some(memory_mib) = options.memory_mib {
        args.extend(["--memory".to_string(), format!("{memory_mib}m")]);
    }
    if let Some(template) = &options.template {
        args.extend(["--template".to_string(), template.clone()]);
    }
    args.push(options.kit.clone());
    args
}

pub fn start_args(name: &str) -> Vec<String> {
    base(&["run", "-d", "--name", name])
}

pub fn stop_args(name: &str) -> Vec<String> {
    base(&["stop", name])
}

pub fn remove_args(name: &str) -> Vec<String> {
    base(&["rm", "--force", name])
}

pub fn list_args() -> Vec<String> {
    base(&["ls", "--format", "json"])
}

pub fn inspect_args(name: &str) -> Vec<String> {
    base(&["inspect", name, "--format", "json"])
}

pub fn exec_args(name: &str, account: &str, argv: &[String]) -> Vec<String> {
    let mut command = base(&["exec", "--no-progress", "--user", account, name]);
    command.extend(argv.iter().cloned());
    command
}

pub fn copy_args(local: &Path, name: &str, dest: &str) -> Vec<String> {
    let mut args = base(&["cp"]);
    args.push(local.display().to_string());
    args.push(format!("{name}:{dest}"));
    args
}

pub fn publish_args(name: &str, guest_port: u16) -> Vec<String> {
    base(&["port", "publish", name, &guest_port.to_string()])
}

pub fn ports_args(name: &str) -> Vec<String> {
    base(&["port", "ls", name, "--format", "json"])
}

// Output parsing.

#[derive(Deserialize)]
struct ListEntry {
    name: String,
    #[serde(default)]
    id: String,
    #[serde(default)]
    status: String,
}

pub fn parse_list(stdout: &str) -> Result<Vec<SbxListing>, SbxError> {
    let text = stdout.trim();
    if text.is_empty() || text == "null" {
        return Ok(Vec::new());
    }
    let entries: Vec<ListEntry> =
        serde_json::from_str(text).map_err(|error| SbxError::Parse(format!("sbx ls: {error}")))?;
    Ok(entries
        .into_iter()
        .map(|entry| SbxListing {
            state: SbxState::parse(&entry.status),
            name: entry.name,
            id: entry.id,
        })
        .collect())
}

#[derive(Deserialize)]
struct InspectEntry {
    name: String,
    #[serde(default)]
    id: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    image_digest: String,
}

pub fn parse_inspect(stdout: &str) -> Result<SbxInspect, SbxError> {
    let entry: InspectEntry = serde_json::from_str(stdout.trim())
        .map_err(|error| SbxError::Parse(format!("sbx inspect: {error}")))?;
    Ok(SbxInspect {
        state: SbxState::parse(&entry.state),
        name: entry.name,
        id: entry.id,
        image_digest: entry.image_digest,
    })
}

pub fn parse_ports(stdout: &str) -> Result<Vec<PublishedPort>, SbxError> {
    let text = stdout.trim();
    // With nothing published sbx may print a sentence ("No published ports")
    // instead of an empty array.
    if !text.starts_with('[') {
        return Ok(Vec::new());
    }
    serde_json::from_str(text).map_err(|error| SbxError::Parse(format!("sbx port ls: {error}")))
}

/// Reduce sbx's stderr to a short message: the `error:` text without its
/// `try:` hints, bounded in length.
pub fn clean_message(text: &str) -> String {
    let joined = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("try:") && !line.starts_with("info:"))
        .map(|line| line.strip_prefix("error:").map_or(line, str::trim))
        .collect::<Vec<_>>()
        .join("; ");
    if joined.chars().count() > MAX_MESSAGE_LEN {
        let mut cut: String = joined.chars().take(MAX_MESSAGE_LEN).collect();
        cut.push_str("...");
        cut
    } else {
        joined
    }
}

/// Turn a failed sbx command into an error the driver can act on.
pub fn classify(name: &str, code: i32, stderr: &str) -> SbxError {
    let message = clean_message(stderr);
    let lower = message.to_ascii_lowercase();
    if lower.contains("already exists") {
        SbxError::AlreadyExists(name.to_string())
    } else if lower.contains("not found") && lower.contains("sandbox") {
        SbxError::NotFound(name.to_string())
    } else if lower.contains("not signed in")
        || lower.contains("policy has not been initialized")
        || lower.contains("daemon")
        || lower.contains("connection refused")
        || lower.contains("no such file or directory") && lower.contains("sock")
    {
        SbxError::Unavailable(message)
    } else {
        SbxError::Failed { code, message }
    }
}

/// An error line sbx prints for itself (as opposed to the guest command).
fn is_sbx_failure(stderr: &str) -> bool {
    stderr.trim_start().starts_with("error:")
        && !matches!(classify("", 1, stderr), SbxError::Failed { .. })
}

/// `ETXTBSY`: the binary was written a moment ago and a concurrent fork still
/// holds its file descriptor open.
const TEXT_FILE_BUSY: i32 = 26;

async fn spawn_retrying(command: &mut Command) -> std::io::Result<tokio::process::Child> {
    let mut attempts = 0;
    loop {
        match command.spawn() {
            Err(error) if error.raw_os_error() == Some(TEXT_FILE_BUSY) && attempts < 10 => {
                attempts += 1;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            result => return result,
        }
    }
}

/// The real `sbx` binary.
pub struct SbxCli {
    path: PathBuf,
    timeout: Duration,
}

struct RawOutput {
    code: i32,
    stdout: String,
    stderr: String,
}

impl SbxCli {
    pub const fn new(path: PathBuf, timeout: Duration) -> Self {
        Self { path, timeout }
    }

    /// Operations that may pull an image or boot a microVM get more time.
    fn long(&self) -> Duration {
        self.timeout * 3
    }

    async fn run(&self, args: Vec<String>, timeout: Duration) -> Result<RawOutput, SbxError> {
        let mut command = Command::new(&self.path);
        command
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = spawn_retrying(&mut command).await.map_err(|error| {
            SbxError::Unavailable(format!("start {}: {error}", self.path.display()))
        })?;
        let mut stdout = child.stdout.take();
        let mut stderr = child.stderr.take();
        let collect = async {
            let read_out = async {
                let mut buffer = Vec::new();
                if let Some(stream) = stdout.as_mut() {
                    let _ = stream
                        .take(MAX_OUTPUT_BYTES as u64)
                        .read_to_end(&mut buffer)
                        .await;
                }
                buffer
            };
            let read_err = async {
                let mut buffer = Vec::new();
                if let Some(stream) = stderr.as_mut() {
                    let _ = stream
                        .take(MAX_OUTPUT_BYTES as u64)
                        .read_to_end(&mut buffer)
                        .await;
                }
                buffer
            };
            let (out, err, status) = tokio::join!(read_out, read_err, child.wait());
            (out, err, status)
        };
        match tokio::time::timeout(timeout, collect).await {
            Ok((out, err, status)) => {
                let status = status.map_err(|error| {
                    SbxError::Unavailable(format!("wait for {}: {error}", self.path.display()))
                })?;
                Ok(RawOutput {
                    code: status.code().unwrap_or(-1),
                    stdout: String::from_utf8_lossy(&out).into_owned(),
                    stderr: String::from_utf8_lossy(&err).into_owned(),
                })
            }
            Err(_) => Err(SbxError::Timeout(timeout)),
        }
    }

    async fn checked(
        &self,
        name: &str,
        args: Vec<String>,
        timeout: Duration,
    ) -> Result<String, SbxError> {
        let output = self.run(args, timeout).await?;
        if output.code == 0 {
            Ok(output.stdout)
        } else {
            Err(classify(name, output.code, &output.stderr))
        }
    }
}

#[tonic::async_trait]
impl Sbx for SbxCli {
    async fn list(&self) -> Result<Vec<SbxListing>, SbxError> {
        parse_list(&self.checked("", list_args(), self.timeout).await?)
    }

    async fn inspect(&self, name: &str) -> Result<SbxInspect, SbxError> {
        parse_inspect(&self.checked(name, inspect_args(name), self.timeout).await?)
    }

    async fn create(&self, options: &CreateOptions) -> Result<(), SbxError> {
        self.checked(&options.name, create_args(options), self.long())
            .await
            .map(drop)
    }

    async fn start(&self, name: &str) -> Result<(), SbxError> {
        self.checked(name, start_args(name), self.long())
            .await
            .map(drop)
    }

    async fn stop(&self, name: &str) -> Result<(), SbxError> {
        self.checked(name, stop_args(name), self.timeout)
            .await
            .map(drop)
    }

    async fn remove(&self, name: &str) -> Result<(), SbxError> {
        self.checked(name, remove_args(name), self.timeout)
            .await
            .map(drop)
    }

    async fn exec(
        &self,
        name: &str,
        account: &str,
        argv: &[String],
    ) -> Result<ExecOutput, SbxError> {
        let output = self
            .run(exec_args(name, account, argv), self.long())
            .await?;
        if output.code != 0 && is_sbx_failure(&output.stderr) {
            return Err(classify(name, output.code, &output.stderr));
        }
        Ok(ExecOutput {
            code: output.code,
            stdout: output.stdout,
            stderr: output.stderr,
        })
    }

    async fn copy_in(&self, local: &Path, name: &str, dest: &str) -> Result<(), SbxError> {
        self.checked(name, copy_args(local, name, dest), self.long())
            .await
            .map(drop)
    }

    async fn publish(&self, name: &str, guest_port: u16) -> Result<(), SbxError> {
        self.checked(name, publish_args(name, guest_port), self.timeout)
            .await
            .map(drop)
    }

    async fn ports(&self, name: &str) -> Result<Vec<PublishedPort>, SbxError> {
        parse_ports(&self.checked(name, ports_args(name), self.timeout).await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn port(host_ip: &str, host_port: u16, sandbox_port: u16) -> PublishedPort {
        PublishedPort {
            host_ip: host_ip.to_string(),
            host_port,
            sandbox_port,
            protocol: "tcp4".to_string(),
        }
    }

    #[test]
    fn create_arguments_include_only_what_was_asked_for() {
        let plain = CreateOptions {
            name: "osh-sbx-a".to_string(),
            kit: "shell".to_string(),
            ..CreateOptions::default()
        };
        assert_eq!(
            create_args(&plain),
            [
                "--no-input",
                "create",
                "--no-progress",
                "--name",
                "osh-sbx-a",
                "shell"
            ]
        );
        let sized = CreateOptions {
            cpus: Some(2),
            memory_mib: Some(2048),
            template: Some("my-image:1".to_string()),
            ..plain
        };
        assert_eq!(
            create_args(&sized),
            [
                "--no-input",
                "create",
                "--no-progress",
                "--name",
                "osh-sbx-a",
                "--cpus",
                "2",
                "--memory",
                "2048m",
                "--template",
                "my-image:1",
                "shell"
            ]
        );
    }

    #[test]
    fn lifecycle_arguments() {
        assert_eq!(start_args("n"), ["--no-input", "run", "-d", "--name", "n"]);
        assert_eq!(stop_args("n"), ["--no-input", "stop", "n"]);
        assert_eq!(remove_args("n"), ["--no-input", "rm", "--force", "n"]);
        assert_eq!(list_args(), ["--no-input", "ls", "--format", "json"]);
        assert_eq!(
            inspect_args("n"),
            ["--no-input", "inspect", "n", "--format", "json"]
        );
        assert_eq!(
            publish_args("n", 7443),
            ["--no-input", "port", "publish", "n", "7443"]
        );
        assert_eq!(
            ports_args("n"),
            ["--no-input", "port", "ls", "n", "--format", "json"]
        );
    }

    #[test]
    fn exec_and_copy_arguments_keep_the_command_last() {
        let argv = vec![
            "sh".to_string(),
            "-c".to_string(),
            "echo --user root".to_string(),
        ];
        let command = exec_args("n", "root", &argv);
        assert_eq!(
            command[..6],
            ["--no-input", "exec", "--no-progress", "--user", "root", "n"]
        );
        assert_eq!(command[6..], argv[..]);
        assert_eq!(
            copy_args(Path::new("/tmp/stage"), "n", "/tmp/dest"),
            ["--no-input", "cp", "/tmp/stage", "n:/tmp/dest"]
        );
    }

    #[test]
    fn parses_the_sbx_ls_json() {
        let listing = parse_list(
            r#"[{"name":"osh-sbx-a","id":"i1","agent":"shell","status":"running",
                 "ports":[{"host_ip":"127.0.0.1","host_port":32772,"sandbox_port":7443,"protocol":"tcp4"}],
                 "detached":true},
                {"name":"spike1","id":"i2","status":"stopped"},
                {"name":"odd","id":"i3","status":"paused"}]"#,
        )
        .unwrap();
        assert_eq!(listing.len(), 3);
        assert_eq!(listing[0].state, SbxState::Running);
        assert_eq!(listing[1].state, SbxState::Stopped);
        assert_eq!(listing[2].state, SbxState::Other);
        assert!(matches!(parse_list("{"), Err(SbxError::Parse(_))));
    }

    #[test]
    fn empty_and_null_listings_are_empty() {
        for text in ["", "  \n", "null", "[]"] {
            assert!(parse_list(text).unwrap().is_empty(), "{text:?}");
            assert!(parse_ports(text).unwrap().is_empty(), "{text:?}");
        }
        assert!(parse_ports("No published ports\n").unwrap().is_empty());
        assert!(matches!(parse_ports("[{"), Err(SbxError::Parse(_))));
    }

    #[test]
    fn parses_inspect_output() {
        let inspect = parse_inspect(
            r#"{"id":"bd7e","name":"n","agent":"shell","state":"running","uptime":"29s",
                "image":"sandbox-kit-assembled:91a3","image_digest":"sha256:bcc1",
                "ports":["127.0.0.1:32768->9999/tcp4"],"sessions":0}"#,
        )
        .unwrap();
        assert_eq!(inspect.id, "bd7e");
        assert_eq!(inspect.state, SbxState::Running);
        assert_eq!(inspect.image_digest, "sha256:bcc1");
    }

    #[test]
    fn a_published_port_on_another_address_is_ignored() {
        let ports = vec![
            port("0.0.0.0", 40000, 7443),
            port("::1", 40001, 7443),
            port("127.0.0.1", 40002, 8080),
            port("127.0.0.1", 40003, 7443),
        ];
        assert_eq!(host_port_for(&ports, 7443), Some(40003));
        assert_eq!(host_port_for(&ports, 9), None);
    }

    #[test]
    fn inactive_and_missing_host_ports_are_not_usable() {
        assert_eq!(host_port_for(&[port("127.0.0.1", 0, 7443)], 7443), None);
        assert_eq!(host_port_for(&[], 7443), None);
        let udp = PublishedPort {
            protocol: "udp4".to_string(),
            ..port("127.0.0.1", 5, 7443)
        };
        assert_eq!(host_port_for(&[udp], 7443), None);
    }

    #[test]
    fn error_messages_drop_hints_and_are_bounded() {
        assert_eq!(
            clean_message("error: sandbox 'x' not found\n  try: sbx ls\n"),
            "sandbox 'x' not found"
        );
        assert_eq!(
            clean_message("info: \"shell\" now ships as a kit\nerror: boom\n"),
            "boom"
        );
        let long = format!("error: {}", "x".repeat(1000));
        let cleaned = clean_message(&long);
        assert!(cleaned.len() < 410, "{}", cleaned.len());
        assert!(cleaned.ends_with("..."));
    }

    #[test]
    fn failures_map_to_errors_and_statuses() {
        let not_found = classify("n", 1, "error: sandbox 'n' not found\n  try: sbx ls");
        assert_eq!(not_found, SbxError::NotFound("n".to_string()));
        assert_eq!(Status::from(not_found).code(), tonic::Code::NotFound);

        let exists = classify("n", 1, "error: sandbox 'n' already exists; connect to it");
        assert_eq!(Status::from(exists).code(), tonic::Code::AlreadyExists);

        for text in [
            "error: not signed in to Docker\n  try: sbx login",
            "error: global network policy has not been initialized\n  try: sbx policy init <allow-all|balanced|deny-all>",
        ] {
            let error = classify("n", 1, text);
            assert!(matches!(error, SbxError::Unavailable(_)), "{text}");
            assert_eq!(Status::from(error).code(), tonic::Code::Unavailable);
        }

        let other = classify("n", 3, "error: disk full");
        assert_eq!(
            other,
            SbxError::Failed {
                code: 3,
                message: "disk full".to_string()
            }
        );
        assert_eq!(Status::from(other).code(), tonic::Code::Internal);
    }

    #[test]
    fn timeouts_map_to_deadline_exceeded() {
        let status = Status::from(SbxError::Timeout(Duration::from_secs(5)));
        assert_eq!(status.code(), tonic::Code::DeadlineExceeded);
    }

    #[test]
    fn only_sbx_own_failures_fail_an_exec() {
        assert!(is_sbx_failure(
            "error: sandbox 'n' not found\n  try: sbx ls"
        ));
        assert!(!is_sbx_failure("cat: /nope: No such file or directory"));
        assert!(!is_sbx_failure(
            "error: something the guest command printed"
        ));
    }

    /// A stand-in `sbx` that answers from a shell script.
    fn script_sbx(body: &str, timeout: Duration) -> (tempfile::TempDir, SbxCli) {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sbx");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        (dir, SbxCli::new(path, timeout))
    }

    #[tokio::test]
    async fn the_cli_runs_sbx_with_no_input_and_parses_its_json() {
        let (dir, cli) = script_sbx(
            &format!(
                "echo \"$@\" >> {log}\n\
                 case \"$2\" in\n\
                   ls) echo '[{{\"name\":\"osh-sbx-a\",\"id\":\"i1\",\"status\":\"running\"}}]' ;;\n\
                   port) echo '[{{\"host_ip\":\"127.0.0.1\",\"host_port\":32772,\"sandbox_port\":7443,\"protocol\":\"tcp4\"}}]' ;;\n\
                 esac",
                log = "\"$0.log\""
            ),
            Duration::from_secs(10),
        );
        let listing = cli.list().await.unwrap();
        assert_eq!(listing.len(), 1);
        assert_eq!(listing[0].state, SbxState::Running);
        let ports = cli.ports("osh-sbx-a").await.unwrap();
        assert_eq!(host_port_for(&ports, 7443), Some(32772));
        cli.stop("osh-sbx-a").await.unwrap();
        let log = std::fs::read_to_string(dir.path().join("sbx.log")).unwrap();
        assert!(log.contains("--no-input ls --format json"), "{log}");
        assert!(
            log.contains("--no-input port ls osh-sbx-a --format json"),
            "{log}"
        );
        assert!(log.contains("--no-input stop osh-sbx-a"), "{log}");
    }

    #[tokio::test]
    async fn the_cli_maps_a_failed_command_and_keeps_a_guest_failure_apart() {
        let (_dir, cli) = script_sbx(
            "case \"$2\" in\n\
               stop) echo \"error: sandbox 'n' not found\" >&2; echo '  try: sbx ls' >&2; exit 1 ;;\n\
               create) echo 'error: global network policy has not been initialized' >&2; exit 1 ;;\n\
               exec) echo 'cat: /nope: No such file or directory' >&2; exit 1 ;;\n\
             esac",
            Duration::from_secs(10),
        );
        assert_eq!(
            cli.stop("n").await,
            Err(SbxError::NotFound("n".to_string()))
        );
        let created = cli
            .create(&CreateOptions {
                name: "n".to_string(),
                kit: "shell".to_string(),
                ..CreateOptions::default()
            })
            .await;
        assert!(
            matches!(created, Err(SbxError::Unavailable(_))),
            "{created:?}"
        );
        // The guest command's own failure is an output, not an sbx error.
        let output = cli
            .exec("n", "root", &["cat".to_string(), "/nope".to_string()])
            .await
            .unwrap();
        assert_eq!(output.code, 1);
        assert!(output.stderr.contains("No such file"));
    }

    #[tokio::test]
    async fn the_cli_times_out_and_reports_a_missing_binary() {
        let (_dir, cli) = script_sbx("exec sleep 30", Duration::from_millis(200));
        assert_eq!(
            cli.stop("n").await,
            Err(SbxError::Timeout(Duration::from_millis(200)))
        );
        let missing = SbxCli::new(PathBuf::from("/nonexistent/sbx"), Duration::from_secs(1));
        assert!(matches!(
            missing.list().await,
            Err(SbxError::Unavailable(_))
        ));
    }
}
