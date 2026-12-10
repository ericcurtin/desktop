// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Operations inside one sbx microVM, all through `sbx exec` and `sbx cp`.
//!
//! The scripts are generated here from validated tokens only, so nothing from
//! a request can reach a shell.

use std::fs;
use std::io::Read as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::Path;

use sha2::{Digest as _, Sha256};
use tonic::Status;

use crate::boundary::{GUEST_PORT, GUEST_STATE_DIR};
use crate::sbx::{ExecOutput, Sbx, SbxError};

/// Where the trusted runtime lives in the guest.
pub const RUNTIME_PATH: &str = "/opt/openshell/bin/openshell-sandbox";
const UPLOAD_PATH: &str = "/tmp/openshell-sandbox.upload";
const STAGE_PREFIX: &str = "/tmp/openshell-stage-";
pub const WORKSPACE: &str = "/sandbox";
const CA_ROOT: &str = openshell_sandbox_backend::SUPERVISOR_CA_RUNTIME_ROOT;
const CA_DIR: &str = openshell_sandbox_backend::SUPERVISOR_CA_RUNTIME_DIR;
const RUNTIME_LOG: &str = "/var/log/openshell-sandbox.log";
const LISTEN_ATTEMPTS: u32 = 240;
const LOG_TAIL_LINES: u32 = 20;

/// Accept only what is safe to place in a shell word.
pub fn token<'a>(value: &'a str, what: &str) -> Result<&'a str, Status> {
    let safe = !value.is_empty()
        && value.len() <= 96
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '=' | ',' | ':'));
    if safe {
        Ok(value)
    } else {
        Err(Status::invalid_argument(format!(
            "{what} {value:?} contains characters that are not allowed"
        )))
    }
}

fn sh(script: String) -> Vec<String> {
    vec!["sh".to_string(), "-c".to_string(), script]
}

/// Copy the staged files into the private state directory with the workload
/// account as owner, remove earlier generations' material, and give the
/// runtime what the VM driver's guest init gives it: a workspace, a directory
/// for the interception CA (`/run` is memory-backed in an sbx guest) and an
/// unprivileged DNS relay port.
pub fn stage_script(generation: &str, uid: u32, gid: u32) -> Result<Vec<String>, Status> {
    token(generation, "generation")?;
    Ok(sh(format!(
        "set -eu; umask 077; \
         install -d -m 0755 -o 0 -g 0 /.openshell; \
         install -d -m 0700 -o {uid} -g {gid} {GUEST_STATE_DIR}; \
         rm -f {GUEST_STATE_DIR}/bootstrap-* {GUEST_STATE_DIR}/sandbox-*; \
         for f in {STAGE_PREFIX}{generation}/*; do \
             install -m 0600 -o {uid} -g {gid} \"$f\" \"{GUEST_STATE_DIR}/$(basename \"$f\")\"; \
         done; \
         rm -rf {STAGE_PREFIX}{generation}; \
         install -d -m 0755 -o {uid} -g {gid} {WORKSPACE}; \
         install -d -m 0755 -o 0 -g 0 {CA_ROOT}; \
         install -d -m 0755 -o {uid} -g {gid} {CA_DIR}; \
         echo 0 > /proc/sys/net/ipv4/ip_unprivileged_port_start"
    )))
}

/// Point the guest resolver at the runtime's loopback DNS relay.
/// `/etc/resolv.conf` is a read-only mount in an sbx guest and the image has
/// no `mount` binary, so a new file is bind-mounted over it with the
/// `mount(2)` call from `python3`.
pub fn resolver_command() -> Vec<String> {
    const LINES: [&str; 7] = [
        "import ctypes, os, sys",
        "libc = ctypes.CDLL(None, use_errno=True)",
        "src = '/run/openshell-resolv.conf'",
        "open(src, 'w').write('nameserver 127.0.0.53\\noptions timeout:2 attempts:2\\n')",
        "os.chmod(src, 0o644)",
        "if libc.mount(src.encode(), b'/etc/resolv.conf', None, 4096, None) != 0:",
        "    sys.exit('bind mount failed: ' + os.strerror(ctypes.get_errno()))",
    ];
    vec!["python3".to_string(), "-c".to_string(), LINES.join("\n")]
}

