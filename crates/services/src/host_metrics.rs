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

//! Host (machine-wide) CPU, memory, disk and network figures behind `SystemService.GetMetrics`
//! and the dashboard's `system_metrics`.
//!
//! # Design decisions
//!
//! - **One sampler per node, injected.** The node creates a single [`HostMetricsSampler`] and
//!   hands the same `Arc` to the system service and the dashboard service (constructor
//!   injection, no global). Both would otherwise build a `sysinfo::System` per request, which
//!   is expensive and, for CPU, wrong: CPU usage is the difference between two refreshes of a
//!   long-lived `System`, so a fresh `System` can only ever report zero.
//! - **Short TTL cache (`HOST_SAMPLE_TTL`, 2 s).** Dashboards poll; every caller within the
//!   window gets the same snapshot instead of triggering another refresh. Refreshes run on the
//!   blocking pool (`snapshot_async`) because `sysinfo` does synchronous file and syscall I/O.
//!   The `sysinfo` state sits behind a `std::sync::Mutex` that is never held across an `.await`.
//! - **Single-flight refresh.** After the TTL expires the first async caller refreshes while
//!   every concurrent caller waits on an async `tokio::sync::Mutex` (a parked task, not a
//!   thread) and then reuses the snapshot the leader stored. Rejected: letting each caller
//!   `spawn_blocking` and queue on the `std` mutex, which parks one blocking-pool thread per
//!   waiting caller (up to the pool size of 512) behind a single read of the host, starving
//!   every other `spawn_blocking` user such as SQLite and file I/O. Rejected: a background
//!   refresh task, which would read the host even when nobody asks.
//! - **Truthful values only.** A figure the platform cannot measure is left unset (`None`
//!   here, a missing message or the protobuf default in the response) instead of reported as
//!   zero. CPU usage is `None` until two refreshes at least `MINIMUM_CPU_UPDATE_INTERVAL` apart
//!   exist; network rates are `None` until a second sample exists.
//! - **Disk totals count real storage once** (see [`deduplicate_mounts`]): RAM-backed,
//!   kernel-synthesized and read-only image filesystems (`VIRTUAL_FILE_SYSTEMS`) are left out,
//!   and bind and overlay mounts and volumes that share one container are not counted twice.
//!   `sysinfo` 0.30 exposes the filesystem type but no read-only flag, so read-only mounts of
//!   a real filesystem are still counted.
//! - **Network totals count physical traffic once** (see [`is_virtual_interface`]): loopback,
//!   bridges, veth pairs, tunnels and similar software interfaces are left out because their
//!   bytes also cross a physical interface. Inside a container the single `eth0` is the
//!   container's own traffic and is counted.
//! - **Scope is decided by the callers, not here.** Host figures describe the machine and
//!   therefore every tenant on it; the dashboard hands them out in system scope only, and only
//!   for the node that owns the sampler.
//!
//! The field-by-field table of what is filled and what is not lives in `docs/metrics.md`
//! ("Host system metrics").

use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use plexspaces_proto::metrics::v1::{
    ComponentMetrics, CpuMetrics, DiskMetrics, MemoryMetrics, NetworkMetrics, SystemMetrics,
};
use plexspaces_proto::prost_types;
use tokio::time::Instant;

/// How long a host snapshot is served before the next caller refreshes it.
pub const HOST_SAMPLE_TTL: Duration = Duration::from_secs(2);

const BYTES_PER_MB: u64 = 1024 * 1024;
const BYTES_PER_GB: u64 = 1024 * 1024 * 1024;

/// Filesystem types that are not durable storage and are left out of the disk totals
/// (compared case-insensitively). Rationale per entry: `tmpfs`/`ramfs`/`devtmpfs`/`devfs` are
/// RAM-backed or device nodes; `proc`/`sysfs`/`cgroup`/`cgroup2`/`autofs`/`fdescfs` are
/// kernel-synthesized or automount placeholders; `squashfs`/`erofs`/`iso9660`/`cd9660`/`udf`
/// are read-only images (snap packages, installer media) that always read as full. `overlay`
/// is deliberately absent: it is the root filesystem of a container and its size is the host
/// disk's, which the size-pair rule of [`deduplicate_mounts`] counts once.
const VIRTUAL_FILE_SYSTEMS: &[&str] = &[
    "tmpfs", "ramfs", "devtmpfs", "devfs", "proc", "sysfs", "cgroup", "cgroup2", "autofs",
    "fdescfs", "squashfs", "erofs", "iso9660", "cd9660", "udf",
];

/// Device names that identify nothing: several unrelated mounts can share them, so they are
/// not a de-duplication key. A device name equal to the filesystem type (`overlay`, `tmpfs`)
/// is treated the same way.
const UNNAMED_DEVICES: &[&str] = &["", "none", "nodev"];

/// Interface names excluded from the network totals because their bytes also cross a physical
/// interface or never leave the host: the loopback (`lo` Linux, `lo0` BSD/macOS).
const LOOPBACK_INTERFACES: &[&str] = &["lo", "lo0"];

