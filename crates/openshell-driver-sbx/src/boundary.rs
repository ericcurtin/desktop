// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Provisioning of the authenticated boundary between the host supervisor and
//! the `openshell-sandbox` runtime inside the microVM.
//!
//! One set of driver-owned inputs produces both sides of the protocol, the
//! guest's bootstrap configuration and the host's runtime descriptor, so their
//! identity claims cannot drift apart. There is no lifecycle or wire code
//! here: `openshell-sandbox-backend` and `openshell-sandbox` own the protocol.

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;

use openshell_isolation_interface::contract::{
    BackendError, ProvisioningEvidence, ResolvedWorkloadIdentity,
};
use openshell_sandbox_backend::boundary_protocol::{
    BoundaryConfig, BoundaryListener, GatewayVerificationKey, SandboxRuntimeDescriptor,
    SandboxTlsClientConfig, SandboxTlsServerConfig, SandboxTransport,
};
use serde::Serialize;

use crate::request::{WORKLOAD_GID, WORKLOAD_UID};

/// Where the runtime keeps its private bootstrap material in the guest.
pub const GUEST_STATE_DIR: &str = "/.openshell/state";
/// The guest port the runtime listens on, published to the host through sbx.
pub const GUEST_PORT: u16 = 7443;

pub fn bootstrap_file_name(generation: &str) -> String {
    format!("bootstrap-{generation}.json")
}

pub fn certificate_file_name(generation: &str) -> String {
    format!("sandbox-{generation}.crt")
}

pub fn key_file_name(generation: &str) -> String {
    format!("sandbox-{generation}.key")
}

pub fn guest_bootstrap_path(generation: &str) -> String {
    format!("{GUEST_STATE_DIR}/{}", bootstrap_file_name(generation))
}

pub fn guest_tls_paths(generation: &str) -> SandboxTlsServerConfig {
    SandboxTlsServerConfig {
        certificate_chain_path: PathBuf::from(format!(
            "{GUEST_STATE_DIR}/{}",
            certificate_file_name(generation)
        )),
        private_key_path: PathBuf::from(format!("{GUEST_STATE_DIR}/{}", key_file_name(generation))),
    }
}

/// What this driver can attest about the network around the workload.
///
/// The Docker, Podman and VM drivers attest that the workload has no route
/// out. An sbx microVM has a NIC and a route through the sbx proxy, so the
/// evidence says exactly that instead of claiming a fence.
#[derive(Serialize)]
struct OuterFenceEvidence<'a> {
    generation: &'a str,
    sbx_sandbox_id: &'a str,
    outer_network_fence: &'static str,
}

impl OuterFenceEvidence<'_> {
    const STATEMENT: &'static str = "none (sbx proxy)";

    fn project(&self) -> Result<ProvisioningEvidence, BackendError> {
        if self.generation.is_empty() || self.sbx_sandbox_id.is_empty() {
            return Err(BackendError::Descriptor(
                "sbx provisioning evidence is incomplete".to_string(),
            ));
        }
        let encoded = serde_json::to_vec(self).map_err(|error| {
            BackendError::Descriptor(format!("encode sbx provisioning evidence: {error}"))
        })?;
        let projection =
            ProvisioningEvidence::from_enforcement_evidence(self.generation, &encoded)?;
        projection.validate(self.generation)?;
        Ok(projection)
    }
}

/// Driver-owned inputs that bind one microVM generation to one supervisor.
pub struct SbxBoundarySpec {
    pub boundary_id: String,
    pub generation: String,
    pub session_id: openshell_core::SandboxSessionId,
    pub session_rotation: openshell_core::jwt::SessionRotation,
    pub auth_epoch: openshell_core::jwt::CredentialEpoch,
    pub gateway_id: String,
    pub verification_keys: Vec<GatewayVerificationKey>,
    /// The sbx identity of the microVM and the image it was built from.
    pub sbx_id: String,
    pub image_digest: String,
    /// Loopback port on the host that sbx forwards to [`GUEST_PORT`].
    pub host_port: u16,
    pub supervisor_tls: SandboxTlsClientConfig,
    pub child_env: HashMap<String, String>,
}

/// The guest's protected configuration and the host's matching descriptor.
pub struct SbxBoundaryProvisioning {
    pub boundary_config: BoundaryConfig,
    pub runtime_descriptor: SandboxRuntimeDescriptor,
}

