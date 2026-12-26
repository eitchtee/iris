package com.iris.android.data

import android.content.Context
import android.net.nsd.NsdManager
import android.net.nsd.NsdServiceInfo
import android.os.Build
import java.io.IOException
import java.net.Inet4Address
import java.net.Inet6Address
import java.net.InetAddress
import java.net.InetSocketAddress
import java.net.Socket
import kotlin.coroutines.resume
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.channels.awaitClose
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.callbackFlow
import kotlinx.coroutines.flow.flowOn
import kotlinx.coroutines.launch
import kotlinx.coroutines.suspendCancellableCoroutine

private const val SERVICE = "_iris._tcp."
private const val PROBE_TIMEOUT_MS = 500
private const val RESOLVE_ATTEMPTS = 3
private const val RESOLVE_INTERVAL_MS = 700L

/** Lists the hosts on the local network while collected. Networks that block mDNS have none. */
fun nearbyHosts(context: Context, ownId: String): Flow<List<NearbyHost>> = callbackFlow {
    val manager = context.getSystemService(NsdManager::class.java)
    // By the name of the service, which is all that a loss tells.
    val hosts = sortedMapOf<String, NearbyHost>()
    // Older versions of Android resolve one service at a time.
    val changes = Channel<Pair<NsdServiceInfo, Boolean>>(Channel.UNLIMITED)
    launch {
        trySend(emptyList())
        for ((service, found) in changes) {
            hosts.remove(service.serviceName)
            if (found) {
                var host: NearbyHost? = null
                // The IPv4 address can arrive a moment after the others.
                for (attempt in 1..RESOLVE_ATTEMPTS) {
                    host = manager.resolve(service)?.let(::describe) ?: host
                    if (host != null && !host.address.startsWith('[')) break
                    delay(RESOLVE_INTERVAL_MS)
                }
                if (host != null && host.deviceId != ownId) hosts[service.serviceName] = host
            }
            trySend(hosts.values.distinctBy { it.deviceId })
        }
    }
    val listener = object : NsdManager.DiscoveryListener {
        override fun onServiceFound(service: NsdServiceInfo) {
            changes.trySend(service to true)
        }

        override fun onServiceLost(service: NsdServiceInfo) {
            changes.trySend(service to false)
        }

        override fun onDiscoveryStarted(type: String) = Unit
        override fun onDiscoveryStopped(type: String) = Unit
        override fun onStartDiscoveryFailed(type: String, error: Int) = Unit
        override fun onStopDiscoveryFailed(type: String, error: Int) = Unit
    }
    manager.discoverServices(SERVICE, NsdManager.PROTOCOL_DNS_SD, listener)
    awaitClose {
        // Throws if the start has failed.
        runCatching { manager.stopServiceDiscovery(listener) }
    }
}.flowOn(Dispatchers.IO)

private suspend fun NsdManager.resolve(service: NsdServiceInfo): NsdServiceInfo? =
    suspendCancellableCoroutine { continuation ->
        val listener = object : NsdManager.ResolveListener {
            override fun onServiceResolved(resolved: NsdServiceInfo) = continuation.resume(resolved)
            override fun onResolveFailed(service: NsdServiceInfo, error: Int) = continuation.resume(null)
        }
        // Its successor needs Android 14.
        @Suppress("DEPRECATION")
        resolveService(service, listener)
    }

private fun describe(service: NsdServiceInfo): NearbyHost? {
    fun text(key: String) = service.attributes[key]?.toString(Charsets.UTF_8)?.takeIf { it.isNotBlank() }
    val id = text("id") ?: return null
    val addresses = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
        service.hostAddresses
    } else {
        @Suppress("DEPRECATION")
        listOfNotNull(service.host)
    }
    // Providers and privacy extensions keep changing IPv6 addresses.
    val best = addresses.filterIsInstance<Inet4Address>().ifEmpty {
        // These lead nowhere without the name of the network interface, which is no part of an address.
        addresses.filterNot { it.isLinkLocalAddress }
    }
    // Hosts also announce the addresses of virtual networks that only they can reach.
    val address = best.find { answers(it, service.port) } ?: best.firstOrNull() ?: return null
    return NearbyHost(
        deviceId = id,
        name = text("name") ?: id,
        os = when (text("os")) {
            "macos" -> HostOs.MACOS
            "windows" -> HostOs.WINDOWS
            else -> null
        },
        address = format(address, service.port),
    )
}

private fun answers(address: InetAddress, port: Int): Boolean = try {
    Socket().use { it.connect(InetSocketAddress(address, port), PROBE_TIMEOUT_MS) }
    true
} catch (_: IOException) {
    false
}

private fun format(address: InetAddress, port: Int): String {
    val host = address.hostAddress.orEmpty()
    return if (address is Inet6Address) "[$host]:$port" else "$host:$port"
}
