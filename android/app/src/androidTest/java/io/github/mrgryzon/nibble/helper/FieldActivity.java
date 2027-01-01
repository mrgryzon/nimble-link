// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble.helper;

import android.app.Activity;
import android.os.Bundle;
import android.widget.EditText;

/** A text field to select and copy in, to see by hand what automatic sending does to it. */
public class FieldActivity extends Activity {
    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        EditText field = new EditText(this);
        field.setText("some words to copy");
        field.setFitsSystemWindows(true);
        setContentView(field);
        field.requestFocus();
    }
}
