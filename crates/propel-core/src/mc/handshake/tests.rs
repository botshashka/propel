use super::wire::*;
use super::*;
use crate::mc::slp::write_varint;
use std::collections::VecDeque;
use std::io::Write;
use std::net::TcpListener;

/// A scripted reader: each read returns the next chunk (or error); then EOF.
struct Script {
    chunks: VecDeque<io::Result<Vec<u8>>>,
    timeouts: Vec<Option<Duration>>,
    fail_timeout: bool,
}

impl Script {
    fn new(chunks: Vec<io::Result<Vec<u8>>>) -> Script {
        Script {
            chunks: chunks.into(),
            timeouts: Vec::new(),
            fail_timeout: false,
        }
    }

    /// The bytes one per read.
    fn bytewise(bytes: &[u8]) -> Script {
        Script::new(bytes.iter().map(|b| Ok(vec![*b])).collect())
    }
}

impl Read for Script {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.chunks.pop_front() {
            None => Ok(0),
            Some(Err(e)) => Err(e),
            Some(Ok(mut v)) => {
                if v.len() > buf.len() {
                    let rest = v.split_off(buf.len());
                    self.chunks.push_front(Ok(rest));
                }
                buf[..v.len()].copy_from_slice(&v);
                Ok(v.len())
            }
        }
    }
}

impl TimedRead for Script {
    fn set_read_timeout(&mut self, t: Option<Duration>) -> io::Result<()> {
        self.timeouts.push(t);
        if self.fail_timeout {
            return Err(io::Error::other("setsockopt"));
        }
        Ok(())
    }
}

fn sniff_all(bytes: &[u8]) -> Result<Prefix, SniffError> {
    sniff(&mut Script::new(vec![Ok(bytes.to_vec())]), SNIFF_TIMEOUT)
}

