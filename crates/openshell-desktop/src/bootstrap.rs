// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Zero-config local PKI and sandbox-JWT bootstrap for `openshelld`.
//!
//! When started on a fresh desktop without explicit TLS flags or an existing
//! local PKI bundle, `openshelld` generates the standard local mTLS + JWT
//! layout under `$XDG_STATE_HOME/openshell/tls` (or `OPENSHELL_LOCAL_TLS_DIR`)
//! and installs the client bundle for `openshell` CLI auto-discovery.

use std::path::{Path, PathBuf};

use miette::{IntoDiagnostic, Result, WrapErr};
use openshell_bootstrap::pki::{PkiBundle, generate_pki};
use openshell_core::config::DEFAULT_GATEWAY_NAME;
use openshell_core::paths::{create_dir_restricted, set_file_owner_only};

struct LocalPkiPaths {
    dir: PathBuf,
    ca: PathBuf,
    server_dir: PathBuf,
    server_cert: PathBuf,
    server_key: PathBuf,
    client_dir: PathBuf,
    client_cert: PathBuf,
    client_key: PathBuf,
    jwt_dir: PathBuf,
    jwt_signing: PathBuf,
    jwt_public: PathBuf,
    jwt_kid: PathBuf,
}

impl LocalPkiPaths {
    fn resolve(dir: &Path) -> Self {
        let server_dir = dir.join("server");
        let client_dir = dir.join("client");
        let jwt_dir = dir.join("jwt");
        Self {
            dir: dir.to_path_buf(),
            ca: dir.join("ca.crt"),
            server_cert: server_dir.join("tls.crt"),
            server_key: server_dir.join("tls.key"),
            server_dir,
            client_cert: client_dir.join("tls.crt"),
            client_key: client_dir.join("tls.key"),
            client_dir,
            jwt_signing: jwt_dir.join("signing.pem"),
            jwt_public: jwt_dir.join("public.pem"),
            jwt_kid: jwt_dir.join("kid"),
            jwt_dir,
        }
    }

    fn all_files(&self) -> [&Path; 8] {
        [
            &self.ca,
            &self.server_cert,
            &self.server_key,
            &self.client_cert,
            &self.client_key,
            &self.jwt_signing,
            &self.jwt_public,
            &self.jwt_kid,
        ]
    }
}

/// Ensure a local mTLS + JWT PKI bundle exists before starting the gateway,
/// unless the invocation explicitly opts out of local TLS defaults.
pub fn ensure_local_pki_if_needed(raw_args: &[String]) -> Result<()> {
    if should_skip_bootstrap(raw_args) {
        return Ok(());
    }

    let dir = resolve_local_tls_dir()?;
    let gateway_name = extract_gateway_name(raw_args).unwrap_or(DEFAULT_GATEWAY_NAME);
    ensure_local_pki_in(&dir, gateway_name, true)
}

fn ensure_local_pki_in(dir: &Path, gateway_name: &str, store_cli_bundle: bool) -> Result<()> {
    let paths = LocalPkiPaths::resolve(dir);
    let present = paths
        .all_files()
        .iter()
        .filter(|path| path.is_file())
        .count();

    if present != 0 {
        // Either all 8 files are already present (normal restart) or the state
        // is partial — leave partial-state error reporting to openshell-server.
        return Ok(());
    }

    let bundle = generate_pki(&[])?;
    write_local_pki(&paths, &bundle)?;

    if store_cli_bundle {
        let _ = openshell_bootstrap::mtls::store_pki_bundle(gateway_name, &bundle);
    }

    Ok(())
}

fn write_local_pki(paths: &LocalPkiPaths, bundle: &PkiBundle) -> Result<()> {
    create_dir_restricted(&paths.dir)?;
    create_dir_restricted(&paths.server_dir)?;
    create_dir_restricted(&paths.client_dir)?;
    create_dir_restricted(&paths.jwt_dir)?;

    write_file(&paths.ca, &bundle.ca_cert_pem, false)?;
    write_file(&paths.server_cert, &bundle.server_cert_pem, false)?;
    write_file(&paths.server_key, &bundle.server_key_pem, true)?;
    write_file(&paths.client_cert, &bundle.client_cert_pem, false)?;
    write_file(&paths.client_key, &bundle.client_key_pem, true)?;
    write_file(&paths.jwt_signing, &bundle.jwt_signing_key_pem, true)?;
    write_file(&paths.jwt_public, &bundle.jwt_public_key_pem, false)?;
    write_file(&paths.jwt_kid, &bundle.jwt_key_id, false)?;

    Ok(())
}

fn write_file(path: &Path, contents: &str, owner_only: bool) -> Result<()> {
    std::fs::write(path, contents)
        .into_diagnostic()
        .wrap_err_with(|| format!("write {}", path.display()))?;
    if owner_only {
        set_file_owner_only(path)?;
    }
    Ok(())
}

