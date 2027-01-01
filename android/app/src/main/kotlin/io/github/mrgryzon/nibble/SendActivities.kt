// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.content.ClipData
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.Parcelable
import android.view.WindowManager
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.compose.ui.res.stringResource
import io.github.mrgryzon.nibble.core.ffi.SendMode
import io.github.mrgryzon.nibble.core.ffi.SkipReason
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.withTimeoutOrNull

/**
 * Longer than it takes to start the node and read a picture, the two things that need the window
 * (the right to read a shared picture ends with it).
 */
private const val GIVE_UP_MS = START_WAIT_MS + IMAGE_READ_MS + 1_000

/**
 * What to ask about before a picture from the clipboard is sent. Before Android 37 another app can
 * put a URI there that it cannot read itself (seen on 30; 37 refuses that), so what we could open
 * without it must not go by one tap, or by none (SR5-01).
 */
internal suspend fun clipNamesToAskAbout(context: Context, content: ClipContent?): List<String> =
    if (content is ClipContent.Image && Build.VERSION.SDK_INT < 37) {
        namesToAskAbout(context, listOf(content.uri))
    } else {
        emptyList()
    }

/** Starts [SendClipboardActivity]. */
internal fun sendClipboardIntent(context: Context) =
    Intent(context, SendClipboardActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)

private const val AUTO_GIVE_UP_MS = 3_000L
private const val STATE_ASKING = "asking"
private const val EXTRA_TEST = "test"

/** Starts [AutoReadActivity]; with [test] it reads only, and sends nothing. */
internal fun autoReadIntent(context: Context, test: Boolean) =
    Intent(context, AutoReadActivity::class.java)
        .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_NO_ANIMATION)
        .putExtra(EXTRA_TEST, test)

/** An invisible window that sends one thing, says what became of it and goes. */
abstract class SendActivity : ComponentActivity() {
    private val handler = Handler(Looper.getMainLooper())

    /** The question is open, or about to be. */
    protected var asking = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        handler.postDelayed(::finish, GIVE_UP_MS)
    }

    override fun onDestroy() {
        handler.removeCallbacksAndMessages(null)
        super.onDestroy()
    }

    /** While a question is open the window stays; afterwards it has its time again. */
    private fun waitForUser(waiting: Boolean) {
        handler.removeCallbacksAndMessages(null)
        if (!waiting) handler.postDelayed(::finish, GIVE_UP_MS)
    }

    internal fun send(read: suspend (sensitiveAllowed: Boolean) -> ClipContent?) {
        sends.launch {
            // The toast first: one from an app in the background may be dropped.
            NodeRunner.send(applicationContext, read)?.show(applicationContext)
            if (!asking) finish()
        }
    }

    internal fun answer(content: ClipContent) {
        // A second tap may arrive before the window is gone.
        if (!asking) return
        asking = false
        waitForUser(false)
        send { content }
    }

    /** Names the devices that would get it, so they are needed first. */
    internal suspend fun ask(content: ClipContent.Image, names: List<String>) {
        if (!syncWanted(this)) return done(SendResult.SyncOff)
        waitForUser(true)
        SyncService.start(this)
        val ready = withTimeoutOrNull(START_WAIT_MS) { NodeRunner.changeable.first { it } }
        if (isFinishing || isDestroyed) return
        val peers = NodeRunner.peers.value.filter { it.grants.send != SendMode.NEVER }
        if (ready == null) return done(SendResult.NotRunning)
        if (peers.isEmpty()) return done(SendResult.NoDevice)
        val devices = peers.joinToString { resources.shownName(it.name, it.kind) }
        setContent {
            SendDialog(
                title = stringResource(R.string.send_ask_title, devices),
                ask = names,
                count = 1,
                onCancel = ::finish,
                onSend = { answer(content) },
            )
        }
    }

    private fun done(result: SendResult) {
        result.show(applicationContext)
        finish()
    }
}

/**
 * Sends what is on the clipboard, for the notification and the tile: only an app with a focused
 * window may read it.
 */
class SendClipboardActivity : SendActivity() {
    private var asked = false

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (!hasFocus || asked) return
        asked = true
        send { allowed ->
            val content = if (hasWindowFocus()) ClipboardReader.read(this, allowed) else null
            if (content !is ClipContent.Image) return@send content
            // Once the picture is read, this window is not needed: it must not stay in the way.
            val image = ClipContent.Image(content.uri, content.sensitive, done = ::finish)
            val names = clipNamesToAskAbout(applicationContext, image)
            if (names.isEmpty()) return@send image
            asking = true
            sends.launch { ask(image, names) }
            null
        }
    }

    override fun onStop() {
        // The user has left: nothing can be read any more. Without a focus yet, the window is
        // only behind the lock screen, which the tile is still removing before API 34.
        if (asked) finish()
        super.onStop()
    }
}

/**
 * For automatic sending: takes the focus for a moment, reads what another app has just copied,
 * and goes. It says nothing, whatever becomes of it.
 */
