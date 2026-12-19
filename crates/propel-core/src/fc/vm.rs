//! [`Hypervisor`] over Firecracker (Linux, root, KVM): a cold boot is [`Instance::boot`] in the
//! first free slot; pause is [`crate::fc::api::FcApi::pause`]; a snapshot is a Full
//! `PUT /snapshot/create` followed by SIGKILL. There is no call that moves a VM back to running.

use crate::boot::linux::{BootSpec, GvisorBoot, Instance};
use crate::boot::{boot_failure, ms};
use crate::net::slots::{MAX_SLOTS, SlotNet};
use crate::vm::{
    BakeReport, Exited, Hypervisor, PausedVm, Ready, RunningVm, SnapshotFiles, StagingDir, VmHandle, VmSpec,
};
use crate::{PropelError, Result};
use propel_proto::guest::GuestMode;
use serde_json::json;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// How long a bake's guest gets to stop Paper and power off.
const BAKE_SHUTDOWN: Duration = Duration::from_secs(120);

/// How long `snapshot/create` into `dst` may take: it answers once the whole guest memory is
/// written, so the limit grows with the memory — ~1 s per 2 GiB on tmpfs. A disk gets as long as a
/// slow one needs (17 MB/s): the VM is paused and never resumes, so giving up loses its world. What
/// ends such a dump early is a stop ([`crate::boot::stop_requested`]).
pub fn snapshot_timeout(mem_mib: u32, on_disk: bool) -> Duration {
    let gib = u64::from(mem_mib).div_ceil(1024);
    Duration::from_secs(if on_disk {
        (60 * gib).max(120)
    } else {
        (5 * gib).max(60)
    })
}

/// The Firecracker hypervisor with the installed runtime assets.
#[derive(Debug, Clone)]
pub struct Firecracker {
    pub firecracker: PathBuf,
    pub kernel: PathBuf,
    pub rootfs: PathBuf,
    pub net: SlotNet,
    /// Instance dirs live under it (`/run/propel/instances`).
    pub instances: PathBuf,
    pub cgroup: bool,
    /// gVisor instead: sandboxes from this runtime (`firecracker`, `kernel` and `rootfs`
    /// unused).
    pub gvisor: Option<crate::gvisor::Runtime>,
}

/// A Full snapshot into `dst`, not synced to disk: `dst` is staging, read back on this boot and
/// removed, and what a snapshot keeps of it is synced at its commit
/// ([`crate::snapshots::commit`]). Firecracker's default, an `fsync` of both files before it
/// answers, would hold a dump staged on disk until its last byte is written.
pub fn snapshot_body(dst: &StagingDir) -> serde_json::Value {
    json!({
        "snapshot_type": "Full",
        "snapshot_path": dst.vmstate(),
        "mem_file_path": dst.mem(),
        "sync_snapshot_files": false,
    })
}

impl Firecracker {
    fn spec_with(&self, s: &VmSpec, mode: GuestMode, slot: u16, gvisor: Option<GvisorBoot>) -> BootSpec {
        BootSpec {
            gvisor,
            firecracker: self.firecracker.clone(),
            kernel: self.kernel.clone(),
            rootfs: self.rootfs.clone(),
            server_image: s.server_image.clone(),
            mode,
            vcpus: s.vcpus,
            mem_mib: s.mem_mib,
            fast_boot: s.fast_boot,
            net: self.net,
            slot,
            egress: s.egress,
            extra_ports: s.extra_ports.clone(),
            dir: self.instances.join(&s.id),
            id: s.id.clone(),
            cgroup: self.cgroup,
            ready_timeout: s.ready_timeout,
            forward: false,
            ready_log: match &s.ready {
                Ready::Slp => None,
                Ready::Log(re) => Some(re.clone()),
            },
            fail_on_log: s.fail_on_log.clone(),
            started: s.started.clone(),
        }
    }

    /// Boots in the first slot nobody holds.
    fn boot_any(&self, s: &VmSpec, mode: GuestMode, gvisor: Option<GvisorBoot>) -> Result<Instance> {
        for slot in 0..MAX_SLOTS {
            let spec = self.spec_with(s, mode, slot, gvisor.clone());
            match Instance::boot(&spec) {
                Err(PropelError::InUse { kind, .. }) if kind == crate::net::slots::SLOT_KIND => continue,
                Err(e) => {
                    // The error carries the logs' tails; the dir has nothing else.
                    let _ = std::fs::remove_dir_all(&spec.dir);
                    return Err(e);
                }
                ok => return ok,
            }
        }
        Err(PropelError::CapacityExhausted {
            unit: "slots".into(),
            resource: "network slots".into(),
            need: 1,
            available: 0,
            retry_after_s: propel_proto::error::DEFAULT_RETRY_AFTER_S,
        })
    }