/// Name prefixes of software interfaces excluded from the network totals for the same reason.
/// Linux: `docker`/`br-`/`virbr` bridges, `veth` container pairs, `cni`/`flannel`/`cali`/
/// `cilium`/`kube-`/`vxlan` overlay networks, `tun`/`tunl` tunnels. macOS: `utun` VPN tunnels,
/// `bridge` (internet sharing), `awdl`/`llw` peer-to-peer Wi-Fi, `gif`/`stf` tunnels. Traffic
/// of a container that crosses its `veth`, the bridge and `eth0` would be counted three times
/// otherwise. A physical interface whose name starts with one of these is not expected.
const VIRTUAL_INTERFACE_PREFIXES: &[&str] = &[
    "docker", "br-", "virbr", "veth", "cni", "flannel", "cali", "cilium", "kube-", "vxlan", "tun",
    "utun", "bridge", "awdl", "llw", "gif", "stf",
];

/// Load averages over 1, 5 and 15 minutes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LoadAverage {
    /// 1-minute load average.
    pub one: f64,
    /// 5-minute load average.
    pub five: f64,
    /// 15-minute load average.
    pub fifteen: f64,
}

/// Physical memory in bytes.
///
/// `used_bytes` follows `sysinfo`, whose definition differs by operating system (Linux:
/// total minus free, buffers and cache; macOS: active plus wired pages; Windows: total minus
/// available), so values are comparable over time on one host but not across platforms.
/// `free_bytes` is memory that is truly unallocated, which on a healthy Linux host is far
/// below the memory that is available for reuse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryReading {
    /// Installed physical memory.
    pub total_bytes: u64,
    /// Memory in use.
    pub used_bytes: u64,
    /// Unallocated memory.
    pub free_bytes: u64,
}

/// One mounted filesystem as the platform reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountReading {
    /// Device or filesystem name (`/dev/sda1`, `overlay`, `disk3s1`).
    pub device: String,
    /// Filesystem type as the platform names it (`ext4`, `tmpfs`, `apfs`).
    pub file_system: String,
    /// Where the filesystem is mounted.
    pub mount_point: String,
    /// Size of the filesystem.
    pub total_bytes: u64,
    /// Space available to unprivileged users.
    pub available_bytes: u64,
}

/// Cumulative network byte counters summed over the physical interfaces, stamped with the
/// time they were read so two of them yield a rate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NetworkTotals {
    /// Time since the Unix epoch at which the counters were read.
    pub taken_at: Duration,
    /// Bytes received since the counters started.
    pub received_bytes: u64,
    /// Bytes sent since the counters started.
    pub sent_bytes: u64,
}

/// One raw read of the host, before any derivation.
#[derive(Clone, Debug, PartialEq)]
pub struct HostReading {
    /// Time since the Unix epoch at which the host was read.
    pub taken_at: Duration,
    /// Global CPU usage in percent, `None` while it cannot be measured yet.
    pub cpu_usage_percent: Option<f64>,
    /// Load averages, `None` on platforms that have none.
    pub load_average: Option<LoadAverage>,
    /// Physical memory.
    pub memory: MemoryReading,
    /// Every mount, duplicates included.
    pub mounts: Vec<MountReading>,
    /// Cumulative bytes received over physical interfaces.
    pub network_received_bytes: u64,
    /// Cumulative bytes sent over physical interfaces.
    pub network_sent_bytes: u64,
}

/// Disk space after de-duplicating mounts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiskUsage {
    /// Total size of the distinct filesystems.
    pub total_bytes: u64,
    /// Space available to unprivileged users; this is also reported as "free".
    pub available_bytes: u64,
}

impl DiskUsage {
    /// Total minus available, so space reserved for privileged users counts as used.
    pub fn used_bytes(&self) -> u64 {
        self.total_bytes.saturating_sub(self.available_bytes)
    }
}

/// Network throughput averaged over the interval between two samples.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NetworkRate {
    /// Bytes received per second.
    pub received_bytes_per_sec: u64,
    /// Bytes sent per second.
    pub sent_bytes_per_sec: u64,
}

/// A host sample as served to callers; shared by `Arc` within the cache TTL.
#[derive(Clone, Debug, PartialEq)]
pub struct HostSnapshot {
    /// Time since the Unix epoch at which the host was read.
    pub taken_at: Duration,
    /// Global CPU usage in percent; `None` until the first measurable interval has passed.
    pub cpu_usage_percent: Option<f64>,
    /// Load averages; `None` on platforms that have none.
    pub load_average: Option<LoadAverage>,
    /// Physical memory.
    pub memory: MemoryReading,
    /// De-duplicated disk space; `None` when no mount reports a size.
    pub disk: Option<DiskUsage>,
    /// Network throughput; `None` on the first sample or after a counter reset.
    pub network: Option<NetworkRate>,
    network_totals: NetworkTotals,
}

/// Rate between two counter reads, `None` when no time passed or a counter went backwards
/// (an interface disappeared or the counters were reset), since either would produce a
/// meaningless number.
pub fn network_rate(previous: &NetworkTotals, current: &NetworkTotals) -> Option<NetworkRate> {
    let elapsed = current.taken_at.checked_sub(previous.taken_at)?;
    if elapsed.is_zero() {
        return None;
    }
    let received = current
        .received_bytes
        .checked_sub(previous.received_bytes)?;
    let sent = current.sent_bytes.checked_sub(previous.sent_bytes)?;
    let seconds = elapsed.as_secs_f64();
    Some(NetworkRate {
        received_bytes_per_sec: (received as f64 / seconds) as u64,
        sent_bytes_per_sec: (sent as f64 / seconds) as u64,
    })
}

