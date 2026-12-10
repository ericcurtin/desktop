// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Validation of a sandbox request, and its mapping to an sbx create plan.
//!
//! Anything the driver cannot honour is refused, never ignored: a request for
//! a GPU, a bind mount or a custom isolation backend must not quietly run
//! without it.

use std::collections::HashMap;

use openshell_core::proto::compute::v1::DriverSandbox;
use tonic::Status;

use crate::config::{SbxConfig, min_memory_mib};
use crate::names::sbx_name;

/// The workload account of the sbx shell kit.
pub const WORKLOAD_USER: &str = "agent";
pub const WORKLOAD_UID: u32 = 1000;
pub const WORKLOAD_GID: u32 = 1000;

/// What the driver will ask sbx for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatePlan {
    pub id: String,
    pub sbx_name: String,
    pub kit: String,
    pub template: Option<String>,
    pub cpus: Option<u32>,
    pub memory_mib: Option<u64>,
}

/// Validate a request and decide how the microVM is created.
pub fn plan(config: &SbxConfig, sandbox: &DriverSandbox) -> Result<CreatePlan, Status> {
    let spec = sandbox
        .spec
        .as_ref()
        .ok_or_else(|| Status::invalid_argument("sandbox spec is required"))?;
    let name = sbx_name(&config.name_prefix, &sandbox.id)?;

    openshell_core::resource_admission::check_sandbox_driver_config(
        config.allow_driver_config,
        sandbox,
    )?;
    let template = spec.template.as_ref();
    if template
        .and_then(|template| template.driver_config.as_ref())
        .is_some_and(|driver_config| !driver_config.fields.is_empty())
    {
        return Err(Status::invalid_argument(
            "the sbx driver has no driver_config keys; remove driver_config from the request",
        ));
    }
    if spec
        .resource_requirements
        .as_ref()
        .is_some_and(|r| r.gpu.is_some())
    {
        return Err(Status::failed_precondition(
            "sbx sandboxes do not support GPUs",
        ));
    }
    if spec.isolation_backend.is_some() {
        return Err(Status::failed_precondition(
            "sbx sandboxes run the built-in isolation backend; an external isolation backend is not supported",
        ));
    }
    if let Some(template) = template {
        if !template.agent_socket_path.is_empty() {
            return Err(Status::failed_precondition(
                "sbx sandboxes do not support template.agent_socket_path",
            ));
        }
        if template.platform_config.is_some() {
            return Err(Status::failed_precondition(
                "sbx sandboxes do not support template.platform_config",
            ));
        }
        if template.user_namespaces == Some(true) {
            return Err(Status::failed_precondition(
                "sbx sandboxes do not support user namespaces; the microVM is the isolation boundary",
            ));
        }
    }
    if let Some(identity) = spec.workload_identity.as_ref() {
        check_identity_selector("run_as_user", &identity.user, WORKLOAD_USER, WORKLOAD_UID)?;
        check_identity_selector("run_as_group", &identity.group, WORKLOAD_USER, WORKLOAD_GID)?;
    }

    let image = template.map_or("", |template| template.image.trim());
    let image_template = resolve_template(config, image)?;

    let resources = template.and_then(|template| template.resources.as_ref());
    let cpus = match resources
        .map(|r| r.cpu_limit.trim())
        .filter(|v| !v.is_empty())
    {
        Some(limit) => Some(cpu_limit(limit).map_err(Status::invalid_argument)?),
        None => config.cpus,
    };
    let memory_mib = match resources
        .map(|r| r.memory_limit.trim())
        .filter(|v| !v.is_empty())
    {
        Some(limit) => Some(memory_limit_mib(limit).map_err(Status::invalid_argument)?),
        None => config.memory_mib,
    };

    Ok(CreatePlan {
        id: sandbox.id.clone(),
        sbx_name: name,
        kit: config.kit.clone(),
        template: image_template,
        cpus,
        memory_mib,
    })
}

fn resolve_template(config: &SbxConfig, image: &str) -> Result<Option<String>, Status> {
    if image.is_empty() || image == config.default_image() {
        return Ok(config.template.clone());
    }
    if config.allow_image_override {
        return Ok(Some(image.to_string()));
    }
    Err(Status::failed_precondition(format!(
        "image {image:?} is not allowed: the sbx driver runs the {:?} kit image; set allow_image_override to permit others",
        config.kit
    )))
}

