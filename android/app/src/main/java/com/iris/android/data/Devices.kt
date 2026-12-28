package com.iris.android.data

import kotlinx.serialization.SerialName
import kotlinx.serialization.Serializable

@Serializable
enum class HostOs(val label: String) {
    @SerialName("macos") MACOS("macOS"),
    @SerialName("windows") WINDOWS("Windows"),
}

@Serializable
enum class VideoCodecPref(val label: String) {
    @SerialName("auto") AUTO("Auto"),
    @SerialName("h264") H264("H.264"),
    @SerialName("hevc") HEVC("HEVC"),
}

@Serializable
enum class StreamQuality(val label: String) {
    @SerialName("balanced") BALANCED("Balanced"),
    @SerialName("sharp") SHARP("Sharp"),
    @SerialName("native") NATIVE("Native"),
}

@Serializable
enum class MediaTransportPref(val label: String) {
    @SerialName("auto") AUTO("Auto"),
    @SerialName("quic") QUIC("QUIC"),
    @SerialName("tcp") TCP("TCP"),
}

@Serializable
enum class FollowMode(val label: String) {
    @SerialName("off") OFF("Off"),
    @SerialName("cursor") CURSOR("Cursor"),
    @SerialName("active_window") ACTIVE_WINDOW("Window"),
    @SerialName("both") BOTH("Both"),
}

@Serializable
enum class TouchMode(val label: String) {
    @SerialName("trackpad") TRACKPAD("Trackpad"),
    @SerialName("direct") DIRECT("Direct Touch"),
}

/** What the user last chose in sessions with one host. */
@Serializable
data class HostSessionPrefs(
    /** `null` for the host's primary display. */
    val displayId: String? = null,
    val followMode: FollowMode = FollowMode.OFF,
    val videoCodec: VideoCodecPref = VideoCodecPref.AUTO,
    val streamQuality: StreamQuality = StreamQuality.BALANCED,
    val mediaTransport: MediaTransportPref = MediaTransportPref.AUTO,
    /** `null` follows the settings of the app. */
    val touchMode: TouchMode? = null,
    /** Sends Ctrl as Cmd or Win, and the other way round. */
    val swapCtrlMeta: Boolean = false,
    val autoGameMode: Boolean = true,
    val shareClipboard: Boolean = true,
    val showHostCursor: Boolean = false,
    /** Silences the host's sound on this device. */
    val audioMuted: Boolean = false,
    /** Silences the host's own speakers. */
    val hostAudioMuted: Boolean = false,
    val keepClientAwake: Boolean = true,
    val keepHostAwake: Boolean = true,
    val showStats: Boolean = false,
    /** For touch as a trackpad, and for mice. 1 leaves mice to Android. */
    val pointerSensitivity: Float = 1f,
    /** Whether the gamepad on the screen shows. */
    val virtualGamepad: Boolean = false,
    val virtualGamepadOpacity: Float = 0.55f,
    val virtualGamepadScale: Float = 1f,
    /** One of [TARGET_FPS]. */
    val targetFps: Int = DEFAULT_TARGET_FPS,
    /** In megabits a second, one of [BITRATE_LIMITS]. */
    val bitrateLimit: Int = AUTO_BITRATE,
    /** Has the host's displays take the resolution closest to this screen while connected. */
    val matchResolution: Boolean = false,
)

/** The frame rates that hosts know. */
val TARGET_FPS = listOf(AUTO_FPS, 30, 60, 90, 120)

/** As many as the host's display shows, within limits. */
const val AUTO_FPS = 0

/** How every session starts. */
const val DEFAULT_TARGET_FPS = AUTO_FPS

/** The most megabits of video a second. */
val BITRATE_LIMITS = listOf(AUTO_BITRATE, 5, 10, 20, 50, 100)

/** Leaves it to the host. How every session starts. */
const val AUTO_BITRATE = 0

