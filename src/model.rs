use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Full snapshot used by the default `sysview` overview.
#[derive(Serialize, Deserialize)]
pub struct Overview {
    pub system: SystemInfo,
    pub cpu: CpuInfo,
    pub memory: MemoryInfo,
    pub disks: Vec<DiskInfo>,
    pub networks: Vec<NetworkInfo>,
    pub processes: Vec<ProcessInfo>,
}

#[derive(Serialize, Deserialize)]
pub struct SystemInfo {
    pub hostname: Option<String>,
    pub os_name: Option<String>,
    pub os_version: Option<String>,
    pub kernel_version: Option<String>,
    pub arch: String,
    pub uptime_secs: u64,
    /// Load average is not available on Windows (always `None` there).
    pub load_average: Option<LoadAvgInfo>,
}

#[derive(Serialize, Deserialize)]
pub struct LoadAvgInfo {
    pub one: f64,
    pub five: f64,
    pub fifteen: f64,
}

#[derive(Serialize, Deserialize)]
pub struct CpuInfo {
    pub model: String,
    pub physical_cores: Option<usize>,
    pub logical_cores: usize,
    /// Overall CPU usage in percent (0-100).
    pub usage: f32,
    pub cores: Vec<CpuCoreInfo>,
}

#[derive(Serialize, Deserialize)]
pub struct CpuCoreInfo {
    pub name: String,
    pub usage: f32,
    pub frequency_mhz: u64,
}

#[derive(Serialize, Deserialize)]
pub struct MemoryInfo {
    pub total: u64,
    pub used: u64,
    pub available: u64,
    pub free: u64,
    pub swap_total: u64,
    pub swap_used: u64,
    /// Used percent (0-100).
    pub used_percent: f32,
}

#[derive(Serialize, Deserialize)]
pub struct DiskInfo {
    pub name: String,
    pub mount_point: String,
    pub file_system: String,
    pub total: u64,
    pub available: u64,
    pub used: u64,
    /// Bytes read/written since the previous refresh (0 on first sample).
    pub read_bytes: u64,
    pub write_bytes: u64,
    pub removable: bool,
    pub read_only: bool,
}

#[derive(Serialize, Deserialize)]
pub struct NetworkInfo {
    pub name: String,
    /// Wired/Wi-Fi guess from the name alone, for display only.
    #[serde(default)]
    pub kind: IfaceKind,
    /// Total bytes received since boot.
    pub received: u64,
    /// Total bytes transmitted since boot.
    pub transmitted: u64,
}

/// What an interface looks like it is, as far as its name can say.
///
/// A guess is only ever shown next to the name — nothing is hidden or filtered
/// on it — so `Other` is a normal answer: macOS names both its Ethernet and its
/// Wi-Fi `en<digit>`, and `en0` is the Wi-Fi radio on most Macs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IfaceKind {
    Wifi,
    Lan,
    #[default]
    Other,
}

#[derive(Serialize, Deserialize)]
pub struct ProcessInfo {
    pub pid: u32,
    pub name: String,
    pub cpu_usage: f32,
    /// Resident memory in bytes.
    pub memory: u64,
    /// Memory percent of total RAM (0-100).
    pub memory_percent: f32,
    /// Owning user name when resolvable.
    pub user: Option<String>,
    /// Start time as UNIX epoch seconds.
    pub start_time_secs: u64,
    /// Process uptime in seconds.
    pub uptime_secs: u64,
    /// Parent PID when known.
    pub parent: Option<u32>,
    /// Thread/task count when known.
    pub threads: Option<usize>,
    /// Human-readable process state (e.g. "run", "sleep").
    pub state: String,
    /// Command line when available.
    pub cmdline: Option<String>,
}

/// vmstat-style one-line summary.
#[derive(Serialize)]
pub struct VmstatInfo {
    /// Runnable process count. `None` on Windows, which has no run queue.
    pub procs_running: Option<usize>,
    /// Uninterruptible-sleep process count. `None` on Windows.
    pub procs_blocked: Option<usize>,
    pub memory_used: u64,
    pub memory_total: u64,
    pub swap_used: u64,
    pub swap_total: u64,
    pub cpu_usage: f32,
    pub uptime_secs: u64,
}

