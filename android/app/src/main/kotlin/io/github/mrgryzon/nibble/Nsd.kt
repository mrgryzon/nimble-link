// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.annotation.SuppressLint
import android.content.Context
import android.net.Network
import android.net.nsd.NsdManager
import android.net.nsd.NsdServiceInfo
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.os.ext.SdkExtensions
import android.util.Log
import io.github.mrgryzon.nibble.core.ffi.AdvertisedInstance
import io.github.mrgryzon.nibble.core.ffi.DiscoveryEvent
import io.github.mrgryzon.nibble.core.ffi.PairingAdvertisement
import io.github.mrgryzon.nibble.core.ffi.PeerInfo
import io.github.mrgryzon.nibble.core.ffi.PeerState
import java.net.InetAddress
import java.util.concurrent.Executor

private const val TAG = "NibbleSync"
private const val SERVICE = "_nibble._udp"
private const val PAIRING_SERVICE = "_nibble-pair._udp"
private val PAIRING_TXT = listOf("v", "n", "k")
private const val MAX_SERVICES = 32
private const val MAX_ADDRESSES = 8
private const val RECENT_MS = 120_000L
private const val RESOLVE_TIMEOUT_MS = 10_000L
private const val RESOLVE_RETRY_MS = 500L
private const val RESOLVE_TRIES = 10

/**
 * What [NsdManager] can do here. Several members came with an extension of API 33, so the API
 * level alone does not say (ADR 0008).
 */
internal data class NsdCompat(
    /** `NsdServiceInfo.setNetwork` and discovery on one network. */
    val perNetwork: Boolean,
    /** `registerServiceInfoCallback`; without it, `resolveService` one at a time. */
    val serviceInfoCallback: Boolean,
) {
    companion object {
        private fun extension(version: Int): Boolean = Build.VERSION.SDK_INT >= 34 ||
            (
                Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
                    SdkExtensions.getExtensionVersion(Build.VERSION_CODES.TIRAMISU) >= version
                )

        fun device() = NsdCompat(perNetwork = extension(3), serviceInfoCallback = extension(7))
    }
}

/** What to register for one service type. */
private data class Advert(val instance: String, val port: Int, val txt: Map<String, String>)

/**
 * Advertises and browses `_nibble._udp` and, while the user pairs with a code, `_nibble-pair._udp`
 * (docs/protocol/06) as the core's hooks ask.
 *
 * Invariant: everything runs on the main thread. The hooks, and [NsdManager]'s callbacks, post to
 * it. Nothing here calls the core from a hook.
 */
internal class Nsd(context: Context, private val compat: NsdCompat = NsdCompat.device()) {
    private val context = context.applicationContext
    private val nsd = context.getSystemService(NsdManager::class.java)
    private val handler = Handler(Looper.getMainLooper())
    private val executor = Executor { handler.post(it) }

    /** Where observations go: the node. */
    var report: (DiscoveryEvent) -> Unit = {}

    /** The network the core listens on, or null: then nothing is advertised or browsed. */
    var network: Network? = null
        set(value) {
            if (field == value) return
            field = value
            if (value != null) changed()
            update()
        }

    var screenOn = true
        set(value) {
            field = value
            update()
        }

    private var closed = false

    // ----- what the core wants -----

    private var browsingWanted = false
    private var pairingBrowsingWanted = false

    fun postAdvertisement(instance: AdvertisedInstance?) {
        val advert = instance?.let { Advert(it.instance, it.port.toInt(), mapOf("v" to "1")) }
        handler.post {
            advertiser.wanted = advert
            updateAdvertisements()
        }
    }

    fun postBrowsing(on: Boolean) {
        handler.post {
            browsingWanted = on
            updateBrowsing()
        }
    }

    fun postPairingAdvertisement(advertisement: PairingAdvertisement?) {
        val advert = advertisement?.let { a ->
            Advert(a.instance, a.port.toInt(), a.txt.mapValues { it.value.decodeToString() })
        }
        handler.post {
            pairingAdvertiser.wanted = advert
            updateAdvertisements()
        }
    }