impl SbxBoundarySpec {
    pub fn provision(self) -> Result<SbxBoundaryProvisioning, BackendError> {
        if self.host_port == 0 {
            return Err(BackendError::Descriptor(
                "the runtime port is not published on the host".to_string(),
            ));
        }
        // No supplementary groups: the `sudo` and `docker` groups of the sbx
        // account never reach the workload.
        let workload_identity = ResolvedWorkloadIdentity::new(
            WORKLOAD_UID,
            WORKLOAD_GID,
            Vec::new(),
            "sbx-config".to_string(),
            self.image_digest.clone(),
        )?;
        let resource_claims = BTreeMap::from([
            ("sbx.generation".to_string(), self.generation.clone()),
            ("sbx.image_digest".to_string(), self.image_digest),
            ("sbx.sandbox_id".to_string(), self.sbx_id.clone()),
        ]);
        let provisioning_evidence = OuterFenceEvidence {
            generation: &self.generation,
            sbx_sandbox_id: &self.sbx_id,
            outer_network_fence: OuterFenceEvidence::STATEMENT,
        }
        .project()?;
        let host_address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), self.host_port);
        let sandbox_tls = guest_tls_paths(&self.generation);
        Ok(SbxBoundaryProvisioning {
            boundary_config: BoundaryConfig {
                boundary_id: self.boundary_id.clone(),
                generation: self.generation.clone(),
                session_id: self.session_id,
                session_rotation: self.session_rotation,
                auth_epoch: self.auth_epoch,
                gateway_id: self.gateway_id,
                verification_keys: self.verification_keys,
                // sbx forwards a published port to the guest's NIC address,
                // so a loopback-only listener would be unreachable.
                listener: BoundaryListener::TlsTcp {
                    address: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), GUEST_PORT),
                    tls: sandbox_tls,
                },
                resource_claims: resource_claims.clone(),
                resource_claim_files: BTreeMap::new(),
                workload_identity: workload_identity.clone(),
                provisioning_evidence: provisioning_evidence.clone(),
                child_env: self.child_env,
            },
            runtime_descriptor: SandboxRuntimeDescriptor {
                boundary_id: self.boundary_id,
                generation: self.generation,
                session_id: self.session_id,
                workload_identity,
                transport: SandboxTransport::Tcp {
                    authority: host_address.to_string(),
                    addresses: vec![host_address],
                },
                tls: self.supervisor_tls,
                // The host supervisor is the network broker, so reserved host
                // aliases end at its loopback address.
                host_gateway_ip: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
                resource_claims,
                provisioning_evidence,
            },
        })
    }
}

#[cfg(test)]
pub mod tests {
    use openshell_sandbox_backend::boundary_protocol::generate_sandbox_tls_material;

    use super::*;

    pub fn spec(host_port: u16) -> SbxBoundarySpec {
        let session_id = openshell_core::SandboxSessionId::new();
        let material = generate_sandbox_tls_material(session_id).unwrap();
        SbxBoundarySpec {
            boundary_id: "sandbox-1".to_string(),
            generation: "g0000000000000001".to_string(),
            session_id,
            session_rotation: openshell_core::jwt::SessionRotation::new(1).unwrap(),
            auth_epoch: openshell_core::jwt::CredentialEpoch::new(1).unwrap(),
            gateway_id: "gateway-1".to_string(),
            verification_keys: vec![GatewayVerificationKey {
                key_id: "key-1".to_string(),
                public_key_pem: "public-key".to_string(),
            }],
            sbx_id: "bd7e6bc8-7d70-49bd-af62-5c458fc2fb78".to_string(),
            image_digest: "sha256:bcc1".to_string(),
            host_port,
            supervisor_tls: SandboxTlsClientConfig {
                server_name: material.server_name,
                trust_anchor_pem: material.trust_anchor_pem,
            },
            child_env: HashMap::from([("A".to_string(), "b".to_string())]),
        }
    }

