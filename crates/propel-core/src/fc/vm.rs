//! [`Hypervisor`] over Firecracker (Linux, root, KVM): a cold boot is [`Instance::boot`] in the
//! first free slot; pause is [`crate::fc::api::FcApi::pause`]; a snapshot is a Full
//! `PUT /snapshot/create` followed by SIGKILL. There is no call that moves a VM back to running.

use crate::boot::linux::{BootSpec, Instance};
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

/// How long `snapshot/create` may take: it answers once the whole guest memory is written
/// (~1 s per 2 GiB on tmpfs), so the limit grows with the memory.
pub fn snapshot_timeout(mem_mib: u32) -> Duration {
    Duration::from_secs(60).max(Duration::from_secs(5 * u64::from(mem_mib).div_ceil(1024)))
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
}

/// A Full snapshot into `dst`.
pub fn snapshot_body(dst: &StagingDir) -> serde_json::Value {
    json!({
        "snapshot_type": "Full",
        "snapshot_path": dst.vmstate(),
        "mem_file_path": dst.mem(),
    })
}

impl Firecracker {
    fn spec(&self, s: &VmSpec, mode: GuestMode, slot: u16) -> BootSpec {
        BootSpec {
            firecracker: self.firecracker.clone(),
            kernel: self.kernel.clone(),
            rootfs: self.rootfs.clone(),
            server_image: s.server_image.clone(),
            mode,
            vcpus: s.vcpus,
            mem_mib: s.mem_mib,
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
        }
    }

    /// Boots in the first slot nobody holds.
    fn boot_any(&self, s: &VmSpec, mode: GuestMode) -> Result<Instance> {
        for slot in 0..MAX_SLOTS {
            let spec = self.spec(s, mode, slot);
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
            resource: "network slots".into(),
            need: 1,
            available: 0,
            retry_after_s: propel_proto::error::DEFAULT_RETRY_AFTER_S,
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
    fn boot(&self, spec: &VmSpec) -> Result<Box<dyn RunningVm>> {
        let inst = self.boot_any(spec, GuestMode::Run)?;
        Ok(Box::new(FcRunning {
            handle: handle(&inst),
            inst,
            mem_mib: spec.mem_mib,
        }))
    }

    fn bake(&self, spec: &VmSpec) -> Result<BakeReport> {
        let inst = self.boot_any(spec, GuestMode::Bake)?;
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
        if let Err(e) = self.inst.api().pause() {
            let err = boot_failure(format!("pause: {e}"), &self.handle.dir, &[]);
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

    fn snapshot_and_kill(self: Box<Self>, dst: &StagingDir) -> Result<(SnapshotFiles, Exited)> {
        let t = Instant::now();
        let created = self
            .inst
            .api_with(snapshot_timeout(self.mem_mib))
            .put("/snapshot/create", &snapshot_body(dst));
        let create_ms = ms(t.elapsed());
        // The failure report reads fc.log, which outlives the VM.
        let failure = created
            .as_ref()
            .err()
            .map(|e| boot_failure(format!("snapshot/create: {e}"), &self.handle.dir, &[]));
        let ex = exited(self.inst.kill());
        if let Some(e) = failure {
            return Err(e);
        }
        Ok((
            SnapshotFiles {
                vmstate: dst.vmstate(),
                mem: dst.mem(),
                create_ms,
            },
            ex,
        ))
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
                   "mem_file_path": "/run/propel/shm/staging/op_1/mem"})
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
        };
        let spec = VmSpec {
            id: "bld-1".into(),
            server_image: "/img".into(),
            vcpus: 2,
            mem_mib: 2048,
            egress: propel_proto::guest::LaunchEgress::None,
            extra_ports: vec![8123],
            ready: Ready::Log(regex::Regex::new("x").unwrap()),
            ready_timeout: Duration::from_secs(300),
        };
        let b = fc.spec(&spec, GuestMode::Run, 7);
        assert_eq!(b.mode, GuestMode::Run);
        assert_eq!(snapshot_timeout(2048), Duration::from_secs(60));
        assert_eq!(snapshot_timeout(32 * 1024), Duration::from_secs(160));
        assert!(!b.forward);
        assert_eq!(b.slot, 7);
        assert_eq!(b.dir, PathBuf::from("/run/propel/instances/bld-1"));
        assert_eq!(b.ready_log.unwrap().as_str(), "x");
        assert_eq!(b.extra_ports, [8123]);
        let b = fc.spec(
            &VmSpec {
                ready: Ready::Slp,
                ..spec
            },
            GuestMode::Run,
            0,
        );
        assert!(b.ready_log.is_none());
    }
}