    fun postPairingBrowsing(on: Boolean) {
        handler.post {
            pairingBrowsingWanted = on
            updateBrowsing()
        }
    }

    private var connected = emptySet<String>()
    private var peerMissing = false

    fun peers(list: List<PeerInfo>) {
        val now = list.filter { it.state == PeerState.CONNECTED }.map { it.id }.toSet()
        val ended = !now.containsAll(connected)
        connected = now
        peerMissing = now.size < list.size
        if (ended) changed()
        updateBrowsing()
    }

    /** The local network permission is there now. */
    fun allowed() {
        browsers.forEach { it.backoff.reset() }
        update()
    }

    fun close() {
        closed = true
        update()
        handler.removeCallbacks(reportFailure)
        browsers.forEach { handler.removeCallbacks(it.retry) }
        handler.removeCallbacks(recentOver)
    }

    private fun update() {
        updateAdvertisements()
        updateBrowsing()
    }

    // ----- advertise -----

    private inner class Registration(
        val advertiser: Advertiser,
        val advert: Advert,
        val network: Network,
    ) : NsdManager.RegistrationListener {
        var registered = false
        var retired = false

        override fun onServiceRegistered(info: NsdServiceInfo) {
            handler.post {
                registered = true
                if (retired) {
                    unregister(this)
                } else if (this === advertiser.current) {
                    advertiser.backoff.reset()
                    advertiser.replaced.forEach(::retire)
                    advertiser.replaced.clear()
                }
            }
        }

        override fun onRegistrationFailed(info: NsdServiceInfo, errorCode: Int) {
            handler.post {
                advertiser.replaced.remove(this)
                if (this !== advertiser.current) return@post
                advertiser.current = null
                Log.w(TAG, "cannot advertise: error $errorCode")
                // Without the permission, a grant makes the core ask again.
                if (!localNetworkBlocked(context)) {
                    handler.removeCallbacks(reportFailure)
                    handler.postDelayed(reportFailure, advertiser.backoff.next())
                }
            }
        }

        override fun onServiceUnregistered(info: NsdServiceInfo) = Unit

        override fun onUnregistrationFailed(info: NsdServiceInfo, errorCode: Int) = Unit
    }

    /** One service type of ours. */
    private inner class Advertiser(val type: String) {
        var wanted: Advert? = null
        var current: Registration? = null

        /** Still up until [current] is registered, so that we are never absent. */
        val replaced = mutableListOf<Registration>()
        val backoff = Backoff()

        fun update() {
            val network = network
            val advert = wanted?.takeIf { network != null && !closed }
            val old = current
            if (advert == null || network == null) {
                withdraw()
                return
            }
            if (old != null && old.advert == advert && old.network == network) return
            if (old != null) {
                if (old.network == network) replaced.add(old) else withdraw()
            }
            current = register(this, advert, network)
        }

        fun withdraw() {
            current?.let(::retire)
            current = null
            replaced.forEach(::retire)
            replaced.clear()
        }
    }

    private val advertiser = Advertiser(SERVICE)
    private val pairingAdvertiser = Advertiser(PAIRING_SERVICE)

    /** The core answers by asking for the registrations again. */
    private val reportFailure = Runnable { report(DiscoveryEvent.RegistrationFailed) }

    private fun updateAdvertisements() {
        advertiser.update()
        pairingAdvertiser.update()
    }

    @SuppressLint("NewApi") // [NsdCompat.perNetwork].
    private fun register(advertiser: Advertiser, advert: Advert, network: Network): Registration? {
        val info = NsdServiceInfo()
        info.serviceName = advert.instance
        info.serviceType = advertiser.type
        info.port = advert.port
        advert.txt.forEach { (key, value) -> info.setAttribute(key, value) }
        // API 30-32 cannot say: advertised on all networks (ADR 0010 #5).
        if (compat.perNetwork) info.network = network
        val registration = Registration(advertiser, advert, network)
        return try {
            nsd.registerService(info, NsdManager.PROTOCOL_DNS_SD, registration)
            Log.d(TAG, "advertising ${tag(advert.instance)}")
            registration
        } catch (e: SecurityException) {
            // No local network permission: a grant makes the core ask again.
            Log.w(TAG, "may not advertise: ${e.javaClass.simpleName}")
            advertiser.withdraw()
            null
        } catch (e: IllegalArgumentException) {
            Log.w(TAG, "cannot advertise: ${e.message}")
            null
        }
    }

