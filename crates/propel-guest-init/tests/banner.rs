//! Outside PID 1 the guest init only prints its banner: how the host sanity-checks a build.

#[test]
fn running_outside_pid_1_prints_the_banner_and_exits_0() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_propel-guest-init"))
        .output()
        .unwrap();
    assert!(out.status.success());
    let s = String::from_utf8(out.stdout).unwrap();
    assert!(
        s.starts_with(&format!("propel-guest-init {} (", env!("CARGO_PKG_VERSION"))),
        "{s}"
    );
    assert!(s.contains("vsock 52") && s.contains("vsock 53"), "{s}");
}
