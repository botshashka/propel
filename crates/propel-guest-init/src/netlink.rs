//! Guest network setup over raw rtnetlink (spec §4.2 step 3): no iproute2 in the guest.
//!
//! Three message kinds are enough: `RTM_NEWLINK` to bring `lo`/`eth0` up, `RTM_NEWADDR` for
//! `172.16.0.2/30`, and `RTM_NEWROUTE` for the default route via `172.16.0.1`. The encoders are
//! pure (and tested byte for byte against the kernel's struct layouts); only [`linux`] talks to
//! the kernel. All fields are native-endian, as netlink requires.

use std::net::Ipv4Addr;

pub const NLMSG_HDRLEN: usize = 16;
pub const NLMSG_ERROR: u16 = 2;
pub const RTM_NEWLINK: u16 = 16;
pub const RTM_NEWADDR: u16 = 20;
pub const RTM_NEWROUTE: u16 = 24;
pub const NLM_F_REQUEST: u16 = 0x1;
pub const NLM_F_ACK: u16 = 0x4;
pub const NLM_F_REPLACE: u16 = 0x100;
pub const NLM_F_CREATE: u16 = 0x400;
pub const AF_INET: u8 = 2;
pub const IFF_UP: u32 = 0x1;
pub const IFA_ADDRESS: u16 = 1;
pub const IFA_LOCAL: u16 = 2;
pub const RTA_OIF: u16 = 4;
pub const RTA_GATEWAY: u16 = 5;
pub const RT_TABLE_MAIN: u8 = 254;
pub const RTPROT_BOOT: u8 = 3;
pub const RT_SCOPE_UNIVERSE: u8 = 0;
pub const RT_SCOPE_HOST: u8 = 254;
pub const RTN_UNICAST: u8 = 1;

const fn align4(n: usize) -> usize {
    (n + 3) & !3
}

/// A netlink message under construction.
#[derive(Debug)]
struct Msg(Vec<u8>);

impl Msg {
    fn new(kind: u16, flags: u16, seq: u32) -> Msg {
        let mut v = vec![0u8; NLMSG_HDRLEN];
        v[4..6].copy_from_slice(&kind.to_ne_bytes());
        v[6..8].copy_from_slice(&(flags | NLM_F_REQUEST | NLM_F_ACK).to_ne_bytes());
        v[8..12].copy_from_slice(&seq.to_ne_bytes());
        Msg(v)
    }

    fn bytes(&mut self, b: &[u8]) -> &mut Msg {
        self.0.extend_from_slice(b);
        self
    }

    fn attr(&mut self, kind: u16, data: &[u8]) -> &mut Msg {
        let len = 4 + data.len();
        self.0.extend_from_slice(&(len as u16).to_ne_bytes());
        self.0.extend_from_slice(&kind.to_ne_bytes());
        self.0.extend_from_slice(data);
        self.0.resize(align4(self.0.len()), 0);
        self
    }

    fn finish(&mut self) -> Vec<u8> {
        let len = self.0.len() as u32;
        self.0[0..4].copy_from_slice(&len.to_ne_bytes());
        std::mem::take(&mut self.0)
    }
}

/// `RTM_NEWLINK`: set `IFF_UP` on interface `index` (`struct ifinfomsg`, 16 bytes).
pub fn link_up(index: u32, seq: u32) -> Vec<u8> {
    let mut ifi = [0u8; 16];
    ifi[0] = 0; // AF_UNSPEC
    ifi[4..8].copy_from_slice(&(index as i32).to_ne_bytes());
    ifi[8..12].copy_from_slice(&IFF_UP.to_ne_bytes()); // ifi_flags
    ifi[12..16].copy_from_slice(&IFF_UP.to_ne_bytes()); // ifi_change
    Msg::new(RTM_NEWLINK, 0, seq).bytes(&ifi).finish()
}

