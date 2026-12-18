use super::*;
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

/// One scripted reply.
#[derive(Debug, Clone)]
pub(crate) enum Reply {
    Ok(u16, Vec<(&'static str, String)>, Vec<u8>),
    /// A transport error (connection reset, DNS failure, …).
    Io,
    /// Headers fine, body fails after these bytes.
    BrokenBody(Vec<u8>),
    /// A file served like a CDN does: a `Range` request (`bytes=a-b`, `bytes=a-`, `bytes=-n`)
    /// gets a 206 with its `Content-Range`, any other request the whole file.
    Ranged(Vec<u8>),
}

/// The 206 (or 416) `Reply::Ranged` gives for `range`.
fn ranged(file: &[u8], range: &str) -> HttpResponse {
    let len = file.len() as u64;
    let spec = range.strip_prefix("bytes=").unwrap();
    let (a, b) = spec.split_once('-').unwrap();
    let (first, last) = match (a.parse::<u64>().ok(), b.parse::<u64>().ok()) {
        (None, Some(n)) => (len.saturating_sub(n), len - 1),
        (Some(a), None) => (a, len - 1),
        (Some(a), Some(b)) => (a, b.min(len - 1)),
        _ => panic!("bad range {range}"),
    };
    if first > last || first >= len {
        return HttpResponse {
            status: 416,
            headers: vec![],
            body: Box::new(std::io::empty()),
        };
    }
    HttpResponse {
        status: 206,
        headers: vec![("Content-Range".into(), format!("bytes {first}-{last}/{len}"))],
        body: Box::new(std::io::Cursor::new(
            file[first as usize..=last as usize].to_vec(),
        )),
    }
}

pub(crate) fn ok(body: &[u8]) -> Reply {
    Reply::Ok(200, vec![], body.to_vec())
}

pub(crate) fn status(s: u16) -> Reply {
    Reply::Ok(s, vec![], vec![])
}

/// A recorded request: (url, headers).
pub(crate) type Logged = (String, Vec<(String, String)>);
/// Each URL and the replies it gives, in order.
pub(crate) type Routes = Vec<(String, Vec<Reply>)>;

/// Scripted transport: each URL answers its queue in order, then repeats its last reply.
#[derive(Default)]
pub(crate) struct Fake {
    pub replies: Mutex<HashMap<String, VecDeque<Reply>>>,
    /// Every request: (url, headers).
    pub log: Mutex<Vec<Logged>>,
    /// The network is down: every request is refused (and logged).
    pub down: bool,
}

impl Fake {
    pub(crate) fn with(routes: Routes) -> Arc<Fake> {
        let f = Fake::default();
        for (u, r) in routes {
            f.replies.lock().unwrap().insert(u, r.into());
        }
        Arc::new(f)
    }

    /// A network that is down: every connection is refused.
    pub(crate) fn unreachable() -> Arc<Fake> {
        Arc::new(Fake {
            down: true,
            ..Fake::default()
        })
    }

    pub(crate) fn urls(&self) -> Vec<String> {
        self.log.lock().unwrap().iter().map(|(u, _)| u.clone()).collect()
    }
}

/// A body that fails after these bytes.
pub(crate) struct Broken(pub std::io::Cursor<Vec<u8>>);
impl Read for Broken {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self.0.read(buf)? {
            0 => Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "reset by peer",
            )),
            n => Ok(n),
        }
    }
}

/// Holds a request back until others were made too: one after the other would never get past it.
pub(crate) struct Held {
    fake: Arc<Fake>,
    /// URL → those it waits for.
    waits: HashMap<String, Vec<String>>,
    asked: Mutex<Vec<String>>,
    cv: std::sync::Condvar,
}

impl Held {
    pub(crate) fn new(fake: Arc<Fake>, waits: impl IntoIterator<Item = (String, Vec<String>)>) -> Arc<Held> {
        Arc::new(Held {
            fake,
            waits: waits.into_iter().collect(),
            asked: Default::default(),
            cv: Default::default(),
        })
    }
}

