// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.
//
// PlexSpaces is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// PlexSpaces is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with PlexSpaces. If not, see <https://www.gnu.org/licenses/>.

//! Firecracker VM configuration types

use crate::error::{FirecrackerError, FirecrackerResult};
use serde::{Deserialize, Serialize};

/// Longest accepted VM, drive or interface id.
pub const MAX_ID_LEN: usize = 64;
/// Fewest vCPUs a VM may have (same range as `buf.validate` on the proto `VmConfig`).
pub const MIN_VCPU_COUNT: u32 = 1;
/// Most vCPUs a VM may have.
pub const MAX_VCPU_COUNT: u32 = 32;
/// Smallest guest memory in MiB.
pub const MIN_MEM_SIZE_MIB: u32 = 128;
/// Largest guest memory in MiB.
pub const MAX_MEM_SIZE_MIB: u32 = 32768;

/// Checks `id` against `^[A-Za-z0-9_-]{1,64}$`.
///
/// The VM id names a directory, a unix socket and a TAP device, and drive and interface ids
/// are placed in Firecracker REST paths, so anything outside this set (separators, `..`,
/// control characters, non-ASCII) is refused rather than escaped.
///
/// # Errors
/// [`FirecrackerError::InvalidId`] naming `kind`.
pub fn validate_id(kind: &'static str, id: &str) -> FirecrackerResult<()> {
    let valid = !id.is_empty()
        && id.len() <= MAX_ID_LEN
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if valid {
        Ok(())
    } else {
        Err(FirecrackerError::invalid_id(kind, id))
    }
}

/// Checks a VM id; see [`validate_id`].
///
/// # Errors
/// [`FirecrackerError::InvalidId`].
pub fn validate_vm_id(vm_id: &str) -> FirecrackerResult<()> {
    validate_id("VM", vm_id)
}

/// Firecracker VM configuration
///
/// Read from operator-written files (`plexspaces vm start --config`): missing fields take
/// their defaults and unknown fields are an error, so a misspelled setting is not ignored.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VmConfig {
    /// VM identifier: `^[A-Za-z0-9_-]{1,64}$` (a ULID fits)
    pub vm_id: String,

    /// Number of vCPUs (1-32)
    pub vcpu_count: u32,

    /// Memory size in MiB (128-32768)
    pub mem_size_mib: u32,

    /// Kernel image path
    pub kernel_image_path: String,

    /// Kernel boot arguments
    pub boot_args: String,

    /// Rootfs drive configuration
    pub rootfs: DriveConfig,

    /// Network interfaces
    pub network_interfaces: Vec<NetworkInterfaceConfig>,

    /// Firecracker API socket. Left empty, `start_firecracker` places it in the VM's runtime
    /// directory and fills it in; a non-empty value must already be that path.
    pub socket_path: String,
}

impl VmConfig {
    /// Checks everything that can be checked without touching the host: the ids (they become
    /// paths, device names and REST URLs), the vCPU and memory ranges, and the host device
    /// names of the interfaces.
    ///
    /// # Errors
    /// [`FirecrackerError::InvalidId`] for a bad id, otherwise
    /// [`FirecrackerError::ConfigurationError`].
    pub fn validate(&self) -> FirecrackerResult<()> {
        validate_vm_id(&self.vm_id)?;
        if !(MIN_VCPU_COUNT..=MAX_VCPU_COUNT).contains(&self.vcpu_count) {
            return Err(FirecrackerError::ConfigurationError(format!(
                "vcpu_count must be {MIN_VCPU_COUNT}-{MAX_VCPU_COUNT}, got {}",
                self.vcpu_count
            )));
        }
        if !(MIN_MEM_SIZE_MIB..=MAX_MEM_SIZE_MIB).contains(&self.mem_size_mib) {
            return Err(FirecrackerError::ConfigurationError(format!(
                "mem_size_mib must be {MIN_MEM_SIZE_MIB}-{MAX_MEM_SIZE_MIB}, got {}",
                self.mem_size_mib
            )));
        }
        validate_id("drive", &self.rootfs.drive_id)?;
        for iface in &self.network_interfaces {
            validate_id("network interface", &iface.iface_id)?;
            if !iface.host_dev_name.is_empty() {
                crate::network::validate_tap_name(&iface.host_dev_name)?;
            }
        }
        Ok(())
    }
}

