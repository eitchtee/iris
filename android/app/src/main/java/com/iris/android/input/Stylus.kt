package com.iris.android.input

import kotlin.math.min

/** Tells the hand that rests on the screen from fingers that mean something. */
class PalmRejection {
    private var stylusNear = false
    private var stylusLeftAt: Long? = null
    private var ignoring = false

    /** [near] while the stylus hovers or touches. */
    fun onStylus(time: Long, near: Boolean) {
        if (stylusNear && !near) stylusLeftAt = time
        stylusNear = near
    }

    /** What was ignored at first stays ignored until all fingers have left. [first] starts anew. */
    fun allowsFingers(time: Long, first: Boolean): Boolean {
        val stylusAround = stylusNear || stylusLeftAt?.let { time - it < COOLDOWN_MS } ?: false
        ignoring = stylusAround || ignoring && !first
        return !ignoring
    }

    private companion object {
        const val COOLDOWN_MS = 300L
    }
}

/** The tip is the left button, and with the barrel button the right one. */
class StylusInput(private val pointer: RemotePointer, private val out: RemoteInput) {
    private var held: Int? = null

    /** The barrel button went down in the air, and nothing was touched since. */
    private var barrelInAir = false

    /** The barrel button has been down since a touch, and belongs to that. */
    private var barrelUsed = false

    /** From 0 to 1 on the remote display. */
    fun onStylus(x: Float, y: Float, touching: Boolean, barrel: Boolean) {
        pointer.moveTo(x, y)
        if (touching) {
            barrelInAir = false
            // Stays the same until the tip leaves, whatever the barrel button does.
            if (held == null) press(if (barrel) Buttons.RIGHT else Buttons.LEFT)
            return
        }
        val lifted = held != null
        release()
        if (barrelInAir && !barrel) out.click(Buttons.RIGHT)
        barrelUsed = barrel && (lifted || barrelUsed)
        barrelInAir = barrel && !barrelUsed
    }

    /** The stylus came into reach. Before that, the barrel button can have changed unseen. */
    fun enter() {
        barrelInAir = false
    }

    fun cancel() {
        release()
        barrelInAir = false
        barrelUsed = false
    }

    private fun press(button: Int) {
        held = button
        out.mouseButton(button, true)
    }

    private fun release() {
        held?.let { out.mouseButton(it, false) }
        held = null
    }
}

/** Pans a zoomed picture while the stylus hovers near an edge of the view. */
class HoverPan(
    private val viewport: Viewport,
    private val schedule: Scheduler,
    /** The picture moved under the stylus, which is at this point of the view. */
    private val onPan: (x: Float, y: Float) -> Unit,
) {
    private var x = 0f
    private var y = 0f

    /** It was away from the edges, so it came to this one on purpose, and not to tap there or from outside. */
    private var armed = false
    private var cancelTick: (() -> Unit)? = null

    /** In dp of the view. */
    fun hover(x: Float, y: Float) {
        this.x = x
        this.y = y
        if (speed(x, viewport.viewWidth) == 0f && speed(y, viewport.viewHeight) == 0f) {
            stop()
            armed = true
        } else if (armed && cancelTick == null) {
            cancelTick = schedule(DWELL_MS, ::tick)
        }
    }

    /** The stylus touches or is gone. */
    fun stop() {
        cancelTick?.invoke()
        cancelTick = null
        armed = false
    }

    private fun tick() {
        cancelTick = null
        val (left, top) = viewport.left to viewport.top
        viewport.pinch(1f, 0f, 0f, speed(x, viewport.viewWidth), speed(y, viewport.viewHeight))
        if (viewport.left == left && viewport.top == top) return
        cancelTick = schedule(TICK_MS, ::tick)
        onPan(x, y)
    }

    /** How far the picture moves per tick, faster closer to the edge. */
    private fun speed(at: Float, size: Float): Float {
        val edge = min(EDGE, size / 4)
        return when {
            at < edge -> MAX_SPEED * min(1f, (edge - at) / edge)
            at > size - edge -> -MAX_SPEED * min(1f, (at - size + edge) / edge)
            else -> 0f
        }
    }

    private companion object {
        const val EDGE = 32f
        const val DWELL_MS = 150L
        const val TICK_MS = 16L

        /** In dp per tick. */
        const val MAX_SPEED = 10f
    }
}
