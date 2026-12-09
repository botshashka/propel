//! Host probe and environment classification (spec §6.1).
//!
//! [`HostFacts`] is everything `propel doctor` and the daemon learn about the host: raw values
//! only, gathered by [`collect`] (Linux) with no lasting side effects. Everything derived from
//! them — the environment class, whether KVM is usable, whether hugetlbfs can hold the default
//! working set — is a pure function of the facts, so it is tested from tables of captured runner
//! values instead of from whatever host the tests run on.

use crate::manifest::Arch;
use serde::{Deserialize, Serialize};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{CollectOptions, collect};

/// Where the host's KVM comes from (spec §6.1 "result" column).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EnvClass {
    /// No hypervisor below us.
    BareMetal,
    /// Nested under Hyper-V (Azure; most GitHub-hosted runners).
    HypervNested,
    /// Nested under KVM (AWS Nitro, GCP, a local QEMU).
    KvmNested,
    /// Nested under another x86 hypervisor (VMware, Xen, …).
    OtherNested,
    /// arm64 nested under Apple's Virtualization.framework (Lima on an M3+).
    AppleVzNested,
    /// arm64 nested under anything else.
    ArmNested,
}

impl EnvClass {
    pub fn as_str(self) -> &'static str {
        match self {
            EnvClass::BareMetal => "bare-metal",
            EnvClass::HypervNested => "hyperv-nested",
            EnvClass::KvmNested => "kvm-nested",
            EnvClass::OtherNested => "other-nested",
            EnvClass::AppleVzNested => "apple-vz-nested",
            EnvClass::ArmNested => "arm-nested",
        }
    }
}

