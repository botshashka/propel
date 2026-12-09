//! What the host and `propel-guest-init` agree on before any socket exists: the fixed guest
//! identity (spec §4.3), the kernel command line (§4.1) and the server image's
//! `.propel/launch.json` (§4.2 step 2).
//!
//! A snapshot bakes the guest's IP and MAC into RAM, so every clone has the same identity and
//! isolation comes from one network namespace per running VM. These constants are therefore part
//! of the snapshot format: changing one invalidates every snapshot.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::net::Ipv4Addr;

/// `eth0` inside every guest.
pub const GUEST_IP: Ipv4Addr = Ipv4Addr::new(172, 16, 0, 2);
/// The TAP end inside the slot netns; the guest's default gateway.
pub const GUEST_GATEWAY: Ipv4Addr = Ipv4Addr::new(172, 16, 0, 1);
/// `172.16.0.0/30`: just the guest and its TAP.
pub const GUEST_PREFIX_LEN: u8 = 30;
/// Locally administered unicast MAC (`06:` prefix), fixed for the same reason as the IP.
pub const GUEST_MAC: &str = "06:00:AC:10:00:02";
pub const GUEST_HOSTNAME: &str = "propel-guest";
/// Firecracker's vsock guest CID.
pub const GUEST_CID: u32 = 3;
/// The game port inside the guest.
pub const GAME_PORT: u16 = 25565;

/// The guest's root, server image and server working directory (§4.1).
pub const SERVER_LOWER_DIR: &str = "/srv/paper";
pub const SERVER_DIR: &str = "/srv/server";
/// Where init appends the JVM's stdout+stderr.
pub const PAPER_LOG: &str = "/run/paper.out";
/// Written by the STEP helper once the clock is stepped.
pub const READY_FILE: &str = "/run/propel-ready";
pub const RESOLV_CONF: &str = "/run/resolv.conf";
pub const JAVA: &str = "/opt/jdk/bin/java";
pub const JCMD: &str = "/opt/jdk/bin/jcmd";

// ---- kernel command line ------------------------------------------------------------------

/// The cmdline of every boot of every snapshot (spec §4.1). `init_on_free=1` is
/// non-negotiable: without it pre-snapshot prep frees nothing [H f8].
pub const KERNEL_CMDLINE: &str = "console=ttyS0 reboot=k panic=1 ro root=/dev/vda rootfstype=ext4 \
     init=/sbin/propel-guest-init quiet loglevel=3 init_on_free=1";
/// The cmdline token selecting the guest mode (Gate B's `propel_variant=` mechanism).
pub const MODE_TOKEN: &str = "propel.mode";

/// Which boot the guest is in. The wire enum lives in [`crate::control::GuestMode`].
pub use crate::control::GuestMode;

/// The full cmdline for `mode`: bake appends `propel.mode=bake`; a run boot is exactly
/// [`KERNEL_CMDLINE`].
pub fn kernel_cmdline(mode: GuestMode) -> String {
    match mode {
        GuestMode::Run => KERNEL_CMDLINE.to_owned(),
        GuestMode::Bake => format!("{KERNEL_CMDLINE} {MODE_TOKEN}=bake"),
    }
}

/// The guest mode named by a `/proc/cmdline`. The last `propel.mode=` wins, as with every kernel
/// parameter; an unknown value is an error, so a typo never silently boots the wrong mode.
pub fn parse_mode(cmdline: &str) -> Result<GuestMode, String> {
    let mut mode = GuestMode::Run;
    for tok in cmdline.split_ascii_whitespace() {
        if let Some(v) = tok.strip_prefix("propel.mode=") {
            mode = match v {
                "run" => GuestMode::Run,
                "bake" => GuestMode::Bake,
                other => return Err(format!("unknown {MODE_TOKEN}={other:?} (expected run or bake)")),
            };
        }
    }
    Ok(mode)
}

// ---- .propel/launch.json -------------------------------------------------------------------

pub const LAUNCH_SCHEMA: &str = "propel.launch/v1";
/// Relative to the server directory (part of the content-addressed server image).
pub const LAUNCH_PATH: &str = ".propel/launch.json";

/// Guest egress (§4.3). The host enforces it with the slot netns default route; the guest only
/// needs it for `/run/resolv.conf`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaunchEgress {
    #[default]
    None,
    Nat,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaunchJava {
    /// The complete JVM argument list (Propel's fixed flags first, then the recipe's).
    pub args: Vec<String>,
    /// Relative to the server dir.
    #[serde(default = "default_jar")]
    pub jar: String,
    /// Arguments after `-jar <jar>`.
    #[serde(default = "default_server_args")]
    pub server_args: Vec<String>,
}

