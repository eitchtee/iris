package com.iris.android

import com.iris.android.core.IrisCore
import com.iris.android.session.RecordingClock
import com.iris.android.session.VideoFrame
import com.iris.android.session.captureName
import com.iris.android.session.codecConfig
import com.iris.android.session.nalUnits
import com.iris.android.session.videoSize
import com.iris.android.session.withLongStartCodes
import java.io.File
import java.time.LocalDateTime
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class RecordingTest {
    /** Clips of the decoders for the desktop. */
    private fun clip(name: String) = File("../../crates/iris-decode/tests/fixtures/$name").readBytes()

    @Test
    fun `files are named after the time`() {
        val time = LocalDateTime.of(2026, 1, 2, 3, 4, 5)
        assertEquals("Iris-20260102-030405.mp4", captureName(time, "mp4"))
    }

    @Test
    fun `the muxer gets the parameter sets and the size of real video`() {
        for ((name, codec, size) in listOf(
            Triple("320x180.h264", IrisCore.CODEC_H264, 320 to 180),
            Triple("640x360.h264", IrisCore.CODEC_H264, 640 to 360),
            Triple("320x180.hevc", IrisCore.CODEC_HEVC, 320 to 180),
            Triple("1920x1080.hevc", IrisCore.CODEC_HEVC, 1920 to 1080),
        )) {
            val video = clip(name)
            assertEquals(name, size, videoSize(codec, video))
            val types = codecConfig(codec, video).map { config ->
                nalUnits(config).map {
                    val header = config[it.first].toInt()
                    if (codec == IrisCore.CODEC_HEVC) header shr 1 and 0x3F else header and 0x1F
                }.distinct()
            }
            val expected = if (codec == IrisCore.CODEC_HEVC) listOf(listOf(32, 33, 34)) else listOf(listOf(7), listOf(8))
            assertEquals(name, expected, types)
        }
        assertNull(videoSize(IrisCore.CODEC_H264, byteArrayOf(0, 0, 1, 0x67, 0x64)))
        assertNull(videoSize(IrisCore.CODEC_H264, byteArrayOf(0, 0, 1, 0x65, 1)))
    }

    @Test
    fun `the muxer gets only long start codes`() {
        val sample = withLongStartCodes(byteArrayOf(0, 0, 1, 9, 1, 0, 0, 0, 1, 0x65, 2, 0, 0, 1, 0x65, 3))
        val expected = byteArrayOf(0, 0, 0, 1, 9, 1, 0, 0, 0, 1, 0x65, 2, 0, 0, 0, 1, 0x65, 3)
        assertArrayEquals(expected, ByteArray(sample.remaining()).also(sample::get))
    }

    @Test
    fun `time goes on when the stream starts over`() {
        val clock = RecordingClock()
        fun next(timestampUs: Long, displayGen: Int, nowUs: Long) =
            clock.next(VideoFrame(IrisCore.CODEC_H264, false, timestampUs, displayGen, ByteArray(0)), nowUs)
        assertEquals(0, next(5_000, displayGen = 1, nowUs = 100_000))
        assertEquals(20_000, next(25_000, displayGen = 1, nowUs = 121_000))
        assertEquals(29_000, next(0, displayGen = 2, nowUs = 130_000))
        assertEquals(29_001, next(0, displayGen = 2, nowUs = 131_000))
        assertEquals(39_001, clock.end(141_000))
    }
}
