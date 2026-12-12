//! The macOS Lima bridge (spec §5.5): the daemon runs in a Lima VM (`propel-vm`, under
//! `LIMA_HOME=~/.propel/lima`), and the client reaches it through Lima's forward of the API
//! socket to `~/.propel/lima/propel-vm/sock/propel.sock` — no SSH per command.
//!
//! Everything here is plain logic over the [`Limactl`] trait and the daemon's socket, so it runs
//! (and is tested) on any Unix; only [`crate::ctx::Ctx::from_env`] decides that a macOS build
//! uses it. What [`Bridge::ensure`] does before every command:
//!
//! 1. `GET /v1/health` on the forwarded socket;
//! 2. nothing answers: a stopped VM is started (`limactl start`, one status line on stderr), a
//!    running one is given time (and started again if it powers off meanwhile), then health
//!    again;
//! 3. the build-id handshake: a daemon of another build is upgraded in place when it holds no
//!    instance and no build (the embedded linux-aarch64 `propel` is copied in and the service
//!    restarted), and is otherwise `version_mismatch` (exit 3) — except for the commands that
//!    drain it (`ls`, `kill`: [`Policy::Lenient`]).
//!
//! Steps 2–3 (and `setup`, and the `vm` commands that change the VM) run under
//! [`Bridge::lock`], so concurrent commands start the VM or upgrade its daemon once.
//!
//! A daemon that can't start (systemd gave up on `propel.service`: a crash loop ends in
//! `start-limit-hit`) isn't waited out: from [`Timing::diagnose`] on, the wait asks systemd
//! ([`DIAGNOSE_SCRIPT`]) and stops at a failed unit with its last journal lines and the repair,
//! `propel vm upgrade --force` — which reinstalls without waiting for health first, starting a
//! stopped VM. The install script resets failed units before it restarts the service.
//!
//! The VM sleeps when unused: its daemon runs with `--idle-exit 30m --idle-poweroff` (a systemd
//! drop-in, [`IDLE_DROPIN`]), so after 30 minutes with no instance, build, disk tier or request
//! it shuts down cleanly and powers the VM off, and macOS gets all of its memory back. The next
//! command starts it again. What only reads instances (`ls`, `kill`, `ping`) never wakes a
//! sleeping VM ([`Bridge::ensure_awake`]): nothing can run in a stopped one.
//!
//! SSH (`limactl copy` / `limactl shell`) happens only in `setup`, an upgrade, `vm shell` and
//! `vm config --idle-timeout`.

use crate::client::{Client, Target};
use propel_core::daemon::listen::TOKEN_FILE;
use propel_core::digest::Sha256Hex;
use propel_core::duration::HumanDuration;
use propel_core::macos::VmShape;
use propel_core::{PropelError, Result};
use propel_proto::api::Health;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The Lima instance.
pub const VM: &str = "propel-vm";
/// The Lima template (spec §5.5); `@@CPUS@@`, `@@MEMORY_GIB@@` and `@@DISK_GIB@@` are filled by
/// [`render`].
pub const TEMPLATE: &str = include_str!("../../../lima/propel-vm.yaml.tmpl");
/// Where the daemon binary goes inside the VM (the systemd unit runs it).
pub const GUEST_BIN: &str = "/usr/local/bin/propel";
/// The upload's staging path inside the VM.
pub const GUEST_STAGING: &str = "/tmp/propel.new";
/// The daemon's API token inside the VM.
pub const GUEST_TOKEN: &str = "/var/lib/propel/api-token";
/// The extracted payload, under `~/.propel` (spec §2.1).
pub const PAYLOAD_FILE: &str = "bin/propel-linux-aarch64";
/// The rendered template, under `LIMA_HOME`.
pub const RENDERED: &str = "propel-vm.yaml";
/// The client-side lock that serialises starting the VM, upgrading its daemon and `setup`
/// between concurrent `propel` commands, under `LIMA_HOME` (Lima skips dot files).
pub const BRIDGE_LOCK: &str = ".propel-bridge.lock";
/// The systemd drop-in inside the VM that sets the daemon's idle timeout ([`idle_dropin`]).
pub const IDLE_DROPIN: &str = "/etc/systemd/system/propel.service.d/lima-idle.conf";
/// How long the VM stays up unused by default: warm across a coding break, yet all of the Mac's
/// memory back soon after walking away.
pub const DEFAULT_IDLE_TIMEOUT: HumanDuration = HumanDuration::from_secs(30 * 60);
/// The shortest idle timeout `propel vm config` accepts: below it the VM would power off
/// between two commands.
pub const MIN_IDLE_TIMEOUT: HumanDuration = HumanDuration::from_secs(60);

/// How long the VM's daemon waits, unused, before it shuts down and powers the VM off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleTimeout {
    /// Never: the VM runs until `propel vm stop`.
    Off,
    After(HumanDuration),
}

