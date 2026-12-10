use super::*;

#[test]
fn formatting_helpers() {
    assert_eq!(human_bytes(10), "10 B");
    assert_eq!(human_bytes(5 << 20), "5 MiB");
    assert_eq!(human_bytes(1536 << 20), "1.5 GiB");
    assert_eq!(ls_lines(&[]), ["No snapshots. `propel build` makes one."]);
}

#[test]
fn a_manifest_this_build_cant_read_lists_as_broken() {
    let mut s = propel_core::daemon::fake::snapshot();
    s.manifest.remove("artifacts");
    let r = Row::from_api(&s);
    assert_eq!(r.state, "broken");
    assert!(
        r.error.as_deref().unwrap().starts_with("unreadable manifest: "),
        "{:?}",
        r.error
    );
    let l = ls_lines(&[r]);
    assert!(
        l[1].contains(" broken ") && l[1].contains("unreadable manifest"),
        "{}",
        l[1]
    );
}

#[test]
fn rows_take_eligibility_and_the_hot_state_from_the_daemon() {
    let mut s = propel_core::daemon::fake::snapshot();
    s.eligible = false;
    s.hot_state = Some("missing".into());
    s.ineligible_reasons = vec![propel_proto::api::IneligibleReason {
        field: "fingerprint.host_kernel.release".into(),
        kind: propel_proto::api::IneligibleKind::Mismatch,
        snapshot: None,
        host: None,
    }];
    let r = Row::from_api(&s);
    assert_eq!((r.eligible, r.hot), (false, HotState::Missing));
    assert_eq!(r.ineligible, ["fingerprint.host_kernel.release"]);
    let l = ls_lines(&[r]);
    assert!(l[1].contains(" evicted ") && l[1].contains(" no "), "{}", l[1]);
    s.hot_state = None;
    assert_eq!(Row::from_api(&s).hot, HotState::None);
    s.hot_state = Some("bogus".into());
    assert_eq!(Row::from_api(&s).hot, HotState::None);
}

#[test]
fn inspect_lists_why_a_snapshot_is_ineligible() {
    let mut s = propel_core::daemon::fake::snapshot();
    s.eligible = false;
    s.ineligible_reasons = vec![propel_proto::api::IneligibleReason {
        field: "fingerprint.host_kernel.release".into(),
        kind: propel_proto::api::IneligibleKind::Mismatch,
        snapshot: Some("6.1".into()),
        host: Some("6.2".into()),
    }];
    let m: Snapshot<Manifest> = serde_json::from_value(serde_json::to_value(&s).unwrap()).unwrap();
    let l = inspect_lines(&m, false);
    assert!(l[0].ends_with("ready, not eligible here"), "{}", l[0]);
    assert!(
        l.iter()
            .any(|x| x == "  ✗ fingerprint.host_kernel.release (Mismatch): snapshot \"6.1\", host \"6.2\""),
        "{l:?}"
    );
}

#[test]
fn prune_and_warm_lines() {
    let r = PruneReport {
        dry_run: true,
        removed: vec![],
        freed_bytes: 0,
        kept: vec![],
        warnings: vec!["left x alone".into()],
    };
    assert_eq!(
        prune_lines(&r),
        [
            "Would remove 0 item(s), 0 B; 0 snapshot(s) kept",
            "  warning: left x alone"
        ]
    );
    let w: WarmReport = serde_json::from_value(serde_json::json!({
        "id": "snp_x", "rehydrated": false,
        "hot": {"kind": "tmpfs", "path": "/run/propel/shm/hot/snp_x.mem"},
        "verified_chunks": 0, "timings_ms": {}
    }))
    .unwrap();
    assert_eq!(
        warm_line(&w, false),
        "snp_x is already hot (tmpfs); 0 chunks verified"
    );
    assert_eq!(
        warm_line(&w, true),
        "snp_x is already hot (tmpfs at /run/propel/shm/hot/snp_x.mem); 0 chunks verified"
    );
}