    /// A run-mode gVisor boot of `image`: its sandbox root (built once per image).
    fn gvisor_run(&self, rt: &crate::gvisor::Runtime, image: &std::path::Path) -> Result<GvisorBoot> {
        let root = crate::gvisor::linux::ensure_root(rt, image)?;
        let launch = crate::gvisor::read_launch(
            &root,
            std::path::Path::new(propel_proto::guest::SERVER_DIR.trim_start_matches('/')),
        )?;
        Ok(GvisorBoot {
            runsc: rt.runsc.clone(),
            root,
            server_bind: None,
            run_mib: launch.vm.run_mib,
            tmp_mib: launch.vm.tmp_mib,
        })
    }

    /// A gVisor bake: the image unpacked beside it, mounted read-write over the bare rootfs,
    /// then packed back into the image (same size) once the guest powered off cleanly.
    fn gvisor_bake(
        &self,
        rt: &crate::gvisor::Runtime,
        spec: &VmSpec,
        during: &mut dyn FnMut(&VmHandle) -> Result<()>,
    ) -> Result<BakeReport> {
        crate::gvisor::linux::ensure_rootfs(rt)?;
        let img = &spec.server_image;
        // The guest (root in its sandbox) writes the server dir through the gofer: kept behind
        // a 0700 parent, so no other host user reaches what it makes there (a setuid file).
        let private = img.with_extension("d");
        let _ = std::fs::remove_dir_all(&private);
        let _guard = crate::fsx::RemoveOnDrop::new(&private);
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&private)
                .map_err(|e| PropelError::io("create", &private, e))?;
        }
        let scratch = private.join("server");
        crate::gvisor::linux::unpack(img, &scratch)?;
        let launch = crate::gvisor::read_launch(&scratch, std::path::Path::new(""))?;
        let g = GvisorBoot {
            runsc: rt.runsc.clone(),
            root: rt.rootfs_dir.clone(),
            server_bind: Some(scratch.clone()),
            run_mib: launch.vm.run_mib,
            tmp_mib: launch.vm.tmp_mib,
        };
        let report = self.finish_bake(self.boot_any(spec, GuestMode::Bake, Some(g))?, during)?;
        if report.paper_exit_code == 0 {
            let mib = std::fs::metadata(img)
                .map_err(|e| PropelError::io("stat", img, e))?
                .len()
                >> 20;
            let mke2fs = crate::tool::e2fsprogs("mke2fs")?;
            crate::tool::run(&mke2fs, &crate::boot::mke2fs_args(&scratch, img, mib), &[0])?;
        }
        Ok(report)
    }

    /// Runs `during` against the ready server, then shuts the bake down and reports it.
    fn finish_bake(
        &self,
        inst: Instance,
        during: &mut dyn FnMut(&VmHandle) -> Result<()>,
    ) -> Result<BakeReport> {
        // A failure drops (kills) the VM.
        during(&handle(&inst))?;
        let dir = inst.booted.dir.clone();
        let (boot_ms, done) = (inst.booted.timings_ms.boot_ms, inst.booted.paper_done_secs);
        let code = inst.finish_bake(BAKE_SHUTDOWN);
        // Read before the dir goes: the build reports it when Paper exited non-zero.
        let log_tail = crate::boot::tail(&dir.join(crate::fc::config::SERIAL_LOG), crate::boot::TAIL_LINES);
        let _ = std::fs::remove_dir_all(&dir);
        Ok(BakeReport {
            boot_ms,
            paper_done_secs: done,
            paper_exit_code: code?,
            log_tail,
        })
    }
}

fn handle(i: &Instance) -> VmHandle {
    let b = &i.booted;
    VmHandle {
        id: b.id.clone(),
        dir: b.dir.clone(),
        pid: b.firecracker_pid,
        slot: b.slot,
        direct: b.direct,
        log_offset: b.log_offset,
        boot_ms: b.timings_ms.boot_ms,
        paper_done_secs: b.paper_done_secs,
        slp: b.slp.clone(),
    }
}

fn exited(st: Option<std::process::ExitStatus>) -> Exited {
    st.map_or_else(Exited::default, Exited::from_status)
}

impl Hypervisor for Firecracker {
    fn backend(&self) -> propel_proto::api::BackendId {
        match self.gvisor {
            Some(_) => propel_proto::api::BackendId::Gvisor,
            None => propel_proto::api::BackendId::Firecracker,
        }
    }

    fn boot(&self, spec: &VmSpec) -> Result<Box<dyn RunningVm>> {
        let g = match &self.gvisor {
            Some(rt) => Some(self.gvisor_run(rt, &spec.server_image)?),
            None => None,
        };
        let inst = self.boot_any(spec, GuestMode::Run, g)?;
        Ok(Box::new(FcRunning {
            handle: handle(&inst),
            inst,
            mem_mib: spec.mem_mib,
        }))
    }

