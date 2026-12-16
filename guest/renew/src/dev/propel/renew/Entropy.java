package dev.propel.renew;

import java.io.BufferedInputStream;
import java.io.DataInputStream;
import java.io.FileInputStream;
import java.io.IOException;

/**
 * Fresh random bits, from the kernel itself: the JVM's own {@code SecureRandom} may still hold bytes
 * that it read before the snapshot.
 */
final class Entropy implements AutoCloseable {
    private final DataInputStream urandom =
            new DataInputStream(new BufferedInputStream(new FileInputStream("/dev/urandom"), 1024));

    Entropy() throws IOException {}

    long nextLong() throws IOException {
        return urandom.readLong();
    }

    byte[] bytes(int count) throws IOException {
        byte[] bytes = new byte[count];
        urandom.readFully(bytes);
        return bytes;
    }

    @Override
    public void close() throws IOException {
        urandom.close();
    }
}
