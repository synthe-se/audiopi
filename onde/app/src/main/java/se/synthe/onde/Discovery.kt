package se.synthe.onde

import android.content.Context
import android.net.nsd.NsdManager
import android.net.nsd.NsdServiceInfo
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Handler
import android.os.Looper
import java.net.Inet4Address
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.Executors
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update

/** Finds AirPlay receivers (`_airplay._tcp`) on the local network while started. */
class Discovery(context: Context) {
    private val nsd = context.getSystemService(NsdManager::class.java)
    private val wifi = context.applicationContext.getSystemService(WifiManager::class.java)
    private val lock = wifi.createMulticastLock("onde-mdns").apply { setReferenceCounted(false) }
    // Resolutions one at a time: older NsdManagers refuse concurrent ones.
    private val resolver = Executors.newSingleThreadExecutor()

    private val _receivers = MutableStateFlow<List<Receiver>>(emptyList())
    val receivers: StateFlow<List<Receiver>> = _receivers.asStateFlow()

    private val listener = object : NsdManager.DiscoveryListener {
        override fun onServiceFound(info: NsdServiceInfo) {
            seen.add(info.serviceName)
            resolve(info)
        }
        override fun onServiceLost(info: NsdServiceInfo) =
            _receivers.update { list -> list.filterNot { it.name == info.serviceName } }
        override fun onDiscoveryStarted(serviceType: String) {}
        override fun onDiscoveryStopped(serviceType: String) {}
        override fun onStartDiscoveryFailed(serviceType: String, errorCode: Int) {}
        override fun onStopDiscoveryFailed(serviceType: String, errorCode: Int) {}
    }

    private val main = Handler(Looper.getMainLooper())
    private var started = false

    /** The services this discovery has announced. */
    private val seen: MutableSet<String> = ConcurrentHashMap.newKeySet()

    /**
     * What the discovery before this one found stays listed, but may be gone, and a new
     * discovery only tells what is there: what it has not announced after a while goes.
     */
    private val prune = Runnable {
        if (started) _receivers.update { list -> list.filter { it.name in seen } }
    }

    fun start() {
        if (started) return
        started = true
        seen.clear()
        lock.acquire()
        // The listener of a discovery that has not finished stopping is refused.
        runCatching { nsd.discoverServices(SERVICE, NsdManager.PROTOCOL_DNS_SD, listener) }
            .onSuccess { main.postDelayed(prune, PRUNE_AFTER_MS) }
            .onFailure { started = false }
    }

    fun stop() {
        if (!started) return
        started = false
        main.removeCallbacks(prune)
        runCatching { nsd.stopServiceDiscovery(listener) }
        lock.release()
    }

    private fun resolve(info: NsdServiceInfo) {
        resolver.execute {
            val done = java.util.concurrent.CountDownLatch(1)
            val found = { resolved: NsdServiceInfo ->
                // A receiver on this very device is not a speaker to send its own sound to.
                ipv4(resolved)?.takeIf { it !in ownAddresses() }?.let { host ->
                    val model = resolved.attributes["model"]?.let { String(it, Charsets.UTF_8) }
                    val r = Receiver(resolved.serviceName, host, resolved.port, model)
                    _receivers.update { list -> (list.filterNot { it.name == r.name } + r).sortedBy { it.name } }
                }
                done.countDown()
            }
            if (Build.VERSION.SDK_INT >= 34) {
                val callback = object : NsdManager.ServiceInfoCallback {
                    override fun onServiceUpdated(resolved: NsdServiceInfo) = found(resolved)
                    override fun onServiceInfoCallbackRegistrationFailed(errorCode: Int) = done.countDown()
                    override fun onServiceLost() {}
                    override fun onServiceInfoCallbackUnregistered() {}
                }
                nsd.registerServiceInfoCallback(info, Runnable::run, callback)
                done.await(5, java.util.concurrent.TimeUnit.SECONDS)
                runCatching { nsd.unregisterServiceInfoCallback(callback) }
            } else {
                @Suppress("DEPRECATION")
                nsd.resolveService(info, object : NsdManager.ResolveListener {
                    override fun onServiceResolved(resolved: NsdServiceInfo) = found(resolved)
                    override fun onResolveFailed(info: NsdServiceInfo, errorCode: Int) = done.countDown()
                })
                done.await(5, java.util.concurrent.TimeUnit.SECONDS)
            }
        }
    }

    private fun ownAddresses(): Set<String> = try {
        java.net.NetworkInterface.getNetworkInterfaces().asSequence()
            .flatMap { it.inetAddresses.asSequence() }
            .mapNotNull { it.hostAddress }
            .toSet()
    } catch (_: java.net.SocketException) {
        emptySet()
    }

    private fun ipv4(info: NsdServiceInfo): String? =
        if (Build.VERSION.SDK_INT >= 34) {
            info.hostAddresses.firstOrNull { it is Inet4Address }?.hostAddress
        } else {
            @Suppress("DEPRECATION")
            info.host?.takeIf { it is Inet4Address }?.hostAddress
        }

    companion object {
        const val SERVICE = "_airplay._tcp"
        private const val PRUNE_AFTER_MS = 5_000L
    }
}