    /** A pending registration is unregistered when its callback arrives. */
    private fun retire(registration: Registration) {
        if (registration.retired) return
        registration.retired = true
        if (registration.registered) unregister(registration)
    }

    private fun unregister(registration: Registration) {
        try {
            nsd.unregisterService(registration)
        } catch (_: IllegalArgumentException) {
            // Already gone.
        }
    }

    // ----- browse -----

    private class Service(val browser: Browser, val info: NsdServiceInfo) {
        var callback: Any? = null
        var reported = false
    }

    private inner class Discovery(
        val browser: Browser,
        val network: Network,
    ) : NsdManager.DiscoveryListener {
        private val current get() = browser.discovery === this

        override fun onDiscoveryStarted(serviceType: String) {
            handler.post { if (current) browser.backoff.reset() }
        }

        override fun onServiceFound(serviceInfo: NsdServiceInfo) {
            handler.post { if (current) browser.found(serviceInfo) }
        }

        override fun onServiceLost(serviceInfo: NsdServiceInfo) {
            handler.post { if (current) browser.lost(serviceInfo.serviceName) }
        }

        override fun onStartDiscoveryFailed(serviceType: String, errorCode: Int) {
            handler.post {
                if (!current) return@post
                Log.w(TAG, "cannot browse: error $errorCode")
                browser.discovery = null
                browser.dropServices()
                // Without the permission, only a grant helps.
                if (!localNetworkBlocked(context)) browser.retryLater()
            }
        }

        override fun onStopDiscoveryFailed(serviceType: String, errorCode: Int) = Unit

        override fun onDiscoveryStopped(serviceType: String) = Unit
    }

