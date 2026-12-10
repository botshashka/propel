Captured verbatim from a real `propel serve` daemon on a GitHub-hosted KVM runner (kvm-it run
48526069436): `instance.json` (`POST /v1/instances` 201), `health.json` (`GET /v1/health`),
`capacity-exhausted.json` (a 5th spawn over `--max-instances 4`, 503) and `in-use.json`
(`snapshots rm` of a snapshot a spawn holds, 409). The client tests parse these, not hand-written
shapes.
