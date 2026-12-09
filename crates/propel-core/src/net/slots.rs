//! Network slots (spec §4.3): one persistent netns per running VM, so every clone keeps the
//! identical guest identity (`172.16.0.2`, `06:00:AC:10:00:02`) and still gets its own address.
//!
//! Slot `n`: netns `propel-s<n>` holding `tap0` (`172.16.0.1/30`) and the veth end `pvn<n>`
//! (`10.201.<n>.2/24`); the host end `pvh<n>` is `10.201.<n>.1/24`. Inbound traffic to
//! `10.201.<n>.2` is DNATed 1:1 to the guest. Egress is the netns default route: `none` has
//! none, `nat` routes via the host end, MASQUERADEd in the netns and again on the host.
//!
//! Every command goes through [`Runner`], so plans are tested against a recording runner and the
//! real thing runs in `kvm-it.yml`.

use crate::setup::Runner;
use propel_proto::guest::{GAME_PORT, GUEST_GATEWAY, GUEST_IP, GUEST_PREFIX_LEN};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::{Path, PathBuf};

pub const PORT_BASE: u16 = 25600;
/// Ports pre-bound per slot: `i = 0` is the game port, `1..20` the recipe's extra ports.
pub use crate::recipe::PORTS_PER_SLOT;
/// The default and largest slot count: `10.201.<n>.0/24` for `n < 256`, and the port block
/// must stay below 65536.
pub const MAX_SLOTS: u16 = 256;
pub const NETNS_DIR: &str = "/run/netns";
const PREFIX: &str = "propel-s";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Egress {
    None,
    Nat,
}

impl Egress {
    pub fn parse(s: &str) -> Result<Egress, String> {
        match s {
            "none" => Ok(Egress::None),
            "nat" => Ok(Egress::Nat),
            other => Err(format!("unknown egress `{other}` (expected none or nat)")),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Egress::None => "none",
            Egress::Nat => "nat",
        }
    }
}

/// The slot network: base `10.201.0.0/16` and the host port block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotNet {
    pub base: Ipv4Addr,
    pub port_base: u16,
}

impl Default for SlotNet {
    fn default() -> Self {
        SlotNet {
            base: Ipv4Addr::new(10, 201, 0, 0),
            port_base: PORT_BASE,
        }
    }
}

impl SlotNet {
    pub fn slot(&self, n: u16) -> Result<Slot, String> {
        if n >= MAX_SLOTS {
            return Err(format!("slot {n} is out of range (0..{MAX_SLOTS})"));
        }
        let last = u32::from(self.port_base) + u32::from(n + 1) * u32::from(PORTS_PER_SLOT) - 1;
        if last > u32::from(u16::MAX) {
            return Err(format!("slot {n}'s ports end at {last}, beyond 65535"));
        }
        Ok(Slot { n, net: *self })
    }

    /// `10.201.0.0/16`, for the host MASQUERADE rule.
    pub fn cidr(&self) -> String {
        format!("{}/16", self.base)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Slot {
    pub n: u16,
    pub net: SlotNet,
}

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| (*x).to_owned()).collect()
}

impl Slot {
    pub fn netns(&self) -> String {
        format!("{PREFIX}{}", self.n)
    }

    /// `/run/netns/propel-s<n>`, the bind mount `setns` opens.
    pub fn netns_path(&self) -> PathBuf {
        Path::new(NETNS_DIR).join(self.netns())
    }

    pub fn host_veth(&self) -> String {
        format!("pvh{}", self.n)
    }

    pub fn ns_veth(&self) -> String {
        format!("pvn{}", self.n)
    }

    fn ip(&self, last: u8) -> Ipv4Addr {
        let [a, b, ..] = self.net.base.octets();
        Ipv4Addr::new(a, b, self.n as u8, last)
    }

    /// `10.201.<n>.1`, the host end.
    pub fn host_ip(&self) -> Ipv4Addr {
        self.ip(1)
    }

    /// `10.201.<n>.2`, the `direct` address of the guest.
    pub fn direct_ip(&self) -> Ipv4Addr {
        self.ip(2)
    }

    pub fn direct(&self, guest_port: u16) -> SocketAddrV4 {
        SocketAddrV4::new(self.direct_ip(), guest_port)
    }