impl Default for IdleTimeout {
    fn default() -> Self {
        IdleTimeout::After(DEFAULT_IDLE_TIMEOUT)
    }
}

impl std::fmt::Display for IdleTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IdleTimeout::Off => f.write_str("off"),
            IdleTimeout::After(d) => d.fmt(f),
        }
    }
}

impl std::str::FromStr for IdleTimeout {
    type Err = String;

    /// `off` (or `0`), else a duration of at least [`MIN_IDLE_TIMEOUT`] (`15m`, `2h`).
    fn from_str(s: &str) -> std::result::Result<Self, String> {
        if s.eq_ignore_ascii_case("off") || s == "0" {
            return Ok(IdleTimeout::Off);
        }
        let d: HumanDuration = s.parse().map_err(|e| format!("{e} (or `off`)"))?;
        if d.as_millis() == 0 {
            return Ok(IdleTimeout::Off);
        }
        if d < MIN_IDLE_TIMEOUT {
            return Err(format!(
                "{s:?}: at least {MIN_IDLE_TIMEOUT} (or `off`), so the VM stays up between commands"
            ));
        }
        Ok(IdleTimeout::After(d))
    }
}

/// The [`IDLE_DROPIN`] for `t`: it overrides the unit's `ExecStart` to add `--idle-exit T
/// --idle-poweroff`, or (`off`) records that there is no timeout, so an upgrade, which writes
/// the default only where no drop-in exists, keeps it. No `'` or backtick: it travels in
/// single quotes.
pub fn idle_dropin(t: IdleTimeout) -> String {
    let head = "# Installed by propel on macOS; change it with: propel vm config --idle-timeout DUR|off\n";
    match t {
        IdleTimeout::Off => format!("{head}# Idle timeout off: propel-vm runs until propel vm stop.\n"),
        IdleTimeout::After(d) => format!(
            "{head}# After {d} with no instance, build, disk tier or request, the daemon shuts down\n\
             # cleanly and powers propel-vm off; the next propel command starts it again.\n\
             [Service]\nExecStart=\nExecStart={GUEST_BIN} serve --idle-exit {d} --idle-poweroff\n"
        ),
    }
}

/// Shell (as root) that writes [`idle_dropin`] in place, atomically.
fn write_idle(t: IdleTimeout) -> String {
    let lines: Vec<String> = idle_dropin(t).lines().map(|l| format!("'{l}'")).collect();
    format!(
        "mkdir -p {dir}; printf '%s\\n' {lines} > {IDLE_DROPIN}.new; mv {IDLE_DROPIN}.new {IDLE_DROPIN}",
        dir = IDLE_DROPIN.rsplit_once('/').map_or("/", |(d, _)| d),
        lines = lines.join(" ")
    )
}

/// Shell (as root) that makes the daemon start at boot when there is a timeout (so a VM booted
/// by anything sleeps again when unused) or only on demand when there is none. The unit must
/// exist: `propel setup` writes it.
fn boot_idle(t: IdleTimeout) -> &'static str {
    match t {
        IdleTimeout::Off => "systemctl disable --quiet propel.service",
        IdleTimeout::After(_) => "systemctl enable --quiet propel.service",
    }
}

/// What `propel vm config --idle-timeout` runs inside the VM, as root: the drop-in, then the
/// daemon restarted on it.
pub fn idle_script(t: IdleTimeout) -> String {
    format!(
        "set -e; {}; systemctl daemon-reload; {}; systemctl restart propel.service",
        write_idle(t),
        boot_idle(t)
    )
}

/// What runs inside the VM, as root, after the upload (`lima/install.sh`, which `cargo xtask
/// lima-dev` runs too): install the binary (and the `ppl` alias), write the default idle drop-in
/// ([`idle_dropin`]) unless one exists, so a setting survives upgrades, let the binary install
/// its runtime and systemd units (idempotent: seconds once installed), enable the daemon at boot
/// if it wrote the default drop-in (only now: on a fresh VM the unit exists only after `setup`),
/// and restart the daemon on the new binary. Its drop-in is [`write_idle`] and its enable
/// [`boot_idle`] of the default, as a test checks.
pub const INSTALL_SCRIPT: &str = include_str!("../../../lima/install.sh");

mod embedded {
    include!(concat!(env!("OUT_DIR"), "/linux_payload.rs"));
}

/// The `aarch64-unknown-linux-musl` `propel` this client installs into the VM.
#[derive(Debug, Clone, Copy)]
pub struct Payload {
    pub bytes: &'static [u8],
    /// Its sha256, computed at build time; `None` for the zero-byte stub.
    pub sha256: Option<&'static str>,
}

impl Payload {
    /// The one `build.rs` embedded (`PROPEL_LINUX_AARCH64`), or the stub.
    pub fn embedded() -> Payload {
        Payload {
            bytes: embedded::LINUX_AARCH64,
            sha256: embedded::LINUX_AARCH64_SHA256,
        }
    }

