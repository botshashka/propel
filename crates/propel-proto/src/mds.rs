//! The per-instance metadata service (`mds`): what a guest's plugins read to learn which instance
//! they run in, and what the host told it.
//!
//! **Push only.** The host sends control `mds_set` ([`crate::control::Op::MdsSet`]) on vsock 52:
//! after the clock step of every restore (before any client is let in), and again on every
//! `PUT /v1/instances/{id}/metadata`. The guest never opens a connection to the host; it keeps
//! the last state in memory (and in [`STATE_FILE`]) and serves it read-only over HTTP/1.1 on
//! `127.0.0.1:`[`PORT`], inside the guest only:
//!
//! - `GET /v1/instance`: [`InstanceView`], the daemon's fields and the state's `version`;
//! - `GET /v1/metadata`: the client's metadata (`{}` when none was given), with the version in
//!   the [`VERSION_HEADER`] header;
//! - `GET /v1/metadata/<json-pointer>`: one value of it (404 when absent);
//! - `?wait=<version>&timeout_ms=<ms>` on either metadata route: a long poll that answers as soon
//!   as the version differs from `<version>` (an update, or a restore into another instance), or
//!   at the timeout (at most [`MAX_WAIT_MS`]) with the unchanged state.
//!
//! Versions start at 1 for each instance (its first push) and grow by one with each update or
//! reset; a guest that was never told anything is at version 0.
//!
//! Bounded: [`MAX_CONNECTIONS`] connections at once, requests of at most [`MAX_REQUEST_BYTES`]
//! read within [`READ_TIMEOUT`], metadata of at most [`MAX_METADATA_BYTES`] as compact JSON.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;

/// The guest-local port the service listens on (`127.0.0.1` only).
pub const PORT: u16 = 7172;
/// The largest metadata document, as compact JSON.
pub const MAX_METADATA_BYTES: usize = 64 << 10;
/// The longest long poll a request may ask for (`timeout_ms`, also its default).
pub const MAX_WAIT_MS: u64 = 30_000;
/// Connections served at once; one more is answered `503` and closed.
pub const MAX_CONNECTIONS: usize = 16;
/// The largest request (request line and headers).
pub const MAX_REQUEST_BYTES: usize = 4 << 10;
/// How long a connection may take to send its request.
pub const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// The response header that carries the state's version.
pub const VERSION_HEADER: &str = "Propel-Metadata-Version";
/// Where the guest also keeps the state (written atomically on every `mds_set`).
pub const STATE_FILE: &str = "/run/propel/metadata.json";

/// Who the guest is: the daemon's own fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MdsInstance {
    pub id: String,
    pub name: Option<String>,
    pub snapshot: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_name: Option<String>,
    pub slot: Option<u32>,
    pub created_at: String,
}

/// `GET /v1/instance`: the instance and the version of what the guest holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceView {
    #[serde(flatten)]
    pub instance: MdsInstance,
    pub version: u64,
}

/// What is wrong with `metadata` as an instance's metadata, if anything: more than
/// [`MAX_METADATA_BYTES`] as compact JSON.
pub fn metadata_problem(metadata: &Value) -> Option<String> {
    let n = crate::control::encoded_len(metadata);
    (n > MAX_METADATA_BYTES)
        .then(|| format!("metadata is {n} bytes as JSON; at most {MAX_METADATA_BYTES} are allowed"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_instance_view_is_flat() {
        let v = InstanceView {
            instance: MdsInstance {
                id: "ins_1".into(),
                name: Some("a".into()),
                snapshot: "snp_1".into(),
                snapshot_name: None,
                slot: Some(0),
                created_at: "2026-12-12T00:00:00Z".into(),
            },
            version: 1,
        };
        let wire = json!({"id":"ins_1","name":"a","snapshot":"snp_1","slot":0,
                          "created_at":"2026-12-12T00:00:00Z","version":1});
        assert_eq!(serde_json::to_value(&v).unwrap(), wire);
        assert_eq!(serde_json::from_value::<InstanceView>(wire).unwrap(), v);
    }

    #[test]
    fn metadata_is_capped_by_its_encoded_size() {
        assert_eq!(metadata_problem(&json!({})), None);
        // `"…"` plus the quotes: exactly the cap passes, one more byte fails.
        let fits = "x".repeat(MAX_METADATA_BYTES - 2);
        assert_eq!(metadata_problem(&json!(fits)), None);
        let over = "x".repeat(MAX_METADATA_BYTES - 1);
        let p = metadata_problem(&json!(over)).unwrap();
        assert!(p.contains("65537 bytes"), "{p}");
    }
}