impl Transport for Held {
    fn get(&self, url: &str, headers: &[(&str, &str)]) -> std::io::Result<HttpResponse> {
        let mut asked = self.asked.lock().unwrap();
        asked.push(url.to_owned());
        self.cv.notify_all();
        let need = self.waits.get(url).cloned().unwrap_or_default();
        let (asked, out) = self
            .cv
            .wait_timeout_while(asked, Duration::from_secs(20), |a| {
                !need.iter().all(|n| a.contains(n))
            })
            .unwrap();
        drop(asked);
        assert!(!out.timed_out(), "{url} was asked for alone");
        self.fake.get(url, headers)
    }
}

impl Transport for Fake {
    fn get(&self, url: &str, headers: &[(&str, &str)]) -> std::io::Result<HttpResponse> {
        self.log.lock().unwrap().push((
            url.to_owned(),
            headers
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
        ));
        if self.down {
            return Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionRefused,
                "network is unreachable",
            ));
        }
        let mut map = self.replies.lock().unwrap();
        let q = map.get_mut(url).unwrap_or_else(|| panic!("unexpected GET {url}"));
        let r = if q.len() > 1 {
            q.pop_front().unwrap()
        } else {
            q.front().cloned().unwrap()
        };
        match r {
            Reply::Io => Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionRefused,
                "connection refused",
            )),
            Reply::Ok(status, headers, body) => Ok(HttpResponse {
                status,
                headers: headers.into_iter().map(|(k, v)| (k.to_owned(), v)).collect(),
                body: Box::new(std::io::Cursor::new(body)),
            }),
            Reply::Ranged(file) => Ok(
                match headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("range")) {
                    Some((_, r)) => ranged(&file, r),
                    None => HttpResponse {
                        status: 200,
                        headers: vec![],
                        body: Box::new(std::io::Cursor::new(file)),
                    },
                },
            ),
            Reply::BrokenBody(b) => Ok(HttpResponse {
                status: 200,
                headers: vec![],
                body: Box::new(Broken(std::io::Cursor::new(b))),
            }),
        }
    }
}

thread_local! {
    pub(crate) static SLEPT: RefCell<Vec<Duration>> = const { RefCell::new(Vec::new()) };
}

pub(crate) fn record_sleep(d: Duration) {
    SLEPT.with(|s| s.borrow_mut().push(d));
}

pub(crate) fn slept() -> Vec<u64> {
    SLEPT.with(|s| s.borrow_mut().drain(..).map(|d| d.as_secs()).collect())
}

pub(crate) fn http(t: Arc<Fake>) -> Http {
    Http {
        transport: t,
        policy: RetryPolicy::default(),
        sleep: record_sleep,
    }
}

const URL: &str = "https://example.com/asset";

fn fetch(replies: Vec<Reply>, body_sha_of: &[u8]) -> (crate::Result<u64>, tempfile::TempDir, Arc<Fake>) {
    let t = Fake::with(vec![(URL.into(), replies)]);
    let d = tempfile::tempdir().unwrap();
    let r = fetch_verified(
        &http(t.clone()),
        URL,
        &[],
        &Expected::sha256(Sha256Hex::of(body_sha_of)),
        &d.path().join("dl/x"),
    );
    (r, d, t)
}

#[test]
fn downloads_and_verifies() {
    slept();
    let (r, d, t) = fetch(vec![ok(b"firecracker")], b"firecracker");
    assert_eq!(r.unwrap(), 11);
    assert_eq!(std::fs::read(d.path().join("dl/x")).unwrap(), b"firecracker");
    assert!(!d.path().join("dl/x.partial").exists());
    assert_eq!(t.urls(), [URL]);
    assert!(slept().is_empty());
}

#[test]
fn retries_429_honouring_retry_after_and_5xx_with_backoff() {
    slept();
    let (r, ..) = fetch(
        vec![
            Reply::Ok(429, vec![("retry-after", "3".into())], vec![]),
            status(502),
            Reply::Io,
            ok(b"x"),
        ],
        b"x",
    );
    assert_eq!(r.unwrap(), 1);
    assert_eq!(slept(), [3, 2, 4]);
}