    /** One service type that is looked for. */
    private inner class Browser(
        val type: String,
        /** Ours, which is not looked up. */
        val own: Advertiser,
        /** What to tell the core about a resolved service, or null to ignore it. */
        val resolvedEvent: (String, Map<String, ByteArray?>, List<String>) -> DiscoveryEvent?,
        val lostEvent: (String) -> DiscoveryEvent,
    ) {
        var discovery: Discovery? = null
        val services = mutableMapOf<String, Service>()
        val backoff = Backoff()
        private var retryPending = false
        val retry = Runnable {
            retryPending = false
            updateBrowsing()
        }

        fun update(on: Boolean) {
            val network = network
            val active = discovery
            if (active != null && (!on || active.network != network)) stop()
            if (on && network != null && discovery == null && !retryPending) start(network)
        }

        fun retryLater() {
            retryPending = true
            handler.removeCallbacks(retry)
            handler.postDelayed(retry, backoff.next())
        }

        @SuppressLint("NewApi") // [NsdCompat.perNetwork].
        private fun start(network: Network) {
            val listener = Discovery(this, network)
            lockMulticast()
            try {
                if (compat.perNetwork) {
                    nsd.discoverServices(type, NsdManager.PROTOCOL_DNS_SD, network, executor, listener)
                } else {
                    nsd.discoverServices(type, NsdManager.PROTOCOL_DNS_SD, listener)
                }
                discovery = listener
            } catch (e: SecurityException) {
                // No retry: it is tried again when something changes.
                Log.w(TAG, "may not browse: ${e.javaClass.simpleName}")
                unlockMulticast()
            } catch (e: IllegalArgumentException) {
                Log.w(TAG, "cannot browse: ${e.message}")
                unlockMulticast()
                retryLater()
            }
        }

        private fun stop() {
            val listener = discovery ?: return
            discovery = null
            try {
                nsd.stopServiceDiscovery(listener)
            } catch (_: IllegalArgumentException) {
                // Already stopped.
            }
            dropServices()
        }

        fun dropServices() {
            services.values.forEach(::release)
            services.clear()
            unlockMulticast()
        }

        /** Anyone on the network can announce anything: names are checked and the number is capped. */
        fun found(info: NsdServiceInfo) {
            val name = info.serviceName ?: return
            if (!isTagName(name) || name in services) return
            // Our own, also when the system renamed it to "<tag> (2)".
            if (name.substringBefore(' ') == own.wanted?.instance) return
            if (services.size >= MAX_SERVICES) return
            val service = Service(this, info)
            services[name] = service
            Log.d(TAG, "found ${tag(name)}")
            if (compat.serviceInfoCallback) follow(name, service) else queue.add(service)
        }

        fun lost(name: String) {
            val service = services.remove(name) ?: return
            release(service)
            gone(name, service)
        }

        private fun gone(name: String, service: Service) {
            if (!service.reported) return
            service.reported = false
            report(lostEvent(name))
        }

        @SuppressLint("NewApi") // Only registered with [NsdCompat.serviceInfoCallback].
        private fun release(service: Service) {
            // An active resolve cannot be cancelled: its callback or timeout still frees the queue.
            queue.remove(service)
            val callback = service.callback as NsdManager.ServiceInfoCallback? ?: return
            service.callback = null
            try {
                nsd.unregisterServiceInfoCallback(callback)
            } catch (_: IllegalArgumentException) {
                // It never was registered.
            }
        }

        @SuppressLint("NewApi") // [NsdCompat.serviceInfoCallback].
        private fun follow(name: String, service: Service) {
            fun current() = services[name] === service
            val callback = object : NsdManager.ServiceInfoCallback {
                override fun onServiceUpdated(serviceInfo: NsdServiceInfo) {
                    if (current()) resolved(name, service, serviceInfo, serviceInfo.hostAddresses)
                }

                override fun onServiceLost() {
                    if (current()) gone(name, service)
                }

                override fun onServiceInfoCallbackRegistrationFailed(errorCode: Int) {
                    if (!current()) return
                    // Not registered, so nothing to unregister.
                    service.callback = null
                    services.remove(name)
                    val listener = discovery
                    handler.postDelayed(
                        { if (listener != null && discovery === listener) found(service.info) },
                        backoff.next(),
                    )
                }

                override fun onServiceInfoCallbackUnregistered() = Unit
            }
            try {
                nsd.registerServiceInfoCallback(service.info, executor, callback)
                service.callback = callback
            } catch (e: IllegalArgumentException) {
                Log.w(TAG, "cannot resolve: ${e.message}")
            } catch (e: SecurityException) {
                Log.w(TAG, "may not resolve: ${e.javaClass.simpleName}")
            }
        }

        fun resolved(
            name: String,
            service: Service,
            info: NsdServiceInfo,
            addresses: List<InetAddress>,
        ) {
            if (info.port !in 1..65535 || addresses.isEmpty()) return
            val endpoints = addresses.take(MAX_ADDRESSES).map { endpoint(it, info.port) }
            val event = resolvedEvent(name, info.attributes, endpoints) ?: return
            service.reported = true
            report(event)
        }
    }

    private val browser = Browser(
        SERVICE,
        advertiser,
        { name, txt, addresses ->
            DiscoveryEvent.Resolved(name, addresses)
                .takeIf { txt["v"]?.toString(Charsets.UTF_8) == "1" }
        },
        DiscoveryEvent::Lost,
    )

    /** What is found here the core checks, the `v` too. */
    private val pairingBrowser = Browser(
        PAIRING_SERVICE,
        pairingAdvertiser,
        { name, txt, addresses ->
            val ours = PAIRING_TXT.mapNotNull { key -> txt[key]?.let { key to it } }.toMap()
            DiscoveryEvent.PairingResolved(name, ours, addresses)
        },
        DiscoveryEvent::PairingLost,
    )
    private val browsers = listOf(browser, pairingBrowser)

    private var recentUntil = 0L
    private val recentOver = Runnable { updateBrowsing() }