fn default_jar() -> String {
    "paper.jar".into()
}

fn default_server_args() -> Vec<String> {
    vec!["--nogui".into()]
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaunchNetwork {
    #[serde(default)]
    pub egress: LaunchEgress,
    /// Nameservers when `egress = nat`; ignored (and must be empty) offline.
    #[serde(default)]
    pub dns: Vec<Ipv4Addr>,
}

impl LaunchNetwork {
    /// `/run/resolv.conf`: the proven offline config [A] (a dead local resolver that fails in
    /// one try) when egress is none, else the configured nameservers.
    pub fn resolv_conf(&self) -> String {
        match self.egress {
            LaunchEgress::None => "nameserver 127.0.0.1\noptions timeout:1 attempts:1\n".to_owned(),
            LaunchEgress::Nat => nameservers(&self.dns),
        }
    }

    /// The bake boot always has egress (§5.4: Paperclip downloads the vanilla jar), whatever
    /// the recipe's run egress: the recipe's nameservers, else [`BAKE_DNS`].
    pub fn resolv_conf_for(&self, mode: GuestMode) -> String {
        match mode {
            GuestMode::Run => self.resolv_conf(),
            GuestMode::Bake if self.dns.is_empty() => nameservers(&BAKE_DNS),
            GuestMode::Bake => nameservers(&self.dns),
        }
    }
}

/// Nameservers of a bake whose recipe is offline (and so names none).
pub const BAKE_DNS: [Ipv4Addr; 2] = [Ipv4Addr::new(1, 1, 1, 1), Ipv4Addr::new(8, 8, 8, 8)];

fn nameservers(dns: &[Ipv4Addr]) -> String {
    let mut s: String = dns.iter().map(|d| format!("nameserver {d}\n")).collect();
    s.push_str("options timeout:2 attempts:2\n");
    s
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaunchVm {
    /// `/run` tmpfs cap: the overlay upper layer and the Paper log live here.
    pub run_mib: u32,
    pub tmp_mib: u32,
}

impl Default for LaunchVm {
    fn default() -> Self {
        Self {
            run_mib: 768,
            tmp_mib: 256,
        }
    }
}

/// Everything the guest needs to start the server. Written by the host, read by init.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaunchConfig {
    pub schema: String,
    pub java: LaunchJava,
    #[serde(default)]
    pub network: LaunchNetwork,
    #[serde(default)]
    pub vm: LaunchVm,
    /// Whether the control channel's `exec` op (a root shell) is enabled.
    #[serde(default)]
    pub debug_exec: bool,
}

/// An invalid `launch.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchError(pub String);

impl fmt::Display for LaunchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{LAUNCH_PATH}: {}", self.0)
    }
}

impl std::error::Error for LaunchError {}

/// The smallest tmpfs a guest can run with (overlay upper + logs need room).
pub const MIN_RUN_MIB: u32 = 16;
pub const MIN_TMP_MIB: u32 = 1;

impl LaunchConfig {
    pub fn new(java_args: Vec<String>) -> Self {
        Self {
            schema: LAUNCH_SCHEMA.into(),
            java: LaunchJava {
                args: java_args,
                jar: default_jar(),
                server_args: default_server_args(),
            },
            network: LaunchNetwork::default(),
            vm: LaunchVm::default(),
            debug_exec: false,
        }
    }

    pub fn parse(bytes: &[u8]) -> Result<Self, LaunchError> {
        let c: LaunchConfig = serde_json::from_slice(bytes).map_err(|e| LaunchError(e.to_string()))?;
        c.validate()?;
        Ok(c)
    }

    pub fn to_json(&self) -> Vec<u8> {
        let mut v = serde_json::to_vec_pretty(self).expect("launch config serialises");
        v.push(b'\n');
        v
    }

