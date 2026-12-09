use super::*;
use crate::PropelError;
use std::cell::RefCell;

/// Records every command; commands whose joined text contains a `fail` needle fail.
#[derive(Default)]
struct Rec {
    log: RefCell<Vec<String>>,
    fail: Vec<&'static str>,
}

impl Runner for Rec {
    fn run(&self, argv: &[&str]) -> crate::Result<()> {
        let line = argv.join(" ");
        self.log.borrow_mut().push(line.clone());
        if self.fail.iter().any(|f| line.contains(f)) {
            Err(PropelError::Internal(format!("{line} failed")))
        } else {
            Ok(())
        }
    }
}

fn rec(fail: &[&'static str]) -> Rec {
    Rec {
        log: RefCell::default(),
        fail: fail.to_vec(),
    }
}

#[test]
fn slot_names_addresses_and_ports_follow_the_spec_table() {
    let net = SlotNet::default();
    let s3 = net.slot(3).unwrap();
    assert_eq!(s3.netns(), "propel-s3");
    assert_eq!(s3.netns_path(), Path::new("/run/netns/propel-s3"));
    assert_eq!((s3.host_veth(), s3.ns_veth()), ("pvh3".into(), "pvn3".into()));
    assert_eq!(s3.host_ip(), Ipv4Addr::new(10, 201, 3, 1));
    assert_eq!(s3.direct(25565).to_string(), "10.201.3.2:25565");
    assert_eq!(s3.host_port(0), 25660);
    assert_eq!(s3.host_port(19), 25679);
    assert_eq!(s3.host_ports().len(), 20);
    let (direct, host) = s3.game();
    assert_eq!(
        (direct.to_string(), host.to_string()),
        ("10.201.3.2:25565".into(), "127.0.0.1:25660".into())
    );
    // Lima forwards 25600–25759 for 8 slots (§5.5).
    assert_eq!(net.slot(7).unwrap().host_port(19), 25759);
    assert_eq!(net.cidr(), "10.201.0.0/16");
    assert!(net.slot(256).unwrap_err().contains("out of range"));
    let high = SlotNet {
        port_base: 65000,
        ..net
    };
    assert!(high.slot(40).unwrap_err().contains("beyond 65535"));
    let other = SlotNet {
        base: Ipv4Addr::new(10, 77, 0, 0),
        ..net
    };
    assert_eq!(other.slot(1).unwrap().direct_ip(), Ipv4Addr::new(10, 77, 1, 2));
}

#[test]
#[should_panic(expected = "port index 20 out of range")]
fn port_index_is_bounded() {
    SlotNet::default().slot(0).unwrap().host_port(20);
}

#[test]
fn egress_parses_and_prints() {
    for e in [Egress::None, Egress::Nat] {
        assert_eq!(Egress::parse(e.as_str()), Ok(e));
    }
    assert!(Egress::parse("bridge").unwrap_err().contains("none or nat"));
}

#[test]
fn ensure_builds_the_slot_from_a_clean_state() {
    let r = rec(&[]);
    let m = SlotManager {
        net: SlotNet::default(),
        runner: &r,
    };
    let slot = m.net.slot(2).unwrap();
    m.ensure(&slot).unwrap();
    let log = r.log.borrow().clone();
    assert_eq!(
        log,
        [
            "ip netns del propel-s2",
            "ip link del pvh2",
            "ip netns add propel-s2",
            "ip link add pvh2 type veth peer name pvn2 netns propel-s2",
            "ip addr add 10.201.2.1/24 dev pvh2",
            "ip link set pvh2 up",
            "ip -n propel-s2 link set lo up",
            "ip -n propel-s2 addr add 10.201.2.2/24 dev pvn2",
            "ip -n propel-s2 link set pvn2 up",
            "ip -n propel-s2 tuntap add dev tap0 mode tap",
            "ip -n propel-s2 addr add 172.16.0.1/30 dev tap0",
            "ip -n propel-s2 link set tap0 up",
            "ip netns exec propel-s2 sysctl -qw net.ipv4.ip_forward=1",
            "ip netns exec propel-s2 iptables -w -t nat -A PREROUTING -i pvn2 -j DNAT --to-destination 172.16.0.2",
            "ip netns exec propel-s2 iptables -w -t nat -A POSTROUTING -s 172.16.0.0/30 -o pvn2 -j MASQUERADE",
        ]
    );
}

#[test]
fn a_failed_build_tears_the_half_built_slot_down() {
    let r = rec(&["tuntap", "netns del"]);
    let m = SlotManager {
        net: SlotNet::default(),
        runner: &r,
    };
    let e = m.ensure(&m.net.slot(0).unwrap()).unwrap_err();
    assert!(
        e.to_string().contains("tuntap add dev tap0 mode tap failed"),
        "{e}"
    );
    let log = r.log.borrow();
    assert_eq!(
        log[log.len() - 2..],
        ["ip netns del propel-s0", "ip link del pvh0"]
    );
}

#[test]
fn egress_toggles_the_netns_default_route_and_nat_needs_host_rules_once() {
    let r = rec(&["-C"]);
    let m = SlotManager {
        net: SlotNet::default(),
        runner: &r,
    };
    let slot = m.net.slot(1).unwrap();
    m.set_egress(&slot, Egress::Nat).unwrap();
    m.set_egress(&slot, Egress::None).unwrap();
    let log = r.log.borrow().clone();
    assert_eq!(
        log,
        [
            "sysctl -qw net.ipv4.ip_forward=1",
            "iptables -w -t nat -C POSTROUTING -s 10.201.0.0/16 ! -d 10.201.0.0/16 -j MASQUERADE",
            "iptables -w -t nat -I POSTROUTING -s 10.201.0.0/16 ! -d 10.201.0.0/16 -j MASQUERADE",
            "iptables -w -t filter -C FORWARD -i pvh+ -j ACCEPT",
            "iptables -w -t filter -I FORWARD -i pvh+ -j ACCEPT",
            "iptables -w -t filter -C FORWARD -o pvh+ -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT",
            "iptables -w -t filter -I FORWARD -o pvh+ -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT",
            "ip -n propel-s1 route replace default via 10.201.1.1",
            "ip -n propel-s1 route flush exact 0.0.0.0/0",
        ]
    );

    // Rules already present: only the checks run.
    let r = rec(&[]);
    let m = SlotManager {
        net: SlotNet::default(),
        runner: &r,
    };
    m.ensure_host_nat().unwrap();
    assert_eq!(r.log.borrow().iter().filter(|l| l.contains(" -I ")).count(), 0);

    // A failing insert or route is an error.
    for needle in [" -I ", "route replace"] {
        let r = rec(&["-C", needle]);
        let m = SlotManager {
            net: SlotNet::default(),
            runner: &r,
        };
        assert!(m.set_egress(&slot, Egress::Nat).is_err(), "{needle}");
    }
    let r = rec(&["ip_forward"]);
    let m = SlotManager {
        net: SlotNet::default(),
        runner: &r,
    };
    assert!(m.ensure_host_nat().is_err());
}

#[test]
fn host_nat_removal_deletes_duplicates_until_gone() {
    struct Twice(RefCell<u32>, RefCell<Vec<String>>);
    impl Runner for Twice {
        fn run(&self, argv: &[&str]) -> crate::Result<()> {
            self.1.borrow_mut().push(argv.join(" "));
            let mut n = self.0.borrow_mut();
            *n += 1;
            // Each rule deletes twice, then is gone.
            if (*n).is_multiple_of(3) {
                Err(PropelError::Internal("gone".into()))
            } else {
                Ok(())
            }
        }
    }
    let r = Twice(RefCell::new(0), RefCell::default());
    SlotManager {
        net: SlotNet::default(),
        runner: &r,
    }
    .remove_host_nat();
    let log = r.1.borrow();
    assert_eq!(log.len(), 9);
    assert!(
        log.iter()
            .all(|l| l.starts_with("iptables -w -t ") && l.contains(" -D "))
    );
}

#[test]
fn release_flushes_conntrack_best_effort() {
    let r = rec(&["conntrack"]);
    let m = SlotManager {
        net: SlotNet::default(),
        runner: &r,
    };
    m.release(&m.net.slot(4).unwrap());
    assert_eq!(*r.log.borrow(), ["ip netns exec propel-s4 conntrack -F"]);
}

#[test]
fn reconcile_tears_down_every_leftover_slot() {
    let d = tempfile::tempdir().unwrap();
    for name in ["propel-s0", "propel-s5", "propel-s999", "propel-sx", "other"] {
        std::fs::write(d.path().join(name), "").unwrap();
    }
    assert_eq!(leftover_slots(d.path()), [0, 5, 999]);
    let r = rec(&[]);
    let m = SlotManager {
        net: SlotNet::default(),
        runner: &r,
    };
    assert_eq!(m.reconcile(d.path()), [0, 5]);
    assert_eq!(
        *r.log.borrow(),
        [
            "ip netns del propel-s0",
            "ip link del pvh0",
            "ip netns del propel-s5",
            "ip link del pvh5"
        ]
    );
    assert!(leftover_slots(&d.path().join("missing")).is_empty());
    assert!(format!("{m:?}").contains("SlotNet"));
}

/// The real commands, in a privileged Linux environment with iproute2 and iptables
/// (`PROPEL_IT_NET=1`; `kvm-it.yml` and a `--privileged` container set it).
#[cfg(target_os = "linux")]
#[test]
fn real_slot_lifecycle_when_privileged() {
    if std::env::var_os("PROPEL_IT_NET").is_none() {
        return;
    }
    let r = crate::setup::RealRunner;
    let m = SlotManager {
        net: SlotNet::default(),
        runner: &r,
    };
    let slot = m.net.slot(250).unwrap();
    m.ensure(&slot).unwrap();
    assert!(slot.exists());
    assert!(leftover_slots(Path::new(NETNS_DIR)).contains(&250));
    // `none` on a fresh slot (no default route yet) is fine, and both directions are repeatable.
    for e in [Egress::None, Egress::Nat, Egress::Nat, Egress::None, Egress::None] {
        m.set_egress(&slot, e).unwrap();
    }
    m.release(&slot);
    // Over an existing slot: torn down and rebuilt.
    m.ensure(&slot).unwrap();
    m.teardown(&slot);
    assert!(!slot.exists());
    m.remove_host_nat();
}
