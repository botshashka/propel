//! Golden tests over responses captured verbatim from a live Firecracker v1.18.0 API socket
//! (`tests/golden/firecracker/*.http`), plus a fake socket for the client's I/O paths.

use super::*;
use serde_json::json;
use std::os::unix::net::UnixListener;

fn golden(name: &str) -> Vec<u8> {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden/firecracker")
        .join(name);
    std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

#[test]
fn parses_real_firecracker_instance_info() {
    let r = parse(&golden("get-root.http")).unwrap().unwrap();
    assert_eq!(r.status, 200);
    let v: Value = serde_json::from_slice(&r.body).unwrap();
    assert_eq!(
        v,
        json!({"id":"anonymous-instance","state":"Not started","vmm_version":"1.18.0","app_name":"Firecracker"})
    );
}

#[test]
fn parses_real_firecracker_204_with_an_empty_reason_phrase() {
    let raw = golden("put-204-no-content.http");
    assert!(
        raw.starts_with(b"HTTP/1.1 204 \r\n"),
        "the captured status line has no reason phrase"
    );
    assert_eq!(
        parse(&raw).unwrap(),
        Some(Response {
            status: 204,
            body: vec![]
        })
    );
}

#[test]
fn parses_real_firecracker_fault_messages() {
    for (file, fault) in [
        (
            "put-drive-missing-file.http",
            "Drive config error: Unable to create the virtio block device: Virtio backend error: Error manipulating the backing file: No such file or directory (os error 2) /nonexistent/rootfs.ext4",
        ),
        (
            "put-net-no-tap.http",
            "Network config error: Could not create the network device: Open tap device failed: Couldn't open /dev/net/tun: No such file or directory (os error 2)",
        ),
        (
            "put-bad-json.http",
            "An error occurred when deserializing the json body of a request: key must be a string at line 1 column 2.",
        ),
        (
            "put-instance-start.http",
            "Start microvm error: Kvm error: Error creating KVM object: No such file or directory (os error 2) Make sure the user launching the firecracker process is \\\nconfigured on the /dev/kvm file's ACL.",
        ),
    ] {
        let r = parse(&golden(file)).unwrap().unwrap();
        assert_eq!(r.status, 400, "{file}");
        assert_eq!(fault_message(&r.body), fault, "{file}");
    }
}

#[test]
fn incomplete_responses_ask_for_more_bytes() {
    let raw = golden("put-drive-missing-file.http");
    for cut in [0, 10, raw.len() - 1] {
        assert_eq!(parse(&raw[..cut]).unwrap(), None, "cut at {cut}");
    }
}

#[test]
fn malformed_responses_are_rejected() {
    for (raw, why) in [
        (&b"HTTP/1.0 200 OK\r\n\r\n"[..], "status line"),
        (b"HTTP/1.1 abc\r\n\r\n", "status line"),
        (b"HTTP/1.1 99 x\r\n\r\n", "status line"),
        (b"HTTP/1.1 200 OK\r\nbroken\r\n\r\n", "header"),
        (b"HTTP/1.1 200 OK\r\nContent-Length: x\r\n\r\n", "Content-Length"),
        (b"HTTP/1.1 200 OK\r\nContent-Length: 99999999\r\n\r\n", "exceeds"),
        (
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n",
            "chunked",
        ),
        (b"HTTP/1.1 200 \xff\r\n\r\n", "UTF-8"),
    ] {
        let e = parse(raw).unwrap_err();
        assert!(e.contains(why), "{e}");
    }
    assert!(parse(&vec![b'x'; 70 << 10]).unwrap_err().contains("too large"));
    assert_eq!(fault_message(b" plain text "), "plain text");
}

#[test]
fn encodes_requests_with_content_length() {
    let r = encode("PUT", "/actions", Some(&json!({"action_type":"InstanceStart"})));
    let s = String::from_utf8(r).unwrap();
    assert!(s.starts_with("PUT /actions HTTP/1.1\r\n"));
    assert!(s.ends_with("Content-Length: 31\r\n\r\n{\"action_type\":\"InstanceStart\"}"));
    let g = String::from_utf8(encode("GET", "/", None)).unwrap();
    assert!(g.ends_with("Content-Length: 0\r\n\r\n"));
}

/// Serves one canned response per connection, in order, recording each request.
fn fake_fc(replies: Vec<Vec<u8>>) -> (tempfile::TempDir, FcApi, std::sync::mpsc::Receiver<String>) {
    let d = tempfile::tempdir().unwrap();
    let sock = d.path().join("api.sock");
    let l = UnixListener::bind(&sock).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for (s, reply) in l.incoming().flatten().zip(replies) {
            let mut s = s;
            let mut buf = vec![0u8; 8192];
            let n = s.read(&mut buf).unwrap();
            let _ = tx.send(String::from_utf8_lossy(&buf[..n]).into_owned());
            // Split the reply across writes, as a socket may deliver it.
            let mid = reply.len() / 2;
            s.write_all(&reply[..mid]).unwrap();
            std::thread::sleep(Duration::from_millis(5));
            s.write_all(&reply[mid..]).unwrap();
        }
    });
    (d, FcApi::new(&sock, Duration::from_secs(5)), rx)
}

