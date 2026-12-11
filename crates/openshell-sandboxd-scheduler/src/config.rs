// SPDX-License-Identifier: Apache-2.0

//! Configuration for `openshell-sandboxd-scheduler`.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Top-level configuration for scheduling sandboxes onto `openshell-sandboxd`
/// daemons.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeSchedulerConfig {
    /// Image used when a sandbox spec omits one.
    pub default_image: String,
    /// Backend used when no named runtime profile is requested.
    pub default_backend: String,
    /// Default named runtime selected when a sandbox omits `template.runtime`.
    #[serde(default)]
    pub default_runtime: Option<String>,
    /// Named runtime profiles mapped to their node backend names.
    #[serde(default)]
    pub runtime_backends: BTreeMap<String, String>,
    pub supervisor: SupervisorEndpointConfig,
    pub nodes: NodesConfig,
    #[serde(default)]
    pub defaults: SandboxDefaults,
    #[serde(default)]
    pub limits: SandboxLimits,
    #[serde(default)]
    pub scheduling: SchedulingConfig,
    /// Log level for `openshell-sandbox` inside guests when the sandbox does
    /// not override it.
    #[serde(default = "default_log_level")]
    pub sandbox_log_level: String,
    /// Operator resource-admission policy.
    #[serde(default)]
    pub admission: openshell_core::resource_admission::DriverAdmissionConfig,
}

fn default_log_level() -> String {
    "info".to_string()
}

/// Shared supervisor endpoint coordinates advertised to nodes and guests.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SupervisorEndpointConfig {
    /// Logical authority of the shared supervisor's routed listener.
    #[serde(default = "default_authority")]
    pub authority: String,
    /// IPv4 addresses guests dial to reach the routed listener (for example
    /// the shared supervisor Service's fixed `ClusterIP` and port). Every node
    /// fence allows exactly these endpoints.
    pub endpoints: Vec<SocketAddr>,
}

fn default_authority() -> String {
    "openshell-shared-supervisor".to_string()
}

/// Discovery and mTLS transport settings for the `openshell-sandboxd` fleet.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodesConfig {
    /// Static node daemon addresses.
    #[serde(default)]
    pub static_nodes: Vec<StaticNode>,
    /// Optional DNS name of a headless Service selecting node daemons.
    #[serde(default)]
    pub dns: Option<String>,
    /// TCP port for discovered node daemons.
    #[serde(default = "default_node_port")]
    pub port: u16,
    pub tls: NodeTlsConfig,
    #[serde(default)]
    pub rpc_timeouts: RpcTimeouts,
}

/// Client-side per-RPC timeouts, independent of watch stream liveness.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RpcTimeouts {
    pub control_seconds: u64,
    pub prepare_seconds: u64,
    pub boot_seconds: u64,
}

impl Default for RpcTimeouts {
    fn default() -> Self {
        Self {
            control_seconds: 30,
            prepare_seconds: 300,
            boot_seconds: 60,
        }
    }
}