#[test]
fn gives_up_after_the_attempt_budget_with_exit_10() {
    slept();
    let (r, d, t) = fetch(vec![status(503)], b"x");
    let e = r.unwrap_err();
    assert_eq!(e.exit_code(), 10);
    assert!(e.retryable());
    assert_eq!(
        e.to_string(),
        format!("download of {URL} failed: HTTP 503 after 5 attempts")
    );
    assert_eq!(t.urls().len(), 5);
    assert_eq!(slept(), [1, 2, 4, 8]);
    assert!(!d.path().join("dl/x").exists());
}

#[test]
fn client_errors_are_not_retried() {
    slept();
    let (r, _, t) = fetch(vec![status(404)], b"x");
    let e = r.unwrap_err();
    assert_eq!(
        (e.exit_code(), e.to_string()),
        (10, format!("download of {URL} failed: HTTP 404"))
    );
    assert_eq!(t.urls().len(), 1);
    assert!(slept().is_empty());
}

#[test]
fn a_tampered_download_fails_sha_with_exit_10_and_leaves_nothing() {
    let (r, d, t) = fetch(vec![ok(b"evil bytes")], b"good bytes");
    let e = r.unwrap_err();
    assert_eq!(e.exit_code(), 10);
    let m = e.to_string();
    assert!(m.contains("sha256 mismatch: expected"), "{m}");
    assert!(m.contains(&Sha256Hex::of(b"evil bytes").to_string()), "{m}");
    assert!(m.contains("the file was discarded"), "{m}");
    assert!(!d.path().join("dl/x").exists());
    assert!(!d.path().join("dl/x.partial").exists());
    assert_eq!(t.urls().len(), 1, "a mismatch is never retried");
}

#[test]
fn a_body_that_breaks_off_is_retried() {
    slept();
    let (r, d, t) = fetch(vec![Reply::BrokenBody(b"who".to_vec()), ok(b"whole")], b"whole");
    assert_eq!(r.unwrap(), 5);
    assert_eq!(std::fs::read(d.path().join("dl/x")).unwrap(), b"whole");
    assert_eq!((t.urls().len(), slept()), (2, vec![1]));

    let (r, d, t) = fetch(vec![Reply::BrokenBody(b"half".to_vec())], b"whole");
    let e = r.unwrap_err();
    assert_eq!(e.exit_code(), 10);
    assert!(
        e.to_string()
            .contains("the body broke off: reset by peer after 5 attempts"),
        "{e}"
    );
    assert!(!d.path().join("dl/x.partial").exists());
    assert_eq!(t.urls().len(), 5);
    slept();
}

#[cfg(unix)]
#[test]
fn verified_writes_check_size_and_mode() {
    let d = tempfile::tempdir().unwrap();
    let dst = d.path().join("f");
    let want = |size| Expected {
        sha256: Sha256Hex::of(b"abc"),
        size,
        mode: 0o600,
    };
    assert_eq!(write_verified(&b"abc"[..], &dst, &want(Some(3))).unwrap(), 3);
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(&dst).unwrap().permissions().mode() & 0o777,
        0o600
    );
    for (body, size, msg) in [
        (&b"abcd"[..], Some(3), "expected 3 bytes, got more;"),
        (&b"ab"[..], Some(3), "expected 3 bytes, got only 2"),
        (&b"abd"[..], None, "sha256 mismatch"),
    ] {
        match write_verified(body, &d.path().join("g"), &want(size)) {
            Err(VerifyError::Mismatch(m)) => assert!(m.contains(msg), "{m}"),
            other => panic!("{other:?}"),
        }
        assert!(!d.path().join("g").exists() && !d.path().join("g.partial").exists());
    }
}

#[test]
fn is_verified_checks_without_touching() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("f");
    let sha = Sha256Hex::of(b"abc");
    assert!(!is_verified(&p, &sha).unwrap(), "absent");
    std::fs::write(&p, b"abc").unwrap();
    assert!(is_verified(&p, &sha).unwrap());
    std::fs::write(&p, b"rot").unwrap();
    assert!(!is_verified(&p, &sha).unwrap());
    assert_eq!(std::fs::read(&p).unwrap(), b"rot", "a mismatch is left in place");
    let dir = d.path().join("dir");
    std::fs::create_dir(&dir).unwrap();
    assert!(is_verified(&dir, &sha).is_err(), "an unreadable path is an error");
}

