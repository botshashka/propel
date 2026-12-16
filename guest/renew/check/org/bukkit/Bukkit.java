package org.bukkit;

import java.util.List;
import net.minecraft.server.MinecraftServer;

/** Stands in for Bukkit's, for {@code RenewCheck}. */
public final class Bukkit {
    private Bukkit() {}

    public static List<MinecraftServer.World> getWorlds() {
        return List.of(MinecraftServer.getServer().world);
    }
}
