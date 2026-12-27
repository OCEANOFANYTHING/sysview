//! Graphics cards on Windows and macOS. Linux reads sysfs, see `collect::gpus`.
//!
//! Windows: the display kernel (`D3DKMT*` in gdi32) names the cards and knows
//! their memory and temperature; the performance counters behind Task Manager
//! (pdh) know usage. macOS: `ioreg` prints what the graphics driver publishes.

#[cfg(any(windows, target_os = "macos", test))]
use crate::model::GpuInfo;

/// Usage of one card the way Task Manager counts it: add up all processes per
/// engine (3D, copy, video ...), then take the busiest engine.
#[cfg(any(windows, test))]
fn busiest_engine(samples: &[(String, f64)], luid: &str) -> Option<f32> {
    let mut engines = std::collections::HashMap::<&str, f64>::new();
    for (name, value) in samples {
        // pid_4_luid_0x00000000_0x00010f18_phys_0_eng_8_engtype_copy
        if let Some(at) = name.find(luid) {
            *engines.entry(&name[at..]).or_default() += value;
        }
    }
    let busiest = engines.into_values().reduce(f64::max)?;
    Some(busiest.clamp(0.0, 100.0) as f32)
}

#[cfg(windows)]
pub fn gpus() -> Vec<GpuInfo> {
    windows::gpus()
}

#[cfg(windows)]
mod windows {
    use super::{GpuInfo, busiest_engine};
    use crate::collect::pci_vendor;
    use std::ffi::c_void;
    use std::ptr::null_mut;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct AdapterInfo {
        handle: u32,
        luid_low: u32,
        luid_high: i32,
        sources: u32,
        move_regions: i32,
    }

    #[repr(C)]
    struct EnumAdapters2 {
        count: u32,
        adapters: *mut AdapterInfo,
    }

    #[repr(C)]
    struct QueryAdapterInfo {
        handle: u32,
        kind: u32,
        data: *mut c_void,
        size: u32,
    }