    /// `127.0.0.1:<port_base + n·20 + i>`.
    pub fn host_port(&self, i: u16) -> u16 {
        assert!(i < PORTS_PER_SLOT, "port index {i} out of range");
        self.net.port_base + self.n * PORTS_PER_SLOT + i
    }

    pub fn host_ports(&self) -> Vec<u16> {
        (0..PORTS_PER_SLOT).map(|i| self.host_port(i)).collect()
    }

    pub fn game(&self) -> (SocketAddrV4, SocketAddrV4) {
        (
            self.direct(GAME_PORT),
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, self.host_port(0)),
        )
    }

    fn ns(&self, rest: &[&str]) -> Vec<String> {
        let mut v = s(&["ip", "netns", "exec", &self.netns()]);
        v.extend(s(rest));
        v
    }

    fn ip_ns(&self, rest: &[&str]) -> Vec<String> {
        let mut v = s(&["ip", "-n", &self.netns()]);
        v.extend(s(rest));
        v
    }

    /// The commands that build the slot from nothing (§4.3 table), egress `none`.
    pub fn create_plan(&self) -> Vec<Vec<String>> {
        let (ns, hv, nv) = (self.netns(), self.host_veth(), self.ns_veth());
        let host = format!("{}/24", self.host_ip());
        let direct = format!("{}/24", self.direct_ip());
        let tap = format!("{GUEST_GATEWAY}/{GUEST_PREFIX_LEN}");
        let guest_net = format!("{}/{GUEST_PREFIX_LEN}", Ipv4Addr::from(u32::from(GUEST_IP) & !3));
        vec![
            s(&["ip", "netns", "add", &ns]),
            s(&[
                "ip", "link", "add", &hv, "type", "veth", "peer", "name", &nv, "netns", &ns,
            ]),
            s(&["ip", "addr", "add", &host, "dev", &hv]),
            s(&["ip", "link", "set", &hv, "up"]),
            self.ip_ns(&["link", "set", "lo", "up"]),
            self.ip_ns(&["addr", "add", &direct, "dev", &nv]),
            self.ip_ns(&["link", "set", &nv, "up"]),
            self.ip_ns(&["tuntap", "add", "dev", propel_tap(), "mode", "tap"]),
            self.ip_ns(&["addr", "add", &tap, "dev", propel_tap()]),
            self.ip_ns(&["link", "set", propel_tap(), "up"]),
            self.ns(&["sysctl", "-qw", "net.ipv4.ip_forward=1"]),
            self.ns(&[
                "iptables",
                "-w",
                "-t",
                "nat",
                "-A",
                "PREROUTING",
                "-i",
                &nv,
                "-j",
                "DNAT",
                "--to-destination",
                &GUEST_IP.to_string(),
            ]),
            self.ns(&[
                "iptables",
                "-w",
                "-t",
                "nat",
                "-A",
                "POSTROUTING",
                "-s",
                &guest_net,
                "-o",
                &nv,
                "-j",
                "MASQUERADE",
            ]),
        ]
    }

    /// Deleting the netns takes `tap0`, `pvn<n>` and with it `pvh<n>`, and its conntrack table.
    pub fn teardown_plan(&self) -> Vec<Vec<String>> {
        vec![
            s(&["ip", "netns", "del", &self.netns()]),
            s(&["ip", "link", "del", &self.host_veth()]),
        ]
    }

    pub fn egress_plan(&self, e: Egress) -> Vec<Vec<String>> {
        match e {
            Egress::Nat => {
                vec![self.ip_ns(&["route", "replace", "default", "via", &self.host_ip().to_string()])]
            }
            Egress::None => vec![self.ip_ns(&["route", "flush", "exact", "0.0.0.0/0"])],
        }
    }

    /// Between leases: forget the previous guest's connections (best effort; `conntrack` may be
    /// absent, and a fresh netns has none).
    pub fn release_plan(&self) -> Vec<Vec<String>> {
        vec![self.ns(&["conntrack", "-F"])]
    }

    pub fn exists(&self) -> bool {
        self.netns_path().exists()
    }
}

fn propel_tap() -> &'static str {
    crate::fc::config::TAP
}

