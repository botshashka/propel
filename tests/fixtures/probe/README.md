# PropelProbe

The Gate A probe plugin, used by `kvm-it.yml` as the M2 boot ladder. It is an ordinary Paper
plugin with no snapshot awareness:

- `GET :8123/bump`: an `UPDATE` on the SQLite (JNI) connection opened at enable;
- `GET :8123/state`: counters (`binds`, `listenerId`, timer gaps, `watchEvents`);
- `GET :8123/spark`: the bundled spark API and its threads;
- a WatchService on `plugins/LuckPerms` (counted in `watchEvents`).

`build.sh <patched-paper-dir> <out.jar> [arch]` compiles it against Paper's own libraries and
shades sqlite-jdbc (sha256-pinned) with only the guest's native library.