    pub fn validate(&self) -> Result<(), LaunchError> {
        let bad = |m: String| Err(LaunchError(m));
        if self.schema != LAUNCH_SCHEMA {
            return bad(format!("schema {:?}, expected {LAUNCH_SCHEMA:?}", self.schema));
        }
        if self.java.args.is_empty() {
            return bad("java.args is empty".into());
        }
        for (what, list) in [
            ("java.args", &self.java.args),
            ("java.server_args", &self.java.server_args),
        ] {
            if let Some((i, a)) = list
                .iter()
                .enumerate()
                .find(|(_, a)| a.contains('\0') || a.is_empty())
            {
                return bad(format!("{what}[{i}] {a:?} is empty or contains NUL"));
            }
        }
        let jar = &self.java.jar;
        if jar.is_empty()
            || jar.starts_with('/')
            || jar.contains('\0')
            || jar.split('/').any(|c| c.is_empty() || c == "." || c == "..")
        {
            return bad(format!("java.jar {jar:?} must be a plain relative path"));
        }
        if self.network.egress == LaunchEgress::None && !self.network.dns.is_empty() {
            return bad("network.dns must be empty when egress is none".into());
        }
        if self.network.egress == LaunchEgress::Nat && self.network.dns.is_empty() {
            return bad("network.dns needs at least one nameserver when egress is nat".into());
        }
        if self.vm.run_mib < MIN_RUN_MIB || self.vm.tmp_mib < MIN_TMP_MIB {
            return bad(format!(
                "vm.run_mib must be ≥ {MIN_RUN_MIB} and vm.tmp_mib ≥ {MIN_TMP_MIB} (got {} / {})",
                self.vm.run_mib, self.vm.tmp_mib
            ));
        }
        Ok(())
    }

    pub fn resolv_conf(&self) -> String {
        self.network.resolv_conf()
    }