/// Host rules for `nat` egress: forwarding on, MASQUERADE for the slot range, and FORWARD
/// accepts (a Docker host's FORWARD policy is DROP). Each rule is `-C` checked first.
pub fn host_nat_rules(net: &SlotNet) -> Vec<Vec<String>> {
    let cidr = net.cidr();
    vec![
        s(&[
            "-t",
            "nat",
            "POSTROUTING",
            "-s",
            &cidr,
            "!",
            "-d",
            &cidr,
            "-j",
            "MASQUERADE",
        ]),
        s(&["-t", "filter", "FORWARD", "-i", "pvh+", "-j", "ACCEPT"]),
        s(&[
            "-t",
            "filter",
            "FORWARD",
            "-o",
            "pvh+",
            "-m",
            "conntrack",
            "--ctstate",
            "RELATED,ESTABLISHED",
            "-j",
            "ACCEPT",
        ]),
    ]
}

/// `iptables -w <table> <op> <chain> <rule…>`.
fn iptables(rule: &[String], op: &str) -> Vec<String> {
    let mut v = s(&["iptables", "-w", &rule[0], &rule[1], op, &rule[2]]);
    v.extend(rule[3..].iter().cloned());
    v
}

fn run(r: &dyn Runner, argv: &[String]) -> crate::Result<()> {
    let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
    r.run(&refs)
}

/// Builds slots and toggles their egress.
pub struct SlotManager<'a> {
    pub net: SlotNet,
    pub runner: &'a dyn Runner,
}

impl std::fmt::Debug for SlotManager<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SlotManager")
            .field("net", &self.net)
            .finish_non_exhaustive()
    }
}

impl SlotManager<'_> {
    /// A clean slot: any leftover (a crashed run) is torn down first, then built from nothing.
    pub fn ensure(&self, slot: &Slot) -> crate::Result<()> {
        self.teardown(slot);
        for c in slot.create_plan() {
            if let Err(e) = run(self.runner, &c) {
                self.teardown(slot);
                return Err(e);
            }
        }
        Ok(())
    }

    /// Best effort: every step runs even if an earlier one failed (it may be half built).
    pub fn teardown(&self, slot: &Slot) {
        for c in slot.teardown_plan() {
            let _ = run(self.runner, &c);
        }
    }

    pub fn set_egress(&self, slot: &Slot, e: Egress) -> crate::Result<()> {
        if e == Egress::Nat {
            self.ensure_host_nat()?;
        }
        for c in slot.egress_plan(e) {
            run(self.runner, &c)?;
        }
        Ok(())
    }

    pub fn release(&self, slot: &Slot) {
        for c in slot.release_plan() {
            let _ = run(self.runner, &c);
        }
    }

    pub fn ensure_host_nat(&self) -> crate::Result<()> {
        run(self.runner, &s(&["sysctl", "-qw", "net.ipv4.ip_forward=1"]))?;
        for rule in host_nat_rules(&self.net) {
            if run(self.runner, &iptables(&rule, "-C")).is_err() {
                run(self.runner, &iptables(&rule, "-I"))?;
            }
        }
        Ok(())
    }

    /// Removes the host NAT rules (each until `-D` fails, in case of duplicates).
    pub fn remove_host_nat(&self) {
        for rule in host_nat_rules(&self.net) {
            for _ in 0..8 {
                if run(self.runner, &iptables(&rule, "-D")).is_err() {
                    break;
                }
            }
        }
    }

    /// Reconcile: tears down every `propel-s*` netns found under `netns_dir`.
    pub fn reconcile(&self, netns_dir: &Path) -> Vec<u16> {
        let mut gone = leftover_slots(netns_dir);
        gone.retain(|&n| match self.net.slot(n) {
            Ok(slot) => {
                self.teardown(&slot);
                true
            }
            Err(_) => false,
        });
        gone
    }
}

/// Slot numbers with a `propel-s<n>` netns in `dir`.
pub fn leftover_slots(dir: &Path) -> Vec<u16> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return vec![];
    };
    let mut v: Vec<u16> = rd
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.strip_prefix(PREFIX)?.parse().ok())
        .collect();
    v.sort_unstable();
    v
}

#[cfg(test)]
mod tests;
