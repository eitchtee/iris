package com.iris.android.session

import android.content.Context
import android.media.MediaCodec
import android.media.MediaFormat
import android.media.MediaMuxer
import android.os.Handler
import android.os.HandlerThread
import android.os.SystemClock
import java.nio.ByteBuffer

/**
 * The time since the first picture. The clock of the host starts over with every generation of the
 * stream, so between two of them the time that passed here counts.
 */
class RecordingClock {
    private var last: VideoFrame? = null
    private var lastAtUs = 0L
    private var elapsedUs = 0L

    /** When [frame], which came at [nowUs], shows. Always later than the one before. */
    fun next(frame: VideoFrame, nowUs: Long): Long {
        last?.let {
            val step = if (frame.displayGen == it.displayGen) frame.timestampUs - it.timestampUs else nowUs - lastAtUs
            elapsedUs += step.coerceAtLeast(1)
        }
        last = frame
        lastAtUs = nowUs
        return elapsedUs
    }

    /** Until [nowUs], because hosts send no pictures while nothing changes. */
    fun end(nowUs: Long): Long = elapsedUs + (nowUs - lastAtUs).coerceAtLeast(1)
}

/**
 * Writes the video into the gallery as it comes from the host, starting at the first keyframe. An MP4
 * track has one format, so when the codec or the picture changes, another file begins. The callbacks
 * come on its own thread.
 */
class StreamRecorder(
    private val context: Context,
    private val onSaved: (name: String) -> Unit,
    /** `null` as the reason: there was no keyframe to begin with. After it, nothing is recorded anymore. */
    private val onFailed: (reason: String?) -> Unit,
) {
    private class Segment(val file: CaptureFile, val codec: Int, val config: List<ByteArray>) {
        val muxer = MediaMuxer(file.descriptor.fileDescriptor, MediaMuxer.OutputFormat.MUXER_OUTPUT_MPEG_4)
        val clock = RecordingClock()
        var track = -1
    }

    // Everything below is only used on this thread.
    private val thread = HandlerThread("iris-recorder").apply { start() }
    private val handler = Handler(thread.looper)
    private var segment: Segment? = null
    private var done = false

    fun push(frame: VideoFrame) {
        handler.post {
            if (done) return@post
            try {
                write(frame)
            } catch (error: Exception) {
                // MediaMuxer has many different exceptions.
                done = true
                runCatching { finish() }
                onFailed(error.message ?: error.javaClass.simpleName)
            }
        }
    }

    /** Completes the file. */
    fun stop() {
        handler.post {
            if (done) return@post
            done = true
            try {
                if (!finish()) onFailed(null)
            } catch (error: Exception) {
                onFailed(error.message ?: error.javaClass.simpleName)
            }
        }
        thread.quitSafely()
    }

    private fun write(frame: VideoFrame) {
        if (frame.keyframe) {
            val config = codecConfig(frame.codec, frame.data)
            val current = segment
            if (current == null || current.codec != frame.codec || !sameConfig(config, current.config)) {
                finish()
                start(frame, config)
            }
        }
        val segment = segment ?: return
        val sample = withLongStartCodes(frame.data)
        val info = MediaCodec.BufferInfo().apply {
            val flags = if (frame.keyframe) MediaCodec.BUFFER_FLAG_KEY_FRAME else 0
            set(0, sample.remaining(), segment.clock.next(frame, nowUs()), flags)
        }
        segment.muxer.writeSampleData(segment.track, sample, info)
    }

    private fun start(frame: VideoFrame, config: List<ByteArray>) {
        val size = videoSize(frame.codec, frame.data)
        if (config.isEmpty() || size == null) throw IllegalArgumentException("This video can't be recorded")
        val file = CaptureFile.create(context, CaptureKind.RECORDING)
        try {
            val segment = Segment(file, frame.codec, config)
            val format = MediaFormat.createVideoFormat(mimeOf(frame.codec), size.first, size.second)
            config.forEachIndexed { index, set -> format.setByteBuffer("csd-$index", ByteBuffer.wrap(set)) }
            segment.track = segment.muxer.addTrack(format)
            segment.muxer.start()
            this.segment = segment
        } catch (error: Exception) {
            file.discard()
            throw error
        }
    }

    /** Returns whether there was a file to complete. */
    private fun finish(): Boolean {
        val segment = segment ?: return false
        this.segment = null
        try {
            // An empty sample at the end tells how long the last picture stays.
            val end = MediaCodec.BufferInfo().apply {
                set(0, 0, segment.clock.end(nowUs()), MediaCodec.BUFFER_FLAG_END_OF_STREAM)
            }
            segment.muxer.writeSampleData(segment.track, ByteBuffer.allocate(0), end)
            segment.muxer.stop()
            segment.muxer.release()
            segment.file.publish()
        } catch (error: Exception) {
            segment.file.discard()
            throw error
        }
        onSaved(segment.file.name)
        return true
    }

    private fun nowUs() = SystemClock.elapsedRealtimeNanos() / 1000
}
