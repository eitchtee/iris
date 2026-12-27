package com.iris.android

import com.iris.android.input.Buttons
import com.iris.android.input.GamepadState
import com.iris.android.input.PadButtons
import com.iris.android.input.ViewOnlyInput
import com.iris.android.input.click
import org.junit.Assert.assertEquals
import org.junit.Test

class ViewOnlyTest {
    @Test
    fun `view-only mode lets nothing but a release through`() {
        val host = Recorder()
        val input = ViewOnlyInput(host)
        fun useEverything() {
            input.mouseMove(0.5f, 0.5f)
            input.mouseRelative(1, 2)
            input.click(Buttons.LEFT)
            input.mouseScroll(0f, 1f)
            input.key(0x61, true)
            input.rawKey(0x04, true)
            input.text("a")
            input.gamepad(0, GamepadState(buttons = PadButtons.A))
        }
        input.viewOnly = true
        useEverything()
        input.releaseAll()
        assertEquals(listOf("release all"), host.take())
        assertEquals(0, host.gamepads.size)

        input.viewOnly = false
        useEverything()
        assertEquals(8, host.take().size)
        assertEquals(1, host.gamepads.size)
    }
}