const fn default_node_port() -> u16 {
    7700
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StaticNode {
    pub address: SocketAddr,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeTlsConfig {
    pub certificate: PathBuf,
    pub private_key: PathBuf,
    pub ca: PathBuf,
    #[serde(default = "default_node_server_name")]
    pub server_name: String,
}

fn default_node_server_name() -> String {
    openshell_sandboxd_proto::transport::DEFAULT_NODE_SERVER_NAME.to_string()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SandboxDefaults {
    pub vcpus: u32,
    pub memory_mib: u64,
    pub writable_disk_mib: u64,
}

impl Default for SandboxDefaults {
    fn default() -> Self {
        Self {
            vcpus: 1,
            memory_mib: 512,
            writable_disk_mib: 4096,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SandboxLimits {
    pub max_vcpus: u32,
    pub max_memory_mib: u64,
}

impl Default for SandboxLimits {
    fn default() -> Self {
        Self {
            max_vcpus: 8,
            max_memory_mib: 32 * 1024,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SchedulingConfig {
    /// Lifetime of a reservation before the node reclaims it unbound.
    pub reservation_ttl_seconds: u32,
    /// Maximum nodes tried per launch before giving up.
    pub max_placement_attempts: usize,
    /// Maximum launches one workspace may have in flight concurrently.
    pub max_launches_per_workspace: usize,
    /// Maximum launches in flight across all workspaces.
    pub max_launches_in_flight: usize,
}

impl Default for SchedulingConfig {
    fn default() -> Self {
        Self {
            reservation_ttl_seconds: 120,
            max_placement_attempts: 3,
            max_launches_per_workspace: 64,
            max_launches_in_flight: 256,
        }
    }
}

impl NodeSchedulerConfig {
    /// Resolve a requested named runtime to its node backend.
    pub fn backend_for_runtime(&self, requested: Option<&str>) -> Result<&str, String> {
        let requested = requested.map(str::trim).filter(|name| !name.is_empty());
        let profile = requested.or(self.default_runtime.as_deref());
        let Some(name) = profile else {
            return Ok(self.default_backend.as_str());
        };
        self.runtime_backends
            .get(name)
            .map(String::as_str)
            .ok_or_else(|| format!("runtime '{name}' has no sandboxd backend mapping"))
    }

    /// Validate scheduler configuration.
    ///
    /// When `external_discovery` is true (e.g., Kubernetes `EndpointSlice`
    /// discovery feeds [`crate::nodes::NodePool::sync_addresses`]), neither
    /// `nodes.static_nodes` nor `nodes.dns` is required.
    pub fn validate(&self, external_discovery: bool) -> Result<(), String> {
        if self.default_backend.trim().is_empty()
            || self
                .runtime_backends
                .values()
                .any(|backend| backend.trim().is_empty())
        {
            return Err("sandboxd backend names must not be empty".into());
        }
        if let Some(name) = &self.default_runtime
            && !self.runtime_backends.contains_key(name)
        {
            return Err(format!(
                "default runtime '{name}' has no sandboxd backend mapping"
            ));
        }
        if self.supervisor.endpoints.is_empty() {
            return Err(
                "supervisor.endpoints must name the shared supervisor's routed listener"
                    .to_string(),
            );
        }
        if !self.supervisor.endpoints.iter().all(SocketAddr::is_ipv4) {
            return Err(
                "supervisor.endpoints must be IPv4 (guests have IPv4-only links)".to_string(),
            );
        }
        if !self
            .supervisor
            .endpoints
            .windows(2)
            .all(|pair| pair[0].port() == pair[1].port())
        {
            return Err("supervisor.endpoints must share one port".to_string());
        }
        if !external_discovery && self.nodes.static_nodes.is_empty() && self.nodes.dns.is_none() {
            return Err("configure nodes.static_nodes or nodes.dns".to_string());
        }
        if self.nodes.port == 0 {
            return Err("nodes.port must be nonzero".to_string());
        }
        if self.defaults.vcpus == 0 || self.defaults.memory_mib < 128 {
            return Err("invalid sandbox defaults (vcpus >= 1, memory_mib >= 128)".to_string());
        }
        if self.limits.max_vcpus < self.defaults.vcpus
            || self.limits.max_memory_mib < self.defaults.memory_mib
        {
            return Err("sandbox limits must be at least as large as defaults".to_string());
        }
        let timeouts = &self.nodes.rpc_timeouts;
        if timeouts.control_seconds == 0
            || timeouts.prepare_seconds == 0
            || timeouts.boot_seconds == 0
        {
            return Err("nodes.rpc_timeouts values must be greater than zero".to_string());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_selection_uses_requested_or_default_runtime() {
        let config = NodeSchedulerConfig {
            default_image: "image:latest".into(),
            default_backend: "firecracker".into(),
            default_runtime: Some("qemu-x86".into()),
            runtime_backends: BTreeMap::from([
                ("future-vmm".into(), "future-vmm".into()),
                ("qemu-x86".into(), "qemu".into()),
            ]),
            supervisor: SupervisorEndpointConfig {
                authority: "supervisor".into(),
                endpoints: Vec::new(),
            },
            nodes: NodesConfig {
                static_nodes: Vec::new(),
                dns: None,
                port: 7700,
                tls: NodeTlsConfig {
                    certificate: PathBuf::from("cert"),
                    private_key: PathBuf::from("key"),
                    ca: PathBuf::from("ca"),
                    server_name: "node".into(),
                },
                rpc_timeouts: RpcTimeouts::default(),
            },
            defaults: SandboxDefaults::default(),
            limits: SandboxLimits::default(),
            scheduling: SchedulingConfig::default(),
            sandbox_log_level: "info".into(),
            admission: openshell_core::resource_admission::DriverAdmissionConfig::default(),
        };
        assert_eq!(config.backend_for_runtime(None).unwrap(), "qemu");
        assert_eq!(
            config.backend_for_runtime(Some("future-vmm")).unwrap(),
            "future-vmm"
        );
        assert!(config.backend_for_runtime(Some("missing")).is_err());
    }
}
