# setup-propel

A composite GitHub Action that installs [Propel](../../../README.md) on a Linux runner with
`/dev/kvm` (GitHub's x64 `ubuntu-latest` has it) and leaves its daemon ready for later steps:

1. installs the host tools Propel runs (`e2fsprogs iproute2 iptables jq curl acl`, apt, 5 attempts
   over ~2.5 min; `conntrack` too when the runner's mirror has it, a warning otherwise);
2. installs `/usr/local/bin/propel` (and `ppl` → `propel`) from a release (verified against its
   `SHA256SUMS`, downloads retried on 429/5xx) or from `binary-path`;
3. runs `sudo propel setup --ci`: runtime assets (Firecracker, guest kernel, guest root
   filesystem), the `propel` group, the KVM udev rule, and systemd's `propel.socket`, which starts
   `propel.service` on the first request. The action sends that request, so the daemon is up and
   its API token exists when the action ends;
4. grants the runner user access to `/run/propel/propel.sock` and `/var/lib/propel/api-token`
   through POSIX ACLs (`grant-access`). `propel setup` adds the user to the `propel` group, but a
   group joined now only applies to new login sessions, and later steps of the job aren't;
5. exports the API token as `PROPEL_API_TOKEN`, masked in logs (`export-token`).

```yaml
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v5
      - uses: botshashka/propel/.github/actions/setup-propel@v0.1.0
        id: propel
        with:
          version: v0.1.0
      - run: propel build                          # ./propel.toml → snapshot (+ propel.lock)
      - run: propel spawn --json | jq .timings_ms  # load→SLP ~60–90 ms on GitHub runners
      # Or from any language: http://127.0.0.1:7171 with `Authorization: Bearer $PROPEL_API_TOKEN`.
```

Inside this repository the workflows install the binary they just built:
`uses: ./.github/actions/setup-propel` with `binary-path: ./propel`.

## Inputs

| input | default | |
|---|---|---|
| `version` | `latest` | release tag of `botshashka/propel` (`v0.1.0`), or `latest`; ignored with `binary-path` |
| `binary-path` | — | an already-built `propel` (from `cargo xtask dist`) to install instead |
| `install-deps` | `true` | apt-install the host tools |
| `run-setup` | `true` | `sudo propel setup --ci` and start the daemon |
| `grant-access` | `true` | ACLs for the runner user on the socket and the token |
| `export-token` | `true` | `PROPEL_API_TOKEN` for later steps (masked) |

## Outputs

| output | |
|---|---|
| `binary` | `/usr/local/bin/propel` |
| `version` | `propel version --json` `.version` |
| `build-id` | `propel version --json` `.build_id` |
| `assets-hash` | `propel setup --json` `.assets_hash` (empty without `run-setup`) |

## Notes

- Root commands: `ubuntu-latest` uses sudo-rs, which ignores `sudo -E`; pass variables
  explicitly (`sudo env X=… propel …`). Without `grant-access`, use `sudo propel …`, or
  `sg propel -c 'propel …'`.
- The ACL on the socket lasts as long as systemd's socket does: `propel.service` restarts keep
  it, `systemctl restart propel.socket` does not (re-run the action, or use `sudo`).
- Release assets this action expects: `propel-<target>` (`x86_64-unknown-linux-musl`,
  `aarch64-unknown-linux-musl`) and `SHA256SUMS` with a `sha256sum` line for each.
- `install.sh` is the download and install step on its own (`VERSION`, `BINARY_PATH`; for tests
  and mirrors `PROPEL_RELEASE_BASE` and `PROPEL_INSTALL_DIR`).

## License

This action (`action.yml`, `install.sh`, this README) is licensed under the
[Apache License, Version 2.0](../../../LICENSE-APACHE), like the other client-side pieces of
Propel; the Propel engine it installs is AGPL-3.0-only (see the repository README).
