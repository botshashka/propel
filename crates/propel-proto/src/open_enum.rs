//! String enums that preserve values this build doesn't know.
//!
//! Manifest and API fields such as `disk_mode` and `lifecycle` gain values in v0.2. A v0.1 reader
//! must reject those snapshots with `unsupported_snapshot` — never fail to parse them, never
//! misread them — and must write them back unchanged. [`open_enum!`] generates an enum with an
//! `Other(String)` catch-all that round-trips through serde as the bare string. Strict inputs
//! (recipes) parse the same type and reject `Other` in validation.

/// `open_enum!(pub Name { Variant => "wire", … })`
#[macro_export]
macro_rules! open_enum {
    ($(#[$m:meta])* $vis:vis $name:ident { $($(#[$vm:meta])* $var:ident => $s:literal),+ $(,)? }) => {
        $(#[$m])*
        #[derive(Debug, Clone, PartialEq, Eq, Hash)]
        $vis enum $name {
            $($(#[$vm])* $var,)+
            /// A value this build does not know (e.g. written by a newer Propel).
            Other(String),
        }

        impl $name {
            /// Every value this build knows.
            pub const KNOWN: &'static [&'static str] = &[$($s),+];

            pub fn as_str(&self) -> &str {
                match self {
                    $($name::$var => $s,)+
                    $name::Other(s) => s.as_str(),
                }
            }

            pub fn is_known(&self) -> bool {
                !matches!(self, $name::Other(_))
            }
        }

        impl From<&str> for $name {
            fn from(s: &str) -> Self {
                match s {
                    $($s => $name::$var,)+
                    other => $name::Other(other.to_owned()),
                }
            }
        }

        impl ::std::fmt::Display for $name {
            fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl ::serde::Serialize for $name {
            fn serialize<S: ::serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.serialize_str(self.as_str())
            }
        }

        impl<'de> ::serde::Deserialize<'de> for $name {
            fn deserialize<D: ::serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let s = <String as ::serde::Deserialize>::deserialize(d)?;
                Ok($name::from(s.as_str()))
            }
        }
    };
}

#[cfg(test)]
mod tests {
    crate::open_enum!(pub Mode { A => "a-mode", B => "b" });

    #[test]
    fn known_values_round_trip() {
        assert_eq!(Mode::KNOWN, &["a-mode", "b"]);
        for (m, s) in [(Mode::A, "a-mode"), (Mode::B, "b")] {
            assert!(m.is_known());
            assert_eq!(m.to_string(), s);
            assert_eq!(serde_json::to_string(&m).unwrap(), format!("\"{s}\""));
            assert_eq!(serde_json::from_str::<Mode>(&format!("\"{s}\"")).unwrap(), m);
        }
    }

    #[test]
    fn unknown_values_are_preserved_not_rejected() {
        let m: Mode = serde_json::from_str("\"durable-volume\"").unwrap();
        assert_eq!(m, Mode::Other("durable-volume".into()));
        assert!(!m.is_known());
        assert_eq!(m.as_str(), "durable-volume");
        assert_eq!(serde_json::to_string(&m).unwrap(), "\"durable-volume\"");
        assert!(serde_json::from_str::<Mode>("1").is_err());
    }
}
