//! RFC 8785 JSON Canonicalization Scheme (JCS), used for every identity hash
//! (`recipe_hash`, `fingerprint_hash`, `index_sha256`).
//!
//! JCS models numbers as IEEE-754 doubles, so integers beyond ±2^53 would be silently rounded.
//! [`canonical_bytes`] refuses them instead.

use crate::digest::Digest;
use serde::Serialize;
use serde_json::Value;

/// Largest integer JCS (an IEEE-754 double) represents exactly.
pub const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

#[derive(Debug, thiserror::Error)]
pub enum JcsError {
    #[error("value is not representable as JSON: {0}")]
    Serialize(#[from] serde_json::Error),
    #[error("integer {0} at {1} exceeds 2^53 and cannot be canonicalised exactly")]
    UnsafeInteger(String, String),
    #[error("canonicalisation failed: {0}")]
    Canonicalize(String),
}

fn check_numbers(v: &Value, path: &mut String) -> Result<(), JcsError> {
    match v {
        Value::Number(n) => {
            let unsafe_int = match (n.as_u64(), n.as_i64()) {
                (Some(u), _) => u > MAX_SAFE_INTEGER,
                (None, Some(i)) => i.unsigned_abs() > MAX_SAFE_INTEGER,
                _ => false,
            };
            if unsafe_int {
                return Err(JcsError::UnsafeInteger(n.to_string(), path.clone()));
            }
        }
        Value::Array(a) => {
            for (i, x) in a.iter().enumerate() {
                let len = path.len();
                path.push_str(&format!("[{i}]"));
                check_numbers(x, path)?;
                path.truncate(len);
            }
        }
        Value::Object(o) => {
            for (k, x) in o {
                let len = path.len();
                path.push('.');
                path.push_str(k);
                check_numbers(x, path)?;
                path.truncate(len);
            }
        }
        _ => {}
    }
    Ok(())
}

/// The RFC 8785 canonical UTF-8 bytes of `value`.
pub fn canonical_bytes<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>, JcsError> {
    let v = serde_json::to_value(value)?;
    check_numbers(&v, &mut String::from("$"))?;
    serde_json_canonicalizer::to_vec(&v).map_err(|e| JcsError::Canonicalize(e.to_string()))
}

/// `sha256:<hex>` of the canonical bytes.
pub fn digest<T: Serialize + ?Sized>(value: &T) -> Result<Digest, JcsError> {
    Ok(Digest::of(&canonical_bytes(value)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn canon(s: &str) -> String {
        let v: Value = serde_json::from_str(s).unwrap();
        String::from_utf8(canonical_bytes(&v).unwrap()).unwrap()
    }

    #[test]
    fn rfc8785_section_3_2_2_example() {
        let input = r#"{
          "numbers": [333333333.33333329, 1E30, 4.50, 2e-3, 0.000000000000000000000000001],
          "string": "\u20ac$\u000F\u000aA'\u0042\u0022\u005c\\\"\/",
          "literals": [null, true, false]
        }"#;
        assert_eq!(
            canon(input),
            "{\"literals\":[null,true,false],\"numbers\":[333333333.3333333,1e+30,4.5,0.002,1e-27],\
             \"string\":\"€$\\u000f\\nA'B\\\"\\\\\\\\\\\"/\"}"
        );
    }

    #[test]
    fn rfc8785_section_3_2_3_sorts_by_utf16_code_units() {
        let input = r#"{"€":"Euro Sign","\r":"Carriage Return","דּ":"Hebrew Letter Dalet With Dagesh",
            "1":"One","😀":"Emoji: Grinning Face","\u0080":"Control","ö":"Latin Small Letter O With Diaeresis"}"#;
        let out = canon(input);
        let order: Vec<&str> = ["\\r", "\"1\"", "\u{80}", "ö", "€", "😀", "\u{fb33}"]
            .into_iter()
            .collect();
        let pos: Vec<usize> = order
            .iter()
            .map(|k| out.find(k).unwrap_or_else(|| panic!("{k} in {out}")))
            .collect();
        assert!(pos.windows(2).all(|w| w[0] < w[1]), "{out}");
    }

    #[test]
    fn key_order_and_whitespace_do_not_change_the_digest() {
        let a = json!({"b": 1, "a": {"y": [1, 2], "x": "s"}});
        let b: Value = serde_json::from_str("{ \"a\" : { \"x\":\"s\" , \"y\":[1,2] }, \"b\":1 }").unwrap();
        assert_eq!(digest(&a).unwrap(), digest(&b).unwrap());
        assert_ne!(
            digest(&a).unwrap(),
            digest(&json!({"b": 2, "a": {"y": [1, 2], "x": "s"}})).unwrap()
        );
    }

    #[test]
    fn refuses_integers_beyond_double_precision() {
        assert!(canonical_bytes(&json!({"ok": MAX_SAFE_INTEGER, "neg": -(MAX_SAFE_INTEGER as i64)})).is_ok());
        let e = canonical_bytes(&json!({"a": [0, {"t": MAX_SAFE_INTEGER + 1}]})).unwrap_err();
        assert_eq!(
            e.to_string(),
            "integer 9007199254740992 at $.a[1].t exceeds 2^53 and cannot be canonicalised exactly"
        );
        assert!(matches!(
            canonical_bytes(&json!(-(1_i64 << 60))),
            Err(JcsError::UnsafeInteger(..))
        ));
    }

    #[test]
    fn non_json_values_are_errors() {
        use std::collections::BTreeMap;
        let mut m = BTreeMap::new();
        m.insert((1, 2), 3); // tuple keys are not JSON object keys
        assert!(matches!(canonical_bytes(&m), Err(JcsError::Serialize(_))));
    }
}
