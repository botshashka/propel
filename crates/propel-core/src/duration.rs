//! Human durations used by recipes and CLI flags: `250ms`, `10s`, `20s`, `1m30s`, `7d`, and signed
//! offsets like `+24h` / `-30d` (`--clock-offset`).
//!
//! Units: `ms`, `s`, `m`, `h`, `d`. Components may be combined in descending order (`1h30m`).
//! [`HumanDuration`] serialises to a canonical string (largest units first), so a parsed recipe
//! re-serialises stably.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::str::FromStr;

const UNITS: [(&str, u64); 5] = [
    ("d", 86_400_000),
    ("h", 3_600_000),
    ("m", 60_000),
    ("s", 1_000),
    ("ms", 1),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct HumanDuration {
    ms: u64,
}

/// A duration with a sign (`+24h`, `-1h`, `30d`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct SignedDuration {
    ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid duration {0:?}: {1} (examples: 250ms, 20s, 1m30s, 7d)")]
pub struct DurationParseError(pub String, pub &'static str);

impl HumanDuration {
    pub const fn from_millis(ms: u64) -> Self {
        Self { ms }
    }
    pub const fn from_secs(s: u64) -> Self {
        Self {
            ms: s.saturating_mul(1000),
        }
    }
    pub const fn as_millis(self) -> u64 {
        self.ms
    }
    /// Whole seconds, rounding down.
    pub const fn as_secs(self) -> u64 {
        self.ms / 1000
    }
}

impl SignedDuration {
    pub const fn from_millis(ms: i64) -> Self {
        Self { ms }
    }
    pub const fn as_millis(self) -> i64 {
        self.ms
    }
}

impl FromStr for HumanDuration {
    type Err = DurationParseError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let e = |why| DurationParseError(s.to_owned(), why);
        if s.is_empty() {
            return Err(e("empty"));
        }
        let mut rest = s;
        let mut total: u64 = 0;
        let mut last_rank = None::<usize>;
        while !rest.is_empty() {
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            if digits == 0 {
                return Err(e("expected a number"));
            }
            let n: u64 = rest[..digits].parse().map_err(|_| e("number too large"))?;
            rest = &rest[digits..];
            // "ms" must be tried before "m".
            let (rank, unit, mult) = [4usize, 0, 1, 2, 3]
                .into_iter()
                .map(|i| (i, UNITS[i].0, UNITS[i].1))
                .find(|(_, u, _)| rest.starts_with(u))
                .ok_or_else(|| e("expected a unit (ms, s, m, h, d)"))?;
            if last_rank.is_some_and(|r| rank <= r) {
                return Err(e("units must be in descending order without repeats"));
            }
            last_rank = Some(rank);
            rest = &rest[unit.len()..];
            total = n
                .checked_mul(mult)
                .and_then(|v| total.checked_add(v))
                .ok_or_else(|| e("overflow"))?;
        }
        Ok(Self { ms: total })
    }
}

impl fmt::Display for HumanDuration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.ms == 0 {
            return f.write_str("0s");
        }
        let mut rem = self.ms;
        for (unit, mult) in UNITS {
            if rem >= mult {
                write!(f, "{}{unit}", rem / mult)?;
                rem %= mult;
            }
        }
        Ok(())
    }
}

impl FromStr for SignedDuration {
    type Err = DurationParseError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (neg, body) = match s.as_bytes().first() {
            Some(b'-') => (true, &s[1..]),
            Some(b'+') => (false, &s[1..]),
            _ => (false, s),
        };
        let d: HumanDuration = body
            .parse()
            .map_err(|e: DurationParseError| DurationParseError(s.to_owned(), e.1))?;
        let ms = i64::try_from(d.ms).map_err(|_| DurationParseError(s.to_owned(), "overflow"))?;
        Ok(Self {
            ms: if neg { -ms } else { ms },
        })
    }
}

impl fmt::Display for SignedDuration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sign = if self.ms < 0 { "-" } else { "+" };
        write!(f, "{sign}{}", HumanDuration::from_millis(self.ms.unsigned_abs()))
    }
}

impl Serialize for HumanDuration {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for HumanDuration {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d)?.parse().map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_spec_examples() {
        for (s, ms) in [
            ("250ms", 250),
            ("10s", 10_000),
            ("20s", 20_000),
            ("30s", 30_000),
            ("7d", 604_800_000),
            ("24h", 86_400_000),
            ("1m30s", 90_000),
            ("1d2h3m4s5ms", 93_784_005),
            ("0s", 0),
            ("0ms", 0),
        ] {
            assert_eq!(s.parse::<HumanDuration>().unwrap().as_millis(), ms, "{s}");
        }
        assert_eq!(HumanDuration::from_secs(604_800).as_secs(), 604_800);
    }

    #[test]
    fn displays_canonically_and_round_trips() {
        for (ms, s) in [
            (0, "0s"),
            (250, "250ms"),
            (90_000, "1m30s"),
            (604_800_000, "7d"),
            (93_784_005, "1d2h3m4s5ms"),
        ] {
            let d = HumanDuration::from_millis(ms);
            assert_eq!(d.to_string(), s);
            assert_eq!(s.parse::<HumanDuration>().unwrap(), d);
        }
        // Non-canonical input normalises.
        assert_eq!("90s".parse::<HumanDuration>().unwrap().to_string(), "1m30s");
        let json = serde_json::to_string(&HumanDuration::from_secs(20)).unwrap();
        assert_eq!(json, "\"20s\"");
        assert_eq!(
            serde_json::from_str::<HumanDuration>(&json).unwrap(),
            HumanDuration::from_secs(20)
        );
    }

    #[test]
    fn rejects_malformed_durations() {
        for bad in [
            "",
            "10",
            "s",
            "10x",
            "1.5s",
            "-1s",
            "1s1m",
            "1s1s",
            " 1s",
            "1s ",
            "1sm",
            "99999999999999999999s",
            "18446744073709551615d",
        ] {
            let e = bad.parse::<HumanDuration>().unwrap_err();
            assert!(e.to_string().starts_with("invalid duration"), "{bad}: {e}");
        }
        assert!(serde_json::from_str::<HumanDuration>("\"forever\"").is_err());
        assert!(serde_json::from_str::<HumanDuration>("20").is_err());
    }

    #[test]
    fn signed_offsets() {
        for (s, ms, shown) in [
            ("+24h", 86_400_000, "+1d"),
            ("-30d", -2_592_000_000, "-30d"),
            ("1s", 1000, "+1s"),
            ("0s", 0, "+0s"),
        ] {
            let d: SignedDuration = s.parse().unwrap();
            assert_eq!(d.as_millis(), ms, "{s}");
            assert_eq!(d.to_string(), shown);
            assert_eq!(shown.parse::<SignedDuration>().unwrap(), d);
        }
        assert_eq!(SignedDuration::from_millis(-5).to_string(), "-5ms");
        for bad in ["+", "-", "--1s", "+-1s", "1", "9223372036854775808ms"] {
            assert!(bad.parse::<SignedDuration>().is_err(), "{bad}");
        }
        assert_eq!(
            "-9223372036854775807ms"
                .parse::<SignedDuration>()
                .unwrap()
                .as_millis(),
            -i64::MAX
        );
    }
}