#[derive(Serialize)]
pub struct SensorsInfo {
    pub temperatures: Vec<TemperatureInfo>,
}

/// One threshold comparison from `sysview check`. `ok` is `value < limit`.
#[derive(Serialize)]
pub struct CheckItem {
    pub name: String,
    pub value: f64,
    pub limit: f64,
    pub ok: bool,
}

impl CheckItem {
    pub fn new(name: impl Into<String>, value: f64, limit: f64) -> Self {
        Self {
            name: name.into(),
            value,
            limit,
            ok: value < limit,
        }
    }
}

/// Result of `sysview check` (rendered as JSON with `--json`).
#[derive(Serialize)]
pub struct CheckReport {
    pub ok: bool,
    pub checks: Vec<CheckItem>,
}

/// One metric line of `sysview diff`.
#[derive(Serialize)]
pub struct DiffRow {
    pub metric: String,
    pub before: f64,
    pub after: f64,
    pub delta: f64,
    /// How to render the values: `bytes`, `percent`, `seconds` or `count`.
    pub unit: String,
    /// Percent change against `before`, when `before` is non-zero.
    pub change_percent: Option<f64>,
}

/// Result of `sysview diff` (rendered as JSON with `--json`).
#[derive(Serialize)]
pub struct DiffReport {
    /// Where the "before" sample came from (a path, or `live`).
    pub from: String,
    pub to: String,
    /// The host rebooted between the two samples, which resets every
    /// since-boot counter (so disk and network deltas are not meaningful).
    pub reboot: bool,
    pub rows: Vec<DiffRow>,
}

#[derive(Serialize)]
pub struct TemperatureInfo {
    pub label: String,
    /// Current temperature in Celsius, when reported.
    pub temperature_c: Option<f32>,
    pub max_c: Option<f32>,
    pub critical_c: Option<f32>,
}

/// Snapshot served by the embedded web dashboard. Deliberately leaner than
/// `Overview`: no command lines, and it carries per-second I/O rates so the
/// dashboard can draw sparklines without keeping state itself.
#[derive(Serialize)]
pub struct WebSnapshot {
    /// UNIX epoch seconds when the sample was taken.
    pub ts: u64,
    pub system: SystemInfo,
    pub cpu: CpuInfo,
    pub memory: MemoryInfo,
    pub disks: Vec<WebDiskInfo>,
    pub networks: Vec<WebNetworkInfo>,
    pub processes: Vec<WebProcessInfo>,
    pub sensors: SensorsInfo,
    /// Sockets accepting connections (TCP `LISTEN`). Linux only; empty
    /// elsewhere. Bounded by the kernel's socket table, so tiny.
    pub listening: Vec<ListeningPort>,
    /// Battery / power-supply summary, when the host has one (Linux).
    pub battery: Option<BatteryInfo>,
    /// Rolling history maintained by the server so every client (and every
    /// reload) sees the same charts, not a history that starts from zero.
    pub history: WebHistory,
}

/// One socket accepting connections, parsed from `/proc/net`.
#[derive(Serialize)]
pub struct ListeningPort {
    /// `"tcp"` or `"tcp6"`.
    pub proto: String,
    /// Local bind address, e.g. `"0.0.0.0"`, `"127.0.0.1"` or `"::"`.
    pub address: String,
    pub port: u16,
}

/// Battery / power-supply summary.
#[derive(Serialize)]
pub struct BatteryInfo {
    /// Charge in percent, when the driver reports it.
    pub percent: Option<f32>,
    pub charging: bool,
    /// Estimated minutes until empty, when the driver exposes a current rate.
    pub minutes_left: Option<u64>,
}

