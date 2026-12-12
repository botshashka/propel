# Recipe reference: `propel.toml` and `propel.lock`

A recipe (`propel.toml`) describes one Paper server: the server jar, plugins, files, an optional
world, the VM shape, the JVM, the guest network and how the snapshot is taken. `propel build`
resolves it into exact, hashed inputs. It records them in `propel.lock` next to the recipe,
bakes a server image and snapshots the running server.

Licensed under the Apache License, Version 2.0 (see ../LICENSE-APACHE).

- [Minimal recipe](#minimal-recipe)
- [Annotated example](#annotated-example)
- [Parsing rules](#parsing-rules)
- [Field reference](#field-reference)
- [Plugin shorthand](#plugin-shorthand)
- [Value syntax](#value-syntax)
- [Derived values and defaults](#derived-values-and-defaults)
- [How inputs are resolved](#how-inputs-are-resolved)
- [`propel.lock`](#propellock)
- [`recipe_hash`](#recipe_hash)
- [Bake cache and snapshot cache](#bake-cache-and-snapshot-cache)
- [`propel build` options](#propel-build-options)
- [`propel init`](#propel-init)

## Minimal recipe

```toml
[server]
type = "paper@26.3"
eula = true
```

This builds Paper 26.3 at its newest stable build. Every other field has a default.
`type = "paper@26.3#273"` pins build 273 instead.

## Annotated example

Every section and field, with the default or an example value:

```toml
schema = 1                      # must be 1 (the default)
name   = "lp-demo"              # default snapshot name; optional

[server]
type    = "paper@26.3#273"      # <software>@<version>[#<build>]; "paper@26.3": newest stable
sha256  = "2279e4e07120679c8847eee24565b37494b8189b7fd9f33767a3757f2f041364"  # optional pin
eula    = true                  # required; never implied

[server.properties]             # merged over online-mode=false, white-list=false, enable-rcon=false
"view-distance" = 6
"level-name"    = "world"       # the default; the [world] is extracted here

[[plugins]]                     # a Modrinth version
source  = "modrinth"
project = "luckperms"
version = "5.5.71"

[[plugins]]                     # a URL with its sha256
source = "url"
url    = "https://example.org/Foo-1.2.jar"
sha256 = "<64 lowercase hex: the jar's sha256>"

[[plugins]]                     # a local .jar, or a directory of *.jar
source = "path"
path   = "build/libs/my-plugin.jar"

[[files]]                       # copied into the server directory before the bake
src  = "test/LuckPerms/config.yml"
dest = "plugins/LuckPerms/config.yml"

[world]                         # optional
path = "fixtures/world"         # a directory, packed and extracted as <level-name>/

[vm]
memory_mib = 2048
vcpus      = 2
run_mib    = 768                # guest /run tmpfs cap (overlay upper layer + Paper log)
tmp_mib    = 256                # guest /tmp tmpfs cap

[java]
heap = "1G"                     # default: memory_mib / 2; sets -Xms and -Xmx
args = []                       # extra JVM flags, validated

[network]
ports  = [8123]                 # extra guest ports exposed (at most 19)
egress = "none"                 # "none" | "nat"
dns    = ["1.1.1.1"]            # used only when egress = "nat"

[snapshot]
ready      = "slp"              # "slp" | "log:<regex>"
warmup     = [ { line = "lp creategroup base", expect = "successfully created", timeout = "10s" } ]
settle     = "3s"
warmup_join = true              # default: on unless online-mode or white-list is on
prep       = true
max_age    = "7d"
debug_exec = true
```

The repository has real recipes in `examples/junit-ci/propel.toml`,
`examples/api-demo/propel.toml` and `tests/it/propel.toml`.

## Parsing rules

**Strict keys.** Every table rejects unknown keys (`deny_unknown_fields`), including the top level,
`[server]`, each `[[plugins]]` entry, `[[files]]`, `[world]`, `[vm]`, `[java]`, `[network]`,
`[snapshot]` and each warmup step. A typo is an error, never a key that is silently ignored:

```text
$ propel build
error[recipe_invalid]: invalid recipe ./propel.toml: unknown field `settel`, expected one of `ready`, `warmup`, `settle`, `prep`, `max_age`, `debug_exec`, `warmup_join` (at byte 99)
```

A recipe that uses a [shorthand form](#plugin-shorthand) is rewritten before it is parsed. Its
errors therefore have no `(at byte N)`, but they still name the field.

**Every recipe problem is `recipe_invalid`**, with exit code 2 (HTTP 422 from the API). Parse
errors stop at the first problem. Validation collects every problem and reports them all at once:

```text
error[recipe_invalid]: invalid recipe ./propel.toml: java.args[0] "-Xmx2G": set the heap with java.heap (Propel sets -Xms = -Xmx); ...
  - java.args[0] "-Xmx2G": set the heap with java.heap (Propel sets -Xms = -Xmx)
  - java.args[1] "-XX:+UseZGC": ZGC is not supported in v0.1 (OOM at -Xmx3G in 4 GiB, 2x G1 MSPT); use the default G1
  - network.ports: 25565 is not allowed (the game port is always exposed)
```

**The EULA is never implied.** If `[server]` has no `eula` key, parsing fails with:

```text
server.eula: missing — Propel never implies the Minecraft EULA; accept it (https://aka.ms/MinecraftEULA) by adding `eula = true` under [server]
```

`eula = false` parses, and `propel init` writes it unless you pass `--accept-eula`. `propel build`
refuses it (`server.eula: must be true …`) and reports that problem first. Accepting the EULA is
what lets Propel write `eula=true` into the server directory.

`propel build` checks all of this on the client before it contacts the daemon. It also checks that
every `path` plugin exists and that `--name` is valid.

## Field reference

All relative paths in a recipe (`plugins[].path`, `files[].src`, `world.path`) are relative to the
directory that holds `propel.toml`. They must stay inside it. Lexically, a path may not be absolute
and may not contain `..`. After symlinks are resolved, a path that leads outside the directory is
also refused (`… resolves to … through a symlink, outside the recipe directory; copy it in`).

### Top level

| Key | Type | Default | Rules |
|---|---|---|---|
| `schema` | integer | `1` | Must be `1`. |
| `name` | string | none | The default snapshot name (`--name` overrides it). Must match `[a-z0-9][a-z0-9._-]{0,62}` and must not start with `snp_`, the snapshot id prefix. Not part of `recipe_hash`. |
| `server` | table | required | See [`[server]`](#server). |
| `plugins` | array of tables | `[]` | See [`[[plugins]]`](#plugins). It also takes [strings](#plugin-shorthand). |
| `files` | array of tables | `[]` | See [`[[files]]`](#files). |
| `world` | table | none | See [`[world]`](#world). |
| `vm` | table | defaults | See [`[vm]`](#vm). |
| `java` | table | defaults | See [`[java]`](#java). |
| `network` | table | defaults | See [`[network]`](#network). |
| `snapshot` | table | defaults | See [`[snapshot]`](#snapshot). |

### `[server]`

| Key | Type | Default | Rules |
|---|---|---|---|
| `type` | string | **required** | `"<software>@<version>"` or `"<software>@<version>#<build>"`; see below. |
| `sha256` | string | none | Optional pin: 64 lowercase hex characters. When set, the resolved Paper jar must have exactly this sha256. |
| `eula` | boolean | **required** | Must be present. `propel build` requires `true`. |
| `properties` | table | `{}` | `server.properties` entries; see below. |
| `plugins` | array | — | Shorthand: moved to the top-level `plugins`; see [Plugin shorthand](#plugin-shorthand). |

#### `type`

| Part | Rules |
|---|---|
| software | Before the `@`. v0.1 builds `paper` only: any other name parses but fails validation (`server.type: unknown server software "…" (supported: paper)`). |
| version | Between the `@` and any `#`: a Paper version as Fill names it, only `A-Z a-z 0-9 . _ -` (e.g. `26.3`, `1.21.11-rc3`). |
| build | After an optional `#`: an integer ≥ 1 (at most 2^32 − 1). Without it, the build is Fill's newest in the `STABLE` channel at resolution time (`propel.lock` then keeps it). |

| `type` | Paper | build |
|---|---|---|
| `"paper@26.3"` | 26.3 | the newest stable |
| `"paper@26.3#273"` | 26.3 | 273 |
| `"paper"`, `"paper@"`, `"@26.3"`, `"paper@26.3#"`, `"paper@26.3#0"`, `"paper@26.3#x"` | parse error (`recipe_invalid`), naming the missing or bad part |

The keys of earlier pre-releases, `paper = "26.3#273"` and the separate `version` and `build`,
are refused with the replacement spelled out:
`server.paper: no longer supported; the server is one string now: type = "paper@26.3#273"`.

#### `[server.properties]`

The values are merged over Propel's defaults: `online-mode = false`, `white-list = false` and
`enable-rcon = false`. Paper 26.3 ships `white-list=true`.

| Rule | Detail |
|---|---|
| Value types | Boolean, integer or string. A float, array, table or date is a parse error. |
| Integer range | \|n\| ≤ 2^53 − 1, because the resolved recipe is hashed with JCS. |
| `server-port` | Not allowed. The guest's game port is always 25565, and Propel writes `server-port=25565` itself. |
| `level-name` | Default `"world"`. Must be a single directory name: no `/`, not `.` or `..`, and not empty. It must not be one of `plugins`, `paper.jar`, `eula.txt`, `server.properties`, `bukkit.yml`, `.propel`, `logs`, `libraries`, `versions`, `cache` or `config`. |

The baked `server.properties` contains `server-port=25565` and then every merged property in
key order.

#### `bukkit.yml`

Unless a `[[files]]` entry brings its own `bukkit.yml`, the bake writes one that only turns off
the login throttle, and Paper fills in the rest of its defaults on the first start:

```yaml
settings:
  connection-throttle: -1
```

Bukkit's default throttle (4 s per IP) kicks the second of two logins from one address. Every
player of a Propel server comes from the same forwarder address, so with the default a reconnect
or a second player is kicked with `Connection throttled! Please wait before reconnecting.` A
recipe's own `bukkit.yml` replaces this file whole; a `[[files]]` destination inside
`bukkit.yml/` is refused. The default's sha256 is part of the resolved recipe (`defaults`), so a
Propel whose default differs never reuses a snapshot baked with another one.

### `[[plugins]]`

Each entry is tagged by `source`. The source decides which other keys are allowed, and no other
keys are accepted. Every plugin is installed as `plugins/<file name>`.

| `source` | Keys | Rules |
|---|---|---|
| `"modrinth"` | `project`, `version` (both required strings) | `project` is a Modrinth project id or slug: 1 to 64 characters from `A-Z a-z 0-9 _ -`. `version` is an exact version; see [Modrinth](#modrinth). Both must be non-empty. |
| `"url"` | `url`, `sha256` (both required) | `url` must start with `http://` or `https://`. Its last path segment, before any `?` or `#`, must be a jar file name made only of `A-Z a-z 0-9 . _ + -`, and that name is what the plugin is installed as. `sha256` is required: 64 lowercase hex characters, checked against the download. |
| `"path"` | `path` (required string) | A single `.jar` file, or a directory. For a directory, every `*.jar` directly inside it is included: not recursive, sorted by name, case-insensitive extension, hidden files skipped. A directory with no jars is an error, and so is a file that is not a `.jar`. |

Any other `source`, such as `"hangar"`, is a parse error.

### `[[files]]`

Files copied into the server directory before the bake, so plugins see them on the first start.

| Key | Type | Default | Rules |
|---|---|---|---|
| `src` | string | required | A regular file inside the recipe directory (not a directory). Non-empty. |
| `dest` | string | required | A relative path inside the server directory. It is normalized (`./a//b/` becomes `a/b`) before it is compared or hashed. It must not be empty, absolute, or contain `..`. It must not be `paper.jar`, `eula.txt`, `server.properties` or `.propel`, or lie under any of those. Two entries may not share a normalized `dest`. |

At resolution time, no two inputs may write the same path or write inside one another. For example,
a `[[files]]` entry cannot have the same `dest` as a plugin jar, cannot be named `plugins` while
plugins exist, and cannot lie inside the world directory.

### `[world]`

| Key | Type | Default | Rules |
|---|---|---|---|
| `path` | string | required | A directory inside the recipe directory, containing only regular files and directories (a symlink anywhere in it is refused). It is packed as a deterministic tar and extracted as `<level-name>/` in the server directory. |

The tar is deterministic: entries are in byte order of their relative paths, with mtime 0,
uid/gid 0 and no owner names. Directories get mode 0755. Files get 0755 if they are
owner-executable and 0644 otherwise. The same tree always yields the same bytes, so the world's
sha256 changes only when its content does.

### `[vm]`

| Key | Type | Default | Rules |
|---|---|---|---|
| `memory_mib` | integer | `2048` | Even, in 512..=262144. Guest memory, and the working set `--memory-backing auto` sizes for. |
| `vcpus` | integer | `2` | 1..=64. |
| `run_mib` | integer | `768` | ≥ 64. Size cap of the guest's `/run` tmpfs, which holds the overlay upper layer and the Paper log. |
| `tmp_mib` | integer | `256` | ≥ 16. Size cap of the guest's `/tmp` tmpfs. |

### `[java]`

| Key | Type | Default | Rules |
|---|---|---|---|
| `heap` | string | `memory_mib / 2` | A size such as `"1G"` or `"1536M"`; see [Sizes](#sizes). It sets both `-Xms` and `-Xmx`, and must be smaller than `vm.memory_mib`. |
| `args` | array of strings | `[]` | Extra JVM flags, appended after Propel's own. Validated as listed below. |

Each entry of `java.args` must start with `-`; it is then trimmed and refused if it matches one of these rules:

| Refused argument | Match | Reason given |
|---|---|---|
| anything not starting with `-` (an empty string, a leading space, a bare word) | checked before trimming | Not a JVM option: `java <args> -jar paper.jar` would read it as the main class. |
| `-XX:+UseZGC` | exact | ZGC is not supported in v0.1 (OOM at `-Xmx3G` in 4 GiB, 2x G1 MSPT); use the default G1. |
| `-XX:+AlwaysPreTouch` | exact | Pulls the whole heap back in on every restore. |
| `-XX:G1PeriodicGCInterval…` | prefix | Pulls the whole heap back in on wake. |
| `-Xms…`, `-Xmx…`, `-XX:MaxHeapSize=…`, `-XX:InitialHeapSize=…`, `-XX:MinHeapSize=…` | prefix | Set the heap with `java.heap` (Propel sets `-Xms` = `-Xmx`). |
| `-javaagent:…` whose value contains `propel-guard-agent` | prefix + substring | Propel always installs the guard agent; a second copy re-rewrites `java.util.Timer`. |
| `-Djava.security.properties=…` | prefix | Propel owns `java.security.properties` (the DNS cache TTL override). |
| `-XX:+UseSerialGC…`, `-XX:+UseParallelGC…`, `-XX:+UseShenandoahGC…` | prefix | Only G1 is measured for snapshot/restore in v0.1. |

Anything else is passed through unchanged. See
[Derived values and defaults](#derived-values-and-defaults) for the full argument list.

### `[network]`

| Key | Type | Default | Rules |
|---|---|---|---|
| `ports` | array of integers | `[]` | Extra guest ports to expose, in addition to the game port 25565, which is always exposed. At most 19 (each network slot pre-binds 20 host ports). Port 0 and 25565 are not allowed, and duplicates are refused. The daemon forwards them on `127.0.0.1` (TCP only in v0.1). |
| `egress` | `"none"` or `"nat"` | `"none"` | `none` gives an offline guest, whose resolver is a dead local nameserver that fails on the first try. `nat` routes outbound connections through the host. In either mode the guest can never open a connection to the host or to another slot. Any other value parses but fails validation. |
| `dns` | array of strings | `[]` | IPv4 addresses only (the guest network is IPv4-only); names and IPv6 addresses are refused. Used only when `egress = "nat"`, where an empty list means `["1.1.1.1"]`. With `egress = "none"` it is ignored and does not affect any hash. |

The bake boot always has egress, because Paperclip downloads the vanilla jar. It uses the recipe's
`dns`, or `1.1.1.1` and `8.8.8.8` if the recipe has none. The snapshot boot and every restore use
the recipe's `egress`.

### `[snapshot]`

| Key | Type | Default | Rules |
|---|---|---|---|
| `ready` | string | `"slp"` | When the snapshot boot counts as ready. `"slp"`: a real Server List Ping from the host succeeds. `"log:<regex>"`: a line of the Paper log (ANSI-stripped) matches the regex, which must be non-empty and valid Rust `regex` syntax. Both also require Paper's `Done (` line. The boot has 300 s to become ready. |
| `warmup` | array of tables | `[]` | Console commands run in order after ready; see below. |
| `settle` | duration | `"3s"` | How long to wait after the warmup (and the warmup join) and before `prep`. `"0s"` is allowed. |
| `warmup_join` | boolean | see rules | Logs a player in and through configuration once before the snapshot; see below. Default: on unless `online-mode` or `white-list` is `true`. `true` with `online-mode = true` is a validation error. |
| `prep` | boolean | `true` | Run `GC.run` and `drop_caches` in the guest before the pause. |
| `max_age` | duration | `"7d"` | The snapshot's lifetime. It expires at creation + `max_age`, and an expired snapshot is not eligible for restore. Must be at least `1m`. `--max-age` overrides it. |
| `debug_exec` | boolean | `true` | Enables the guest control channel's `exec` operation (a root shell in the guest, used by `propel exec --shell`). It is written into `launch.json`. |

Each `snapshot.warmup` entry:

| Key | Type | Default | Rules |
|---|---|---|---|
| `line` | string | required | One console line: not blank, no newline. |
| `expect` | string | none | A regex (Rust `regex` syntax) matched against the ANSI-stripped log lines the command produces. If nothing matches within `timeout`, the build fails with `expect_not_matched` (exit 4). Without `expect`, the step ends after 250 ms with no new log line, or at `timeout`. |
| `timeout` | duration | `"10s"` | Must be greater than 0. |

#### The warmup join

A virgin Paper's first login is slow: the login and configuration code runs interpreted, and the
first player pays for its class loading and JIT (5–6 s from the handshake to the first Play
packet on a CI runner). With `warmup_join` the build pays it instead, and every restore inherits
a JVM that has served a login. After the `warmup` commands, the host:

1. reads the server's protocol from a Server List Ping (never a hard-coded one); a server older
   than Minecraft 1.20.5 (protocol 766) has no configuration phase to warm, so the join is
   skipped with a progress note;
2. logs in as the offline player `PropelWarmup`: Handshake → Login Start → Set Compression →
   Login Success → Login Acknowledged → configuration (Known Packs echoed, a server resource
   pack (`resource-pack`) reported loaded without downloading it, keep-alives and pings
   answered, cookie requests declined, a code of conduct accepted) → Finish Configuration, at
   which it closes the connection **without** acknowledging it, so the player never enters
   Play. The whole join has 20 s;
3. asks the guest to delete anything a player could have left: `<uuid>.dat` and `.dat_old` in
   `<level-name>/players/data/`, `<uuid>.json` in `players/stats/` and `players/advancements/`
   (Paper 26.3's layout; the older `playerdata/`, `stats/` and `advancements/` too), and the
   player's entry in `usercache.json`. On Paper there is nothing to delete (see below); the
   scrub is cheap and stays as a defence for servers whose behaviour was not measured;

and then settles and preps as usual. Nothing waits for a log line: Paper logs no `joined the
game` or `left the game` for this join.

Stopping at Finish Configuration keeps nearly all of the warmup. Measured on Paper 26.3 (build
273), a restored instance's first join, from its Server List Ping to Play, takes ~3.9 s with no
warmup join, ~0.49 s with this one, and ~0.38 s after a full join into Play: ~97 % of the
speedup. Only the configuration → Play transition (~100–135 ms) is left unwarmed. In exchange,
Paper never places the player: no `PlayerJoinEvent` or `PlayerQuitEvent`, no files under
`<level-name>/players/{data,stats,advancements}/`, and `usercache.json` stays `[]`, even after a
graceful stop. Paper logs only two lines for it:

```
UUID of player PropelWarmup is eb5abcb6-ece6-3229-9839-f210e856f29f
PropelWarmup (/…) lost connection: Disconnected
```

The events Paper fires before a player is placed still fire, so plugins listening to them see
`PropelWarmup` once at build time: `AsyncPlayerPreLoginEvent`, the legacy `PlayerLoginEvent`, the
configuration-phase events and `AsyncPlayerSpawnLocationEvent`.

A kick, a timeout or a failed scrub fails the build with `boot_failed` and the log since the
join; `warmup_join = false` builds without it.
The join is an offline login, so an `online-mode` server refuses it, and a white-list would kick
it: both turn the default off. `warmup_join = true` with `white-list = true` is accepted, but the
build then fails unless the whitelist admits the player: bring a `whitelist.json` through
`[[files]]` that lists `PropelWarmup` with its offline UUID,
`eb5abcb6-ece6-3229-9839-f210e856f29f`.

## Plugin shorthand

The shorthand is rewritten into the full schema before parsing. Validation, `recipe_hash` and the
lock all see the same structure, so a shorthand recipe and its full form hash identically.

`plugins` can be given as a list under `[server]` or at the top level, but not both. Each string
entry is expanded:

| String | Becomes |
|---|---|
| `"modrinth:<project>@<version>"` | `{ source = "modrinth", project, version }`; the split is at the first `@`, and both parts must be non-empty. |
| `"http://…"` or `"https://…"` | Refused: a URL plugin needs its sha256, so use a `[[plugins]]` table with `source = "url"`. |
| `"<scheme>:…"` (a scheme of two or more characters, e.g. `hangar:`) | Refused as an unknown source. |
| anything else (non-blank) | `{ source = "path", path = "…" }`. A single-letter prefix such as `C:x.jar` counts as a path. |

Strings and inline tables can be mixed in one top-level array:

```toml
plugins = ["./plugins", "modrinth:luckperms@5.5.71",
           { source = "url", url = "https://example.org/Foo-1.2.jar", sha256 = "<64 hex>" }]

[server]
type = "paper@26.3#273"
eula = true
```

## Value syntax

### Durations

`settle`, `max_age`, `warmup[].timeout` and `--max-age` take a string made of one or more
`<integer><unit>` parts. The units are `d`, `h`, `m`, `s` and `ms`. Parts must be in descending
order with no repeated unit, and there are no spaces, signs or fractions.

| Valid | Invalid |
|---|---|
| `"250ms"`, `"20s"`, `"90s"`, `"1m30s"`, `"7d"`, `"1d2h3m4s5ms"`, `"0s"` | `"10"`, `"1.5s"`, `"-1s"`, `"1s1m"`, `"1s1s"`, `" 1s"`, `20` (not a string) |

Durations are stored in milliseconds and must not exceed 2^53 − 1 ms (`… is too long`).
Different spellings of the same duration (`"90s"` and `"1m30s"`) are the same value and hash the
same.

### Sizes

`java.heap` is a string: a positive integer followed by `G` or `M` (either case), e.g. `"1G"`,
`"1536M"`, `"512m"`. A bare number (`"1024"`), `"0G"`, `"1T"` or a size beyond 2^32 − 1 MiB is
refused. It is stored in MiB, so `"1G"` and `"1024M"` are the same value.

### Digests

Fields named `sha256` take 64 lowercase hex characters. `sha512` in the lock takes 128.
`recipe_hash` is written `sha256:<64 lowercase hex>`.

## Derived values and defaults

| Value | Derived as |
|---|---|
| Heap | `java.heap`, or `vm.memory_mib / 2` (integer division). The default recipe gets a 1 GiB heap in a 2 GiB guest. |
| JVM arguments | `-Xms<heap> -Xmx<heap> -XX:+UseG1GC -javaagent:/opt/propel/propel-guard-agent.jar -Dsun.net.inetaddr.ttl=0 -Djava.security.properties=/opt/propel/java.security.override`, then `java.args`. The heap is written in the largest exact unit (`1G`, `1536M`). |
| Server command | `java <args> -jar paper.jar --nogui` in the server directory. |
| `server.properties` | Propel's defaults merged with `[server.properties]`, plus `server-port=25565`. |
| `eula.txt` | `eula=true`. |
| `bukkit.yml` | The [default](#bukkityml) (`connection-throttle: -1`) unless a `[[files]]` entry brings one. |
| `snapshot.warmup_join` | On unless `online-mode` or `white-list` is `true` (Paper's reading: `true` in any case, after leading whitespace). |
| `dns` | `["1.1.1.1"]` for `egress = "nat"` without `dns`; empty for `egress = "none"`. |
| World location | `<level-name>/`, default `world/`. |

The baked server image carries `.propel/launch.json` (schema `propel.launch/v1`), which guest init
reads at boot. It contains the full JVM argument list, the jar (`paper.jar`) and its arguments
(`--nogui`), the network (`egress` and the IPv4 `dns` list), `vm.run_mib` / `vm.tmp_mib`, and
`debug_exec`.

## How inputs are resolved

`propel build` turns every input into a content-addressed blob verified by sha256.

| Input | Resolution |
|---|---|
| Paper | PaperMC Fill v3. A pinned build is fetched directly. A version without `#<build>` takes the newest build in the `STABLE` channel; if the version has none yet, the error tells you to pin one (`type = "paper@<v>#<build>"`). The jar is verified against Fill's sha256 and, if set, against `server.sha256`. |
| Modrinth | Modrinth v2, filtered to the loaders `paper`, `bukkit`, `spigot`, `folia` and `purpur`. See [Modrinth](#modrinth). |
| URL | Downloaded and checked against the recipe's `sha256`. |
| Path, files, world | Hashed from the local tree on every build. The client hashes them, uploads only the blobs the daemon lacks (it asks with `HEAD /v1/blobs/…` first), and sends their digests with the request. The daemon never reads your directory. |

Downloads are retried. A digest mismatch is `download_failed` (exit 10), and the file is
discarded. A Paper version or build that Fill does not have, or a Modrinth project or version that
does not exist, is `recipe_invalid`.

### Modrinth

`version` is matched against the project's versions for the server loaders. An exact
`version_number` or version id match wins. Otherwise a leading `v` and a `-<loader>` or
`+<loader>` suffix are ignored, so `5.5.71` matches LuckPerms' `v5.5.71-bukkit`. The match must be
unique: zero matches list the newest versions, and several are reported as ambiguous. The version's
primary file, or its only file, must be a `.jar`. It is verified by size and sha512, because
Modrinth publishes no sha256. Propel computes the sha256 on download and records both digests in
the lock.

## `propel.lock`

`propel build` writes `propel.lock` in the same directory as the recipe. It records exactly what
resolution found, so the same inputs, and the same `recipe_hash`, can be rebuilt without asking
Fill or Modrinth again. Commit it.

This lock is real. It is for a recipe with `type = "paper@26.3#273"` and
`plugins = ["modrinth:luckperms@5.5.71"]`:

```toml
# Generated by `propel build`. Do not edit; commit it for reproducible builds.
version = 1
recipe_hash = "sha256:3e97d8c583b858f30ea2a66ba9f266d3aaa496d3a8ae8061ce6a924f67be902e"

[server]
type = "paper"
version = "26.3"
build = 273
url = "https://fill-data.papermc.io/v1/objects/2279e4e07120679c8847eee24565b37494b8189b7fd9f33767a3757f2f041364/paper-26.3-273.jar"
sha256 = "2279e4e07120679c8847eee24565b37494b8189b7fd9f33767a3757f2f041364"

[[plugins]]
source = "modrinth"
project = "luckperms"
version = "5.5.71"
version_id = "b0mk8uS6"
url = "https://cdn.modrinth.com/data/Vebnzrzj/versions/b0mk8uS6/LuckPerms-Bukkit-5.5.71.jar"
sha512 = "188a91f0a543d23bfda32385fca6db63d61e49c8a422bd452a260bd9cbc6a7d7fe45071199e9fca8f3ce43c2b41ee84fd315bd15464577028ff3951a7d4fab27"
dest = "plugins/LuckPerms-Bukkit-5.5.71.jar"
sha256 = "49cecb66fa1fd22a133039a490e9c1e5095a238e7cd66eb9d2a16fe6c897550d"
```

### Format

The lock is TOML and strict: unknown keys are errors. A missing `version` or a version other than 1
is refused (`lock version N is not supported`). Lock errors are `recipe_invalid` and name the lock
file.

| Key | Content |
|---|---|
| `version` | `1`. |
| `recipe_hash` | `sha256:<hex>` of the resolved recipe; see [`recipe_hash`](#recipe_hash). |
| `[server]` | `type`, `version`, `build` (the resolved number), `url` (Fill's download URL), `sha256`. |
| `[[plugins]]`, `source = "modrinth"` | `project`, `version` (as in the recipe), `version_id`, `url`, `sha512` (from Modrinth), `dest`, `sha256` (computed). |
| `[[plugins]]`, `source = "url"` | `url`, `dest`, `sha256`. |
| `[[plugins]]`, `source = "path"` | `path` (as in the recipe), `dest`, `sha256`. A directory path has one entry per jar. |
| `[[files]]` | `src`, `dest` (normalized), `sha256`. |
| `[world]` | `path`, `sha256` (of the deterministic tar). |

Plugins and files are sorted by `dest`. Reordering them in the recipe changes nothing in the lock.

### When the lock pins inputs

The lock works like `Cargo.lock` for the remote inputs:

- **Paper:** the locked server is reused when the software and version match, the recipe names
  no build or the locked one, and any `server.sha256` pin matches. So `"paper@26.3"` stays on the
  locked build until you delete the lock, or pin a different build.
- **Modrinth:** a locked entry is reused when `project` and `version` match. The blob is fetched
  from the locked URL if it is missing, and checked against the locked sha256 and sha512.
- **URL plugins** are pinned by the recipe's own `sha256`.
- **Path plugins, files and the world** are always hashed again from the local tree. Their lock
  entries record what was built.

Lock entries for inputs the recipe no longer has are dropped, and new inputs are resolved.

### When the lock is written

The daemon returns the resolved lock with every build result, including cached ones. The client
writes it atomically next to the recipe, with mode 0644, when it differs from the existing lock or
when there was none. Differences are compared in canonical order. An unchanged lock is not
rewritten, and a failed build writes nothing. When `propel build` runs as root, the lock is given to
the owner of the recipe directory. If that fails, the build prints a warning with the `chown`
command to run.

### `--locked`

`propel build --locked` builds exactly what the committed lock records. It fails with
`recipe_invalid` (exit 2) against `propel.lock` in these cases:

- there is no `propel.lock`;
- a Paper build or Modrinth version the recipe asks for is not in the lock;
- the resolved lock would differ in any way: a local jar, file or world whose hash changed, an
  input added or removed, or a different `recipe_hash`.

The message names the first difference and ends with `(run \`propel build\` without --locked to
update it)`. The lock includes `recipe_hash`, so under `--locked` any recipe edit that changes the
hash fails until the lock is updated. That includes edits such as `vm.vcpus` or
`snapshot.settle`.

## `recipe_hash`

Resolution produces a **resolved recipe**: a fully explicit description of the server with every
default applied. Its hash identifies the recipe:

```text
recipe_hash = sha256(JCS(resolved recipe))
```

JCS is the RFC 8785 JSON Canonicalization Scheme. It treats numbers as IEEE-754 doubles, so Propel
refuses any integer beyond 2^53 − 1 instead of letting it round. That is why property integers and
durations have that limit. The daemon stores the canonical JSON as `recipes/<recipe_hash>/recipe.json`,
next to the lock it came from.

The resolved recipe contains:

| Part | Content |
|---|---|
| `recipe_schema` | `1` |
| `server` | `type`, `version`, the resolved `build` number and the jar's `sha256` |
| `artifacts` | Every input as `{role, dest, sha256}`: the server jar (`paper.jar`), each plugin jar, each file and the world (`<level-name>`), sorted by `dest` |
| `properties` | The merged `server.properties`, defaults included |
| `defaults` | The sha256 of each default file the bake writes (`bukkit.yml` unless an input brings one); absent when there is none |
| `vm` | `memory_mib`, `vcpus`, `run_mib`, `tmp_mib` |
| `java` | `heap_mib` and the complete JVM argument list |
| `network` | `ports`, `egress`, and `dns` (empty unless `egress = "nat"`, then defaulted) |
| `snapshot` | `ready`, `warmup` (`line`, `expect`, `timeout_ms`), `settle_ms`, `warmup_join` (only when on), `prep`, `max_age_s`, `debug_exec` |

**These do not change `recipe_hash`:**

- the recipe `name`, so renaming does not invalidate a snapshot;
- TOML formatting, comments and key order;
- plugin shorthand versus the full spelling;
- the declaration order of plugins and files;
- how a `dest` is spelled (`./a` and `a`);
- how a duration or heap is spelled (`"90s"` and `"1m30s"`; `"1G"` and `"1024M"`);
- `"paper@26.3"` versus pinning the build it resolved to (`"paper@26.3#273"`);
- adding a `server.sha256` pin for the same jar;
- the URL or source a jar was fetched from, when the jar and its file name are the same;
- setting a property to the value Propel's defaults already give it;
- `network.dns` while `egress = "none"`.

**Everything else changes it.** That includes any input's content, a plugin's file name, any
property, any `[vm]`, `[java]` or `[network]` value, and any `[snapshot]` value. List order is
kept for `network.ports`, `java.args` and `snapshot.warmup`, so reordering those changes the hash.

## Bake cache and snapshot cache

A build has two expensive steps, and each has its own cache.

### Bake cache: the server image

The bake assembles the server directory (`paper.jar`, `plugins/`, `[[files]]`, the world,
the default [`bukkit.yml`](#bukkityml) unless a `[[files]]` entry brings one, `eula.txt`,
`server.properties` and `.propel/launch.json`). It packs the directory into an ext4
image and boots it once in bake mode so Paperclip can patch the server. The image is
content-addressed by the **bake key**:

```text
bake_key = sha256(JCS(server content) ‖ assets_hash)
```

`assets_hash` contributes its 32 raw bytes. The server content is the part of the resolved recipe
that ends up inside the image: `recipe_schema`, `server`, `artifacts`, `properties`, the default
files the bake writes (`defaults`: path → content), and the whole `launch.json`. `launch.json` holds the JVM arguments (and so the heap), `egress` and `dns`,
`run_mib` / `tmp_mib`, and `debug_exec`. The image is stored as `images/sha256-<key>.ext4`. A build
whose key already has an image reuses it, and concurrent builds of one key bake it only once.
`assets_hash` covers Propel's pinned runtime inputs and guest payload, so a Propel release that
changes them re-bakes everything.

### What re-bakes and what only re-snapshots

| Change | Re-bake | New snapshot |
|---|---|---|
| Paper version or build, any plugin, file or world content, a plugin file name, a `dest`, `level-name` or any other property | yes | yes |
| `java.heap`, `java.args` | yes | yes |
| `vm.memory_mib` when `java.heap` is not set (the default heap changes the JVM args) | yes | yes |
| `network.egress`, `network.dns` (with `nat`) | yes | yes |
| `vm.run_mib`, `vm.tmp_mib`, `snapshot.debug_exec` | yes | yes |
| Propel's runtime assets (`assets_hash`) | yes | yes |
| `vm.memory_mib` when `java.heap` is set, `vm.vcpus` | no | yes |
| `network.ports` | no | yes |
| `snapshot.ready`, `warmup`, `settle`, `warmup_join`, `prep`, `max_age` | no | yes |
| `name`, formatting, order, the spellings listed under [`recipe_hash`](#recipe_hash) | no | no (but see the name rule below) |

### Snapshot cache: `cached: true`

Every build resolves first. Then, unless `--force` is given, it looks for an existing snapshot that
meets all of these conditions:

- it has the same **fingerprint hash**: the same `recipe_hash`, `assets_hash`, `memory_mib` and
  `vcpus`, and the same host (Firecracker version, host kernel, CPU fingerprint, architecture);
- it has the same snapshot name (`--name`, or the recipe's `name`) and the same `max_age`
  (`--max-age`, or the recipe's);
- it is `ready` and still eligible for restore on this host, which means not expired.

If one exists, the build returns it without booting anything. The result has `cached: true`, and
the human output reads `snp_… (name) is up to date (cached; --force rebuilds)`. If that snapshot
was built with `--store memory` and this build asks for `--store disk`, its disk tier is written.

`--force` skips this check and takes a new snapshot. It still reuses a baked image with the same
bake key, so `--force` re-snapshots but does not re-bake.

## `propel build` options

```text
propel build [RECIPE] [--name NAME] [--locked] [--force] [--store disk|memory] [--max-age DUR]
```

| Option | Effect |
|---|---|
| `RECIPE` / `--recipe PATH` | A recipe file, or a directory that contains `propel.toml`. Default: `./propel.toml`. The lock is read from and written to the recipe's directory. |
| `--name NAME` | The snapshot name, overriding `name`. Same rules as `name`; a bad name is `invalid_argument`. |
| `--locked` | Fail if resolution would change `propel.lock`; see [`--locked`](#--locked). |
| `--force` | Take a new snapshot even if an identical eligible one exists. |
| `--store disk` (default) or `memory` | `disk` also writes the compressed disk tier, which survives a reboot. `memory` keeps only the hot tier, which is lost when the daemon restarts or the host reboots. |
| `--max-age DUR` | Overrides `snapshot.max_age` for this snapshot. At least `1m`. It does not change `recipe_hash`, but it is part of the snapshot cache match. |

With `--json`, the build prints the API's snapshot object. That object includes `cached`, `lock`
and `lock_changed`.

## `propel init`

`propel init [DIR] [--paper VERSION] [--name NAME] [--accept-eula] [--force]` writes a starter
`propel.toml`:

- the snapshot `name` comes from `--name`, or is derived from the directory name;
- the server is `type = "paper@26.3"` (`--paper` picks another version), its newest stable build;
- `[vm]`, `[network]` and `[snapshot]` show the defaults: `memory_mib = 2048`, `vcpus = 2`,
  `egress = "none"`, `ready = "slp"`, `settle = "3s"`, and `warmup_join = false` as a comment;
- `[server.properties]` and the `path` and `modrinth` plugin forms are included as comments;
- `eula = false` is written unless `--accept-eula` is given, and `propel build` refuses the recipe
  until you set it to `true`;
- an existing `propel.toml` is overwritten only with `--force`.