/// Start the runtime detached. It keeps running after `sbx exec` returns and
/// ends when the microVM stops. The log is private, but the workload inherits
/// the normal umask.
pub fn launch_script(
    generation: &str,
    uid: u32,
    gid: u32,
    log_level: &str,
) -> Result<Vec<String>, Status> {
    token(generation, "generation")?;
    token(log_level, "log level")?;
    Ok(sh(format!(
        "set -eu; (umask 077; : > {RUNTIME_LOG}); umask 022; cd /; \
         env HOME={WORKSPACE} OPENSHELL_LOG_LEVEL={log_level} setsid nohup {RUNTIME_PATH} launch-capability-free \
         {uid} {gid} {GUEST_STATE_DIR}/bootstrap-{generation}.json {WORKSPACE} \
         </dev/null >>{RUNTIME_LOG} 2>&1 &"
    )))
}

pub fn listening_script(port: u16, attempts: u32) -> Vec<String> {
    sh(format!(
        "i=0; while [ $i -lt {attempts} ]; do \
             if grep -Eq ':{port:04X} [0-9A-Fa-f:]+ 0A ' /proc/net/tcp /proc/net/tcp6 2>/dev/null; then exit 0; fi; \
             i=$((i+1)); sleep 0.5; \
         done; exit 1"
    ))
}

fn file_digest(path: &Path) -> std::io::Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; 1 << 20];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .fold(String::new(), |mut hex, byte| {
            use std::fmt::Write as _;
            let _ = write!(hex, "{byte:02x}");
            hex
        }))
}

/// Files for one generation, staged in a private host directory that is
/// removed as soon as they are copied (or the value is dropped).
pub struct StagedFiles {
    dir: tempfile::TempDir,
}

impl StagedFiles {
    /// `base` is the driver's private state directory.
    pub fn new(base: &Path, files: &[(String, Vec<u8>)]) -> Result<Self, Status> {
        use std::io::Write as _;
        let internal = |what: &str, error: std::io::Error| {
            Status::internal(format!("stage bootstrap files: {what}: {error}"))
        };
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(base)
            .map_err(|error| internal("create directory", error))?;
        let dir = tempfile::Builder::new()
            .prefix("stage-")
            .tempdir_in(base)
            .map_err(|error| internal("create directory", error))?;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))
            .map_err(|error| internal("restrict directory", error))?;
        for (name, contents) in files {
            token(name, "staged file name")?;
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(dir.path().join(name))
                .map_err(|error| internal("create file", error))?;
            file.write_all(contents)
                .map_err(|error| internal("write file", error))?;
        }
        Ok(Self { dir })
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }
}

/// One guest, addressed by its sbx name.
pub struct Guest<'a> {
    sbx: &'a dyn Sbx,
    name: &'a str,
}

impl<'a> Guest<'a> {
    pub fn new(sbx: &'a dyn Sbx, name: &'a str) -> Self {
        Self { sbx, name }
    }

    async fn root(&self, argv: &[String]) -> Result<ExecOutput, SbxError> {
        self.sbx.exec(self.name, "root", argv).await
    }

    async fn root_checked(&self, what: &str, argv: &[String]) -> Result<ExecOutput, Status> {
        let output = self.root(argv).await?;
        if output.success() {
            Ok(output)
        } else {
            Err(Status::failed_precondition(format!(
                "{what} failed in the sandbox (exit {}): {}",
                output.code,
                output.describe()
            )))
        }
    }

    /// Install the runtime binary unless the same bytes are already there.
    /// Returns whether a copy was made.
    pub async fn ensure_runtime(&self, local: &Path) -> Result<bool, Status> {
        let wanted = {
            let owned = local.to_path_buf();
            tokio::task::spawn_blocking(move || file_digest(&owned))
                .await
                .map_err(|error| Status::internal(format!("hash task failed: {error}")))?
                .map_err(|error| {
                    Status::failed_precondition(format!(
                        "read the sandbox runtime {}: {error}",
                        local.display()
                    ))
                })?
        };
        let installed = self
            .root(&["sha256sum".to_string(), RUNTIME_PATH.to_string()])
            .await?;
        if installed.success()
            && installed.stdout.split_whitespace().next() == Some(wanted.as_str())
        {
            return Ok(false);
        }
        self.sbx.copy_in(local, self.name, UPLOAD_PATH).await?;
        self.root_checked(
            "install the sandbox runtime",
            &sh(format!(
                "set -eu; install -D -m 0755 -o 0 -g 0 {UPLOAD_PATH} {RUNTIME_PATH}; rm -f {UPLOAD_PATH}"
            )),
        )
        .await?;
        Ok(true)
    }

    /// Copy the staged files in and place them for the workload account.
    pub async fn stage(
        &self,
        generation: &str,
        uid: u32,
        gid: u32,
        staged: &StagedFiles,
    ) -> Result<(), Status> {
        let script = stage_script(generation, uid, gid)?;
        let dest = format!("{STAGE_PREFIX}{generation}");
        // A directory copied to a path that does not exist becomes that path.
        self.root_checked("clear the staging directory", &sh(format!("rm -rf {dest}")))
            .await?;
        self.sbx.copy_in(staged.path(), self.name, &dest).await?;
        self.root_checked("stage the bootstrap files", &script)
            .await
            .map(drop)
    }

