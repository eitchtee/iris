package com.iris.android.core

import com.iris.android.data.FollowMode
import com.iris.android.data.MediaTransportPref
import com.iris.android.data.StreamQuality
import kotlinx.serialization.ExperimentalSerializationApi
import kotlinx.serialization.SerialName
import kotlinx.serialization.Serializable
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonClassDiscriminator

/** For everything that crosses the border to [IrisCore], and for files. */
val json = Json {
    ignoreUnknownKeys = true
    encodeDefaults = true
    explicitNulls = false
}

@Serializable
data class SessionConfig(
    val addresses: List<String>,
    val deviceName: String,
    val pinnedCert: String?,
    val mediaTransport: MediaTransportPref,
    val hevc: Boolean,
    /** Asks for the host's cameras and microphone, and nothing else. */
    val cameraMonitor: Boolean = false,
    /** Only sends input, and gets nothing of the host's screen. */
    val remoteControl: Boolean = false,
)

@Serializable
enum class VideoCodec(val label: String) {
    @SerialName("h264") H264("H.264"),
    @SerialName("hevc") HEVC("HEVC"),
    @SerialName("av1") AV1("AV1"),
}

@Serializable
enum class MediaTransport(val label: String) {
    @SerialName("tcp") TCP("TCP"),
    @SerialName("quic") QUIC("QUIC"),
}

@Serializable
enum class InputMode {
    @SerialName("desktop") DESKTOP,
    @SerialName("game") GAME,
}

/** What this device asks of the host. */
@Serializable
sealed interface SessionControl {
    @Serializable @SerialName("selectDisplay")
    data class SelectDisplay(val displayId: String) : SessionControl

    @Serializable @SerialName("setFollowMode")
    data class SetFollowMode(val mode: FollowMode) : SessionControl

    @Serializable @SerialName("setVideoCodec")
    data class SetVideoCodec(val codec: VideoCodec) : SessionControl

    @Serializable @SerialName("setStreamQuality")
    data class SetStreamQuality(val quality: StreamQuality) : SessionControl

    @Serializable @SerialName("setMediaTransport")
    data class SetMediaTransport(val transport: MediaTransportPref) : SessionControl

    @Serializable @SerialName("setInputMode")
    data class SetInputMode(val mode: InputMode) : SessionControl

    @Serializable @SerialName("setKeepHostAwake")
    data class SetKeepHostAwake(val enabled: Boolean) : SessionControl

    @Serializable @SerialName("setTargetFps")
    data class SetTargetFps(val fps: Int) : SessionControl

    @Serializable @SerialName("setBitrateLimit")
    data class SetBitrateLimit(val mbps: Int) : SessionControl

    /** Without a size, the host's display gets its own resolution back. */
    @Serializable @SerialName("setPreferredResolution")
    data class SetPreferredResolution(val width: Int, val height: Int) : SessionControl

    @Serializable @SerialName("hostAction")
    data class Run(val action: HostAction) : SessionControl

    @Serializable @SerialName("setPrivacyScreen")
    data class SetPrivacyScreen(val enabled: Boolean) : SessionControl

    @Serializable @SerialName("setHostAudioMute")
    data class SetHostAudioMute(val muted: Boolean) : SessionControl

    @Serializable @SerialName("setShowHostCursor")
    data class SetShowHostCursor(val show: Boolean) : SessionControl

    @Serializable @SerialName("clipboardUpdate")
    data class ClipboardUpdate(val text: String) : SessionControl

    /** All that a camera monitor gets from now on. */
    @Serializable @SerialName("setCameraMonitor")
    data class SetCameraMonitor(val cameraIds: List<String>, val listenMic: Boolean) : SessionControl

    @Serializable @SerialName("requestKeyframe")
    data object RequestKeyframe : SessionControl

    @Serializable @SerialName("sendSas")
    data object SendSas : SessionControl

    @Serializable @SerialName("wakeDisplay")
    data object WakeDisplay : SessionControl
}

/** The names are those of the protocol. */
@Serializable
enum class HostAction {
    @SerialName("lock") LOCK,
    @SerialName("task_manager") TASK_MANAGER,
    @SerialName("restart") RESTART,
}

@Serializable
data class DisplayInfo(
    val id: String,
    val name: String,
    val width: Int,
    val height: Int,
    @SerialName("is_primary") val isPrimary: Boolean,
)

@Serializable
data class CameraInfo(val id: String, val name: String)