    pub fn present(&self) -> bool {
        !self.bytes.is_empty()
    }

    /// `env_unsupported` for a dev build without the payload: it has nothing to install.
    pub fn require(&self) -> Result<&'static [u8]> {
        if self.present() {
            Ok(self.bytes)
        } else {
            Err(PropelError::EnvUnsupported {
                message: "this propel is a dev build without the linux-aarch64 daemon the Lima VM runs"
                    .into(),
                remedy: Some("cargo xtask dist --target aarch64-apple-darwin".into()),
            })
        }
    }
}

/// The template with the VM's shape filled in.
pub fn render(s: VmShape) -> String {
    TEMPLATE
        .replace("@@CPUS@@", &s.cpus.to_string())
        .replace("@@MEMORY_GIB@@", &s.memory_gib.to_string())
        .replace("@@DISK_GIB@@", &s.disk_gib.to_string())
        .replace("@@NESTED@@", if s.nested { "true" } else { "false" })
}

/// Runs `limactl` (with `LIMA_HOME` set to Propel's).
pub trait Limactl: Send + Sync {
    /// `limactl ARGS` with its output captured: stdout on success, else an error carrying the
    /// tail of its stderr.
    fn run(&self, args: &[&str]) -> Result<String>;
    /// [`Limactl::run`], killed after `limit` (an SSH session into a stalled guest never ends).
    fn run_within(&self, args: &[&str], limit: Duration) -> Result<String> {
        let _ = limit;
        self.run(args)
    }
    /// `limactl ARGS` on this terminal (`vm shell`): its exit status.
    fn attach(&self, args: &[&str]) -> Result<i32>;
}

/// The real `limactl`.
#[derive(Debug, Clone)]
pub struct RealLimactl {
    /// `limactl`, found on `PATH`, unless a test names a stub.
    pub program: PathBuf,
    pub lima_home: PathBuf,
}

impl RealLimactl {
    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(&self.program);
        c.args(args).env("LIMA_HOME", &self.lima_home);
        c
    }

    fn spawn_error(&self, e: &std::io::Error) -> PropelError {
        if e.kind() == std::io::ErrorKind::NotFound {
            PropelError::EnvUnsupported {
                message: format!("{} is not installed (or not on PATH)", self.program.display()),
                remedy: Some("brew install lima".into()),
            }
        } else {
            PropelError::Internal(format!("running {}: {e}", self.program.display()))
        }
    }
}

/// The last few lines of a command's stderr, joined.
pub fn stderr_tail(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let tail = &lines[lines.len().saturating_sub(4)..];
    if tail.is_empty() {
        "no output".to_owned()
    } else {
        tail.join(" / ")
    }
}

/// A finished `limactl ARGS`: its stdout on success, else an error with its stderr's tail.
fn finished(args: &[&str], out: std::process::Output) -> Result<String> {
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(PropelError::Internal(format!(
            "`limactl {}` failed ({}): {}",
            args.join(" "),
            out.status,
            stderr_tail(&out.stderr)
        )))
    }
}

impl Limactl for RealLimactl {
    fn run(&self, args: &[&str]) -> Result<String> {
        let out = self
            .command(args)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| self.spawn_error(&e))?;
        finished(args, out)
    }

    fn run_within(&self, args: &[&str], limit: Duration) -> Result<String> {
        let mut child = self
            .command(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| self.spawn_error(&e))?;
        // Drained meanwhile, so a chatty child never blocks on a full pipe.
        fn drain(r: Option<impl std::io::Read + Send + 'static>) -> std::thread::JoinHandle<Vec<u8>> {
            std::thread::spawn(move || {
                let mut v = Vec::new();
                if let Some(mut r) = r {
                    let _ = r.read_to_end(&mut v);
                }
                v
            })
        }
        let (stdout, stderr) = (drain(child.stdout.take()), drain(child.stderr.take()));
        let deadline = Instant::now() + limit;
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break st,
                Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
                r => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(PropelError::Internal(match r {
                        Err(e) => format!("waiting for `limactl {}`: {e}", args.join(" ")),
                        _ => format!(
                            "`limactl {}` gave no answer within {} s",
                            args.join(" "),
                            limit.as_secs_f32()
                        ),
                    }));
                }
            }
        };
        let out = std::process::Output {
            status,
            stdout: stdout.join().unwrap_or_default(),
            stderr: stderr.join().unwrap_or_default(),
        };
        finished(args, out)
    }

    fn attach(&self, args: &[&str]) -> Result<i32> {
        let st = self.command(args).status().map_err(|e| self.spawn_error(&e))?;
        Ok(st.code().unwrap_or(1))
    }
}

