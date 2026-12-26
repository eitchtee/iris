package com.iris.android.session

import android.graphics.Bitmap
import android.util.Base64
import com.iris.android.core.CursorShape
import java.nio.ByteBuffer

private const val MAX_SIDE = 128
private const val REMEMBERED = 64

/** How to draw the pointer. */
sealed interface PointerLook {
    data object Hidden : PointerLook
    data class Standard(val name: String) : PointerLook
    class Custom(val bitmap: Bitmap, val hotspotX: Int, val hotspotY: Int) : PointerLook
}

val DEFAULT_POINTER = PointerLook.Standard("arrow")

/** Remembers the pictures that the host sends only once. */
class CursorImages {
    private val images = object : LinkedHashMap<ULong, PointerLook>(REMEMBERED, 0.75f, true) {
        override fun removeEldestEntry(eldest: Map.Entry<ULong, PointerLook>) = size > REMEMBERED
    }

    fun look(shape: CursorShape): PointerLook = when (shape) {
        CursorShape.Hidden -> PointerLook.Hidden
        is CursorShape.Standard -> PointerLook.Standard(shape.cursor)
        is CursorShape.Cached -> images[shape.hash] ?: DEFAULT_POINTER
        is CursorShape.Custom -> decode(shape).also { images[shape.hash] = it }
    }

    private fun decode(shape: CursorShape.Custom): PointerLook {
        val pixels = Base64.decode(shape.rgba, Base64.DEFAULT)
        val valid = shape.width in 1..MAX_SIDE && shape.height in 1..MAX_SIDE &&
            pixels.size == shape.width * shape.height * 4
        if (!valid) return DEFAULT_POINTER
        val colors = IntArray(pixels.size / 4) { index ->
            // From RGBA to ARGB.
            Integer.rotateRight(ByteBuffer.wrap(pixels).getInt(index * 4), 8)
        }
        val bitmap = Bitmap.createBitmap(colors, shape.width, shape.height, Bitmap.Config.ARGB_8888)
        return PointerLook.Custom(bitmap, shape.hotspotX, shape.hotspotY)
    }
}
