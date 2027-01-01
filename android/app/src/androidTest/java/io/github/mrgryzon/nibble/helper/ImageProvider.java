// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble.helper;

import android.content.ContentProvider;
import android.content.ContentValues;
import android.content.res.AssetFileDescriptor;
import android.database.Cursor;
import android.graphics.Bitmap;
import android.graphics.Color;
import android.net.Uri;
import android.os.ParcelFileDescriptor;
import android.os.SystemClock;

import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.FileNotFoundException;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.OutputStream;
import java.util.Base64;
import java.util.Random;

/**
 * Another app's pictures, good and hostile; the path says which. The instrumentation loads this
 * class too, so the tests make the same bytes to compare with. Not exported: reading it needs a
 * grant, as from a real app. {@link Open} is the exported one, for tests of the reading alone.
 */
public class ImageProvider extends ContentProvider {
    /** The same, readable by anyone. */
    public static class Open extends ImageProvider {
    }

    public static final int MAX = 20 << 20;

    private static final String GIF_HEAD = "R0lGODlhAQABAIAAAAAAAP///yH5BAAAAAAALAAAAAABAAEAAAICRAEA";

    public static byte[] bytes(String name) {
        switch (name) {
            case "png":
                return picture(64, 48, Bitmap.CompressFormat.PNG, 0);
            case "jpeg":
                return picture(64, 48, Bitmap.CompressFormat.JPEG, 0);
            case "webp":
                return picture(64, 48, Bitmap.CompressFormat.WEBP_LOSSLESS, 0);
            case "photo": // 12 megapixels, as smooth as most photographs.
                return picture(4000, 3000, Bitmap.CompressFormat.JPEG, 12);
            case "noise": // 12 megapixels whose PNG is over the limit.
                return picture(4000, 3000, Bitmap.CompressFormat.JPEG, 128);
            case "gif":
                return Base64.getDecoder().decode(GIF_HEAD + "Ow==");
            case "animated": {
                byte[] one = Base64.getDecoder().decode(GIF_HEAD);
                // The header and the colour table are 19 bytes; the frame follows.
                ByteArrayOutputStream out = new ByteArrayOutputStream();
                out.write(one, 0, one.length);
                out.write(one, 19, one.length - 19);
                out.write(0x3b);
                return out.toByteArray();
            }
            case "broken": {
                byte[] broken = new byte[100];
                broken[0] = (byte) 0xff;
                broken[1] = (byte) 0xd8;
                broken[2] = (byte) 0xff;
                return broken;
            }
            case "max":
                return sized(MAX);
            case "big":
                return sized(MAX + 1);
            default:
                throw new IllegalArgumentException(name);
        }
    }

    /** A PNG signature and then zeros: PNG is not decoded by the sender. */
    private static byte[] sized(int size) {
        byte[] data = new byte[size];
        byte[] signature = {(byte) 0x89, 'P', 'N', 'G', 13, 10, 26, 10};
        System.arraycopy(signature, 0, data, 0, signature.length);
        return data;
    }

    private static byte[] picture(int width, int height, Bitmap.CompressFormat format, int noise) {
        int[] row = new int[width];
        Random random = new Random(1);
        Bitmap bitmap = Bitmap.createBitmap(width, height, Bitmap.Config.ARGB_8888);
        for (int y = 0; y < height; y++) {
            for (int x = 0; x < width; x++) {
                int n = noise == 0 ? 0 : random.nextInt(noise);
                row[x] = Color.rgb((x / 16 + n) & 255, (y / 16 + n) & 255, ((x + y) / 32 + n) & 255);
            }
            bitmap.setPixels(row, 0, width, 0, y, width, 1);
        }
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        bitmap.compress(format, 90, out);
        bitmap.recycle();
        return out.toByteArray();
    }

    private static String mime(String name) {
        switch (name) {
            case "jpeg":
            case "photo":
            case "noise":
            case "broken":
                return "image/jpeg";
            case "webp":
                return "image/webp";
            case "gif":
            case "animated":
                return "image/gif";
            default:
                return "image/png";
        }
    }

    @Override
    public boolean onCreate() {
        return true;
    }

    @Override
    public String getType(Uri uri) {
        return mime(uri.getLastPathSegment());
    }

    @Override
    public AssetFileDescriptor openAssetFile(Uri uri, String mode)
            throws FileNotFoundException {
        String name = uri.getLastPathSegment();
        try {
            switch (name) {
                case "stuck": // The call never returns.
                    SystemClock.sleep(60_000);
                    throw new FileNotFoundException();
                case "hang": { // A pipe that nothing is written to, and that stays open.
                    ParcelFileDescriptor[] pipe = ParcelFileDescriptor.createPipe();
                    keep = pipe[1];
                    return new AssetFileDescriptor(pipe[0], 0, AssetFileDescriptor.UNKNOWN_LENGTH);
                }
                case "endless": { // A stated size of 10 bytes, and no end.
                    ParcelFileDescriptor[] pipe = ParcelFileDescriptor.createPipe();
                    new Thread(() -> endless(pipe[1])).start();
                    return new AssetFileDescriptor(pipe[0], 0, AssetFileDescriptor.UNKNOWN_LENGTH);
                }
                case "slice": { // A part of a larger file.
                    byte[] data = bytes("png");
                    File file = store("slice", data, 100);
                    return new AssetFileDescriptor(
                            ParcelFileDescriptor.open(file, ParcelFileDescriptor.MODE_READ_ONLY),
                            100, data.length);
                }
                case "still": { // A file that is written once, as a real app keeps one.
                    File file = new File(getContext().getCacheDir(), "still");
                    if (!file.isFile()) {
                        store("still", bytes("jpeg"), 0);
                    }
                    return new AssetFileDescriptor(
                            ParcelFileDescriptor.open(file, ParcelFileDescriptor.MODE_READ_ONLY),
                            0, AssetFileDescriptor.UNKNOWN_LENGTH);
                }
                default: {
                    File file = store(name, bytes(name), 0);
                    return new AssetFileDescriptor(
                            ParcelFileDescriptor.open(file, ParcelFileDescriptor.MODE_READ_ONLY),
                            0, AssetFileDescriptor.UNKNOWN_LENGTH);
                }
            }
        } catch (IOException e) {
            throw new FileNotFoundException(e.getMessage());
        }
    }

    private static ParcelFileDescriptor keep;

    private static void endless(ParcelFileDescriptor end) {
        byte[] block = sized(1 << 16);
        try (OutputStream out = new ParcelFileDescriptor.AutoCloseOutputStream(end)) {
            while (true) out.write(block);
        } catch (IOException e) {
            // The reader has had enough.
        }
    }

    private File store(String name, byte[] data, int before) throws IOException {
        File file = new File(getContext().getCacheDir(), name);
        try (OutputStream out = new FileOutputStream(file)) {
            out.write(new byte[before]);
            out.write(data);
        }
        return file;
    }

    @Override
    public Cursor query(Uri uri, String[] projection, String selection, String[] args, String order) {
        return null;
    }

    @Override
    public Uri insert(Uri uri, ContentValues values) {
        return null;
    }

    @Override
    public int delete(Uri uri, String selection, String[] args) {
        return 0;
    }

    @Override
    public int update(Uri uri, ContentValues values, String selection, String[] args) {
        return 0;
    }
}