/// One instance of `limactl list --json` (one JSON object per line).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LimaInstance {
    pub name: String,
    /// `Running`, `Stopped`, `Broken`, …
    pub status: String,
    #[serde(default)]
    pub dir: Option<PathBuf>,
    #[serde(default)]
    pub vm_type: Option<String>,
    #[serde(default)]
    pub arch: Option<String>,
    #[serde(default)]
    pub cpus: Option<u32>,
    /// Bytes.
    #[serde(default)]
    pub memory: Option<u64>,
    /// Bytes.
    #[serde(default)]
    pub disk: Option<u64>,
}

impl LimaInstance {
    pub fn running(&self) -> bool {
        self.status == "Running"
    }

    /// Stopped (by its idle timeout, `propel vm stop` or a reboot of the Mac): nothing runs in
    /// it, so nothing can be listed or killed there.
    pub fn asleep(&self) -> bool {
        self.status == "Stopped"
    }
}

/// `name` in `limactl list --json` output, if listed. (`limactl list --json NAME` fails for an
/// unknown name, so the bridge lists everything and picks.)
pub fn parse_list(text: &str, name: &str) -> Result<Option<LimaInstance>> {
    for l in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let i: LimaInstance = serde_json::from_str(l)
            .map_err(|e| PropelError::Internal(format!("`limactl list --json`: {e}: {l:.120}")))?;
        if i.name == name {
            return Ok(Some(i));
        }
    }
    Ok(None)
}

/// Whether a daemon of another build may be replaced under a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Policy {
    /// Upgrade an idle daemon; refuse a busy one (`version_mismatch`).
    Strict,
    /// Upgrade an idle daemon; talk to a busy one anyway (with a warning), so its instances can
    /// be listed and killed.
    Lenient,
}

/// How long the bridge waits for things.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// Between health polls.
    pub poll: Duration,
    /// One health request.
    pub probe: Duration,
    /// For the daemon to answer once the VM runs (boot, socket forward, socket activation).
    pub ready: Duration,
    /// How long health may go unanswered before systemd is asked whether the daemon failed
    /// ([`Bridge::failed_daemon`], one SSH session), and how often again after that: a daemon
    /// systemd gave up on never answers, so the wait ends then instead of after `ready`.
    pub diagnose: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            poll: Duration::from_millis(250),
            probe: Duration::from_secs(5),
            ready: Duration::from_secs(120),
            diagnose: Duration::from_secs(5),
        }
    }
}

/// What [`Bridge::failed_daemon`] runs inside the VM, as root: the daemon's units' states, then
/// the last lines of its log, behind [`JOURNAL_MARK`]. Read-only.
pub const DIAGNOSE_SCRIPT: &str = "systemctl show -p Id -p ActiveState -p Result propel.service propel.socket; \
     echo '--- journal'; journalctl -q -u propel.service -n 10 --no-pager -o cat";
/// How long [`DIAGNOSE_SCRIPT`]'s SSH session may take: a stalled guest never answers it.
pub const DIAGNOSE_LIMIT: Duration = Duration::from_secs(15);
/// The line between [`DIAGNOSE_SCRIPT`]'s unit states and its log lines.
pub const JOURNAL_MARK: &str = "--- journal";

/// A systemd unit as `systemctl show -p Id -p ActiveState -p Result` prints it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnitState {
    pub id: String,
    /// `active`, `activating`, `failed`, …
    pub active: String,
    /// `success`, `exit-code`, `start-limit-hit`, `service-start-limit-hit`, …
    pub result: String,
}

/// [`DIAGNOSE_SCRIPT`]'s output: the units (blank-line separated `KEY=value` blocks), and the
/// log lines after [`JOURNAL_MARK`].
pub fn parse_diagnosis(text: &str) -> (Vec<UnitState>, Vec<String>) {
    let (units, journal) = text.split_once(JOURNAL_MARK).unwrap_or((text, ""));
    let mut v: Vec<UnitState> = Vec::new();
    let mut cur = UnitState::default();
    for l in units.lines().map(str::trim).chain([""]) {
        match l.split_once('=') {
            Some(("Id", x)) => cur.id = x.to_owned(),
            Some(("ActiveState", x)) => cur.active = x.to_owned(),
            Some(("Result", x)) => cur.result = x.to_owned(),
            _ if l.is_empty() && cur != UnitState::default() => v.push(std::mem::take(&mut cur)),
            _ => {}
        }
    }
    let journal = journal
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .map(str::to_owned)
        .collect();
    (v, journal)
}

