//! `propel-engine logs`' noise filter: an offline guest's Paper (`egress = "none"`, the default)
//! retries Mojang's services discovery in the background, and every failed retry logs a 34-line
//! stack trace that says nothing about the server:
//!
//! ```text
//! [00:14:04 WARN]: Failed to connect
//! com.mojang.authlib.exceptions.MinecraftClientException: Failed to read from https://discovery.minecraftservices.com/minecraft/client due to discovery.minecraftservices.com
//!     at com.mojang.authlib.minecraft.client.MinecraftClient.readServiceResponse(MinecraftClient.java:151) ~[authlib-10.0.77.jar:?]
//!     …
//! Caused by: java.net.UnknownHostException: discovery.minecraftservices.com
//!     …
//!     ... 10 more
//! ```
//!
//! Human `propel-engine logs` drops exactly that block: the `Failed to connect` warning when the
//! next line is that exception, the exception, and its continuation lines (`\tat …`, `Caused by:
//! …`, `\t... N more`) up to the next log line. Every other line — any other exception, warning or
//! error, a `Failed to connect` followed by anything else — passes unchanged. `--raw`, `-v` and
//! `--json` print everything.

use propel_core::console::strip_ansi;

/// The exception line that starts the block.
const DISCOVERY_EXCEPTION: &str = "com.mojang.authlib.exceptions.MinecraftClientException: \
                                   Failed to read from https://discovery.minecraftservices.com";

/// A stateful line filter: feed it lines in order, print what it returns.
#[derive(Debug, Default)]
pub struct NoiseFilter {
    /// A `Failed to connect` warning, held until the next line says whether it starts the block.
    held: Option<String>,
    /// Inside the block: continuation lines are dropped.
    skipping: bool,
    /// Lines dropped so far.
    pub dropped: usize,
}

/// `[HH:MM:SS WARN]: Failed to connect` (ANSI stripped).
fn is_header(plain: &str) -> bool {
    plain.trim_end().ends_with("WARN]: Failed to connect") && plain.starts_with('[')
}

fn is_discovery(plain: &str) -> bool {
    plain.starts_with(DISCOVERY_EXCEPTION)
}

/// A stack trace's continuation: an indented frame or `... N more`, or a cause.
fn is_continuation(plain: &str) -> bool {
    plain.starts_with('\t')
        || plain.starts_with("    ")
        || plain.starts_with("Caused by: ")
        || plain.starts_with("\tSuppressed: ")
}

impl NoiseFilter {
    pub fn new() -> NoiseFilter {
        NoiseFilter::default()
    }

    /// The lines to print for `line` (none, it, or a held line before it).
    pub fn push(&mut self, line: &str) -> Vec<String> {
        let plain = strip_ansi(line);
        if self.skipping {
            if is_continuation(&plain) {
                self.dropped += 1;
                return Vec::new();
            }
            self.skipping = false;
        }
        let mut out = Vec::new();
        if let Some(h) = self.held.take() {
            if is_discovery(&plain) {
                self.dropped += 2;
                self.skipping = true;
                return out;
            }
            out.push(h);
        }
        if is_header(&plain) {
            self.held = Some(line.to_owned());
        } else if is_discovery(&plain) {
            self.dropped += 1;
            self.skipping = true;
        } else {
            out.push(line.to_owned());
        }
        out
    }

