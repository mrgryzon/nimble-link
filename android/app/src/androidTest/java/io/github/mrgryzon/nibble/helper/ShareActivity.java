// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble.helper;

import android.app.Activity;
import android.content.ClipData;
import android.content.ContentValues;
import android.content.Intent;
import android.net.Uri;
import android.os.Bundle;
import android.provider.MediaStore;

import java.io.IOException;
import java.io.OutputStream;
import java.io.UncheckedIOException;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;

/**
 * Shares the "uri" extra, or the "uris" extra, with our app, as another app would, and goes. One
 * URI goes to the clipboard entry, or with the "file" extra to "Send as file". With the "bare"
 * extra the URIs are only named, without the right to read them: ours need none. With the "own"
 * extra it first puts a file of that name into MediaStore, its own, and shares that as a file.
 */
public class ShareActivity extends Activity {
    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        Intent intent;
        ArrayList<String> many = getIntent().getStringArrayListExtra("uris");
        if (many != null) {
            ArrayList<Uri> uris = new ArrayList<>();
            for (String one : many) {
                uris.add(Uri.parse(one));
            }
            intent = new Intent(Intent.ACTION_SEND_MULTIPLE)
                    .setType("*/*")
                    .setPackage("io.github.mrgryzon.nibble")
                    .putParcelableArrayListExtra(Intent.EXTRA_STREAM, uris);
        } else {
            String own = getIntent().getStringExtra("own");
            Uri uri = own == null ? Uri.parse(getIntent().getStringExtra("uri")) : insert(own);
            intent = new Intent(Intent.ACTION_SEND)
                    .setType(getContentResolver().getType(uri))
                    .setPackage("io.github.mrgryzon.nibble")
                    .putExtra(Intent.EXTRA_STREAM, uri);
            // Our app has two entries for a picture, so the one the user taps is named.
            boolean file = own != null || getIntent().getBooleanExtra("file", false);
            String entry = file ? "SendFileActivity" : "SendTextActivity";
            intent.setClassName("io.github.mrgryzon.nibble", "io.github.mrgryzon.nibble." + entry);
        }
        if (getIntent().getBooleanExtra("bare", false)) {
            // Without one of its own, the system makes a clip of the URIs and asks for the grant.
            intent.setClipData(ClipData.newPlainText("bare", ""));
        } else {
            intent.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION);
        }
        startActivity(intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
        finish();
    }

    private Uri insert(String name) {
        ContentValues values = new ContentValues();
        values.put(MediaStore.MediaColumns.DISPLAY_NAME, name);
        Uri uri = getContentResolver()
                .insert(MediaStore.Downloads.getContentUri(MediaStore.VOLUME_EXTERNAL_PRIMARY), values);
        try (OutputStream out = getContentResolver().openOutputStream(uri)) {
            out.write(name.getBytes(StandardCharsets.UTF_8));
        } catch (IOException e) {
            throw new UncheckedIOException(e);
        }
        return uri;
    }
}