impl Default for VmConfig {
    fn default() -> Self {
        Self {
            vm_id: ulid::Ulid::new().to_string(),
            vcpu_count: 2,
            mem_size_mib: 512,
            kernel_image_path: "/var/lib/firecracker/vmlinux".to_string(),
            boot_args: "console=ttyS0 reboot=k panic=1 pci=off".to_string(),
            rootfs: DriveConfig::default(),
            network_interfaces: vec![],
            socket_path: String::new(), // Will be set dynamically
        }
    }
}

/// Drive configuration (rootfs, data drives)
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DriveConfig {
    /// Drive identifier
    pub drive_id: String,

    /// Is this the root filesystem?
    pub is_root_device: bool,

    /// Path to drive image
    pub path_on_host: String,

    /// Is drive read-only?
    pub is_read_only: bool,
}

impl Default for DriveConfig {
    fn default() -> Self {
        Self {
            drive_id: "rootfs".to_string(),
            is_root_device: true,
            path_on_host: "/var/lib/firecracker/rootfs.ext4".to_string(),
            is_read_only: false,
        }
    }
}

/// Network interface configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkInterfaceConfig {
    /// Interface identifier
    pub iface_id: String,

    /// TAP device name on host. Left empty, the VM creates a TAP device named from its id
    /// ([`crate::network::tap_name_for`]) and deletes it when it stops.
    pub host_dev_name: String,

    /// Guest MAC address
    pub guest_mac: String,
}

impl NetworkInterfaceConfig {
    /// An `eth0` interface whose TAP device the VM creates and removes itself.
    pub fn managed_tap() -> Self {
        Self::default_with_tap(String::new())
    }

    /// Create default network interface
    pub fn default_with_tap(tap_name: String) -> Self {
        Self {
            iface_id: "eth0".to_string(),
            host_dev_name: tap_name,
            guest_mac: "AA:FC:00:00:00:01".to_string(),
        }
    }
}

/// Machine configuration (vCPU and memory)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MachineConfig {
    /// Number of vCPUs
    pub vcpu_count: u32,

    /// Memory size in MiB
    pub mem_size_mib: u32,

    /// Enable SMT (Simultaneous Multithreading)
    #[serde(default)]
    pub smt: bool,

    /// Track dirty pages for live migration
    #[serde(default)]
    pub track_dirty_pages: bool,
}

/// Boot source configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BootSource {
    /// Path to kernel image
    pub kernel_image_path: String,

    /// Kernel boot arguments
    #[serde(skip_serializing_if = "Option::is_none")]
    pub boot_args: Option<String>,

    /// Path to initrd image
    #[serde(skip_serializing_if = "Option::is_none")]
    pub initrd_path: Option<String>,
}

/// Drive configuration for Firecracker API
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Drive {
    /// Drive identifier
    pub drive_id: String,

    /// Path to drive image on host
    pub path_on_host: String,

    /// Is this the root device?
    pub is_root_device: bool,

    /// Is drive read-only?
    pub is_read_only: bool,

    /// Rate limiter configuration
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_limiter: Option<RateLimiter>,
}

/// Network interface for Firecracker API
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkInterface {
    /// Interface identifier
    pub iface_id: String,

    /// TAP device name on host
    pub host_dev_name: String,

    /// Guest MAC address
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guest_mac: Option<String>,

    /// Rate limiter configuration
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rx_rate_limiter: Option<RateLimiter>,

    /// Rate limiter configuration
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tx_rate_limiter: Option<RateLimiter>,
}

/// Rate limiter configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RateLimiter {
    /// Bandwidth limit (bytes/second)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bandwidth: Option<TokenBucket>,

    /// Operations limit (ops/second)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ops: Option<TokenBucket>,
}

