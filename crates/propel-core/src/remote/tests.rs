use super::mem::MemStore;
use super::*;
use crate::digest::Digest;
use std::collections::HashMap;

fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let m: HashMap<String, String> = pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    move |k: &str| m.get(k).cloned()
}

#[test]
fn a_path_style_url_names_endpoint_bucket_and_prefix() {
    let c = RemoteConfig::parse(
        "https://R2.Example.com:8443/bkt/a/b/",
        Addressing::Path,
        None,
        None,
    )
    .unwrap();
    assert_eq!(c.endpoint, "https://r2.example.com:8443");
    assert_eq!(c.bucket.as_deref(), Some("bkt"));
    assert_eq!(c.prefix, "a/b");
    assert_eq!(c.region, DEFAULT_REGION);
    assert_eq!(c.store_id(), "https://r2.example.com:8443/bkt");
    assert_eq!(c.key("snapshots/x"), "a/b/snapshots/x");
    let bare = RemoteConfig::parse("http://minio:9000/bkt", Addressing::Path, Some("auto"), None).unwrap();
    assert_eq!((bare.prefix.as_str(), bare.region.as_str()), ("", "auto"));
    assert_eq!(bare.key("leases/x"), "leases/x");
    let blank_region = RemoteConfig::parse("http://m/b", Addressing::Path, Some(""), None).unwrap();
    assert_eq!(blank_region.region, DEFAULT_REGION);
}

#[test]
fn a_virtual_host_url_has_no_bucket_in_its_path() {
    let c = RemoteConfig::parse(
        "https://bkt.s3.us-west-2.amazonaws.com/p",
        Addressing::Virtual,
        Some("us-west-2"),
        None,
    )
    .unwrap();
    assert_eq!(c.bucket, None);
    assert_eq!(c.prefix, "p");
    assert_eq!(c.store_id(), "https://bkt.s3.us-west-2.amazonaws.com");
}

#[test]
fn urls_that_cant_name_a_store_are_refused() {
    let bad = |u: &str, a| RemoteConfig::parse(u, a, None, None).unwrap_err().to_string();
    assert!(bad("s3://bkt/p", Addressing::Path).contains("http:// or https://"));
    assert!(bad("ftp://h/b", Addressing::Path).contains("http:// or https://"));
    assert!(bad("https://h/b?x=1", Addressing::Path).contains("query"));
    assert!(bad("https://h/b#f", Addressing::Path).contains("query"));
    assert!(bad("https:///b", Addressing::Path).contains("no host"));
    assert!(bad("https://key:secret@h/b", Addressing::Path).contains("never in the URL"));
    assert!(bad("https://h_x/b", Addressing::Path).contains("characters"));
    assert!(bad("https://h/b/../c", Addressing::Path).contains("`..`"));
    assert!(bad("https://h/", Addressing::Path).contains("bucket"));
    assert_eq!(
        RemoteConfig::parse("https://h", Addressing::Path, None, None)
            .unwrap_err()
            .code(),
        propel_proto::ErrorCode::InvalidArgument
    );
}

#[test]
fn addressing_parses_path_or_virtual() {
    assert_eq!("path".parse::<Addressing>().unwrap(), Addressing::Path);
    assert_eq!("virtual".parse::<Addressing>().unwrap(), Addressing::Virtual);
    assert!("vhost".parse::<Addressing>().is_err());
    assert_eq!(Addressing::default(), Addressing::Path);
}

#[test]
fn a_public_url_is_all_prefix_and_never_signed() {
    let c = RemoteConfig::public("https://cdn.example.com/x/snapshots/sha256-ab/snp_1").unwrap();
    assert_eq!(c.bucket, None);
    assert_eq!(c.prefix, "x/snapshots/sha256-ab/snp_1");
    assert_eq!(c.credentials, None);
    assert_eq!(c.store_id(), "https://cdn.example.com");
    assert!(RemoteConfig::public("file:///x").is_err());
}

