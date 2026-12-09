//! `propel doctor` (spec §5.1, §6): the host probe and backing decision as a list of checks, each
//! with a plain-English summary and, when it fails, the one command that fixes it. Building the
//! report is pure; the CLI renders it as text or as the `propel.doctor/v1` JSON below.

use crate::assets::installed::InstalledAssets;
use crate::assets::{AssetLock, AssetPlan, AssetStore, GuestPayload};
use crate::backing::{self, BackingDecision, BackingInput, BackingRequest};
use crate::digest::Digest;
use crate::macos::{self, MacFacts};
use crate::manifest::Arch;
use crate::probe::{self, EnvClass, HostFacts, KvmAccess, UffdFacts};
use crate::{PropelError, assets::arch_str};
use serde::{Deserialize, Serialize};

pub const SCHEMA: &str = "propel.doctor/v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Pass,
    Warn,
    Fail,
    Skip,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Check {
    pub id: String,
    pub title: String,
    pub status: Status,
    pub summary: String,
    /// The exact command (or action) that fixes a `fail`/`warn`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
    /// Internals shown with `-v` (CPUID values, sysfs paths, …).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

fn check(id: &str, title: &str, status: Status, summary: impl Into<String>) -> Check {
    Check {
        id: id.into(),
        title: title.into(),
        status,
        summary: summary.into(),
        fix: None,
        detail: None,
    }
}

impl Check {
    fn fix(mut self, f: impl Into<String>) -> Self {
        self.fix = Some(f.into());
        self
    }
    fn detail(mut self, d: impl Into<String>) -> Self {
        self.detail = Some(d.into());
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostSummary {
    pub os: String,
    pub arch: String,
    pub kernel: Option<String>,
    pub cpu: Option<String>,
    pub env: Option<EnvClass>,
    pub evidence: Option<String>,
    /// CPUID 0x40000004 EAX bit 2 under Hyper-V (`None` elsewhere).
    pub hyperv_remote_tlb_flush: Option<bool>,
    pub root: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AssetsState {
    Installed,
    Missing,
    Outdated,
    /// This binary embeds the stub guest init and can't install assets.
    DevBuild,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetsStatus {
    pub state: AssetsState,
    pub provider: String,
    /// The `assets_hash` this build installs (`None` for a dev build).
    pub expected: Option<Digest>,
    pub installed: Option<Digest>,
    pub summary: String,
    pub detail: Option<String>,
}

impl AssetsStatus {
    /// Compares what `store` holds with what this build would install.
    pub fn evaluate(
        store: &AssetStore,
        lock: &AssetLock,
        arch: Arch,
        payload: crate::Result<GuestPayload>,
    ) -> AssetsStatus {
        let installed = InstalledAssets::read(store);
        let base = |state, expected, summary: String, detail| AssetsStatus {
            state,
            provider: lock.provider.clone(),
            expected,
            installed: installed.as_ref().map(|i| i.assets_hash),
            summary,
            detail,
        };
        let payload = match payload {
            Ok(p) => p,
            Err(_) => {
                return base(
                    AssetsState::DevBuild,
                    None,
                    "dev build without the guest init; it can't install runtime assets".into(),
                    None,
                );
            }
        };
        let plan = AssetPlan::new(lock, arch, payload);
        let want = plan.assets_hash();
        match &installed {
            None => base(AssetsState::Missing, Some(want), "not installed".into(), None),
            Some(i) => match i.mismatch(&plan) {
                None => base(
                    AssetsState::Installed,
                    Some(want),
                    format!("installed: {}", plan.summary()),
                    Some(format!("assets_hash {want} under {}", store.runtime.display())),
                ),
                Some(why) => base(AssetsState::Outdated, Some(want), "out of date".into(), Some(why)),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorReport {
    pub schema: String,
    /// No check failed.
    pub ok: bool,
    pub version: String,
    pub host: HostSummary,
    pub checks: Vec<Check>,
    /// The `--memory-backing auto` decision the daemon would make (Linux).
    pub memory_backing: Option<BackingDecision>,
    pub assets: Option<AssetsStatus>,
    /// Raw probe values (Linux).
    pub facts: Option<HostFacts>,
    /// Raw requirement values (macOS).
    pub macos: Option<MacFacts>,
}

impl DoctorReport {
    fn finish(mut self) -> Self {
        self.ok = !self.checks.iter().any(|c| c.status == Status::Fail);
        self
    }

    /// The first failure as an error (`env_unsupported`, exit 8), for the exit status.
    pub fn failure(&self) -> Option<PropelError> {
        let c = self.checks.iter().find(|c| c.status == Status::Fail)?;
        Some(PropelError::EnvUnsupported {
            message: format!("{}: {}", c.title, c.summary),
            remedy: c.fix.clone(),
        })
    }
}

fn gib(pages: u64) -> String {
    format!("{:.1} GiB", pages as f64 * 2.0 / 1024.0)
}

fn kvm_check(f: &HostFacts, env: Option<EnvClass>) -> Check {
    const T: &str = "KVM";
    let k = &f.kvm;
    match &k.access {
        KvmAccess::Missing => {
            let fix = match (f.arch, env) {
                (Arch::Aarch64, _) => {
                    "this host has no KVM; Propel's gVisor backend for hosts without KVM arrives in v0.2"
                }
                (_, Some(EnvClass::BareMetal)) => {
                    "enable virtualization (Intel VT-x / AMD-V) in the firmware"
                }
                _ => "enable nested virtualization for this VM, or use a host with /dev/kvm",
            };
            check("kvm", T, Status::Fail, "no /dev/kvm on this host").fix(fix)
        }
        KvmAccess::PermissionDenied if !f.is_root => check(
            "kvm",
            T,
            Status::Warn,
            "/dev/kvm is root-only here (fine for the daemon, which runs as root)",
        )
        .fix("sudo propel doctor"),
        KvmAccess::PermissionDenied => check("kvm", T, Status::Fail, "/dev/kvm can't be opened even as root")
            .fix("check /dev/kvm permissions and SELinux/AppArmor policy"),
        KvmAccess::Error { message } => check(
            "kvm",
            T,
            Status::Fail,
            format!("opening /dev/kvm failed: {message}"),
        ),
        KvmAccess::Ok if k.api_version != Some(probe::KVM_API_VERSION) => check(
            "kvm",
            T,
            Status::Fail,
            format!(
                "KVM API version {:?}, need {}",
                k.api_version,
                probe::KVM_API_VERSION
            ),
        ),
        KvmAccess::Ok if !k.missing_extensions.is_empty() => check(
            "kvm",
            T,
            Status::Fail,
            format!(
                "KVM lacks what Firecracker needs: {}",
                k.missing_extensions.join(", ")
            ),
        )
        .fix("use a newer host kernel"),
        KvmAccess::Ok => check(
            "kvm",
            T,
            Status::Pass,
            format!("/dev/kvm is usable (API {})", probe::KVM_API_VERSION),
        ),
    }
}

fn env_label(env: EnvClass) -> &'static str {
    match env {
        EnvClass::BareMetal => "bare metal",
        EnvClass::HypervNested => "nested under Hyper-V",
        EnvClass::KvmNested => "nested under KVM",
        EnvClass::OtherNested => "nested under another hypervisor",
        EnvClass::AppleVzNested => "nested under Apple Virtualization (Lima)",
        EnvClass::ArmNested => "nested arm64 VM",
    }
}

fn hugepages_check(f: &HostFacts, env: EnvClass) -> Check {
    const T: &str = "Hugepages";
    let h = &f.hugetlb;
    let need = backing::min_pool_pages();
    if !(h.fs_listed && h.sysfs_2m) {
        let status = if env == EnvClass::AppleVzNested {
            Status::Fail
        } else {
            Status::Warn
        };
        return check(
            "hugepages",
            T,
            status,
            "2 MiB hugepages (hugetlbfs) are unavailable",
        )
        .fix("use a kernel with CONFIG_HUGETLBFS")
        .detail(format!(
            "hugetlbfs in /proc/filesystems: {}; hugepages-2048kB in sysfs: {}",
            h.fs_listed, h.sysfs_2m
        ));
    }
    let detail = format!(
        "nr_hugepages={:?} free={:?}; need {need} pages for 1 snapshot + 1 instance of {} MiB",
        h.nr_hugepages,
        h.free_hugepages,
        backing::DEFAULT_MEMORY_MIB
    );
    if let Some(e) = &h.trial_error {
        return check(
            "hugepages",
            T,
            Status::Warn,
            format!("couldn't trial-grow the pool: {e}"),
        )
        .detail(detail);
    }
    match &h.trial {
        None => check(
            "hugepages",
            T,
            Status::Skip,
            "available; pool size not measured without root",
        )
        .fix("sudo propel doctor")
        .detail(detail),
        Some(t) if !t.restored => check(
            "hugepages",
            T,
            Status::Warn,
            format!(
                "the pool grew to {} pages but didn't shrink back to {}",
                t.granted, t.baseline
            ),
        )
        .fix(format!(
            "echo {} | sudo tee /proc/sys/vm/nr_hugepages",
            t.baseline
        ))
        .detail(detail),
        Some(t) if t.granted < need => check(
            "hugepages",
            T,
            Status::Warn,
            format!(
                "the pool grew to only {} of {need} pages ({}): memory is short or fragmented",
                t.granted,
                gib(t.granted)
            ),
        )
        .detail(detail),
        Some(t) => check(
            "hugepages",
            T,
            Status::Pass,
            format!(
                "the pool can grow to {} pages ({}); restored to {}",
                t.granted,
                gib(t.granted),
                t.baseline
            ),
        )
        .detail(detail),
    }
}

fn uffd_check(f: &HostFacts) -> Check {
    const T: &str = "userfaultfd";
    match &f.uffd {
        UffdFacts::Ok { features } => check("userfaultfd", T, Status::Pass, "available").detail(format!(
            "UFFDIO_API features {features:#x} (MISSING_HUGETLBFS: {})",
            features & probe::UFFD_FEATURE_MISSING_HUGETLBFS != 0
        )),
        UffdFacts::Denied { .. } if !f.is_root => check(
            "userfaultfd",
            T,
            Status::Skip,
            "root-only here (fine: the daemon runs as root)",
        )
        .fix("sudo propel doctor"),
        UffdFacts::Denied { message } | UffdFacts::Unavailable { message } => check(
            "userfaultfd",
            T,
            Status::Warn,
            "unavailable (only needed without hugepages)",
        )
        .detail(message.clone()),
    }
}

/// The Linux report.
pub fn linux_report(f: &HostFacts, assets: AssetsStatus) -> DoctorReport {
    let c = probe::classify(f);
    let mut checks = vec![kvm_check(f, Some(c.env))];

    let mut env =
        check("environment", "Environment", Status::Pass, env_label(c.env)).detail(c.evidence.clone());
    if !c.corroborated {
        env.status = Status::Warn;
        env.summary = format!("{} (DMI vendor doesn't confirm the hypervisor)", env_label(c.env));
    }
    checks.push(env);

    if c.env == EnvClass::HypervNested {
        let eax = f.cpuid.as_ref().and_then(|x| x.hyperv_recommendations_eax);
        let dmesg = match f.dmesg_remote_tlb_flush {
            Some(true) => "; dmesg confirms \"Using hypercall for remote TLB flush\"",
            Some(false) => "; dmesg doesn't mention it",
            None => "",
        };
        let (summary, d) = match (c.hyperv_remote_tlb_flush, eax) {
            (Some(true), Some(eax)) => (
                "Hyper-V flushes guest TLBs by hypercall: 2 MiB hugepages are required here",
                format!("CPUID 0x40000004 EAX={eax:#x}, bit 2 (remote TLB flush recommended) = 1{dmesg}"),
            ),
            (_, Some(eax)) => (
                "Hyper-V doesn't recommend remote TLB flush hypercalls",
                format!("CPUID 0x40000004 EAX={eax:#x}, bit 2 = 0{dmesg}"),
            ),
            _ => (
                "Hyper-V recommendation leaf not readable",
                format!("CPUID max leaf below 0x40000004{dmesg}"),
            ),
        };
        checks.push(check("hyperv_tlb_flush", "Hyper-V TLB flush", Status::Pass, summary).detail(d));
    }

    checks.push(hugepages_check(f, c.env));
    checks.push(uffd_check(f));

    if f.arch == Arch::Aarch64 {
        let always = backing::thp_always(f.thp.as_deref());
        let sel = f
            .thp
            .as_deref()
            .and_then(probe::sysfs_choice)
            .unwrap_or("unknown");
        let t = if always {
            check("thp", "Transparent hugepages", Status::Pass, "always")
        } else if c.env == EnvClass::AppleVzNested {
            check(
                "thp",
                "Transparent hugepages",
                Status::Fail,
                format!("{sel}: cold boots take over 10 minutes on Apple nested KVM without `always`"),
            )
            .fix("echo always | sudo tee /sys/kernel/mm/transparent_hugepage/enabled")
        } else {
            check("thp", "Transparent hugepages", Status::Pass, sel.to_owned())
        };
        checks.push(t);
    }

    let decision = backing::decide(BackingRequest::Auto, &BackingInput::from_facts(f, &c));
    let memory_backing = match &decision {
        Ok(d) => {
            checks.push(
                check("memory_backing", "Memory backing", Status::Pass, d.mode.as_str())
                    .detail(d.reason.clone()),
            );
            Some(d.clone())
        }
        Err(e) => {
            let (msg, fix) = match e {
                PropelError::EnvUnsupported { message, remedy } => (message.clone(), remedy.clone()),
                other => (other.to_string(), None),
            };
            let mut ch = check("memory_backing", "Memory backing", Status::Fail, msg);
            ch.fix = fix;
            checks.push(ch);
            None
        }
    };

    let a = match assets.state {
        AssetsState::Installed => check("assets", "Runtime assets", Status::Pass, assets.summary.clone()),
        AssetsState::Missing => {
            check("assets", "Runtime assets", Status::Fail, "not installed").fix("sudo propel setup")
        }
        AssetsState::Outdated => check(
            "assets",
            "Runtime assets",
            Status::Fail,
            "out of date for this propel build",
        )
        .fix("sudo propel setup"),
        AssetsState::DevBuild => {
            check("assets", "Runtime assets", Status::Warn, assets.summary.clone()).fix("cargo xtask dist")
        }
    };
    checks.push(match &assets.detail {
        Some(d) => a.detail(d.clone()),
        None => a,
    });

    DoctorReport {
        schema: SCHEMA.into(),
        ok: false,
        version: crate::VERSION.into(),
        host: HostSummary {
            os: "linux".into(),
            arch: arch_str(f.arch).into(),
            kernel: Some(f.kernel_release.clone()),
            cpu: f.cpu_model.clone(),
            env: Some(c.env),
            evidence: Some(c.evidence),
            hyperv_remote_tlb_flush: c.hyperv_remote_tlb_flush,
            root: f.is_root,
        },
        checks,
        memory_backing,
        assets: Some(assets),
        facts: Some(f.clone()),
        macos: None,
    }
    .finish()
}

/// The macOS report: requirements for the Lima bridge, which itself arrives in M5.
pub fn macos_report(m: &MacFacts) -> DoctorReport {
    let mut checks = Vec::new();
    let chip_gen = m.chip.as_deref().and_then(macos::apple_chip_generation);
    checks.push(match (chip_gen, m.chip.as_deref()) {
        (Some(g), Some(chip)) if g >= macos::MIN_CHIP => {
            check("apple_silicon", "Apple silicon", Status::Pass, chip.to_owned())
        }
        (Some(_), Some(chip)) => check(
            "apple_silicon",
            "Apple silicon",
            Status::Fail,
            format!("{chip}: nested virtualization needs an Apple M3 or later"),
        )
        .fix("on M1/M2 Macs, Propel's gVisor backend arrives in v0.2; until then use a Linux host with KVM"),
        (_, chip) => check(
            "apple_silicon",
            "Apple silicon",
            Status::Fail,
            format!(
                "{}: Propel on macOS needs Apple silicon (M3 or later)",
                chip.unwrap_or("unknown CPU")
            ),
        )
        .fix("use a Linux host with KVM"),
    });
    let os = m.macos_version.as_deref().and_then(macos::parse_version);
    checks.push(match (os, m.macos_version.as_deref()) {
        (Some(v), Some(s)) if v >= macos::MIN_MACOS => check("macos", "macOS", Status::Pass, s.to_owned()),
        (_, s) => check(
            "macos",
            "macOS",
            Status::Fail,
            format!(
                "{}: nested virtualization needs macOS 15 or later",
                s.unwrap_or("unknown version")
            ),
        )
        .fix("update macOS (System Settings → General → Software Update)"),
    });
    let lima = m.limactl.as_deref().and_then(macos::limactl_version);
    checks.push(match (lima, m.limactl.as_deref()) {
        (Some(v), Some(s)) if v >= macos::MIN_LIMA => check("lima", "Lima", Status::Pass, s.to_owned()),
        (Some(_), Some(s)) => check(
            "lima",
            "Lima",
            Status::Fail,
            format!("{s}: Propel needs Lima 2.0 or later"),
        )
        .fix("brew upgrade lima"),
        _ => check("lima", "Lima", Status::Fail, "limactl is not installed").fix("brew install lima"),
    });
    checks.push(check(
        "bridge",
        "Lima bridge",
        Status::Skip,
        "the macOS Lima bridge (propel-vm) arrives in M5",
    ));
    DoctorReport {
        schema: SCHEMA.into(),
        ok: false,
        version: crate::VERSION.into(),
        host: HostSummary {
            os: "macos".into(),
            arch: std::env::consts::ARCH.into(),
            kernel: None,
            cpu: m.chip.clone(),
            env: None,
            evidence: None,
            hyperv_remote_tlb_flush: None,
            root: false,
        },
        checks,
        memory_backing: None,
        assets: None,
        facts: None,
        macos: Some(m.clone()),
    }
    .finish()
}

#[cfg(test)]
mod tests;