fn is_virtual_file_system(file_system: &str) -> bool {
    VIRTUAL_FILE_SYSTEMS
        .iter()
        .any(|virtual_fs| file_system.eq_ignore_ascii_case(virtual_fs))
}

/// Whether the device name of `mount` identifies one device, so equal names mean one device.
fn names_a_device(mount: &MountReading) -> bool {
    !UNNAMED_DEVICES.contains(&mount.device.as_str())
        && !mount.device.eq_ignore_ascii_case(&mount.file_system)
}

/// Whether `interface` is loopback or a software interface whose bytes are already counted on
/// a physical one (see `VIRTUAL_INTERFACE_PREFIXES`).
pub fn is_virtual_interface(interface: &str) -> bool {
    LOOPBACK_INTERFACES.contains(&interface)
        || VIRTUAL_INTERFACE_PREFIXES
            .iter()
            .any(|prefix| interface.starts_with(prefix))
}

/// Sums the distinct filesystems among `mounts`.
///
/// A mount is skipped when it reports no size, when its filesystem type is in
/// `VIRTUAL_FILE_SYSTEMS`, or when its device name, its mount point or its exact (total,
/// available) pair was already seen. Bind mounts repeat a device, containers repeat `overlay`
/// mount points, and APFS volumes of one container (macOS) report the same container-wide sizes
/// under different device names; counting any of them again would inflate the totals. A device
/// name is a key only when it identifies a device (see `names_a_device`): `none`, `tmpfs` or
/// `overlay` are shared by unrelated mounts and would otherwise hide all but the first. The
/// size-pair rule is a heuristic: two unrelated filesystems with byte-identical total and
/// available space would be merged.
pub fn deduplicate_mounts(mounts: &[MountReading]) -> Option<DiskUsage> {
    let mut devices = HashSet::new();
    let mut mount_points = HashSet::new();
    let mut sizes = HashSet::new();
    let mut usage = DiskUsage {
        total_bytes: 0,
        available_bytes: 0,
    };
    for mount in mounts {
        if mount.total_bytes == 0 || is_virtual_file_system(&mount.file_system) {
            continue;
        }
        // Non-short-circuit `|`: every key must be recorded even when an earlier one matched.
        let duplicate = (names_a_device(mount) && !devices.insert(mount.device.as_str()))
            | !mount_points.insert(mount.mount_point.as_str())
            | !sizes.insert((mount.total_bytes, mount.available_bytes));
        if !duplicate {
            usage.total_bytes += mount.total_bytes;
            usage.available_bytes += mount.available_bytes;
        }
    }
    (usage.total_bytes > 0).then_some(usage)
}

fn derive_snapshot(reading: HostReading, previous: Option<&NetworkTotals>) -> HostSnapshot {
    let network_totals = NetworkTotals {
        taken_at: reading.taken_at,
        received_bytes: reading.network_received_bytes,
        sent_bytes: reading.network_sent_bytes,
    };
    let mut memory = reading.memory;
    memory.used_bytes = memory.used_bytes.min(memory.total_bytes);
    memory.free_bytes = memory.free_bytes.min(memory.total_bytes);
    HostSnapshot {
        taken_at: reading.taken_at,
        cpu_usage_percent: reading.cpu_usage_percent,
        load_average: reading.load_average,
        memory,
        disk: deduplicate_mounts(&reading.mounts),
        network: previous.and_then(|previous| network_rate(previous, &network_totals)),
        network_totals,
    }
}

type ReadHost = Box<dyn FnMut(Instant) -> HostReading + Send>;

struct Source {
    read: ReadHost,
    previous_network: Option<NetworkTotals>,
}

struct Cached {
    at: Instant,
    snapshot: Arc<HostSnapshot>,
}

/// The node-wide source of host figures; see the module documentation for the design.
///
/// The `source` lock is held while the platform is read (on a blocking thread), the `cache`
/// lock only for a lookup, so a caller that finds a fresh snapshot never waits for a refresh.
/// `single_flight` serializes async refreshers (see the module documentation) and is the only
/// lock held across an `.await`; it guards no data.
pub struct HostMetricsSampler {
    source: Mutex<Source>,
    cache: Mutex<Option<Cached>>,
    single_flight: tokio::sync::Mutex<()>,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic while refreshing leaves plain data behind; the next refresh overwrites it.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Default for HostMetricsSampler {
    fn default() -> Self {
        Self::new()
    }
}

impl HostMetricsSampler {
    /// A sampler over the real host. The CPU counters are primed here so the first snapshot
    /// taken more than `MINIMUM_CPU_UPDATE_INTERVAL` later already has a usage figure.
    pub fn new() -> Self {
        let mut reader = SysinfoReader::new();
        Self::with_source(move |now| reader.read(now))
    }

    /// A sampler over any source of readings; the source receives the current instant.
    pub(crate) fn with_source(read: impl FnMut(Instant) -> HostReading + Send + 'static) -> Self {
        Self {
            source: Mutex::new(Source {
                read: Box::new(read),
                previous_network: None,
            }),
            cache: Mutex::new(None),
            single_flight: tokio::sync::Mutex::new(()),
        }
    }

