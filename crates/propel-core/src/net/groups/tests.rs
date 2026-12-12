use super::*;
use crate::setup::RecordingRunner;
use propel_proto::api::NetworkMemberSpec;

/// Records every command; a line containing any of `fail` fails.
#[derive(Debug, Default)]
struct Fake {
    log: Mutex<Vec<String>>,
    fail: Mutex<Vec<String>>,
}

impl Runner for Fake {
    fn run(&self, argv: &[&str]) -> Result<()> {
        let line = argv.join(" ");
        self.log.lock().unwrap().push(line.clone());
        if self
            .fail
            .lock()
            .unwrap()
            .iter()
            .any(|f| line.contains(f.as_str()))
        {
            return Err(PropelError::Internal(format!("{line} failed")));
        }
        Ok(())
    }
}

impl Fake {
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.log.lock().unwrap())
    }

    fn fail(&self, v: &[&str]) {
        *self.fail.lock().unwrap() = v.iter().map(|x| (*x).to_owned()).collect();
    }
}

fn link(proxy: u16, backend: u16, k: u8) -> Link {
    Link {
        proxy,
        backend,
        service: service_ip(k),
    }
}

const NET: SlotNet = SlotNet {
    base: Ipv4Addr::new(10, 201, 0, 0),
    port_base: crate::net::slots::PORT_BASE,
};

#[test]
fn service_addresses_and_the_host_rule_follow_the_spec() {
    assert_eq!(service_ip(1), Ipv4Addr::new(172, 16, 1, 1));
    assert_eq!(service_ip(254).to_string(), "172.16.1.254");
    assert_eq!(
        host_rule(&NET, &link(3, 7, 1)).unwrap().argv("-A").join(" "),
        "iptables -w -t filter -A PROPEL-GROUPS -s 10.201.3.0/24 -d 10.201.7.2/32 -p tcp --dport 25565 -m conntrack --ctstate NEW -j ACCEPT"
    );
    assert!(host_rule(&NET, &link(300, 1, 1)).is_err());
}

#[test]
fn a_proxy_netns_dnats_service_addresses_and_a_backend_routes_replies_back() {
    let links = [link(3, 7, 1), link(3, 9, 2)];
    assert_eq!(
        netns_plan(&NET, 3, &links)
            .unwrap()
            .iter()
            .map(|c| c.join(" "))
            .collect::<Vec<_>>(),
        [
            "ip netns exec propel-s3 iptables -w -t nat -F PROPEL-GROUP",
            "ip netns exec propel-s3 iptables -w -t filter -F PROPEL-GROUP",
            "ip -n propel-s3 route flush proto 201",
            "ip netns exec propel-s3 iptables -w -t nat -A PROPEL-GROUP -d 172.16.1.1/32 -p tcp --dport 25565 -j DNAT --to-destination 10.201.7.2:25565",
            // Only what was DNATed from the service address: dialling the slot directly stays
            // dropped.
            "ip netns exec propel-s3 iptables -w -t filter -A PROPEL-GROUP -d 10.201.7.2/32 -p tcp --dport 25565 -m conntrack --ctstate DNAT --ctorigdst 172.16.1.1/32 -j ACCEPT",
            "ip -n propel-s3 route replace 10.201.7.2/32 via 10.201.3.1 proto 201",
            "ip netns exec propel-s3 iptables -w -t nat -A PROPEL-GROUP -d 172.16.1.2/32 -p tcp --dport 25565 -j DNAT --to-destination 10.201.9.2:25565",
            "ip netns exec propel-s3 iptables -w -t filter -A PROPEL-GROUP -d 10.201.9.2/32 -p tcp --dport 25565 -m conntrack --ctstate DNAT --ctorigdst 172.16.1.2/32 -j ACCEPT",
            "ip -n propel-s3 route replace 10.201.9.2/32 via 10.201.3.1 proto 201",
        ]
    );
    // The backend: a return route only (its guest has nothing to accept: the slot's inbound
    // DNAT already takes the connection).
    assert_eq!(
        netns_plan(&NET, 7, &links[..1]).unwrap()[3..]
            .iter()
            .map(|c| c.join(" "))
            .collect::<Vec<_>>(),
        ["ip -n propel-s7 route replace 10.201.3.2/32 via 10.201.7.1 proto 201"]
    );
    // No links: the flushes alone.
    assert_eq!(netns_plan(&NET, 7, &[]).unwrap().len(), 3);
    assert!(netns_plan(&NET, 400, &[]).is_err());
    assert!(netns_plan(&NET, 3, &[link(3, 400, 1)]).is_err());
    assert!(netns_plan(&NET, 3, &[link(400, 3, 1)]).is_err());
}