#[test]
fn retry_policy_and_status_classes() {
    let p = RetryPolicy::default();
    assert_eq!(p.delay(1, None), Duration::from_secs(1));
    assert_eq!(p.delay(3, None), Duration::from_secs(4));
    assert_eq!(p.delay(10, None), Duration::from_secs(30), "capped");
    assert_eq!(p.delay(1, Some(" 7 ")), Duration::from_secs(7));
    assert_eq!(
        p.delay(1, Some("3600")),
        Duration::from_secs(30),
        "server waits are capped too"
    );
    assert_eq!(
        p.delay(2, Some("Wed, 21 Oct 2026 07:28:00 GMT")),
        Duration::from_secs(2)
    );
    for s in [429, 500, 502, 503, 599] {
        assert!(retryable_status(s), "{s}");
    }
    for s in [200, 301, 400, 401, 403, 404, 600] {
        assert!(!retryable_status(s), "{s}");
    }
}

#[test]
fn helpers() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("f");
    std::fs::write(&p, b"abc").unwrap();
    assert_eq!(sha256_file(&p).unwrap(), Sha256Hex::of(b"abc"));
    assert!(sha256_file(&d.path().join("missing")).is_err());
    let r = HttpResponse {
        status: 200,
        headers: vec![("Retry-After".into(), "1".into())],
        body: Box::new(std::io::empty()),
    };
    assert_eq!(r.header("retry-after"), Some("1"));
    assert_eq!(r.header("x"), None);
    assert!(format!("{r:?}").contains("status: 200"));
    let h = Http::new(Fake::with(vec![]));
    assert_eq!(h.policy, RetryPolicy::default());
    assert!(format!("{h:?}").contains("attempts: 5"));
    assert!(matches!(
        write_verified(
            std::io::empty(),
            &p.join("under-a-file"),
            &Expected::sha256(Sha256Hex::of(b"")),
        ),
        Err(VerifyError::Local(PropelError::Internal(_)))
    ));
}

/// The real transport against a one-shot local HTTP/1.1 server: status, headers and a
/// streamed body come through, and a non-2xx status is a response, not an error.
#[test]
fn ureq_transport_speaks_real_http() {
    use std::io::Write as _;
    use std::net::TcpListener;
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        for (status, body) in [("200 OK", "hello"), ("429 Too Many Requests", "")] {
            let (mut s, _) = l.accept().unwrap();
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
            assert!(req.contains("x-probe: 1"), "{req}");
            assert!(req.contains("user-agent: propel-engine/"), "{req}");
            write!(
                s,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nRetry-After: 2\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    let t = UreqTransport::default();
    let url = format!("http://{addr}/x");
    let mut r = t.get(&url, &[("X-Probe", "1")]).unwrap();
    assert_eq!(r.status, 200);
    let mut s = String::new();
    r.body.read_to_string(&mut s).unwrap();
    assert_eq!(s, "hello");
    let r = t.get(&url, &[("X-Probe", "1")]).unwrap();
    assert_eq!((r.status, r.header("retry-after")), (429, Some("2")));
    server.join().unwrap();
    assert!(t.get("http://127.0.0.1:1/", &[]).is_err());
    assert!(format!("{t:?}").contains("UreqTransport"));
}

#[test]
fn a_download_nobody_wants_any_more_is_not_tried_again() {
    let t = Fake::with(vec![("https://e.org/a".into(), vec![status(503)])]);
    let h = http(t.clone());
    let asked = || t.urls().len();
    let get = |wanted: &dyn Fn() -> bool| {
        h.download_while("https://e.org/a", &[], Some(wanted), |_| Ok(()))
            .unwrap_err()
    };
    let Fail::Exhausted(why) = get(&|| asked() < 2) else {
        panic!("a 503 is retried")
    };
    assert_eq!(asked(), 2);
    assert_eq!(why, "HTTP 503, and no longer needed");
    // Wanted to the end, it has every try.
    get(&|| true);
    assert_eq!(asked(), 2 + h.policy.attempts as usize);
}
