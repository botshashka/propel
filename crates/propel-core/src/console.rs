//! Console text as the host matches it: ANSI escapes stripped before `--expect` (spec §4.5).
//! Paper's console colours output whenever the JVM sees a real `TERM` (the guest's is the
//! kernel's `linux`), and LuckPerms colours *inside* names, so `"<group> was successfully
//! created"` only matches after stripping [A f9].

/// Removes ANSI escape sequences: CSI (`ESC [ … final`), OSC (`ESC ] … BEL` or `ESC \`),
/// charset designations (`ESC ( B`) and other two-byte escapes (`ESC X`). A trailing lone `ESC`
/// is dropped.
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        match it.next() {
            // CSI: parameter/intermediate bytes 0x20–0x3f, then one final byte 0x40–0x7e.
            Some('[') => {
                for c in it.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&c) {
                        break;
                    }
                }
            }
            // OSC: until BEL or ST (ESC \).
            Some(']') => {
                while let Some(c) = it.next() {
                    if c == '\u{07}' {
                        break;
                    }
                    if c == '\u{1b}' && it.peek() == Some(&'\\') {
                        it.next();
                        break;
                    }
                }
            }
            // Character-set designation: `ESC ( B` and friends take one more character.
            Some('(' | ')' | '*' | '+' | '-' | '.' | '/') => {
                it.next();
            }
            // Any other two-character escape (or a lone ESC at the end).
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A real Paper 26.3 + LuckPerms 5.5.71 console line, captured byte for byte from a server
    /// whose JVM ran with `TERM=linux` and piped stdout (exactly the guest's situation).
    const REAL_LP_LINE: &str = include_str!("../tests/golden/mc/luckperms-5.5.71-creategroup-term-linux.log");

    #[test]
    fn strips_real_luckperms_colours_so_expect_matches() {
        let re = regex::Regex::new("ansicap was successfully created").unwrap();
        assert!(
            !re.is_match(REAL_LP_LINE),
            "the raw line must not match: colours sit inside the name"
        );
        let plain = strip_ansi(REAL_LP_LINE);
        assert!(re.is_match(&plain));
        assert!(
            plain.ends_with("]: [LP] ansicap was successfully created.\n"),
            "{plain:?}"
        );
        assert!(!plain.contains('\u{1b}'));
    }

    #[test]
    fn strips_every_escape_shape() {
        assert_eq!(strip_ansi("plain"), "plain");
        assert_eq!(strip_ansi("\x1b[1;31mred\x1b[0m"), "red");
        assert_eq!(strip_ansi("a\x1b[?25lb\x1b[2Kc"), "abc");
        assert_eq!(strip_ansi("\x1b]0;title\x07x"), "x");
        assert_eq!(
            strip_ansi("\x1b]8;;http://example.org\x1b\\link\x1b]8;;\x1b\\"),
            "link"
        );
        assert_eq!(strip_ansi("\x1b(Bx\x1b=y"), "xy");
        assert_eq!(strip_ansi("end\x1b"), "end");
        assert_eq!(strip_ansi("\x1b[unterminated"), "nterminated");
        assert_eq!(strip_ansi("\x1b]never closed"), "");
        assert_eq!(strip_ansi("ünï\x1b[32mcødé\x1b[0m"), "ünïcødé");
    }
}