#[test]
fn a_proxy_netns_gets_its_chains_and_jumps_once() {
    let r = RecordingRunner::failing(&[" -C "]);
    let m = GroupManager { net: NET, runner: &r };
    m.sync_netns(3, &[link(3, 7, 1)]).unwrap();
    let log = r.lines();
    assert_eq!(
        log[..6],
        [
            "ip netns exec propel-s3 iptables -w -t nat -N PROPEL-GROUP",
            "ip netns exec propel-s3 iptables -w -t nat -C PREROUTING -i tap0 -j PROPEL-GROUP",
            "ip netns exec propel-s3 iptables -w -t nat -I PREROUTING -i tap0 -j PROPEL-GROUP",
            "ip netns exec propel-s3 iptables -w -t filter -N PROPEL-GROUP",
            "ip netns exec propel-s3 iptables -w -t filter -C FORWARD -i tap0 -j PROPEL-GROUP",
            "ip netns exec propel-s3 iptables -w -t filter -I FORWARD -i tap0 -j PROPEL-GROUP",
        ]
    );
    assert_eq!(log.len(), 6 + 6);

    // Jumps in place (the `-N` failing: the chains exist): checked, not inserted again.
    let r = RecordingRunner::failing(&[" -N "]);
    let m = GroupManager { net: NET, runner: &r };
    m.sync_netns(3, &[link(3, 7, 1)]).unwrap();
    assert!(!r.lines().iter().any(|l| l.contains(" -I ")));

    // A proxy's failures are errors: an insert, a flush, a rule, a route.
    for needle in [" -I ", " -F ", " -A ", "route replace", "route flush"] {
        let r = RecordingRunner::failing(&[" -C ", needle]);
        let m = GroupManager { net: NET, runner: &r };
        assert!(m.sync_netns(3, &[link(3, 7, 1)]).is_err(), "{needle}");
    }

    // A backend (or a slot whose links are gone) never made the chains: its flushes may fail.
    let r = RecordingRunner::failing(&[" -F "]);
    let m = GroupManager { net: NET, runner: &r };
    m.sync_netns(7, &[link(3, 7, 1)]).unwrap();
    m.sync_netns(7, &[]).unwrap();
    assert!(!r.lines().iter().any(|l| l.contains(" -N ")));
    let r = RecordingRunner::failing(&["route"]);
    let m = GroupManager { net: NET, runner: &r };
    assert!(m.sync_netns(7, &[]).is_err());
    assert!(m.sync_netns(400, &[]).is_err());
}

#[test]
fn the_host_chain_moves_rule_by_rule() {
    let (a, b) = (
        host_rule(&NET, &link(1, 2, 1)).unwrap(),
        host_rule(&NET, &link(1, 3, 2)).unwrap(),
    );
    let r = RecordingRunner::failing(&[]);
    let m = GroupManager { net: NET, runner: &r };
    m.sync_host(std::slice::from_ref(&a), &[a.clone(), b.clone()])
        .unwrap();
    let log = r.lines();
    // Something to add: the isolation chains first (all present: checks only).
    assert!(log.iter().any(|l| l.contains("-N PROPEL-GROUPS")));
    assert_eq!(log.last().unwrap(), &b.argv("-A").join(" "));
    assert!(!log.iter().any(|l| l.contains(" -D ")));

    // Removing only: no set-up, one `-D`; a failing `-D` (already gone) is fine.
    let r = RecordingRunner::failing(&[" -D "]);
    let m = GroupManager { net: NET, runner: &r };
    m.sync_host(&[a.clone(), b.clone()], std::slice::from_ref(&b))
        .unwrap();
    assert_eq!(r.lines(), [a.argv("-D").join(" ")]);

    // An append or the set-up failing is an error.
    for needle in [" -A PROPEL-GROUPS", "ip_forward"] {
        let r = RecordingRunner::failing(&[needle]);
        let m = GroupManager { net: NET, runner: &r };
        assert!(m.sync_host(&[], std::slice::from_ref(&a)).is_err(), "{needle}");
    }

    let r = RecordingRunner::failing(&["PROPEL-GROUPS"]);
    GroupManager { net: NET, runner: &r }.flush_host();
    assert_eq!(r.lines(), ["iptables -w -t filter -F PROPEL-GROUPS"]);
}