    /// `argv` of the server process (argv[0] is [`JAVA`]).
    pub fn java_argv(&self) -> Vec<String> {
        let mut v = vec![JAVA.to_owned()];
        v.extend(self.java.args.iter().cloned());
        v.push("-jar".into());
        v.push(self.java.jar.clone());
        v.extend(self.java.server_args.iter().cloned());
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> LaunchConfig {
        let mut c = LaunchConfig::new(vec![
            "-Xms1G".into(),
            "-Xmx1G".into(),
            "-XX:+UseG1GC".into(),
            "-javaagent:/opt/propel/propel-guard-agent.jar".into(),
        ]);
        c.debug_exec = true;
        c
    }

    #[test]
    fn cmdline_matches_the_spec_and_bake_appends_the_mode_token() {
        assert_eq!(
            kernel_cmdline(GuestMode::Run),
            "console=ttyS0 reboot=k panic=1 ro root=/dev/vda rootfstype=ext4 init=/sbin/propel-guest-init \
             quiet loglevel=3 init_on_free=1"
        );
        assert!(kernel_cmdline(GuestMode::Run).contains("init_on_free=1"));
        assert_eq!(
            kernel_cmdline(GuestMode::Bake),
            format!("{KERNEL_CMDLINE} propel.mode=bake")
        );
        for m in [GuestMode::Run, GuestMode::Bake] {
            assert_eq!(parse_mode(&kernel_cmdline(m)), Ok(m));
        }
    }

    #[test]
    fn mode_parsing_defaults_to_run_last_wins_and_rejects_typos() {
        assert_eq!(parse_mode(""), Ok(GuestMode::Run));
        assert_eq!(parse_mode("quiet propel.mode=run\n"), Ok(GuestMode::Run));
        assert_eq!(parse_mode("propel.mode=bake propel.mode=run"), Ok(GuestMode::Run));
        assert_eq!(
            parse_mode("propel.mode=run propel.mode=bake"),
            Ok(GuestMode::Bake)
        );
        // Only a whole token counts.
        assert_eq!(parse_mode("xpropel.mode=bake"), Ok(GuestMode::Run));
        let e = parse_mode("propel.mode=Bake").unwrap_err();
        assert!(e.contains("unknown propel.mode=\"Bake\""), "{e}");
        assert!(parse_mode("propel.mode=").is_err());
    }

    #[test]
    fn launch_config_round_trips_and_applies_defaults() {
        let c = sample();
        let back = LaunchConfig::parse(&c.to_json()).unwrap();
        assert_eq!(back, c);
        // Minimal form: everything but schema and java.args defaults.
        let min =
            LaunchConfig::parse(br#"{"schema":"propel.launch/v1","java":{"args":["-Xmx1G"]}}"#).unwrap();
        assert_eq!(min.java.jar, "paper.jar");
        assert_eq!(min.java.server_args, ["--nogui"]);
        assert_eq!(min.network, LaunchNetwork::default());
        assert_eq!(
            min.vm,
            LaunchVm {
                run_mib: 768,
                tmp_mib: 256
            }
        );
        assert!(!min.debug_exec);
        assert_eq!(
            min.java_argv(),
            ["/opt/jdk/bin/java", "-Xmx1G", "-jar", "paper.jar", "--nogui"]
        );
    }

    #[test]
    fn launch_config_rejects_every_invalid_shape() {
        type Break = Box<dyn Fn(&mut LaunchConfig)>;
        let cases: Vec<(&str, Break)> = vec![
            ("schema", Box::new(|c| c.schema = "propel.launch/v2".into())),
            ("java.args is empty", Box::new(|c| c.java.args.clear())),
            ("java.args[1]", Box::new(|c| c.java.args[1] = "a\0b".into())),
            ("java.args[0]", Box::new(|c| c.java.args[0].clear())),
            (
                "java.server_args[0]",
                Box::new(|c| c.java.server_args = vec![String::new()]),
            ),
            ("java.jar", Box::new(|c| c.java.jar = "/abs.jar".into())),
            ("java.jar", Box::new(|c| c.java.jar = "../x.jar".into())),
            ("java.jar", Box::new(|c| c.java.jar = "a//b.jar".into())),
            ("java.jar", Box::new(|c| c.java.jar = "./x.jar".into())),
            ("java.jar", Box::new(|c| c.java.jar = String::new())),
            ("java.jar", Box::new(|c| c.java.jar = "x\0.jar".into())),
            (
                "must be empty",
                Box::new(|c| c.network.dns = vec![Ipv4Addr::new(1, 1, 1, 1)]),
            ),
            (
                "at least one nameserver",
                Box::new(|c| c.network.egress = LaunchEgress::Nat),
            ),
            ("vm.run_mib", Box::new(|c| c.vm.run_mib = 8)),
            ("vm.run_mib", Box::new(|c| c.vm.tmp_mib = 0)),
        ];
        for (want, f) in cases {
            let mut c = sample();
            f(&mut c);
            let e = c.validate().unwrap_err();
            assert!(e.to_string().contains(want), "{want}: {e}");
            assert!(e.to_string().starts_with(".propel/launch.json: "));
            // parse() validates too.
            assert!(LaunchConfig::parse(&c.to_json()).is_err());
        }
        for bad in [
            &b"not json"[..],
            br#"{"schema":"propel.launch/v1","java":{"args":["x"]},"extra":1}"#,
            br#"{"schema":"propel.launch/v1","java":{"args":["x"],"jvm":1}}"#,
            br#"{"schema":"propel.launch/v1","java":{"args":["x"]},"network":{"egress":"bridge"}}"#,
            br#"{"schema":"propel.launch/v1","java":{"args":["x"]},"network":{"egress":"nat","dns":["dns.example"]}}"#,
        ] {
            assert!(LaunchConfig::parse(bad).is_err(), "{}", String::from_utf8_lossy(bad));
        }
    }

    #[test]
    fn resolv_conf_is_the_proven_offline_config_or_the_nameservers() {
        let mut c = sample();
        assert_eq!(
            c.resolv_conf(),
            "nameserver 127.0.0.1\noptions timeout:1 attempts:1\n"
        );
        assert_eq!(LaunchNetwork::default().resolv_conf(), c.resolv_conf());
        c.network.egress = LaunchEgress::Nat;
        c.network.dns = vec![Ipv4Addr::new(1, 1, 1, 1), Ipv4Addr::new(9, 9, 9, 9)];
        c.validate().unwrap();
        assert_eq!(
            c.resolv_conf(),
            "nameserver 1.1.1.1\nnameserver 9.9.9.9\noptions timeout:2 attempts:2\n"
        );
        assert_eq!(serde_json::to_value(LaunchEgress::Nat).unwrap(), "nat");
        assert_eq!(c.network.resolv_conf_for(GuestMode::Run), c.resolv_conf());
        assert_eq!(c.network.resolv_conf_for(GuestMode::Bake), c.resolv_conf());
        // An offline recipe still bakes online, through the default resolvers.
        assert_eq!(
            LaunchNetwork::default().resolv_conf_for(GuestMode::Bake),
            "nameserver 1.1.1.1\nnameserver 8.8.8.8\noptions timeout:2 attempts:2\n"
        );
    }

    #[test]
    fn identity_constants_are_consistent() {
        // The gateway and the guest share the /30.
        let mask = u32::MAX << (32 - GUEST_PREFIX_LEN);
        assert_eq!(u32::from(GUEST_IP) & mask, u32::from(GUEST_GATEWAY) & mask);
        assert_ne!(GUEST_IP, GUEST_GATEWAY);
        // Locally administered unicast MAC whose tail spells the IP (AC.10.00.02 = 172.16.0.2).
        let b: Vec<u8> = GUEST_MAC
            .split(':')
            .map(|h| u8::from_str_radix(h, 16).unwrap())
            .collect();
        assert_eq!(b.len(), 6);
        assert_eq!(b[0] & 0b11, 0b10);
        assert_eq!(&b[2..], &GUEST_IP.octets());
    }
}
