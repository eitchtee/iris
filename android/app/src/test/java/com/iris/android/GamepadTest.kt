package com.iris.android

import android.view.KeyEvent
import android.view.MotionEvent
import com.iris.android.core.SessionEvent
import com.iris.android.core.json
import com.iris.android.data.HostSessionPrefs
import com.iris.android.input.GamepadSlots
import com.iris.android.input.GamepadState
import com.iris.android.input.HardwareGamepad
import com.iris.android.input.PadButtons
import com.iris.android.input.directions
import com.iris.android.input.stickValue
import com.iris.android.input.virtualStick
import com.iris.android.session.ownAction
import com.iris.android.ui.PadLayout
import com.iris.android.ui.padLayout
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class GamepadTest {
    private val out = Recorder()
    private val slots = GamepadSlots(out)
    private val xbox = setOf(
        MotionEvent.AXIS_X, MotionEvent.AXIS_Y, MotionEvent.AXIS_Z, MotionEvent.AXIS_RZ,
        MotionEvent.AXIS_LTRIGGER, MotionEvent.AXIS_RTRIGGER,
    )

    private fun moved(axes: Set<Int>, vararg values: Pair<Int, Float>): GamepadState =
        HardwareGamepad(axes::contains).apply { onMove { values.toMap()[it] ?: 0f } }.state

    private fun take() = out.gamepads.toList().also { out.gamepads.clear() }

    @Test
    fun `keys press the buttons of an Xbox gamepad`() {
        val bits = mapOf(
            KeyEvent.KEYCODE_DPAD_UP to 0x0001,
            KeyEvent.KEYCODE_DPAD_DOWN to 0x0002,
            KeyEvent.KEYCODE_DPAD_LEFT to 0x0004,
            KeyEvent.KEYCODE_DPAD_RIGHT to 0x0008,
            KeyEvent.KEYCODE_BUTTON_START to 0x0010,
            KeyEvent.KEYCODE_BUTTON_SELECT to 0x0020,
            KeyEvent.KEYCODE_BUTTON_THUMBL to 0x0040,
            KeyEvent.KEYCODE_BUTTON_THUMBR to 0x0080,
            KeyEvent.KEYCODE_BUTTON_L1 to 0x0100,
            KeyEvent.KEYCODE_BUTTON_R1 to 0x0200,
            KeyEvent.KEYCODE_BUTTON_MODE to 0x0400,
            KeyEvent.KEYCODE_BUTTON_A to 0x1000,
            KeyEvent.KEYCODE_BUTTON_B to 0x2000,
            KeyEvent.KEYCODE_BUTTON_X to 0x4000,
            KeyEvent.KEYCODE_BUTTON_Y to 0x8000,
        )
        val gamepad = HardwareGamepad(xbox::contains)
        for ((key, bit) in bits) {
            gamepad.onKey(key, true)
            assertEquals(GamepadState(buttons = bit), gamepad.state)
            gamepad.onKey(key, false)
        }
        bits.keys.forEach { gamepad.onKey(it, true) }
        assertEquals(bits.values.sum(), gamepad.state.buttons)
        gamepad.release()
        assertEquals(GamepadState(), gamepad.state)
    }

    @Test
    fun `sticks point up on the host where Android points down`() {
        assertEquals(
            GamepadState(lx = -32768, ly = 32767, rx = 32767, ry = -32768),
            moved(xbox, MotionEvent.AXIS_X to -1f, MotionEvent.AXIS_Y to -1f, MotionEvent.AXIS_Z to 1f, MotionEvent.AXIS_RZ to 1f),
        )
        // A bit off the middle in both directions is still at rest, and pushed far in one, neither is cut.
        assertEquals(GamepadState(), moved(xbox, MotionEvent.AXIS_X to 0.03f, MotionEvent.AXIS_Y to -0.03f))
        assertEquals(
            GamepadState(lx = 16384, ly = -983),
            moved(xbox, MotionEvent.AXIS_X to 0.5f, MotionEvent.AXIS_Y to 0.03f),
        )
        val other = setOf(MotionEvent.AXIS_RX, MotionEvent.AXIS_RY)
        assertEquals(
            GamepadState(rx = 16384, ry = 16384),
            moved(other, MotionEvent.AXIS_RX to 0.5f, MotionEvent.AXIS_RY to -0.5f),
        )
    }

    @Test
    fun `triggers count as far as they are pulled`() {
        assertEquals(
            GamepadState(leftTrigger = 128, rightTrigger = 255),
            moved(xbox, MotionEvent.AXIS_LTRIGGER to 0.5f, MotionEvent.AXIS_RTRIGGER to 1f),
        )
        val pedals = setOf(MotionEvent.AXIS_BRAKE, MotionEvent.AXIS_GAS)
        assertEquals(
            GamepadState(leftTrigger = 255, rightTrigger = 128),
            moved(pedals, MotionEvent.AXIS_BRAKE to 1f, MotionEvent.AXIS_GAS to 0.5f),
        )
        // The key comes with the first bit of an analog trigger, and is all there is of others.
        fun keys(axes: Set<Int>) = HardwareGamepad(axes::contains).apply {
            onKey(KeyEvent.KEYCODE_BUTTON_L2, true)
            onKey(KeyEvent.KEYCODE_BUTTON_R2, true)
        }.state
        assertEquals(GamepadState(), keys(xbox))
        assertEquals(GamepadState(leftTrigger = 255, rightTrigger = 255), keys(emptySet()))
    }

    @Test
    fun `a hat is a D-pad`() {
        fun hat(x: Float, y: Float) = moved(xbox, MotionEvent.AXIS_HAT_X to x, MotionEvent.AXIS_HAT_Y to y).buttons
        assertEquals(PadButtons.DPAD_UP or PadButtons.DPAD_LEFT, hat(-1f, -1f))
        assertEquals(PadButtons.DPAD_DOWN or PadButtons.DPAD_RIGHT, hat(1f, 1f))
        assertEquals(0, hat(0f, 0f))
    }

    private fun press(device: Int, down: Boolean = true) =
        slots.update(device, xbox::contains) { onKey(KeyEvent.KEYCODE_BUTTON_A, down) }

    @Test
    fun `controllers keep their places until they are unplugged`() {
        val (a, none) = GamepadState(buttons = PadButtons.A) to GamepadState()
        for (device in 10..14) press(device)
        // There is no room for the fifth.
        assertEquals(listOf(0 to a, 1 to a, 2 to a, 3 to a), take())
        press(11)
        assertEquals(emptyList<Any>(), take())
        slots.remove(11)
        assertEquals(listOf(1 to none), take())
        assertNull(slots.deviceAt(1))
        press(14)
        assertEquals(listOf(1 to a), take())
        assertEquals(14, slots.deviceAt(1))
        assertNull(slots.deviceAt(255))

        slots.release()
        assertEquals((0..3).map { it to none }, take())
        press(12)
        assertEquals(listOf(2 to a), take())
    }

    @Test
    fun `the gamepad on the screen and the first controller are one`() {
        press(10)
        slots.virtual = GamepadState(buttons = PadButtons.X, leftTrigger = 255, lx = -20000, ry = 5)
        slots.update(10, xbox::contains) {
            onMove { if (it == MotionEvent.AXIS_X) 0.5f else if (it == MotionEvent.AXIS_RZ) -1f else 0f }
        }
        val both = GamepadState(PadButtons.A or PadButtons.X, leftTrigger = 255, lx = -20000, ry = 32767)
        assertEquals(0 to both, take().last())
        slots.virtual = GamepadState()
        assertEquals(listOf(0 to GamepadState(PadButtons.A, lx = 16384, ry = 32767)), take())
    }

    @Test
    fun `a stick on the screen stops at its edge`() {
        assertEquals(0f to 0f, virtualStick(0.05f, 0.05f))
        assertEquals(0.5f to -0.25f, virtualStick(0.5f, -0.25f))
        val (x, y) = virtualStick(30f, -40f)
        assertEquals(0.6f, x, 1e-6f)
        assertEquals(-0.8f, y, 1e-6f)
        assertEquals(32767, stickValue(virtualStick(9f, 0f).first))
        assertEquals(-32768, stickValue(virtualStick(-9f, 0f).first))
    }

    @Test
    fun `a finger between two directions presses both`() {
        val (up, right) = PadButtons.DPAD_UP to PadButtons.DPAD_RIGHT
        assertEquals(0, directions(0.1f, -0.1f, 0.414f))
        assertEquals(up, directions(0.2f, -0.8f, 0.414f))
        assertEquals(up or right, directions(0.5f, -0.8f, 0.414f))
        assertEquals(right, directions(0.8f, -0.2f, 0.414f))
        // The four buttons leave less room between them.
        assertEquals(up, directions(0.5f, -0.8f, 0.7f))
        assertEquals(up or right, directions(0.6f, -0.6f, 0.7f))
        assertEquals(PadButtons.DPAD_DOWN or PadButtons.DPAD_LEFT, directions(-1f, 1f, 0.7f))
    }

    @Test
    fun `the gamepad fits on every screen`() {
        assertEquals(PadLayout(wide = false, 1f), padLayout(360f, 780f, 1f))
        assertEquals(PadLayout(wide = false, 1f), padLayout(320f, 568f, 1f))
        assertEquals(PadLayout(wide = false, 320f / 304), padLayout(320f, 568f, 1.35f))
        assertEquals(PadLayout(wide = true, 1f), padLayout(780f, 360f, 1f))
        assertEquals(PadLayout(wide = true, 1.35f), padLayout(1280f, 800f, 1.35f))
        assertEquals(PadLayout(wide = true, 1.2f), padLayout(800f, 1280f, 1.2f))
        assertTrue(padLayout(568f, 320f, 1f).scale < 1f)
    }

    @Test
    fun `fingers on the gamepad are no part of a gesture`() {
        val down = MotionEvent.ACTION_POINTER_DOWN
        val up = MotionEvent.ACTION_POINTER_UP
        assertEquals(MotionEvent.ACTION_DOWN, ownAction(down, index = 0, count = 1))
        assertEquals(MotionEvent.ACTION_UP, ownAction(up, index = 0, count = 1))
        assertEquals(MotionEvent.ACTION_MOVE, ownAction(down, index = -1, count = 1))
        assertEquals(MotionEvent.ACTION_MOVE, ownAction(up, index = -1, count = 2))
        // The first finger on the screen is the second one here, and the other way round.
        assertEquals(down or (1 shl MotionEvent.ACTION_POINTER_INDEX_SHIFT), ownAction(down, index = 1, count = 2))
        assertEquals(up, ownAction(MotionEvent.ACTION_UP, index = 0, count = 2))
        assertEquals(MotionEvent.ACTION_MOVE, ownAction(MotionEvent.ACTION_MOVE, index = 0, count = 1))
    }

    @Test
    fun `the choices for the gamepad are saved, and older files have none`() {
        val prefs = HostSessionPrefs(virtualGamepad = true, virtualGamepadOpacity = 0.3f, virtualGamepadScale = 1.25f)
        val text = json.encodeToString(prefs)
        assertEquals(prefs, json.decodeFromString<HostSessionPrefs>(text))
        assertTrue(""""virtualGamepadOpacity":0.3""" in text)
        val old = json.decodeFromString<HostSessionPrefs>("""{"showStats":true}""")
        assertEquals(HostSessionPrefs(showStats = true), old)
        assertEquals(Triple(false, 0.55f, 1f), Triple(old.virtualGamepad, old.virtualGamepadOpacity, old.virtualGamepadScale))
    }

    /** The other side is in `messages.rs`. */
    @Test
    fun `rumble arrives from the core`() {
        val rumble = """{"type":"gamepadRumble","index":1,"lowFreq":65535,"highFreq":3}"""
        assertEquals(SessionEvent.GamepadRumble(1, 65535, 3), json.decodeFromString<SessionEvent>(rumble))
    }
}
