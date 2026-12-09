//! Spec §3.1: a paused VM can't be resumed in place, and a consumed VM can't be used again. The
//! cases under `tests/ui/` must fail to compile with exactly the recorded errors
//! (`TRYBUILD=overwrite cargo test -p propel-core --test typestate` re-records them).

#[test]
fn a_paused_vm_has_no_resume_and_is_consumed_by_snapshot_and_kill() {
    let t = trybuild::TestCases::new();
    t.compile_fail("tests/ui/*.rs");
}