    fn bake(&self, spec: &VmSpec, during: &mut dyn FnMut(&VmHandle) -> Result<()>) -> Result<BakeReport> {
        if let Some(rt) = &self.gvisor {
            return self.gvisor_bake(rt, spec, during);
        }
        self.finish_bake(self.boot_any(spec, GuestMode::Bake, None)?, during)
    }
}

#[derive(Debug)]
struct FcRunning {
    handle: VmHandle,
    inst: Instance,
    mem_mib: u32,
}

impl RunningVm for FcRunning {
    fn handle(&self) -> &VmHandle {
        &self.handle
    }

    fn pause(self: Box<Self>) -> Result<Box<dyn PausedVm>> {
        let t = Instant::now();
        if let Err(e) = self.inst.pause_vm() {
            let err = boot_failure(format!("pause: {}", e.bare_message()), &self.handle.dir, &[]);
            self.inst.kill();
            return Err(err);
        }
        Ok(Box::new(FcPaused {
            handle: self.handle,
            inst: self.inst,
            pause_ms: ms(t.elapsed()),
            mem_mib: self.mem_mib,
        }))
    }

    fn kill(self: Box<Self>) -> Result<Exited> {
        Ok(exited(self.inst.kill()))
    }
}

#[derive(Debug)]
struct FcPaused {
    handle: VmHandle,
    inst: Instance,
    pause_ms: f64,
    mem_mib: u32,
}

impl PausedVm for FcPaused {
    fn handle(&self) -> &VmHandle {
        &self.handle
    }

    fn pause_ms(&self) -> f64 {
        self.pause_ms
    }

    fn snapshot_and_kill(
        self: Box<Self>,
        dst: &StagingDir,
        dumped: &mut dyn FnMut(),
    ) -> Result<(SnapshotFiles, Exited)> {
        let created = self.inst.snapshot_into(dst, self.mem_mib).inspect(|_| dumped());
        // The failure report reads fc.log, which outlives the VM.
        let created = created.map_err(|e| boot_failure(e.bare_message(), &self.handle.dir, &[]));
        let ex = exited(self.inst.kill());
        Ok((created?, ex))
    }

    fn kill(self: Box<Self>) -> Result<Exited> {
        Ok(exited(self.inst.kill()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_api_bodies_match_firecracker_1_18() {
        let dst = StagingDir::new("/run/propel/shm/staging/op_1");
        assert_eq!(
            snapshot_body(&dst),
            json!({"snapshot_type": "Full",
                   "snapshot_path": "/run/propel/shm/staging/op_1/vmstate",
                   "mem_file_path": "/run/propel/shm/staging/op_1/mem",
                   "sync_snapshot_files": false})
        );
    }

    #[test]
    fn a_snapshot_boot_is_not_forwarded_and_carries_its_readiness() {
        let fc = Firecracker {
            firecracker: "/fc".into(),
            kernel: "/k".into(),
            rootfs: "/r".into(),
            net: SlotNet::default(),
            instances: "/run/propel/instances".into(),
            cgroup: true,
            gvisor: None,
        };
        let spec = VmSpec {
            id: "bld-1".into(),
            server_image: "/img".into(),
            vcpus: 2,
            mem_mib: 2048,
            fast_boot: true,
            egress: propel_proto::guest::LaunchEgress::None,
            extra_ports: vec![8123],
            ready: Ready::Log(regex::Regex::new("x").unwrap()),
            ready_timeout: Duration::from_secs(300),
            fail_on_log: regex::RegexSet::new(["boom"]).unwrap(),
            started: Default::default(),
        };
        let b = fc.spec_with(&spec, GuestMode::Run, 7, None);
        assert_eq!(b.mode, GuestMode::Run);
        assert!(b.fast_boot);
        assert_eq!(snapshot_timeout(2048, false), Duration::from_secs(60));
        assert_eq!(snapshot_timeout(32 * 1024, false), Duration::from_secs(160));
        assert_eq!(snapshot_timeout(1024, true), Duration::from_secs(120));
        assert_eq!(snapshot_timeout(8 * 1024, true), Duration::from_secs(480));
        assert!(!b.forward);
        assert_eq!(b.slot, 7);
        assert_eq!(b.dir, PathBuf::from("/run/propel/instances/bld-1"));
        assert_eq!(b.ready_log.unwrap().as_str(), "x");
        assert_eq!(b.fail_on_log.patterns(), ["boom"]);
        assert_eq!(b.extra_ports, [8123]);
        let b = fc.spec_with(
            &VmSpec {
                ready: Ready::Slp,
                ..spec
            },
            GuestMode::Run,
            0,
            None,
        );
        assert!(b.ready_log.is_none());
    }
}
