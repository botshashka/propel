use super::*;
use std::io::Cursor;
use std::net::TcpListener;

/// The status response frame (length ‖ id 0 ‖ JSON string) a real Paper 26.3 build 273 sent,
/// captured byte for byte from a live server (default MOTD, `online-mode=false`).
const REAL_STATUS: &[u8] = include_bytes!("../../../tests/golden/mc/slp-status-paper-26.3-b273.bin");
/// Its pong to the token `0x0123456789abcdef`.
const REAL_PONG: &[u8] = include_bytes!("../../../tests/golden/mc/slp-pong-paper-26.3-b273.bin");

#[test]
fn parses_real_paper_status_response() {
    let (id, payload) = read_packet(&mut Cursor::new(REAL_STATUS)).unwrap();
    assert_eq!(id, 0);
    let status = decode_status(&payload).unwrap();
    let (version, players, motd) = summarize(&status).unwrap();
    assert_eq!(
        version,
        SlpVersion {
            name: "Paper 26.3".into(),
            protocol: 777
        }
    );
    assert_eq!(players, SlpPlayers { max: 20, online: 0 });
    assert_eq!(motd, "A Minecraft Server");
    let (id, pong) = read_packet(&mut Cursor::new(REAL_PONG)).unwrap();
    assert_eq!((id, pong), (1, 0x0123_4567_89ab_cdef_i64.to_be_bytes().to_vec()));
    // Our ping request has exactly the shape Paper answered.
    assert_eq!(ping_request(0x0123_4567_89ab_cdef), REAL_PONG);
}

#[test]
fn varints_round_trip_at_every_width() {
    for (v, bytes) in [
        (0, vec![0x00]),
        (1, vec![0x01]),
        (127, vec![0x7f]),
        (128, vec![0x80, 0x01]),
        (255, vec![0xff, 0x01]),
        (25565, vec![0xdd, 0xc7, 0x01]),
        (2_097_151, vec![0xff, 0xff, 0x7f]),
        (i32::MAX, vec![0xff, 0xff, 0xff, 0xff, 0x07]),
        (-1, vec![0xff, 0xff, 0xff, 0xff, 0x0f]),
        (i32::MIN, vec![0x80, 0x80, 0x80, 0x80, 0x08]),
    ] {
        let mut out = Vec::new();
        write_varint(&mut out, v);
        assert_eq!(out, bytes, "{v}");
        assert_eq!(read_varint(&mut Cursor::new(&bytes)).unwrap(), v);
    }
    for bad in [
        &[0xff, 0xff, 0xff, 0xff, 0x1f][..],
        &[0x80, 0x80, 0x80, 0x80, 0x80, 0x01],
    ] {
        assert!(matches!(
            read_varint(&mut Cursor::new(bad)),
            Err(SlpError::Protocol(_))
        ));
    }
    let e = read_varint(&mut Cursor::new(&[0x80])).unwrap_err();
    assert_eq!(e.to_string(), "protocol error: connection closed mid-packet");
}

#[test]
fn handshake_matches_the_vanilla_wire_layout() {
    let b = handshake_and_status_request("10.201.0.2", 25565);
    let mut c = Cursor::new(&b);
    let (id, hs) = read_packet(&mut c).unwrap();
    assert_eq!(id, 0);
    let mut h = Cursor::new(&hs);
    assert_eq!(read_varint(&mut h).unwrap(), -1);
    assert_eq!(read_varint(&mut h).unwrap(), 10);
    let mut host = [0u8; 10];
    h.read_exact(&mut host).unwrap();
    assert_eq!(&host, b"10.201.0.2");
    let mut port = [0u8; 2];
    h.read_exact(&mut port).unwrap();
    assert_eq!(u16::from_be_bytes(port), 25565);
    assert_eq!(read_varint(&mut h).unwrap(), 1, "next state = status");
    assert_eq!(read_packet(&mut c).unwrap(), (0, vec![]), "empty status request");
    assert_eq!(c.position() as usize, b.len());
}

#[test]
fn malformed_packets_are_protocol_errors() {
    for bad in [&[0x00][..], &[0x80, 0x80, 0x40]] {
        assert!(matches!(
            read_packet(&mut Cursor::new(bad)),
            Err(SlpError::Protocol(_))
        ));
    }
    let mut payload = Vec::new();
    write_varint(&mut payload, 5);
    payload.extend_from_slice(b"{}");
    assert!(
        decode_status(&payload)
            .unwrap_err()
            .to_string()
            .contains("status string length 5")
    );
    let mut payload = Vec::new();
    write_varint(&mut payload, 2);
    payload.extend_from_slice(&[0xff, 0xfe]);
    assert!(
        decode_status(&payload)
            .unwrap_err()
            .to_string()
            .contains("not UTF-8")
    );
    let mut payload = Vec::new();
    write_varint(&mut payload, 2);
    payload.extend_from_slice(b"{]");
    assert!(
        decode_status(&payload)
            .unwrap_err()
            .to_string()
            .contains("status JSON")
    );
    assert!(
        summarize(&serde_json::json!({}))
            .unwrap_err()
            .to_string()
            .contains("status.version")
    );
    assert!(
        summarize(&serde_json::json!({"version":{"name":"x","protocol":1}}))
            .unwrap_err()
            .to_string()
            .contains("status.players")
    );
}

