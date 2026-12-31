package com.iris.android.session

import android.Manifest
import android.content.Context
import android.os.Handler
import android.os.Looper
import android.view.KeyCharacterMap
import android.view.Surface
import android.widget.Toast
import androidx.annotation.RequiresPermission
import com.iris.android.core.Capabilities
import com.iris.android.core.DesktopState
import com.iris.android.core.DisplayInfo
import com.iris.android.core.HostAction
import com.iris.android.core.InputMode
import com.iris.android.core.IrisCore
import com.iris.android.core.MediaTransport
import com.iris.android.core.SessionConfig
import com.iris.android.core.SessionControl
import com.iris.android.core.SessionEvent
import com.iris.android.core.VideoCodec
import com.iris.android.core.json
import com.iris.android.data.AUTO_BITRATE
import com.iris.android.data.DEFAULT_TARGET_FPS
import com.iris.android.data.HostSessionPrefs
import com.iris.android.data.MediaTransportPref
import com.iris.android.data.StreamQuality
import com.iris.android.data.TouchMode
import com.iris.android.data.VideoCodecPref
import com.iris.android.input.CoreInput
import com.iris.android.input.Gamepads
import com.iris.android.input.KeyForwarder
import com.iris.android.input.RemotePointer
import com.iris.android.input.SoftKeyboard
import com.iris.android.input.ViewOnlyInput
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.update

sealed interface Phase {
    data object Connecting : Phase
    data object AwaitingApproval : Phase
    data object Live : Phase
    data object Reconnecting : Phase
    data class Ended(val reason: String) : Phase
}

data class SessionState(
    val phase: Phase = Phase.Connecting,
    val hostName: String,
    val prefs: HostSessionPrefs,
    val capabilities: Int = 0,
    val displays: List<DisplayInfo> = emptyList(),
    val streamedId: String? = null,
    val stats: SessionEvent.Stats? = null,
    val transport: MediaTransport = MediaTransport.TCP,
    val videoWidth: Int = 0,
    val videoHeight: Int = 0,
    val gameMode: Boolean = false,
    /** Sends no input to the host. Every session starts without it. */
    val viewOnly: Boolean = false,
    /** Whether the host gets the microphone. Every connection starts without it. */
    val microphone: Boolean = false,
    /** Whether the host's own displays are black. Every session starts without it. */
    val privacyScreen: Boolean = false,
    val desktop: DesktopState = DesktopState.UNKNOWN,
    val pointerLook: PointerLook = DEFAULT_POINTER,
    val softModifiers: Set<SoftKeyboard.Modifier> = emptySet(),
    val recording: Boolean = false,
    val problem: String? = null,
) {
    fun has(capability: Int) = capabilities and capability != 0

    val streamed get() = displays.find { if (streamedId == null) it.isPrimary else it.id == streamedId }
}

