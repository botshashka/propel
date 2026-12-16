//! Asks the renew agent in the JVM (`guest/renew`) for new random numbers: a connection to its Unix
//! socket is the request, one line the answer ([`parse`]).

use propel_proto::control::RenewRandomResult;
use propel_proto::line::{Line, read_line};
use std::io::{self, BufReader};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

/// The longest answer read: an `err` line carries an exception's message.
const MAX_ANSWER: usize = 4 << 10;

/// One renewal, answered within `timeout`.
pub fn renew(socket: &Path, timeout: Duration) -> Result<RenewRandomResult, String> {
    let s = UnixStream::connect(socket).map_err(|e| format!("connect {}: {e}", socket.display()))?;
    s.set_read_timeout(Some(timeout))
        .map_err(|e| format!("set the read timeout: {e}"))?;
    let mut line = Vec::new();
    match read_line(&mut BufReader::new(s), MAX_ANSWER, &mut line) {
        Ok(Line::Complete) => parse(&String::from_utf8_lossy(&line)),
        Ok(Line::Eof) => Err("the renew agent closed the connection without an answer".into()),
        Ok(Line::TooLong) => Err(format!("the renew agent's answer exceeds {MAX_ANSWER} bytes")),
        Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => Err(format!(
            "no answer from the renew agent within {} ms",
            timeout.as_millis()
        )),
        Err(e) => Err(format!("read the renew agent's answer: {e}")),
    }
}

/// `ok generators=<n> threads=<n> server=<rest of the line>` or `err <why>`.
fn parse(line: &str) -> Result<RenewRandomResult, String> {
    let line = line.trim_end();
    if let Some(why) = line.strip_prefix("err ") {
        return Err(format!("the renew agent failed: {why}"));
    }
    let fields = || {
        let rest = line.strip_prefix("ok generators=")?;
        let (generators, rest) = rest.split_once(" threads=")?;
        let (threads, server) = rest.split_once(" server=")?;
        Some(RenewRandomResult {
            generators: generators.parse().ok()?,
            threads: threads.parse().ok()?,
            server: server.to_owned(),
        })
    };
    fields().ok_or_else(|| format!("the renew agent answered {line:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::renew_agent;

    const TIMEOUT: Duration = Duration::from_secs(10);

    #[test]
    fn reads_the_agents_answers() {
        // As the agent prints them (`guest/renew/check` matches the same lines).
        assert_eq!(
            parse("ok generators=118 threads=46 server=renewed\n"),
            Ok(RenewRandomResult {
                generators: 118,
                threads: 46,
                server: "renewed".into()
            })
        );
        let failed = "failed: java.util.concurrent.RejectedExecutionException: a b=c";
        assert_eq!(
            parse(&format!("ok generators=0 threads=1 server={failed}"))
                .unwrap()
                .server,
            failed
        );
        assert_eq!(
            parse("err java.io.IOException: no entropy").unwrap_err(),
            "the renew agent failed: java.io.IOException: no entropy"
        );
        for bad in [
            "",
            "ok",
            "ok generators=x threads=1 server=none",
            "ok generators=1 threads=-1 server=none",
            "ok generators=1 threads=1",
        ] {
            let e = parse(bad).unwrap_err();
            assert!(e.contains(&format!("{bad:?}")), "{e}");
        }
    }

    #[test]
    fn asks_by_connecting_and_names_what_went_wrong() {
        let d = tempfile::tempdir().unwrap();
        let at = |name: &str, answer: &str| {
            let socket = d.path().join(name);
            renew_agent(&socket, answer);
            socket
        };
        let r = renew(&at("ok", "ok generators=3 threads=2 server=none\n"), TIMEOUT).unwrap();
        assert_eq!((r.generators, r.threads, r.server.as_str()), (3, 2, "none"));

        let e = renew(&d.path().join("nobody"), TIMEOUT).unwrap_err();
        assert!(e.starts_with("connect "), "{e}");
        let e = renew(&at("silent", ""), TIMEOUT).unwrap_err();
        assert!(e.contains("without an answer"), "{e}");
        let e = renew(&at("long", &"x".repeat(MAX_ANSWER + 1)), TIMEOUT).unwrap_err();
        assert!(e.contains("exceeds"), "{e}");
    }

    #[test]
    fn gives_a_wedged_jvm_up_at_the_deadline() {
        let d = tempfile::tempdir().unwrap();
        let socket = d.path().join("wedged");
        // Connected by the kernel's backlog, never accepted.
        let _l = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let e = renew(&socket, Duration::from_millis(50)).unwrap_err();
        assert!(e.contains("within 50 ms"), "{e}");
    }
}
