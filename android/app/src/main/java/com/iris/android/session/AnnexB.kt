package com.iris.android.session

import com.iris.android.core.IrisCore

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