#[test]
fn credentials_come_from_propels_names_then_aws_and_never_half() {
    let c = credentials_from(&env(&[
        ("PROPEL_REMOTE_ACCESS_KEY_ID", "pk"),
        ("PROPEL_REMOTE_SECRET_ACCESS_KEY", "ps"),
        ("AWS_ACCESS_KEY_ID", "ak"),
        ("AWS_SECRET_ACCESS_KEY", "as"),
    ]))
    .unwrap()
    .unwrap();
    assert_eq!((c.access_key_id.as_str(), c.session_token), ("pk", None));
    let c = credentials_from(&env(&[
        ("AWS_ACCESS_KEY_ID", "ak"),
        ("AWS_SECRET_ACCESS_KEY", "as"),
        ("AWS_SESSION_TOKEN", "tok"),
    ]))
    .unwrap()
    .unwrap();
    assert_eq!(
        (c.access_key_id.as_str(), c.session_token.as_deref()),
        ("ak", Some("tok"))
    );
    assert_eq!(credentials_from(&env(&[])).unwrap(), None);
    assert_eq!(
        credentials_from(&env(&[("PROPEL_REMOTE_ACCESS_KEY_ID", "")])).unwrap(),
        None,
        "empty is unset"
    );
    let e = credentials_from(&env(&[("PROPEL_REMOTE_ACCESS_KEY_ID", "pk")])).unwrap_err();
    assert!(e.to_string().contains("PROPEL_REMOTE_SECRET_ACCESS_KEY"), "{e}");
    assert!(credentials_from(&env(&[("AWS_SECRET_ACCESS_KEY", "as")])).is_err());
}

#[test]
fn from_env_takes_the_region_from_the_flag_then_the_environment() {
    let e = env(&[
        ("PROPEL_REMOTE_REGION", "eu-central-1"),
        ("AWS_REGION", "us-west-2"),
        ("AWS_ACCESS_KEY_ID", "ak"),
        ("AWS_SECRET_ACCESS_KEY", "as"),
    ]);
    let c = RemoteConfig::from_env("https://h/b", Addressing::Path, None, &e).unwrap();
    assert_eq!(c.region, "eu-central-1");
    assert!(c.credentials.is_some());
    let c = RemoteConfig::from_env("https://h/b", Addressing::Path, Some("auto"), &e).unwrap();
    assert_eq!(c.region, "auto");
    let c = RemoteConfig::from_env(
        "https://h/b",
        Addressing::Path,
        None,
        &env(&[("AWS_REGION", "ap-south-1")]),
    )
    .unwrap();
    assert_eq!((c.region.as_str(), c.credentials), ("ap-south-1", None));
}

#[test]
fn debug_never_shows_a_secret() {
    let c = RemoteConfig::parse(
        "https://h/b",
        Addressing::Path,
        None,
        Some(Credentials {
            access_key_id: "AKID".into(),
            secret_access_key: "very-secret".into(),
            session_token: Some("token-secret".into()),
        }),
    )
    .unwrap();
    let d = format!("{c:?} {:?}", c.credentials.as_ref().unwrap());
    assert!(!d.contains("very-secret") && !d.contains("token-secret"), "{d}");
    assert!(d.contains("signed: true") && d.contains("AKID"), "{d}");
}

#[test]
fn store_errors_say_whether_a_retry_may_help() {
    let s = |status| StoreError::Status {
        key: "k".into(),
        status,
        body: String::new(),
    };
    assert!(!StoreError::NotFound("k".into()).retryable());
    assert!(
        StoreError::Transport {
            key: "k".into(),
            message: "reset".into()
        }
        .retryable()
    );
    for (code, retry) in [
        (500, true),
        (503, true),
        (408, true),
        (429, true),
        (400, false),
        (403, false),
        (416, false),
    ] {
        assert_eq!(s(code).retryable(), retry, "{code}");
    }
    assert_eq!(s(403).to_string(), "k: HTTP 403");
    let e = s(503).store_failed("uploading mem.chunks");
    assert_eq!(e.code(), propel_proto::ErrorCode::RemoteStoreFailed);
    assert_eq!(
        e.to_string(),
        "remote store failed: uploading mem.chunks: k: HTTP 503"
    );
}

