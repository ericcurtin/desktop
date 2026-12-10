// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Driver configuration: the `[openshell.drivers.sbx]` table.
//!
//! The gateway reads `socket_path`, `allow_driver_config` and
//! `resource_admission` from the same table and ignores the rest, so one table
//! holds both the gateway's keys and the driver's own.

use std::path::{Path, PathBuf};
use std::time::Duration;

use openshell_core::resource_admission::{DriverAdmissionConfig, ResourceAdmissionConfig};
use serde::Deserialize;

use crate::names::{DEFAULT_PREFIX, validate_prefix};

pub const DEFAULT_KIT: &str = "shell";
const DEFAULT_COMMAND_TIMEOUT_SECS: u64 = 300;
const DEFAULT_MAX_CONCURRENT_STARTS: usize = 2;
const MIN_MEMORY_MIB: u64 = 512;

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("read {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("parse driver configuration: {0}")]
    Parse(String),
    #[error("invalid driver configuration: {0}")]
    Invalid(String),
}

/// What the driver reads from its table. Unknown keys are rejected so a typo
/// in a security-relevant option never goes unnoticed.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawConfig {
    socket_path: Option<PathBuf>,
    sbx_path: PathBuf,
    name_prefix: String,
    state_dir: Option<PathBuf>,
    grpc_endpoint: String,
    tls_ca: Option<PathBuf>,
    supervisor_path: Option<PathBuf>,
    sandbox_runtime_path: Option<PathBuf>,
    kit: String,
    template: Option<String>,
    allow_image_override: bool,
    cpus: Option<u32>,
    memory: Option<String>,
    command_timeout_secs: u64,
    max_concurrent_starts: usize,
    allow_driver_config: bool,
    resource_admission: ResourceAdmissionConfig,
}