    /** One for both: older systems take one resolve at a time. */
    private val queue = ResolveQueue<Service>(RESOLVE_TRIES, RESOLVE_RETRY_MS, ::resolve)
    private var multicast: WifiManager.MulticastLock? = null

    /** For tests: what is registered or about to be, the names followed, and whether browsing. */
    val advertised: AdvertisedInstance?
        get() = advertiser.current?.advert?.let { AdvertisedInstance(it.instance, it.port.toUShort()) }
    val followed: Set<String> get() = browser.services.keys.toSet()
    val browsing: Boolean get() = browser.discovery != null
    val pairingAdvertised: String? get() = pairingAdvertiser.current?.advert?.instance
    val pairingBrowsing: Boolean get() = pairingBrowser.discovery != null

    private fun changed() {
        recentUntil = SystemClock.elapsedRealtime() + RECENT_MS
        handler.removeCallbacks(recentOver)
        handler.postDelayed(recentOver, RECENT_MS)
    }

    private fun updateBrowsing() {
        // Without the permission Android 17 does not refuse, it treats the browse as one for its
        // service picker. So it is not even asked for.
        val allowed = !closed && !localNetworkBlocked(context)
        browser.update(
            allowed && shouldBrowse(
                wanted = browsingWanted,
                onNetwork = network != null,
                peerMissing = peerMissing,
                screenOn = screenOn,
                recentChange = SystemClock.elapsedRealtime() < recentUntil,
            ),
        )
        // Only while the user looks at the list, so nothing else counts.
        pairingBrowser.update(allowed && pairingBrowsingWanted)
    }

    /** Before API 34, multicast reception needs a lock while we listen for others. */
    private fun lockMulticast() {
        if (Build.VERSION.SDK_INT >= 34 || multicast != null) return
        multicast = context.getSystemService(WifiManager::class.java)
            .createMulticastLock("nibble-nsd")
            .apply {
                setReferenceCounted(false)
                acquire()
            }
    }

    private fun unlockMulticast() {
        if (browsers.any { it.discovery != null }) return
        multicast?.release()
        multicast = null
    }

    /**
     * The old way: the system takes one resolve at a time. A service is announced once, so
     * every failure is tried again, also a system that never answers.
     */
    @Suppress("DEPRECATION")
    private fun resolve(service: Service, attempt: Int) {
        val name = service.info.serviceName
        val browser = service.browser
        fun current() = browser.services[name] === service
        fun failed() {
            val delay = queue.failed(attempt) ?: return
            handler.postDelayed(
                { if (current() && !service.reported) queue.add(service) },
                delay,
            )
        }
        val timeout = Runnable { failed() }
        val listener = object : NsdManager.ResolveListener {
            override fun onServiceResolved(serviceInfo: NsdServiceInfo) {
                handler.post {
                    handler.removeCallbacks(timeout)
                    // Also after the timeout: the answer is good, and no retry is needed.
                    if (current()) {
                        browser.resolved(name, service, serviceInfo, listOfNotNull(serviceInfo.host))
                        queue.remove(service)
                    }
                    queue.succeeded(attempt)
                }
            }

            override fun onResolveFailed(serviceInfo: NsdServiceInfo, errorCode: Int) {
                handler.post {
                    handler.removeCallbacks(timeout)
                    Log.d(TAG, "cannot resolve ${tag(name)}: error $errorCode")
                    failed()
                }
            }
        }
        handler.postDelayed(timeout, RESOLVE_TIMEOUT_MS)
        // Posted: the queue must not be entered again from inside its own call.
        fun failedLater() {
            handler.removeCallbacks(timeout)
            handler.post { failed() }
        }
        try {
            nsd.resolveService(service.info, listener)
        } catch (e: IllegalArgumentException) {
            Log.w(TAG, "cannot resolve: ${e.message}")
            failedLater()
        } catch (e: SecurityException) {
            Log.w(TAG, "may not resolve: ${e.javaClass.simpleName}")
            failedLater()
        }
    }
}
