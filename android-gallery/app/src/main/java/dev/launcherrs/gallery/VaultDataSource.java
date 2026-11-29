package dev.launcherrs.gallery;

import android.media.MediaDataSource;

/** Zero-temp-file, zero-network random-access MediaDataSource backed directly
 *  by Rust's seekable 64 KiB XChaCha20-Poly1305 VaultReader. */
final class VaultDataSource extends MediaDataSource {
    private final long handle;
    private final long size;
    private volatile boolean closed;

    VaultDataSource(long handle) {
        this.handle = handle;
        this.size = MainActivity.vaultStreamSize(handle);
    }

    @Override
    public int readAt(long position, byte[] buffer, int offset, int size) {
        if (closed || this.size < 0 || position < 0 || position >= this.size) return -1;
        int want = (int) Math.min(size, this.size - position);
        if (want <= 0) return -1;
        return MainActivity.vaultStreamReadAt(handle, position, buffer, offset, want);
    }

    @Override
    public long getSize() {
        return size;
    }

    @Override
    public void close() {
        if (!closed) {
            closed = true;
            MainActivity.vaultStreamClose(handle);
        }
    }
}
