// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble.helper;

import android.app.Activity;
import android.content.ClipData;
import android.content.ClipboardManager;
import android.net.Uri;
import android.os.Bundle;
import android.os.PersistableBundle;
import android.util.Log;

/**
 * Puts the "text" extra on the clipboard, or the picture that the "uri" extra names, as another
 * app would, and goes. With the "raw" extra the picture is only named, which asks its provider
 * nothing.
 */
public class CopyActivity extends Activity {
    private boolean done;

    @Override
    public void onWindowFocusChanged(boolean hasFocus) {
        super.onWindowFocusChanged(hasFocus);
        if (!hasFocus || done) return;
        done = true;
        String uri = getIntent().getStringExtra("uri");
        ClipData data;
        if (uri == null) {
            data = ClipData.newPlainText("test", getIntent().getStringExtra("text"));
        } else if (getIntent().getBooleanExtra("raw", false)) {
            data = new ClipData("test", new String[] {"image/png"}, new ClipData.Item(Uri.parse(uri)));
        } else {
            data = ClipData.newUri(getContentResolver(), "test", Uri.parse(uri));
        }
        if (getIntent().getBooleanExtra("sensitive", false)) {
            PersistableBundle extras = new PersistableBundle();
            extras.putBoolean("android.content.extra.IS_SENSITIVE", true);
            data.getDescription().setExtras(extras);
        }
        try {
            getSystemService(ClipboardManager.class).setPrimaryClip(data);
        } catch (SecurityException e) {
            Log.i("NibbleTest", "copy refused: " + e.getMessage());
        }
        finish();
    }
}