impl Default for RawConfig {
    fn default() -> Self {
        Self {
            socket_path: None,
            sbx_path: PathBuf::from("sbx"),
            name_prefix: DEFAULT_PREFIX.to_string(),
            state_dir: None,
            grpc_endpoint: String::new(),
            tls_ca: None,
            supervisor_path: None,
            sandbox_runtime_path: None,
            kit: DEFAULT_KIT.to_string(),
            template: None,
            allow_image_override: false,
            cpus: None,
            memory: None,
            command_timeout_secs: DEFAULT_COMMAND_TIMEOUT_SECS,
            max_concurrent_starts: DEFAULT_MAX_CONCURRENT_STARTS,
            allow_driver_config: false,
            resource_admission: ResourceAdmissionConfig::default(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SbxConfig {
    /// Unix socket the gateway connects to.
    pub socket_path: Option<PathBuf>,
    /// The `sbx` binary, looked up on `PATH` when relative.
    pub sbx_path: PathBuf,
    /// Only sbx sandboxes with this name prefix are ever touched.
    pub name_prefix: String,
    /// Per-sandbox private state: auth bundles, descriptors and logs.
    pub state_dir: PathBuf,
    /// Gateway endpoint the host supervisors dial.
    pub grpc_endpoint: String,
    /// Gateway CA for an `https://` endpoint.
    pub tls_ca: Option<PathBuf>,
    pub supervisor_path: Option<PathBuf>,
    pub sandbox_runtime_path: Option<PathBuf>,
    /// Kit (or built-in agent) every sandbox is created from.
    pub kit: String,
    /// Image passed to `sbx create --template` for sandboxes that name none.
    pub template: Option<String>,
    /// Whether a request may name its own image (an sbx template).
    pub allow_image_override: bool,
    /// Default vCPUs and memory (`512m`, `4g`); requests override them.
    pub cpus: Option<u32>,
    pub memory_mib: Option<u64>,
    pub command_timeout_secs: u64,
    /// Sandboxes bringing their microVM up at the same time.
    pub max_concurrent_starts: usize,
    pub allow_driver_config: bool,
    pub resource_admission: ResourceAdmissionConfig,
}

impl Default for SbxConfig {
    fn default() -> Self {
        Self::from_raw(RawConfig::default()).expect("the default configuration is valid")
    }
}

impl SbxConfig {
    /// Parse a table holding just the driver's keys.
    pub fn from_table(text: &str) -> Result<Self, ConfigError> {
        let raw: RawConfig =
            toml::from_str(text).map_err(|error| ConfigError::Parse(error.to_string()))?;
        Self::from_raw(raw)
    }

    /// Read a gateway configuration file, or a file holding only the driver
    /// table.
    pub fn from_file(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        let value: toml::Value =
            toml::from_str(&text).map_err(|error| ConfigError::Parse(error.to_string()))?;
        let table = value
            .get("openshell")
            .and_then(|openshell| openshell.get("drivers"))
            .and_then(|drivers| drivers.get("sbx"));
        match table {
            Some(table) => {
                let raw: RawConfig = table
                    .clone()
                    .try_into()
                    .map_err(|error: toml::de::Error| ConfigError::Parse(error.to_string()))?;
                Self::from_raw(raw)
            }
            None if value.get("openshell").is_some() => Self::from_table(""),
            None => Self::from_table(&text),
        }
    }

    fn from_raw(raw: RawConfig) -> Result<Self, ConfigError> {
        validate_prefix(&raw.name_prefix).map_err(ConfigError::Invalid)?;
        if raw.kit.trim().is_empty() {
            return Err(ConfigError::Invalid("kit must not be empty".to_string()));
        }
        if raw.cpus == Some(0) {
            return Err(ConfigError::Invalid(
                "cpus must be at least 1 (leave it unset for sbx's own sizing)".to_string(),
            ));
        }
        if raw.command_timeout_secs == 0 {
            return Err(ConfigError::Invalid(
                "command_timeout_secs must be positive".to_string(),
            ));
        }
        if raw.max_concurrent_starts == 0 {
            return Err(ConfigError::Invalid(
                "max_concurrent_starts must be at least 1".to_string(),
            ));
        }
        let memory_mib = raw
            .memory
            .as_deref()
            .map(|memory| {
                crate::request::memory_limit_mib(memory)
                    .map_err(|error| ConfigError::Invalid(format!("memory: {error}")))
            })
            .transpose()?;
        if let Some(template) = &raw.template
            && template.trim().is_empty()
        {
            return Err(ConfigError::Invalid(
                "template must not be empty".to_string(),
            ));
        }
        raw.resource_admission
            .validate()
            .map_err(ConfigError::Invalid)?;
        Ok(Self {
            socket_path: raw.socket_path,
            sbx_path: raw.sbx_path,
            name_prefix: raw.name_prefix,
            state_dir: raw.state_dir.unwrap_or_else(default_state_dir),
            grpc_endpoint: raw.grpc_endpoint,
            tls_ca: raw.tls_ca,
            supervisor_path: raw.supervisor_path,
            sandbox_runtime_path: raw.sandbox_runtime_path,
            kit: raw.kit,
            template: raw.template,
            allow_image_override: raw.allow_image_override,
            cpus: raw.cpus,
            memory_mib,
            command_timeout_secs: raw.command_timeout_secs,
            max_concurrent_starts: raw.max_concurrent_starts,
            allow_driver_config: raw.allow_driver_config,
            resource_admission: raw.resource_admission,
        })
    }

    pub fn command_timeout(&self) -> Duration {
        Duration::from_secs(self.command_timeout_secs)
    }

    /// The admission policy the gateway computes from the same table.
    pub fn admission(&self) -> DriverAdmissionConfig {
        DriverAdmissionConfig {
            allow_driver_config: self.allow_driver_config,
            resource_admission: self.resource_admission.clone(),
        }
    }

    /// The image reported to the gateway as the driver default.
    pub fn default_image(&self) -> &str {
        self.template.as_deref().unwrap_or(&self.kit)
    }

    /// Check what `preflight` and `serve` need before any sandbox is created.
    pub fn check_ready(&self) -> Result<(), ConfigError> {
        for (key, path) in [
            ("supervisor_path", &self.supervisor_path),
            ("sandbox_runtime_path", &self.sandbox_runtime_path),
        ] {
            match path {
                Some(path) if path.is_file() => {}
                Some(path) => {
                    return Err(ConfigError::Invalid(format!(
                        "{key} {} is not a file",
                        path.display()
                    )));
                }
                None => return Err(ConfigError::Invalid(format!("{key} is not set"))),
            }
        }
        crate::supervisor::host_control_endpoint(&self.grpc_endpoint)
            .map_err(ConfigError::Invalid)?;
        Ok(())
    }
}

fn default_state_dir() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(|home| PathBuf::from(home).join(".local/state"))
                .filter(|path| path.is_absolute())
        })
        .unwrap_or_else(std::env::temp_dir);
    base.join("openshell").join("sbx-driver")
}

/// The smallest memory size sbx accepts, in MiB.
pub const fn min_memory_mib() -> u64 {
    MIN_MEMORY_MIB
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_table_selects_the_defaults() {
        let config = SbxConfig::from_table("").unwrap();
        assert_eq!(config.sbx_path, PathBuf::from("sbx"));
        assert_eq!(config.name_prefix, "osh-sbx-");
        assert_eq!(config.kit, "shell");
        assert_eq!(config.default_image(), "shell");
        assert!(!config.allow_image_override);
        assert!(!config.allow_driver_config);
        assert!(config.resource_admission.enabled);
        assert_eq!(config.cpus, None);
        assert_eq!(config.memory_mib, None);
        assert!(config.state_dir.ends_with("openshell/sbx-driver"));
        assert_eq!(config.command_timeout(), Duration::from_secs(300));
    }

    #[test]
    fn every_documented_key_is_read() {
        let config = SbxConfig::from_table(
            r#"
            socket_path = "/run/sbx.sock"
            sbx_path = "/opt/sbx/bin/sbx"
            name_prefix = "ci-sbx-"
            state_dir = "/var/lib/osh-sbx"
            grpc_endpoint = "https://gateway.internal:8443"
            tls_ca = "/etc/openshell/ca.crt"
            supervisor_path = "/usr/local/bin/openshell-supervisor"
            sandbox_runtime_path = "/usr/local/bin/openshell-sandbox"
            kit = "docker.io/sbx/shell"
            template = "my-template:1"
            allow_image_override = true
            cpus = 2
            memory = "4Gi"
            command_timeout_secs = 60
            max_concurrent_starts = 4
            allow_driver_config = true
            "#,
        )
        .unwrap();
        assert_eq!(config.socket_path, Some(PathBuf::from("/run/sbx.sock")));
        assert_eq!(config.sbx_path, PathBuf::from("/opt/sbx/bin/sbx"));
        assert_eq!(config.name_prefix, "ci-sbx-");
        assert_eq!(config.state_dir, PathBuf::from("/var/lib/osh-sbx"));
        assert_eq!(config.tls_ca, Some(PathBuf::from("/etc/openshell/ca.crt")));
        assert_eq!(config.default_image(), "my-template:1");
        assert!(config.allow_image_override);
        assert_eq!(config.cpus, Some(2));
        assert_eq!(config.memory_mib, Some(4096));
        assert_eq!(config.max_concurrent_starts, 4);
        assert!(config.admission().allow_driver_config);
    }

    #[test]
    fn unknown_keys_are_rejected() {
        let error = SbxConfig::from_table("allow_image_overide = true").unwrap_err();
        assert!(error.to_string().contains("allow_image_overide"), "{error}");
    }

    #[test]
    fn invalid_values_are_rejected() {
        for table in [
            "name_prefix = \"x\"",
            "name_prefix = \"bad prefix\"",
            "kit = \" \"",
            "cpus = 0",
            "memory = \"100m\"",
            "memory = \"lots\"",
            "command_timeout_secs = 0",
            "max_concurrent_starts = 0",
            "template = \"\"",
            "resource_admission = { enabled = true, required_labels = { \"\" = \"x\" } }",
        ] {
            assert!(SbxConfig::from_table(table).is_err(), "{table}");
        }
    }

    #[test]
    fn a_gateway_file_is_read_through_its_driver_table() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gateway.toml");
        std::fs::write(
            &path,
            r#"
            [openshell]
            version = 2
            [openshell.gateway]
            compute_driver = "sbx"
            [openshell.drivers.sbx]
            socket_path = "/run/sbx.sock"
            kit = "docker.io/sbx/shell"
            [openshell.drivers.docker]
            something_else = 1
            "#,
        )
        .unwrap();
        let config = SbxConfig::from_file(&path).unwrap();
        assert_eq!(config.socket_path, Some(PathBuf::from("/run/sbx.sock")));
        assert_eq!(config.kit, "docker.io/sbx/shell");

        std::fs::write(&path, "[openshell]\nversion = 2\n").unwrap();
        assert_eq!(SbxConfig::from_file(&path).unwrap().kit, "shell");

        std::fs::write(&path, "kit = \"plain\"\nsocket_path = \"/s\"\n").unwrap();
        assert_eq!(SbxConfig::from_file(&path).unwrap().kit, "plain");

        assert!(SbxConfig::from_file(&dir.path().join("missing.toml")).is_err());
    }

    #[test]
    fn readiness_needs_the_binaries_and_a_gateway_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let supervisor = dir.path().join("supervisor");
        let runtime = dir.path().join("runtime");
        std::fs::write(&supervisor, "").unwrap();
        std::fs::write(&runtime, "").unwrap();
        let mut config = SbxConfig::default();
        assert!(config.check_ready().is_err());
        config.supervisor_path = Some(supervisor);
        config.sandbox_runtime_path = Some(runtime);
        assert!(
            config
                .check_ready()
                .unwrap_err()
                .to_string()
                .contains("grpc_endpoint")
        );
        config.grpc_endpoint = "http://127.0.0.1:8080".to_string();
        config.check_ready().unwrap();
        config.sandbox_runtime_path = Some(dir.path().join("absent"));
        assert!(config.check_ready().is_err());
    }
}