fn malformed(bytes: &[u8]) -> String {
    match sniff_all(bytes) {
        Err(SniffError::Malformed(m)) => m,
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_login_is_sniffed_and_replayed_unchanged() {
    let bytes = login(777, "localhost", 25565, 2, "Steve");
    let p = sniff_all(&bytes).unwrap();
    assert_eq!(p.bytes, bytes);
    let Sniffed::Login { handshake, name } = &p.sniffed else {
        panic!("{p:?}")
    };
    assert_eq!(name, "Steve");
    assert_eq!(handshake.protocol, 777);
    assert_eq!(handshake.address, "localhost");
    assert_eq!(handshake.port, 25565);
    assert_eq!(handshake.intent, Intent::Login);
    assert_eq!(p.login_intent(), bytes, "a login is replayed as read");
}

#[test]
fn a_transfer_is_rewritten_to_a_login_by_one_byte() {
    let bytes = login(777, "play.example.com", 25600, 3, "Alex");
    let p = sniff_all(&bytes).unwrap();
    let Sniffed::Login { handshake, .. } = &p.sniffed else {
        panic!()
    };
    assert_eq!(handshake.intent, Intent::Transfer);
    assert_eq!(p.bytes, bytes, "the prefix itself stays as read");
    let rewritten = p.login_intent();
    assert_eq!(rewritten.len(), bytes.len());
    let diff: Vec<usize> = (0..bytes.len()).filter(|&i| bytes[i] != rewritten[i]).collect();
    assert_eq!(diff, [handshake.state_at]);
    assert_eq!((bytes[diff[0]], rewritten[diff[0]]), (3, 2));
    // What the guest sees is an ordinary login of the same player.
    let again = sniff_all(&rewritten).unwrap();
    let Sniffed::Login { handshake, name } = again.sniffed else {
        panic!()
    };
    assert_eq!((handshake.intent, name.as_str()), (Intent::Login, "Alex"));
    assert_eq!(handshake.state_at, p_state(&p));
}

fn p_state(p: &Prefix) -> usize {
    match &p.sniffed {
        Sniffed::Login { handshake, .. } | Sniffed::Status(handshake) => handshake.state_at,
        Sniffed::Legacy => unreachable!(),
    }
}

#[test]
fn multi_byte_varints_and_long_packets_parse() {
    // 300 characters of address: a 2-byte string length and a 2-byte packet length.
    let host = format!("{}.example.com", "a".repeat(287));
    let bytes = login(1_000_000, &host, 1, 3, "x");
    assert!(bytes[0] & 0x80 != 0, "a 2-byte packet length");
    let p = sniff_all(&bytes).unwrap();
    let Sniffed::Login { handshake, .. } = &p.sniffed else {
        panic!()
    };
    assert_eq!(handshake.protocol, 1_000_000);
    assert_eq!(handshake.address, host);
    assert_eq!(p.login_intent()[handshake.state_at], 2);
    // A negative protocol (`-1`, the SLP convention) is a 5-byte VarInt.
    let p = sniff_all(&handshake_bytes_status(-1)).unwrap();
    assert!(matches!(p.sniffed, Sniffed::Status(ref h) if h.protocol == -1));
}

fn handshake_bytes_status(protocol: i32) -> Vec<u8> {
    handshake(protocol, b"localhost", 25565, 1)
}

#[test]
fn one_byte_reads_reassemble_and_nothing_past_the_prefix_is_needed() {
    let bytes = login(777, "localhost", 25565, 3, "Notch");
    let mut s = Script::bytewise(&bytes);
    let p = sniff(&mut s, SNIFF_TIMEOUT).unwrap();
    assert_eq!(p.bytes, bytes);
    assert!(s.chunks.is_empty());
    // One timeout per read, then cleared.
    assert_eq!(s.timeouts.len(), bytes.len() + 1);
    assert_eq!(s.timeouts.last(), Some(&None));
    assert!(s.timeouts[..bytes.len()].iter().all(Option::is_some));
}

#[test]
fn bytes_read_past_the_prefix_are_kept_for_the_replay() {
    let mut bytes = handshake_bytes_status(777);
    bytes.extend(frame(0, &[])); // the status request, in the same segment
    let p = sniff_all(&bytes).unwrap();
    assert_eq!(p.bytes, bytes);
    assert_eq!(p.login_intent(), bytes, "status is never rewritten");
    let Sniffed::Status(h) = p.sniffed else { panic!() };
    assert_eq!(h.intent, Intent::Status);
}

#[test]
fn forge_and_proxy_suffixes_reach_the_guest_and_drop_from_the_transfer_host() {
    let raw = "mc.example.com\0FML3\0";
    let bytes = login(777, raw, 25565, 2, "Steve");
    let p = sniff_all(&bytes).unwrap();
    let Sniffed::Login { handshake, .. } = &p.sniffed else {
        panic!()
    };
    assert_eq!(handshake.address, raw);
    assert_eq!(p.login_intent(), bytes);
    assert_eq!(transfer_host(raw).as_deref(), Some("mc.example.com"));
    assert_eq!(
        transfer_host("10.0.0.5\x00203.0.113.9\x00uuid\x00[]").as_deref(),
        Some("10.0.0.5")
    );
    assert_eq!(
        transfer_host("mc.example.com.\0FML2\0").as_deref(),
        Some("mc.example.com")
    );
}

#[test]
fn a_legacy_ping_passes_through() {
    let p = sniff_all(&[0xFE, 0x01, 0xFA]).unwrap();
    assert_eq!(p.sniffed, Sniffed::Legacy);
    assert_eq!(p.bytes, [0xFE, 0x01, 0xFA]);
    assert_eq!(p.login_intent(), p.bytes);
    // 1.4–1.5 send `FE 01`, older clients `FE` alone; both are legacy whatever follows.
    for b in [&[0xFE][..], &[0xFE, 0x01]] {
        assert_eq!(sniff_all(b).unwrap().sniffed, Sniffed::Legacy, "{b:x?}");
    }
}

#[test]
fn a_handshake_whose_length_starts_with_0xfe_is_no_legacy_ping() {
    // Lengths 254 (`FE 01`, then not `FA`) and 382 (`FE 02`): long hosts, Forge, Bungee.
    for host_len in [246, 374] {
        let host = "a".repeat(host_len);
        let bytes = login(777, &host, 25565, 3, "Steve");
        assert_eq!(bytes[0], 0xFE, "{host_len}");
        let p = sniff_all(&bytes).unwrap();
        let Sniffed::Login { handshake, name } = &p.sniffed else {
            panic!("{:?}", p.sniffed)
        };
        assert_eq!((handshake.address.len(), name.as_str()), (host_len, "Steve"));
        assert_eq!(p.login_intent(), login(777, &host, 25565, 2, "Steve"));
    }
}

#[test]
fn oversized_prefixes_are_refused() {
    // A length beyond the budget: refused before any body arrives.
    let mut b = Vec::new();
    write_varint(&mut b, MAX_PREFIX as i32 + 1);
    assert!(malformed(&b).contains("packet length"));
    // A length within it, but a body that never completes in MAX_PREFIX bytes.
    let mut b = Vec::new();
    write_varint(&mut b, MAX_PREFIX as i32);
    b.resize(MAX_PREFIX + 100, 0);
    let mut s = Script::new(vec![Ok(b)]);
    let t = Instant::now();
    assert!(matches!(sniff(&mut s, SNIFF_TIMEOUT), Err(SniffError::TooLong)));
    assert!(t.elapsed() < Duration::from_secs(1), "not at the deadline");
    assert!(!s.chunks.is_empty(), "never reads past the budget");
    // A login whose Login Start overflows the budget after a valid handshake.
    let mut b = handshake(777, b"localhost", 25565, 2);
    write_varint(&mut b, MAX_PREFIX as i32);
    b.resize(MAX_PREFIX, 0);
    assert!(matches!(sniff_all(&b), Err(SniffError::TooLong)));
}

#[test]
fn malformed_prefixes_are_refused_at_once() {
    let t = Instant::now();
    assert!(malformed(&[0x00]).contains("packet length 0"));
    assert!(malformed(&frame(0x01, &[])).contains("not a handshake"));
    assert!(malformed(&handshake(777, b"h", 1, 4)).contains("next state 4"));
    assert!(malformed(&handshake(777, b"h", 1, 0)).contains("next state 0"));
    // A complete packet whose body is short is truncated, not incomplete.
    let mut p = Vec::new();
    write_varint(&mut p, 777);
    assert!(malformed(&frame(0, &p)).contains("handshake is truncated"));
    assert!(malformed(&frame(0, &[])).contains("handshake is truncated"));
    let mut p = Vec::new();
    write_varint(&mut p, 777);
    string(&mut p, b"h");
    assert!(
        malformed(&frame(0, &p)).contains("handshake is truncated"),
        "no port"
    );
    p.extend_from_slice(&1u16.to_be_bytes());
    assert!(
        malformed(&frame(0, &p)).contains("handshake is truncated"),
        "no next state"
    );
    // An overlong next state (3 as `83 00`): rewriting its first byte would leave the second.
    let mut overlong = p.clone();
    overlong.extend_from_slice(&[0x83, 0x00]);
    assert!(malformed(&frame(0, &overlong)).contains("next state is not one byte"));
    // Bytes after next_state inside the handshake.
    let mut p = Vec::new();
    write_varint(&mut p, 777);
    string(&mut p, b"h");
    p.extend_from_slice(&1u16.to_be_bytes());
    p.extend_from_slice(&[2, 0]);
    assert!(malformed(&frame(0, &p)).contains("trailing bytes"));
    // A negative string length.
    let mut p = Vec::new();
    write_varint(&mut p, 777);
    write_varint(&mut p, -1);
    assert!(malformed(&frame(0, &p)).contains("server address length -1"));
    // VarInts: a 5th byte with bits past 32 (or a continuation) in the length, then the id.
    assert!(malformed(&[0x80, 0x80, 0x80, 0x80, 0x10]).contains("longer than 32 bits"));
    assert!(malformed(&[0x80, 0x80, 0x80, 0x80, 0x80]).contains("longer than 32 bits"));
    assert!(malformed(&[5, 0xff, 0xff, 0xff, 0xff, 0x7f]).contains("longer than 32 bits"));
    // Login Start: a bad length, another packet, a name over 16 characters' worth, truncated.
    let mut b = handshake(777, b"h", 1, 3);
    b.push(0);
    assert!(malformed(&b).contains("packet length 0"));
    let mut b = handshake(777, b"h", 1, 2);
    b.extend(frame(0x02, &[]));
    assert!(malformed(&b).contains("not Login Start"));
    let mut b = handshake(777, b"h", 1, 2);
    b.extend(login_start(&[b'a'; 65]));
    assert!(malformed(&b).contains("player name length 65"));
    let mut b = handshake(777, b"h", 1, 2);
    b.extend(frame(0, &[5, b'a']));
    assert!(malformed(&b).contains("Login Start is truncated"));
    let mut b = handshake(777, b"h", 1, 2);
    b.extend(frame(0, &[0x80]));
    assert!(
        malformed(&b).contains("Login Start is truncated"),
        "a cut name length"
    );
    // At once: well inside the sniff deadline (2 s), never waiting for more.
    assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
}

#[test]
fn a_lossy_name_is_kept_but_not_transferable() {
    let mut b = handshake(777, b"h", 1, 2);
    b.extend(login_start(&[0xff, b'a']));
    let p = sniff_all(&b).unwrap();
    let Sniffed::Login { name, .. } = p.sniffed else {
        panic!()
    };
    assert_eq!(name, "\u{fffd}a");
    assert!(safe_player(&name).is_none());
}

#[test]
fn a_client_that_closes_or_fails_mid_prefix_is_refused() {
    let bytes = login(777, "h", 1, 2, "Steve");
    let mut s = Script::new(vec![Ok(bytes[..5].to_vec())]);
    assert!(matches!(sniff(&mut s, SNIFF_TIMEOUT), Err(SniffError::Closed)));
    assert!(matches!(sniff_all(&[]), Err(SniffError::Closed)));
    let mut s = Script::new(vec![Err(io::ErrorKind::Interrupted.into()), Ok(bytes.clone())]);
    assert!(sniff(&mut s, SNIFF_TIMEOUT).is_ok(), "EINTR is retried");
    let mut s = Script::new(vec![Err(io::ErrorKind::ConnectionReset.into())]);
    assert!(matches!(sniff(&mut s, SNIFF_TIMEOUT), Err(SniffError::Io(_))));
    let mut s = Script::new(vec![Err(io::ErrorKind::WouldBlock.into())]);
    assert!(matches!(sniff(&mut s, SNIFF_TIMEOUT), Err(SniffError::Timeout)));
    let mut s = Script::new(vec![Ok(bytes)]);
    s.fail_timeout = true;
    assert!(matches!(sniff(&mut s, SNIFF_TIMEOUT), Err(SniffError::Io(_))));
    assert!(matches!(
        sniff(&mut Script::new(vec![]), Duration::ZERO),
        Err(SniffError::Timeout)
    ));
}

/// A connected socket pair: (the client's end, the sniffer's end).
fn pair() -> (TcpStream, TcpStream) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
    (c, l.accept().unwrap().0)
}

#[test]
fn a_silent_or_trickling_client_is_dropped_at_the_one_deadline() {
    let (_c, mut s) = pair();
    let t = Instant::now();
    assert!(matches!(
        sniff(&mut s, Duration::from_millis(150)),
        Err(SniffError::Timeout)
    ));
    let e = t.elapsed();
    assert!(
        e >= Duration::from_millis(140) && e < Duration::from_secs(1),
        "{e:?}"
    );
    assert_eq!(s.read_timeout().unwrap(), None, "the timeout is cleared");

    // Slowloris: a byte every 40 ms never extends the overall deadline.
    let (mut c, s) = pair();
    let bytes = login(777, "localhost", 25565, 2, "Steve");
    let trickle = std::thread::spawn(move || {
        for b in bytes {
            if c.write_all(&[b]).is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(40));
        }
    });
    let t = Instant::now();
    let mut r = &s;
    assert!(matches!(
        sniff(&mut r, Duration::from_millis(300)),
        Err(SniffError::Timeout)
    ));
    let e = t.elapsed();
    assert!(
        e >= Duration::from_millis(290) && e < Duration::from_secs(1),
        "{e:?}"
    );
    drop(s);
    trickle.join().unwrap();
}

