package com.iris.android.input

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