@Serializable
enum class DesktopState {
    @SerialName("user_desktop") USER_DESKTOP,
    @SerialName("lock_screen") LOCK_SCREEN,
    @SerialName("secure_uac") SECURE_UAC,
    @SerialName("unknown") UNKNOWN,
}

/** The host's cursor. The names are those of the protocol. */
@OptIn(ExperimentalSerializationApi::class)
@Serializable
@JsonClassDiscriminator("kind")
sealed interface CursorShape {
    @Serializable @SerialName("hidden")
    data object Hidden : CursorShape

    @Serializable @SerialName("standard")
    data class Standard(val cursor: String) : CursorShape

    /** [rgba] is in base64. */
    @Serializable @SerialName("custom")
    data class Custom(
        val hash: ULong,
        val width: Int,
        val height: Int,
        @SerialName("hotspot_x") val hotspotX: Int,
        @SerialName("hotspot_y") val hotspotY: Int,
        val rgba: String,
    ) : CursorShape

    @Serializable @SerialName("cached")
    data class Cached(val hash: ULong) : CursorShape
}

@Serializable
sealed interface SessionEvent {
    @Serializable @SerialName("pairingRequired")
    data class PairingRequired(val hostName: String, val hostId: String) : SessionEvent

    @Serializable @SerialName("connected")
    data class Connected(
        val name: String,
        val address: String,
        /** Where else the host says it can be reached. */
        val advertisedAddresses: List<String> = emptyList(),
        val macAddresses: List<String> = emptyList(),
        val deviceId: String,
        val capabilities: Int,
        val certSha256: String,
    ) : SessionEvent

    @Serializable @SerialName("displays")
    data class Displays(val displays: List<DisplayInfo>, val streamed: String? = null) : SessionEvent

    @Serializable @SerialName("stats")
    data class Stats(
        val fps: Float,
        val bitrateKbps: Int,
        val encodeMs: Float,
        val rttMs: Float? = null,
        val codec: VideoCodec,
        val transport: MediaTransport,
        val width: Int,
        val height: Int,
    ) : SessionEvent

    @Serializable @SerialName("transport")
    data class Transport(val transport: MediaTransport) : SessionEvent

    @Serializable @SerialName("clipboard")
    data class Clipboard(val text: String? = null) : SessionEvent

    @Serializable @SerialName("desktopState")
    data class Desktop(val state: DesktopState) : SessionEvent

    @Serializable @SerialName("mouseGrabChanged")
    data class MouseGrabChanged(val grabbed: Boolean) : SessionEvent

    /** Someone at the host has turned it off. */
    @Serializable @SerialName("privacyScreenEnded")
    data object PrivacyScreenEnded : SessionEvent

    @Serializable @SerialName("cursorShape")
    data class Cursor(val shape: CursorShape) : SessionEvent

    /** Speeds from 0 to 65535, from now on. */
    @Serializable @SerialName("gamepadRumble")
    data class GamepadRumble(val index: Int, val lowFreq: Int, val highFreq: Int) : SessionEvent

    @Serializable @SerialName("cameras")
    data class Cameras(val cameras: List<CameraInfo>) : SessionEvent

    /** The link was lost. [Connected] follows once a retry succeeds. */
    @Serializable @SerialName("error")
    data class Error(val attempt: Int, val reason: String) : SessionEvent

    /** Always the last one. */
    @Serializable @SerialName("disconnected")
    data class Disconnected(val reason: String) : SessionEvent
}

/** Bits of [SessionEvent.Connected.capabilities] that the app looks at. */
object Capabilities {
    const val GAME_MODE = 1 shl 0
    const val AUTO_FOLLOW = 1 shl 2
    const val CLIPBOARD = 1 shl 3
    const val FILE_TRANSFER = 1 shl 4
    const val REMOTE_UNLOCK_SAS = 1 shl 5
    const val HOST_AUDIO_MUTE = 1 shl 10
    const val HOST_CURSOR = 1 shl 11
    const val HEVC = 1 shl 13
    const val QUIC_MEDIA = 1 shl 14
    const val STREAM_QUALITY = 1 shl 15
    const val KEEP_AWAKE = 1 shl 16
    const val GAMEPAD = 1 shl 17
    const val TARGET_FPS = 1 shl 18
    const val HOST_ACTIONS = 1 shl 19
    const val PRIVACY_SCREEN = 1 shl 20
    const val MATCH_RESOLUTION = 1 shl 21
    const val MIC = 1 shl 22
    const val MIC_VIRTUAL_DEVICE = 1 shl 23
    const val BITRATE_LIMIT = 1 shl 25
}