#[test]
fn chat_components_flatten_to_plain_text() {
    let v = serde_json::json!({"text":"A ","extra":[{"text":"Propel","bold":true},{"text":" server","extra":["!"]}]});
    assert_eq!(flatten_text(&v), "A Propel server!");
    assert_eq!(flatten_text(&serde_json::json!(["a", {"text": "b"}, 3])), "ab");
    assert_eq!(flatten_text(&serde_json::json!(null)), "");
    let (_, _, motd) =
        summarize(&serde_json::json!({"version":{"name":"x","protocol":1},"players":{"max":1,"online":0}}))
            .unwrap();
    assert_eq!(motd, "");
}

/// A server that answers like Paper did, using the captured frames (and a configurable pong).
fn fake_server(pong: Vec<u8>, status: &'static [u8]) -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        let _ = read_packet(&mut s).unwrap(); // handshake
        let _ = read_packet(&mut s).unwrap(); // status request
        s.write_all(status).unwrap();
        let (_, token) = read_packet(&mut s).unwrap();
        if pong.is_empty() {
            s.write_all(&frame(1, &token)).unwrap();
        } else {
            s.write_all(&pong).unwrap();
        }
    });
    addr
}

#[test]
fn pings_a_server_end_to_end() {
    let addr = fake_server(vec![], REAL_STATUS);
    let r = ping(addr, Duration::from_secs(5)).unwrap();
    assert_eq!(
        (r.version.as_str(), r.protocol, r.players.max),
        ("Paper 26.3", 777, 20)
    );
    assert_eq!(r.address, addr.to_string());
    assert!(r.latency_ms >= 0.0 && r.total_ms >= r.latency_ms);
    let j = serde_json::to_value(&r).unwrap();
    for k in [
        "version",
        "protocol",
        "players",
        "latency_ms",
        "motd",
        "total_ms",
        "address",
    ] {
        assert!(j.get(k).is_some(), "{k}");
    }
}

#[test]
fn wrong_pongs_and_packet_ids_are_rejected() {
    // The captured pong carries Paper's echo of a different token.
    let addr = fake_server(REAL_PONG.to_vec(), REAL_STATUS);
    assert!(
        ping(addr, Duration::from_secs(5))
            .unwrap_err()
            .to_string()
            .contains("wrong token")
    );
    let addr = fake_server(frame(1, &[1, 2]), REAL_STATUS);
    assert!(
        ping(addr, Duration::from_secs(5))
            .unwrap_err()
            .to_string()
            .contains("expected pong")
    );
    static NOT_STATUS: [u8; 2] = [0x01, 0x05];
    let addr = fake_server(vec![], &NOT_STATUS);
    assert!(
        ping(addr, Duration::from_secs(5))
            .unwrap_err()
            .to_string()
            .contains("expected status response (0x00), got 0x05")
    );
}

#[test]
fn connection_failures_and_timeouts_are_io_errors() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    drop(l);
    assert!(matches!(ping(addr, Duration::from_secs(2)), Err(SlpError::Io(_))));
    // A listener that never answers: the read times out.
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let t = Instant::now();
    let e = ping(addr, Duration::from_millis(200)).unwrap_err();
    assert!(matches!(e, SlpError::Io(_)), "{e}");
    assert!(t.elapsed() < Duration::from_secs(5));
    drop(l);
}

#[test]
fn resolves_targets_with_and_without_ports() {
    assert_eq!(
        resolve("127.0.0.1:25600").unwrap(),
        "127.0.0.1:25600".parse().unwrap()
    );
    assert_eq!(
        resolve("10.201.3.2").unwrap(),
        "10.201.3.2:25565".parse().unwrap()
    );
    assert_eq!(resolve("::1").unwrap(), "[::1]:25565".parse().unwrap());
    assert_eq!(resolve("[::1]:7").unwrap(), "[::1]:7".parse().unwrap());
    assert_eq!(resolve("localhost:25601").unwrap().port(), 25601);
    assert_eq!(resolve("localhost").unwrap().port(), 25565);
    assert!(
        resolve("host:notaport")
            .unwrap_err()
            .contains("expected HOST:PORT")
    );
    assert!(resolve(":25565").is_err());
    assert!(resolve("nonexistent.invalid:1").is_err());
}
