// snapshot_and_kill consumes the VM: nothing can pause, resume or snapshot it again.
use propel_core::vm::{PausedVm, StagingDir};

fn snapshot_twice(vm: Box<dyn PausedVm>, dst: &StagingDir) {
    let _ = vm.snapshot_and_kill(dst, &mut || {});
    let _ = vm.kill();
}

fn main() {}
