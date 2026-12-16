package dev.propel.renew;

import java.io.IOException;
import java.net.StandardProtocolFamily;
import java.net.UnixDomainSocketAddress;
import java.nio.ByteBuffer;
import java.nio.channels.ServerSocketChannel;
import java.nio.channels.SocketChannel;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;

/**
 * Where guest init asks: each connection gets one renewal and one line about it, {@code ok …} or
 * {@code err …}. Nothing is read, the connection is the request.
 */
final class Listener implements Runnable {
    private final ServerSocketChannel socket;
    private final Renewer renewer;

    private Listener(ServerSocketChannel socket, Renewer renewer) {
        this.socket = socket;
        this.renewer = renewer;
    }

    static void start(String path, Renewer renewer) throws IOException {
        Path file = Path.of(path);
        Files.deleteIfExists(file);
        ServerSocketChannel socket = ServerSocketChannel.open(StandardProtocolFamily.UNIX);
        socket.bind(UnixDomainSocketAddress.of(file));
        Thread thread = new Thread(null, new Listener(socket, renewer), "propel-renew");
        thread.setDaemon(true);
        thread.start();
    }

    @Override
    public void run() {
        while (socket.isOpen()) {
            try (SocketChannel client = socket.accept()) {
                ByteBuffer line = StandardCharsets.UTF_8.encode(answer().replace('\n', ' ') + "\n");
                while (line.hasRemaining()) client.write(line);
            } catch (IOException e) {
                // The client has gone, or accept failed: don't spin if it keeps failing.
                try {
                    Thread.sleep(10);
                } catch (InterruptedException stop) {
                    return;
                }
            }
        }
    }

    private String answer() {
        try {
            return renewer.renew();
        } catch (Throwable e) {
            return "err " + e;
        }
    }
}