#[test]
fn client_round_trips_against_captured_replies() {
    let (_d, api, rx) = fake_fc(vec![
        golden("put-204-no-content.http"),
        golden("get-root.http"),
        golden("put-drive-missing-file.http"),
        b"HTTP/1.1 200 \r\nContent-Length: 3\r\n\r\nnot".to_vec(),
        b"HTTP/1.1 200 \r\nContent-Length: 9\r\n\r\nshort".to_vec(),
        b"garbage\r\n\r\n".to_vec(),
    ]);
    api.put("/boot-source", &json!({"kernel_image_path":"/k"}))
        .unwrap();
    assert!(rx.recv().unwrap().starts_with("PUT /boot-source HTTP/1.1\r\n"));
    assert_eq!(api.get("/").unwrap()["vmm_version"], "1.18.0");
    let e = api.put("/drives/rootfs", &json!({})).unwrap_err();
    assert!(matches!(e, FcError::Status { status: 400, .. }));
    assert!(
        e.to_string()
            .starts_with("firecracker PUT /drives/rootfs: 400 Drive config error"),
        "{e}"
    );
    assert!(
        api.get("/")
            .unwrap_err()
            .to_string()
            .contains("malformed response")
    );
    assert!(
        api.get("/")
            .unwrap_err()
            .to_string()
            .contains("connection closed after")
    );
    assert!(api.get("/").unwrap_err().to_string().contains("status line"));
}

#[test]
fn connection_failures_and_waiting_for_the_socket() {
    let d = tempfile::tempdir().unwrap();
    let api = FcApi::new(&d.path().join("api.sock"), Duration::from_secs(5));
    let e = api.get("/").unwrap_err();
    assert!(matches!(e, FcError::Io { .. }) && e.to_string().starts_with("firecracker GET /: "));
    assert!(
        api.wait_listening(Duration::from_millis(20), || true)
            .unwrap_err()
            .contains("did not accept")
    );
    assert!(
        api.wait_listening(Duration::from_secs(5), || false)
            .unwrap_err()
            .contains("exited before")
    );
    let _l = UnixListener::bind(&api.sock).unwrap();
    assert!(api.wait_listening(Duration::from_secs(5), || true).is_ok());
}

#[test]
fn a_request_waits_past_its_polls_until_its_answer_a_stop_or_its_timeout() {
    let d = tempfile::tempdir().unwrap();
    let sock = d.path().join("api.sock");
    let l = UnixListener::bind(&sock).unwrap();
    // Answers the first request only after several polls, the others never.
    let server = std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        std::thread::sleep(STOP_POLL * 3);
        s.write_all(&golden("put-204-no-content.http")).unwrap();
        [l.accept().unwrap(), l.accept().unwrap()]
    });
    let body = json!({});
    let patient = FcApi::new(&sock, Duration::from_secs(60));
    patient.put_unless("/x", &body, &|| false).unwrap();
    let t0 = Instant::now();
    let e = patient.put_unless("/x", &body, &|| true).unwrap_err();
    assert!(e.to_string().contains("stopped"), "{e}");
    let hasty = FcApi::new(&sock, STOP_POLL * 2);
    hasty.put_unless("/x", &body, &|| false).unwrap_err();
    assert!(t0.elapsed() < Duration::from_secs(30));
    drop(server.join().unwrap());
}

#[test]
fn an_unconnectable_path_fails_at_once_instead_of_waiting_out_the_timeout() {
    // sun_path holds 108 bytes on Linux (104 on macOS); a longer path can never connect.
    let d = tempfile::tempdir().unwrap();
    let api = FcApi::new(&d.path().join("x".repeat(200)), Duration::from_secs(5));
    let t0 = std::time::Instant::now();
    let e = api.wait_listening(Duration::from_secs(30), || true).unwrap_err();
    assert!(e.starts_with("connect "), "{e}");
    assert!(t0.elapsed() < Duration::from_secs(5));
}
