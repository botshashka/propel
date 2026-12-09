// A paused VM has no way back to running except through a snapshot and a fresh restore.
use propel_core::vm::PausedVm;

fn resume_in_place(vm: Box<dyn PausedVm>) {
    vm.resume();
}

fn main() {}
