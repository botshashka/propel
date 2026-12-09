//! Gathering [`HostFacts`] on Linux. Thin syscall/sysfs wrappers: the interpretation lives in the
//! pure functions of the parent module, and these run for real on the KVM runners of
//! `m1-verify.yml` (unit tests can't open `/dev/kvm` or grow the hugepage pool).

use super::*;
use std::ffi::CStr;
use std::path::Path;
use std::process::Command;

#[derive(Debug, Clone, Copy, Default)]
pub struct CollectOptions {
    /// Trial-grow the 2 MiB pool by this many pages above its baseline, then restore it. Needs
    /// root; `0` skips the trial.
    pub hugepage_trial_pages: u64,
}

const HUGEPAGES_2M: &str = "/sys/kernel/mm/hugepages/hugepages-2048kB";

fn read_trim(p: impl AsRef<Path>) -> Option<String> {
    std::fs::read_to_string(p).ok().map(|s| s.trim().to_owned())
}

fn read_u64(p: impl AsRef<Path>) -> Option<u64> {
    read_trim(p)?.parse().ok()
}

pub fn collect(opts: CollectOptions) -> HostFacts {
    let (kernel_release, kernel_version) = uname();
    let arch = Arch::host().unwrap_or(Arch::X86_64);
    // SAFETY: geteuid has no preconditions.
    let is_root = unsafe { libc::geteuid() } == 0;
    let cpuinfo = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let dmesg_remote_tlb_flush = is_root.then(dmesg_remote_tlb_flush).flatten();
    HostFacts {
        arch,
        kernel_release,
        kernel_version,
        cpu_model: cpu_model(&cpuinfo),
        is_root,
        kvm: kvm(arch),
        cpuid: cpuid(),
        dmi: DmiFacts {
            sys_vendor: read_trim("/sys/class/dmi/id/sys_vendor").filter(|s| !s.is_empty()),
            product_name: read_trim("/sys/class/dmi/id/product_name").filter(|s| !s.is_empty()),
        },
        detect_virt: detect_virt(),
        hugetlb: hugetlb(is_root, opts.hugepage_trial_pages),
        uffd: uffd(),
        thp: read_trim("/sys/kernel/mm/transparent_hugepage/enabled"),
        dmesg_remote_tlb_flush,
    }
}

fn uname() -> (String, String) {
    // SAFETY: utsname is plain old data; uname fills it.
    let mut u: libc::utsname = unsafe { std::mem::zeroed() };
    if unsafe { libc::uname(&mut u) } != 0 {
        return (String::new(), String::new());
    }
    let s = |f: &[libc::c_char]| {
        // SAFETY: uname NUL-terminates every field within its array.
        unsafe { CStr::from_ptr(f.as_ptr()) }
            .to_string_lossy()
            .into_owned()
    };
    (s(&u.release), s(&u.version))
}

// <linux/kvm.h>
const KVM_GET_API_VERSION: libc::c_ulong = 0xAE00;
const KVM_CHECK_EXTENSION: libc::c_ulong = 0xAE03;

/// `KVM_CAP_*` Firecracker v1.18 requires (vmm/src/arch/*/kvm.rs).
fn required_extensions(arch: Arch) -> &'static [(&'static str, libc::c_ulong)] {
    match arch {
        Arch::X86_64 => &[
            ("KVM_CAP_IRQCHIP", 0),
            ("KVM_CAP_USER_MEMORY", 3),
            ("KVM_CAP_SET_TSS_ADDR", 4),
            ("KVM_CAP_EXT_CPUID", 7),
            ("KVM_CAP_MP_STATE", 14),
            ("KVM_CAP_IRQFD", 32),
            ("KVM_CAP_PIT2", 33),
            ("KVM_CAP_PIT_STATE2", 35),
            ("KVM_CAP_IOEVENTFD", 36),
            ("KVM_CAP_ADJUST_CLOCK", 39),
            ("KVM_CAP_VCPU_EVENTS", 41),
            ("KVM_CAP_DEBUGREGS", 50),
            ("KVM_CAP_XSAVE", 55),
            ("KVM_CAP_XCRS", 56),
        ],
        Arch::Aarch64 => &[
            ("KVM_CAP_IRQCHIP", 0),
            ("KVM_CAP_USER_MEMORY", 3),
            ("KVM_CAP_MP_STATE", 14),
            ("KVM_CAP_IRQFD", 32),
            ("KVM_CAP_IOEVENTFD", 36),
            ("KVM_CAP_ONE_REG", 70),
            ("KVM_CAP_DEVICE_CTRL", 89),
            ("KVM_CAP_ARM_PSCI_0_2", 102),
        ],
    }
}