    fn fresh_snapshot(&self, now: Instant) -> Option<Arc<HostSnapshot>> {
        locked(&self.cache)
            .as_ref()
            .filter(|cached| now.saturating_duration_since(cached.at) < HOST_SAMPLE_TTL)
            .map(|cached| Arc::clone(&cached.snapshot))
    }

    /// The current snapshot, refreshed when the cached one is older than [`HOST_SAMPLE_TTL`].
    ///
    /// Blocks while the host is read; async callers use [`Self::snapshot_async`].
    pub fn snapshot(&self) -> Arc<HostSnapshot> {
        if let Some(snapshot) = self.fresh_snapshot(Instant::now()) {
            return snapshot;
        }
        let mut source = locked(&self.source);
        // Another caller may have refreshed while this one waited for the source.
        let now = Instant::now();
        if let Some(snapshot) = self.fresh_snapshot(now) {
            return snapshot;
        }
        let reading = (source.read)(now);
        let snapshot = Arc::new(derive_snapshot(reading, source.previous_network.as_ref()));
        source.previous_network = Some(snapshot.network_totals);
        *locked(&self.cache) = Some(Cached {
            at: now,
            snapshot: Arc::clone(&snapshot),
        });
        snapshot
    }

    /// Like [`Self::snapshot`] but reads the host on the blocking pool, from one task at a time;
    /// `None` only when that task panicked.
    pub async fn snapshot_async(self: &Arc<Self>) -> Option<Arc<HostSnapshot>> {
        if let Some(snapshot) = self.fresh_snapshot(Instant::now()) {
            return Some(snapshot);
        }
        let _refreshing = self.single_flight.lock().await;
        // The caller ahead in the queue has stored a fresh snapshot by now.
        if let Some(snapshot) = self.fresh_snapshot(Instant::now()) {
            return Some(snapshot);
        }
        let sampler = Arc::clone(self);
        match tokio::task::spawn_blocking(move || sampler.snapshot()).await {
            Ok(snapshot) => Some(snapshot),
            Err(error) => {
                tracing::error!(error = %error, "host metrics sampling failed");
                None
            }
        }
    }
}

/// The real host, read through one long-lived `sysinfo` state.
struct SysinfoReader {
    system: sysinfo::System,
    disks: sysinfo::Disks,
    networks: sysinfo::Networks,
    last_cpu_refresh: Instant,
    cpu_usage_percent: Option<f64>,
}

impl SysinfoReader {
    fn new() -> Self {
        let mut system = sysinfo::System::new();
        system.refresh_cpu_usage();
        Self {
            system,
            disks: sysinfo::Disks::new(),
            networks: sysinfo::Networks::new(),
            last_cpu_refresh: Instant::now(),
            cpu_usage_percent: None,
        }
    }

    /// CPU usage is the change between two refreshes at least `MINIMUM_CPU_UPDATE_INTERVAL`
    /// apart. Refreshing sooner would return stale numbers, so the previous figure is kept
    /// (`None` until the first spaced pair exists) rather than reporting a made-up value.
    fn refresh_cpu(&mut self, now: Instant) {
        let since_last = now.saturating_duration_since(self.last_cpu_refresh);
        if since_last > sysinfo::MINIMUM_CPU_UPDATE_INTERVAL {
            self.system.refresh_cpu_usage();
            self.last_cpu_refresh = now;
            let usage = f64::from(self.system.global_cpu_info().cpu_usage());
            self.cpu_usage_percent = usage.is_finite().then(|| usage.clamp(0.0, 100.0));
        }
    }

    fn read(&mut self, now: Instant) -> HostReading {
        self.refresh_cpu(now);
        self.system.refresh_memory();
        self.disks.refresh_list();
        self.networks.refresh_list();

        let (mut received, mut sent) = (0u64, 0u64);
        for (_, data) in self
            .networks
            .iter()
            .filter(|(name, _)| !is_virtual_interface(name))
        {
            received = received.saturating_add(data.total_received());
            sent = sent.saturating_add(data.total_transmitted());
        }

        // Windows has no load average and `sysinfo` would report zeros for it.
        let load_average = (!cfg!(windows)).then(|| {
            let load = sysinfo::System::load_average();
            LoadAverage {
                one: load.one,
                five: load.five,
                fifteen: load.fifteen,
            }
        });

        HostReading {
            taken_at: unix_now(),
            cpu_usage_percent: self.cpu_usage_percent,
            load_average,
            memory: MemoryReading {
                total_bytes: self.system.total_memory(),
                used_bytes: self.system.used_memory(),
                free_bytes: self.system.free_memory(),
            },
            mounts: self
                .disks
                .iter()
                .map(|disk| MountReading {
                    device: disk.name().to_string_lossy().into_owned(),
                    file_system: disk.file_system().to_string_lossy().into_owned(),
                    mount_point: disk.mount_point().to_string_lossy().into_owned(),
                    total_bytes: disk.total_space(),
                    available_bytes: disk.available_space(),
                })
                .collect(),
            network_received_bytes: received,
            network_sent_bytes: sent,
        }
    }
}

/// Wall-clock time since the Unix epoch; the stamp of every host sample.
pub fn unix_now() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

fn timestamp(since_epoch: Duration) -> prost_types::Timestamp {
    prost_types::Timestamp {
        seconds: since_epoch.as_secs() as i64,
        nanos: since_epoch.subsec_nanos() as i32,
    }
}

fn percent(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        0.0
    } else {
        part as f64 / whole as f64 * 100.0
    }
}