/** A host that has accepted this device. Its certificate identifies it. */
@Serializable
data class SavedDevice(
    val certSha256: String,
    val deviceId: String,
    val name: String,
    /** Whether the user chose [name]. Otherwise it follows the host's own. */
    val customName: Boolean = false,
    val os: HostOs? = null,
    /** Normalized, by [rank], and the one that last worked first among its equals. */
    val addresses: List<String>,
    /** What wakes the host over Wake-on-LAN, as `AA:BB:CC:DD:EE:FF`. */
    val macAddresses: List<String> = emptyList(),
    val prefs: HostSessionPrefs = HostSessionPrefs(),
) {
    val address get() = addresses.first()
}

/** A host that announces itself on the local network. */
data class NearbyHost(val deviceId: String, val name: String, val os: HostOs?, val address: String)

/**
 * Adds [device], or updates the entry of the same host and keeps what the user chose there. The first
 * address of [device] is where it answered, and a new host takes that one away from the host that had
 * it. The others are only what the host says, and hosts on different networks can have the same.
 */
fun List<SavedDevice>.withConnected(device: SavedDevice): List<SavedDevice> {
    val known = find { it.certSha256 == device.certSha256 }
        ?: return mapNotNull { other ->
            val left = other.addresses - device.address
            if (left.isEmpty()) null else other.copy(addresses = left)
        } + device.copy(addresses = device.addresses.bestFirst())
    val updated = known.copy(
        name = if (known.customName) known.name else device.name,
        os = device.os ?: known.os,
        addresses = (device.addresses + known.addresses).bestFirst(),
        macAddresses = (known.macAddresses + device.macAddresses).distinct(),
    )
    return map { if (it === known) updated else it }
}

/** Every address to try, best first: where the host announces itself now, then where it was. */
fun SavedDevice.candidates(nearby: List<NearbyHost>): List<String> {
    // Whoever connects checks the certificate, because an announced ID proves nothing.
    val announced = nearby.filter { it.deviceId == deviceId }.map { it.address }
    return (announced + addresses).bestFirst()
}

private fun List<String>.bestFirst() = distinct().sortedBy(::rank)

/**
 * The local network, then Tailscale, then names, which may not resolve, and IPv6 last, because
 * providers and privacy extensions keep changing it.
 */
private fun rank(address: String): Int {
    val host = hostOf(address)
    if (':' in host) return 3
    val octets = host.split('.').map { it.toIntOrNull() ?: return 2 }
    return if (octets[0] == 100 && octets.getOrNull(1) in 64..127) 1 else 0
}

/**
 * The saved device that a typed address means, if any, and every address to try, best first.
 * [typed] is normalized, and [portTyped] tells whether its port is the user's choice.
 */
fun resolveTyped(
    typed: String,
    portTyped: Boolean,
    saved: List<SavedDevice>,
    nearby: List<NearbyHost>,
): Pair<SavedDevice?, List<String>> {
    val host = hostOf(typed)
    val name = baseName(host)
    val machineName = '.' !in name && ':' !in name
    saved.find { typed in it.addresses }?.let { device ->
        val candidates = device.candidates(nearby)
        // The system's DNS may not know a machine's name, so what is known goes first.
        return device to if (machineName) candidates - typed + typed else listOf(typed) + (candidates - typed)
    }
    // Behind a router, another port of the same address can be another machine.
    if (portTyped && !machineName) return null to listOf(typed)
    val found = nearby.find { baseName(it.name) == name || hostOf(it.address) == host }
    val known = saved.find { device ->
        baseName(device.name) == name ||
            device.addresses.any { baseName(hostOf(it)) == name }
    } ?: saved.find { it.deviceId == found?.deviceId }
    val resolved = known?.candidates(nearby) ?: listOfNotNull(found?.address)
    val port = typed.substringAfterLast(':')
    val candidates = if (portTyped) resolved.map { "${it.substringBeforeLast(':')}:$port" } else resolved
    return known to (candidates + typed).distinct()
}

/** The host of a normalized `host:port`. */
private fun hostOf(address: String) = address.substringBeforeLast(':').trim('[', ']')

/** A device's name without what the local network or Tailscale adds to it. */
private fun baseName(name: String): String {
    val lower = name.trimEnd('.').lowercase()
    return if (lower.endsWith(".ts.net")) lower.substringBefore('.') else lower.removeSuffix(".local")
}
