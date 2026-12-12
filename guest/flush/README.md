# propel-flush

The Paper/Purpur plugin a durable instance's `hibernate` flushes through (`propel:flush <nonce>`
on the console → `World#save(true)` for every world and `Bukkit.savePlayers()` on the main
thread → `[PropelFlush] done <nonce> ms=<n>`). It ships on the runtime rootfs at
`/opt/propel/propel-flush.jar`, and guest init links it into `plugins/` only in
`propel.mode=durable`, so ephemeral images never contain it.

`cargo xtask flush-plugin` builds `guest/propel-flush.jar` reproducibly with the pinned Temurin
(`guest/agent/jdk.toml`), against the compile-only stubs in `stubs/` (never packaged), and writes
`SHA256`; `--check` (CI) rebuilds it and requires byte identity.
