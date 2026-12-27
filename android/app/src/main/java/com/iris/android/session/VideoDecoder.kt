package com.iris.android.session

import android.media.MediaCodec
import android.media.MediaCodecInfo.CodecCapabilities.FEATURE_LowLatency
import android.media.MediaCodecList
import android.media.MediaFormat
import android.os.Build
import android.os.Handler
import android.os.HandlerThread
import android.os.SystemClock
import android.util.Log
import android.view.Surface
import com.iris.android.core.IrisCore
import java.nio.ByteBuffer
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit

private const val TAG = "IrisVideo"

/** More than this many pictures behind, the wait for a new keyframe is shorter than catching up. */
private const val MAX_WAITING = 30

/** Hosts want clients to wait this long before they ask again. */
private const val KEYFRAME_INTERVAL_MS = 1000L

class VideoFrame(
    val codec: Int,
    val keyframe: Boolean,
    val timestampUs: Long,
    /** Another one for every new start of the stream. */
    val displayGen: Int,
    val data: ByteArray,
)

fun mimeOf(codec: Int): String =
    if (codec == IrisCore.CODEC_HEVC) MediaFormat.MIMETYPE_VIDEO_HEVC else MediaFormat.MIMETYPE_VIDEO_AVC

fun sameConfig(a: List<ByteArray>, b: List<ByteArray>) =
    a.size == b.size && a.indices.all { a[it].contentEquals(b[it]) }

/**
 * Decodes straight onto a surface. Without one, or after an error, it asks for a keyframe once it can
 * go on. The callbacks come on its own thread.
 */
