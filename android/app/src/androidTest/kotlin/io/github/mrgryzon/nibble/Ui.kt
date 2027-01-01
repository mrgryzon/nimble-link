// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.app.Activity
import android.content.Intent
import android.graphics.Rect
import android.os.Build
import android.os.Bundle
import android.view.accessibility.AccessibilityNodeInfo
import android.view.accessibility.AccessibilityNodeInfo.AccessibilityAction
import kotlin.time.Duration.Companion.seconds
import kotlinx.coroutines.delay
import kotlinx.coroutines.withTimeoutOrNull

/*
 * The app as TalkBack sees it, without a UI test library. Compose answers no searches of its
 * accessibility tree, so the tree is walked.
 */

private val automation get() = instrumentation.uiAutomation

private fun nodes(): List<AccessibilityNodeInfo> {
    if (Build.VERSION.SDK_INT >= 34) automation.clearCache()
    val found = mutableListOf<AccessibilityNodeInfo>()
    fun walk(node: AccessibilityNodeInfo) {
        // Before API 34 the cache cannot be cleared and holds on to what a node was before.
        if (Build.VERSION.SDK_INT < 34) node.refresh()
        found += node
        for (i in 0 until node.childCount) node.getChild(i)?.let(::walk)
    }
    automation.rootInActiveWindow?.let(::walk)
    return found
}

private fun node(text: String, under: String? = null): AccessibilityNodeInfo? {
    val all = nodes()
    val part = if (under == null) all else all.dropWhile { it.text?.toString() != under }
    return part.find { it.text?.toString() == text && it.isVisibleToUser }
}

internal fun scroll(forward: Boolean = true): Boolean {
    val action =
        if (forward) AccessibilityAction.ACTION_SCROLL_FORWARD else AccessibilityAction.ACTION_SCROLL_BACKWARD
    return nodes().any { it.isScrollable && it.performAction(action.id) }
}

/**
 * The node with [text], scrolled to from the top if need be. [under]: the first one after that
 * title, for a choice whose words the page has more than once.
 */
internal suspend fun find(text: String, under: String? = null): AccessibilityNodeInfo {
    withTimeoutOrNull(20.seconds) {
        while (true) {
            node(text, under)?.let { return@withTimeoutOrNull it }
            // Down to the end, then from the top again.
            delay(200)
            if (node(text, under) == null && !scroll()) while (scroll(forward = false)) delay(200)
        }
        @Suppress("UNREACHABLE_CODE")
        null
    }?.let { return it }
    throw AssertionError("no \"$text\" among ${nodes().mapNotNull { it.text }}")
}

internal suspend fun assertShown(text: String) {
    find(text)
}

internal fun shown(text: String) = node(text) != null

/** Where the node with [text] is on the screen. */
internal suspend fun boundsOf(text: String) = Rect().also { find(text).getBoundsInScreen(it) }

/** The rows and switches on screen that TalkBack reads as ticked. */
internal fun ticked() = nodes().count { it.isCheckable && it.isChecked && it.isVisibleToUser }

/** Something TalkBack reads as [description]. */
internal fun described(description: String) =
    nodes().any { it.contentDescription?.toString() == description }

/** The text in the text field number [field] of the screen, as shown. */
internal fun fieldText(field: Int): String =
    nodes().filter { it.isEditable }[field].run { if (isShowingHintText) "" else text?.toString().orEmpty() }

/** Puts [text] into that field, as pasting it would. */
internal suspend fun enter(field: Int, text: String) {
    await("text field $field") { nodes().count { it.isEditable } > field }
    val arguments = Bundle()
    arguments.putCharSequence(AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE, text)
    val target = nodes().filter { it.isEditable }[field]
    check(target.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, arguments)) { "cannot type" }
    idle()
}

private fun clickableOrNull(node: AccessibilityNodeInfo) =
    generateSequence(node) { it.parent }.firstOrNull { it.isClickable || !it.isEnabled }

private fun clickable(node: AccessibilityNodeInfo) =
    clickableOrNull(node) ?: throw AssertionError("nothing to tap at \"${node.text}\"")

/** Taps what TalkBack reads as [description]: an icon button. */
internal suspend fun tapDescribed(description: String) {
    fun target() = nodes().find { it.contentDescription?.toString() == description && it.isVisibleToUser }
    await("\"$description\"") { target() != null }
    val node = clickable(checkNotNull(target()))
    check(node.performAction(AccessibilityNodeInfo.ACTION_CLICK)) { "cannot tap \"$description\"" }
    idle()
}

/** An entry of the menu of the main page. */
internal suspend fun menu(entry: Int) {
    tapDescribed(text(R.string.menu))
    tap(text(entry))
}

/** From the main page, or from "Add device" itself, to one of the ways to pair. */
internal suspend fun addDevice(way: Int) {
    // The button and the title of its page have the same words: the title cannot be tapped, and on
    // its page the way comes into view.
    await("\"Add device\" or its page") {
        shown(text(way)) || node(text(R.string.add_device))?.let(::clickableOrNull) != null
    }
    if (!shown(text(way))) tap(text(R.string.add_device))
    tap(text(way))
}

internal suspend fun tap(text: String, under: String? = null) {
    val target = clickable(find(text, under))
    check(target.isEnabled) { "\"$text\" is disabled" }
    check(target.performAction(AccessibilityNodeInfo.ACTION_CLICK)) { "cannot tap \"$text\"" }
    idle()
}

/** Taps each text under its title at once, without waiting for the app to draw in between. All must be on screen. */
internal suspend fun tapAtOnce(vararg choices: Pair<String, String>) {
    val targets = choices.map { (title, text) -> clickable(find(text, under = title)) }
    targets.forEach { check(it.performAction(AccessibilityNodeInfo.ACTION_CLICK)) { "cannot tap" } }
    idle()
}

internal suspend fun enabled(text: String) = clickable(find(text)).isEnabled

internal fun idle() = automation.waitForIdle(300, 10_000)

internal suspend fun openMain(): Activity {
    shell("input keyevent KEYCODE_WAKEUP")
    shell("wm dismiss-keyguard")
    val intent = Intent(context, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
    val opened = instrumentation.startActivitySync(intent)
    await("window focus") { opened.hasWindowFocus() }
    idle()
    return opened
}

internal fun text(id: Int, vararg args: Any): String = context.getString(id, *args)