/// Why the daemon will not answer, if systemd says so: every failed unit with its result, and
/// the log's last lines. `None` while nothing failed (it may be starting up, or restarting), or
/// while `propel.socket` still listens: the next connection starts the service again, and a
/// service systemd gave up on fails the socket then.
pub fn failure_message(units: &[UnitState], journal: &[String]) -> Option<String> {
    if units
        .iter()
        .any(|u| u.id == "propel.socket" && u.active == "active")
    {
        return None;
    }
    let failed: Vec<String> = units
        .iter()
        .filter(|u| u.active == "failed")
        .map(|u| format!("{} failed ({})", u.id, u.result))
        .collect();
    if failed.is_empty() {
        return None;
    }
    let mut m = format!("{} in {VM}", failed.join(", "));
    if journal.is_empty() {
        m.push_str("; it logged nothing");
    } else {
        m.push_str("; its last log lines:");
        for l in journal {
            m.push_str("\n    ");
            m.push_str(l);
        }
    }
    Some(m)
}

/// The bridge: where the VM lives and how to reach it.
#[derive(Clone)]
pub struct Bridge {
    /// `~/.propel`.
    pub home: PathBuf,
    /// `~/.propel/lima`.
    pub lima_home: PathBuf,
    /// The forwarded API socket.
    pub socket: PathBuf,
    pub limactl: Arc<dyn Limactl>,
    pub payload: Payload,
    /// This client's build id (what the daemon must report).
    pub build_id: String,
    pub timing: Timing,
}

impl std::fmt::Debug for Bridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Bridge")
            .field("lima_home", &self.lima_home)
            .field("socket", &self.socket)
            .field("payload", &self.payload.sha256)
            .field("build_id", &self.build_id)
            .finish_non_exhaustive()
    }
}

/// The progress line of an upgrade from build `from` (`None`: a daemon that doesn't answer) to
/// `to`: a spinner phase on a terminal (`⠋ Upgrading the propel daemon in propel-vm (build A →
/// B) 14.2s`) while `propel --quiet setup` rebuilds the runtime and the daemon restarts.
pub fn upgrading(from: Option<&str>, to: &str) -> String {
    match from {
        Some(from) => format!("Upgrading the propel daemon in {VM} (build {from} → {to})…"),
        None => format!("Reinstalling the propel daemon in {VM} (build {to})…"),
    }
}

/// The daemon's side of `vm status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DaemonInfo {
    pub version: String,
    pub build_id: String,
    /// Its build is this client's.
    pub current: bool,
    pub instances: u32,
    pub prepares_in_flight: u32,
}

/// `propel vm status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VmStatus {
    pub name: &'static str,
    /// `absent` (not set up), else Lima's status in lower case (`running`, `stopped`, …).
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpus: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_gib: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disk_gib: Option<u64>,
    pub lima_home: PathBuf,
    pub socket: PathBuf,
    /// The daemon, when the VM runs and it answered.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub daemon: Option<DaemonInfo>,
    /// Why a running VM's daemon didn't answer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub daemon_error: Option<String>,
}

/// `propel setup` on macOS.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SetupReport {
    pub schema: &'static str,
    pub platform: &'static str,
    /// `propel-vm` was created by this run.
    pub created: bool,
    /// It was started by this run.
    pub started: bool,
    /// This build's daemon was installed into it by this run (`false`: it already ran it).
    pub installed: bool,
    pub build_id: String,
    /// The mirrored API token for `http://127.0.0.1:7171`.
    pub token: PathBuf,
    pub vm: VmStatus,
    pub elapsed_ms: u64,
}

fn gib(bytes: Option<u64>) -> Option<u64> {
    bytes.map(|b| b >> 30)
}

impl Bridge {
    /// The bridge under `home` (`~/.propel`), with the real `limactl` and payload.
    pub fn real(home: &Path, build_id: &str) -> Bridge {
        let lima_home = home.join("lima");
        Bridge::new(
            home,
            Arc::new(RealLimactl {
                program: PathBuf::from("limactl"),
                lima_home: lima_home.clone(),
            }),
            Payload::embedded(),
            build_id,
        )
    }

    pub fn new(home: &Path, limactl: Arc<dyn Limactl>, payload: Payload, build_id: &str) -> Bridge {
        let lima_home = home.join("lima");
        Bridge {
            socket: lima_home.join(VM).join("sock").join("propel.sock"),
            home: home.to_path_buf(),
            lima_home,
            limactl,
            payload,
            build_id: build_id.to_owned(),
            timing: Timing::default(),
        }
    }

    /// The client every command uses: the forwarded socket, marked as bridged (no `direct`
    /// addresses: they are inside the VM).
    pub fn client(&self) -> Client {
        Client::with(Target::Unix(self.socket.clone()), None).bridged()
    }

    /// `propel-vm` as Lima lists it, if it exists.
    pub fn instance(&self) -> Result<Option<LimaInstance>> {
        parse_list(&self.limactl.run(&["list", "--json"])?, VM)
    }

    /// One `GET /v1/health`.
    pub fn health(&self) -> Result<Health> {
        self.client().with_timeout(self.timing.probe).get("/v1/health")
    }

    /// Health, polled until it answers or `ready` runs out.
    pub fn wait_healthy(&self) -> Result<Health> {
        self.wait(None)
    }

