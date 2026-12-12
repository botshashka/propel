Responses captured verbatim from Amazon S3 (`curl -sD` against the public `noaa-ghcn-pds`
bucket, path-style, anonymous): ListObjectsV2 with `max-keys` and a continuation token, a
`NoSuchKey` error and a `Range: bytes=0-9` GET. `remote::http`'s tests replay them through a local
HTTP server, so its parser and status handling are checked against S3's real shapes.