/// Returns the default local gateway CA certificate path if resolvable.
pub fn local_tls_ca_path() -> Option<PathBuf> {
    resolve_local_tls_dir().ok().map(|dir| dir.join("ca.crt"))
}

fn resolve_local_tls_dir() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("OPENSHELL_LOCAL_TLS_DIR") {
        return Ok(PathBuf::from(path));
    }
    Ok(openshell_core::paths::openshell_state_dir()?.join("tls"))
}

fn should_skip_bootstrap(raw_args: &[String]) -> bool {
    let args = raw_args.get(1..).unwrap_or(&[]);

    if let Some(first) = args.first().map(String::as_str)
        && matches!(
            first,
            "generate-certs" | "config" | "help" | "--help" | "-h" | "--version" | "-V"
        )
    {
        return true;
    }

    if args.iter().any(|arg| {
        matches!(arg.as_str(), "--help" | "-h" | "--version" | "-V")
            || arg == "--disable-tls"
            || arg == "--tls-cert"
            || arg.starts_with("--tls-cert=")
            || arg == "--tls-key"
            || arg.starts_with("--tls-key=")
    }) {
        return true;
    }

    if env_truthy("OPENSHELL_DISABLE_TLS")
        || std::env::var_os("OPENSHELL_TLS_CERT").is_some()
        || std::env::var_os("OPENSHELL_TLS_KEY").is_some()
    {
        return true;
    }

    if let Some(config_path) = resolve_config_path(args)
        && config_disables_or_overrides_tls(&config_path)
    {
        return true;
    }

    false
}

fn env_truthy(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        )
    })
}

fn resolve_config_path(args: &[String]) -> Option<PathBuf> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--config" {
            return iter.next().map(PathBuf::from);
        }
        if let Some(value) = arg.strip_prefix("--config=") {
            return Some(PathBuf::from(value));
        }
    }
    if let Some(path) = std::env::var_os("OPENSHELL_GATEWAY_CONFIG") {
        return Some(PathBuf::from(path));
    }
    openshell_core::paths::openshell_config_dir()
        .ok()
        .map(|dir| dir.join("gateway.toml"))
        .filter(|path| path.is_file())
}

fn config_disables_or_overrides_tls(path: &Path) -> bool {
    let Ok(source) = std::fs::read_to_string(path) else {
        return false;
    };
    let Ok(value) = toml::from_str::<toml::Value>(&source) else {
        return false;
    };
    let Some(gateway) = value
        .get("openshell")
        .and_then(|v| v.get("gateway"))
        .and_then(toml::Value::as_table)
    else {
        return false;
    };
    if gateway
        .get("disable_tls")
        .and_then(toml::Value::as_bool)
        .unwrap_or(false)
    {
        return true;
    }
    gateway.get("tls").is_some()
}

fn extract_gateway_name(raw_args: &[String]) -> Option<&str> {
    let mut iter = raw_args.iter().skip(1);
    while let Some(arg) = iter.next() {
        if arg == "--name" {
            return iter.next().map(String::as_str);
        }
        if let Some(value) = arg.strip_prefix("--name=") {
            return Some(value);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skip_bootstrap_for_subcommands_and_explicit_tls_flags() {
        assert!(should_skip_bootstrap(&[
            "openshelld".into(),
            "--disable-tls".into()
        ]));
        assert!(should_skip_bootstrap(&[
            "openshelld".into(),
            "config".into(),
            "preflight".into()
        ]));
        assert!(should_skip_bootstrap(&[
            "openshelld".into(),
            "generate-certs".into()
        ]));
        assert!(should_skip_bootstrap(&[
            "openshelld".into(),
            "--tls-cert=/etc/tls.crt".into()
        ]));
        assert!(should_skip_bootstrap(&[
            "openshelld".into(),
            "--help".into()
        ]));
    }

    #[test]
    fn generates_complete_pki_and_jwt_bundle_once() {
        let dir = tempfile::tempdir().unwrap();
        let tls_dir = dir.path().join("tls");

        ensure_local_pki_in(&tls_dir, "openshell", false).unwrap();

        let paths = LocalPkiPaths::resolve(&tls_dir);
        for file in paths.all_files() {
            assert!(file.is_file(), "expected {}", file.display());
        }
        let initial_ca = std::fs::read_to_string(&paths.ca).unwrap();

        // Second call must be a no-op and preserve existing material.
        ensure_local_pki_in(&tls_dir, "openshell", false).unwrap();
        assert_eq!(std::fs::read_to_string(&paths.ca).unwrap(), initial_ca);
    }

    #[test]
    fn partial_pki_directory_is_left_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let tls_dir = dir.path().join("tls");
        std::fs::create_dir_all(&tls_dir).unwrap();
        std::fs::write(tls_dir.join("ca.crt"), "partial").unwrap();

        ensure_local_pki_in(&tls_dir, "openshell", false).unwrap();
        assert!(!tls_dir.join("server/tls.crt").exists());
    }
}
