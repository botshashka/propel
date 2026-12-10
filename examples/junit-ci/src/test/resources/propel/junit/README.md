Captured verbatim from real `propel serve` daemons on GitHub-hosted KVM runners:

- kvm-it run 48526069436: `instance.json` (`POST /v1/instances` 201), `health.json`
  (`GET /v1/health`), `capacity-exhausted.json` (a 5th spawn over `--max-instances 4`, 503) and
  `in-use.json` (`snapshots rm` of a snapshot a spawn holds, 409);
- kvm-acceptance run 48544930287: `exec-console.json` (`POST /v1/instances/{id}/exec` with
  `{"line":"list","idle_ms":500}`) and `slp-status.json` (Paper 26.3's Server List Ping status).

The client tests parse these, not hand-written shapes. The shell `exec` answer
(`{"status","stdout","stderr"}`) is written by hand in `PropelClientTest`: it is Propel's own
`ShellExecResponse`, whose wire form propel-proto's tests pin.
