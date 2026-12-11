// SPDX-License-Identifier: Apache-2.0

//! QEMU fence-evidence schema and scheduler-side validator.

use std::collections::BTreeMap;
use std::net::SocketAddr;

use openshell_sandboxd_backend_interface::{
    EvidenceError, FenceEvidenceValidator, ValidatedFenceEvidence,
};
use openshell_sandboxd_common::boot::GUEST_CONTROL_VSOCK_PORT;
use openshell_sandboxd_common::fence::{FenceError, NetworkFenceEvidence};
use openshell_sandboxd_common::ids::is_valid_instance_id;
use serde::{Deserialize, Serialize};

/// Schema identifier carried in QEMU fence evidence.
pub const FENCE_SCHEMA: &str = "openshell.qemu.fence.v1";

/// QEMU-specific control claims paired with the shared TAP-fence evidence.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QemuFenceEvidence {
    pub schema: String,
    pub network: NetworkFenceEvidence,
    /// Per-instance CID used by host vhost-vsock control.
    pub control_vsock_cid: u32,
    /// Guest-init port reached by the host over `AF_VSOCK`.
    pub control_vsock_port: u32,
    /// The node's graceful-shutdown request is initiated by the host.
    pub host_initiated_control: bool,
}

impl QemuFenceEvidence {
    /// Construct QEMU evidence from the node's verified network fence.
    #[must_use]
    pub fn from_network(network: NetworkFenceEvidence) -> Option<Self> {
        let control_vsock_cid = guest_vsock_cid(&network.instance_id)?;
        Some(Self {
            schema: FENCE_SCHEMA.to_string(),
            network: network.normalized(),
            control_vsock_cid,
            control_vsock_port: GUEST_CONTROL_VSOCK_PORT,
            host_initiated_control: true,
        })
    }

    /// Canonical JSON encoding with sorted egress endpoints.
    #[must_use]
    pub fn canonical_json(&self) -> Vec<u8> {
        let canonical = Self {
            schema: self.schema.clone(),
            network: self.network.normalized(),
            control_vsock_cid: self.control_vsock_cid,
            control_vsock_port: self.control_vsock_port,
            host_initiated_control: self.host_initiated_control,
        };
        serde_json::to_vec(&canonical).unwrap_or_default()
    }

    /// Validate network fencing and the host-only QEMU control channel.
    pub fn check(
        &self,
        generation: &str,
        instance_id: &str,
        supervisor_endpoints: &[SocketAddr],
    ) -> Result<(), FenceError> {
        if self.schema != FENCE_SCHEMA {
            return Err(FenceError::Schema);
        }
        self.network
            .check(generation, instance_id, supervisor_endpoints)?;
        if self.control_vsock_cid != guest_vsock_cid(instance_id).ok_or(FenceError::Binding)? {
            return Err(FenceError::Incomplete("guest control vsock CID"));
        }
        if self.control_vsock_port != GUEST_CONTROL_VSOCK_PORT || !self.host_initiated_control {
            return Err(FenceError::Incomplete("host-initiated guest control vsock"));
        }
        Ok(())
    }
}

/// Stable QEMU guest CID derived from the node-local instance ID.
///
/// The node daemon checks active and pending instances for CID collisions
/// before it admits a new instance. Virtio reserves CIDs 0 through 2 and
/// `u32::MAX`.
#[must_use]
pub fn guest_vsock_cid(instance_id: &str) -> Option<u32> {
    if !is_valid_instance_id(instance_id) {
        return None;
    }
    let value = u64::from_str_radix(instance_id, 16).ok()?;
    let cid_count = u64::from(u32::MAX) - 3;
    u32::try_from(value % cid_count).ok().map(|cid| cid + 3)
}

/// Scheduler-side validator for `openshell.qemu.fence.v1`.
#[derive(Clone, Copy, Debug, Default)]
pub struct QemuEvidenceValidator;

