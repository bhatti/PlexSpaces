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

//! # TAP Device Networking
//!
//! ## Purpose
//! Names, creates and deletes the TAP (layer 2) devices that connect Firecracker microVMs
//! to the host.
//!
//! ## What this module does not do
//! It creates and deletes TAP devices only. It does not create a bridge, assign addresses
//! or set up NAT: connecting the TAP devices to a network (for example a bridge such as
//! `br-firecracker` that the operator creates) is host configuration outside this crate.
//!
//! ## Design Decisions
//! - Names are `tap-` plus 11 hex digits of a stable hash of the whole VM id and interface
//!   index ([`tap_name_for`]): 15 characters (Linux `IFNAMSIZ` - 1), ASCII for any input,
//!   and not shared by ids that merely start alike (ULIDs created in the same second do).
//! - Two ids can still hash to one name. `RuntimeDir::claim_tap` records which VM owns a
//!   name and refuses the second claim, so a collision is an error, not a shared device.
//! - Device operations sit behind [`TapDevices`]: production uses [`IpTapDevices`]
//!   (`ip tuntap`), tests use [`NoopTapDevices`] and need neither root nor Linux.
//!
//! ## Requirements of [`IpTapDevices`]
//! - Linux with TUN/TAP support and the `ip` command
//! - Root or `CAP_NET_ADMIN`

use async_trait::async_trait;

use crate::error::{FirecrackerError, FirecrackerResult};

/// Maximum length for Linux network interface names (IFNAMSIZ - 1)
const MAX_IFNAME_LEN: usize = 15;

/// Prefix of every generated TAP name.
const TAP_PREFIX: &str = "tap-";

/// Hex digits of the hash that follow the prefix: 4 + 11 = 15 characters.
const TAP_HASH_HEX_DIGITS: usize = MAX_IFNAME_LEN - TAP_PREFIX.len();

/// FNV-1a over `bytes`, finished with a splitmix64 mix so the low bits depend on every byte.
///
/// Written out instead of `std`'s `DefaultHasher` because the name must be the same in every
/// process and release that touches the VM (the CLI stops a VM that another process started).
fn stable_hash(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash ^= hash >> 30;
    hash = hash.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    hash ^= hash >> 27;
    hash = hash.wrapping_mul(0x94d0_49bb_1331_11eb);
    hash ^ (hash >> 31)
}

/// The TAP device name of interface `index` of `vm_id`.
///
/// ## Constraints
/// The result is always `tap-` followed by 11 lowercase hex digits, 15 ASCII characters,
/// whatever `vm_id` contains. It is a pure function of both arguments.
///
/// ## Example
/// ```rust
/// use plexspaces_firecracker::network::tap_name_for;
///
/// let a = tap_name_for("01HQXXXXXXXXXXXXXXXXXXXXAA", 0);
/// let b = tap_name_for("01HQXXXXXXXXXXXXXXXXXXXXAB", 0);
/// assert_eq!(a.len(), 15);
/// assert_ne!(a, b);
/// assert_ne!(a, tap_name_for("01HQXXXXXXXXXXXXXXXXXXXXAA", 1));
/// ```
pub fn tap_name_for(vm_id: &str, index: usize) -> String {
    let hash = stable_hash(format!("{vm_id}/{index}").as_bytes());
    let mask = (1u64 << (4 * TAP_HASH_HEX_DIGITS)) - 1;
    format!("{TAP_PREFIX}{:0width$x}", hash & mask, width = TAP_HASH_HEX_DIGITS)
}

/// The TAP device name of the first interface of `vm_id`; see [`tap_name_for`].
///
/// ## Example
/// ```rust
/// use plexspaces_firecracker::network::generate_tap_name;
///
/// let tap_name = generate_tap_name("01HQXXXXXXXXXXXXXXXXXXXX");
/// assert!(tap_name.starts_with("tap-"));
/// assert!(tap_name.len() <= 15);
/// // Never panics, whatever the id holds.
/// assert!(generate_tap_name("日本語-vm").is_ascii());
/// ```
pub fn generate_tap_name(vm_id: &str) -> String {
    tap_name_for(vm_id, 0)
}

/// Checks a TAP device name: 1-15 characters of `[A-Za-z0-9_-]`, not starting with `-` (it
/// is passed to `ip` as an argument, where a leading dash would be an option).
///
/// # Errors
/// [`FirecrackerError::ConfigurationError`].
pub fn validate_tap_name(tap_name: &str) -> FirecrackerResult<()> {
    let valid = !tap_name.is_empty()
        && tap_name.len() <= MAX_IFNAME_LEN
        && !tap_name.starts_with('-')
        && tap_name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if valid {
        Ok(())
    } else {
        Err(FirecrackerError::ConfigurationError(format!(
            "TAP name {tap_name:?} must be 1-{MAX_IFNAME_LEN} characters of [A-Za-z0-9_-] \
             and must not start with '-'"
        )))
    }
}