#[test]
fn a_socket_prefix_sniffs() {
    let (mut c, mut s) = pair();
    let bytes = login(777, "localhost", 25565, 3, "Steve");
    c.write_all(&bytes).unwrap();
    let p = sniff(&mut s, SNIFF_TIMEOUT).unwrap();
    assert_eq!(p.bytes, bytes);
}

#[test]
fn errors_say_what_happened() {
    assert!(
        SniffError::Malformed("x".into())
            .to_string()
            .contains("not a Minecraft handshake: x")
    );
    assert!(SniffError::TooLong.to_string().contains("2048 bytes"));
    assert!(SniffError::Timeout.to_string().contains("in time"));
    assert!(SniffError::Closed.to_string().contains("closed"));
    assert_eq!(SniffError::Io(io::Error::other("boom")).to_string(), "boom");
    let e: SniffError = Need::More.into();
    assert!(e.to_string().contains("truncated"));
}

#[test]
fn transfer_hosts_are_plain_tokens_or_refused() {
    assert_eq!(transfer_host("localhost").as_deref(), Some("localhost"));
    assert_eq!(transfer_host("127.0.0.1").as_deref(), Some("127.0.0.1"));
    assert_eq!(
        transfer_host("Play-1.example_x+y.com.").as_deref(),
        Some("Play-1.example_x+y.com")
    );
    // IPv6 literals, bracketed or not, are quoted (':' isn't a brigadier word character).
    assert_eq!(transfer_host("::1").as_deref(), Some("\"::1\""));
    assert_eq!(transfer_host("[::1]").as_deref(), Some("\"::1\""));
    assert_eq!(transfer_host("2001:DB8::1").as_deref(), Some("\"2001:db8::1\""));
    assert_eq!(
        transfer_host("[2001:db8::1]\0FML3\0").as_deref(),
        Some("\"2001:db8::1\"")
    );
    assert_eq!(transfer_host("::g"), None);
    assert_eq!(transfer_host("host:25565"), None);
    assert_eq!(transfer_host("[::1"), None);
    // Anything else outside the unquoted set is quoted.
    assert_eq!(
        transfer_host("bücher.example").as_deref(),
        Some("\"bücher.example\"")
    );
    assert_eq!(transfer_host("a@b").as_deref(), Some("\"a@b\""));
    for bad in [
        "",
        ".",
        "\0FML3\0",
        "a b",
        "a\tb",
        "a\nsay hi",
        "a\rb",
        "a\"b",
        "a'b",
        "a\\b",
        "a\u{7f}",
        "a\u{a0}b",
    ] {
        assert_eq!(transfer_host(bad), None, "{bad:?}");
    }
    assert_eq!(transfer_host(&"a".repeat(256)), None);
    assert!(transfer_host(&"a".repeat(255)).is_some());
    // The limit counts characters, as vanilla's does, not bytes.
    assert!(transfer_host(&"ü".repeat(255)).is_some());
    assert_eq!(transfer_host(&"ü".repeat(256)), None);
}

