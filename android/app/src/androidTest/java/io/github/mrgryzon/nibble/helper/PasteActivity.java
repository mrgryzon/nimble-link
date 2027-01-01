// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble.helper;

import android.app.Activity;
import android.content.ClipData;
import android.content.ClipboardManager;
import android.os.Bundle;
import android.util.Log;

import java.io.InputStream;
import java.security.MessageDigest;

/**
 * Pastes, as another app would, and logs what it got: "NibblePaste token type length hash".
 */
public class PasteActivity extends Activity {
    private boolean done;

    @Override
    public void onWindowFocusChanged(boolean hasFocus) {
        super.onWindowFocusChanged(hasFocus);
        if (!hasFocus || done) return;
        done = true;
        String token = getIntent().getStringExtra("token");
        try {
            ClipData clip = getSystemService(ClipboardManager.class).getPrimaryClip();
            MessageDigest digest = MessageDigest.getInstance("SHA-256");
            long length = 0;
            try (InputStream in =
                    getContentResolver().openInputStream(clip.getItemAt(0).getUri())) {
                byte[] buffer = new byte[1 << 16];
                for (int n = in.read(buffer); n > 0; n = in.read(buffer)) {
                    digest.update(buffer, 0, n);
                    length += n;
                }
            }
            StringBuilder hash = new StringBuilder();
            for (byte b : digest.digest()) hash.append(String.format("%02x", b));
            Log.i("NibblePaste", token + " " + clip.getDescription().getMimeType(0) + " " + length
                    + " " + hash);
        } catch (Exception e) {
            Log.i("NibblePaste", token + " failed " + e.getClass().getSimpleName());
        }
        finish();
    }
}