    // KMTQUERYADAPTERINFOTYPE values and the structures they fill (d3dkmthk.h).
    const SEGMENT_SIZE: u32 = 3;
    const REGISTRY_INFO: u32 = 8;
    const ADAPTER_TYPE: u32 = 15;
    const DEVICE_IDS: u32 = 31;
    const PERF_DATA: u32 = 62;
    /// `SoftwareDevice` in D3DKMT_ADAPTERTYPE: Microsoft's software renderer.
    const SOFTWARE_DEVICE: u32 = 1 << 2;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct RegistryInfo {
        /// Name, BIOS, DAC and chip, `MAX_PATH` characters each.
        text: [[u16; 260]; 4],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct DeviceIds {
        physical_adapter: u32,
        vendor: u32,
        device: u32,
        sub_vendor: u32,
        sub_system: u32,
        revision: u32,
        bus: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct PerfData {
        physical_adapter: u32,
        memory_frequency: u64,
        max_memory_frequency: u64,
        max_memory_frequency_oc: u64,
        memory_bandwidth: u64,
        pcie_bandwidth: u64,
        fan_rpm: u32,
        power: u32,
        /// Tenths of a degree Celsius.
        temperature: u32,
        power_state_override: u8,
    }

    #[link(name = "gdi32")]
    unsafe extern "system" {
        fn D3DKMTEnumAdapters2(args: *mut EnumAdapters2) -> i32;
        fn D3DKMTQueryAdapterInfo(args: *mut QueryAdapterInfo) -> i32;
        fn D3DKMTCloseAdapter(handle: *const u32) -> i32;
    }

    #[repr(C)]
    struct CounterItem {
        name: *const u16,
        status: u32,
        value: f64,
    }

    #[link(name = "pdh")]
    unsafe extern "system" {
        fn PdhOpenQueryW(source: *const u16, user: usize, query: *mut *mut c_void) -> u32;
        fn PdhAddEnglishCounterW(
            query: *mut c_void,
            path: *const u16,
            user: usize,
            counter: *mut *mut c_void,
        ) -> u32;
        fn PdhCollectQueryData(query: *mut c_void) -> u32;
        fn PdhGetFormattedCounterArrayW(
            counter: *mut c_void,
            format: u32,
            size: *mut u32,
            count: *mut u32,
            items: *mut CounterItem,
        ) -> u32;
        fn PdhCloseQuery(query: *mut c_void) -> u32;
    }

    const PDH_FMT_DOUBLE_NOCAP100: u32 = 0x200 | 0x8000;
    const PDH_MORE_DATA: u32 = 0x8000_07D2;

    /// Asks the display kernel for one structure; `None` if it does not know.
    ///
    /// # Safety
    /// `T` must be the plain-integer structure that `kind` fills.
    unsafe fn query<T: Copy>(handle: u32, kind: u32) -> Option<T> {
        let mut data = std::mem::MaybeUninit::<T>::zeroed();
        let mut args = QueryAdapterInfo {
            handle,
            kind,
            data: data.as_mut_ptr().cast(),
            size: size_of::<T>() as u32,
        };
        // SAFETY: `data` is writable for the size given, and all-zero is a
        // valid value for the integer structures used here.
        unsafe { (D3DKMTQueryAdapterInfo(&mut args) >= 0).then(|| data.assume_init()) }
    }

    pub fn gpus() -> Vec<GpuInfo> {
        let mut found = [AdapterInfo::default(); 32];
        let mut list = EnumAdapters2 {
            count: found.len() as u32,
            adapters: found.as_mut_ptr(),
        };
        // SAFETY: `list` points at `found` and gives its real length.
        if unsafe { D3DKMTEnumAdapters2(&mut list) } < 0 {
            return Vec::new();
        }
        let found = &found[..found.len().min(list.count as usize)];

        let mut cards: Vec<(String, GpuInfo)> = Vec::new();
        for adapter in found {
            // SAFETY: each constant is paired with the structure it fills, and
            // the handle is open until D3DKMTCloseAdapter.
            let card = unsafe { describe(adapter.handle) };
            // SAFETY: the handle came from D3DKMTEnumAdapters2, closed once.
            unsafe { D3DKMTCloseAdapter(&adapter.handle) };
            if let Some(card) = card {
                let luid = format!(
                    "luid_0x{:08x}_0x{:08x}_",
                    adapter.luid_high, adapter.luid_low
                );
                cards.push((luid, card));
            }
        }
        if cards.is_empty() {
            return Vec::new();
        }

        let (engines, memory) = counters().unwrap_or_default();
        cards
            .into_iter()
            .map(|(luid, mut card)| {
                card.usage_percent = busiest_engine(&engines, &luid);
                card.vram_used = memory
                    .iter()
                    .find(|(name, _)| name.starts_with(&luid))
                    .map(|(_, bytes)| *bytes as u64);
                card
            })
            .collect()
    }

    /// # Safety
    /// `handle` must be an open D3DKMT adapter handle.
    unsafe fn describe(handle: u32) -> Option<GpuInfo> {
        // SAFETY: see `query`; the types match the constants.
        let (kind, ids, names, segments, perf) = unsafe {
            (
                query::<u32>(handle, ADAPTER_TYPE)?,
                query::<DeviceIds>(handle, DEVICE_IDS)?,
                query::<RegistryInfo>(handle, REGISTRY_INFO),
                query::<[u64; 3]>(handle, SEGMENT_SIZE),
                query::<PerfData>(handle, PERF_DATA),
            )
        };
        // Virtual displays (remote desktop, USB docks) have no PCI vendor. On a
        // server without a card the software renderer lacks its flag, so its
        // id is checked too.
        let software = kind & SOFTWARE_DEVICE != 0 || (ids.vendor, ids.device) == (0x1414, 0x8C);
        if software || ids.vendor == 0 || ids.vendor > 0xFFFF {
            return None;
        }
        let device_id = format!("{:04X}:{:04X}", ids.vendor, ids.device);
        Some(GpuInfo {
            card: names
                .map(|n| text(&n.text[0]))
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| "-".to_string()),
            vendor: pci_vendor(&device_id).to_string(),
            device_id,
            driver: None,
            vram_total: segments.map(|s| s[0]).filter(|bytes| *bytes > 0),
            vram_used: None,
            usage_percent: None,
            temperature_c: perf
                .map(|p| p.temperature as f32 / 10.0)
                .filter(|t| *t > 0.0),
        })
    }

    fn text(wide: &[u16]) -> String {
        let end = wide.iter().position(|c| *c == 0).unwrap_or(wide.len());
        String::from_utf16_lossy(&wide[..end]).trim().to_string()
    }

    type Samples = Vec<(String, f64)>;

    /// `(engine usage, dedicated memory in use)` by counter instance.
    fn counters() -> Option<(Samples, Samples)> {
        let mut query = null_mut();
        // SAFETY: plain out-pointer; the query is closed below.
        if unsafe { PdhOpenQueryW(std::ptr::null(), 0, &mut query) } != 0 {
            return None;
        }
        let add = |path: &str| {
            let path: Vec<u16> = path.encode_utf16().chain([0]).collect();
            let mut counter = null_mut();
            // SAFETY: `query` is open and `path` ends in NUL.
            let status = unsafe { PdhAddEnglishCounterW(query, path.as_ptr(), 0, &mut counter) };
            (status == 0).then_some(counter)
        };
        let engines = add(r"\GPU Engine(*)\Utilization Percentage");
        let memory = add(r"\GPU Adapter Memory(*)\Dedicated Usage");
        // Usage is a rate, so it needs two samples.
        // SAFETY: `query` is open.
        unsafe { PdhCollectQueryData(query) };
        std::thread::sleep(std::time::Duration::from_millis(500));
        // SAFETY: `query` is open.
        unsafe { PdhCollectQueryData(query) };
        let read = |counter: Option<*mut c_void>| counter.map(samples).unwrap_or_default();
        let result = (read(engines), read(memory));
        // SAFETY: opened above, closed once; the counters go with it.
        unsafe { PdhCloseQuery(query) };
        Some(result)
    }

    fn samples(counter: *mut c_void) -> Samples {
        let (mut size, mut count) = (0u32, 0u32);
        // SAFETY: a size of 0 only asks how much room is needed.
        let status = unsafe {
            PdhGetFormattedCounterArrayW(
                counter,
                PDH_FMT_DOUBLE_NOCAP100,
                &mut size,
                &mut count,
                null_mut(),
            )
        };
        if status != PDH_MORE_DATA {
            return Vec::new();
        }
        // u64 keeps the buffer aligned for `CounterItem`.
        let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
        let items = buffer.as_mut_ptr().cast::<CounterItem>();
        // SAFETY: `buffer` holds at least `size` bytes.
        let status = unsafe {
            PdhGetFormattedCounterArrayW(
                counter,
                PDH_FMT_DOUBLE_NOCAP100,
                &mut size,
                &mut count,
                items,
            )
        };
        if status != 0 {
            return Vec::new();
        }
        // SAFETY: pdh wrote `count` items; their names point into `buffer`.
        unsafe { std::slice::from_raw_parts(items, count as usize) }
            .iter()
            // 0 and 1: valid data, new data.
            .filter(|item| item.status <= 1)
            .map(|item| {
                // SAFETY: NUL-terminated string inside `buffer`.
                let name = unsafe {
                    let len = (0..).take_while(|i| *item.name.add(*i) != 0).count();
                    String::from_utf16_lossy(std::slice::from_raw_parts(item.name, len))
                };
                (name.to_ascii_lowercase(), item.value)
            })
            .collect()
    }
}

#[cfg(target_os = "macos")]
pub fn gpus() -> Vec<GpuInfo> {
    std::process::Command::new("/usr/sbin/ioreg")
        .args(["-r", "-d", "1", "-w", "0", "-c", "IOAccelerator"])
        .output()
        .map(|out| from_ioreg(&String::from_utf8_lossy(&out.stdout)))
        .unwrap_or_default()
}

/// One card per `+-o` entry. Memory stays unknown: Apple's chips share the
/// main memory, so there is no total to compare with.
#[cfg(any(target_os = "macos", test))]
fn from_ioreg(text: &str) -> Vec<GpuInfo> {
    text.split("+-o ")
        .skip(1)
        .map(|entry| {
            let field = |key: &str| {
                let line = entry
                    .lines()
                    .find_map(|l| l.trim_start_matches([' ', '|']).strip_prefix(key))?;
                Some(line.trim_matches(['<', '>', '"']).to_string())
            };
            let card = field("\"model\" = ").unwrap_or_else(|| {
                let end = entry.find([' ', '<']).unwrap_or(entry.len());
                entry[..end].to_string()
            });
            let vendor = ["Apple", "AMD", "Intel", "NVIDIA"]
                .into_iter()
                .find(|v| card.starts_with(v))
                .unwrap_or("-");
            let usage = entry
                .split_once("\"Device Utilization %\"=")
                .and_then(|(_, rest)| rest.split([',', '}']).next()?.parse().ok());
            GpuInfo {
                vendor: vendor.to_string(),
                card,
                device_id: "-".to_string(),
                driver: field("\"CFBundleIdentifier\" = "),
                vram_total: None,
                vram_used: None,
                usage_percent: usage,
                temperature_c: None,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_is_the_busiest_engine_over_all_processes() {
        let sample = |name: &str, value| (name.to_string(), value);
        let samples = [
            sample(
                "pid_1_luid_0x00000000_0x00010f18_phys_0_eng_0_engtype_3d",
                20.0,
            ),
            sample(
                "pid_2_luid_0x00000000_0x00010f18_phys_0_eng_0_engtype_3d",
                15.0,
            ),
            sample(
                "pid_2_luid_0x00000000_0x00010f18_phys_0_eng_8_engtype_copy",
                30.0,
            ),
            sample(
                "pid_2_luid_0x00000000_0x00014768_phys_0_eng_0_engtype_3d",
                140.0,
            ),
        ];
        let usage = |luid| busiest_engine(&samples, luid);
        assert_eq!(usage("luid_0x00000000_0x00010f18_"), Some(35.0));
        assert_eq!(usage("luid_0x00000000_0x00014768_"), Some(100.0));
        assert_eq!(usage("luid_0x00000000_0x00000001_"), None);
    }

    #[test]
    fn ioreg_text_becomes_one_card_per_entry() {
        let text = r#"+-o AGXAcceleratorG13G  <class AGXAcceleratorG13G, id 0x1000004a5, registered, matched, active, busy 0 (0 ms), retain 60>
    {
      "CFBundleIdentifier" = "com.apple.AGXG13G"
      "PerformanceStatistics" = {"Tiler Utilization %"=7,"In use system memory"=349290496,"Device Utilization %"=12,"Renderer Utilization %"=11}
      "model" = "Apple M1"
    }

+-o SomeAccelerator  <class SomeAccelerator, id 0x1000004a6, registered>
    {
    }
"#;
        let cards = from_ioreg(text);
        assert_eq!(cards.len(), 2);
        assert_eq!(cards[0].card, "Apple M1");
        assert_eq!(cards[0].vendor, "Apple");
        assert_eq!(cards[0].driver.as_deref(), Some("com.apple.AGXG13G"));
        assert_eq!(cards[0].usage_percent, Some(12.0));
        assert_eq!(cards[1].card, "SomeAccelerator");
        assert_eq!(cards[1].usage_percent, None);
    }
}