impl FenceEvidenceValidator for QemuEvidenceValidator {
    fn backend_name(&self) -> &'static str {
        crate::BACKEND_NAME
    }

    fn schema(&self) -> &'static str {
        FENCE_SCHEMA
    }

    fn validate(
        &self,
        evidence: &[u8],
        generation: &str,
        instance_id: &str,
        supervisor_endpoints: &[SocketAddr],
    ) -> Result<ValidatedFenceEvidence, EvidenceError> {
        let parsed: QemuFenceEvidence =
            serde_json::from_slice(evidence).map_err(|_| EvidenceError::Malformed)?;
        parsed.check(generation, instance_id, supervisor_endpoints)?;
        let mut resource_claims = BTreeMap::new();
        resource_claims.insert(
            "openshell.node.backend".to_string(),
            crate::BACKEND_NAME.into(),
        );
        resource_claims.insert(
            "openshell.node.name".to_string(),
            parsed.network.node_name.clone(),
        );
        resource_claims.insert(
            "openshell.node.instance_id".to_string(),
            parsed.network.instance_id.clone(),
        );
        resource_claims.insert(
            "openshell.node.tap".to_string(),
            parsed.network.tap_device.clone(),
        );
        resource_claims.insert(
            "openshell.node.ruleset_digest".to_string(),
            parsed.network.ruleset_digest.clone(),
        );
        resource_claims.insert(
            "openshell.node.vsock_cid".to_string(),
            parsed.control_vsock_cid.to_string(),
        );
        Ok(ValidatedFenceEvidence {
            schema: parsed.schema.clone(),
            node_name: parsed.network.node_name.clone(),
            tap_device: parsed.network.tap_device.clone(),
            guest_mac: parsed.network.guest_mac.clone(),
            nft_table: parsed.network.nft_table.clone(),
            ruleset_digest: parsed.network.ruleset_digest.clone(),
            canonical_bytes: parsed.canonical_json(),
            resource_claims,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn network() -> NetworkFenceEvidence {
        NetworkFenceEvidence {
            generation: "generation-1".into(),
            instance_id: "0123456789".into(),
            node_name: "node-a".into(),
            network_device_count: 1,
            tap_device: "osnd0123456789".into(),
            guest_mac: "02:6f:0a:ef:00:02".into(),
            guest_ipv4: "10.239.0.2".into(),
            host_ipv4: "10.239.0.1".into(),
            prefix_len: 30,
            nft_table: "openshell_sandboxd".into(),
            ruleset_digest: "a".repeat(64),
            guest_binding: true,
            ingress_default_drop: true,
            egress_default_drop: true,
            guest_to_host_drop: true,
            egress_allow: vec!["10.96.0.10:7443".into()],
        }
    }

    #[test]
    fn instance_ids_map_to_valid_guest_cids() {
        let a = guest_vsock_cid("0123456789").unwrap();
        let b = guest_vsock_cid("0123456788").unwrap();
        assert!((3..u32::MAX).contains(&a));
        assert_ne!(a, b);
        assert_eq!(guest_vsock_cid("invalid"), None);
    }

    #[test]
    fn evidence_binds_cid_and_requires_host_initiated_control() {
        let endpoints = vec!["10.96.0.10:7443".parse().unwrap()];
        let mut evidence = QemuFenceEvidence::from_network(network()).unwrap();
        evidence
            .check("generation-1", "0123456789", &endpoints)
            .unwrap();
        evidence.control_vsock_cid += 1;
        assert!(
            evidence
                .check("generation-1", "0123456789", &endpoints)
                .is_err()
        );
        evidence.control_vsock_cid = guest_vsock_cid("0123456789").unwrap();
        evidence.host_initiated_control = false;
        assert!(
            evidence
                .check("generation-1", "0123456789", &endpoints)
                .is_err()
        );
    }

    #[test]
    fn validator_accepts_only_qemu_schema_pairs() {
        let endpoints = vec!["10.96.0.10:7443".parse().unwrap()];
        let evidence = QemuFenceEvidence::from_network(network()).unwrap();
        let validator = QemuEvidenceValidator;
        assert_eq!(validator.backend_name(), "qemu");
        assert_eq!(validator.schema(), FENCE_SCHEMA);
        assert!(
            validator
                .validate(
                    &evidence.canonical_json(),
                    "generation-1",
                    "0123456789",
                    &endpoints
                )
                .is_ok()
        );
        assert!(
            validator
                .validate(b"{}", "generation-1", "0123456789", &endpoints)
                .is_err()
        );
    }
}
