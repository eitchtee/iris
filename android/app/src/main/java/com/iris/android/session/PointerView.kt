package com.iris.android.session

import android.content.Context
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Matrix
import android.graphics.Paint
import android.graphics.Path
import android.graphics.RectF
import android.view.View

/** Draws the pointer, which the host leaves out of the video so that it moves without delay. */
class PointerView(context: Context) : View(context) {
    var look: PointerLook = DEFAULT_POINTER
        set(value) {
            field = value
            invalidate()
        }

    /** How large a pixel of the host's display is here. */
    var scale = 1f

    private var pointerX = 0f
    private var pointerY = 0f
    private val density = resources.displayMetrics.density
    private val fill = Paint(Paint.ANTI_ALIAS_FLAG).apply { color = Color.WHITE }
    private val outline = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = Color.BLACK
        style = Paint.Style.STROKE
        strokeWidth = 1.2f
        strokeJoin = Paint.Join.ROUND
    }
    private val target = RectF()

    fun moveTo(x: Float, y: Float) {
        pointerX = x
        pointerY = y
        invalidate()
    }

    override fun onDraw(canvas: Canvas) {
        when (val look = look) {
            PointerLook.Hidden -> {}
            is PointerLook.Custom -> {
                // Those of the host are hard to see on a phone, where its display is small.
                val size = scale.coerceAtLeast(density / 2)
                val left = pointerX - look.hotspotX * size
                val top = pointerY - look.hotspotY * size
                target.set(left, top, left + look.bitmap.width * size, top + look.bitmap.height * size)
                canvas.drawBitmap(look.bitmap, null, target, fill)
            }
            is PointerLook.Standard -> {
                canvas.save()
                canvas.translate(pointerX, pointerY)
                canvas.scale(density, density)
                val path = SHAPES[look.name] ?: SHAPES.getValue("arrow")
                canvas.drawPath(path, fill)
                canvas.drawPath(path, outline)
                canvas.restore()
            }
        }
    }

    private companion object {
        fun polygon(vararg points: Float) = Path().apply {
            moveTo(points[0], points[1])
            for (index in 2 until points.size step 2) lineTo(points[index], points[index + 1])
            close()
        }

        /** An arrow with two heads, turned from pointing left and right. */
        fun resize(degrees: Float) = polygon(
            -9f, 0f, -5f, -4f, -5f, -1.2f, 5f, -1.2f, 5f, -4f, 9f, 0f,
            5f, 4f, 5f, 1.2f, -5f, 1.2f, -5f, 4f,
        ).apply { transform(Matrix().apply { setRotate(degrees) }) }

        fun union(vararg paths: Path) = Path().apply { paths.forEach { op(it, Path.Op.UNION) } }

        val CROSS = polygon(
            -8f, -1f, -1f, -1f, -1f, -8f, 1f, -8f, 1f, -1f, 8f, -1f,
            8f, 1f, 1f, 1f, 1f, 8f, -1f, 8f, -1f, 1f, -8f, 1f,
        )

        /** In dp around the point that clicks. */
        val SHAPES = mapOf(
            "arrow" to polygon(0f, 0f, 0f, 16f, 3.8f, 12.6f, 6.2f, 18f, 8.6f, 17f, 6.2f, 11.6f, 11f, 11.3f),
            "i_beam" to polygon(
                -3.5f, -8f, 3.5f, -8f, 3.5f, -6.4f, 0.9f, -6.4f, 0.9f, 6.4f, 3.5f, 6.4f,
                3.5f, 8f, -3.5f, 8f, -3.5f, 6.4f, -0.9f, 6.4f, -0.9f, -6.4f, -3.5f, -6.4f,
            ),
            "pointer" to polygon(
                -1.5f, 0f, 1.5f, 0f, 1.5f, 6f, 8f, 7.5f, 8f, 13f, 6f, 17f,
                -2f, 17f, -6.5f, 11f, -5f, 9.5f, -1.5f, 12f,
            ),
            "crosshair" to CROSS,
            "resize_ew" to resize(0f),
            "resize_ns" to resize(90f),
            "resize_nwse" to resize(45f),
            "resize_nesw" to resize(-45f),
            "move" to union(resize(0f), resize(90f)),
            "not_allowed" to Path().apply {
                fillType = Path.FillType.EVEN_ODD
                addCircle(0f, 0f, 8f, Path.Direction.CW)
                addCircle(0f, 0f, 5.5f, Path.Direction.CW)
                addRect(-6f, -1.2f, 6f, 1.2f, Path.Direction.CW)
            },
            "wait" to polygon(-5f, -8f, 5f, -8f, 5f, -6f, 1f, 0f, 5f, 6f, 5f, 8f, -5f, 8f, -5f, 6f, -1f, 0f, -5f, -6f),
        )
    }
}