    /// Route the guest resolver to the runtime's relay. Returns whether it
    /// worked; only name resolution in the workload depends on it.
    pub async fn install_resolver(&self) -> bool {
        matches!(self.root(&resolver_command()).await, Ok(output) if output.success())
    }

    pub async fn launch(
        &self,
        generation: &str,
        uid: u32,
        gid: u32,
        log_level: &str,
    ) -> Result<(), Status> {
        let script = launch_script(generation, uid, gid, log_level)?;
        self.root_checked("start the sandbox runtime", &script)
            .await
            .map(drop)
    }

    /// Wait until the runtime accepts connections.
    pub async fn wait_listening(&self) -> Result<(), Status> {
        let output = self
            .root(&listening_script(GUEST_PORT, LISTEN_ATTEMPTS))
            .await?;
        if output.success() {
            return Ok(());
        }
        let tail = self.runtime_log_tail().await;
        Err(Status::unavailable(format!(
            "the sandbox runtime did not start listening on port {GUEST_PORT}{}",
            if tail.is_empty() {
                String::new()
            } else {
                format!("; runtime log: {tail}")
            }
        )))
    }

    pub async fn runtime_log_tail(&self) -> String {
        self.root(&sh(format!("tail -n {LOG_TAIL_LINES} {RUNTIME_LOG} 2>&1")))
            .await
            .map(|output| output.stdout.trim().replace('\n', " | "))
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::FakeSbx;

    const NAME: &str = "osh-sbx-a";

    fn script_text(argv: &[String]) -> &str {
        assert_eq!(&argv[..2], ["sh", "-c"]);
        &argv[2]
    }

    #[test]
    fn tokens_reject_shell_syntax() {
        for good in ["g0000000000000001", "info", "debug,h2=warn", "a.b_c-d:e"] {
            assert_eq!(token(good, "x").unwrap(), good);
        }
        for bad in [
            "",
            "a b",
            "a;b",
            "$(x)",
            "a`b`",
            "a'b",
            "a\"b",
            "a\nb",
            "a&b",
            "a|b",
            "a>b",
            "../x",
            &"a".repeat(97),
        ] {
            assert!(token(bad, "x").is_err(), "{bad:?}");
        }
        assert!(stage_script("g1; reboot", 1000, 1000).is_err());
        assert!(launch_script("g1", 1000, 1000, "info; reboot").is_err());
    }

    #[test]
    fn the_stage_script_hands_files_to_the_workload_account_only() {
        let argv = stage_script("g1", 1000, 1000).unwrap();
        let text = script_text(&argv);
        assert!(text.contains("install -d -m 0700 -o 1000 -g 1000 /.openshell/state"));
        assert!(text.contains("rm -f /.openshell/state/bootstrap-* /.openshell/state/sandbox-*"));
        assert!(text.contains("install -m 0600 -o 1000 -g 1000"));
        assert!(text.contains("rm -rf /tmp/openshell-stage-g1;"));
        assert!(text.contains("ip_unprivileged_port_start"));
        assert!(
            text.contains(
                "install -d -m 0755 -o 1000 -g 1000 /run/openshell-supervisor-ca/material"
            )
        );
    }

    #[test]
    fn the_resolver_override_is_a_bind_mount_not_a_write() {
        let command = resolver_command();
        assert_eq!(&command[..2], ["python3", "-c"]);
        assert!(command[2].contains("nameserver 127.0.0.53"));
        assert!(command[2].contains("libc.mount("));
        assert!(!command[2].contains("open('/etc/resolv.conf'"));
    }

    #[test]
    fn the_launch_script_starts_the_capability_free_runtime_detached() {
        let argv = launch_script("g1", 1000, 1000, "info").unwrap();
        let text = script_text(&argv);
        assert!(text.contains(
            "/opt/openshell/bin/openshell-sandbox launch-capability-free 1000 1000 /.openshell/state/bootstrap-g1.json /sandbox"
        ));
        assert!(text.contains("env HOME=/sandbox OPENSHELL_LOG_LEVEL=info setsid nohup"));
        assert!(text.contains("</dev/null >>/var/log/openshell-sandbox.log 2>&1 &"));
        assert!(text.contains("(umask 077; : > /var/log/openshell-sandbox.log); umask 022"));
    }

    #[test]
    fn the_listening_script_checks_the_listen_state_of_the_port() {
        let argv = listening_script(7443, 10);
        let text = script_text(&argv);
        assert!(text.contains(":1D13 "), "{text}");
        assert!(text.contains(" 0A "));
        assert!(text.contains("-lt 10"));
    }

    #[test]
    fn file_digests_are_sha256_hex() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        fs::write(&path, b"abc").unwrap();
        assert_eq!(
            file_digest(&path).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(file_digest(&dir.path().join("missing")).is_err());
    }

    #[test]
    fn staged_files_are_private_and_removed_on_drop() {
        let base = tempfile::tempdir().unwrap();
        let staged = StagedFiles::new(
            &base.path().join("stage"),
            &[("bootstrap-g1.json".to_string(), b"{}".to_vec())],
        )
        .unwrap();
        let dir = staged.path().to_path_buf();
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let file = dir.join("bootstrap-g1.json");
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(fs::read(&file).unwrap(), b"{}");
        drop(staged);
        assert!(!dir.exists());
        assert!(StagedFiles::new(base.path(), &[("a b".to_string(), vec![])]).is_err());
    }

    #[tokio::test]
    async fn staging_clears_then_copies_then_moves() {
        let sbx = FakeSbx::default();
        sbx.add(NAME, "id", true);
        let base = tempfile::tempdir().unwrap();
        let staged = StagedFiles::new(base.path(), &[("f".to_string(), vec![1])]).unwrap();
        Guest::new(&sbx, NAME)
            .stage("g1", 1000, 1000, &staged)
            .await
            .unwrap();
        let calls = sbx.calls();
        assert_eq!(calls.len(), 3, "{calls:?}");
        assert!(calls[0].contains("rm -rf /tmp/openshell-stage-g1"));
        assert!(calls[1].starts_with("cp "));
        assert!(calls[1].ends_with(&format!("-> {NAME}:/tmp/openshell-stage-g1")));
        assert!(calls[2].contains("install -m 0600"));
    }

    #[tokio::test]
    async fn the_runtime_is_copied_only_when_it_differs() {
        let sbx = FakeSbx::default();
        sbx.add(NAME, "id", true);
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("openshell-sandbox");
        fs::write(&runtime, b"abc").unwrap();
        let guest = Guest::new(&sbx, NAME);

        assert!(guest.ensure_runtime(&runtime).await.unwrap());
        assert!(sbx.calls().iter().any(|call| call.starts_with("cp ")));
        assert!(
            sbx.calls()
                .iter()
                .any(|call| call.contains("install -D -m 0755"))
        );

        sbx.set_exec_result(
            0,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  /opt/openshell/bin/openshell-sandbox\n",
            "",
        );
        let before = sbx.calls().len();
        assert!(!guest.ensure_runtime(&runtime).await.unwrap());
        assert_eq!(sbx.calls().len(), before + 1, "only the digest check ran");
    }

    #[tokio::test]
    async fn the_runtime_binary_must_be_readable() {
        let sbx = FakeSbx::default();
        sbx.add(NAME, "id", true);
        let error = Guest::new(&sbx, NAME)
            .ensure_runtime(Path::new("/nonexistent/openshell-sandbox"))
            .await
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::FailedPrecondition);
        assert!(sbx.calls().is_empty());
    }

