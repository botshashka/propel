use super::*;
use crate::assets::download::tests::{Fake, Reply, http, ok, status};

/// Captured verbatim (2026-12-09) from an anonymous `HEAD` of the pinned debian layer blob, and
/// from each registry's token endpoint. The token values are redacted (opaque bearer tokens);
/// every other byte is as served.
const HUB_CHALLENGE: &str =
    include_str!("../../../tests/golden/registry/dockerhub-blob-401.www-authenticate");
const ECR_CHALLENGE: &str =
    include_str!("../../../tests/golden/registry/ecr-public-blob-401.www-authenticate");
const HUB_TOKEN: &str = include_str!("../../../tests/golden/registry/dockerhub-token.json");
const ECR_TOKEN: &str = include_str!("../../../tests/golden/registry/ecr-public-token.json");

fn hub() -> RegistrySource {
    RegistrySource {
        registry: "https://registry-1.docker.io".into(),
        repository: "library/debian".into(),
    }
}

fn ecr() -> RegistrySource {
    RegistrySource {
        registry: "https://public.ecr.aws".into(),
        repository: "docker/library/debian".into(),
    }
}

#[test]
fn parses_real_docker_hub_challenge_and_token_response() {
    let c = parse_bearer_challenge(HUB_CHALLENGE).unwrap();
    assert_eq!(
        c,
        Challenge {
            realm: "https://auth.docker.io/token".into(),
            service: Some("registry.docker.io".into()),
            scope: Some("repository:library/debian:pull".into()),
        }
    );
    assert_eq!(
        c.token_url(),
        "https://auth.docker.io/token?service=registry.docker.io&scope=repository:library/debian:pull"
    );
    assert_eq!(
        parse_token(HUB_TOKEN.as_bytes()).unwrap(),
        "<redacted: opaque bearer token, 2698 chars>"
    );
}

#[test]
fn parses_real_ecr_public_challenge_and_token_response() {
    let c = parse_bearer_challenge(ECR_CHALLENGE).unwrap();
    assert_eq!(c.realm, "https://public.ecr.aws/token/");
    assert_eq!(
        c.token_url(),
        "https://public.ecr.aws/token/?service=public.ecr.aws&scope=aws"
    );
    assert_eq!(
        parse_token(ECR_TOKEN.as_bytes()).unwrap(),
        "<redacted: opaque bearer token, 1580 chars>"
    );
}