fn check_identity_selector(
    field: &str,
    selector: &str,
    name: &str,
    numeric: u32,
) -> Result<(), Status> {
    if selector.is_empty() || selector == name || selector.parse::<u32>() == Ok(numeric) {
        return Ok(());
    }
    Err(Status::failed_precondition(format!(
        "{field} {selector:?} conflicts with the sbx workload identity {name} ({numeric}); omit the selector or request the driver-owned identity"
    )))
}

/// Environment of the workload: the template's, overridden by the spec's.
pub fn merged_environment(sandbox: &DriverSandbox) -> HashMap<String, String> {
    let mut environment = sandbox
        .spec
        .as_ref()
        .and_then(|spec| spec.template.as_ref())
        .map_or_else(HashMap::new, |template| template.environment.clone());
    if let Some(spec) = sandbox.spec.as_ref() {
        environment.extend(spec.environment.clone());
    }
    environment
}

/// A CPU limit in Kubernetes notation. sbx sizes a microVM in whole vCPUs.
pub fn cpu_limit(quantity: &str) -> Result<u32, String> {
    let millis = parse_millis(quantity)
        .ok_or_else(|| format!("cpu_limit {quantity:?} is not a CPU quantity"))?;
    if millis == 0 || millis % 1000 != 0 {
        return Err(format!(
            "cpu_limit {quantity:?} is not a whole number of CPUs; sbx sizes a sandbox in whole vCPUs"
        ));
    }
    u32::try_from(millis / 1000).map_err(|_| format!("cpu_limit {quantity:?} is too large"))
}

fn parse_millis(quantity: &str) -> Option<u64> {
    if let Some(milli) = quantity.strip_suffix('m') {
        return milli.parse::<u64>().ok();
    }
    if let Some((whole, fraction)) = quantity.split_once('.') {
        let whole: u64 = whole.parse().ok()?;
        if fraction.is_empty() || !fraction.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let digits: String = fraction.chars().take(3).collect();
        let scaled: u64 = format!("{digits:0<3}").parse().ok()?;
        let beyond = fraction.len() > 3 && fraction[3..].bytes().any(|b| b != b'0');
        return (!beyond).then(|| whole * 1000 + scaled);
    }
    quantity.parse::<u64>().ok().map(|cpus| cpus * 1000)
}

/// A memory limit in Kubernetes or sbx notation, as whole MiB.
pub fn memory_limit_mib(quantity: &str) -> Result<u64, String> {
    let bytes = parse_bytes(quantity)
        .ok_or_else(|| format!("memory limit {quantity:?} is not a memory quantity"))?;
    let mib = bytes.div_ceil(1024 * 1024);
    if mib < min_memory_mib() {
        return Err(format!(
            "memory limit {quantity:?} is below the {} MiB sbx needs",
            min_memory_mib()
        ));
    }
    Ok(mib)
}

fn parse_bytes(quantity: &str) -> Option<u64> {
    const UNITS: [(&str, u64); 16] = [
        ("Ki", 1 << 10),
        ("Mi", 1 << 20),
        ("Gi", 1 << 30),
        ("Ti", 1 << 40),
        ("KiB", 1 << 10),
        ("MiB", 1 << 20),
        ("GiB", 1 << 30),
        ("TiB", 1 << 40),
        ("K", 1_000),
        ("M", 1_000_000),
        ("G", 1_000_000_000),
        ("T", 1_000_000_000_000),
        ("k", 1 << 10),
        ("m", 1 << 20),
        ("g", 1 << 30),
        ("t", 1 << 40),
    ];
    let split = quantity
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(quantity.len());
    if split == 0 {
        return None;
    }
    let (digits, unit) = quantity.split_at(split);
    if unit.is_empty() {
        return digits.parse().ok();
    }
    let value: u64 = digits.parse().ok()?;
    UNITS
        .iter()
        .find(|(suffix, _)| *suffix == unit)
        .and_then(|(_, factor)| value.checked_mul(*factor))
}

#[cfg(test)]
mod tests {
    use openshell_core::proto::compute::v1::{
        DriverResourceRequirements, DriverSandboxSpec, DriverSandboxTemplate,
        GpuResourceRequirements, IsolationBackendRegistration, ResourceRequirements,
        WorkloadIdentityRequest,
    };

    use super::*;

    const ID: &str = "0d8e6c52-5d0f-4a39-8f3a-6c3a2f0f6a11";