fn cpu_metrics(snapshot: &HostSnapshot) -> Option<CpuMetrics> {
    let usage_percent = snapshot.cpu_usage_percent?;
    let load = snapshot.load_average;
    Some(CpuMetrics {
        usage_percent,
        load_average_1m: load.map_or(0.0, |l| l.one),
        load_average_5m: load.map_or(0.0, |l| l.five),
        load_average_15m: load.map_or(0.0, |l| l.fifteen),
        // Counting processes needs a full process-table refresh; left unset.
        active_processes: 0,
    })
}

fn memory_metrics(snapshot: &HostSnapshot) -> Option<MemoryMetrics> {
    let memory = snapshot.memory;
    (memory.total_bytes > 0).then(|| MemoryMetrics {
        total_mb: memory.total_bytes / BYTES_PER_MB,
        used_mb: memory.used_bytes / BYTES_PER_MB,
        free_mb: memory.free_bytes / BYTES_PER_MB,
        // The cached portion is not exposed by `sysinfo` on every platform; left unset.
        cached_mb: 0,
        usage_percent: percent(memory.used_bytes, memory.total_bytes),
    })
}

fn disk_metrics(snapshot: &HostSnapshot) -> Option<DiskMetrics> {
    let disk = snapshot.disk?;
    Some(DiskMetrics {
        total_gb: disk.total_bytes / BYTES_PER_GB,
        used_gb: disk.used_bytes() / BYTES_PER_GB,
        free_gb: disk.available_bytes / BYTES_PER_GB,
        usage_percent: percent(disk.used_bytes(), disk.total_bytes),
        // Block I/O operation counts are not available from `sysinfo`; left unset.
        read_ops_per_sec: 0,
        write_ops_per_sec: 0,
    })
}

fn network_metrics(snapshot: &HostSnapshot) -> Option<NetworkMetrics> {
    let rate = snapshot.network?;
    Some(NetworkMetrics {
        bytes_received_per_sec: rate.received_bytes_per_sec,
        bytes_sent_per_sec: rate.sent_bytes_per_sec,
        // Packet counts and connection tables are not read; left unset.
        packets_received_per_sec: 0,
        packets_sent_per_sec: 0,
        active_connections: 0,
    })
}

/// The one builder of [`SystemMetrics`], used by the system service and the dashboard.
///
/// `host` is the machine-wide sample, or `None` where the caller may not show it (tenant
/// scope, a remote node); its sections are then absent. `components` carries what the caller
/// can truthfully count (the dashboard's per-type actor counts) and is passed through. The
/// timestamp is the host sample's own time when there is one, otherwise `now`.
///
/// Every message the platform could not fill is `None`; scalars inside a present message that
/// are documented as unmeasured stay at the protobuf default of zero (see `docs/metrics.md`).
pub fn build_system_metrics(
    host: Option<&HostSnapshot>,
    components: Option<ComponentMetrics>,
    now: Duration,
) -> SystemMetrics {
    SystemMetrics {
        timestamp: Some(timestamp(host.map_or(now, |snapshot| snapshot.taken_at))),
        cpu: host.and_then(cpu_metrics),
        memory: host.and_then(memory_metrics),
        disk: host.and_then(disk_metrics),
        network: host.and_then(network_metrics),
        components,
    }
}