#[test]
fn challenge_and_token_edge_cases() {
    assert_eq!(parse_bearer_challenge("Basic realm=\"x\""), None);
    assert_eq!(
        parse_bearer_challenge("Bearer service=\"s\""),
        None,
        "realm is required"
    );
    assert_eq!(parse_bearer_challenge("Bearer realm=unquoted"), None);
    assert_eq!(parse_bearer_challenge("Bearer realm=\"open"), None);
    let c = parse_bearer_challenge(
        "bearer  scope=\"a b\", realm=\"https://t/x?v=1\",error=\"insufficient_scope\"",
    )
    .unwrap();
    assert_eq!(c.service, None);
    assert_eq!(c.token_url(), "https://t/x?v=1&scope=a%20b");
    let bare = Challenge {
        realm: "https://t".into(),
        service: None,
        scope: None,
    };
    assert_eq!(bare.token_url(), "https://t");

    assert_eq!(parse_token(br#"{"access_token":"a"}"#).unwrap(), "a");
    assert_eq!(parse_token(br#"{"token":"t","access_token":"a"}"#).unwrap(), "t");
    assert_eq!(
        parse_token(br#"{"token":""}"#).unwrap_err(),
        "token response has no token"
    );
    assert!(
        parse_token(b"<html>")
            .unwrap_err()
            .starts_with("token response: ")
    );
}

const LAYER: &[u8] = b"layer bytes";

fn digest() -> Digest {
    Digest::of(LAYER)
}

fn layer() -> Layer {
    Layer {
        digest: digest(),
        size: LAYER.len() as u64,
        media_type: "application/vnd.oci.image.layer.v1.tar+gzip".into(),
    }
}

/// Same length as [`LAYER`], other bytes.
fn tampered() -> Vec<u8> {
    vec![b'x'; LAYER.len()]
}

fn challenge_401() -> Reply {
    Reply::Ok(401, vec![("www-authenticate", HUB_CHALLENGE.to_owned())], vec![])
}

#[test]
fn pulls_anonymously_after_a_bearer_challenge() {
    let url = blob_url(&hub(), &digest());
    assert_eq!(
        url,
        format!(
            "https://registry-1.docker.io/v2/library/debian/blobs/{}",
            digest()
        )
    );
    let token_url =
        "https://auth.docker.io/token?service=registry.docker.io&scope=repository:library/debian:pull";
    let t = Fake::with(vec![
        (url.clone(), vec![challenge_401(), ok(LAYER)]),
        (token_url.into(), vec![ok(br#"{"token":"tok"}"#)]),
    ]);
    let d = tempfile::tempdir().unwrap();
    let dst = d.path().join("layer");
    assert_eq!(
        fetch_blob(&http(t.clone()), &[hub()], &layer(), &dst).unwrap(),
        LAYER.len() as u64
    );
    assert_eq!(std::fs::read(&dst).unwrap(), LAYER);
    let log = t.log.lock().unwrap();
    assert_eq!(log.len(), 3);
    assert!(log[0].1.is_empty());
    assert_eq!(log[2].1, [("Authorization".to_owned(), "Bearer tok".to_owned())]);
}

#[test]
fn falls_through_to_the_mirror_when_a_registry_is_unavailable() {
    let t = Fake::with(vec![
        (blob_url(&hub(), &digest()), vec![status(429)]),
        (blob_url(&ecr(), &digest()), vec![ok(LAYER)]),
    ]);
    let d = tempfile::tempdir().unwrap();
    crate::assets::download::tests::slept();
    fetch_blob(&http(t.clone()), &[hub(), ecr()], &layer(), &d.path().join("l")).unwrap();
    assert_eq!(t.urls().len(), 6, "5 tries at Docker Hub, then the mirror");
}

#[test]
fn every_failure_mode_is_download_failed() {
    let url = blob_url(&hub(), &digest());
    let token_url =
        "https://auth.docker.io/token?service=registry.docker.io&scope=repository:library/debian:pull";
    let run = |routes: Vec<(String, Vec<Reply>)>| {
        let d = tempfile::tempdir().unwrap();
        crate::assets::download::tests::slept();
        fetch_blob(&http(Fake::with(routes)), &[hub()], &layer(), &d.path().join("l")).unwrap_err()
    };
    let cases: Vec<(crate::assets::download::tests::Routes, &str)> = vec![
        (vec![(url.clone(), vec![status(404)])], "HTTP 404"),
        (
            vec![(url.clone(), vec![status(401)])],
            "HTTP 401 without a Bearer challenge",
        ),
        (
            vec![(url.clone(), vec![status(503)])],
            "HTTP 503 after 5 attempts",
        ),
        (
            vec![
                (url.clone(), vec![challenge_401()]),
                (token_url.into(), vec![status(403)]),
            ],
            "token?service=registry.docker.io&scope=repository:library/debian:pull: HTTP 403",
        ),
        (
            vec![
                (url.clone(), vec![challenge_401()]),
                (token_url.into(), vec![status(500)]),
            ],
            "HTTP 500 after 5 attempts",
        ),
        (
            vec![
                (url.clone(), vec![challenge_401()]),
                (token_url.into(), vec![ok(b"{}")]),
            ],
            "token response has no token",
        ),
        (
            vec![
                (url.clone(), vec![challenge_401()]),
                (token_url.into(), vec![Reply::BrokenBody(vec![])]),
            ],
            "reset by peer",
        ),
        (
            vec![
                (url.clone(), vec![challenge_401(), status(403)]),
                (token_url.into(), vec![ok(br#"{"token":"t"}"#)]),
            ],
            "HTTP 403 with a token",
        ),
        (
            vec![
                (url.clone(), vec![challenge_401(), status(502)]),
                (token_url.into(), vec![ok(br#"{"token":"t"}"#)]),
            ],
            "HTTP 502 after 5 attempts",
        ),
    ];
    for (routes, want) in cases {
        let e = run(routes);
        assert_eq!(e.exit_code(), 10, "{e}");
        assert!(e.to_string().contains(want), "want {want:?} in {e}");
        assert!(e.to_string().contains("no registry served"), "{e}");
    }
}

#[test]
fn a_tampered_blob_fails_at_once_without_trying_the_mirror() {
    let t = Fake::with(vec![
        (blob_url(&hub(), &digest()), vec![ok(&tampered())]),
        (blob_url(&ecr(), &digest()), vec![ok(LAYER)]),
    ]);
    let d = tempfile::tempdir().unwrap();
    let e = fetch_blob(&http(t.clone()), &[hub(), ecr()], &layer(), &d.path().join("l")).unwrap_err();
    assert_eq!(e.exit_code(), 10);
    assert!(e.to_string().contains("sha256 mismatch"), "{e}");
    assert_eq!(t.urls().len(), 1);
    // And the authenticated path verifies too.
    let token_url =
        "https://auth.docker.io/token?service=registry.docker.io&scope=repository:library/debian:pull";
    let t = Fake::with(vec![
        (
            blob_url(&hub(), &digest()),
            vec![challenge_401(), ok(&tampered())],
        ),
        (token_url.into(), vec![ok(br#"{"token":"t"}"#)]),
    ]);
    let e = fetch_blob(&http(t), &[hub()], &layer(), &d.path().join("l")).unwrap_err();
    assert!(e.to_string().contains("sha256 mismatch"), "{e}");
    let e = fetch_blob(&http(Fake::with(vec![])), &[], &layer(), &d.path().join("l")).unwrap_err();
    assert!(e.to_string().contains("no registry served"), "{e}");
}

/// A body that keeps breaking off is retried, then the next registry serves the layer.
#[test]
fn a_body_that_breaks_off_is_retried_then_falls_through() {
    let half = LAYER[..LAYER.len() / 2].to_vec();
    let t = Fake::with(vec![
        (blob_url(&hub(), &digest()), vec![Reply::BrokenBody(half)]),
        (blob_url(&ecr(), &digest()), vec![ok(LAYER)]),
    ]);
    let d = tempfile::tempdir().unwrap();
    crate::assets::download::tests::slept();
    let dst = d.path().join("l");
    fetch_blob(&http(t.clone()), &[hub(), ecr()], &layer(), &dst).unwrap();
    assert_eq!(std::fs::read(&dst).unwrap(), LAYER);
    assert_eq!(t.urls().len(), 6, "5 broken tries at Docker Hub, then the mirror");
}

/// A registry can't make Propel store more than the layer's size, and a short or long body is
/// wrong bytes, not a flaky source.
#[test]
fn the_layer_size_bounds_what_is_read() {
    let mut long = LAYER.to_vec();
    long.extend(std::iter::repeat_n(0u8, 10 << 20));
    for (body, want) in [
        (
            long,
            format!("expected {} bytes, got more {}", LAYER.len(), LAYER.len() + 1),
        ),
        (LAYER[1..].to_vec(), format!("got only {}", LAYER.len() - 1)),
    ] {
        let t = Fake::with(vec![
            (blob_url(&hub(), &digest()), vec![ok(&body)]),
            (blob_url(&ecr(), &digest()), vec![ok(LAYER)]),
        ]);
        let d = tempfile::tempdir().unwrap();
        let e = fetch_blob(&http(t.clone()), &[hub(), ecr()], &layer(), &d.path().join("l")).unwrap_err();
        assert_eq!(e.exit_code(), 10);
        assert!(e.to_string().contains(&want), "want {want:?} in {e}");
        assert_eq!(t.urls().len(), 1, "wrong bytes never reach the mirror");
        assert_eq!(
            std::fs::read_dir(d.path()).unwrap().count(),
            0,
            "nothing left behind"
        );
    }
}