// ---- the registry ------------------------------------------------------------------------------

fn groups() -> (Groups, Arc<Fake>) {
    let f = Arc::new(Fake::default());
    (Groups::new(NET, f.clone()), f)
}

fn member(instance: &str, role: NetworkRole, service: Option<&str>) -> NetworkMemberSpec {
    NetworkMemberSpec {
        instance: instance.into(),
        role,
        service: service.map(Into::into),
    }
}

fn req(name: &str, members: Vec<NetworkMemberSpec>) -> CreateNetworkRequest {
    CreateNetworkRequest {
        name: name.into(),
        members,
    }
}

fn hub(name: &str, proxy: &str, backends: &[(&str, &str)]) -> CreateNetworkRequest {
    let mut m = vec![member(proxy, NetworkRole::Proxy, None)];
    m.extend(
        backends
            .iter()
            .map(|(i, s)| member(i, NetworkRole::Backend, Some(s))),
    );
    req(name, m)
}

/// Every instance argument is a running instance whose id is `ins_<arg>`, except `gone`.
fn resolve(arg: &str) -> Result<String> {
    if arg == "gone" {
        return Err(PropelError::NotFound {
            kind: "instance".into(),
            id: arg.into(),
        });
    }
    Ok(format!("ins_{arg}"))
}

#[test]
fn create_refuses_what_is_no_one_way_group() {
    let (g, _) = groups();
    let refused = |r: CreateNetworkRequest, needle: &str| {
        let e = g.create(&r, &resolve).unwrap_err();
        assert!(e.to_string().contains(needle), "{needle}: {e}");
    };
    refused(hub("Bad", "p", &[("b", "lobby")]), "must match");
    refused(hub("net_x", "p", &[("b", "lobby")]), "network ids do");
    refused(
        req("x", vec![member("p", NetworkRole::Proxy, None)]),
        "at least one proxy and one backend",
    );
    refused(
        req("x", vec![member("b", NetworkRole::Backend, Some("lobby"))]),
        "at least one proxy and one backend",
    );
    let many: Vec<(String, String)> = (0..255).map(|i| (format!("b{i}"), format!("s{i}"))).collect();
    let many: Vec<(&str, &str)> = many.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
    refused(hub("x", "p", &many), "at most 254 backends");
    refused(hub("x", "p", &[("p", "lobby")]), "in the network twice");
    refused(hub("x", "p", &[("b", "lobby"), ("c", "lobby")]), "named twice");
    refused(hub("x", "p", &[("b", "Lobby")]), "service name");
    refused(
        req(
            "x",
            vec![
                member("p", NetworkRole::Proxy, None),
                member("b", NetworkRole::Backend, None),
            ],
        ),
        "needs a `service`",
    );
    refused(
        req(
            "x",
            vec![
                member("p", NetworkRole::Proxy, Some("lobby")),
                member("b", NetworkRole::Backend, Some("lobby")),
            ],
        ),
        "takes no `service`",
    );
    let e = g
        .create(&hub("x", "gone", &[("b", "lobby")]), &resolve)
        .unwrap_err();
    assert!(matches!(e, PropelError::NotFound { .. }), "{e}");

    g.create(&hub("hub", "p", &[("b", "lobby")]), &resolve).unwrap();
    let e = g
        .create(&hub("hub", "q", &[("c", "lobby")]), &resolve)
        .unwrap_err();
    assert!(matches!(e, PropelError::NameConflict { .. }), "{e}");
    let e = g
        .create(&hub("other", "q", &[("b", "lobby")]), &resolve)
        .unwrap_err();
    assert!(
        matches!(&e, PropelError::InUse { id, dependents, .. } if id == "ins_b" && dependents == &["network hub"]),
        "{e}"
    );
    assert_eq!(g.list().len(), 1);
}