/// The node-wide samplers a node service is given in tests. One helper, so the tests of this
/// crate, of the node and of the dashboard build the pair the same way.
#[cfg(any(test, feature = "test-support"))]
pub fn test_samplers() -> (
    Arc<HostMetricsSampler>,
    Arc<Mutex<plexspaces_actor::ProcessResourceSampler>>,
) {
    (
        Arc::new(HostMetricsSampler::new()),
        Arc::new(Mutex::new(plexspaces_actor::ProcessResourceSampler::new())),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const GB: u64 = 1024 * 1024 * 1024;

    fn mount(device: &str, mount_point: &str, total: u64, available: u64) -> MountReading {
        mount_fs(device, "ext4", mount_point, total, available)
    }

    fn mount_fs(
        device: &str,
        file_system: &str,
        mount_point: &str,
        total: u64,
        available: u64,
    ) -> MountReading {
        MountReading {
            device: device.to_string(),
            file_system: file_system.to_string(),
            mount_point: mount_point.to_string(),
            total_bytes: total,
            available_bytes: available,
        }
    }

    fn reading(taken_at_secs: u64, received: u64, sent: u64) -> HostReading {
        HostReading {
            taken_at: Duration::from_secs(taken_at_secs),
            cpu_usage_percent: Some(12.5),
            load_average: Some(LoadAverage {
                one: 1.5,
                five: 1.25,
                fifteen: 0.75,
            }),
            memory: MemoryReading {
                total_bytes: 16 * GB,
                used_bytes: 4 * GB,
                free_bytes: 2 * GB,
            },
            mounts: vec![mount("/dev/a", "/", 100 * GB, 40 * GB)],
            network_received_bytes: received,
            network_sent_bytes: sent,
        }
    }

    fn snapshot(r: HostReading) -> HostSnapshot {
        derive_snapshot(r, None)
    }

    #[test]
    fn first_sample_fills_measured_sections_from_the_reading_and_has_no_rate() {
        let snap = snapshot(reading(10, 0, 0));
        let metrics = build_system_metrics(Some(&snap), None, Duration::from_secs(99));

        assert_eq!(metrics.cpu.expect("cpu").usage_percent, 12.5);
        assert_eq!(metrics.memory.expect("memory").total_mb, 16 * 1024);
        assert_eq!(metrics.disk.expect("disk").total_gb, 100);
        // The first sample has no previous one to take a rate from.
        assert!(metrics.network.is_none());
        assert!(metrics.components.is_none(), "no fake component counters");
        // The host sample's own time wins over the caller's `now` (99).
        assert_eq!(metrics.timestamp.expect("timestamp").seconds, 10);
    }

    #[test]
    fn network_section_never_claims_packets_or_connections() {
        let first = snapshot(reading(10, 0, 0));
        let second = derive_snapshot(reading(12, 2_000, 1_000), Some(&first.network_totals));
        let network = build_system_metrics(Some(&second), None, Duration::ZERO)
            .network
            .expect("network");
        assert_eq!(network.bytes_received_per_sec, 1_000);
        assert_eq!(network.bytes_sent_per_sec, 500);
        assert_eq!(network.packets_received_per_sec, 0);
        assert_eq!(network.packets_sent_per_sec, 0);
        assert_eq!(network.active_connections, 0);
    }

    #[test]
    fn load_averages_are_not_stubbed_to_zero_when_present() {
        let cpu = cpu_metrics(&snapshot(reading(1, 0, 0))).expect("cpu");
        assert_eq!(cpu.usage_percent, 12.5);
        assert_eq!(cpu.load_average_1m, 1.5);
        assert_eq!(cpu.load_average_5m, 1.25);
        assert_eq!(cpu.load_average_15m, 0.75);
    }

    #[test]
    fn cpu_section_is_absent_until_usage_is_measurable() {
        let mut r = reading(1, 0, 0);
        r.cpu_usage_percent = None;
        let metrics = build_system_metrics(Some(&snapshot(r)), None, Duration::ZERO);
        assert!(metrics.cpu.is_none());
        assert!(metrics.memory.is_some());
    }

    #[test]
    fn missing_load_average_stays_zero_but_usage_is_kept() {
        let mut r = reading(1, 0, 0);
        r.load_average = None;
        let cpu = cpu_metrics(&snapshot(r)).expect("cpu");
        assert_eq!(cpu.usage_percent, 12.5);
        assert_eq!(cpu.load_average_1m, 0.0);
    }

    #[test]
    fn memory_is_consistent_and_free_is_really_free() {
        let memory = memory_metrics(&snapshot(reading(1, 0, 0))).expect("memory");
        assert_eq!(memory.total_mb, 16 * 1024);
        assert_eq!(memory.used_mb, 4 * 1024);
        assert_eq!(memory.free_mb, 2 * 1024);
        assert!(memory.used_mb <= memory.total_mb);
        assert_eq!(memory.usage_percent, 25.0);
    }

    #[test]
    fn memory_used_never_exceeds_total() {
        let mut r = reading(1, 0, 0);
        r.memory.used_bytes = 20 * GB;
        let snap = snapshot(r);
        assert_eq!(snap.memory.used_bytes, snap.memory.total_bytes);
        let memory = memory_metrics(&snap).expect("memory");
        assert_eq!(memory.usage_percent, 100.0);
    }

    #[test]
    fn memory_section_is_absent_when_total_is_unknown() {
        let mut r = reading(1, 0, 0);
        r.memory = MemoryReading {
            total_bytes: 0,
            used_bytes: 0,
            free_bytes: 0,
        };
        assert!(memory_metrics(&snapshot(r)).is_none());
    }

    #[test]
    fn mounts_are_deduplicated_by_device_mount_point_and_size() {
        let mounts = vec![
            mount("/dev/a", "/", 100 * GB, 40 * GB),
            // Bind mount: same device, other mount point.
            mount("/dev/a", "/data", 100 * GB, 40 * GB),
            // Overlay repeated at the same mount point.
            mount_fs("overlay", "overlay", "/var/lib/x", 50 * GB, 10 * GB),
            mount_fs("overlay2", "overlay", "/var/lib/x", 50 * GB, 10 * GB),
            // APFS-style sibling volume: other device and mount point, same container sizes.
            mount("/dev/b", "/System/Volumes/Data", 100 * GB, 40 * GB),
            // A real second disk.
            mount("/dev/c", "/mnt/c", 200 * GB, 150 * GB),
            // Pseudo filesystem without a size.
            mount("proc", "/proc", 0, 0),
        ];
        let usage = deduplicate_mounts(&mounts).expect("usage");
        assert_eq!(usage.total_bytes, (100 + 50 + 200) * GB);
        assert_eq!(usage.available_bytes, (40 + 10 + 150) * GB);
        assert_eq!(usage.used_bytes(), (60 + 40 + 50) * GB);
    }

    #[test]
    fn ram_backed_and_read_only_image_filesystems_are_not_disk() {
        let mounts = vec![
            mount_fs("/dev/a", "ext4", "/", 100 * GB, 40 * GB),
            mount_fs("tmpfs", "tmpfs", "/run", 8 * GB, 8 * GB),
            mount_fs("none", "TMPFS", "/dev/shm", 4 * GB, 4 * GB),
            mount_fs("/dev/loop3", "squashfs", "/snap/core/1", GB, 0),
            mount_fs("/dev/sr0", "iso9660", "/media/cd", 2 * GB, 0),
        ];
        let usage = deduplicate_mounts(&mounts).expect("usage");
        assert_eq!(
            (usage.total_bytes, usage.available_bytes),
            (100 * GB, 40 * GB)
        );
        assert!(
            deduplicate_mounts(&mounts[1..]).is_none(),
            "nothing but virtual filesystems"
        );
    }

    #[test]
    fn mounts_that_share_an_anonymous_device_name_are_counted_separately() {
        let mounts = vec![
            mount_fs("none", "ext4", "/a", 30 * GB, 10 * GB),
            mount_fs("none", "ext4", "/b", 70 * GB, 20 * GB),
            mount_fs("", "xfs", "/c", 50 * GB, 5 * GB),
            mount_fs("", "xfs", "/d", 60 * GB, 6 * GB),
            // Same filesystem as the overlay below, other size: not a duplicate by device name.
            mount_fs("overlay", "overlay", "/x", 40 * GB, GB),
            mount_fs("overlay", "overlay", "/y", 90 * GB, 2 * GB),
        ];
        let usage = deduplicate_mounts(&mounts).expect("usage");
        assert_eq!(usage.total_bytes, (30 + 70 + 50 + 60 + 40 + 90) * GB);
        assert_eq!(usage.available_bytes, (10 + 20 + 5 + 6 + 1 + 2) * GB);
    }

    #[test]
    fn no_sized_mount_means_no_disk_section() {
        assert!(deduplicate_mounts(&[mount("proc", "/proc", 0, 0)]).is_none());
        assert!(deduplicate_mounts(&[]).is_none());
    }

    #[test]
    fn disk_percentages_come_from_bytes() {
        let disk = disk_metrics(&snapshot(reading(1, 0, 0))).expect("disk");
        assert_eq!(disk.total_gb, 100);
        assert_eq!(disk.free_gb, 40);
        assert_eq!(disk.used_gb, 60);
        assert_eq!(disk.usage_percent, 60.0);
    }

    #[test]
    fn network_rate_is_the_delta_over_the_elapsed_time() {
        let earlier = NetworkTotals {
            taken_at: Duration::from_secs(100),
            received_bytes: 1_000,
            sent_bytes: 500,
        };
        let later = NetworkTotals {
            taken_at: Duration::from_millis(104_000),
            received_bytes: 9_000,
            sent_bytes: 2_500,
        };
        assert_eq!(
            network_rate(&earlier, &later),
            Some(NetworkRate {
                received_bytes_per_sec: 2_000,
                sent_bytes_per_sec: 500,
            })
        );
    }

    #[test]
    fn network_rate_is_unset_for_zero_elapsed_time_or_reset_counters() {
        let earlier = NetworkTotals {
            taken_at: Duration::from_secs(100),
            received_bytes: 1_000,
            sent_bytes: 500,
        };
        assert_eq!(network_rate(&earlier, &earlier), None);
        let reset = NetworkTotals {
            taken_at: Duration::from_secs(102),
            received_bytes: 10,
            sent_bytes: 600,
        };
        assert_eq!(network_rate(&earlier, &reset), None);
        let clock_went_back = NetworkTotals {
            taken_at: Duration::from_secs(99),
            ..reset
        };
        assert_eq!(network_rate(&earlier, &clock_went_back), None);
    }

    fn counting_sampler(reads: &Arc<AtomicUsize>) -> Arc<HostMetricsSampler> {
        let reads = Arc::clone(reads);
        Arc::new(HostMetricsSampler::with_source(move |_| {
            let n = reads.fetch_add(1, Ordering::SeqCst) as u64;
            // Each read is 2 s later and has received 4000 more bytes.
            reading(100 + 2 * n, 4_000 * n, 1_000 * n)
        }))
    }

    #[tokio::test(start_paused = true)]
    async fn snapshot_is_cached_for_the_ttl_and_refreshed_after() {
        let reads = Arc::new(AtomicUsize::new(0));
        let sampler = counting_sampler(&reads);

        let first = sampler.snapshot();
        tokio::time::advance(HOST_SAMPLE_TTL - Duration::from_millis(1)).await;
        let within = sampler.snapshot();
        assert!(Arc::ptr_eq(&first, &within));
        assert_eq!(reads.load(Ordering::SeqCst), 1);

        tokio::time::advance(Duration::from_millis(1)).await;
        let after = sampler.snapshot();
        assert!(!Arc::ptr_eq(&first, &after));
        assert_eq!(reads.load(Ordering::SeqCst), 2);
        assert!(after.taken_at > first.taken_at);
    }

    #[tokio::test(start_paused = true)]
    async fn async_snapshot_shares_the_cache_with_the_blocking_one() {
        let reads = Arc::new(AtomicUsize::new(0));
        let sampler = counting_sampler(&reads);

        let first = sampler.snapshot_async().await.expect("snapshot");
        let second = sampler.snapshot_async().await.expect("snapshot");
        assert!(Arc::ptr_eq(&first, &second));
        assert!(Arc::ptr_eq(&first, &sampler.snapshot()));
        assert_eq!(reads.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn network_rate_appears_with_the_second_sample() {
        let reads = Arc::new(AtomicUsize::new(0));
        let sampler = counting_sampler(&reads);

        let first = sampler.snapshot();
        assert!(first.network.is_none());

        tokio::time::advance(HOST_SAMPLE_TTL).await;
        let second = sampler.snapshot();
        // 4000 bytes over the 2 s between the two readings.
        assert_eq!(
            second.network,
            Some(NetworkRate {
                received_bytes_per_sec: 2_000,
                sent_bytes_per_sec: 500,
            })
        );
    }

    #[tokio::test(start_paused = true)]
    async fn cpu_is_unset_until_a_spaced_second_refresh_has_primed_it() {
        let mut reader = SysinfoReader::new();

        // Same instant as the priming refresh: sysinfo would return stale numbers.
        assert_eq!(reader.read(Instant::now()).cpu_usage_percent, None);

        tokio::time::advance(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL * 2).await;
        let usage = reader
            .read(Instant::now())
            .cpu_usage_percent
            .expect("cpu usage after the minimum interval");
        assert!((0.0..=100.0).contains(&usage));
    }

    #[tokio::test]
    async fn real_host_reports_memory_and_a_timestamp() {
        let sampler = Arc::new(HostMetricsSampler::new());
        let snapshot = sampler.snapshot_async().await.expect("snapshot");
        assert!(snapshot.memory.total_bytes > 0);
        assert!(snapshot.memory.used_bytes <= snapshot.memory.total_bytes);
        assert!(snapshot.taken_at > Duration::ZERO);
        let metrics = build_system_metrics(Some(&snapshot), None, Duration::ZERO);
        assert!(metrics.memory.is_some());
    }

    #[test]
    fn without_a_host_snapshot_only_components_and_the_given_time_remain() {
        let components = ComponentMetrics {
            active_actors_by_type: [("worker".to_string(), 3)].into_iter().collect(),
            ..Default::default()
        };
        let metrics = build_system_metrics(None, Some(components.clone()), Duration::new(7, 500));
        assert!(metrics.cpu.is_none());
        assert!(metrics.memory.is_none());
        assert!(metrics.disk.is_none());
        assert!(metrics.network.is_none());
        assert_eq!(metrics.components, Some(components));
        let stamp = metrics.timestamp.expect("timestamp");
        assert_eq!((stamp.seconds, stamp.nanos), (7, 500));
    }

    #[test]
    fn loopback_and_software_interfaces_are_virtual_and_physical_ones_are_not() {
        for virtual_interface in [
            "lo",
            "lo0",
            "docker0",
            "br-3f2a",
            "veth1a2b",
            "virbr0",
            "cni0",
            "flannel.1",
            "cali1234",
            "tunl0",
            "tun0",
            "vxlan.calico",
            "utun3",
            "awdl0",
            "bridge100",
        ] {
            assert!(
                is_virtual_interface(virtual_interface),
                "{virtual_interface}"
            );
        }
        for physical in [
            "eth0", "ens5", "enp0s3", "en0", "wlan0", "wlp2s0", "bond0", "lo1x",
        ] {
            assert!(!is_virtual_interface(physical), "{physical}");
        }
    }

    /// With the source blocked inside the host read, one spare blocking thread is left in a
    /// pool of two. If every concurrent caller entered the pool, the waiting callers would
    /// occupy that thread and the probe could not run.
    #[test]
    fn concurrent_async_callers_after_expiry_use_one_blocking_thread() {
        use plexspaces_test_utils::wait::HANG_GUARD;
        const CALLERS: usize = 8;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(2)
            .enable_time()
            .start_paused(true)
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let reads = Arc::new(AtomicUsize::new(0));
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let (entered_tx, reads_in_source) = (Mutex::new(Some(entered_tx)), Arc::clone(&reads));
            let sampler = Arc::new(HostMetricsSampler::with_source(move |_| {
                reads_in_source.fetch_add(1, Ordering::SeqCst);
                if let Some(entered) = locked(&entered_tx).take() {
                    entered.send(()).expect("test is waiting");
                }
                release_rx.recv().expect("released by the test");
                reading(100, 0, 0)
            }));

            let callers: Vec<_> = (0..CALLERS)
                .map(|_| {
                    let sampler = Arc::clone(&sampler);
                    tokio::spawn(async move { sampler.snapshot_async().await.expect("snapshot") })
                })
                .collect();
            entered_rx.await.expect("a caller entered the host read");
            // The spawned callers were queued before this task, so one yield lets every one of
            // them run up to its wait.
            tokio::task::yield_now().await;

            let (probe_tx, probe_rx) = std::sync::mpsc::channel();
            tokio::task::spawn_blocking(move || probe_tx.send(()).expect("test is waiting"));
            assert!(
                probe_rx.recv_timeout(HANG_GUARD).is_ok(),
                "waiting callers occupy the blocking pool"
            );

            release_tx.send(()).expect("source is waiting");
            let mut snapshots = Vec::new();
            for caller in callers {
                snapshots.push(caller.await.expect("caller finished"));
            }
            assert!(snapshots
                .iter()
                .all(|snapshot| Arc::ptr_eq(snapshot, &snapshots[0])));
            assert_eq!(reads.load(Ordering::SeqCst), 1);
        });
    }
}