/// `RTM_NEWADDR`: `addr/prefix` on `index` (`struct ifaddrmsg`, 8 bytes, + IFA_LOCAL/ADDRESS).
pub fn add_addr(index: u32, addr: Ipv4Addr, prefix: u8, seq: u32) -> Vec<u8> {
    let scope = if addr.is_loopback() {
        RT_SCOPE_HOST
    } else {
        RT_SCOPE_UNIVERSE
    };
    let mut ifa = [0u8; 8];
    ifa[0] = AF_INET;
    ifa[1] = prefix;
    ifa[3] = scope;
    ifa[4..8].copy_from_slice(&index.to_ne_bytes());
    Msg::new(RTM_NEWADDR, NLM_F_CREATE | NLM_F_REPLACE, seq)
        .bytes(&ifa)
        .attr(IFA_LOCAL, &addr.octets())
        .attr(IFA_ADDRESS, &addr.octets())
        .finish()
}

/// `RTM_NEWROUTE`: `default via gw dev index` in the main table (`struct rtmsg`, 12 bytes).
pub fn default_route(index: u32, gw: Ipv4Addr, seq: u32) -> Vec<u8> {
    let rtm = [
        AF_INET,
        0,
        0,
        0,
        RT_TABLE_MAIN,
        RTPROT_BOOT,
        RT_SCOPE_UNIVERSE,
        RTN_UNICAST,
        0,
        0,
        0,
        0,
    ];
    Msg::new(RTM_NEWROUTE, NLM_F_CREATE | NLM_F_REPLACE, seq)
        .bytes(&rtm)
        .attr(RTA_GATEWAY, &gw.octets())
        .attr(RTA_OIF, &index.to_ne_bytes())
        .finish()
}

/// The result of one request, from the kernel's reply: `Ok` for an ACK (error 0), else the
/// errno. `None` when `buf` holds no `NLMSG_ERROR` for `seq`.
pub fn parse_ack(buf: &[u8], seq: u32) -> Option<Result<(), i32>> {
    let mut off = 0;
    while off + NLMSG_HDRLEN <= buf.len() {
        let len = u32::from_ne_bytes(buf[off..off + 4].try_into().ok()?) as usize;
        if len < NLMSG_HDRLEN || off + len > buf.len() {
            return None;
        }
        let kind = u16::from_ne_bytes(buf[off + 4..off + 6].try_into().ok()?);
        let mseq = u32::from_ne_bytes(buf[off + 8..off + 12].try_into().ok()?);
        if kind == NLMSG_ERROR && mseq == seq && len >= NLMSG_HDRLEN + 4 {
            let e = i32::from_ne_bytes(buf[off + 16..off + 20].try_into().ok()?);
            return Some(if e == 0 { Ok(()) } else { Err(-e) });
        }
        off += align4(len);
    }
    None
}

#[cfg(target_os = "linux")]
pub mod linux {
    use super::*;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    /// A `NETLINK_ROUTE` socket that sends one request at a time and waits for its ACK.
    #[derive(Debug)]
    pub struct Rtnl {
        fd: OwnedFd,
        seq: u32,
    }

