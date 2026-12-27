package com.iris.android.session

import com.iris.android.core.IrisCore
import java.nio.ByteBuffer

/** Where each NAL unit of [data] is, without its start code. */
fun nalUnits(data: ByteArray): List<IntRange> {
    val units = mutableListOf<IntRange>()
    var start = -1
    var index = 0
    while (index + 2 < data.size) {
        if (data[index + 2] > 1) {
            index += 3
        } else if (data[index].toInt() == 0 && data[index + 1].toInt() == 0 && data[index + 2].toInt() == 1) {
            // The first zero of a start code with four bytes is no part of the unit before.
            val end = if (index > 0 && data[index - 1].toInt() == 0) index - 1 else index
            if (start >= 0) units += start until end
            start = index + 3
            index = start
        } else {
            index++
        }
    }
    if (start in 0 until data.size) units += start until data.size
    return units
}

/**
 * [data] with four bytes in every start code. `MediaMuxer` takes all of them for that long, and would cut
 * the last byte off a unit before a shorter one.
 */
fun withLongStartCodes(data: ByteArray): ByteBuffer {
    val units = nalUnits(data).filterNot { it.isEmpty() }
    val out = ByteBuffer.allocate(units.sumOf { 4 + it.last - it.first + 1 })
    for (unit in units) out.putInt(1).put(data, unit.first, unit.last - unit.first + 1)
    out.flip()
    return out
}

/**
 * What a decoder has to know before the first picture of a keyframe, as `MediaCodec` wants it: one
 * buffer with VPS, SPS and PPS for HEVC, and one each for SPS and PPS for H.264. Empty if some are
 * missing.
 */
fun codecConfig(codec: Int, keyframe: ByteArray): List<ByteArray> {
    val hevc = codec == IrisCore.CODEC_HEVC
    val wanted = if (hevc) listOf(32, 33, 34) else listOf(7, 8)
    val sets = nalUnits(keyframe).filterNot { it.isEmpty() }.groupBy {
        val header = keyframe[it.first].toInt()
        if (hevc) header shr 1 and 0x3F else header and 0x1F
    }
    if (!sets.keys.containsAll(wanted)) return emptyList()
    val buffers = wanted.map { type ->
        sets.getValue(type).fold(ByteArray(0)) { all, unit ->
            all + byteArrayOf(0, 0, 0, 1) + keyframe.copyOfRange(unit.first, unit.last + 1)
        }
    }
    return if (hevc) listOf(buffers.reduce(ByteArray::plus)) else buffers
}

/** Reads the bits of a NAL unit, without the bytes that keep it from looking like a start code. */
private class Bits(unit: ByteArray) {
    private val bytes = ArrayList<Int>(unit.size).apply {
        var zeros = 0
        for (byte in unit) {
            if (zeros >= 2 && byte.toInt() == 3) {
                zeros = 0
                continue
            }
            zeros = if (byte.toInt() == 0) zeros + 1 else 0
            add(byte.toInt() and 0xFF)
        }
    }
    private var at = 0

    fun take(count: Int): Int {
        var value = 0
        repeat(count) {
            value = value shl 1 or (bytes[at / 8] shr (7 - at % 8) and 1)
            at++
        }
        return value
    }

    fun skip(count: Int) {
        at += count
    }

    /** An Exp-Golomb number. */
    fun golomb(): Int {
        var zeros = 0
        while (take(1) == 0) zeros++
        return (1 shl zeros) - 1 + take(zeros)
    }
}

/** Width and height of the pictures after [keyframe]. `null` if it has no SPS of the kind that hosts send. */
fun videoSize(codec: Int, keyframe: ByteArray): Pair<Int, Int>? {
    val hevc = codec == IrisCore.CODEC_HEVC
    val sps = nalUnits(keyframe).filterNot { it.isEmpty() }.map { keyframe.copyOfRange(it.first, it.last + 1) }.lastOrNull {
        val header = it[0].toInt()
        if (hevc) header shr 1 and 0x3F == 33 else header and 0x1F == 7
    } ?: return null
    return try {
        if (hevc) hevcSize(Bits(sps)) else h264Size(Bits(sps))
    } catch (_: IndexOutOfBoundsException) {
        null
    }
}

private fun h264Size(bits: Bits): Pair<Int, Int>? {
    bits.skip(8)
    val profile = bits.take(8)
    bits.skip(16) // constraints and level
    bits.golomb() // id
    if (profile !in listOf(66, 77, 88)) {
        // Only 4:2:0 without scaling lists.
        if (bits.golomb() != 1) return null
        repeat(2) { bits.golomb() } // depths
        if (bits.take(2) != 0) return null
    }
    bits.golomb() // frame number length
    when (bits.golomb()) {
        0 -> bits.golomb() // picture order length
        2 -> Unit
        else -> return null
    }
    bits.golomb() // references
    bits.skip(1) // gaps
    val columns = bits.golomb() + 1
    val rows = bits.golomb() + 1
    val fields = 2 - bits.take(1)
    if (fields == 2) bits.skip(1)
    bits.skip(1) // direct 8x8
    return cropped(bits, columns * 16, rows * 16 * fields, 2, 2 * fields)
}

private fun hevcSize(bits: Bits): Pair<Int, Int>? {
    bits.skip(16 + 4) // header and ID of the VPS
    val subLayers = bits.take(3)
    bits.skip(1 + 96) // nesting, profile and level
    if (subLayers > 0) {
        // Two flags for each of eight, and then what those stand for.
        val flags = List(8) { bits.take(1) to bits.take(1) }.take(subLayers)
        flags.forEach { (profile, level) -> bits.skip(88 * profile + 8 * level) }
    }
    bits.golomb() // id
    // Only 4:2:0.
    if (bits.golomb() != 1) return null
    val width = bits.golomb()
    val height = bits.golomb()
    return cropped(bits, width, height, 2, 2)
}

private fun cropped(bits: Bits, width: Int, height: Int, unitX: Int, unitY: Int): Pair<Int, Int> {
    if (bits.take(1) == 0) return width to height
    val (left, right, top, bottom) = List(4) { bits.golomb() }
    return width - (left + right) * unitX to height - (top + bottom) * unitY
}