    fn sandbox(edit: impl FnOnce(&mut DriverSandboxSpec)) -> DriverSandbox {
        let mut spec = DriverSandboxSpec::default();
        edit(&mut spec);
        DriverSandbox {
            id: ID.to_string(),
            name: "demo".to_string(),
            spec: Some(spec),
            ..Default::default()
        }
    }

    fn template(spec: &mut DriverSandboxSpec) -> &mut DriverSandboxTemplate {
        spec.template.get_or_insert_with(Default::default)
    }

    fn refused(config: &SbxConfig, sandbox: &DriverSandbox) -> Status {
        plan(config, sandbox).unwrap_err()
    }

    #[test]
    fn a_plain_request_maps_to_the_kit_defaults() {
        let plan = plan(&SbxConfig::default(), &sandbox(|_| {})).unwrap();
        assert_eq!(plan.sbx_name, format!("osh-sbx-{ID}"));
        assert_eq!(plan.kit, "shell");
        assert_eq!(plan.template, None);
        assert_eq!((plan.cpus, plan.memory_mib), (None, None));
    }

    #[test]
    fn a_request_without_a_spec_or_with_an_unnameable_id_is_invalid() {
        let config = SbxConfig::default();
        let bare = DriverSandbox {
            id: ID.to_string(),
            ..Default::default()
        };
        assert_eq!(refused(&config, &bare).code(), tonic::Code::InvalidArgument);
        let mut odd = sandbox(|_| {});
        odd.id = "a/b".to_string();
        assert_eq!(refused(&config, &odd).code(), tonic::Code::InvalidArgument);
    }

    #[test]
    fn unsupported_requests_are_refused_not_ignored() {
        let config = SbxConfig::default();
        let gpu = sandbox(|spec| {
            spec.resource_requirements = Some(ResourceRequirements {
                gpu: Some(GpuResourceRequirements { count: Some(1) }),
            });
        });
        assert!(refused(&config, &gpu).message().contains("GPU"));

        let backend = sandbox(|spec| {
            spec.isolation_backend = Some(IsolationBackendRegistration {
                name: "custom".to_string(),
                endpoint: None,
            });
        });
        assert!(
            refused(&config, &backend)
                .message()
                .contains("isolation backend")
        );

        let socket =
            sandbox(|spec| template(spec).agent_socket_path = "/run/agent.sock".to_string());
        assert!(
            refused(&config, &socket)
                .message()
                .contains("agent_socket_path")
        );

        let platform = sandbox(|spec| {
            template(spec).platform_config = Some(prost_types::Struct::default());
        });
        assert!(
            refused(&config, &platform)
                .message()
                .contains("platform_config")
        );

        let userns = sandbox(|spec| template(spec).user_namespaces = Some(true));
        assert!(
            refused(&config, &userns)
                .message()
                .contains("user namespaces")
        );
    }

    #[test]
    fn user_namespaces_false_is_a_no_op() {
        let request = sandbox(|spec| template(spec).user_namespaces = Some(false));
        plan(&SbxConfig::default(), &request).unwrap();
    }

    #[test]
    fn identity_selectors_may_only_name_the_driver_account() {
        let config = SbxConfig::default();
        let with = |user: &str, group: &str| {
            sandbox(|spec| {
                spec.workload_identity = Some(WorkloadIdentityRequest {
                    user: user.to_string(),
                    group: group.to_string(),
                });
            })
        };
        for (user, group) in [
            ("", ""),
            ("agent", "agent"),
            ("1000", "1000"),
            ("agent", ""),
        ] {
            plan(&config, &with(user, group)).unwrap();
        }
        for (user, group) in [("root", ""), ("0", ""), ("", "docker"), ("sandbox", "")] {
            assert_eq!(
                refused(&config, &with(user, group)).code(),
                tonic::Code::FailedPrecondition,
                "{user}:{group}"
            );
        }
    }

    #[test]
    fn caller_driver_config_needs_admission_and_has_no_keys() {
        let with_config = sandbox(|spec| {
            template(spec).driver_config = Some(prost_types::Struct {
                fields: std::iter::once((
                    "mounts".to_string(),
                    prost_types::Value {
                        kind: Some(prost_types::value::Kind::BoolValue(true)),
                    },
                ))
                .collect(),
            });
        });
        let mut config = SbxConfig::default();
        assert_eq!(
            refused(&config, &with_config).code(),
            tonic::Code::FailedPrecondition
        );
        config.allow_driver_config = true;
        let error = refused(&config, &with_config);
        assert_eq!(error.code(), tonic::Code::InvalidArgument);
        assert!(error.message().contains("no driver_config keys"));
        let empty =
            sandbox(|spec| template(spec).driver_config = Some(prost_types::Struct::default()));
        plan(&SbxConfig::default(), &empty).unwrap();
    }