    /// [`Bridge::wait_healthy`]; with `restart`, a VM that stops meanwhile (it was powering off
    /// when the command came) is started again, once. Every [`Timing::diagnose`] without an
    /// answer, systemd is asked whether the daemon failed: if it did (a crash loop that hit
    /// `start-limit-hit`), the wait ends at once with its last log lines.
    fn wait(&self, mut restart: Option<&mut dyn FnMut(&str)>) -> Result<Health> {
        let t = Instant::now();
        let mut diagnose_at = self.timing.diagnose;
        let unreachable = |message: String| PropelError::DaemonUnreachable {
            host: format!("unix:{}", self.socket.display()),
            message,
        };
        loop {
            let e = match self.health() {
                Ok(h) => return Ok(h),
                Err(e) => e,
            };
            if restart.is_some() && self.instance()?.as_ref().is_some_and(LimaInstance::asleep) {
                if let Some(say) = restart.take() {
                    say(&format!("Starting {VM} (Lima, ~10–20 s)…"));
                }
                self.start_vm()?;
                continue;
            }
            if t.elapsed() >= diagnose_at {
                if let Some(why) = self.failed_daemon() {
                    return Err(unreachable(format!(
                        "{why}\n  repair it with `propel vm upgrade --force` (reinstalls and restarts the daemon), or look inside with `propel vm shell`"
                    )));
                }
                diagnose_at = t.elapsed() + self.timing.diagnose;
            }
            if t.elapsed() >= self.timing.ready {
                return Err(unreachable(format!(
                    "no answer from the daemon in {VM} within {} s ({e}); look inside with `propel vm shell` (`sudo systemctl status propel.socket propel.service`)",
                    self.timing.ready.as_secs()
                )));
            }
            std::thread::sleep(self.timing.poll);
        }
    }

    /// Asks systemd in the VM ([`DIAGNOSE_SCRIPT`], one SSH session) whether the daemon failed:
    /// [`failure_message`]. `None` when nothing failed, or the VM can't be asked.
    pub fn failed_daemon(&self) -> Option<String> {
        let out = self
            .limactl
            .run_within(
                &["shell", "--workdir", "/", VM, "sudo", "sh", "-c", DIAGNOSE_SCRIPT],
                DIAGNOSE_LIMIT,
            )
            .ok()?;
        let (units, journal) = parse_diagnosis(&out);
        failure_message(&units, &journal)
    }

    fn not_set_up(&self) -> PropelError {
        PropelError::DaemonUnreachable {
            host: format!("unix:{}", self.socket.display()),
            message: format!("{VM} doesn't exist yet: run `propel setup` (one-time, a few minutes)"),
        }
    }

    pub fn start_vm(&self) -> Result<()> {
        self.limactl.run(&["start", "--tty=false", VM]).map(drop)
    }

    /// Whether `h` is this build's daemon.
    fn current(&self, h: &Health) -> bool {
        h.build_id == self.build_id && h.api == propel_proto::API_VERSION
    }

    /// Holds [`BRIDGE_LOCK`] (waited for): one command at a time starts the VM or replaces its
    /// daemon, and the others then see the result instead of starting or uploading again.
    pub fn lock(&self) -> Result<std::fs::File> {
        Ok(
            propel_core::fsx::lock_file(&self.lima_home.join(BRIDGE_LOCK), true)?
                .expect("a blocking lock is always taken"),
        )
    }

    /// The daemon, reachable and of this build: what every daemon command goes through. A
    /// current daemon costs one request; anything else is settled under [`Bridge::lock`].
    pub fn ensure(&self, policy: Policy, say: &mut dyn FnMut(&str)) -> Result<Health> {
        if let Ok(h) = self.health()
            && self.current(&h)
        {
            return Ok(h);
        }
        self.settle(policy, say)
    }

    /// [`Bridge::ensure`], except that a sleeping VM ([`LimaInstance::asleep`]) is left asleep:
    /// `None` then, found with one `limactl list` (no SSH, nothing started). For what only reads
    /// or ends instances: none can run in a stopped VM.
    pub fn ensure_awake(&self, policy: Policy, say: &mut dyn FnMut(&str)) -> Result<Option<Health>> {
        match self.health() {
            Ok(h) if self.current(&h) => return Ok(Some(h)),
            Ok(_) => {}
            Err(_) if self.instance()?.as_ref().is_some_and(LimaInstance::asleep) => return Ok(None),
            Err(_) => {}
        }
        self.settle(policy, say).map(Some)
    }

    /// The daemon reached and handshaken, under [`Bridge::lock`].
    fn settle(&self, policy: Policy, say: &mut dyn FnMut(&str)) -> Result<Health> {
        let _lock = self.lock()?;
        let h = self.reach(say)?;
        self.handshake(h, policy, say)
    }