/// Creates and deletes TAP devices on the host.
///
/// ## Purpose
/// Keeps the privileged, Linux-only part of VM networking behind an interface, so VM
/// lifecycle code and its tests do not depend on `ip` or on root.
#[async_trait]
pub trait TapDevices: Send + Sync + std::fmt::Debug {
    /// Creates the device `tap_name` and brings it up. Idempotent.
    ///
    /// # Errors
    /// [`FirecrackerError::ConfigurationError`] for an invalid name,
    /// [`FirecrackerError::NetworkSetupFailed`] when the device cannot be created.
    async fn create(&self, tap_name: &str) -> FirecrackerResult<()>;

    /// Deletes the device `tap_name`. Succeeds when it does not exist.
    ///
    /// # Errors
    /// [`FirecrackerError::NetworkSetupFailed`] when an existing device cannot be deleted.
    async fn delete(&self, tap_name: &str) -> FirecrackerResult<()>;
}

/// [`TapDevices`] that does nothing, for tests and platforms without TAP support.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopTapDevices;

#[async_trait]
impl TapDevices for NoopTapDevices {
    async fn create(&self, tap_name: &str) -> FirecrackerResult<()> {
        validate_tap_name(tap_name)
    }

    async fn delete(&self, _tap_name: &str) -> FirecrackerResult<()> {
        Ok(())
    }
}

/// [`TapDevices`] backed by the `ip tuntap` command (Linux only, needs `CAP_NET_ADMIN`).
#[derive(Debug, Default, Clone, Copy)]
pub struct IpTapDevices;

#[async_trait]
impl TapDevices for IpTapDevices {
    async fn create(&self, tap_name: &str) -> FirecrackerResult<()> {
        validate_tap_name(tap_name)?;

        #[cfg(target_os = "linux")]
        {
            let output = tokio::process::Command::new("ip")
                .args(["tuntap", "add", "mode", "tap", "name", tap_name])
                .output()
                .await
                .map_err(|e| {
                    FirecrackerError::NetworkSetupFailed(format!(
                        "Failed to execute 'ip tuntap add': {}",
                        e
                    ))
                })?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                // An existing device is fine: creation is idempotent.
                if stderr.contains("File exists") {
                    return Ok(());
                }
                return Err(FirecrackerError::NetworkSetupFailed(format!(
                    "Failed to create TAP device '{}': {}",
                    tap_name, stderr
                )));
            }

            let output = tokio::process::Command::new("ip")
                .args(["link", "set", tap_name, "up"])
                .output()
                .await
                .map_err(|e| {
                    FirecrackerError::NetworkSetupFailed(format!(
                        "Failed to bring TAP device up: {}",
                        e
                    ))
                })?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                // Do not leave the half-configured device behind.
                let _ = self.delete(tap_name).await;
                return Err(FirecrackerError::NetworkSetupFailed(format!(
                    "Failed to bring TAP device '{}' up: {}",
                    tap_name, stderr
                )));
            }

            Ok(())
        }

        #[cfg(not(target_os = "linux"))]
        {
            Err(FirecrackerError::NetworkSetupFailed(
                "TAP devices are only supported on Linux".to_string(),
            ))
        }
    }

    async fn delete(&self, tap_name: &str) -> FirecrackerResult<()> {
        validate_tap_name(tap_name)?;

        #[cfg(target_os = "linux")]
        {
            let output = tokio::process::Command::new("ip")
                .args(["tuntap", "del", "mode", "tap", "name", tap_name])
                .output()
                .await
                .map_err(|e| {
                    FirecrackerError::NetworkSetupFailed(format!(
                        "Failed to execute 'ip tuntap del': {}",
                        e
                    ))
                })?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                if stderr.contains("Cannot find device")
                    || stderr.contains("does not exist")
                    || stderr.contains("No such device")
                {
                    return Ok(());
                }
                return Err(FirecrackerError::NetworkSetupFailed(format!(
                    "Failed to delete TAP device '{}': {}",
                    tap_name, stderr
                )));
            }

            Ok(())
        }

        #[cfg(not(target_os = "linux"))]
        {
            Err(FirecrackerError::NetworkSetupFailed(
                "TAP devices are only supported on Linux".to_string(),
            ))
        }
    }
}

