//! Every daemon-backed command against the fake daemon (the real listeners in front of
//! `FakeBackend`): its exact `--json` output, its human output and its exit codes.

use crate::testkit::{Daemon, json, run_ctx};
use propel_core::daemon::fake::{self, SNAPSHOT_ID};
use propel_proto::ErrorCode;
use propel_proto::api::{CreateInstanceRequest, InstanceState, WaitMode};
use propel_proto::error::ErrorObject;
use serde_json::{Value, json};

const I1: &str = "ins_01JQ8000000000000000000001";
const I2: &str = "ins_01JQ8000000000000000000002";
const I3: &str = "ins_01JQ8000000000000000000003";

fn instance(n: u32, name: Option<&str>) -> Value {
    serde_json::to_value(fake::instance(n, name.map(str::to_owned), SNAPSHOT_ID)).unwrap()
}

/// A daemon with `n` instances already running (ids `I1`…).
fn with_instances(n: u32) -> Daemon {
    let d = Daemon::start();
    for _ in 0..n {
        assert_eq!(d.run(&["-q", "spawn", "lp-demo"]).code, 0);
    }
    d
}

// ---- spawn ---------------------------------------------------------------------------------

#[test]
fn spawn_prints_the_daemons_instance() {
    let d = Daemon::start();
    let r = d.run(&["--json", "spawn", "lp-demo"]);
    assert_eq!(r.code, 0, "{}", r.err);
    // The wire shape, spelled out once.
    assert_eq!(
        r.json(),
        json!({
            "id": I1,
            "name": null,
            "snapshot": SNAPSHOT_ID,
            "state": "ready",
            "slot": 0,
            "memory_backing": "hugetlb-2m",
            "ports": [{"guest": 25565, "proto": "tcp", "role": "game", "host": "127.0.0.1:25600", "direct": "10.201.0.2:25565"}],
            "timings_ms": {"load": 8.0, "step": 11.0, "api_to_ready": 80.0, "load_to_slp": 60.0},
            "pid": 1001,
            "created_at": "2026-12-09T00:00:00Z",
            "log_offset": 0
        })
    );
    assert_eq!(r.err, "");
    assert_eq!(
        d.fake.state().last_spawn.clone().unwrap(),
        CreateInstanceRequest::new("lp-demo"),
        "the defaults are the API's"
    );

    let r = d.run(&["spawn", "lp-demo", "--name", "lobby"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(
        r.out,
        format!(
            "✓ Spawned {I2} (lobby) in 80 ms: Minecraft on 127.0.0.1:25620\n  logs: propel logs lobby  ·  stop: propel kill lobby\n"
        )
    );
    let r = d.run(&["-q", "spawn", "lp-demo"]);
    assert_eq!(r.out, format!("{I3}\n"));
    let r = d.run(&["-v", "spawn", "lp-demo"]);
    assert!(
        r.out.contains(
            "\n  hugetlb-2m · slot 3 · load→SLP 60.0 ms · load 8.0 ms · step 11.0 ms · api→ready 80.0 ms\n"
        ),
        "{}",
        r.out
    );
}

#[test]
fn a_spawned_instance_lists_its_extra_ports_and_a_bad_name_never_reaches_the_daemon() {
    let mut i: propel_proto::api::Instance = serde_json::from_value(instance(1, None)).unwrap();
    i.ports.push(propel_proto::api::InstancePort {
        guest: 8123,
        proto: propel_proto::api::PortProto::Tcp,
        role: None,
        host: Some("127.0.0.1:25601".into()),
        direct: Some("10.201.0.2:8123".into()),
    });
    let mut extra = i.ports[1].clone();
    extra.guest = 9000;
    extra.host = None;
    i.ports.push(extra);
    let lines = crate::instances::spawned_lines(&i, false);
    assert!(
        lines.contains(&"  port 8123 → 127.0.0.1:25601".to_owned()),
        "{lines:?}"
    );
    assert!(lines.contains(&"  port 9000 → –".to_owned()), "{lines:?}");

    let d = Daemon::start();
    let r = d.run(&["--json", "spawn", "lp-demo", "--name", "no spaces"]);
    assert_eq!((r.code, r.error().error.code), (2, ErrorCode::InvalidArgument));
    assert!(d.calls().is_empty(), "{:?}", d.calls());
}

#[test]
fn spawn_maps_every_flag_and_count_gives_an_array() {
    let d = Daemon::start();
    let r = d.run(&[
        "--json",
        "spawn",
        "lp-demo",
        "--name",
        "w",
        "--count",
        "2",
        "--clock-offset",
        "+1d",
        "--wait",
        "none",
        "--timeout",
        "10s",
        "--wait-capacity",
        "5s",
        "--rebuild-stale",
        "--replace",
        "--no-inject-entropy",
    ]);
    assert_eq!(r.code, 0, "{}", r.err);
    let want = CreateInstanceRequest {
        name: Some("w".into()),
        count: 2,
        clock_offset_ms: 86_400_000,
        wait: WaitMode::None,
        timeout_ms: 10_000,
        wait_capacity_ms: 5_000,
        rebuild_stale: true,
        replace: true,
        inject_entropy: false,
        ..CreateInstanceRequest::new("lp-demo")
    };
    assert_eq!(d.fake.state().last_spawn.clone().unwrap(), want);
    let v = r.json();
    let names: Vec<&str> = v
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["w-1", "w-2"]);
    assert_eq!(v[0]["state"], "starting");
    assert_eq!(v[0]["clock"]["offset_ms"], 86_400_000);

    // Humans: each instance, then one hint.
    let r = d.run(&[
        "spawn",
        "lp-demo",
        "--count",
        "2",
        "--wait",
        "none",
        "--clock-offset",
        "-1h",
    ]);
    assert_eq!(r.code, 0, "{}", r.err);
    let lines: Vec<&str> = r.out.lines().collect();
    assert_eq!(
        lines,
        [
            "✓ Restored ins_01JQ8000000000000000000003: Minecraft on 127.0.0.1:25640 (still starting; --wait ready waits for it)",
            "  clock -3600000 ms (1 step, +0 ms from target)",
            "✓ Restored ins_01JQ8000000000000000000004: Minecraft on 127.0.0.1:25660 (still starting; --wait ready waits for it)",
            "  clock -3600000 ms (1 step, +0 ms from target)",
            &format!("  list: propel ls  ·  stop: propel kill --snapshot {SNAPSHOT_ID}"),
        ]
    );
}

#[test]
fn spawn_failures_keep_the_daemons_code() {
    let d = with_instances(3);
    // 4 fit; a fifth doesn't: exit 7, and the others stay.
    let r = d.run(&["--json", "spawn", "lp-demo", "--count", "2"]);
    assert_eq!(r.code, 7, "{}", r.err);
    assert_eq!(r.out, "");
    let e = r.error().error;
    assert_eq!(e.code, ErrorCode::CapacityExhausted);
    assert!(e.retryable);
    let r = d.run(&["spawn", "lp-demo", "--count", "2"]);
    assert_eq!(r.code, 7);
    assert!(r.err.starts_with("error[capacity_exhausted]: "), "{}", r.err);
    assert_eq!(r.err.lines().count(), 1, "one line: {}", r.err);
    assert_eq!(d.fake.state().instances.len(), 3);

    let r = d.run(&["spawn", "lp-demo", "--name", "a"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let r = d.run(&["--json", "spawn", "lp-demo", "--name", "a"]);
    assert_eq!(r.code, ErrorCode::NameConflict.exit_code());
    assert_eq!(r.error().error.code, ErrorCode::NameConflict);
    let r = d.run(&["--json", "spawn", "nope"]);
    assert_eq!((r.code, r.error().error.code), (5, ErrorCode::NotFound));
    // A bad name never reaches the daemon.
    let before = d.calls().len();
    assert_eq!(d.run(&["spawn", "lp-demo", "--name", "Bad Name"]).code, 2);
    assert_eq!(d.calls().len(), before);
}

#[test]
fn spawn_defaults_to_the_recipes_snapshot() {
    let t = tempfile::tempdir().unwrap();
    let e = crate::instances::default_snapshot(t.path()).unwrap_err();
    assert_eq!(e.code(), ErrorCode::InvalidArgument);
    assert!(e.to_string().contains("no SNAPSHOT given"), "{e}");
    std::fs::write(
        t.path().join("propel.toml"),
        "[server]\npaper = \"26.3\"\neula = true\n",
    )
    .unwrap();
    let e = crate::instances::default_snapshot(t.path()).unwrap_err();
    assert!(e.to_string().contains("has no `name`"), "{e}");
    std::fs::write(
        t.path().join("propel.toml"),
        "name = \"lp-demo\"\n[server]\npaper = \"26.3\"\neula = true\n",
    )
    .unwrap();
    assert_eq!(crate::instances::default_snapshot(t.path()).unwrap(), "lp-demo");
    std::fs::write(t.path().join("propel.toml"), "bogus").unwrap();
    assert_eq!(
        crate::instances::default_snapshot(t.path()).unwrap_err().code(),
        ErrorCode::RecipeInvalid
    );
}

// ---- ls ------------------------------------------------------------------------------------

#[test]
fn ls_lists_the_daemons_instances() {
    let d = Daemon::start();
    let r = d.run(&["ls"]);
    assert_eq!(
        (r.code, r.out.as_str()),
        (0, "No instances. `propel spawn` restores one.\n")
    );
    assert_eq!(d.run(&["--json", "ls"]).json(), json!([]));

    d.run(&["spawn", "lp-demo", "--name", "a"]);
    d.run(&["spawn", "lp-demo"]);
    let mut crashed = fake::instance(9, None, "snp_other");
    crashed.state = InstanceState::Crashed;
    d.fake.state().exited.push(crashed.clone());

    let r = d.run(&["--json", "ls"]);
    assert_eq!(r.json(), json!([instance(1, Some("a")), instance(2, None)]));
    let r = d.run(&["ls"]);
    assert_eq!(
        r.out,
        format!(
            "ID                             NAME             STATE    ADDRESS               SNAPSHOT\n\
             {I1} a                ready    127.0.0.1:25600       {SNAPSHOT_ID}\n\
             {I2} –                ready    127.0.0.1:25620       {SNAPSHOT_ID}\n"
        )
    );
    let r = d.run(&["-v", "ls"]);
    assert!(r.out.lines().next().unwrap().contains(" BACKING "), "{}", r.out);
    assert!(r.out.contains(" hugetlb-2m "), "{}", r.out);

    // --all adds the exited ones; --snapshot filters by every snapshot a name or prefix means.
    let r = d.run(&["--json", "ls", "--all"]);
    assert_eq!(r.json().as_array().unwrap().len(), 3);
    assert_eq!(r.json()[2], serde_json::to_value(&crashed).unwrap());
    for s in ["lp-demo", SNAPSHOT_ID, &SNAPSHOT_ID[..12]] {
        let r = d.run(&["--json", "ls", "--all", "--snapshot", s]);
        assert_eq!(r.code, 0, "{s}: {}", r.err);
        assert_eq!(r.json().as_array().unwrap().len(), 2, "{s}");
    }
    let r = d.run(&["--json", "ls", "--snapshot", "nope"]);
    assert_eq!((r.code, r.error().error.code), (5, ErrorCode::NotFound));
}

// ---- reset ---------------------------------------------------------------------------------

#[test]
fn reset_restores_in_the_same_slot() {
    let d = Daemon::start();
    let r = d.run(&["--json", "reset"]);
    assert_eq!(r.code, 5, "no instance: {}", r.err);
    assert!(r.error().error.message.contains("propel spawn"), "{}", r.err);

    d.run(&["spawn", "lp-demo", "--name", "a"]);
    let r = d.run(&["--json", "reset", "--timeout", "5s"]);
    assert_eq!(r.code, 0, "the only one: {}", r.err);
    let mut want = instance(2, Some("a"));
    want["slot"] = json!(0);
    want["ports"] = instance(1, None)["ports"].clone();
    assert_eq!(r.json(), want);
    assert!(
        d.calls().contains(&format!("reset {I1} timeout_ms=5000")),
        "{:?}",
        d.calls()
    );

    let r = d.run(&["reset", "a"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(
        r.out.starts_with(&format!(
            "✓ Spawned {I3} (a) in 80 ms: Minecraft on 127.0.0.1:25600\n"
        )),
        "{}",
        r.out
    );

    d.run(&["spawn", "lp-demo"]);
    let r = d.run(&["--json", "reset"]);
    assert_eq!(r.code, 2, "{}", r.err);
    assert!(
        r.error().error.message.contains("name the one to reset"),
        "{}",
        r.err
    );
    let r = d.run(&["--json", "reset", "nope"]);
    assert_eq!(r.code, 5);
}

// ---- exec ----------------------------------------------------------------------------------

#[test]
fn exec_runs_console_lines_and_shell_commands() {
    let d = with_instances(1);
    let r = d.run(&[
        "--json",
        "exec",
        I1,
        "list",
        "--expect",
        "ran",
        "--idle",
        "100ms",
        "--timeout",
        "2s",
    ]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(
        r.json(),
        json!({"matched": true, "lines": ["[00:00:04 INFO]: ran list"], "offset_from": 100, "offset_to": 140})
    );
    assert!(
        d.calls().iter().any(|c| c
            .contains(r#"Console { line: "list", expect: Some("ran"), idle_ms: 100, timeout_ms: 2000 }"#)),
        "{:?}",
        d.calls()
    );
    let r = d.run(&["exec", I1, "list"]);
    assert_eq!(r.out, "[00:00:04 INFO]: ran list\n");
    let r = d.run(&["--json", "exec", I1, "list", "--expect", "nothing like it"]);
    assert_eq!((r.code, r.error().error.code), (4, ErrorCode::ExpectNotMatched));

    let r = d.run(&["--json", "exec", I1, "--shell", "--", "uname", "-r"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(
        r.json(),
        json!({"status": 0, "stdout": "uname -r\n", "stderr": ""})
    );
    let r = d.run(&["exec", I1, "--shell", "--", "uname", "-r"]);
    assert_eq!((r.code, r.out.as_str()), (0, "uname -r\n"));
    let r = d.run(&["exec", I1, "--shell", "--", "false", "x"]);
    assert_eq!(r.code, 1);
    assert_eq!(r.out, "false x\n");
    assert!(r.err.contains("`false x` exited with status 1"), "{}", r.err);
    let r = d.run(&["--json", "exec", "nope", "list"]);
    assert_eq!(r.code, 5);
}

// ---- logs ----------------------------------------------------------------------------------

/// Takes `n` lines, then reports a closed pipe.
struct Head {
    lines: usize,
    out: Vec<u8>,
}

impl std::io::Write for Head {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        if self.out.iter().filter(|&&c| c == b'\n').count() >= self.lines {
            return Err(std::io::ErrorKind::BrokenPipe.into());
        }
        self.out.extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn logs_print_the_paper_log() {
    let d = with_instances(1);
    let r = d.run(&["logs", I1]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(
        r.out,
        "[00:00:01 INFO]: Done (1.0s)!\n[00:00:02 INFO]: joined\n[00:00:03 INFO]: left\n"
    );
    let r = d.run(&["--json", "logs", I1, "--from", "30"]);
    let v: Vec<Value> = r.out.lines().map(json).collect();
    assert_eq!(
        v,
        [
            json!({"offset": 30, "next": 54, "text": "[00:00:02 INFO]: joined"}),
            json!({"offset": 54, "next": 76, "text": "[00:00:03 INFO]: left"}),
        ]
    );
    assert!(
        d.calls()
            .contains(&format!("logs {I1} from=Some(30) follow=false"))
    );

    // A follow runs until its reader goes away (`| head -2`): then it ends quietly.
    let mut head = Head {
        lines: 2,
        out: Vec::new(),
    };
    let (code, err) = d.run_into(&["logs", "-f", I1], &mut head);
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        String::from_utf8(head.out).unwrap(),
        "[00:00:01 INFO]: Done (1.0s)!\n[00:00:02 INFO]: joined\n"
    );
    assert!(d.calls().contains(&format!("logs {I1} from=None follow=true")));

    let r = d.run(&["--json", "logs", "nope"]);
    assert_eq!((r.code, r.error().error.code), (5, ErrorCode::NotFound));
    assert!(crate::instances::logs_path(&logs_args(&["x y"])).ends_with("/x%20y/logs"));
}

fn logs_args(argv: &[&str]) -> crate::cli::LogsArgs {
    use clap::Parser;
    let cli =
        crate::cli::Cli::try_parse_from(["propel", "logs"].into_iter().chain(argv.iter().copied())).unwrap();
    let crate::cli::Cmd::Logs(a) = cli.cmd else {
        panic!()
    };
    a
}

#[test]
fn a_write_error_other_than_a_closed_pipe_is_internal() {
    struct Broken;
    impl std::io::Write for Broken {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("disk full"))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let e = crate::instances::write_or_stop(&mut Broken, "x").unwrap_err();
    assert_eq!(e.code(), ErrorCode::Internal);
}

// ---- ping ----------------------------------------------------------------------------------

#[test]
fn ping_reaches_an_instances_game_port() {
    let d = with_instances(1);
    let a = super::ping::paper(super::ping::REAL_STATUS);
    d.fake.state().instances[0].ports[0].host = Some(a.to_string());
    let r = d.run(&["--json", "ping", I1]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.json()["version"], "Paper 26.3");
    // Through the TCP listener too (its address is loopback, so the instance's is kept).
    let a = super::ping::paper(super::ping::REAL_STATUS);
    d.fake.state().instances[0].ports[0].host = Some(a.to_string());
    let host = format!("http://{}", d.http);
    let r = d.run(&["--host", &host, "--json", "ping", I1]);
    assert_eq!(r.code, 0, "{}", r.err);

    let mut crashed = fake::instance(5, None, SNAPSHOT_ID);
    crashed.state = InstanceState::Crashed;
    d.fake.state().exited.push(crashed);
    let r = d.run(&["--json", "ping", "ins_01JQ8000000000000000000005"]);
    assert_eq!(r.code, 5, "{}", r.err);
    assert!(r.error().error.message.contains("(crashed)"), "{}", r.err);
    d.fake.state().instances[0].ports.clear();
    assert_eq!(d.run(&["--json", "ping", I1]).code, 5);
    d.fake.state().instances[0].ports = fake::instance(1, None, SNAPSHOT_ID).ports;
    d.fake.state().instances[0].ports[0].host = Some("not an address".into());
    assert_eq!(d.run(&["--json", "ping", I1]).code, 1);
}

#[test]
fn ping_through_a_remote_daemon_dials_that_host() {
    use crate::client::{Client, Target};
    let d = with_instances(1);
    let a = super::ping::paper(super::ping::REAL_STATUS);
    d.fake.state().instances[0].ports[0].host = Some(format!("127.0.0.1:{}", a.port()));
    let c = Client::new(&d.ctx(), Some(&crate::cli::Host::Http(d.http.to_string())));
    let Target::Tcp { .. } = &c.target else { panic!() };
    // `localhost:PORT` stands for the daemon's host here; it resolves to the same listener.
    let mut remote = c.clone();
    remote.target = Target::Tcp {
        addr: format!("localhost:{}", d.http.port()),
        token: Some(d.token.clone()),
    };
    let addrs = crate::instances::ping_target(&remote, I1).unwrap();
    assert!(
        addrs.iter().all(|x| x.port() == a.port() && x.ip().is_loopback()),
        "{addrs:?}"
    );
}

// ---- kill ----------------------------------------------------------------------------------

#[test]
fn kill_removes_instances_and_reports_each() {
    let d = with_instances(3);
    let r = d.run(&["--json", "kill", I1]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.json(), json!([{"id": I1, "state": "gone"}]));
    let r = d.run(&["kill", I2]);
    assert_eq!(r.out, format!("Killed {I2}\n"));

    // Every target is tried; the first failure is the exit code, after what went.
    let r = d.run(&["kill", I3, "nope"]);
    assert_eq!(r.code, 5, "{}", r.err);
    assert_eq!(r.out, format!("Killed {I3}\n"));
    assert!(r.err.starts_with("error[not_found]: "), "{}", r.err);
    let r = d.run(&["--json", "kill", "nope"]);
    assert_eq!((r.code, r.out.as_str()), (5, ""));
    let r = d.run(&["kill", "nope", "--ignore-missing"]);
    assert_eq!((r.code, r.out.as_str()), (0, "No instances to kill.\n"));
    assert_eq!(d.run(&["-q", "kill", "--all"]).out, "");

    // --all takes the exited ones too; --snapshot every instance of a name.
    d.run(&["spawn", "lp-demo", "--count", "2"]);
    let mut other = fake::instance(8, None, "snp_other");
    other.state = InstanceState::Crashed;
    d.fake.state().exited.push(other);
    let r = d.run(&["--json", "kill", "--snapshot", "lp-demo"]);
    assert_eq!(r.json().as_array().unwrap().len(), 2, "{}", r.out);
    let r = d.run(&["--json", "kill", "--all"]);
    assert_eq!(
        r.json(),
        json!([{"id": "ins_01JQ8000000000000000000008", "state": "gone"}])
    );
    assert!(d.fake.state().exited.is_empty());
    let r = d.run(&["--json", "kill", "--snapshot", "nope"]);
    assert_eq!(r.code, 5);
}

// ---- snapshots -----------------------------------------------------------------------------

#[test]
fn snapshots_ls_and_inspect_render_the_daemons_view() {
    let d = Daemon::start();
    let r = d.run(&["--json", "snapshots", "ls"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.json(), json!([serde_json::to_value(fake::snapshot()).unwrap()]));
    let mut broken = fake::snapshot();
    broken.manifest =
        json!({"id": "snp_01JF7Q3XKZ8T2M4N6P8R0S2V4X", "state": "broken", "error": "no manifest"})
            .as_object()
            .cloned()
            .unwrap();
    broken.eligible = false;
    broken.hot_state = None;
    d.fake.state().snapshots.push(broken);
    let r = d.run(&["snapshots", "ls"]);
    let lines: Vec<&str> = r.out.lines().collect();
    assert!(
        lines[0].starts_with("ID ") && lines[0].ends_with("EXPIRES"),
        "{}",
        r.out
    );
    assert_eq!(
        lines[1],
        format!(
            "{SNAPSHOT_ID} lp-demo          paper 26.3 #273     2048M hugetlbfs      ready 522 MiB    yes      2026-12-16 14:02"
        )
    );
    assert!(
        lines[2].contains("broken") && lines[2].ends_with("no manifest"),
        "{}",
        lines[2]
    );

    let r = d.run(&["--json", "snapshots", "inspect", "lp-demo"]);
    assert_eq!(r.json(), serde_json::to_value(fake::snapshot()).unwrap());
    let r = d.run(&["snapshots", "inspect", "lp-demo"]);
    assert!(
        r.out
            .starts_with(&format!("{SNAPSHOT_ID} (lp-demo)  ready, eligible\n")),
        "{}",
        r.out
    );
    assert!(r.out.contains("\n  hot       hugetlbfs (present)\n"), "{}", r.out);
    let v = d.run(&["-v", "snapshots", "inspect", "lp-demo"]);
    assert!(
        v.out.contains(&format!(
            "\n  hot       hugetlbfs /run/propel/hugetlbfs/{SNAPSHOT_ID}.mem (present)\n"
        )),
        "{}",
        v.out
    );
    d.fake.state().snapshots[0].hot_state = Some("missing".into());
    let r = d.run(&["snapshots", "inspect", "lp-demo"]);
    assert!(
        r.out.contains("(evicted: `propel snapshots warm` restores it)"),
        "{}",
        r.out
    );
    let r = d.run(&["--json", "snapshots", "inspect", "nope"]);
    assert_eq!((r.code, r.error().error.code), (5, ErrorCode::NotFound));
}

#[test]
fn snapshots_rm_is_refused_while_in_use_unless_forced() {
    let d = with_instances(1);
    let r = d.run(&["--json", "snapshots", "rm", "lp-demo"]);
    assert_eq!(r.code, ErrorCode::InUse.exit_code(), "{}", r.err);
    let e = r.error().error;
    assert_eq!(e.code, ErrorCode::InUse);
    assert_eq!(e.details.unwrap()["dependents"], json!([I1]));
    let r = d.run(&["snapshots", "rm", "lp-demo", "--force"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.out, format!("Removed {SNAPSHOT_ID} (1.0 GiB)\n"));
    assert!(d.fake.state().instances.is_empty(), "its instances went first");
    d.fake.state().snapshots.push(fake::snapshot());
    let r = d.run(&["--json", "snapshots", "rm", SNAPSHOT_ID]);
    assert_eq!(
        r.json(),
        json!({"removed": [SNAPSHOT_ID], "freed_bytes": 1u64 << 30})
    );
    d.fake.state().snapshots.push(fake::snapshot());
    assert_eq!(d.run(&["-q", "snapshots", "rm", "lp-demo"]).out, "");
    assert_eq!(d.run(&["snapshots", "rm", "lp-demo"]).code, 5);
}

#[test]
fn snapshots_prune_and_warm_render_the_reports() {
    let d = Daemon::start();
    let r = d.run(&[
        "--json",
        "snapshots",
        "prune",
        "--expired",
        "--stale",
        "--keep-last",
        "2",
        "--dry-run",
        "--verify",
    ]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(
        r.json(),
        json!({
            "removed": ["images/sha256-ab.ext4"],
            "freed_bytes": 1048576,
            "dry_run": true,
            "details": [{"what": "images/sha256-ab.ext4", "reason": "unreferenced", "bytes": 1048576}],
            "kept": [SNAPSHOT_ID],
            "warnings": []
        })
    );
    assert!(
        d.calls().contains(
            &r#"prune {"expired":true,"stale":true,"keep_last":2,"dry_run":true,"verify":true}"#.to_owned()
        ),
        "{:?}",
        d.calls()
    );
    let r = d.run(&["snapshots", "prune"]);
    assert_eq!(
        r.out,
        "Removed 1 item(s), 1 MiB; 1 snapshot(s) kept\n  unreferenced   images/sha256-ab.ext4 (1 MiB)\n"
    );
    assert_eq!(d.run(&["-q", "snapshots", "prune"]).out, "");

    let r = d.run(&["--json", "snapshots", "warm", "lp-demo"]);
    assert_eq!(
        r.json(),
        json!({
            "id": SNAPSHOT_ID,
            "rehydrated": true,
            "hot": {"kind": "hugetlbfs", "path": format!("/run/propel/hugetlbfs/{SNAPSHOT_ID}.mem")},
            "verified_chunks": 3,
            "timings_ms": {"warm": 120.0}
        })
    );
    let r = d.run(&["snapshots", "warm", "lp-demo"]);
    assert_eq!(
        r.out,
        format!("Warmed {SNAPSHOT_ID}: 3 chunks verified and written to hugetlbfs in 120 ms\n")
    );
    let r = d.run(&["-v", "snapshots", "warm", "lp-demo"]);
    assert!(r.out.contains(" at /run/propel/hugetlbfs/"), "{}", r.out);
    assert_eq!(d.run(&["-q", "snapshots", "warm", "lp-demo"]).out, "");
    assert_eq!(d.run(&["snapshots", "warm", "nope"]).code, 5);
}

// ---- build ---------------------------------------------------------------------------------

fn recipe_dir(d: &Daemon) -> std::path::PathBuf {
    let r = d.path().join("proj");
    std::fs::create_dir_all(r.join("plugins")).unwrap();
    std::fs::write(r.join("plugins/a.jar"), b"PK-a").unwrap();
    std::fs::create_dir_all(r.join("config")).unwrap();
    std::fs::write(r.join("config/extra.yml"), b"motd: hi\n").unwrap();
    std::fs::write(
        r.join("propel.toml"),
        "name = \"lp-demo\"\nplugins = [\"./plugins\"]\n[server]\npaper = \"26.3\"\neula = true\n\
         [[files]]\nsrc = \"config/extra.yml\"\ndest = \"config/extra.yml\"\n",
    )
    .unwrap();
    r
}

#[test]
fn build_uploads_local_inputs_streams_progress_and_writes_the_lock() {
    let d = Daemon::start();
    let dir = recipe_dir(&d);
    let p = dir.to_str().unwrap();
    let r = d.run(&[
        "--json",
        "build",
        p,
        "--name",
        "lp-demo",
        "--store",
        "memory",
        "--max-age",
        "2h",
    ]);
    assert_eq!(r.code, 0, "{}", r.err);
    let mut want = serde_json::to_value(fake::snapshot()).unwrap();
    want["lock"] = serde_json::to_value(fake::lock()).unwrap();
    want["lock_changed"] = json!(true);
    assert_eq!(r.json(), want, "the daemon's snapshot as it is");
    assert_eq!(
        r.err, "[resolve] resolving the recipe\n[boot] booting\n",
        "progress only, on stderr"
    );
    // The lock it resolved, next to the recipe.
    assert_eq!(
        crate::build::read_lock(&dir.join("propel.lock")).unwrap(),
        Some(fake::lock())
    );
    let calls = d.calls();
    let puts = calls.iter().filter(|c| c.starts_with("put_blob ")).count();
    assert_eq!(puts, 2, "the jar and the file: {calls:?}");
    let req = d.fake.state().last_build.clone().unwrap();
    assert_eq!(req.name.as_deref(), Some("lp-demo"));
    assert_eq!(req.store, propel_proto::api::Store::Memory);
    assert_eq!(req.max_age_s, Some(7200));
    assert!(req.lock.is_none() && !req.locked && !req.force);
    assert_eq!(
        req.origin.as_deref(),
        Some(dir.join("propel.toml").to_str().unwrap())
    );
    let inputs = req.inputs.unwrap();
    assert_eq!(inputs.plugins[&0][0].name, "a.jar");
    assert_eq!(inputs.files.len(), 1);
    assert_eq!(
        req.recipe["server"]["version"], "26.3",
        "the recipe as JSON, expanded"
    );

    // Again: nothing to upload, the lock goes along, and the daemon says it's cached.
    let r = d.run(&["build", p, "--locked"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(
        r.out.lines().next().unwrap(),
        format!("{SNAPSHOT_ID} (lp-demo) is up to date (cached; --force rebuilds)")
    );
    assert!(
        !r.out.contains("Wrote "),
        "an unchanged lock isn't rewritten: {}",
        r.out
    );
    let calls = d.calls();
    assert_eq!(
        calls.iter().filter(|c| c.starts_with("put_blob ")).count(),
        2,
        "{calls:?}"
    );
    let req = d.fake.state().last_build.clone().unwrap();
    assert!(req.locked);
    assert_eq!(req.lock.unwrap(), serde_json::to_value(fake::lock()).unwrap());

    // A new build with --force: the summary and where the lock went.
    std::fs::remove_file(dir.join("propel.lock")).unwrap();
    let r = d.run(&["build", p, "--force"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(
        r.out.starts_with(&format!("Built {SNAPSHOT_ID} (lp-demo)\n")),
        "{}",
        r.out
    );
    assert!(
        r.out
            .ends_with(&format!("Wrote {}\n", dir.join("propel.lock").display())),
        "{}",
        r.out
    );
    let r = d.run(&["-q", "build", p, "--force"]);
    assert_eq!(r.out, format!("{SNAPSHOT_ID}\n"));
    assert_eq!(r.err, "", "-q hides progress");
    // A changed jar is uploaded again, and a human sees it.
    std::fs::write(dir.join("plugins/a.jar"), b"PK-v2").unwrap();
    let r = d.run(&["build", p, "--force"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(
        r.err.starts_with("[upload] plugins[0] a.jar (5 B)\n[resolve]"),
        "{}",
        r.err
    );
}

#[test]
fn build_failures_keep_their_codes() {
    let d = Daemon::start();
    let dir = recipe_dir(&d);
    let p = dir.to_str().unwrap();
    d.fake.state().fail.insert(
        "build",
        propel_core::PropelError::Reported(ErrorObject::new(ErrorCode::BootFailed, "Paper never got ready")),
    );
    let r = d.run(&["--json", "build", p]);
    assert_eq!(r.code, 9, "{}", r.err);
    assert_eq!(r.error().error.code, ErrorCode::BootFailed);
    assert_eq!(r.out, "");
    // A failed upload stops the build before it starts.
    std::fs::write(dir.join("plugins/a.jar"), b"PK-changed").unwrap();
    d.fake.state().fail.clear();
    d.fake.state().fail.insert(
        "put_blob",
        propel_core::PropelError::InvalidArgument("bad body".into()),
    );
    let r = d.run(&["--json", "build", p]);
    assert_eq!((r.code, r.error().error.code), (2, ErrorCode::InvalidArgument));
    assert_eq!(
        d.calls().iter().filter(|c| *c == "build").count(),
        1,
        "only the first: {:?}",
        d.calls()
    );
    // Recipe errors never reach the daemon.
    std::fs::write(dir.join("propel.toml"), "[server]\npaper = \"26.3\"\n").unwrap();
    let before = d.calls().len();
    assert_eq!(d.run(&["build", p]).code, 2);
    assert_eq!(d.calls().len(), before);
}

#[test]
fn a_build_stream_without_a_result_is_an_error() {
    let mut end = None;
    let o = crate::Out {
        json: false,
        quiet: false,
        verbose: 0,
    };
    let mut err = Vec::new();
    // A keepalive (no message) prints nothing and keeps reading.
    let keep =
        crate::build::on_event(r#"{"event":"progress","phase":"boot"}"#, o, &mut err, &mut end).unwrap();
    assert!(keep && err.is_empty() && end.is_none());
    assert_eq!(
        crate::build::on_event("{", o, &mut err, &mut end)
            .unwrap_err()
            .code(),
        ErrorCode::Internal
    );
}

// ---- transports and exit codes -------------------------------------------------------------

#[test]
fn every_error_code_crosses_the_wire_with_its_exit_code() {
    let d = Daemon::start();
    for code in ErrorCode::ALL {
        let mut o = ErrorObject::new(code, format!("a {code} error"));
        o.retryable = code.exit_code() == 10;
        d.fake
            .state()
            .fail
            .insert("spawn", propel_core::PropelError::Reported(o));
        let r = d.run(&["--json", "spawn", "lp-demo"]);
        assert_eq!(r.code, code.exit_code(), "{code}: {}", r.err);
        let e = r.error().error;
        assert_eq!(
            (e.code, e.message.as_str()),
            (code, format!("a {code} error").as_str())
        );
        let r = d.run(&["spawn", "lp-demo"]);
        assert_eq!(r.err, format!("error[{code}]: a {code} error\n"));
    }
    let codes: std::collections::BTreeSet<u8> = ErrorCode::ALL.iter().map(|c| c.exit_code()).collect();
    assert_eq!(codes, (1..=10).collect(), "every exit code but 0 is reachable");
}

#[test]
fn without_a_daemon_every_command_exits_3_with_the_fix() {
    let t = tempfile::tempdir().unwrap();
    let ctx = || Ok(crate::Ctx::for_tests(t.path()));
    for args in [
        &["ls"][..],
        &["spawn", "x"],
        &["reset", "x"],
        &["kill", "x"],
        &["exec", "x", "list"],
        &["logs", "x"],
        &["ping", "x"],
        &["snapshots", "ls"],
        &["snapshots", "inspect", "x"],
        &["snapshots", "rm", "x"],
        &["snapshots", "prune"],
        &["snapshots", "warm", "x"],
    ] {
        let r = run_ctx(ctx, args);
        assert_eq!(r.code, 3, "{args:?}: {}", r.err);
        assert!(
            r.err.contains("sudo systemctl start propel.socket"),
            "{args:?}: {}",
            r.err
        );
        assert_eq!(r.err.lines().count(), 1, "{}", r.err);
    }
    let r = run_ctx(ctx, &["--json", "--host", "http://127.0.0.1:1", "ls"]);
    assert_eq!(r.code, 3);
    assert_eq!(r.error().error.code, ErrorCode::DaemonUnreachable);
    assert!(r.error().error.message.contains("--http"), "{}", r.err);
}

#[test]
fn http_needs_the_token_and_unix_sockets_are_explicit_too() {
    let d = with_instances(1);
    let http = format!("http://{}", d.http);
    // The token comes from $PROPEL_HOME/api-token.
    let r = d.run(&["--host", &http, "--json", "ls"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.json(), json!([instance(1, None)]));
    // $PROPEL_API_TOKEN wins; a wrong one is refused.
    let wrong = || {
        let mut c = d.ctx();
        c.api_token = Some("0".repeat(64));
        Ok(c)
    };
    let r = run_ctx(wrong, &["--host", &http, "--json", "ls"]);
    assert_eq!((r.code, r.error().error.code), (3, ErrorCode::Unauthorized));
    let right = || {
        let mut c = d.ctx();
        c.propel_home = d.path().join("elsewhere");
        c.api_token = Some(d.token.clone());
        Ok(c)
    };
    assert_eq!(run_ctx(right, &["--host", &http, "ls"]).code, 0);
    // No token anywhere: refused too.
    let none = || {
        let mut c = d.ctx();
        c.propel_home = d.path().join("elsewhere");
        Ok(c)
    };
    let r = run_ctx(none, &["--host", &http, "--json", "ls"]);
    assert_eq!(r.code, 3, "{}", r.err);

    let sock = format!("unix:{}", d.path().join("run/propel.sock").display());
    let other = tempfile::tempdir().unwrap();
    let r = run_ctx(
        || Ok(crate::Ctx::for_tests(other.path())),
        &["--host", &sock, "--json", "ls"],
    );
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.json().as_array().unwrap().len(), 1);
}

#[test]
fn names_with_odd_characters_reach_the_daemon_as_one_segment() {
    let d = with_instances(1);
    for arg in ["a/b", "a b", "ä?#"] {
        let r = d.run(&["--json", "kill", arg]);
        assert_eq!(r.code, 5, "{arg}: {}", r.err);
        assert!(r.error().error.message.contains(arg), "{arg}: {}", r.err);
    }
}

#[test]
fn a_spawn_waits_as_long_as_its_restores_capacity_and_rebuild_may_take() {
    use crate::instances::{REBUILD_BUDGET, spawn_budget};
    use std::time::Duration;
    let mut r = CreateInstanceRequest::new("s");
    r.timeout_ms = 30_000;
    assert_eq!(spawn_budget(&r), Duration::from_secs(30));
    r.count = 4;
    r.wait_capacity_ms = 60_000;
    assert_eq!(spawn_budget(&r), Duration::from_secs(4 * 30 + 60));
    r.rebuild_stale = true;
    assert_eq!(spawn_budget(&r), Duration::from_secs(180) + REBUILD_BUDGET);
    r.timeout_ms = u64::MAX;
    assert_eq!(spawn_budget(&r), Duration::from_millis(u64::MAX) + REBUILD_BUDGET);
}