    impl Rtnl {
        pub fn open() -> io::Result<Rtnl> {
            // SAFETY: plain socket(2).
            let fd = unsafe {
                libc::socket(
                    libc::AF_NETLINK,
                    libc::SOCK_RAW | libc::SOCK_CLOEXEC,
                    libc::NETLINK_ROUTE,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: fd is a fresh descriptor we own.
            Ok(Rtnl {
                fd: unsafe { OwnedFd::from_raw_fd(fd) },
                seq: 0,
            })
        }

        fn request(&mut self, what: &str, build: impl FnOnce(u32) -> Vec<u8>) -> io::Result<()> {
            self.seq += 1;
            let msg = build(self.seq);
            // SAFETY: sends our buffer on our socket (to the kernel: a zeroed sockaddr_nl).
            let r = unsafe {
                let mut sa: libc::sockaddr_nl = std::mem::zeroed();
                sa.nl_family = libc::AF_NETLINK as u16;
                libc::sendto(
                    self.fd.as_raw_fd(),
                    msg.as_ptr().cast(),
                    msg.len(),
                    0,
                    (&sa as *const libc::sockaddr_nl).cast(),
                    std::mem::size_of::<libc::sockaddr_nl>() as u32,
                )
            };
            if r < 0 {
                return Err(io::Error::last_os_error());
            }
            let mut buf = vec![0u8; 8192];
            loop {
                // SAFETY: receives into our buffer.
                let n = unsafe { libc::recv(self.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
                if n < 0 {
                    return Err(io::Error::last_os_error());
                }
                match parse_ack(&buf[..n as usize], self.seq) {
                    Some(Ok(())) => return Ok(()),
                    Some(Err(e)) => {
                        let e = io::Error::from_raw_os_error(e);
                        return Err(io::Error::new(e.kind(), format!("{what}: {e}")));
                    }
                    None => continue,
                }
            }
        }

        pub fn link_up(&mut self, index: u32) -> io::Result<()> {
            self.request("link up", |s| link_up(index, s))
        }

        pub fn add_addr(&mut self, index: u32, addr: Ipv4Addr, prefix: u8) -> io::Result<()> {
            self.request("add address", |s| add_addr(index, addr, prefix, s))
        }

        pub fn default_route(&mut self, index: u32, gw: Ipv4Addr) -> io::Result<()> {
            self.request("default route", |s| default_route(index, gw, s))
        }
    }

    pub fn ifindex(name: &str) -> io::Result<u32> {
        let c = std::ffi::CString::new(name).map_err(|_| io::ErrorKind::InvalidInput)?;
        // SAFETY: valid C string.
        match unsafe { libc::if_nametoindex(c.as_ptr()) } {
            0 => Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("no interface {name}"),
            )),
            i => Ok(i),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn talks_to_the_kernel() {
            // Bringing `lo` up is allowed (and a no-op) only with CAP_NET_ADMIN; either way the
            // kernel must answer our message with a definite ACK or errno, never garbage.
            let mut r = Rtnl::open().unwrap();
            let lo = ifindex("lo").unwrap();
            if let Err(e) = r.link_up(lo) {
                assert!(e.to_string().starts_with("link up: "), "{e}");
            }
            assert!(ifindex("propel-nope0").is_err());
            assert!(ifindex("a\0b").is_err());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u16_at(b: &[u8], o: usize) -> u16 {
        u16::from_ne_bytes(b[o..o + 2].try_into().unwrap())
    }
    fn u32_at(b: &[u8], o: usize) -> u32 {
        u32::from_ne_bytes(b[o..o + 4].try_into().unwrap())
    }

    #[test]
    fn link_up_is_an_ifinfomsg_with_iff_up_set_and_changed() {
        let m = link_up(2, 7);
        assert_eq!(m.len(), 32);
        assert_eq!(u32_at(&m, 0), 32);
        assert_eq!(u16_at(&m, 4), RTM_NEWLINK);
        assert_eq!(u16_at(&m, 6), NLM_F_REQUEST | NLM_F_ACK);
        assert_eq!(u32_at(&m, 8), 7);
        assert_eq!(u32_at(&m, 12), 0);
        assert_eq!(m[16], 0);
        assert_eq!(u32_at(&m, 20), 2);
        assert_eq!((u32_at(&m, 24), u32_at(&m, 28)), (IFF_UP, IFF_UP));
    }

    #[test]
    fn add_addr_carries_local_and_address_attributes() {
        let m = add_addr(2, Ipv4Addr::new(172, 16, 0, 2), 30, 1);
        assert_eq!(m.len(), 16 + 8 + 8 + 8);
        assert_eq!(u32_at(&m, 0) as usize, m.len());
        assert_eq!(u16_at(&m, 4), RTM_NEWADDR);
        assert_eq!(
            u16_at(&m, 6),
            NLM_F_REQUEST | NLM_F_ACK | NLM_F_CREATE | NLM_F_REPLACE
        );
        assert_eq!(&m[16..20], &[AF_INET, 30, 0, RT_SCOPE_UNIVERSE]);
        assert_eq!(u32_at(&m, 20), 2);
        assert_eq!((u16_at(&m, 24), u16_at(&m, 26)), (8, IFA_LOCAL));
        assert_eq!(&m[28..32], &[172, 16, 0, 2]);
        assert_eq!((u16_at(&m, 32), u16_at(&m, 34)), (8, IFA_ADDRESS));
        assert_eq!(&m[36..40], &[172, 16, 0, 2]);
        // Loopback addresses get host scope.
        assert_eq!(add_addr(1, Ipv4Addr::LOCALHOST, 8, 1)[19], RT_SCOPE_HOST);
    }

    #[test]
    fn default_route_is_a_main_table_unicast_via_the_gateway() {
        let m = default_route(2, Ipv4Addr::new(172, 16, 0, 1), 3);
        assert_eq!(m.len(), 16 + 12 + 8 + 8);
        assert_eq!(u16_at(&m, 4), RTM_NEWROUTE);
        assert_eq!(
            &m[16..28],
            &[
                AF_INET,
                0,
                0,
                0,
                RT_TABLE_MAIN,
                RTPROT_BOOT,
                RT_SCOPE_UNIVERSE,
                RTN_UNICAST,
                0,
                0,
                0,
                0
            ]
        );
        assert_eq!((u16_at(&m, 28), u16_at(&m, 30)), (8, RTA_GATEWAY));
        assert_eq!(&m[32..36], &[172, 16, 0, 1]);
        assert_eq!((u16_at(&m, 36), u16_at(&m, 38)), (8, RTA_OIF));
        assert_eq!(u32_at(&m, 40), 2);
    }

    #[test]
    fn attributes_are_padded_to_four_bytes() {
        let m = Msg::new(1, 0, 1).attr(9, &[1, 2, 3, 4, 5]).finish();
        assert_eq!(m.len(), 16 + 12);
        assert_eq!(u16_at(&m, 16), 9);
        assert_eq!(&m[20..28], &[1, 2, 3, 4, 5, 0, 0, 0]);
    }

    fn ack(seq: u32, err: i32) -> Vec<u8> {
        let mut v = Msg::new(NLMSG_ERROR, 0, seq)
            .bytes(&err.to_ne_bytes())
            .bytes(&[0; 16])
            .finish();
        v[6..8].copy_from_slice(&0u16.to_ne_bytes());
        v
    }

    #[test]
    fn acks_and_errnos_are_parsed_for_the_right_sequence() {
        assert_eq!(parse_ack(&ack(4, 0), 4), Some(Ok(())));
        assert_eq!(parse_ack(&ack(4, -17), 4), Some(Err(17)));
        assert_eq!(parse_ack(&ack(3, 0), 4), None);
        // Another message first, then ours.
        let mut two = link_up(1, 4);
        two.extend(ack(4, -1));
        assert_eq!(parse_ack(&two, 4), Some(Err(1)));
        // Truncated and nonsense buffers.
        assert_eq!(parse_ack(&ack(4, 0)[..10], 4), None);
        let mut bad = ack(4, 0);
        bad[0..4].copy_from_slice(&4u32.to_ne_bytes());
        assert_eq!(parse_ack(&bad, 4), None);
        bad[0..4].copy_from_slice(&999u32.to_ne_bytes());
        assert_eq!(parse_ack(&bad, 4), None);
        // An NLMSG_ERROR too short to carry an errno.
        assert_eq!(parse_ack(&Msg::new(NLMSG_ERROR, 0, 4).finish(), 4), None);
    }
}