/// Create a TAP device with [`IpTapDevices`]. Requires root or `CAP_NET_ADMIN`.
///
/// ## Errors
/// - [`FirecrackerError::ConfigurationError`]: invalid `tap_name`
/// - [`FirecrackerError::NetworkSetupFailed`]: the device could not be created
///
/// ## Example
/// ```rust,no_run
/// # use plexspaces_firecracker::network::create_tap_device;
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// create_tap_device("tap-vm001").await?; // verify with: ip link show tap-vm001
/// # Ok(())
/// # }
/// ```
pub async fn create_tap_device(tap_name: &str) -> FirecrackerResult<()> {
    IpTapDevices.create(tap_name).await
}

/// Delete a TAP device with [`IpTapDevices`]. Succeeds when the device does not exist.
///
/// ## Errors
/// - [`FirecrackerError::NetworkSetupFailed`]: deletion of an existing device failed
///
/// ## Example
/// ```rust,no_run
/// # use plexspaces_firecracker::network::delete_tap_device;
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// delete_tap_device("tap-vm001").await?;
/// # Ok(())
/// # }
/// ```
pub async fn delete_tap_device(tap_name: &str) -> FirecrackerResult<()> {
    IpTapDevices.delete(tap_name).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn test_generated_name_is_15_ascii_chars_for_any_id() {
        for id in [
            "01HQXXXXXXXXXXXXXXXXXXXX",
            "",
            "a",
            "日本語日本語日本語",
            "é",
            &"a".repeat(1000),
            "../../etc",
            "UPPER",
        ] {
            let name = generate_tap_name(id);
            assert_eq!(name.len(), MAX_IFNAME_LEN, "{id:?}");
            assert!(name.starts_with(TAP_PREFIX));
            assert!(name.is_ascii());
            assert!(validate_tap_name(&name).is_ok());
        }
    }

    #[test]
    fn test_generated_name_is_stable() {
        // The CLI recomputes the name in another process, so the value is pinned.
        assert_eq!(tap_name_for("vm-1", 0), tap_name_for("vm-1", 0));
        assert_eq!(generate_tap_name("vm-1"), tap_name_for("vm-1", 0));
        assert_eq!(stable_hash(b""), stable_hash(b""));
        assert_eq!(tap_name_for("vm-1", 0), "tap-105246af236");
    }

    #[test]
    fn test_ulids_created_together_get_distinct_names() {
        // Ulids from the same millisecond share their first 10 characters; the old
        // "first 8 characters" scheme gave all of them one name.
        let ids: Vec<String> = (0..1000).map(|_| ulid::Ulid::new().to_string()).collect();
        let names: HashSet<String> = ids.iter().map(|id| generate_tap_name(id)).collect();
        assert_eq!(names.len(), ids.len());
    }

    #[test]
    fn test_names_are_distinct_for_ids_that_differ_late_or_by_interface() {
        let mut names = HashSet::new();
        for i in 0..1000 {
            assert!(names.insert(generate_tap_name(&format!("{}{i}", "x".repeat(60)))));
        }
        assert_ne!(tap_name_for("vm", 0), tap_name_for("vm", 1));
    }

    #[test]
    fn test_validate_tap_name() {
        for ok in ["tap0", "tap-test001", "a", "123456789012345"] {
            assert!(validate_tap_name(ok).is_ok(), "{ok}");
        }
        for bad in ["", "-h", "1234567890123456", "tap 0", "tap/0", "tap\n", "tapé"] {
            assert!(
                matches!(validate_tap_name(bad), Err(FirecrackerError::ConfigurationError(_))),
                "{bad:?}"
            );
        }
    }

    #[tokio::test]
    async fn test_noop_devices_validate_names_and_succeed_everywhere() {
        NoopTapDevices.create("tap-ok").await.unwrap();
        NoopTapDevices.delete("tap-ok").await.unwrap();
        assert!(matches!(
            NoopTapDevices.create("").await,
            Err(FirecrackerError::ConfigurationError(_))
        ));
    }

    #[tokio::test]
    async fn test_ip_devices_refuse_invalid_names_before_running_anything() {
        let long_name = "tap-verylongname123456789";
        for name in ["", "-h", long_name] {
            assert!(matches!(
                IpTapDevices.create(name).await,
                Err(FirecrackerError::ConfigurationError(_))
            ));
            assert!(matches!(
                IpTapDevices.delete(name).await,
                Err(FirecrackerError::ConfigurationError(_))
            ));
        }
    }
}
