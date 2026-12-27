package com.iris.android

import com.iris.android.input.GamepadState
import com.iris.android.input.RemoteInput

/** Writes down what would reach the host. */
class Recorder : RemoteInput {
    private val sent = mutableListOf<String>()

    /** What came since the last call. */
    fun take(): List<String> = sent.toList().also { sent.clear() }

    private fun state(down: Boolean) = if (down) "down" else "up"

    override fun mouseMove(x: Float, y: Float) {
        sent += "move %.2f %.2f".format(java.util.Locale.ROOT, x, y)
    }

    override fun mouseRelative(dx: Int, dy: Int) {
        sent += "relative $dx $dy"
    }

    override fun mouseButton(button: Int, down: Boolean) {
        sent += "button $button ${state(down)}"
    }

    override fun mouseScroll(dx: Float, dy: Float) {
        sent += "scroll %.2f %.2f".format(java.util.Locale.ROOT, dx, dy)
    }

    override fun key(keySym: Int, down: Boolean) {
        sent += "key %x %s".format(keySym, state(down))
    }

    override fun rawKey(hidUsage: Int, down: Boolean) {
        sent += "raw %x %s".format(hidUsage, state(down))
    }

    override fun text(text: String) {
        sent += "text $text"
    }

    override fun releaseAll() {
        sent += "release all"
    }

    /** Not in [take], which has only text. */
    val gamepads = mutableListOf<Pair<Int, GamepadState>>()

    override fun gamepad(index: Int, state: GamepadState) {
        gamepads += index to state
    }
}