    #[test]
    fn images_follow_the_operator_policy() {
        let named = |image: &str| sandbox(|spec| template(spec).image = image.to_string());
        let mut config = SbxConfig::default();
        assert_eq!(plan(&config, &named("")).unwrap().template, None);
        assert_eq!(plan(&config, &named("shell")).unwrap().template, None);
        let error = refused(&config, &named("ubuntu:24.04"));
        assert_eq!(error.code(), tonic::Code::FailedPrecondition);
        assert!(error.message().contains("allow_image_override"));

        config.allow_image_override = true;
        assert_eq!(
            plan(&config, &named("ubuntu:24.04"))
                .unwrap()
                .template
                .as_deref(),
            Some("ubuntu:24.04")
        );

        config.template = Some("base:1".to_string());
        assert_eq!(
            plan(&config, &named("")).unwrap().template.as_deref(),
            Some("base:1")
        );
        assert_eq!(
            plan(&config, &named("base:1")).unwrap().template.as_deref(),
            Some("base:1")
        );
    }

    #[test]
    fn config_defaults_apply_and_request_limits_override_them() {
        let config = SbxConfig {
            cpus: Some(2),
            memory_mib: Some(2048),
            ..SbxConfig::default()
        };
        let default = plan(&config, &sandbox(|_| {})).unwrap();
        assert_eq!((default.cpus, default.memory_mib), (Some(2), Some(2048)));

        let request = sandbox(|spec| {
            template(spec).resources = Some(DriverResourceRequirements {
                cpu_limit: "4".to_string(),
                memory_limit: "1Gi".to_string(),
                ..Default::default()
            });
        });
        let sized = plan(&config, &request).unwrap();
        assert_eq!((sized.cpus, sized.memory_mib), (Some(4), Some(1024)));

        let fractional = sandbox(|spec| {
            template(spec).resources = Some(DriverResourceRequirements {
                cpu_limit: "500m".to_string(),
                ..Default::default()
            });
        });
        assert!(refused(&config, &fractional).message().contains("whole"));
        let small = sandbox(|spec| {
            template(spec).resources = Some(DriverResourceRequirements {
                memory_limit: "128Mi".to_string(),
                ..Default::default()
            });
        });
        assert_eq!(
            refused(&config, &small).code(),
            tonic::Code::InvalidArgument
        );
    }

    #[test]
    fn cpu_quantities() {
        assert_eq!(cpu_limit("2"), Ok(2));
        assert_eq!(cpu_limit("2000m"), Ok(2));
        assert_eq!(cpu_limit("1.0"), Ok(1));
        for bad in [
            "", "0", "0m", "500m", "1.5", "1.500", "two", "-1", "1.0001", "1e3",
        ] {
            assert!(cpu_limit(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn memory_quantities() {
        assert_eq!(memory_limit_mib("512Mi"), Ok(512));
        assert_eq!(memory_limit_mib("2Gi"), Ok(2048));
        assert_eq!(memory_limit_mib("4g"), Ok(4096));
        assert_eq!(memory_limit_mib("1024m"), Ok(1024));
        assert_eq!(memory_limit_mib("1G"), Ok(954));
        assert_eq!(memory_limit_mib("1073741824"), Ok(1024));
        for bad in [
            "",
            "Gi",
            "1Zi",
            "-1Gi",
            "1.5Gi",
            "256Mi",
            "lots",
            "99999999999999999999Gi",
        ] {
            assert!(memory_limit_mib(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn environment_merges_with_the_spec_winning() {
        let request = sandbox(|spec| {
            template(spec).environment = HashMap::from([
                ("A".to_string(), "template".to_string()),
                ("B".to_string(), "b".to_string()),
            ]);
            spec.environment = HashMap::from([("A".to_string(), "spec".to_string())]);
        });
        let merged = merged_environment(&request);
        assert_eq!(merged["A"], "spec");
        assert_eq!(merged["B"], "b");
        assert!(merged_environment(&DriverSandbox::default()).is_empty());
    }
}
