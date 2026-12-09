//! Memory-backing decision (spec §6.2): decided once at daemon start from the host probe, then
//! fixed for the daemon's lifetime. Pure, so every row of the decision table is a unit test.
//!
//! ```text
//! auto: hugetlb usable and the pool holds 1 hot snapshot + 1 instance → hugetlb-2m
//!       else apple-vz-nested                                          → env_unsupported
//!       else userfaultfd usable                                       → uffd-4k
//!       else                                                          → env_unsupported
//! file-4k is never chosen by auto; asked for explicitly it is refused wherever 4 KiB CoW turns
//! into Hyper-V remote TLB flushes (hyperv-nested, the enlightenment bit, apple-vz-nested).
//! ```

use crate::PropelError;
use crate::probe::{Classification, EnvClass, HostFacts, UffdFacts, sysfs_choice};
use serde::{Deserialize, Serialize};

/// `--memory-backing`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BackingRequest {
    Auto,
    Hugetlb,
    Uffd,
    #[serde(rename = "file-4k")]
    File4k,
}

/// What instances get (`Instance.memory_backing`, `Health.memory_backing.mode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MemoryBacking {
    /// Firecracker `File` backend on a hugetlbfs mem file.
    #[serde(rename = "hugetlb-2m")]
    Hugetlb2m,
    /// Firecracker `Uffd` backend: anonymous 4 KiB memory, faults served by the daemon.
    #[serde(rename = "uffd-4k")]
    Uffd4k,
    /// Firecracker `File` backend on the page cache (`MAP_PRIVATE`). Explicit opt-in only.
    #[serde(rename = "file-4k")]
    File4k,
}

impl MemoryBacking {
    pub fn as_str(self) -> &'static str {
        match self {
            MemoryBacking::Hugetlb2m => "hugetlb-2m",
            MemoryBacking::Uffd4k => "uffd-4k",
            MemoryBacking::File4k => "file-4k",
        }
    }
}

/// Default guest size the pool must hold (`[vm] memory_mib`, spec §5.3).
pub const DEFAULT_MEMORY_MIB: u64 = 2048;
/// Pages kept above the reservation when growing the pool (spec §3.3).
pub const POOL_SLACK_PAGES: u64 = 64;

/// 2 MiB pages one guest of `memory_mib` needs.
pub fn pages_for(memory_mib: u64) -> u64 {
    memory_mib.div_ceil(2)
}

/// Pages for one hot snapshot plus one instance of the default size, plus slack: the bar
/// `auto` sets for hugetlb-2m.
pub fn min_pool_pages() -> u64 {
    2 * pages_for(DEFAULT_MEMORY_MIB) + POOL_SLACK_PAGES
}

/// The facts the decision reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackingInput {
    pub env: EnvClass,
    pub hyperv_remote_tlb_flush: bool,
    /// hugetlbfs is registered and the 2 MiB pool exists.
    pub hugetlb_available: bool,
    /// Pool size a trial grow reached (`None`: not measured, e.g. not root).
    pub pool_pages: Option<u64>,
    pub need_pages: u64,
    pub uffd_ok: bool,
}