fn kvm(arch: Arch) -> KvmFacts {
    // SAFETY: a NUL-terminated literal path; the fd is closed below.
    let fd = unsafe { libc::open(c"/dev/kvm".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        let access = match e.raw_os_error() {
            Some(libc::ENOENT) | Some(libc::ENXIO) | Some(libc::ENODEV) => KvmAccess::Missing,
            Some(libc::EACCES) | Some(libc::EPERM) => KvmAccess::PermissionDenied,
            _ => KvmAccess::Error {
                message: e.to_string(),
            },
        };
        return KvmFacts {
            access,
            api_version: None,
            missing_extensions: vec![],
        };
    }
    // SAFETY: both ioctls take an integer argument and only read it.
    let api = unsafe { libc::ioctl(fd, KVM_GET_API_VERSION as _, 0) };
    let missing_extensions = required_extensions(arch)
        .iter()
        .filter(|(_, cap)| unsafe { libc::ioctl(fd, KVM_CHECK_EXTENSION as _, *cap) } <= 0)
        .map(|(name, _)| (*name).to_owned())
        .collect();
    // SAFETY: fd is ours.
    unsafe { libc::close(fd) };
    KvmFacts {
        access: KvmAccess::Ok,
        api_version: (api >= 0).then_some(api),
        missing_extensions,
    }
}

#[cfg(target_arch = "x86_64")]
fn cpuid() -> Option<CpuidFacts> {
    use std::arch::x86_64::__cpuid;
    // CPUID is unprivileged and always present on x86_64.
    #[allow(unused_unsafe)]
    let leaf1 = unsafe { __cpuid(1) };
    let hypervisor_bit = leaf1.ecx & (1 << 31) != 0;
    if !hypervisor_bit {
        return Some(CpuidFacts {
            hypervisor_bit,
            signature: None,
            max_leaf: None,
            hyperv_recommendations_eax: None,
        });
    }
    #[allow(unused_unsafe)]
    let h = unsafe { __cpuid(0x4000_0000) };
    let signature = cpuid_signature(h.ebx, h.ecx, h.edx);
    let hyperv_recommendations_eax = (signature == "Microsoft Hv" && h.eax >= 0x4000_0004).then(|| {
        #[allow(unused_unsafe)]
        let r = unsafe { __cpuid(0x4000_0004) };
        r.eax
    });
    Some(CpuidFacts {
        hypervisor_bit,
        signature: Some(signature),
        max_leaf: Some(h.eax),
        hyperv_recommendations_eax,
    })
}

#[cfg(not(target_arch = "x86_64"))]
fn cpuid() -> Option<CpuidFacts> {
    None
}

fn detect_virt() -> Option<String> {
    // Exits 1 when it prints "none"; stdout is the answer either way.
    let out = Command::new("systemd-detect-virt").arg("--vm").output().ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (!s.is_empty()).then_some(s)
}

fn dmesg_remote_tlb_flush() -> Option<bool> {
    let out = Command::new("dmesg").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let log = String::from_utf8_lossy(&out.stdout);
    Some(log.contains("Using hypercall for remote TLB flush"))
}

fn hugetlb(is_root: bool, trial_pages: u64) -> HugetlbFacts {
    let fs_listed = std::fs::read_to_string("/proc/filesystems").is_ok_and(|s| {
        s.lines()
            .any(|l| l.split_whitespace().last() == Some("hugetlbfs"))
    });
    let dir = Path::new(HUGEPAGES_2M);
    let sysfs_2m = dir.is_dir();
    let nr = dir.join("nr_hugepages");
    let mut f = HugetlbFacts {
        fs_listed,
        sysfs_2m,
        nr_hugepages: read_u64(&nr),
        free_hugepages: read_u64(dir.join("free_hugepages")),
        trial: None,
        trial_error: None,
    };
    if !(is_root && sysfs_2m && trial_pages > 0) {
        return f;
    }
    let Some(baseline) = f.nr_hugepages else {
        f.trial_error = Some(format!("{} unreadable", nr.display()));
        return f;
    };
    let requested = baseline + trial_pages;
    if let Err(e) = std::fs::write(&nr, requested.to_string()) {
        f.trial_error = Some(format!("write {}: {e}", nr.display()));
        return f;
    }
    let granted = read_u64(&nr).unwrap_or(0);
    let restored = std::fs::write(&nr, baseline.to_string()).is_ok() && read_u64(&nr) == Some(baseline);
    f.trial = Some(HugepageTrial {
        baseline,
        requested,
        granted,
        restored,
    });
    f
}

// <linux/userfaultfd.h>: _IOWR(0xAA, 0x3F, struct uffdio_api { u64 api, features, ioctls; })
const UFFDIO_API: libc::c_ulong = 0xC018_AA3F;
const UFFD_API: u64 = 0xAA;

#[repr(C)]
struct UffdioApi {
    api: u64,
    features: u64,
    ioctls: u64,
}

fn uffd() -> UffdFacts {
    // SAFETY: userfaultfd takes only flags and returns an fd or -1.
    let fd =
        unsafe { libc::syscall(libc::SYS_userfaultfd, libc::O_CLOEXEC | libc::O_NONBLOCK) } as libc::c_int;
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        return match e.raw_os_error() {
            Some(libc::EPERM) | Some(libc::EACCES) => UffdFacts::Denied {
                message: format!("{e} (vm.unprivileged_userfaultfd=0; the daemon runs as root)"),
            },
            _ => UffdFacts::Unavailable {
                message: e.to_string(),
            },
        };
    }
    // features = 0 asks the kernel to report everything it supports.
    let mut api = UffdioApi {
        api: UFFD_API,
        features: 0,
        ioctls: 0,
    };
    // SAFETY: UFFDIO_API reads and writes exactly one uffdio_api.
    let rc = unsafe { libc::ioctl(fd, UFFDIO_API as _, &mut api as *mut UffdioApi) };
    let err = std::io::Error::last_os_error();
    // SAFETY: fd is ours.
    unsafe { libc::close(fd) };
    if rc != 0 {
        return UffdFacts::Unavailable {
            message: format!("UFFDIO_API: {err}"),
        };
    }
    UffdFacts::Ok {
        features: api.features,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs on any Linux test host: whatever it finds must be self-consistent, and the probe must
    /// leave the hugepage pool where it was (no trial without root).
    #[test]
    fn collect_runs_and_is_self_consistent() {
        let before = read_u64(Path::new(HUGEPAGES_2M).join("nr_hugepages"));
        let f = collect(CollectOptions::default());
        assert!(!f.kernel_release.is_empty());
        assert_eq!(f.arch, Arch::host().unwrap());
        assert!(f.hugetlb.trial.is_none());
        assert_eq!(read_u64(Path::new(HUGEPAGES_2M).join("nr_hugepages")), before);
        if f.kvm.access != KvmAccess::Ok {
            assert_eq!(f.kvm.api_version, None);
        }
        if cfg!(target_arch = "x86_64") {
            assert!(f.cpuid.is_some());
        }
        // Classification never panics on real facts.
        let _ = classify(&f);
    }
}