#[test]
fn rules_follow_members_into_their_slots_and_out() {
    let (g, f) = groups();
    // The proxy is ready before the network exists; the backends are not yet.
    g.attach("ins_p", 3);
    assert!(f.take().is_empty(), "no member: nothing to do");
    let n = g
        .create(
            &hub("hub", "p", &[("lobby", "lobby"), ("games", "games")]),
            &resolve,
        )
        .unwrap();
    assert!(n.id.starts_with(ID_PREFIX));
    assert_eq!(n.name, "hub");
    let addrs: Vec<_> = n.members.iter().map(|m| (m.address.as_deref(), m.slot)).collect();
    assert_eq!(
        addrs,
        [
            (None, Some(3)),
            (Some("172.16.1.1:25565"), None),
            (Some("172.16.1.2:25565"), None)
        ]
    );
    // No backend ready: no link, no rules.
    assert!(f.take().is_empty());

    g.attach("ins_lobby", 7);
    let log = f.take();
    // The proxy's netns (chains, jumps, rewrite), the backend's, then the host.
    assert!(
        log.iter()
            .any(|l| l.contains("propel-s3 iptables -w -t nat -A PROPEL-GROUP -d 172.16.1.1/32"))
    );
    assert!(
        log.iter()
            .any(|l| l == "ip -n propel-s7 route replace 10.201.3.2/32 via 10.201.7.1 proto 201")
    );
    assert!(
        log.iter()
            .any(|l| l.contains("-A PROPEL-GROUPS -s 10.201.3.0/24 -d 10.201.7.2/32"))
    );
    assert_eq!(g.get("hub").unwrap().members[1].slot, Some(7));

    // A second backend: the proxy's netns is rewritten, the lobby's left alone, one host rule
    // added.
    g.attach("ins_games", 9);
    let log = f.take();
    assert!(!log.iter().any(|l| l.contains("propel-s7")), "{log:#?}");
    assert!(
        log.iter()
            .any(|l| l.contains("propel-s3 iptables -w -t nat -A PROPEL-GROUP -d 172.16.1.2/32"))
    );
    assert_eq!(log.iter().filter(|l| l.contains("-A PROPEL-GROUPS")).count(), 1);

    // The lobby's slot goes back to the pool: its rules come down everywhere.
    g.detach_slot(7);
    let log = f.take();
    assert!(log.iter().any(|l| l == "ip -n propel-s7 route flush proto 201"));
    assert!(
        log.iter()
            .any(|l| l.contains("-D PROPEL-GROUPS -s 10.201.3.0/24 -d 10.201.7.2/32"))
    );
    assert!(!log.iter().any(|l| l.contains("--to-destination 10.201.7.2")));
    assert_eq!(g.get("hub").unwrap().members[1].slot, None);
    // A slot nobody's rules touch: nothing to do.
    g.detach_slot(5);
    assert!(f.take().is_empty());

    // A reset: the successor takes the member over, then is ready in the same slot.
    g.rename("ins_lobby", "ins_lobby2");
    assert!(
        f.take().is_empty(),
        "the successor isn't ready: no link either way"
    );
    g.attach("ins_lobby2", 7);
    assert!(
        f.take()
            .iter()
            .any(|l| l.contains("-A PROPEL-GROUPS -s 10.201.3.0/24 -d 10.201.7.2/32"))
    );
    assert_eq!(g.get("hub").unwrap().members[1].instance, "ins_lobby2");
    assert_eq!(g.network_of("ins_lobby2").as_deref(), Some("hub"));
    assert_eq!(g.network_of("ins_lobby"), None);
    g.rename("ins_nobody", "ins_x");
    assert!(f.take().is_empty());

    // The proxy moves (a wake into another slot): its old netns is flushed, its new one built,
    // the backends' return routes point at it.
    g.attach("ins_p", 4);
    let log = f.take();
    assert!(log.iter().any(|l| l == "ip -n propel-s3 route flush proto 201"));
    assert!(
        log.iter()
            .any(|l| l.contains("propel-s4 iptables -w -t nat -A PROPEL-GROUP"))
    );
    assert!(
        log.iter()
            .any(|l| l == "ip -n propel-s9 route replace 10.201.4.2/32 via 10.201.9.1 proto 201")
    );
    assert!(
        log.iter()
            .any(|l| l.contains("-D PROPEL-GROUPS -s 10.201.3.0/24"))
    );

    // Delete: everything comes down.
    let gone = g.delete(&n.id[..ID_PREFIX.len() + 6]).unwrap();
    assert_eq!(gone.name, "hub");
    let log = f.take();
    for ns in [4, 7, 9] {
        assert!(
            log.iter()
                .any(|l| *l == format!("ip -n propel-s{ns} route flush proto 201")),
            "{ns}"
        );
    }
    assert_eq!(log.iter().filter(|l| l.contains("-D PROPEL-GROUPS")).count(), 2);
    assert!(g.list().is_empty());
    assert!(matches!(g.get("hub"), Err(PropelError::NotFound { .. })));

    // A daemon's end: the host chain flushed.
    g.clear();
    assert_eq!(f.take(), ["iptables -w -t filter -F PROPEL-GROUPS"]);
}

