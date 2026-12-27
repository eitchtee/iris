package com.iris.android.data

import java.io.IOException
import java.net.DatagramPacket
import java.net.DatagramSocket
import java.net.InetAddress
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext

private const val PORT = 9
private val MAC = Regex("[0-9A-Fa-f]{2}(:[0-9A-Fa-f]{2}){5}|[0-9A-Fa-f]{2}(-[0-9A-Fa-f]{2}){5}")

/** Takes `AA:BB:CC:DD:EE:FF` and `AA-BB-CC-DD-EE-FF`. */
fun parseMac(text: String): ByteArray? {
    if (!MAC.matches(text)) return null
    return text.split(':', '-').map { it.toInt(16).toByte() }.toByteArray()
}

fun magicPacket(mac: ByteArray): ByteArray =
    ByteArray(102) { if (it < 6) 0xFF.toByte() else mac[it % 6] }

/**
 * The broadcast address of the LAN that a normalized `host:port` is in.
 *
 * shortcut: takes every LAN for a /24, have hosts tell their prefix when others matter.
 */
fun subnetBroadcast(address: String): String? {
    val octets = address.substringBeforeLast(':').split('.')
        .map { part -> part.toIntOrNull()?.takeIf { it in 0..255 } ?: return null }
    if (octets.size != 4) return null
    val (a, b, c) = octets
    val lan = a == 10 || a == 172 && b in 16..31 || a == 192 && b == 168
    return if (lan) "$a.$b.$c.255" else null
}

/** Throws if no packet got out. Nothing tells whether one arrived. */
suspend fun SavedDevice.wake() = withContext(Dispatchers.IO) {
    val targets = (listOf("255.255.255.255") + addresses.mapNotNull(::subnetBroadcast)).distinct()
    var sent = false
    var problem = IOException("no MAC address")
    DatagramSocket().use { socket ->
        socket.broadcast = true
        for (packet in macAddresses.mapNotNull(::parseMac).map(::magicPacket)) {
            for (target in targets) {
                try {
                    socket.send(DatagramPacket(packet, packet.size, InetAddress.getByName(target), PORT))
                    sent = true
                } catch (error: IOException) {
                    problem = error
                }
            }
        }
    }
    if (!sent) throw problem
}