#[test]
fn only_real_player_names_reach_the_console() {
    for ok in ["Steve", "a", "_", "Notch_123", "ABCDEFGHIJKLMNOP"] {
        assert_eq!(safe_player(ok), Some(ok));
    }
    for bad in [
        "",
        "@a",
        "@p[limit=1]",
        "a b",
        "a;stop",
        "a\nstop",
        "a\0",
        "ABCDEFGHIJKLMNOPQ",
        "é",
        "a-b",
        "a.b",
    ] {
        assert_eq!(safe_player(bad), None, "{bad:?}");
    }
}

#[test]
fn transfer_commands_need_1_20_5_and_safe_inputs() {
    assert_eq!(
        transfer_command(777, "localhost", 25600, "Steve").as_deref(),
        Some("minecraft:transfer localhost 25600 Steve")
    );
    assert_eq!(
        transfer_command(TRANSFER_PROTOCOL, "::1", 25600, "Steve").as_deref(),
        Some("minecraft:transfer \"::1\" 25600 Steve")
    );
    assert_eq!(
        transfer_command(TRANSFER_PROTOCOL - 1, "localhost", 25600, "Steve"),
        None
    );
    assert_eq!(transfer_command(-1, "localhost", 25600, "Steve"), None);
    assert_eq!(transfer_command(777, "localhost", 0, "Steve"), None);
    assert_eq!(transfer_command(777, "localhost\nstop", 25600, "Steve"), None);
    assert_eq!(transfer_command(777, "localhost", 25600, "@a"), None);
    assert_eq!(transfer_command(777, "localhost", 25600, "Steve\nstop"), None);
}
