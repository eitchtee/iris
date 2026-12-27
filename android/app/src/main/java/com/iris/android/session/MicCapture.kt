package com.iris.android.session

import android.Manifest
import android.media.AudioFormat
import android.media.AudioRecord
import android.media.MediaRecorder
import android.util.Log
import androidx.annotation.RequiresPermission
import com.iris.android.core.IrisCore
import kotlin.concurrent.thread

private const val TAG = "IrisMic"
private const val SAMPLE_RATE = 48_000

/** 20 ms. */
private const val CHUNK_BYTES = SAMPLE_RATE / 50 * 2

/** Sends the microphone to the host until it is released. [onFailure] runs on a thread of its own. */
class MicCapture @RequiresPermission(Manifest.permission.RECORD_AUDIO) constructor(private val onFailure: () -> Unit) {
    @Volatile
    private var running = true

    init {
        thread(name = "iris-mic") {
            try {
                record()
            } catch (error: RuntimeException) {
                Log.w(TAG, "The microphone can't be used", error)
                if (running) onFailure()
            }
        }
    }

    fun release() {
        running = false
    }

    @RequiresPermission(Manifest.permission.RECORD_AUDIO)
    private fun record() {
        val channel = AudioFormat.CHANNEL_IN_MONO
        val encoding = AudioFormat.ENCODING_PCM_16BIT
        val buffer = maxOf(AudioRecord.getMinBufferSize(SAMPLE_RATE, channel, encoding), 2 * CHUNK_BYTES)
        // This source takes the sound of the host out of what the microphone hears.
        val source = MediaRecorder.AudioSource.VOICE_COMMUNICATION
        val recorder = AudioRecord(source, SAMPLE_RATE, channel, encoding, buffer)
        try {
            // Fails if the constructor found no microphone.
            recorder.startRecording()
            check(recorder.recordingState == AudioRecord.RECORDSTATE_RECORDING) { "another app has it" }
            val chunk = ByteArray(CHUNK_BYTES)
            while (running) {
                val read = recorder.read(chunk, 0, chunk.size)
                check(read == chunk.size) { "read returned $read" }
                if (running) IrisCore.sendMic(chunk)
            }
        } finally {
            recorder.release()
        }
    }
}