/// Linux cgroup v2 view of the process: what the host (or container) actually
/// allows sysview to use, which the host-wide CPU/memory sections cannot show.
/// `None` on other platforms and when the host is not on cgroup v2.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CgroupInfo {
    /// Always 2 for now; the v1 layout differs enough to be a separate job.
    pub version: u8,
    /// Path within the cgroup hierarchy, as `/proc/self/cgroup` reports it.
    pub path: String,
    /// `cpu.max` quota as a number of cores; `None` when unlimited.
    pub cpu_max_cores: Option<f64>,
    /// Total CPU time charged to the cgroup, from `cpu.stat`.
    pub cpu_usage_secs: Option<f64>,
    pub memory_current: Option<u64>,
    /// `None` when the limit is `max` (unlimited).
    pub memory_max: Option<u64>,
    pub memory_swap_max: Option<u64>,
    pub pids_current: Option<u64>,
    pub pids_max: Option<u64>,
    /// PSI `avg10` percentages: share of time tasks were stalled.
    pub pressure_cpu: Option<f64>,
    pub pressure_memory: Option<f64>,
    pub pressure_io: Option<f64>,
}

/// One GPU: from sysfs on Linux, from the display kernel on Windows, from the
/// I/O registry on macOS. What the system does not tell stays `None`.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct GpuInfo {
    /// DRM node name on Linux, e.g. `card0`; the card's name elsewhere.
    pub card: String,
    /// Vendor name where the PCI id is a known one, otherwise `PCI`.
    pub vendor: String,
    /// PCI id as `vendor:device` (hex).
    pub device_id: String,
    pub driver: Option<String>,
    /// On Linux VRAM and busy-percent are amdgpu-only in sysfs; the proprietary NVIDIA
    /// driver exposes neither without NVML.
    pub vram_total: Option<u64>,
    pub vram_used: Option<u64>,
    pub usage_percent: Option<f32>,
    pub temperature_c: Option<f32>,
}

/// Rolling per-metric history kept server-side. Indexed in time order; the
/// newest sample is the last element. Every dashboard fetches the same
/// server-generated arrays, so all devices share identical charts.
#[derive(Serialize, Deserialize)]
pub struct WebHistory {
    pub cpu: Vec<f32>,
    pub mem: Vec<f32>,
    pub swap: Vec<f32>,
    pub rx: Vec<f64>,
    pub tx: Vec<f64>,
    /// Per-core CPU usage history; outer index = logical core, inner = time.
    /// Costs `cores x 240 x 4B` (~15 KB for 16 cores) — intentionally small.
    pub cores: Vec<Vec<f32>>,
    /// Per-mount-point disk usage (percent) history, keyed by mount path.
    /// Costs `mounts x 240 x 4B` (a few KB for typical hosts).
    pub disks: BTreeMap<String, Vec<f32>>,
}

/// Disk record for the dashboard with per-second I/O rates.
#[derive(Serialize)]
pub struct WebDiskInfo {
    pub name: String,
    pub mount_point: String,
    pub file_system: String,
    pub total: u64,
    pub available: u64,
    pub used: u64,
    /// Bytes per second read since the previous snapshot.
    pub read_bps: f64,
    /// Bytes per second written since the previous snapshot.
    pub write_bps: f64,
    pub removable: bool,
    pub read_only: bool,
}

#[derive(Serialize)]
pub struct WebNetworkInfo {
    pub name: String,
    /// Wired/Wi-Fi guess from the name alone, for the table's `[lan?]` hint.
    pub kind: IfaceKind,
    /// Total bytes received since boot.
    pub received: u64,
    /// Total bytes transmitted since boot.
    pub transmitted: u64,
    /// Bytes per second since the previous snapshot.
    pub rx_bps: f64,
    /// Bytes per second since the previous snapshot.
    pub tx_bps: f64,
}

/// Lean process record for the dashboard (no cmdline, no parent).
#[derive(Serialize)]
pub struct WebProcessInfo {
    pub pid: u32,
    pub name: String,
    pub user: Option<String>,
    pub cpu_usage: f32,
    pub memory: u64,
    pub memory_percent: f32,
    pub state: String,
    pub threads: Option<usize>,
    pub uptime_secs: u64,
}
