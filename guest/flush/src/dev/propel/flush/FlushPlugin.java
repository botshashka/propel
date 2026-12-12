package dev.propel.flush;

import java.lang.reflect.Method;
import java.util.logging.Level;
import org.bukkit.Bukkit;
import org.bukkit.World;
import org.bukkit.command.Command;
import org.bukkit.command.CommandSender;
import org.bukkit.command.ConsoleCommandSender;
import org.bukkit.plugin.java.JavaPlugin;

/**
 * Propel's durable flush. {@code propel:flush <nonce>} (a console command, so it runs on the
 * main thread) saves every world with {@code World#save(true)} (falling back to
 * {@code World#save()} where the server has no flushing variant) and every player with
 * {@code Bukkit.savePlayers()}, then logs {@code [PropelFlush] done <nonce> ms=<n>}, or
 * {@code [PropelFlush] failed <nonce>: <why>}. The guest's init waits for that line, then calls
 * {@code syncfs(2)}. It is never {@code save-all flush}: Paper's async chunk saves race it. Only
 * the console runs it (an op player is answered with nothing), so no player can log a verdict.
 */
public final class FlushPlugin extends JavaPlugin {
    @Override
    public boolean onCommand(CommandSender sender, Command command, String label, String[] args) {
        if (!(sender instanceof ConsoleCommandSender)) {
            return true;
        }
        if (args.length != 1 || !args[0].matches("[0-9A-Za-z]{1,64}")) {
            getLogger().warning("usage: propel:flush <nonce>");
            return true;
        }
        String nonce = args[0];
        if (!Bukkit.isPrimaryThread()) {
            getLogger().warning("failed " + nonce + ": not on the main thread");
            return true;
        }
        long t = System.nanoTime();
        try {
            for (World w : Bukkit.getWorlds()) {
                save(w);
            }
            Bukkit.savePlayers();
        } catch (Throwable e) {
            Throwable cause = e.getCause() != null ? e.getCause() : e;
            getLogger().log(Level.WARNING, "failed " + nonce + ": " + cause, cause);
            return true;
        }
        getLogger().info("done " + nonce + " ms=" + (System.nanoTime() - t) / 1_000_000);
        return true;
    }

    private static void save(World w) throws ReflectiveOperationException {
        Method flushing;
        try {
            flushing = w.getClass().getMethod("save", boolean.class);
        } catch (NoSuchMethodException e) {
            w.save();
            return;
        }
        flushing.invoke(w, true);
    }
}