impl BackingInput {
    pub fn from_facts(f: &HostFacts, c: &Classification) -> Self {
        BackingInput {
            env: c.env,
            hyperv_remote_tlb_flush: c.hyperv_remote_tlb_flush == Some(true),
            hugetlb_available: f.hugetlb.fs_listed && f.hugetlb.sysfs_2m,
            pool_pages: f.hugetlb.trial.as_ref().map(|t| t.granted),
            need_pages: min_pool_pages(),
            uffd_ok: matches!(f.uffd, UffdFacts::Ok { .. }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackingDecision {
    pub mode: MemoryBacking,
    /// One sentence: why this mode (`Health.memory_backing.reason`).
    pub reason: String,
    pub warnings: Vec<String>,
}

const STALL: &str = "4 KiB copy-on-write memory turns into remote TLB flushes there (10–44 s stalls)";

fn unsupported(message: impl Into<String>, remedy: impl Into<String>) -> PropelError {
    PropelError::EnvUnsupported {
        message: message.into(),
        remedy: Some(remedy.into()),
    }
}

fn file_4k_hazard(i: &BackingInput) -> Option<&'static str> {
    if i.env == EnvClass::HypervNested {
        Some("hyperv-nested")
    } else if i.env == EnvClass::AppleVzNested {
        Some("apple-vz-nested")
    } else if i.hyperv_remote_tlb_flush {
        Some("a host advertising Hyper-V remote TLB flush")
    } else {
        None
    }
}

/// The hugetlb verdict: `Ok(reason)` if it can serve, else why not (and whether it's capacity).
fn hugetlb_verdict(i: &BackingInput) -> Result<String, (String, bool)> {
    if !i.hugetlb_available {
        return Err(("hugetlbfs with 2 MiB pages is not available".into(), false));
    }
    match i.pool_pages {
        Some(p) if p < i.need_pages => Err((
            format!(
                "the 2 MiB pool grew to only {p} of the {} pages one snapshot + one instance need",
                i.need_pages
            ),
            true,
        )),
        Some(p) => Ok(format!("hugetlbfs available; the pool grew to {p} pages")),
        None => Ok("hugetlbfs available (pool size not measured without root)".into()),
    }
}

pub fn decide(req: BackingRequest, i: &BackingInput) -> Result<BackingDecision, PropelError> {
    let ok = |mode, reason: String, warnings: Vec<String>| {
        Ok(BackingDecision {
            mode,
            reason,
            warnings,
        })
    };
    match req {
        BackingRequest::Auto => match hugetlb_verdict(i) {
            Ok(reason) => ok(MemoryBacking::Hugetlb2m, reason, vec![]),
            Err((why, _)) if i.env == EnvClass::AppleVzNested => Err(unsupported(
                format!(
                    "2 MiB hugepages are required on Apple nested KVM ({why}); 4 KiB memory stalls for over 9.5 minutes there"
                ),
                "enable hugetlbfs in the Lima VM (`propel vm destroy && propel setup` recreates it)",
            )),
            Err((why, _)) if i.uffd_ok => ok(
                MemoryBacking::Uffd4k,
                format!("{why}; falling back to userfaultfd with 4 KiB pages"),
                vec![],
            ),
            Err((why, _)) => Err(unsupported(
                format!("no usable memory backing: {why}, and userfaultfd is unavailable"),
                "run the daemon as root on a kernel with hugetlbfs or userfaultfd",
            )),
        },
        BackingRequest::Hugetlb => match hugetlb_verdict(i) {
            Ok(reason) => ok(MemoryBacking::Hugetlb2m, reason, vec![]),
            Err((_, true)) => Err(PropelError::CapacityExhausted {
                resource: "hugepages".into(),
                need: i.need_pages,
                available: i.pool_pages.unwrap_or(0),
                retry_after_s: 1,
            }),
            Err((why, false)) => Err(unsupported(
                format!("--memory-backing hugetlb: {why}"),
                "use --memory-backing auto, or enable hugetlbfs (CONFIG_HUGETLBFS)",
            )),
        },
        BackingRequest::Uffd => {
            if i.env == EnvClass::AppleVzNested {
                Err(unsupported(
                    "--memory-backing uffd is refused on apple-vz-nested: 4 KiB guest memory is unproven on Apple nested KVM",
                    "use --memory-backing auto (hugetlb-2m)",
                ))
            } else if !i.uffd_ok {
                Err(unsupported(
                    "--memory-backing uffd: userfaultfd is unavailable",
                    "run the daemon as root, or use --memory-backing auto",
                ))
            } else {
                ok(
                    MemoryBacking::Uffd4k,
                    "userfaultfd with 4 KiB pages (requested)".into(),
                    vec![],
                )
            }
        }
        BackingRequest::File4k => match file_4k_hazard(i) {
            Some(env) => Err(unsupported(
                format!("--memory-backing file-4k is refused on {env}: {STALL}"),
                "use --memory-backing auto",
            )),
            None => ok(
                MemoryBacking::File4k,
                "page-cache file with 4 KiB pages (requested)".into(),
                vec![format!(
                    "file-4k is measured only on AWS nested KVM (n=1); prefer --memory-backing auto on {}",
                    i.env
                )],
            ),
        },
    }
}

/// THP is `always` — required for the cold boot on apple-vz-nested (spec §6.1).
pub fn thp_always(raw: Option<&str>) -> bool {
    raw.and_then(sysfs_choice) == Some("always")
}

#[cfg(test)]
mod tests;
