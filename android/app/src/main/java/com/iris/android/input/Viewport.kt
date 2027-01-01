package com.iris.android.input

import kotlin.math.min

/** Where the remote picture is in the view: as large as fits, and then as the user has zoomed it. */
class Viewport {
    var viewWidth = 0f
        private set
    var viewHeight = 0f
        private set
    private var videoWidth = 0
    private var videoHeight = 0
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

    /**
     * Keeps the zoom and what is in the middle of the view, because the view also changes with the
     * keyboard and the toolbar. Only a video of another size starts over.
     */
    fun resize(viewWidth: Float, viewHeight: Float, videoWidth: Int, videoHeight: Int) {
        if (viewWidth <= 0 || viewHeight <= 0 || videoWidth <= 0 || videoHeight <= 0) return
        val centerX = remoteX(this.viewWidth / 2)
        val centerY = remoteY(this.viewHeight / 2)
        if (videoWidth != this.videoWidth || videoHeight != this.videoHeight) zoom = 1f
        this.videoWidth = videoWidth
        this.videoHeight = videoHeight
        this.viewWidth = viewWidth
        this.viewHeight = viewHeight
        val scale = min(viewWidth / videoWidth, viewHeight / videoHeight)
        fittedWidth = videoWidth * scale
        fittedHeight = videoHeight * scale
        left = viewWidth / 2 - centerX * width
        top = viewHeight / 2 - centerY * height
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

    /**
     * Pans until the pointer, from 0 to 1 on the remote display, is off the edge of the view by
     * [marginDp]. Returns whether that moved the picture.
     */
    fun followPointer(remoteX: Float, remoteY: Float, marginDp: Float = 24f): Boolean {
        if (zoom <= 1f || width <= 0f || height <= 0f) return false
        val (oldLeft, oldTop) = left to top
        val margin = min(marginDp, min(viewWidth, viewHeight) / 4f)
        val x = left + remoteX * width
        val y = top + remoteY * height
        left += x.coerceIn(margin, viewWidth - margin) - x
        top += y.coerceIn(margin, viewHeight - margin) - y
        keepInside()
        return left != oldLeft || top != oldTop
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