class AutoReadActivity : SendActivity() {
    private var asked = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        count++
        created++
        // Focus without becoming the input method's target: the keyboard of the app below stays.
        window.addFlags(WindowManager.LayoutParams.FLAG_ALT_FOCUSABLE_IM)
        // It takes the touches, so it must not stay when the focus does not come.
        window.decorView.postDelayed(::finish, AUTO_GIVE_UP_MS)
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (!hasFocus || asked) return
        asked = true
        if (intent.getBooleanExtra(EXTRA_TEST, false)) {
            // Read and dropped. So it is also not sent when the app is opened again.
            if (ClipboardReader.readIfNew(this, false) != null) AutoMode.testPassed(this)
            finish()
            return
        }
        sends.launch {
            NodeRunner.send(applicationContext) { allowed ->
                val read = if (hasWindowFocus() && sendsByItself(NodeRunner.peers.value)) {
                    ClipboardReader.readIfNew(this@AutoReadActivity, allowed)
                } else {
                    null
                }
                // It cannot ask, so what would need a question stays here.
                val content = read.takeIf { clipNamesToAskAbout(applicationContext, it).isEmpty() }
                // Read: the window is not needed while it is sent. For a picture, once that is
                // read too.
                if (content !is ClipContent.Image) finish()
                content.asAuto(done = ::finish)
            }
            finish()
        }
    }

    override fun onStop() {
        finish()
        super.onStop()
    }

    override fun onDestroy() {
        count--
        super.onDestroy()
    }

    companion object {
        /** For tests: how many there are now, and how many there have been. */
        internal var count = 0
            private set
        internal var created = 0
            private set
    }
}

/**
 * Sends the text or the picture another app hands over (share, or the text selection menu).
 * Exported, so the intent is not trusted, and it never leads to reading the clipboard. A picture
 * that we could open without that app is sent only after a question.
 */
class SendTextActivity : SendActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        // Recreated: the send is already on its way.
        if (savedInstanceState != null && !savedInstanceState.getBoolean(STATE_ASKING)) {
            finish()
            return
        }
        val content = if (sharesImage()) sharedImage() else sharedText()
        // A shared file that brings no text, such as a .txt file.
        if (content == null && sharesStream()) {
            sendAsFile()
            return
        }
        if (content is ClipContent.Image) {
            askIfOurs(content)
        } else if (content is ClipContent.Text) {
            send { content }
        } else {
            val result = if (content == ClipContent.Unreadable) {
                SendResult.ImageUnreadable
            } else {
                SendResult.Skipped(SkipReason.Empty)
            }
            result.show(this)
            finish()
        }
    }

    override fun onSaveInstanceState(outState: Bundle) {
        super.onSaveInstanceState(outState)
        outState.putBoolean(STATE_ASKING, asking)
    }

    private fun askIfOurs(content: ClipContent.Image) {
        asking = true
        sends.launch {
            val names = namesToAskAbout(applicationContext, listOf(content.uri))
            if (isFinishing || isDestroyed) return@launch
            if (names.isEmpty()) {
                answer(content)
            } else {
                ask(content, names)
            }
        }
    }

    private fun sharesStream() =
        intent.action == Intent.ACTION_SEND && sharedFiles(intent).isNotEmpty()

    /** Hands the files on, with our permission to read them. */
    private fun sendAsFile() {
        val uris = sharedFiles(intent).filter { mayRead(this, it) }
        val next = Intent(intent).setClass(this, SendFileActivity::class.java)
            .setFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_ACTIVITY_NEW_TASK)
        uris.firstOrNull()?.let { next.clipData = ClipData.newRawUri(null, it) }
        try {
            if (uris.isEmpty()) SendResult.Skipped(SkipReason.Empty).show(this) else startActivity(next)
        } catch (_: SecurityException) {
            SendResult.Skipped(SkipReason.Empty).show(this)
        }
        finish()
    }

    private fun sharesImage() =
        intent.action == Intent.ACTION_SEND && intent.type?.startsWith("image/") == true

    private fun sharedImage(): ClipContent? {
        val uri = try {
            if (Build.VERSION.SDK_INT >= 33) {
                intent.getParcelableExtra(Intent.EXTRA_STREAM, Uri::class.java)
            } else {
                @Suppress("DEPRECATION")
                intent.getParcelableExtra<Parcelable>(Intent.EXTRA_STREAM) as? Uri
            }
        } catch (_: RuntimeException) {
            null // Extras that cannot be unpacked.
        } ?: return null
        if (!mayRead(this, uri)) return ClipContent.Unreadable
        return ClipContent.Image(uri, done = ::finish)
    }

    private fun sharedText(): ClipContent? {
        val text = try {
            when (intent.action) {
                Intent.ACTION_SEND -> intent.getCharSequenceExtra(Intent.EXTRA_TEXT)
                Intent.ACTION_PROCESS_TEXT -> intent.getCharSequenceExtra(Intent.EXTRA_PROCESS_TEXT)
                else -> null
            }?.toString()
        } catch (_: RuntimeException) {
            null // Extras that cannot be unpacked.
        }
        return if (text.isNullOrEmpty()) null else ClipContent.Text(text)
    }
}
