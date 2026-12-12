//! macOS client requirements (spec §5.5): Apple silicon and macOS ≥ 15, and `limactl` ≥ 2.0.
//! An Apple M3 or later runs Firecracker under nested virtualization; on an M1/M2 the Lima VM has
//! no `/dev/kvm` and its daemon runs the gVisor backend (unmeasured there); plus the host shape the Lima VM's defaults derive from
//! (performance cores, RAM). Parsing is pure; [`collect`] runs the commands.

use serde::{Deserialize, Serialize};
use std::process::Command;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MacFacts {
    /// `sysctl -n machdep.cpu.brand_string`, e.g. `Apple M3 Pro`.
    pub chip: Option<String>,
    /// `sw_vers -productVersion`, e.g. `15.3.1`.
    pub macos_version: Option<String>,
    /// First line of `limactl --version`, e.g. `limactl version 2.0.3`; `None` if not on PATH.
    pub limactl: Option<String>,
    /// `sysctl -n hw.perflevel0.physicalcpu` (performance cores), else `hw.physicalcpu`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub perf_cores: Option<u32>,
    /// `sysctl -n hw.memsize`, bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_bytes: Option<u64>,
}

fn first_line(cmd: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(cmd).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .map(|l| l.trim().to_owned())
        .filter(|l| !l.is_empty())
}

pub fn collect() -> MacFacts {
    let sysctl = |k: &str| first_line("sysctl", &["-n", k]);
    MacFacts {
        chip: sysctl("machdep.cpu.brand_string"),
        macos_version: first_line("sw_vers", &["-productVersion"]),
        limactl: first_line("limactl", &["--version"]),
        perf_cores: sysctl("hw.perflevel0.physicalcpu")
            .or_else(|| sysctl("hw.physicalcpu"))
            .and_then(|s| s.parse().ok()),
        memory_bytes: sysctl("hw.memsize").and_then(|s| s.parse().ok()),
    }
}

/// `Apple M3 Pro` → 3. `None` for Intel or unrecognised chips.
pub fn apple_chip_generation(brand: &str) -> Option<u32> {
    let rest = brand.trim().strip_prefix("Apple M")?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// `15.3.1` → (15, 3); `26` → (26, 0).
pub fn parse_version(s: &str) -> Option<(u32, u32)> {
    let mut it = s.trim().split('.');
    let major = it.next()?.parse().ok()?;
    let minor = it.next().map_or(Some(0), |m| m.parse().ok())?;
    Some((major, minor))
}

/// `limactl version 2.0.3` → (2, 0).
pub fn limactl_version(line: &str) -> Option<(u32, u32)> {
    parse_version(line.trim().rsplit(' ').next()?.trim_start_matches('v'))
}

/// The Lima VM's shape: vCPUs and memory/disk in GiB, and whether it gets nested
/// virtualization (an Apple M3 or later: Firecracker; else gVisor in a plain VM).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmShape {
    pub cpus: u32,
    pub memory_gib: u32,
    pub disk_gib: u32,
    #[serde(default = "nested_default")]
    pub nested: bool,
}

fn nested_default() -> bool {
    true
}

/// Whether this Mac can give the Lima VM nested virtualization: an Apple M[`MIN_CHIP`] or later.
/// An unknown chip counts as able (the doctor refuses one that isn't Apple silicon).
pub fn nested_capable(f: &MacFacts) -> bool {
    f.chip
        .as_deref()
        .and_then(apple_chip_generation)
        .is_none_or(|g| g >= MIN_CHIP)
}

/// The most vCPUs the VM gets by default.
pub const MAX_DEFAULT_CPUS: u32 = 8;
/// The most memory the VM gets by default: room for two 2 GiB Paper guests (Firecracker, M3+:
/// they share their snapshot's pages; an M1/M2's gVisor sandboxes each hold their whole memory,
/// so fewer fit) beside the L1's own needs, while leaving the Mac most of its RAM. The VM sleeps when unused (spec §5.5), and
/// `propel vm config --memory 8GiB` (or more) gives it room for more at once.
pub const MAX_DEFAULT_MEMORY_GIB: u32 = 6;
/// What macOS keeps by default.
pub const HOST_RESERVE_GIB: u32 = 6;
/// The least memory the VM gets: one 2 GiB guest's 2 MiB pool with its snapshot
/// ([`crate::backing::min_pool_pages`], 4224 MiB) plus the L1's own needs. Less, and the daemon
/// refuses to start.
pub const MIN_MEMORY_GIB: u32 = 6;

/// A Mac whose RAM leaves macOS less than [`HOST_RESERVE_GIB`] beside the smallest VM: the
/// doctor warns (the VM still gets [`MIN_MEMORY_GIB`]).
pub fn tight_host(f: &MacFacts) -> Option<u32> {
    let gib = u32::try_from(f.memory_bytes? >> 30).unwrap_or(u32::MAX);
    (gib < MIN_MEMORY_GIB + HOST_RESERVE_GIB).then_some(gib)
}
pub const DEFAULT_DISK_GIB: u32 = 60;
/// The smallest disk `propel vm config` accepts: the OS, the runtime and a few snapshots.
pub const MIN_DISK_GIB: u32 = 20;

