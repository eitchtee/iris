package com.iris.android.core

/** The network client, in `crates/iris-android-core`. It has one session at a time. */
object IrisCore {
    init {
        System.loadLibrary("iris_android_core")
    }

    /** Called in order, on a thread of the session's own. */
    interface Callback {
        /** [codec] is [CODEC_H264] or [CODEC_HEVC], [data] has NAL units in Annex B format. */
        fun onVideoFrame(codec: Int, keyframe: Boolean, timestampUs: Long, displayGen: Int, data: ByteArray)

        /** 48 kHz, stereo, 16 bits, little-endian. */
        fun onAudioFrame(timestampUs: Long, pcmData: ByteArray)

        /** Only for a camera monitor. [index] is the place in [SessionEvent.Cameras]. */
        fun onCameraFrame(index: Int, jpeg: ByteArray) = Unit

        /** Only for a camera monitor. In the format of [sendMic]. */
        fun onHostMic(pcmData: ByteArray) = Unit

        /** A [SessionEvent]. */
        fun onEvent(eventJson: String)
    }

    const val CODEC_H264 = 0
    const val CODEC_HEVC = 1

    /** Loads or makes the key of this device, and returns its ID. Everything else needs this first. */
    external fun initIdentity(dataDir: String): String

    /** Adds the default port. `null` if it is not an address. */
    external fun normalizeAddress(address: String): String?

    /** Takes a [SessionConfig]. Ends the session before, if there is one. */
    external fun connectSession(configJson: String, callbackObj: Callback)

    external fun disconnectSession()

    /** From 0 to 1 across the streamed display. */
    external fun sendMouseMove(x: Float, y: Float)

    /** 1 is left, 2 right, 3 middle, 4 back and 5 forward. */
    external fun sendMouseButton(button: Int, down: Boolean)

    /** In notches. Positive is right and up. */
    external fun sendMouseScroll(dx: Float, dy: Float)

    external fun sendMouseRelative(dx: Int, dy: Int)

    /** An X11 keysym. */
    external fun sendKey(keySym: Int, down: Boolean)

    external fun sendRawKey(hidUsage: Int, down: Boolean)

    /**
     * Everything that is held on the gamepad [index], from 0 to 3. The units are those of the protocol.
     * The core repeats it as needed, and only hosts with [Capabilities.GAMEPAD] get it.
     */
    external fun sendGamepad(
        index: Int,
        buttons: Int,
        leftTrigger: Int,
        rightTrigger: Int,
        lx: Int,
        ly: Int,
        rx: Int,
        ry: Int,
    )

    /** 20 ms of the microphone: 48 kHz, mono, 16 bits, little-endian. Only hosts with [Capabilities.MIC] get it. */
    external fun sendMic(pcmData: ByteArray)

    external fun sendText(text: String)

    external fun releaseAllKeys()

    /** Takes a [SessionControl]. */
    external fun sendControl(commandJson: String)

    // These block until they are through or the connection is lost. A failure is `{"error": "<reason>"}`.

    /** The host's answer to `/files/list`, see `docs/PROTOCOL.md`. An empty [path] is the list of drives. */
    external fun listFiles(path: String): String

    /** Returns `ok`. Leaves an incomplete file behind if it fails. */
    external fun downloadFile(remotePath: String, localPath: String): String

    /** Returns `ok`. Never replaces a file. */
    external fun uploadFile(localPath: String, remotePath: String): String
}
