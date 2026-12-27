package com.iris.android.session

import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioTrack
import android.util.Log
import java.util.concurrent.ArrayBlockingQueue
import kotlin.concurrent.thread

private const val TAG = "IrisAudio"
private const val SAMPLE_RATE = 48_000

/** Each packet has 20 ms. What comes on top of these is late, and would stay late. */
private const val MAX_WAITING = 6

/** Plays the sound of the host: 48 kHz, 16 bits. [channels] is one of the masks of [AudioFormat]. */
class AudioPlayer(private val channels: Int = AudioFormat.CHANNEL_OUT_STEREO) {
    @Volatile
    var muted = false

    @Volatile
    private var running = true
    private val packets = ArrayBlockingQueue<ByteArray>(MAX_WAITING)
    private val worker = thread(name = "iris-audio") { play() }

    fun push(packet: ByteArray) {
        if (muted) return
        while (!packets.offer(packet)) packets.poll()
    }

    fun release() {
        running = false
        worker.interrupt()
    }

    private fun play() {
        val track = try {
            open()
        } catch (error: RuntimeException) {
            // The session goes on without sound.
            Log.w(TAG, "Sound can't be played", error)
            return
        }
        try {
            track.play()
            while (running) {
                val packet = packets.take()
                if (!muted) track.write(packet, 0, packet.size)
            }
        } catch (_: InterruptedException) {
            // The session is over.
        } finally {
            track.release()
        }
    }

    private fun open(): AudioTrack {
        val encoding = AudioFormat.ENCODING_PCM_16BIT
        return AudioTrack.Builder()
            .setAudioAttributes(
                AudioAttributes.Builder()
                    .setUsage(AudioAttributes.USAGE_GAME)
                    .setContentType(AudioAttributes.CONTENT_TYPE_MOVIE)
                    .build(),
            )
            .setAudioFormat(
                AudioFormat.Builder()
                    .setSampleRate(SAMPLE_RATE)
                    .setChannelMask(channels)
                    .setEncoding(encoding)
                    .build(),
            )
            .setBufferSizeInBytes(2 * AudioTrack.getMinBufferSize(SAMPLE_RATE, channels, encoding))
            .setPerformanceMode(AudioTrack.PERFORMANCE_MODE_LOW_LATENCY)
            .build()
    }
}