    /// The daemon's health, starting the VM when nothing answers (no handshake).
    pub fn reach(&self, say: &mut dyn FnMut(&str)) -> Result<Health> {
        match self.health() {
            Ok(h) => Ok(h),
            Err(_) => self.recover(say),
        }
    }

    /// Nothing answered on the socket: start a stopped VM, or wait for a running one.
    fn recover(&self, say: &mut dyn FnMut(&str)) -> Result<Health> {
        match self.instance()? {
            None => Err(self.not_set_up()),
            Some(i) if !i.running() => {
                say(&format!("Starting {VM} (Lima, ~10–20 s)…"));
                self.start_vm()?;
                self.wait_healthy()
            }
            Some(_) => {
                say(&format!("Waiting for the propel daemon in {VM}…"));
                self.wait(Some(say))
            }
        }
    }

    fn mismatch(&self, h: &Health, remedy: String) -> PropelError {
        PropelError::VersionMismatch {
            client: self.build_id.clone(),
            daemon: h.build_id.clone(),
            remedy: Some(remedy),
        }
    }

    /// The build-id handshake (spec §5.5 step 3).
    fn handshake(&self, h: Health, policy: Policy, say: &mut dyn FnMut(&str)) -> Result<Health> {
        if self.current(&h) {
            return Ok(h);
        }
        let busy = propel_core::daemon::busy_with(
            h.instances as usize,
            h.prepares_in_flight as usize,
            h.background_jobs(),
        );
        if !busy && self.payload.present() {
            say(&upgrading(Some(&h.build_id), &self.build_id));
            return self.upgrade(say);
        }
        if policy == Policy::Lenient && h.api == propel_proto::API_VERSION {
            say(&format!(
                "warning: the daemon in {VM} is build {} (this propel is {}); it is upgraded once it is idle",
                h.build_id, self.build_id
            ));
            return Ok(h);
        }
        Err(self.mismatch(
            &h,
            if busy {
                format!(
                    "it is busy ({} instance(s), {} build(s), {} background job(s)): let them finish or `propel kill --all`, or `propel vm upgrade --force` (kills them)",
                    h.instances,
                    h.prepares_in_flight,
                    h.background_jobs()
                )
            } else {
                "this dev build can't upgrade it: `cargo xtask dist --target aarch64-apple-darwin` (or `cargo xtask lima-dev` for the daemon)".into()
            },
        ))
    }

    /// Writes the payload to `~/.propel/bin/propel-linux-aarch64` (unless it is already there).
    pub fn extract(&self) -> Result<PathBuf> {
        let bytes = self.payload.require()?;
        let p = self.home.join(PAYLOAD_FILE);
        let current = std::fs::read(&p).is_ok_and(|b| Sha256Hex::of(&b) == Sha256Hex::of(bytes));
        if !current {
            propel_core::fsx::write_atomic(&p, bytes, 0o755)?;
        }
        Ok(p)
    }

    /// Copies the payload in and runs [`INSTALL_SCRIPT`]: two SSH sessions.
    fn install(&self) -> Result<()> {
        let bin = self.extract()?;
        // `limactl copy` reads an argument with a `:` as `INSTANCE:PATH`.
        let bin = bin.to_str().filter(|b| !b.contains(':')).ok_or_else(|| {
            PropelError::InvalidArgument(format!(
                "{}: limactl copy needs a UTF-8 path without ':' (set PROPEL_HOME elsewhere)",
                bin.display()
            ))
        })?;
        self.limactl
            .run(&["copy", bin, &format!("{VM}:{GUEST_STAGING}")])?;
        self.limactl
            .run(&["shell", "--workdir", "/", VM, "sudo", "sh", "-c", INSTALL_SCRIPT])?;
        Ok(())
    }

    /// Copies the daemon's API token to `~/.propel/api-token` (0600), for
    /// `http://127.0.0.1:7171` clients (spec §5.2).
    pub fn mirror_token(&self) -> Result<PathBuf> {
        let t = self
            .limactl
            .run(&["shell", "--workdir", "/", VM, "sudo", "cat", GUEST_TOKEN])?;
        let t = t.trim();
        if t.is_empty() {
            return Err(PropelError::Internal(format!("{VM}:{GUEST_TOKEN} is empty")));
        }
        let p = self.home.join(TOKEN_FILE);
        propel_core::fsx::write_atomic(&p, format!("{t}\n").as_bytes(), 0o600)?;
        Ok(p)
    }

    /// The daemon now runs this build, or the payload is of another build.
    fn verify(&self, h: Health) -> Result<Health> {
        if h.build_id == self.build_id {
            Ok(h)
        } else {
            Err(self.mismatch(
                &h,
                "the embedded linux-aarch64 propel is of another build; rebuild with `cargo xtask dist --target aarch64-apple-darwin`".into(),
            ))
        }
    }

