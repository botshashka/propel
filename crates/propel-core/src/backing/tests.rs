use super::*;
use crate::probe::tests::{arm, aws_intel, azure_amd};
use crate::probe::{EnvClass, classify};
use EnvClass::*;

const ENVS: [EnvClass; 6] = [
    BareMetal,
    HypervNested,
    KvmNested,
    OtherNested,
    AppleVzNested,
    ArmNested,
];

/// The hugetlb states a host can be in.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Pool {
    Unavailable,
    Unmeasured,
    Short,
    Enough,
}

fn input(env: EnvClass, tlb: bool, pool: Pool, uffd_ok: bool) -> BackingInput {
    BackingInput {
        env,
        hyperv_remote_tlb_flush: tlb,
        hugetlb_available: pool != Pool::Unavailable,
        pool_pages: match pool {
            Pool::Short => Some(100),
            Pool::Enough => Some(5248),
            _ => None,
        },
        need_pages: min_pool_pages(),
        uffd_ok,
    }
}

#[test]
fn pool_arithmetic() {
    assert_eq!(pages_for(2048), 1024);
    assert_eq!(pages_for(2049), 1025);
    assert_eq!(pages_for(1), 1);
    assert_eq!(min_pool_pages(), 2 * 1024 + 64);
}

/// Every combination of env × TLB-flush bit × pool × uffd × request, against the rules of
/// spec §6.2 stated independently of `decide`'s control flow.
#[test]
fn exhaustive_decision_table() {
    let pools = [Pool::Unavailable, Pool::Unmeasured, Pool::Short, Pool::Enough];
    let reqs = [
        BackingRequest::Auto,
        BackingRequest::Hugetlb,
        BackingRequest::Uffd,
        BackingRequest::File4k,
    ];
    let mut rows = 0;
    for env in ENVS {
        for tlb in [false, true] {
            for pool in pools {
                for uffd in [false, true] {
                    for req in reqs {
                        rows += 1;
                        let i = input(env, tlb, pool, uffd);
                        let got = decide(req, &i);
                        let hugetlb_ok = matches!(pool, Pool::Unmeasured | Pool::Enough);
                        let ctx = format!("{env} tlb={tlb} {pool:?} uffd={uffd} {req:?}: {got:?}");
                        match req {
                            BackingRequest::Auto => {
                                if hugetlb_ok {
                                    assert_eq!(got.unwrap().mode, MemoryBacking::Hugetlb2m, "{ctx}");
                                } else if env == AppleVzNested || !uffd {
                                    assert_eq!(got.unwrap_err().exit_code(), 8, "{ctx}");
                                } else {
                                    assert_eq!(got.unwrap().mode, MemoryBacking::Uffd4k, "{ctx}");
                                }
                            }
                            BackingRequest::Hugetlb => match pool {
                                Pool::Unavailable => assert_eq!(got.unwrap_err().exit_code(), 8, "{ctx}"),
                                Pool::Short => assert_eq!(got.unwrap_err().exit_code(), 7, "{ctx}"),
                                _ => assert_eq!(got.unwrap().mode, MemoryBacking::Hugetlb2m, "{ctx}"),
                            },
                            BackingRequest::Uffd => {
                                if env == AppleVzNested || !uffd {
                                    assert_eq!(got.unwrap_err().exit_code(), 8, "{ctx}");
                                } else {
                                    assert_eq!(got.unwrap().mode, MemoryBacking::Uffd4k, "{ctx}");
                                }
                            }
                            BackingRequest::File4k => {
                                if env == HypervNested || env == AppleVzNested || tlb {
                                    let e = got.unwrap_err();
                                    assert_eq!(e.exit_code(), 8, "{ctx}");
                                    assert!(e.to_string().contains("file-4k is refused"), "{ctx}");
                                } else {
                                    let d = got.unwrap();
                                    assert_eq!(d.mode, MemoryBacking::File4k, "{ctx}");
                                    assert_eq!(d.warnings.len(), 1, "{ctx}");
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    assert_eq!(rows, 6 * 2 * 4 * 2 * 4);
}

#[test]
fn auto_never_picks_file_4k() {
    for env in ENVS {
        for pool in [Pool::Unavailable, Pool::Short] {
            if let Ok(d) = decide(BackingRequest::Auto, &input(env, false, pool, true)) {
                assert_ne!(d.mode, MemoryBacking::File4k);
            }
        }
    }
}

#[test]
fn spec_rows_with_their_messages() {
    // apple-vz + no hugetlb → error (spec §7.1).
    let e = decide(
        BackingRequest::Auto,
        &input(AppleVzNested, false, Pool::Unavailable, true),
    )
    .unwrap_err();
    assert!(
        e.to_string()
            .contains("2 MiB hugepages are required on Apple nested KVM"),
        "{e}"
    );
    assert!(
        e.details().unwrap()["remedy"]
            .as_str()
            .unwrap()
            .contains("propel setup")
    );

    // hyperv + file-4k explicit → refused (spec §7.1, IT-12).
    let e = decide(
        BackingRequest::File4k,
        &input(HypervNested, true, Pool::Enough, true),
    )
    .unwrap_err();
    assert_eq!(
        e.to_string(),
        "environment unsupported: --memory-backing file-4k is refused on hyperv-nested: 4 KiB \
         copy-on-write memory turns into remote TLB flushes there (10–44 s stalls); use \
         --memory-backing auto"
    );
    // The enlightenment bit alone refuses it, whatever the env says.
    let e = decide(
        BackingRequest::File4k,
        &input(OtherNested, true, Pool::Enough, true),
    )
    .unwrap_err();
    assert!(
        e.to_string()
            .contains("a host advertising Hyper-V remote TLB flush"),
        "{e}"
    );
    let e = decide(
        BackingRequest::File4k,
        &input(AppleVzNested, false, Pool::Enough, true),
    )
    .unwrap_err();
    assert!(e.to_string().contains("apple-vz-nested"), "{e}");

    let d = decide(
        BackingRequest::Auto,
        &input(HypervNested, true, Pool::Enough, true),
    )
    .unwrap();
    assert_eq!(d.reason, "hugetlbfs available; the pool grew to 5248 pages");
    let d = decide(
        BackingRequest::Auto,
        &input(HypervNested, true, Pool::Unmeasured, false),
    )
    .unwrap();
    assert!(d.reason.contains("not measured"), "{}", d.reason);
    let d = decide(BackingRequest::Auto, &input(KvmNested, false, Pool::Short, true)).unwrap();
    assert_eq!(d.mode, MemoryBacking::Uffd4k);
    assert!(
        d.reason.contains("grew to only 100 of the 2112 pages"),
        "{}",
        d.reason
    );
    let e = decide(
        BackingRequest::Auto,
        &input(BareMetal, false, Pool::Unavailable, false),
    )
    .unwrap_err();
    assert!(e.to_string().contains("no usable memory backing"), "{e}");

    let e = decide(
        BackingRequest::Hugetlb,
        &input(BareMetal, false, Pool::Short, true),
    )
    .unwrap_err();
    assert_eq!(
        e.details().unwrap(),
        serde_json::json!({"resource": "hugepages", "need": 2112, "available": 100, "retry_after_s": 1})
    );
    let e = decide(
        BackingRequest::Hugetlb,
        &input(BareMetal, false, Pool::Unavailable, true),
    )
    .unwrap_err();
    assert!(e.to_string().contains("--memory-backing hugetlb"), "{e}");
    let e = decide(
        BackingRequest::Uffd,
        &input(BareMetal, false, Pool::Enough, false),
    )
    .unwrap_err();
    assert!(e.to_string().contains("userfaultfd is unavailable"), "{e}");
    let e = decide(
        BackingRequest::Uffd,
        &input(AppleVzNested, false, Pool::Enough, true),
    )
    .unwrap_err();
    assert!(e.to_string().contains("refused on apple-vz-nested"), "{e}");
    let d = decide(BackingRequest::Uffd, &input(KvmNested, false, Pool::Enough, true)).unwrap();
    assert_eq!(d.reason, "userfaultfd with 4 KiB pages (requested)");
    let d = decide(
        BackingRequest::File4k,
        &input(KvmNested, false, Pool::Enough, true),
    )
    .unwrap();
    assert!(d.warnings[0].contains("prefer --memory-backing auto on kvm-nested"));
    let d = decide(
        BackingRequest::Hugetlb,
        &input(KvmNested, false, Pool::Enough, true),
    )
    .unwrap();
    assert_eq!(d.mode, MemoryBacking::Hugetlb2m);
}

#[test]
fn inputs_come_from_the_probe() {
    let f = azure_amd();
    let i = BackingInput::from_facts(&f, &classify(&f));
    assert_eq!(
        i,
        BackingInput {
            env: HypervNested,
            hyperv_remote_tlb_flush: true,
            hugetlb_available: true,
            pool_pages: Some(2112),
            need_pages: 2112,
            uffd_ok: true,
        }
    );
    let mut f = aws_intel();
    f.hugetlb.trial = None;
    f.hugetlb.sysfs_2m = false;
    f.uffd = crate::probe::UffdFacts::Denied {
        message: "EPERM".into(),
    };
    let i = BackingInput::from_facts(&f, &classify(&f));
    assert!(!i.hyperv_remote_tlb_flush && !i.hugetlb_available && !i.uffd_ok);
    assert_eq!(i.pool_pages, None);
    assert_eq!(i.env, KvmNested);
    let lima = arm(Some("apple"), None, None);
    assert_eq!(
        BackingInput::from_facts(&lima, &classify(&lima)).env,
        AppleVzNested
    );
}

#[test]
fn names_and_thp() {
    for (m, s) in [
        (MemoryBacking::Hugetlb2m, "hugetlb-2m"),
        (MemoryBacking::Uffd4k, "uffd-4k"),
        (MemoryBacking::File4k, "file-4k"),
    ] {
        assert_eq!(m.as_str(), s);
        assert_eq!(serde_json::to_value(m).unwrap(), serde_json::json!(s));
    }
    assert_eq!(
        serde_json::to_value(BackingRequest::File4k).unwrap(),
        serde_json::json!("file-4k")
    );
    assert_eq!(
        serde_json::to_value(BackingRequest::Auto).unwrap(),
        serde_json::json!("auto")
    );
    assert!(thp_always(Some("[always] madvise never")));
    assert!(!thp_always(Some("always [madvise] never")));
    assert!(!thp_always(None));
}
