// SPDX-License-Identifier: Apache-2.0

//! QEMU runtime backend and fence-evidence validator.
//!
//! QEMU-specific command-line construction, process recovery, guest control,
//! and evidence validation live here. `openshell-sandboxd` owns image disks,
//! TAP devices, nftables fencing, reservations, and instance state.

pub mod config;
pub mod evidence;

#[cfg(target_os = "linux")]
mod backend;

#[cfg(target_os = "linux")]
pub use crate::backend::QemuBackend;

/// Backend identifier advertised in `NodeStatus.backend.name`.
pub const BACKEND_NAME: &str = "qemu";
