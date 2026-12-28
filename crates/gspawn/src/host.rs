/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! Facts about the machine the agent runs on.

/// What the broker needs to know about this host.
pub struct HostFacts {
    /// The box's own host name. Empty when it has none.
    pub hostname: String,
    /// CPU architecture as Rust names it, for example `x86_64`.
    pub arch: String,
    /// Logical cores available to this process, at least 1.
    pub cores: u32,
    /// Total physical memory in bytes.
    pub memory_bytes: u64,
}

impl HostFacts {
    pub fn detect() -> HostFacts {
        let cores = std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .try_into()
            .unwrap_or(u32::MAX);
        HostFacts {
            hostname: hostname().trim().to_string(),
            arch: std::env::consts::ARCH.to_string(),
            cores,
            memory_bytes: total_memory(),
        }
    }
}

#[cfg(target_os = "linux")]
fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default()
}

#[cfg(not(target_os = "linux"))]
fn hostname() -> String {
    sysinfo::System::host_name().unwrap_or_default()
}

#[cfg(target_os = "linux")]
fn total_memory() -> u64 {
    let meminfo = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    parse_meminfo_total(&meminfo)
}

/// Reads `MemTotal: <n> kB` and returns bytes, or 0 when absent.
#[cfg(any(target_os = "linux", test))]
fn parse_meminfo_total(meminfo: &str) -> u64 {
    meminfo
        .lines()
        .find_map(|l| l.strip_prefix("MemTotal:"))
        .and_then(|rest| {
            rest.trim()
                .trim_end_matches("kB")
                .trim()
                .parse::<u64>()
                .ok()
        })
        .map_or(0, |kb| kb * 1024)
}

#[cfg(not(target_os = "linux"))]
fn total_memory() -> u64 {
    sysinfo::System::new().map_or(0, |mut sys| {
        sys.refresh_memory();
        sys.total_memory()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_facts_are_plausible() {
        let h = HostFacts::detect();
        assert!(h.cores >= 1 && h.memory_bytes > 0 && !h.arch.is_empty());
        assert!(!h.hostname.is_empty() && h.hostname.trim() == h.hostname);
    }

    #[test]
    fn meminfo_total_is_converted_to_bytes() {
        let text = "MemFree: 1 kB\nMemTotal:       16384 kB\n";
        assert_eq!(parse_meminfo_total(text), 16384 * 1024);
        assert_eq!(parse_meminfo_total("nothing"), 0);
    }
}