#[test]
fn the_layout_keys_snapshots_by_fingerprint_and_leases_by_snapshot_and_host() {
    let c = RemoteConfig::parse("https://h/b/pre", Addressing::Path, None, None).unwrap();
    let fp = Digest([0xab; 32]);
    let id = "snp_01JF7Q3XKZ8T2M4N6P8R0S2V4W";
    assert_eq!(
        snapshot_prefix(&c, &fp, id),
        format!("pre/snapshots/sha256-{}/{id}", "ab".repeat(32))
    );
    assert_eq!(lease_prefix(&c, id), format!("pre/leases/{id}/"));
    assert_eq!(lease_key(&c, id, "h_00"), format!("pre/leases/{id}/h_00"));
    assert_eq!(
        OBJECTS.last(),
        Some(&crate::store::MANIFEST),
        "the manifest goes last"
    );
}

#[test]
fn put_bytes_sends_the_bodys_hash() {
    let m = MemStore::new();
    put_bytes(&m, "a", b"xyz").unwrap();
    assert_eq!(m.object("a").as_deref(), Some(&b"xyz"[..]));
}

#[test]
fn listing_groups_objects_by_snapshot_and_ignores_strangers() {
    let c = RemoteConfig::parse("https://h/b/pre", Addressing::Path, None, None).unwrap();
    let m = MemStore::new();
    let now = jiff::Timestamp::now();
    let a = "snp_01JF7Q3XKZ8T2M4N6P8R0S2V4W";
    let b = "snp_01JF7Q3XKZ8T2M4N6P8R0S2V4X";
    let fp = format!("sha256-{}", "ab".repeat(32));
    for (k, n) in [
        (format!("pre/snapshots/{fp}/{a}/manifest.json"), 10),
        (format!("pre/snapshots/{fp}/{a}/vmstate"), 100),
        (format!("pre/snapshots/{fp}/{b}/vmstate"), 7),
        (format!("pre/snapshots/{fp}/not-an-id/vmstate"), 1),
        (format!("pre/snapshots/{fp}/{a}/nested/x"), 1),
        (format!("pre/snapshots/{fp}/{a}/"), 1),
        ("pre/snapshots/stray".to_owned(), 1),
        (format!("pre/leases/{a}/h_00"), 1),
        (format!("other/snapshots/{fp}/{a}/vmstate"), 1),
    ] {
        m.insert(&k, &vec![0; n], now);
    }
    let l = list_snapshots(&c, &m).unwrap();
    assert_eq!(l.len(), 2);
    assert_eq!((l[0].id.as_str(), l[0].rel.clone()), (a, format!("{fp}/{a}")));
    assert_eq!(l[0].prefix, format!("pre/snapshots/{fp}/{a}"));
    assert!(l[0].has("manifest.json") && l[0].has("vmstate") && !l[0].has("mem.chunks"));
    assert_eq!(l[0].bytes(), 110);
    assert!(!l[1].has("manifest.json"));
    m.set_outage(true);
    assert!(list_snapshots(&c, &m).is_err());
}

// Remote tiers are the Linux daemon's (`/dev/urandom`).
#[cfg(unix)]
#[test]
fn a_host_id_is_made_once_and_kept() {
    let d = tempfile::tempdir().unwrap();
    let home = d.path().join("home");
    let id = host_id(&home).unwrap();
    assert!(is_host_id(&id), "{id}");
    assert_eq!(host_id(&home).unwrap(), id, "stable across restarts");
    std::fs::write(home.join(HOST_ID_FILE), "garbage\n").unwrap();
    let again = host_id(&home).unwrap();
    assert!(is_host_id(&again) && again != "garbage");
    for bad in [
        "h_",
        "h_0123456789abcdeg",
        "x_0123456789abcdef",
        "h_0123456789abcdef0",
    ] {
        assert!(!is_host_id(bad), "{bad}");
    }
}