    /// Installs this build's daemon and waits for it (spec §5.5 step 3): the daemon's restart
    /// ends whatever it was running.
    pub fn upgrade(&self, say: &mut dyn FnMut(&str)) -> Result<Health> {
        self.install()?;
        let h = self.verify(self.wait_healthy()?)?;
        self.mirror_token()?;
        say(&format!("✓ The daemon in {VM} runs build {}", h.build_id));
        Ok(h)
    }

    /// What `vm status` shows: no side effects (no start, no SSH).
    pub fn status(&self) -> Result<VmStatus> {
        let i = self.instance()?;
        let mut s = VmStatus {
            name: VM,
            status: i
                .as_ref()
                .map_or_else(|| "absent".to_owned(), |i| i.status.to_ascii_lowercase()),
            cpus: i.as_ref().and_then(|i| i.cpus),
            memory_gib: gib(i.as_ref().and_then(|i| i.memory)),
            disk_gib: gib(i.as_ref().and_then(|i| i.disk)),
            lima_home: self.lima_home.clone(),
            socket: self.socket.clone(),
            daemon: None,
            daemon_error: None,
        };
        if i.as_ref().is_some_and(LimaInstance::running) {
            match self.health() {
                Ok(h) => {
                    s.daemon = Some(DaemonInfo {
                        current: h.build_id == self.build_id,
                        version: h.version,
                        build_id: h.build_id,
                        instances: h.instances,
                        prepares_in_flight: h.prepares_in_flight,
                    });
                }
                Err(e) => s.daemon_error = Some(e.to_string()),
            }
        }
        Ok(s)
    }

    /// Sets the VM's idle timeout ([`idle_script`]: one SSH session) and restarts its daemon
    /// on it. The VM must run.
    pub fn set_idle_timeout(&self, t: IdleTimeout) -> Result<()> {
        self.limactl
            .run(&["shell", "--workdir", "/", VM, "sudo", "sh", "-c", &idle_script(t)])
            .map(drop)
    }

    /// `propel setup` on macOS (spec §5.5 step 1): create and start `propel-vm`, install this
    /// build's daemon in it (with the default idle timeout), wait for the forwarded socket,
    /// mirror the token. A second run with everything in place changes nothing (one `limactl
    /// list`, one health request).
    pub fn setup(&self, shape: VmShape, force: bool, say: &mut dyn FnMut(&str)) -> Result<SetupReport> {
        let t0 = Instant::now();
        self.payload.require()?;
        let _lock = self.lock()?;
        let (mut created, mut started) = (false, false);
        let inst = match self.instance()? {
            Some(i) => i,
            None => {
                say(&format!(
                    "Creating {VM} ({} CPUs, {} GiB memory, {} GiB disk; Ubuntu 24.04, downloaded once)…",
                    shape.cpus, shape.memory_gib, shape.disk_gib
                ));
                let yaml = self.lima_home.join(RENDERED);
                propel_core::fsx::write_atomic(&yaml, render(shape).as_bytes(), 0o644)?;
                let y = yaml.to_str().ok_or_else(|| {
                    PropelError::InvalidArgument(format!("{}: not a UTF-8 path", yaml.display()))
                })?;
                self.limactl.run(&["create", "--tty=false", "--name", VM, y])?;
                created = true;
                self.instance()?.ok_or_else(|| {
                    PropelError::Internal(format!("`limactl create` succeeded but {VM} isn't listed"))
                })?
            }
        };
        if !inst.running() {
            say(&format!("Starting {VM}…"));
            self.start_vm()?;
            started = true;
        }
        let token = self.home.join(TOKEN_FILE);
        // A mirrored token means a daemon was installed: one the VM just started gets time to
        // answer (its socket forward comes up after `limactl start` returns).
        let current = !force
            && token.is_file()
            && if started {
                self.wait_healthy()
            } else {
                self.health()
            }
            .is_ok_and(|h| self.current(&h));
        if !current {
            say(&format!(
                "Installing propel {} and its runtime in {VM} (the first time downloads ~300 MiB)…",
                self.build_id
            ));
            self.install()?;
            let h = match self.wait_healthy() {
                Ok(h) => h,
                // The first boot's provision adds the Lima user to `propel` after Lima's SSH
                // forward of the socket may already have connected: a restart picks it up.
                Err(_) => {
                    say(&format!(
                        "Restarting {VM} so the socket forward joins the propel group…"
                    ));
                    self.limactl.run(&["stop", VM])?;
                    self.start_vm()?;
                    self.wait_healthy()?
                }
            };
            self.verify(h)?;
            self.mirror_token()?;
        }
        Ok(SetupReport {
            schema: "propel.setup/v1",
            platform: "macos",
            created,
            started,
            installed: !current,
            build_id: self.build_id.clone(),
            token,
            vm: self.status()?,
            elapsed_ms: u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX),
        })
    }
}

#[cfg(test)]
mod tests;
