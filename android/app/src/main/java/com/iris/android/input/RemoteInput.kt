package com.iris.android.input

import com.iris.android.core.IrisCore
import kotlin.math.truncate

/** The numbers that [IrisCore.sendMouseButton] takes. */
object Buttons {
    const val LEFT = 1
    const val RIGHT = 2
    const val MIDDLE = 3
    const val BACK = 4
    const val FORWARD = 5
}

/** What reaches the host. Tests replace it. */
interface RemoteInput {
    fun mouseMove(x: Float, y: Float)
    fun mouseRelative(dx: Int, dy: Int)
    fun mouseButton(button: Int, down: Boolean)
    fun mouseScroll(dx: Float, dy: Float)
    fun key(keySym: Int, down: Boolean)
    fun rawKey(hidUsage: Int, down: Boolean)
    fun text(text: String)
    fun releaseAll()
    fun gamepad(index: Int, state: GamepadState)
}

fun RemoteInput.click(button: Int) {
    mouseButton(button, true)
    mouseButton(button, false)
}

object CoreInput : RemoteInput {
    override fun mouseMove(x: Float, y: Float) = IrisCore.sendMouseMove(x, y)
    override fun mouseRelative(dx: Int, dy: Int) = IrisCore.sendMouseRelative(dx, dy)
    override fun mouseButton(button: Int, down: Boolean) = IrisCore.sendMouseButton(button, down)
    override fun mouseScroll(dx: Float, dy: Float) = IrisCore.sendMouseScroll(dx, dy)
    override fun key(keySym: Int, down: Boolean) = IrisCore.sendKey(keySym, down)
    override fun rawKey(hidUsage: Int, down: Boolean) = IrisCore.sendRawKey(hidUsage, down)
    override fun text(text: String) = IrisCore.sendText(text)
    override fun releaseAll() = IrisCore.releaseAllKeys()
    override fun gamepad(index: Int, state: GamepadState) = with(state) {
        IrisCore.sendGamepad(index, buttons, leftTrigger, rightTrigger, lx, ly, rx, ry)
    }
}

/** Lets the user look without touching anything. Release what is held before turning it on. */
class ViewOnlyInput(private val out: RemoteInput) : RemoteInput {
    var viewOnly = false

    override fun mouseMove(x: Float, y: Float) = send { mouseMove(x, y) }
    override fun mouseRelative(dx: Int, dy: Int) = send { mouseRelative(dx, dy) }
    override fun mouseButton(button: Int, down: Boolean) = send { mouseButton(button, down) }
    override fun mouseScroll(dx: Float, dy: Float) = send { mouseScroll(dx, dy) }
    override fun key(keySym: Int, down: Boolean) = send { key(keySym, down) }
    override fun rawKey(hidUsage: Int, down: Boolean) = send { rawKey(hidUsage, down) }
    override fun text(text: String) = send { text(text) }
    override fun releaseAll() = out.releaseAll()
    override fun gamepad(index: Int, state: GamepadState) = send { gamepad(index, state) }

    private inline fun send(input: RemoteInput.() -> Unit) {
        if (!viewOnly) out.input()
    }
}

/** Where the pointer is on the streamed display. In game mode only its movement counts. */
class RemotePointer(private val out: RemoteInput) {
    /** From 0 to 1. */
    var x = 0.5f
        private set
    var y = 0.5f
        private set

    var game = false

    /** For [moveBy] only. */
    var sensitivity = 1f

    /** Size of the streamed display. */
    var width = 1920
    var height = 1080

    private var restX = 0f
    private var restY = 0f

    fun moveTo(x: Float, y: Float) {
        val toX = x.coerceIn(0f, 1f)
        val toY = y.coerceIn(0f, 1f)
        val (dx, dy) = (toX - this.x) * width to (toY - this.y) * height
        this.x = toX
        this.y = toY
        if (game) relative(dx, dy) else out.mouseMove(toX, toY)
    }

    /** By pixels of the host's display, times the [sensitivity]. */
    fun moveBy(dx: Float, dy: Float) {
        val (byX, byY) = dx * sensitivity to dy * sensitivity
        if (game) relative(byX, byY) else moveTo(x + byX / width, y + byY / height)
    }

    /** Keeps the fractions, so that slow movement adds up. */
    private fun relative(dx: Float, dy: Float) {
        restX += dx
        restY += dy
        val (wholeX, wholeY) = truncate(restX) to truncate(restY)
        if (wholeX == 0f && wholeY == 0f) return
        restX -= wholeX
        restY -= wholeY
        out.mouseRelative(wholeX.toInt(), wholeY.toInt())
    }
}
