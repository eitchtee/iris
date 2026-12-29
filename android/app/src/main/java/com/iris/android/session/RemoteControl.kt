package com.iris.android.session

import android.os.Handler
import android.os.Looper
import android.view.KeyEvent
import com.iris.android.core.IrisCore
import com.iris.android.core.SessionConfig
import com.iris.android.core.SessionEvent
import com.iris.android.core.json
import com.iris.android.data.MediaTransportPref
import com.iris.android.input.CoreInput
import com.iris.android.input.MediaKey
import com.iris.android.input.RemotePointer
import com.iris.android.input.SoftKeyboard
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.update

data class RemoteControlState(
    val phase: Phase = Phase.Connecting,
    val hostName: String,
    val softModifiers: Set<SoftKeyboard.Modifier> = emptySet(),
)

/** Points and types on a host without showing its screen. Everything here runs on the main thread. */
class RemoteControl(
    addresses: List<String>,
    hostName: String,
    pinnedCert: String,
    deviceName: String,
    val isMac: Boolean,
    sensitivity: Float,
) {
    private val main = Handler(Looper.getMainLooper())
    private val mutableState = MutableStateFlow(RemoteControlState(hostName = hostName))
    val state: StateFlow<RemoteControlState> = mutableState
    private var closed = false

    val live get() = state.value.phase == Phase.Live
    val input = CoreInput

    /** Only its movement counts, because nobody here knows where it is. */
    val pointer = RemotePointer(input).also {
        it.game = true
        it.sensitivity = sensitivity
    }
    val softKeyboard = SoftKeyboard(input) { held -> mutableState.update { it.copy(softModifiers = held) } }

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

        override fun onEvent(eventJson: String) {
            val event = json.decodeFromString<SessionEvent>(eventJson)
            main.post { if (!closed) handle(event) }
        }
    }

    init {
        val config = SessionConfig(
            addresses = addresses,
            deviceName = deviceName,
            pinnedCert = pinnedCert,
            mediaTransport = MediaTransportPref.TCP,
            hevc = false,
            remoteControl = true,
        )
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
            is SessionEvent.Error -> {
                mutableState.update { it.copy(phase = Phase.Reconnecting) }
                softKeyboard.reset()
            }
            is SessionEvent.Disconnected -> end(event.reason)
            else -> {}
        }
    }

    /** The volume buttons of this device are those of the host. Returns whether [event] is from one. */
    fun onKey(event: KeyEvent): Boolean {
        val key = when (event.keyCode) {
            KeyEvent.KEYCODE_VOLUME_UP -> MediaKey.VOLUME_UP
            KeyEvent.KEYCODE_VOLUME_DOWN -> MediaKey.VOLUME_DOWN
            KeyEvent.KEYCODE_VOLUME_MUTE -> MediaKey.MUTE
            else -> return false
        }
        if (!live) return false
        if (event.action == KeyEvent.ACTION_DOWN) softKeyboard.press(key.keySym)
        return true
    }

    /** For when the app loses the focus. */
    fun releaseInput() {
        softKeyboard.reset()
        input.releaseAll()
    }

    private fun end(reason: String) {
        close()
        mutableState.update { it.copy(phase = Phase.Ended(reason)) }
    }

    /** Ends the connection, if it hasn't ended by itself. */
    fun close() {
        if (closed) return
        closed = true
        IrisCore.disconnectSession()
    }
}