/** One session with a host, from connecting to its end. Everything here runs on the main thread. */
class SessionController(
    private val context: Context,
    addresses: List<String>,
    hostName: String,
    pinnedCert: String?,
    deviceName: String,
    prefs: HostSessionPrefs,
    /** As far as is known before the host has answered. */
    val isMac: Boolean,
    private val onConnected: (SessionEvent.Connected) -> HostSessionPrefs,
    private val savePrefs: (HostSessionPrefs) -> Unit,
) {
    private val main = Handler(Looper.getMainLooper())
    private val mutableState = MutableStateFlow(SessionState(hostName = hostName, prefs = prefs))
    val state: StateFlow<SessionState> = mutableState

    val input = ViewOnlyInput(CoreInput)
    val pointer = RemotePointer(input)
    val keys = KeyForwarder(input, KeyCharacterMap::getDeadChar)
    val gamepads = Gamepads(context, input)
    val softKeyboard = SoftKeyboard(input) { held -> mutableState.update { it.copy(softModifiers = held) } }

    private val decoder = VideoDecoder(
        onSize = { width, height ->
            main.post { mutableState.update { it.copy(videoWidth = width, videoHeight = height, problem = null) } }
        },
        onProblem = { problem -> main.post { mutableState.update { it.copy(problem = problem) } } },
        // Until the session is live there is nobody to ask, and nobody has to: it starts with one.
        requestKeyframe = { main.post { if (live) control(SessionControl.RequestKeyframe) } },
    )
    private val audio = AudioPlayer()
    private var mic: MicCapture? = null
    private val clipboard = ClipboardSync(context) { control(SessionControl.ClipboardUpdate(it)) }
    private val cursors = CursorImages()

    /** Gets the video from the thread of the core. */
    @Volatile
    private var recorder: StreamRecorder? = null
    private var everConnected = false
    private var closed = false

    /** Whether the host's mouse grab started game mode, and not the user. */
    private var gameModeFollows = false
    private var hostGrabbed = false
    private var wantedDisplay: String? = null
    private var width = 0
    private var height = 0

    /** Tells the host the size of the screen, or that it no longer matters. */
    private val sendResolution = Runnable {
        val on = state.value.prefs.matchResolution
        if (!on) control(SessionControl.SetPreferredResolution(0, 0))
        else if (width > 0 && height > 0) control(SessionControl.SetPreferredResolution(width, height))
    }

    private val live get() = state.value.phase == Phase.Live

    private val callback = object : IrisCore.Callback {
        override fun onVideoFrame(
            codec: Int,
            keyframe: Boolean,
            timestampUs: Long,
            displayGen: Int,
            data: ByteArray,
        ) {
            val frame = VideoFrame(codec, keyframe, timestampUs, displayGen, data)
            decoder.push(frame)
            recorder?.push(frame)
        }

        override fun onAudioFrame(timestampUs: Long, pcmData: ByteArray) = audio.push(pcmData)

        override fun onEvent(eventJson: String) {
            val event = json.decodeFromString<SessionEvent>(eventJson)
            main.post { if (!closed) handle(event) }
        }
    }

    init {
        clipboard.start()
        val config = SessionConfig(
            addresses = addresses,
            deviceName = deviceName,
            pinnedCert = pinnedCert,
            mediaTransport = prefs.mediaTransport,
            hevc = VideoDecoder.hasHevc(),
        )
        try {
            IrisCore.connectSession(json.encodeToString(config), callback)
        } catch (error: IllegalStateException) {
            end(error.message.orEmpty())
        }
    }

    private fun control(control: SessionControl) = IrisCore.sendControl(json.encodeToString(control))

    private fun handle(event: SessionEvent) {
        when (event) {
            is SessionEvent.PairingRequired ->
                mutableState.update { it.copy(phase = Phase.AwaitingApproval, hostName = event.hostName) }
            is SessionEvent.Connected -> connected(event)
            is SessionEvent.Displays -> displays(event)
            is SessionEvent.Stats -> mutableState.update { it.copy(stats = event) }
            is SessionEvent.Transport -> {
                mutableState.update { it.copy(transport = event.transport) }
                // Only users who insist on QUIC want to hear that it doesn't work.
                if (state.value.prefs.mediaTransport == MediaTransportPref.QUIC) {
                    val problem = "QUIC doesn't work on this network. Using TCP."
                    mutableState.update {
                        it.copy(problem = if (event.transport == MediaTransport.TCP) problem else null)
                    }
                }
            }
            is SessionEvent.Clipboard -> event.text?.let(clipboard::receive)
            is SessionEvent.Desktop -> mutableState.update { it.copy(desktop = event.state) }
            is SessionEvent.MouseGrabChanged -> followGrab(event.grabbed)
            is SessionEvent.PrivacyScreenEnded -> {
                // Also tells the core, so that a reconnect doesn't turn it on again.
                changePrivacyScreen(false)
                toast("Privacy screen turned off at the host")
            }
            is SessionEvent.Cursor -> {
                val look = cursors.look(event.shape)
                mutableState.update { it.copy(pointerLook = look) }
            }
            // Only a camera monitor gets them.
            is SessionEvent.Cameras -> {}
            is SessionEvent.GamepadRumble -> gamepads.rumble(event.index, event.lowFreq, event.highFreq)
            is SessionEvent.Error -> {
                mutableState.update { it.copy(phase = Phase.Reconnecting) }
                // The connection may come back when the user no longer thinks of it.
                stopMicrophone()
                releaseInput()
                gamepads.release()
            }
            is SessionEvent.Disconnected -> end(event.reason)
        }
    }

    private fun connected(host: SessionEvent.Connected) {
        val prefs = onConnected(host)
        mutableState.update {
            it.copy(
                phase = Phase.Live,
                hostName = host.name,
                prefs = prefs,
                capabilities = host.capabilities,
                transport = MediaTransport.TCP,
                pointerLook = DEFAULT_POINTER,
            )
        }
        clipboard.enabled = prefs.shareClipboard && state.value.has(Capabilities.CLIPBOARD)
        gamepads.enabled = state.value.has(Capabilities.GAMEPAD)
        // The core repeats the choices after a lost link.
        if (!everConnected) restore(prefs)
        everConnected = true
        // The host tells only of a grab, not that there is none.
        hostGrabbed = false
        if (gameModeFollows) changeGameMode(false)
    }

    /** Asks for what differs from how every session starts, as far as the host knows it. */
    private fun restore(prefs: HostSessionPrefs) {
        fun has(capability: Int) = state.value.has(capability)
        if (has(Capabilities.AUTO_FOLLOW)) control(SessionControl.SetFollowMode(prefs.followMode))
        if (prefs.showHostCursor && has(Capabilities.HOST_CURSOR)) {
            control(SessionControl.SetShowHostCursor(true))
        }
        if (codecFor(prefs.videoCodec) != VideoCodec.H264) sendCodec(prefs.videoCodec)
        if (prefs.streamQuality != StreamQuality.BALANCED) {
            control(SessionControl.SetStreamQuality(prefs.streamQuality))
        }
        if (prefs.targetFps != DEFAULT_TARGET_FPS) control(SessionControl.SetTargetFps(prefs.targetFps))
        if (prefs.bitrateLimit != AUTO_BITRATE) control(SessionControl.SetBitrateLimit(prefs.bitrateLimit))
        // Later, so that the display that was chosen last comes first and no other one changes.
        matchResolutionSoon()
        // A host that was saved under another address can have another preference than at the start.
        control(SessionControl.SetMediaTransport(prefs.mediaTransport))
        if (prefs.keepHostAwake) control(SessionControl.SetKeepHostAwake(true))
        // Only to mute: other clients share the host's speakers and may have muted them.
        if (prefs.hostAudioMuted && has(Capabilities.HOST_AUDIO_MUTE)) {
            control(SessionControl.SetHostAudioMute(true))
        }
        audio.muted = prefs.audioMuted
        keys.swapCtrlMeta = prefs.swapCtrlMeta
        wantedDisplay = prefs.displayId
    }

    /** The size of the screen in pixels. */
    fun resize(width: Int, height: Int) {
        if (width == this.width && height == this.height) return
        this.width = width
        this.height = height
        if (live) matchResolutionSoon()
    }

    private fun matchResolutionSoon() {
        main.removeCallbacks(sendResolution)
        if (state.value.prefs.matchResolution) main.postDelayed(sendResolution, RESIZE_WAIT_MS)
    }

    private fun codecFor(pref: VideoCodecPref) =
        if (pref != VideoCodecPref.H264 && state.value.has(Capabilities.HEVC)) VideoCodec.HEVC else VideoCodec.H264

    private fun sendCodec(pref: VideoCodecPref) = control(SessionControl.SetVideoCodec(codecFor(pref)))

    private fun displays(event: SessionEvent.Displays) {
        mutableState.update { it.copy(displays = event.displays, streamedId = event.streamed) }
        state.value.streamed?.let {
            pointer.width = it.width
            pointer.height = it.height
            decoder.setDisplaySize(it.width, it.height)
        }
        val wanted = wantedDisplay ?: return
        wantedDisplay = null
        if (state.value.streamed?.id != wanted && event.displays.any { it.id == wanted }) {
            control(SessionControl.SelectDisplay(wanted))
        }
    }

    private fun followGrab(grabbed: Boolean) {
        hostGrabbed = grabbed
        val state = state.value
        if (!state.prefs.autoGameMode || state.viewOnly) return
        if (grabbed && !state.gameMode) {
            changeGameMode(true)
            gameModeFollows = true
        } else if (!grabbed && gameModeFollows) {
            changeGameMode(false)
        }
    }

    fun changeGameMode(on: Boolean) {
        gameModeFollows = false
        releaseInput()
        pointer.game = on
        keys.game = on
        control(SessionControl.SetInputMode(if (on) InputMode.GAME else InputMode.DESKTOP))
        mutableState.update { it.copy(gameMode = on) }
    }

    fun changeViewOnly(on: Boolean) {
        if (state.value.gameMode) changeGameMode(false)
        releaseInput()
        gamepads.release()
        input.viewOnly = on
        mutableState.update { it.copy(viewOnly = on) }
        if (on) return
        // Has moved here without the host's, and the next tap would click somewhere else.
        pointer.moveTo(pointer.x, pointer.y)
        if (hostGrabbed) followGrab(true)
    }

    @RequiresPermission(Manifest.permission.RECORD_AUDIO)
    fun startMicrophone() {
        // The link can be lost while Android asks the user.
        if (!live || mic != null) return
        lateinit var started: MicCapture
        started = MicCapture {
            main.post {
                if (mic === started) {
                    stopMicrophone()
                    mutableState.update { it.copy(problem = "The microphone can't be used.") }
                }
            }
        }
        mic = started
        mutableState.update { it.copy(microphone = true, problem = null) }
    }

    fun stopMicrophone() {
        mic?.release()
        mic = null
        mutableState.update { it.copy(microphone = false) }
    }

    fun microphoneDenied() =
        mutableState.update { it.copy(problem = "Allow the microphone for Iris in Android's settings.") }

    fun changePrivacyScreen(on: Boolean) {
        control(SessionControl.SetPrivacyScreen(on))
        mutableState.update { it.copy(privacyScreen = on) }
    }

    /** For when the app loses the focus, and before keys change their meaning. */
    fun releaseInput() {
        softKeyboard.reset()
        keys.reset()
    }

    fun selectDisplay(id: String) {
        control(SessionControl.SelectDisplay(id))
        change { it.copy(displayId = id) }
    }

    /** Applies and saves what the user has changed. */
    fun change(change: (HostSessionPrefs) -> HostSessionPrefs) {
        val old = state.value.prefs
        val new = change(old)
        if (new == old) return
        mutableState.update { it.copy(prefs = new) }
        savePrefs(new)
        if (new.followMode != old.followMode) control(SessionControl.SetFollowMode(new.followMode))
        if (new.videoCodec != old.videoCodec) sendCodec(new.videoCodec)
        if (new.streamQuality != old.streamQuality) control(SessionControl.SetStreamQuality(new.streamQuality))
        if (new.targetFps != old.targetFps) control(SessionControl.SetTargetFps(new.targetFps))
        if (new.bitrateLimit != old.bitrateLimit) control(SessionControl.SetBitrateLimit(new.bitrateLimit))
        if (new.matchResolution != old.matchResolution) {
            main.removeCallbacks(sendResolution)
            sendResolution.run()
        }
        if (new.mediaTransport != old.mediaTransport) {
            mutableState.update { it.copy(problem = null) }
            control(SessionControl.SetMediaTransport(new.mediaTransport))
        }
        if (new.showHostCursor != old.showHostCursor) control(SessionControl.SetShowHostCursor(new.showHostCursor))
        if (new.hostAudioMuted != old.hostAudioMuted) control(SessionControl.SetHostAudioMute(new.hostAudioMuted))
        if (new.keepHostAwake != old.keepHostAwake) control(SessionControl.SetKeepHostAwake(new.keepHostAwake))
        if (new.swapCtrlMeta != old.swapCtrlMeta) {
            releaseInput()
            keys.swapCtrlMeta = new.swapCtrlMeta
        }
        if (!new.autoGameMode && gameModeFollows) changeGameMode(false)
        audio.muted = new.audioMuted
        clipboard.enabled = new.shareClipboard && state.value.has(Capabilities.CLIPBOARD)
    }

    /** It goes on when the link is lost and comes back. */
    fun toggleRecording() {
        if (recorder != null) return stopRecording()
        lateinit var own: StreamRecorder
        own = StreamRecorder(
            context,
            onSaved = { name -> toast("Saved recording: $name") },
            onFailed = { reason ->
                toast(if (reason == null) "Nothing was recorded" else "Could not record: $reason")
                main.post { if (recorder === own) stopRecording() }
            },
        )
        recorder = own
        mutableState.update { it.copy(recording = true) }
        control(SessionControl.RequestKeyframe)
    }

    private fun stopRecording() {
        recorder?.stop()
        recorder = null
        mutableState.update { it.copy(recording = false) }
    }

    /** From any thread. */
    private fun toast(text: String) = main.post { Toast.makeText(context, text, Toast.LENGTH_LONG).show() }

    fun sendCtrlAltDel() = control(SessionControl.SendSas)

    fun run(action: HostAction) = control(SessionControl.Run(action))

    fun setSurface(surface: Surface?) = decoder.setSurface(surface)

    fun focusChanged(focused: Boolean) {
        gamepads.focusChanged(focused)
        if (focused) clipboard.check() else releaseInput()
    }

    private fun end(reason: String) {
        mutableState.update { it.copy(phase = Phase.Ended(reason)) }
        close()
    }

    /** Ends the session, if it hasn't ended by itself. */
    fun close() {
        if (closed) return
        closed = true
        main.removeCallbacks(sendResolution)
        stopRecording()
        gamepads.close()
        stopMicrophone()
        IrisCore.disconnectSession()
        clipboard.stop()
        audio.release()
        decoder.release()
    }
}

/** How long the size has to stay before the host's display follows it. */
private const val RESIZE_WAIT_MS = 400L

fun touchModeFor(prefs: HostSessionPrefs, setting: TouchMode?, tablet: Boolean): TouchMode =
    prefs.touchMode ?: setting ?: if (tablet) TouchMode.DIRECT else TouchMode.TRACKPAD