    #[tokio::test]
    async fn a_failing_guest_script_is_an_error_with_its_output() {
        let sbx = FakeSbx::default();
        sbx.add(NAME, "id", true);
        sbx.set_exec_result(
            3,
            "",
            "install: cannot create directory: Read-only file system\n",
        );
        let error = Guest::new(&sbx, NAME)
            .launch("g1", 1000, 1000, "info")
            .await
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::FailedPrecondition);
        assert!(error.message().contains("start the sandbox runtime failed"));
        assert!(error.message().contains("Read-only file system"));
    }

    #[tokio::test]
    async fn a_runtime_that_never_listens_is_reported_with_its_log() {
        let sbx = FakeSbx::default();
        sbx.add(NAME, "id", true);
        sbx.set_exec_result(1, "boom: bad bootstrap\n", "");
        let error = Guest::new(&sbx, NAME).wait_listening().await.unwrap_err();
        assert_eq!(error.code(), tonic::Code::Unavailable);
        assert!(
            error.message().contains("boom: bad bootstrap"),
            "{}",
            error.message()
        );
    }

    #[tokio::test]
    async fn the_resolver_install_reports_failure_without_failing_the_launch() {
        let sbx = FakeSbx::default();
        sbx.add(NAME, "id", true);
        let guest = Guest::new(&sbx, NAME);
        assert!(guest.install_resolver().await);
        sbx.set_exec_result(1, "", "bind mount failed");
        assert!(!guest.install_resolver().await);
    }
}