    #[test]
    fn the_host_dials_the_published_loopback_port_and_the_guest_listens_on_all_addresses() {
        let provisioned = spec(40123).provision().unwrap();
        match &provisioned.runtime_descriptor.transport {
            SandboxTransport::Tcp {
                authority,
                addresses,
            } => {
                assert_eq!(authority, "127.0.0.1:40123");
                assert_eq!(
                    addresses,
                    &["127.0.0.1:40123".parse::<SocketAddr>().unwrap()]
                );
            }
            other => panic!("unexpected transport {other:?}"),
        }
        provisioned.runtime_descriptor.transport.validate().unwrap();
        match &provisioned.boundary_config.listener {
            BoundaryListener::TlsTcp { address, tls } => {
                assert_eq!(address.to_string(), "0.0.0.0:7443");
                assert_eq!(
                    tls.certificate_chain_path,
                    PathBuf::from("/.openshell/state/sandbox-g0000000000000001.crt")
                );
            }
            other => panic!("unexpected listener {other:?}"),
        }
        assert_eq!(
            provisioned.boundary_config.child_env["A"], "b",
            "workload environment travels in the authenticated configuration"
        );
    }

    #[test]
    fn root_and_unpublished_ports_are_refused() {
        assert!(spec(0).provision().is_err());
        let mut no_id = spec(40000);
        no_id.sbx_id.clear();
        assert!(no_id.provision().is_err());
        let mut no_digest = spec(40000);
        no_digest.image_digest = " ".to_string();
        assert!(no_digest.provision().is_err());
    }

    #[test]
    fn the_workload_identity_has_no_supplementary_groups() {
        let identity = spec(40000)
            .provision()
            .unwrap()
            .boundary_config
            .workload_identity;
        assert_eq!((identity.uid, identity.gid), (WORKLOAD_UID, WORKLOAD_GID));
        assert!(identity.supplementary_gids.is_empty());
        assert_eq!(identity.resource_digest, "sha256:bcc1");
    }

    #[test]
    fn both_sides_carry_the_same_claims_and_evidence() {
        let provisioned = spec(40000).provision().unwrap();
        assert_eq!(
            provisioned.boundary_config.resource_claims,
            provisioned.runtime_descriptor.resource_claims
        );
        assert_eq!(
            provisioned.runtime_descriptor.resource_claims["sbx.generation"],
            "g0000000000000001"
        );
        assert_eq!(
            provisioned.runtime_descriptor.resource_claims["sbx.sandbox_id"],
            "bd7e6bc8-7d70-49bd-af62-5c458fc2fb78"
        );
        assert_eq!(
            provisioned.boundary_config.provisioning_evidence,
            provisioned.runtime_descriptor.provisioning_evidence
        );
        provisioned
            .runtime_descriptor
            .provisioning_evidence
            .validate("g0000000000000001")
            .unwrap();
        assert!(
            provisioned
                .runtime_descriptor
                .provisioning_evidence
                .validate("another-generation")
                .is_err()
        );
        assert_eq!(
            provisioned.runtime_descriptor.host_gateway_ip,
            Some(IpAddr::V4(Ipv4Addr::LOCALHOST))
        );
    }

    #[test]
    fn evidence_states_that_there_is_no_outer_fence() {
        let evidence = serde_json::to_string(&OuterFenceEvidence {
            generation: "g1",
            sbx_sandbox_id: "id",
            outer_network_fence: OuterFenceEvidence::STATEMENT,
        })
        .unwrap();
        assert!(evidence.contains("none (sbx proxy)"), "{evidence}");
        let different = OuterFenceEvidence {
            generation: "g1",
            sbx_sandbox_id: "other",
            outer_network_fence: OuterFenceEvidence::STATEMENT,
        };
        let same = OuterFenceEvidence {
            generation: "g1",
            sbx_sandbox_id: "id",
            outer_network_fence: OuterFenceEvidence::STATEMENT,
        };
        assert_ne!(same.project().unwrap(), different.project().unwrap());
        assert!(
            OuterFenceEvidence {
                generation: "",
                sbx_sandbox_id: "id",
                outer_network_fence: OuterFenceEvidence::STATEMENT,
            }
            .project()
            .is_err()
        );
    }

    #[test]
    fn staged_file_names_match_the_guest_paths() {
        let generation = "g1";
        assert_eq!(
            guest_bootstrap_path(generation),
            format!("{GUEST_STATE_DIR}/{}", bootstrap_file_name(generation))
        );
        let tls = guest_tls_paths(generation);
        assert!(
            tls.certificate_chain_path
                .ends_with(certificate_file_name(generation))
        );
        assert!(tls.private_key_path.ends_with(key_file_name(generation)));
    }
}