class VideoDecoder(
    private val onSize: (width: Int, height: Int) -> Unit,
    private val onProblem: (String) -> Unit,
    private val requestKeyframe: () -> Unit,
) {
    // Everything below is only used on this thread, where MediaCodec calls back too.
    private val thread = HandlerThread("iris-video").apply { start() }
    private val handler = Handler(thread.looper)

    private var surface: Surface? = null
    private var decoder: MediaCodec? = null
    private var codec = -1
    private var config = emptyList<ByteArray>()
    private val waiting = ArrayDeque<VideoFrame>()
    private val inputs = ArrayDeque<Int>()

    /** Pictures build on the ones before, so after a gap only a keyframe helps. */
    private var needsKeyframe = true
    private var askedAt = -KEYFRAME_INTERVAL_MS
    private var hintWidth = 1920
    private var hintHeight = 1080

    fun push(frame: VideoFrame) {
        handler.post { receive(frame) }
    }

    /** Size of the streamed display, which the video doesn't exceed. */
    fun setDisplaySize(width: Int, height: Int) {
        handler.post {
            hintWidth = width
            hintHeight = height
        }
    }

    /** Returns only after the old surface is no longer in use, as Android demands. */
    fun setSurface(surface: Surface?) {
        val done = CountDownLatch(1)
        val posted = handler.post {
            stop()
            this.surface = surface
            if (surface != null) askForKeyframe()
            done.countDown()
        }
        // After [release], the thread ends without a look at what is left in its queue.
        while (posted && thread.isAlive && !done.await(50, TimeUnit.MILLISECONDS)) continue
        if (!posted) thread.join()
    }

    fun release() {
        handler.post {
            stop()
            surface = null
            thread.quit()
        }
    }

    private fun receive(frame: VideoFrame) {
        if (surface == null) return
        if (waiting.size >= MAX_WAITING) {
            waiting.clear()
            needsKeyframe = true
        }
        if (frame.keyframe) {
            val config = codecConfig(frame.codec, frame.data)
            // Also after the picture has changed its size, which not all decoders take in passing.
            if (decoder == null || frame.codec != codec || config.isNotEmpty() && !sameConfig(config, this.config)) {
                if (!start(frame.codec, config)) return
            }
            waiting.clear()
            needsKeyframe = false
        } else if (needsKeyframe || frame.codec != codec) {
            askForKeyframe()
            return
        }
        waiting += frame
        feed()
    }

    private fun start(codec: Int, config: List<ByteArray>): Boolean {
        stop()
        val mime = mimeOf(codec)
        try {
            val decoder = MediaCodec.createDecoderByType(mime)
            this.decoder = decoder
            val format = MediaFormat.createVideoFormat(mime, hintWidth, hintHeight).apply {
                config.forEachIndexed { index, set -> setByteBuffer("csd-$index", ByteBuffer.wrap(set)) }
                setInteger(MediaFormat.KEY_PRIORITY, 0)
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R &&
                    decoder.codecInfo.getCapabilitiesForType(mime).isFeatureSupported(FEATURE_LowLatency)
                ) {
                    setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
                }
            }
            decoder.setCallback(Callback(decoder), handler)
            decoder.configure(format, surface, null, 0)
            decoder.start()
        } catch (error: Exception) {
            // MediaCodec has a different exception for each vendor.
            failed(error)
            return false
        }
        this.codec = codec
        this.config = config
        return true
    }

    private fun stop() {
        decoder?.release()
        decoder = null
        inputs.clear()
        waiting.clear()
        needsKeyframe = true
    }

    private fun failed(error: Exception) {
        Log.w(TAG, "The decoder failed", error)
        stop()
        askForKeyframe()
        onProblem("The video can't be decoded: ${error.message ?: error.javaClass.simpleName}")
    }

    private fun askForKeyframe() {
        val now = SystemClock.elapsedRealtime()
        if (now - askedAt < KEYFRAME_INTERVAL_MS) return
        askedAt = now
        requestKeyframe()
    }

    private fun feed() {
        val decoder = decoder ?: return
        try {
            while (inputs.isNotEmpty() && waiting.isNotEmpty()) {
                val index = inputs.removeFirst()
                val frame = waiting.removeFirst()
                decoder.getInputBuffer(index)!!.put(frame.data)
                val flags = if (frame.keyframe) MediaCodec.BUFFER_FLAG_KEY_FRAME else 0
                decoder.queueInputBuffer(index, 0, frame.data.size, frame.timestampUs, flags)
            }
        } catch (error: RuntimeException) {
            failed(error)
        }
    }

    private inner class Callback(private val own: MediaCodec) : MediaCodec.Callback() {
        override fun onInputBufferAvailable(codec: MediaCodec, index: Int) {
            // Calls of the decoder before can still be in the queue of the thread.
            if (own !== decoder) return
            inputs += index
            feed()
        }

        override fun onOutputBufferAvailable(codec: MediaCodec, index: Int, info: MediaCodec.BufferInfo) {
            if (own !== decoder) return
            try {
                codec.releaseOutputBuffer(index, true)
            } catch (error: IllegalStateException) {
                failed(error)
            }
        }

        override fun onOutputFormatChanged(codec: MediaCodec, format: MediaFormat) {
            if (own !== decoder) return
            val cropped = format.containsKey("crop-right") && format.containsKey("crop-bottom")
            if (cropped) {
                onSize(
                    format.getInteger("crop-right") - format.getInteger("crop-left") + 1,
                    format.getInteger("crop-bottom") - format.getInteger("crop-top") + 1,
                )
            } else {
                onSize(format.getInteger(MediaFormat.KEY_WIDTH), format.getInteger(MediaFormat.KEY_HEIGHT))
            }
        }

        override fun onError(codec: MediaCodec, error: MediaCodec.CodecException) {
            if (own === decoder) failed(error)
        }
    }

    companion object {
        /** Whether the device has a decoder for HEVC that keeps up, which those in software don't. */
        fun hasHevc(): Boolean = MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos.any { info ->
            val software = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                info.isSoftwareOnly
            } else {
                info.name.startsWith("OMX.google.") || info.name.startsWith("c2.android.")
            }
            !info.isEncoder && !software &&
                info.supportedTypes.any { it.equals(MediaFormat.MIMETYPE_VIDEO_HEVC, ignoreCase = true) }
        }
    }
}