/// Token bucket for rate limiting
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenBucket {
    /// Bucket size (maximum burst)
    pub size: u64,

    /// Refill rate (tokens per millisecond)
    pub refill_time: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_vm_config() {
        let config = VmConfig::default();
        assert_eq!(config.vcpu_count, 2);
        assert_eq!(config.mem_size_mib, 512);
        assert!(!config.vm_id.is_empty());
    }

    #[test]
    fn test_default_drive_config() {
        let drive = DriveConfig::default();
        assert_eq!(drive.drive_id, "rootfs");
        assert!(drive.is_root_device);
    }

    #[test]
    fn test_network_interface_with_tap() {
        let iface = NetworkInterfaceConfig::default_with_tap("tap0".to_string());
        assert_eq!(iface.iface_id, "eth0");
        assert_eq!(iface.host_dev_name, "tap0");
    }

    #[test]
    fn test_managed_tap_has_no_host_device_yet() {
        assert!(NetworkInterfaceConfig::managed_tap()
            .host_dev_name
            .is_empty());
    }

    fn with_id(vm_id: &str) -> VmConfig {
        VmConfig {
            vm_id: vm_id.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn test_validate_accepts_ulids_and_the_documented_character_set() {
        assert!(VmConfig::default().validate().is_ok());
        for id in ["a", "vm-1", "VM_2", &"x".repeat(64)] {
            assert!(with_id(id).validate().is_ok(), "{id}");
        }
    }

    #[test]
    fn test_validate_rejects_traversal_absolute_long_and_non_ascii_ids() {
        let too_long = "x".repeat(65);
        for id in [
            "",
            "../x",
            "..",
            "a/b",
            "/etc/passwd",
            "a\\b",
            "a b",
            "a.b",
            "a\nb",
            "a\0b",
            "vm-é",
            "日本語",
            too_long.as_str(),
        ] {
            assert!(
                matches!(
                    with_id(id).validate(),
                    Err(FirecrackerError::InvalidId { .. })
                ),
                "{id:?}"
            );
        }
    }

    #[test]
    fn test_validate_rejects_vcpu_and_memory_outside_the_proto_ranges() {
        for vcpu in [0, 33, 256, u32::MAX] {
            let config = VmConfig {
                vcpu_count: vcpu,
                ..Default::default()
            };
            assert!(
                matches!(
                    config.validate(),
                    Err(FirecrackerError::ConfigurationError(_))
                ),
                "vcpu {vcpu}"
            );
        }
        for mem in [0, 127, 32769, u32::MAX] {
            let config = VmConfig {
                mem_size_mib: mem,
                ..Default::default()
            };
            assert!(
                matches!(
                    config.validate(),
                    Err(FirecrackerError::ConfigurationError(_))
                ),
                "mem {mem}"
            );
        }
        for (vcpu, mem) in [(1, 128), (32, 32768)] {
            let config = VmConfig {
                vcpu_count: vcpu,
                mem_size_mib: mem,
                ..Default::default()
            };
            assert!(config.validate().is_ok());
        }
    }

    #[test]
    fn test_validate_rejects_ids_that_would_be_spliced_into_rest_paths() {
        let mut config = VmConfig::default();
        config.rootfs.drive_id = "../machine-config".to_string();
        assert!(matches!(
            config.validate(),
            Err(FirecrackerError::InvalidId { .. })
        ));

        let mut config = VmConfig::default();
        config.network_interfaces = vec![NetworkInterfaceConfig {
            iface_id: "eth0/../x".to_string(),
            ..NetworkInterfaceConfig::managed_tap()
        }];
        assert!(matches!(
            config.validate(),
            Err(FirecrackerError::InvalidId { .. })
        ));

        let mut config = VmConfig::default();
        config.network_interfaces =
            vec![NetworkInterfaceConfig::default_with_tap("-h".to_string())];
        assert!(matches!(
            config.validate(),
            Err(FirecrackerError::ConfigurationError(_))
        ));
    }

    #[test]
    fn test_invalid_id_error_is_escaped_and_truncated() {
        let message =
            FirecrackerError::invalid_id("VM", &format!("{}\nforged line", "a".repeat(500)))
                .to_string();
        assert!(!message.contains('\n'));
        assert!(message.len() < 200);
    }
}
