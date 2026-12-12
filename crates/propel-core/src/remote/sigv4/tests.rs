//! The vectors are AWS's own, from the S3 SigV4 documentation ("Examples: signature
//! calculations", examplebucket, 20130524) and the SigV4 test suite (`get-vanilla`), and
//! RFC 4231's for HMAC-SHA256: a signer that matches them signs as S3 and R2 verify.

use super::*;

fn s3_doc_creds() -> Credentials {
    Credentials {
        access_key_id: "AKIAIOSFODNN7EXAMPLE".into(),
        secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
        session_token: None,
    }
}

fn auth(h: &[(String, String)]) -> &str {
    &h.iter().find(|(k, _)| k == "authorization").unwrap().1
}

fn signature(h: &[(String, String)]) -> &str {
    auth(h).rsplit("Signature=").next().unwrap()
}

#[test]
fn hmac_matches_rfc_4231() {
    // Test case 1.
    assert_eq!(
        hex::encode(hmac(&[0x0b; 20], b"Hi There")),
        "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
    );
    // Test case 6: a key longer than the block is hashed first.
    assert_eq!(
        hex::encode(hmac(
            &[0xaa; 131],
            b"Test Using Larger Than Block-Size Key - Hash Key First"
        )),
        "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
    );
}

#[test]
fn signs_the_s3_documentation_get_object_with_a_range() {
    let h = sign(
        &s3_doc_creds(),
        "us-east-1",
        "s3",
        "20130524T000000Z",
        &Request {
            method: "GET",
            host: "examplebucket.s3.amazonaws.com",
            path: &encode_path("/test.txt"),
            query: &[],
            headers: &[("Range".into(), "bytes=0-9".into())],
            payload_sha256: EMPTY_SHA256,
        },
    );
    assert_eq!(
        auth(&h),
        "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, \
         SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, \
         Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
    );
    // The x-amz headers to send with it; the Range header itself is the caller's.
    let names: Vec<&str> = h.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(names, ["x-amz-content-sha256", "x-amz-date", "authorization"]);
}

#[test]
fn signs_the_s3_documentation_put_object() {
    let body = b"Welcome to Amazon S3.";
    let sha = hex::encode(Sha256::digest(body));
    assert_eq!(
        sha,
        "44ce7dd67c959e0d3524ffac1771dfbba87d2b6b4b4e99e42034a8b803f8b072"
    );
    let h = sign(
        &s3_doc_creds(),
        "us-east-1",
        "s3",
        "20130524T000000Z",
        &Request {
            method: "PUT",
            host: "examplebucket.s3.amazonaws.com",
            path: &encode_path("/test$file.text"),
            query: &[],
            headers: &[
                ("Date".into(), "Fri, 24 May 2013 00:00:00 GMT".into()),
                ("x-amz-storage-class".into(), "REDUCED_REDUNDANCY".into()),
            ],
            payload_sha256: &sha,
        },
    );
    assert_eq!(
        signature(&h),
        "98ad721746da40c64f1a55b78f14c238d841ea1380cd77a1b5971af0ece108bd"
    );
    assert!(auth(&h).contains("SignedHeaders=date;host;x-amz-content-sha256;x-amz-date;x-amz-storage-class"));
}

#[test]
fn signs_the_s3_documentation_list_objects() {
    let q = [
        ("max-keys".to_owned(), "2".to_owned()),
        ("prefix".to_owned(), "J".to_owned()),
    ];
    let h = sign(
        &s3_doc_creds(),
        "us-east-1",
        "s3",
        "20130524T000000Z",
        &Request {
            method: "GET",
            host: "examplebucket.s3.amazonaws.com",
            path: "/",
            query: &q,
            headers: &[],
            payload_sha256: EMPTY_SHA256,
        },
    );
    assert_eq!(
        signature(&h),
        "34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7"
    );
}

#[test]
fn derives_the_sigv4_documentation_signing_key() {
    let creds = Credentials {
        access_key_id: "AKIDEXAMPLE".into(),
        secret_access_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".into(),
        session_token: None,
    };
    // The suite signs no payload hash header; its canonical request has `x-amz-date` and `host`
    // only. Ours always adds `x-amz-content-sha256` (S3 requires it), so the suite's signature
    // can't come out: check the signing key derivation against the SigV4 documentation's
    // ("Deriving a signing key", the same secret and date, service `iam`).
    let k_date = hmac(b"AWS4wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY", b"20150830");
    let k_signing = hmac(&hmac(&hmac(&k_date, b"us-east-1"), b"iam"), b"aws4_request");
    assert_eq!(
        hex::encode(k_signing),
        "c4afb1cc5771d871763a393e44b703571b55cc28424d1a5e86da6ed3c154a4b9"
    );
    let h = sign(
        &creds,
        "us-east-1",
        "service",
        "20150830T123600Z",
        &Request {
            method: "GET",
            host: "example.amazonaws.com",
            path: "/",
            query: &[],
            headers: &[],
            payload_sha256: EMPTY_SHA256,
        },
    );
    assert!(
        auth(&h)
            .starts_with("AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, ")
    );
}

#[test]
fn a_session_token_is_sent_and_signed() {
    let mut c = s3_doc_creds();
    c.session_token = Some("tok/en".into());
    let h = sign(
        &c,
        "auto",
        "s3",
        "20261212T010203Z",
        &Request {
            method: "HEAD",
            host: "acct.r2.cloudflarestorage.com",
            path: "/b/k",
            query: &[],
            headers: &[],
            payload_sha256: EMPTY_SHA256,
        },
    );
    assert!(
        h.iter()
            .any(|(k, v)| k == "x-amz-security-token" && v == "tok/en")
    );
    assert!(auth(&h).contains("SignedHeaders=host;x-amz-content-sha256;x-amz-date;x-amz-security-token,"));
    assert!(auth(&h).contains("/20261212/auto/s3/aws4_request"));
}

#[test]
fn encoding_keeps_unreserved_bytes_and_slashes_only_in_paths() {
    assert_eq!(encode_path("/a b/c+d~e_f.g-h/ü"), "/a%20b/c%2Bd~e_f.g-h/%C3%BC");
    assert_eq!(encode("a/b=c", false), "a%2Fb%3Dc");
    let q = [
        ("prefix".to_owned(), "p/snapshots/".to_owned()),
        ("list-type".to_owned(), "2".to_owned()),
        ("continuation-token".to_owned(), "1YF+K=".to_owned()),
    ];
    assert_eq!(
        canonical_query(&q),
        "continuation-token=1YF%2BK%3D&list-type=2&prefix=p%2Fsnapshots%2F"
    );
    assert_eq!(canonical_query(&[]), "");
}

#[test]
fn amz_dates_are_basic_iso_8601_utc() {
    let t: jiff::Timestamp = "2013-05-24T00:00:00Z".parse().unwrap();
    assert_eq!(amz_date(t), "20130524T000000Z");
}