#[test]
fn a_failed_rule_rolls_a_create_back_and_a_failed_netns_is_rewritten_next_time() {
    let (g, f) = groups();
    g.attach("ins_p", 1);
    g.attach("ins_b", 2);
    f.fail(&["-A PROPEL-GROUPS"]);
    assert!(g.create(&hub("hub", "p", &[("b", "lobby")]), &resolve).is_err());
    assert!(g.list().is_empty());
    let log = f.take();
    // Rolled back: both netns flushed again.
    assert!(
        log.iter()
            .rev()
            .any(|l| l == "ip -n propel-s1 route flush proto 201")
    );

    // A netns that failed is rewritten on the next change, even to the same links.
    f.fail(&["propel-s2 route replace"]);
    let n = g.create(&hub("hub", "p", &[("b", "lobby")]), &resolve);
    assert!(n.is_err());
    f.fail(&[]);
    f.take();
    let n = g.create(&hub("hub", "p", &[("b", "lobby")]), &resolve).unwrap();
    assert!(f.take().iter().any(|l| l.contains("propel-s2 route replace")));
    assert_eq!(n.members[0].slot, Some(1));

    // A failure on attach or delete is logged, not returned; the state moves on.
    f.fail(&["route"]);
    g.attach("ins_b", 5);
    assert_eq!(g.get(&n.id).unwrap().members[1].slot, Some(5));
    g.delete("hub").unwrap();
    f.fail(&[]);
    f.take();
    // What failed to come down is retried on the next change.
    g.attach("ins_q", 6);
    assert!(f.take().is_empty(), "ins_q is no member");
    g.create(&hub("hub2", "q", &[("r", "lobby")]), &resolve).unwrap();
    let log = f.take();
    for ns in [1, 5] {
        assert!(
            log.iter()
                .any(|l| *l == format!("ip -n propel-s{ns} route flush proto 201")),
            "{ns}: {log:#?}"
        );
    }
}

#[test]
fn networks_are_found_by_id_prefix_or_name() {
    let (g, _) = groups();
    let a = g.create(&hub("a", "p", &[("b", "lobby")]), &resolve).unwrap();
    let b = g.create(&hub("b", "q", &[("c", "lobby")]), &resolve).unwrap();
    assert_eq!(g.get(&a.id).unwrap().name, "a");
    assert_eq!(g.get("b").unwrap().id, b.id);
    assert_eq!(g.get(&b.id.to_ascii_lowercase()).unwrap().name, "b");
    // Both were made the same millisecond or close: `net_` + the shared time prefix is
    // ambiguous.
    let shared: String =
        a.id.chars()
            .zip(b.id.chars())
            .take_while(|(x, y)| x == y)
            .map(|(x, _)| x)
            .collect();
    if shared.len() >= ID_PREFIX.len() + 4 {
        let e = g.get(&shared).unwrap_err();
        assert!(e.to_string().contains("ambiguous"), "{e}");
    }
    assert!(matches!(g.get("net_"), Err(PropelError::NotFound { .. })));
    assert!(matches!(g.get("zz"), Err(PropelError::NotFound { .. })));
    assert!(format!("{g:?}").contains("Groups"));
    let r = RecordingRunner::failing(&[]);
    assert!(format!("{:?}", GroupManager { net: NET, runner: &r }).contains("GroupManager"));
}