impl std::fmt::Display for EnvClass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Opening `/dev/kvm` read-write.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum KvmAccess {
    Ok,
    Missing,
    PermissionDenied,
    Error { message: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KvmFacts {
    pub access: KvmAccess,
    /// `KVM_GET_API_VERSION`; KVM has answered 12 since Linux 2.6.22.
    pub api_version: Option<i32>,
    /// Extensions Firecracker requires that `KVM_CHECK_EXTENSION` reported absent.
    pub missing_extensions: Vec<String>,
}

impl KvmFacts {
    pub fn missing() -> Self {
        KvmFacts {
            access: KvmAccess::Missing,
            api_version: None,
            missing_extensions: vec![],
        }
    }
}

/// The KVM API version every Linux since 2.6.22 reports.
pub const KVM_API_VERSION: i32 = 12;

/// x86 CPUID values that classify the hypervisor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CpuidFacts {
    /// CPUID.1:ECX[31].
    pub hypervisor_bit: bool,
    /// CPUID 0x40000000 EBX‖ECX‖EDX, trailing NULs trimmed (`"Microsoft Hv"`, `"KVMKVMKVM"`).
    pub signature: Option<String>,
    /// CPUID 0x40000000 EAX: the highest hypervisor leaf.
    pub max_leaf: Option<u32>,
    /// Hyper-V CPUID 0x40000004 EAX (implementation recommendations), when the signature is Hyper-V.
    pub hyperv_recommendations_eax: Option<u32>,
}

/// Hyper-V `HV_X64_REMOTE_TLB_FLUSH_RECOMMENDED`: CPUID 0x40000004 EAX bit 2. When set, a guest
/// hypervisor's remote TLB flushes become hypercalls, the trigger of the [CF] 10–44 s stall on 4 KiB
/// CoW memory.
pub const HYPERV_REMOTE_TLB_FLUSH_BIT: u32 = 1 << 2;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DmiFacts {
    pub sys_vendor: Option<String>,
    pub product_name: Option<String>,
}

/// One trial grow of the 2 MiB pool, restored afterwards.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HugepageTrial {
    pub baseline: u64,
    pub requested: u64,
    /// `nr_hugepages` read back after the write: the kernel grants what it can find.
    pub granted: u64,
    /// The pool was written back to `baseline` (and read back equal).
    pub restored: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HugetlbFacts {
    /// `hugetlbfs` appears in `/proc/filesystems`.
    pub fs_listed: bool,
    /// `/sys/kernel/mm/hugepages/hugepages-2048kB/` exists.
    pub sysfs_2m: bool,
    pub nr_hugepages: Option<u64>,
    pub free_hugepages: Option<u64>,
    /// `None` when not attempted (not root, or no 2 MiB pool).
    pub trial: Option<HugepageTrial>,
    pub trial_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum UffdFacts {
    /// `UFFDIO_API` succeeded; `features` is what the kernel read back.
    Ok {
        features: u64,
    },
    /// The syscall exists but this user may not use it (`unprivileged_userfaultfd=0`).
    Denied {
        message: String,
    },
    Unavailable {
        message: String,
    },
}

/// `UFFD_FEATURE_MISSING_HUGETLBFS`.
pub const UFFD_FEATURE_MISSING_HUGETLBFS: u64 = 1 << 4;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostFacts {
    pub arch: Arch,
    pub kernel_release: String,
    pub kernel_version: String,
    pub cpu_model: Option<String>,
    pub is_root: bool,
    pub kvm: KvmFacts,
    /// x86_64 only.
    pub cpuid: Option<CpuidFacts>,
    pub dmi: DmiFacts,
    /// `systemd-detect-virt --vm` (`none`, `microsoft`, `kvm`, `amazon`, `apple`, …).
    pub detect_virt: Option<String>,
    pub hugetlb: HugetlbFacts,
    pub uffd: UffdFacts,
    /// `/sys/kernel/mm/transparent_hugepage/enabled`, raw (`always [madvise] never`).
    pub thp: Option<String>,
    /// `dmesg` has "Using hypercall for remote TLB flush"; `None` when dmesg isn't readable.
    pub dmesg_remote_tlb_flush: Option<bool>,
}

/// The classification and the evidence for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Classification {
    pub env: EnvClass,
    /// Plain-English evidence, e.g. `CPUID hypervisor "Microsoft Hv", DMI "Microsoft Corporation"`.
    pub evidence: String,
    /// The vendor names a hypervisor that DMI agrees with (`Microsoft` / `Amazon` / …), or DMI
    /// says nothing either way.
    pub corroborated: bool,
    /// The Hyper-V remote-TLB-flush recommendation bit; `None` when not under Hyper-V.
    pub hyperv_remote_tlb_flush: Option<bool>,
}

fn dmi_vendor_is(dmi: &DmiFacts, needles: &[&str]) -> Option<bool> {
    let v = dmi.sys_vendor.as_deref()?.to_ascii_lowercase();
    if v.is_empty() {
        return None;
    }
    Some(needles.iter().any(|n| v.contains(n)))
}

/// Classifies the host from its facts. Pure.
pub fn classify(f: &HostFacts) -> Classification {
    match f.arch {
        Arch::X86_64 => classify_x86(f),
        Arch::Aarch64 => classify_arm(f),
    }
}

fn classify_x86(f: &HostFacts) -> Classification {
    let vendor = f.dmi.sys_vendor.as_deref().unwrap_or("unknown");
    let Some(c) = f.cpuid.as_ref().filter(|c| c.hypervisor_bit) else {
        return Classification {
            env: EnvClass::BareMetal,
            evidence: format!("CPUID hypervisor bit clear, DMI {vendor:?}"),
            corroborated: true,
            hyperv_remote_tlb_flush: None,
        };
    };
    let sig = c.signature.as_deref().unwrap_or("");
    let (env, dmi_says) = if sig == "Microsoft Hv" {
        (EnvClass::HypervNested, dmi_vendor_is(&f.dmi, &["microsoft"]))
    } else if sig == "KVMKVMKVM" {
        (
            EnvClass::KvmNested,
            dmi_vendor_is(
                &f.dmi,
                &[
                    "amazon",
                    "google",
                    "qemu",
                    "red hat",
                    "openstack",
                    "digitalocean",
                    "hetzner",
                ],
            ),
        )
    } else {
        (EnvClass::OtherNested, None)
    };
    let hyperv_remote_tlb_flush = (env == EnvClass::HypervNested)
        .then(|| {
            c.hyperv_recommendations_eax
                .map(|eax| eax & HYPERV_REMOTE_TLB_FLUSH_BIT != 0)
        })
        .flatten();
    Classification {
        env,
        evidence: format!("CPUID hypervisor {sig:?}, DMI {vendor:?}"),
        corroborated: dmi_says.unwrap_or(true),
        hyperv_remote_tlb_flush,
    }
}

fn classify_arm(f: &HostFacts) -> Classification {
    let vendor = f.dmi.sys_vendor.as_deref().unwrap_or("unknown");
    let virt = f.detect_virt.as_deref().map(str::trim);
    let apple_dmi = dmi_vendor_is(&f.dmi, &["apple"]) == Some(true);
    let env = match virt {
        Some("apple") => EnvClass::AppleVzNested,
        Some(_) if apple_dmi => EnvClass::AppleVzNested,
        Some("none") => EnvClass::BareMetal,
        Some(_) => EnvClass::ArmNested,
        None if apple_dmi => EnvClass::AppleVzNested,
        // No systemd-detect-virt: a `*.metal` product is bare metal; anything else is assumed
        // nested, the conservative answer for every backing rule.
        None if f
            .dmi
            .product_name
            .as_deref()
            .is_some_and(|p| p.ends_with(".metal")) =>
        {
            EnvClass::BareMetal
        }
        None => EnvClass::ArmNested,
    };
    Classification {
        env,
        evidence: format!(
            "systemd-detect-virt {:?}, DMI {vendor:?}",
            virt.unwrap_or("unavailable")
        ),
        corroborated: true,
        hyperv_remote_tlb_flush: None,
    }
}

/// The selected value of a sysfs choice file (`always [madvise] never` → `madvise`).
pub fn sysfs_choice(raw: &str) -> Option<&str> {
    let start = raw.find('[')? + 1;
    let end = start + raw[start..].find(']')?;
    Some(&raw[start..end])
}

/// `KVM` is usable: opened read-write, API 12, nothing Firecracker needs is missing.
pub fn kvm_usable(k: &KvmFacts) -> bool {
    k.access == KvmAccess::Ok && k.api_version == Some(KVM_API_VERSION) && k.missing_extensions.is_empty()
}

/// Splits a 12-byte CPUID vendor signature into text (trailing NULs trimmed).
pub fn cpuid_signature(ebx: u32, ecx: u32, edx: u32) -> String {
    let mut b = Vec::with_capacity(12);
    for r in [ebx, ecx, edx] {
        b.extend_from_slice(&r.to_le_bytes());
    }
    while b.last() == Some(&0) {
        b.pop();
    }
    String::from_utf8_lossy(&b).into_owned()
}

/// `HugePages_Total`-style `key: value` lookup in `/proc/meminfo`-shaped text.
pub fn meminfo_value(meminfo: &str, key: &str) -> Option<u64> {
    meminfo.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        (k.trim() == key).then(|| v.split_whitespace().next()?.parse().ok())?
    })
}

/// The `model name` (x86) or a `CPU implementer/part` summary (arm64) from `/proc/cpuinfo`.
pub fn cpu_model(cpuinfo: &str) -> Option<String> {
    let field = |name: &str| {
        cpuinfo.lines().find_map(|l| {
            let (k, v) = l.split_once(':')?;
            (k.trim() == name).then(|| v.trim().to_owned())
        })
    };
    if let Some(m) = field("model name").filter(|m| !m.is_empty()) {
        return Some(m);
    }
    match (field("CPU implementer"), field("CPU part")) {
        (Some(i), Some(p)) => Some(format!("arm64 implementer {i} part {p}")),
        _ => None,
    }
}

#[cfg(test)]
pub(crate) mod tests;
