package com.iris.android.session

import android.graphics.BitmapFactory
import android.media.AudioFormat
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.asImageBitmap
import com.iris.android.core.CameraInfo
import com.iris.android.core.IrisCore
import com.iris.android.core.SessionConfig
import com.iris.android.core.SessionControl
import com.iris.android.core.SessionEvent
import com.iris.android.core.json
import com.iris.android.data.MediaTransportPref
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.update

/** The host sends 50 packets of sound a second. */
private const val SILENT_AFTER_MS = 1_000L

/** Longer than the host needs to open a camera again in another size. */
private const val STILL_AFTER_MS = 5_000L
private const val CHECK_MS = 1_000L

/** What was shown or heard last. [at] is in milliseconds since the start of the device. */
data class Newest<T>(val value: T, val at: Long)

data class CameraMonitorState(
    val phase: Phase = Phase.Connecting,
    val hostName: String,
    /** `null` until the host has listed them. */
    val cameras: List<CameraInfo>? = null,
    /** By the ID of the camera. */
    val pictures: Map<String, Newest<ImageBitmap>> = emptyMap(),
    /** IDs of the cameras that the user turned off. They stay so when the connection comes back. */
    val off: Set<String> = emptySet(),
    /** ID of the camera that is shown alone. */
    val solo: String? = null,
    val listening: Boolean = true,
    /** When there was sound last. */
    val heardAt: Long? = null,
) {
    /** The camera that is alone, or all that are on. */
    val visible: List<CameraInfo>
        get() {
            val on = cameras.orEmpty().filter { it.id !in off }
            return on.filter { it.id == solo }.ifEmpty { on }
        }

    /** What the host has to send, once it has said what there is. */
    val wanted get() = cameras?.let { SessionControl.SetCameraMonitor(it.map(CameraInfo::id) - off, listening) }

    fun toggleCamera(id: String) =
        if (id in off) copy(off = off - id)
        else copy(off = off + id, solo = solo.takeIf { it != id }, pictures = pictures - id)

    fun toggleSolo(id: String) = copy(solo = if (solo == null) id else null)

    /** Without what has stopped, which must not look live. */
    fun forgetOld(now: Long) = copy(
        pictures = pictures.filterValues { now - it.at <= STILL_AFTER_MS },
        heardAt = heardAt?.takeIf { now - it <= SILENT_AFTER_MS },
    )

    /** For another connection, or none. */
    fun enter(phase: Phase) = copy(phase = phase, cameras = null, pictures = emptyMap(), heardAt = null)
}

/** Shows the cameras of a host and plays its microphone. Everything here runs on the main thread. */
class CameraMonitor(addresses: List<String>, hostName: String, pinnedCert: String, deviceName: String) {
    private val main = Handler(Looper.getMainLooper())
    private val mutableState = MutableStateFlow(CameraMonitorState(hostName = hostName))
    val state: StateFlow<CameraMonitorState> = mutableState
    private val audio = AudioPlayer(AudioFormat.CHANNEL_OUT_MONO)
    private var closed = false

    /** On a thread of the core. */
    private val callback = object : IrisCore.Callback {
        override fun onVideoFrame(
            codec: Int,
            keyframe: Boolean,
            timestampUs: Long,
            displayGen: Int,
            data: ByteArray,
        ) = Unit

        override fun onAudioFrame(timestampUs: Long, pcmData: ByteArray) = Unit

        override fun onCameraFrame(index: Int, jpeg: ByteArray) {
            // The next one comes soon if this one is damaged.
            val picture = BitmapFactory.decodeByteArray(jpeg, 0, jpeg.size)?.asImageBitmap() ?: return
            val newest = Newest(picture, SystemClock.elapsedRealtime())
            mutableState.update { state ->
                val id = state.cameras?.getOrNull(index)?.id
                // One that was turned off may still have had a picture on its way.
                if (id == null || id in state.off) state else state.copy(pictures = state.pictures + (id to newest))
            }
        }

        override fun onHostMic(pcmData: ByteArray) {
            audio.push(pcmData)
            val now = SystemClock.elapsedRealtime()
            mutableState.update { state ->
                // Half as often as it is needed, because every change draws the screen again.
                val known = state.heardAt?.let { now - it < SILENT_AFTER_MS / 2 } == true
                if (known || !state.listening || state.phase != Phase.Live) state else state.copy(heardAt = now)
            }
        }

        override fun onEvent(eventJson: String) {
            // Here, because pictures may follow the list at once.
            val event = json.decodeFromString<SessionEvent>(eventJson)
            if (event is SessionEvent.Cameras) mutableState.update { it.copy(cameras = event.cameras) }
            main.post { if (!closed) handle(event) }
        }
    }

    private val check = object : Runnable {
        override fun run() {
            mutableState.update { it.forgetOld(SystemClock.elapsedRealtime()) }
            main.postDelayed(this, CHECK_MS)
        }
    }

    init {
        val config = SessionConfig(
            addresses = addresses,
            deviceName = deviceName,
            pinnedCert = pinnedCert,
            mediaTransport = MediaTransportPref.TCP,
            hevc = false,
            cameraMonitor = true,
        )
        check.run()
        try {
            IrisCore.connectSession(json.encodeToString(config), callback)
        } catch (error: IllegalStateException) {
            end(error.message.orEmpty())
        }
    }

    private fun handle(event: SessionEvent) {
        when (event) {
            is SessionEvent.PairingRequired ->
                mutableState.update { it.copy(phase = Phase.AwaitingApproval, hostName = event.hostName) }
            is SessionEvent.Connected -> mutableState.update { it.copy(phase = Phase.Live, hostName = event.name) }
            is SessionEvent.Cameras -> watch()
            is SessionEvent.Error -> mutableState.update { it.enter(Phase.Reconnecting) }
            is SessionEvent.Disconnected -> end(event.reason)
            else -> {}
        }
    }

    private fun watch() {
        state.value.wanted?.let { IrisCore.sendControl(json.encodeToString<SessionControl>(it)) }
    }

    fun toggleCamera(id: String) {
        mutableState.update { it.toggleCamera(id) }
        watch()
    }

    fun toggleSolo(id: String) = mutableState.update { it.toggleSolo(id) }

    fun toggleMicrophone() {
        mutableState.update { it.copy(listening = !it.listening, heardAt = null) }
        audio.muted = !state.value.listening
        watch()
    }

    private fun end(reason: String) {
        close()
        mutableState.update { it.enter(Phase.Ended(reason)) }
    }

    /** Ends the connection, if it hasn't ended by itself. */
    fun close() {
        if (closed) return
        closed = true
        main.removeCallbacks(check)
        IrisCore.disconnectSession()
        audio.release()
    }
}
