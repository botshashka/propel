# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What This Is

Propel (`propel`, alias `ppl`) restores disposable Paper Minecraft servers from Firecracker
microVM snapshots. One static Rust binary is both the root daemon (`propel serve`: VMs, hugepages,
UFFD, network slots) and the CLI/HTTP client. `docs/v0.1-spec.md` is the authoritative spec and
milestone plan; §8 lists what each milestone must prove.

## Build & Test

```bash
cargo test --workspace                                   # all unit + CLI tests
cargo test -p propel-core recipe::                       # one module
cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings   # CI gates
PROPEL_UPDATE_GOLDEN=1 cargo test -p propel-core          # regenerate golden files (review the diff!)
cargo xtask agent [--check]                              # guard agent jar (pinned Temurin, reproducible)
cargo xtask dist [--target TRIPLE]                       # static guest init embedded into propel
```

## Architecture

- **`propel-proto`** — wire types only (serde + serde_json + hex), because it compiles into the
  static guest init. vsock port 53 STEP line codec, port 52 control NDJSON, HTTP API v1 DTOs, and
  `ErrorCode` with its HTTP status / CLI exit-code mapping. Types embedding core schemas are
  generic (`Snapshot<M>`, `CreateSnapshotRequest<R>`), so proto never depends on core.
- **`propel-core`** — domain model. `recipe` (strict `propel.toml`), `resolved` (`recipe_hash` =
  sha256 of RFC 8785 JCS of the resolved recipe), `lock` (`propel.lock`), `manifest`
  (`propel.snapshot/v1`), `eligibility` (restore truth table), `chunks` (`propel.chunks/v1`),
  `error::PropelError`. `build.rs` verifies `guest/propel-guard-agent.jar` against
  `guest/agent/SHA256` and embeds it, plus `PROPEL_GUEST_INIT` (zero-byte stub when unset).
  Host side: `probe` (pure `classify` over `HostFacts`; `probe/linux.rs` collects them: KVM
  ioctls, CPUID incl. Hyper-V leaf 0x40000004, DMI, hugepage trial, userfaultfd), `backing`
  (pure `decide`: auto → hugetlb-2m → uffd-4k → refuse; never a silent 4 KiB file backing),
  `assets` (embedded `assets.lock.toml` → `AssetPlan` → `assets_hash`; `LocalBuildProvider`
  downloads with retry + sha256, pulls the OCI base, builds the rootfs with `mke2fs -d`),
  `setup` (group, udev rule, systemd units through a `Runner`), `doctor` (checks → report).
- **`propel-cli`** — clap tree in `cli.rs`; `lib.rs::run` is the whole program with injected
  stdout/stderr, so CLI tests run in-process. `ctx.rs::Ctx` injects the machine (probe,
  `$PROPEL_HOME`, sysroot, runner, HTTP transport, payload, provider); `host.rs` renders
  `doctor` / `setup`. `PROPEL_FAKE_PROBE=<json>` replaces the probe (golden files in
  `propel-core/tests/golden/fake-probe/`, `PROPEL_UPDATE_GOLDEN=1` regenerates them).
- **`propel-guest-init`** — guest PID 1, std + libc only (no async runtime).
- **`xtask`** — `agent` (reproducible jar) and `dist` (guest init + propel).

## Invariants

- **Guard agent sources are byte-identical to Gate B** (`guest/agent/GATE-B.sha256`, checked by
  `xtask agent`). Changing them reopens Gate B.
- **Manifests are forward-compatible:** unknown fields are preserved (`extra`), and v0.2 enum
  values (`lifecycle`, `disk_mode`, `boot_memory`, `state`) parse as `Other(..)` and make a
  snapshot ineligible (`unsupported_snapshot`) — never a parse error, never misread.
- **Recipes are strict:** `deny_unknown_fields` everywhere; `eula` is required and never implied.
- **Identity hashes go through `jcs`**, which refuses integers beyond 2^53.
- **A VM is never resumed in place:** pause → snapshot → kill. The string for Firecracker's
  in-place resume state must not appear in the codebase.
- **Runtime inputs are pinned by sha256** in `assets/assets.lock.toml`, and a mismatch is
  `download_failed` (exit 10) with the file discarded. Changing any pin, the guest payload or
  `rootfs_build` changes `assets_hash`, which invalidates every snapshot built on the old one.
- **`--memory-backing file-4k` is refused on `hyperv-nested` and `apple-vz-nested`**: 4 KiB
  copy-on-write there turns into remote TLB flushes (10–44 s stalls) [CF].
- **Every error is a `PropelError`** with a stable `ErrorCode`; the exit code and HTTP status
  come from the code, never ad hoc.

## Public-Repo Privacy Hygiene

This repository and its full history are public. Tracked files and commits must never contain:

- local home directories — a macOS `Users` home, a real Linux home, or a Windows `C:\Users` home
  (generic test fixtures such as `/home/u` are fine);
- real names or personal email addresses — commits are authored as
  `botshashka <65119511+botshashka@users.noreply.github.com>` (repo-local `git config`);
- references to private notes or unpublished research by path or filename (cite results inline
  instead, e.g. "[CF] 44–100 ms").

CI's `privacy` job runs `scripts/privacy-check.sh` over every tracked file and fails on these
patterns; run it before you commit.

## Commit Convention

Use [Conventional Commits](https://www.conventionalcommits.org/). Format: `<type>: <description>`

Types: `feat`, `fix`, `perf`, `refactor`, `docs`, `test`, `chore`, `ci`, `build`

## Testing Standards

**Aim for 100% coverage on every new module.** Don't declare a feature done until you've audited what's tested. Before claiming completion, walk every public function, every error branch, and every edge case and verify each is exercised by a test. If something isn't covered, either add a test or have a written reason why coverage isn't worth it (e.g. "thin Clikt wrapper around already-tested logic"). Coverage gaps are a defect, not a tradeoff to defer. The phrase "the tests cover the core" is a smell — list what's NOT covered and decide explicitly.

**External-API clients must be tested against captured real responses, not hand-rolled fixtures.** When testing code that parses output from an external service (Modrinth, Hangar, GitHub releases, Paper API, etc.), the JSON/XML/whatever fixture must come from a real `curl` against the live endpoint, pasted verbatim into the test. Hand-rolled "looks-about-right" fixtures test your assumptions in lockstep with your parser — both can be wrong in the same direction and the test will still pass. Real example: an early `ModrinthClient` parser required `hashes.sha256`, and every test fed it `{"sha256": "..."}` JSON and passed, while real Modrinth responses contain only `sha1` and `sha512` — the entire integration was broken in production despite green tests. Lock the real shape in with at least one golden test per external endpoint, named so it's obviously the source of truth (e.g. `parses real Modrinth response shape`). Hand-rolled fixtures are still fine for edge cases (missing fields, error responses) — but the happy path must be a real captured payload.
