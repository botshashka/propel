// pause consumes the running VM: the only handle left is the paused one.
use propel_core::vm::RunningVm;

fn pause_then_poke(vm: Box<dyn RunningVm>) {
    let _paused = vm.pause();
    let _ = vm.kill();
}

fn main() {}
