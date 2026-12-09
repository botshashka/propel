//! macOS client requirements (spec §5.5): Apple M3 or later and macOS ≥ 15 (nested
//! virtualization), and `limactl` ≥ 2.0. Parsing is pure; [`collect`] runs the three commands.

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
    MacFacts {
        chip: first_line("sysctl", &["-n", "machdep.cpu.brand_string"]),
        macos_version: first_line("sw_vers", &["-productVersion"]),
        limactl: first_line("limactl", &["--version"]),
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
    fn collect_never_panics() {
        // Real values on macOS; all `None`/absent elsewhere.
        let f = collect();
        if !cfg!(target_os = "macos") {
            assert_eq!(f.macos_version, None);
        }
    }
}