    /// The end of the stream: a held warning that never got its exception.
    pub fn finish(&mut self) -> Option<String> {
        self.skipping = false;
        self.held.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Paper 26.3 build 273, started without a network (`unshare -n`): the startup and one
    /// once-a-minute retry, verbatim.
    const OFFLINE: &str =
        include_str!("../../propel-core/tests/golden/mc/paper-26.3-b273-offline-discovery.log");

    fn run(lines: &[&str]) -> (Vec<String>, usize) {
        let mut f = NoiseFilter::new();
        let mut out: Vec<String> = lines.iter().flat_map(|l| f.push(l)).collect();
        out.extend(f.finish());
        (out, f.dropped)
    }

    #[test]
    fn drops_every_discovery_block_of_a_real_offline_paper_log_and_nothing_else() {
        let lines: Vec<&str> = OFFLINE.lines().collect();
        let (out, dropped) = run(&lines);
        let text = out.join("\n");
        // Both discovery blocks (startup and the retry) are gone, header to `... 10 more`.
        assert!(
            !text.contains("discovery.minecraftservices.com/minecraft/client due to"),
            "{text}"
        );
        assert!(!text.contains("UnknownHostException: discovery"), "{text}");
        assert_eq!(dropped, 2 * 34, "two blocks of 34 lines");
        assert_eq!(out.len(), lines.len() - dropped);
        // Other noise of an offline guest is a different exception, so it stays: the
        // `Services are unavailable` blocks (with their own `Failed to connect`), netty's, and
        // Paper's version check.
        assert_eq!(text.matches("WARN]: Failed to connect").count(), 2, "{text}");
        assert_eq!(
            text.matches("MinecraftClientException: Services are unavailable")
                .count(),
            2
        );
        assert!(text.contains("java.net.SocketException: No network interfaces configured"));
        assert!(text.contains("java.net.UnknownHostException: fill.papermc.io"));
        assert!(text.contains("[PaperVersionFetcher] Error while parsing version list"));
        // What came right after each block is there, in order.
        let kept: Vec<&str> = out.iter().map(String::as_str).collect();
        let at = |s: &str| kept.iter().position(|l| l.contains(s)).unwrap();
        assert!(at("PaperServicesDiscoveryService] Environment") < at("Services are unavailable, unable"));
        assert!(text.contains("*** Error obtaining version information!"));
        assert!(text.ends_with("[00:15:36 INFO]: Stopping server"), "{text}");
        // The lines that survive are untouched.
        for l in &out {
            assert!(lines.contains(&l.as_str()), "{l}");
        }
    }

    #[test]
    fn a_failed_to_connect_followed_by_anything_else_is_kept() {
        let (out, dropped) = run(&[
            "[00:00:01 WARN]: Failed to connect",
            "[00:00:02 INFO]: joined",
            "[00:00:03 WARN]: Failed to connect",
        ]);
        assert_eq!(
            out,
            [
                "[00:00:01 WARN]: Failed to connect",
                "[00:00:02 INFO]: joined",
                "[00:00:03 WARN]: Failed to connect",
            ]
        );
        assert_eq!(dropped, 0);
        // Two warnings in a row: the first is released by the second.
        let (out, _) = run(&[
            "[00:00:01 WARN]: Failed to connect",
            "[00:00:01 WARN]: Failed to connect",
            "java.lang.IllegalStateException: boom",
            "\tat a.b(C.java:1)",
        ]);
        assert_eq!(out.len(), 4, "{out:?}");
    }

    #[test]
    fn the_exception_alone_starts_the_block_and_ansi_doesnt_hide_it() {
        let exc = format!("{DISCOVERY_EXCEPTION}/minecraft/client due to discovery.minecraftservices.com");
        let (out, dropped) = run(&[
            "[00:00:01 INFO]: before",
            &exc,
            "\tat x.y(Z.java:1)",
            "    at spaces.too(Z.java:2)",
            "Caused by: java.net.UnknownHostException: discovery.minecraftservices.com",
            "\t... 10 more",
            "[00:00:02 INFO]: after",
        ]);
        assert_eq!(out, ["[00:00:01 INFO]: before", "[00:00:02 INFO]: after"]);
        assert_eq!(dropped, 5);
        // A colourised log (the guest's console may keep ANSI codes).
        let (out, dropped) = run(&[
            "\x1b[33m[00:00:01 WARN]: Failed to connect\x1b[0m",
            &format!("\x1b[33m{exc}\x1b[0m"),
            "\x1b[33m\tat x.y(Z.java:1)\x1b[0m",
            "[00:00:02 INFO]: after",
        ]);
        assert_eq!(out, ["[00:00:02 INFO]: after"]);
        assert_eq!(dropped, 3);
    }

    #[test]
    fn other_exceptions_and_their_traces_are_never_dropped() {
        let lines = [
            "[00:00:01 ERROR]: Could not pass event PlayerJoinEvent",
            "java.lang.NullPointerException: null",
            "\tat com.example.Plugin.onJoin(Plugin.java:42) ~[plugin.jar:?]",
            "Caused by: java.net.UnknownHostException: discovery.minecraftservices.com",
            "\t... 3 more",
        ];
        let (out, dropped) = run(&lines);
        assert_eq!(out, lines);
        assert_eq!(dropped, 0);
    }

    #[test]
    fn a_held_warning_comes_out_at_the_end_of_the_stream() {
        let mut f = NoiseFilter::new();
        assert!(f.push("[00:00:01 WARN]: Failed to connect").is_empty());
        assert_eq!(f.finish().as_deref(), Some("[00:00:01 WARN]: Failed to connect"));
        assert_eq!(f.finish(), None);
    }
}
