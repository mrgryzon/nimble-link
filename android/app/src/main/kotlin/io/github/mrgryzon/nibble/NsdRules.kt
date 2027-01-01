// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import java.net.Inet6Address
import java.net.InetAddress

// The parts of [Nsd] that need no Android.

private const val TAG_CHARS = 16

/** Only such an instance name can belong to a device of ours (06 §6.2). Others are not resolved. */
internal fun isTagName(name: String): Boolean = name.length >= TAG_CHARS &&
    name.take(TAG_CHARS).all { it in 'a'..'z' || it in 'A'..'Z' || it in '2'..'7' }

/**
 * What of a service name may be logged: only the tag, which [isTagName] checks. The rest is
 * whatever a device on the network chose to announce.
 */
internal fun tag(name: String): String = name.take(TAG_CHARS)

/** `ip:port` or `[v6]:port`, without a zone. */
internal fun endpoint(address: InetAddress, port: Int): String {
    val ip = address.hostAddress.orEmpty().substringBefore('%')
    return if (address is Inet6Address) "[$ip]:$port" else "$ip:$port"
}

/**
 * Whether to browse now (06 §6.3, local policy): while the core wants it, on Wi-Fi, for a paired
 * device that is not connected, and only while the screen is on or shortly after a change.
 */
internal fun shouldBrowse(
    wanted: Boolean,
    onNetwork: Boolean,
    peerMissing: Boolean,
    screenOn: Boolean,
    recentChange: Boolean,
): Boolean = wanted && onNetwork && peerMissing && (screenOn || recentChange)

/** A delay that doubles from [first] to [max] milliseconds, until [reset]. */
internal class Backoff(private val first: Long = 1_000, private val max: Long = 300_000) {
    private var delay = first

    fun next(): Long = delay.also { delay = (delay * 2).coerceAtMost(max) }

    fun reset() {
        delay = first
    }
}

/**
 * One resolve at a time, in order. [start] gets an attempt number, which the outcome has to bring
 * back: the outcome of an attempt that is over (a late callback after the timeout) changes
 * nothing. A failed key may be added again, at the back, at most [maxTries] times.
 */
internal class ResolveQueue<K : Any>(
    private val maxTries: Int,
    private val retryMillis: Long,
    private val start: (K, Int) -> Unit,
) {
    private val waiting = LinkedHashSet<K>()
    private val failures = mutableMapOf<K, Int>()
    private var active: K? = null
    private var attempt = 0

    /** The active key was removed: its outcome only frees the queue. */
    private var dropped = false

    fun add(key: K) {
        if (key != active) waiting.add(key)
        next()
    }

    /** Forgets a key. An active attempt stays until its outcome. */
    fun remove(key: K) {
        waiting.remove(key)
        failures.remove(key)
        if (key == active) dropped = true
    }

    /** An answer, good or bad, that needs no other try. */
    fun succeeded(number: Int) {
        val key = active ?: return
        if (number != attempt) return
        active = null
        failures.remove(key)
        next()
    }

    /** A failure or a timeout: after how long to [add] the key again, or null for never. */
    fun failed(number: Int): Long? {
        val key = active ?: return null
        if (number != attempt) return null
        active = null
        var delay: Long? = null
        if (!dropped) {
            val count = (failures[key] ?: 0) + 1
            failures[key] = count
            if (count < maxTries) delay = retryMillis * count
        }
        next()
        return delay
    }

    fun clear() {
        waiting.clear()
        failures.clear()
        active = null
    }

    private fun next() {
        if (active != null) return
        val key = waiting.firstOrNull() ?: return
        waiting.remove(key)
        active = key
        dropped = false
        start(key, ++attempt)
    }
}
