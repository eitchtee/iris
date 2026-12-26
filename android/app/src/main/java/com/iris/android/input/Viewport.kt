package com.iris.android.input

import kotlin.math.min

/** Where the remote picture is in the view: as large as fits, and then as the user has zoomed it. */
class Viewport {
    private var viewWidth = 0f
    private var viewHeight = 0f
    private var fittedWidth = 0f
    private var fittedHeight = 0f

    var zoom = 1f
        private set
    var left = 0f
        private set
    var top = 0f
        private set
    val width get() = fittedWidth * zoom
    val height get() = fittedHeight * zoom

    fun resize(viewWidth: Float, viewHeight: Float, videoWidth: Int, videoHeight: Int) {
        if (videoWidth <= 0 || videoHeight <= 0) return
        this.viewWidth = viewWidth
        this.viewHeight = viewHeight
        val scale = min(viewWidth / videoWidth, viewHeight / videoHeight)
        fittedWidth = videoWidth * scale
        fittedHeight = videoHeight * scale
        zoom = 1f
        keepInside()
    }

    /** Zooms around a point of the view, which moves by [dx] and [dy] at the same time. */
    fun pinch(factor: Float, x: Float, y: Float, dx: Float, dy: Float) {
        val zoomed = (zoom * factor).coerceIn(1f, MAX_ZOOM)
        val applied = zoomed / zoom
        zoom = zoomed
        left = x - (x - left) * applied + dx
        top = y - (y - top) * applied + dy
        keepInside()
    }

    /** From the view to 0 to 1 on the remote display. Outside of the picture it is beyond that. */
    fun remoteX(x: Float) = if (width > 0) (x - left) / width else 0f
    fun remoteY(y: Float) = if (height > 0) (y - top) / height else 0f

    /** Centres a picture that is smaller than the view, and leaves no gap beside a larger one. */
    private fun keepInside() {
        left = inside(left, width, viewWidth)
        top = inside(top, height, viewHeight)
    }

    private fun inside(start: Float, size: Float, view: Float) =
        if (size <= view) (view - size) / 2 else start.coerceIn(view - size, 0f)

    private companion object {
        const val MAX_ZOOM = 5f
    }
}