impl VmShape {
    /// Spec §5.5: `min(8, performance cores)` vCPUs, `min(6 GiB, RAM − 6 GiB)` (at least
    /// [`MIN_MEMORY_GIB`]) and 60 GiB of disk. Unknown facts take the maximum.
    pub fn default_for(f: &MacFacts) -> VmShape {
        let cpus = f
            .perf_cores
            .filter(|&c| c > 0)
            .map_or(MAX_DEFAULT_CPUS, |c| c.min(MAX_DEFAULT_CPUS));
        let memory_gib = f.memory_bytes.map_or(MAX_DEFAULT_MEMORY_GIB, |b| {
            let gib = u32::try_from(b >> 30).unwrap_or(u32::MAX);
            gib.saturating_sub(HOST_RESERVE_GIB)
                .clamp(MIN_MEMORY_GIB, MAX_DEFAULT_MEMORY_GIB)
        });
        VmShape {
            cpus,
            memory_gib,
            disk_gib: DEFAULT_DISK_GIB,
            nested: nested_capable(f),
        }
    }
}

pub const MIN_CHIP: u32 = 3;
pub const MIN_MACOS: (u32, u32) = (15, 0);
pub const MIN_LIMA: (u32, u32) = (2, 0);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chip_generations() {
        for (brand, g) in [
            ("Apple M1", Some(1)),
            ("Apple M2 Max", Some(2)),
            ("Apple M3 Pro", Some(3)),
            ("Apple M4", Some(4)),
            ("Apple M10 Ultra", Some(10)),
            ("Intel(R) Core(TM) i9-9980HK CPU @ 2.40GHz", None),
            ("Apple Mx", None),
            ("", None),
        ] {
            assert_eq!(apple_chip_generation(brand), g, "{brand}");
        }
    }

    #[test]
    fn versions() {
        assert_eq!(parse_version("15.3.1"), Some((15, 3)));
        assert_eq!(parse_version("26"), Some((26, 0)));
        assert_eq!(parse_version("14.7\n"), Some((14, 7)));
        assert_eq!(parse_version("x.1"), None);
        assert_eq!(parse_version("15.x"), None);
        assert_eq!(limactl_version("limactl version 2.0.3"), Some((2, 0)));
        assert_eq!(limactl_version("limactl version v1.2.1"), Some((1, 2)));
        assert_eq!(limactl_version("limactl version"), None);
    }

    #[test]
    fn default_shapes() {
        let f = |cores, gib: Option<u64>| MacFacts {
            perf_cores: cores,
            memory_bytes: gib.map(|g| g << 30),
            ..MacFacts::default()
        };
        let s = |c, m| VmShape {
            cpus: c,
            memory_gib: m,
            disk_gib: 60,
            nested: true,
        };
        // M3 Pro 36 GiB (6 P-cores), M3 Max 128 GiB (12 P-cores), M3 16/12/8 GiB, unknown host.
        assert_eq!(VmShape::default_for(&f(Some(6), Some(36))), s(6, 6));
        assert_eq!(VmShape::default_for(&f(Some(12), Some(128))), s(8, 6));
        assert_eq!(VmShape::default_for(&f(Some(4), Some(16))), s(4, 6));
        assert_eq!(VmShape::default_for(&f(Some(4), Some(12))), s(4, 6));
        // 11 or 8 GiB: RAM − 6 GiB is under the floor; the floor wins (and the doctor warns).
        assert_eq!(VmShape::default_for(&f(Some(4), Some(11))), s(4, 6));
        assert_eq!(VmShape::default_for(&f(Some(4), Some(8))), s(4, 6));
        assert_eq!(tight_host(&f(None, Some(8))), Some(8));
        assert_eq!(tight_host(&f(None, Some(11))), Some(11));
        assert_eq!(tight_host(&f(None, Some(12))), None);
        assert_eq!(tight_host(&f(None, None)), None);
        // The floor holds one default instance's pool and its snapshot, plus 1 GiB for the L1.
        assert!(u64::from(MIN_MEMORY_GIB) << 10 >= crate::backing::min_pool_pages() * 2 + 1024);
        assert_eq!(VmShape::default_for(&f(Some(0), None)), s(8, 6));
        assert_eq!(VmShape::default_for(&f(None, Some(1 << 20))), s(8, 6));
        // An M1/M2 gets a plain VM (gVisor); an M3+ or an unknown chip a nested one.
        let chip = |c: &str| MacFacts {
            chip: Some(c.into()),
            ..MacFacts::default()
        };
        assert!(!VmShape::default_for(&chip("Apple M1")).nested);
        assert!(!VmShape::default_for(&chip("Apple M2 Max")).nested);
        assert!(VmShape::default_for(&chip("Apple M3")).nested);
        assert!(VmShape::default_for(&chip("Intel(R) Core(TM) i9")).nested);
        assert!(nested_capable(&MacFacts::default()));
        let old: VmShape = serde_json::from_str(r#"{"cpus":4,"memory_gib":6,"disk_gib":60}"#).unwrap();
        assert!(old.nested, "a shape from an older propel is nested");
        // Missing fields parse (older fake probes).
        let m: MacFacts =
            serde_json::from_str(r#"{"chip":"Apple M3","macos_version":"15.0","limactl":null}"#).unwrap();
        assert_eq!((m.perf_cores, m.memory_bytes), (None, None));
    }

    #[test]
    fn collect_never_panics() {
        // Real values on macOS; all `None`/absent elsewhere.
        let f = collect();
        if cfg!(target_os = "macos") {
            assert!(f.perf_cores.is_some() && f.memory_bytes.is_some(), "{f:?}");
        } else {
            assert_eq!(f.macos_version, None);
        }
    }
}
