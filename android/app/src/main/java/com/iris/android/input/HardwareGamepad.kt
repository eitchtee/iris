package com.iris.android.input

import android.content.Context
import android.hardware.input.InputManager
import android.os.Build
import android.os.CombinedVibration
import android.os.Handler
import android.os.Looper
import android.os.VibrationEffect
import android.os.VibratorManager
import android.view.InputDevice
import android.view.KeyEvent
import android.view.MotionEvent
import androidx.annotation.RequiresApi
import kotlin.math.abs
import kotlin.math.hypot
import kotlin.math.roundToInt

/** Bits of [GamepadState.buttons], see "Gamepads" in `docs/PROTOCOL.md`. */
object PadButtons {
    const val DPAD_UP = 0x0001
    const val DPAD_DOWN = 0x0002
    const val DPAD_LEFT = 0x0004
    const val DPAD_RIGHT = 0x0008
    const val START = 0x0010
    const val BACK = 0x0020
    const val LEFT_THUMB = 0x0040
    const val RIGHT_THUMB = 0x0080
    const val LEFT_SHOULDER = 0x0100
    const val RIGHT_SHOULDER = 0x0200
    const val GUIDE = 0x0400
    const val A = 0x1000
    const val B = 0x2000
    const val X = 0x4000
    const val Y = 0x8000
}

/** Everything that is held on an Xbox 360 gamepad. The default is nothing. */
data class GamepadState(
    val buttons: Int = 0,
    /** From 0 to 255. */
    val leftTrigger: Int = 0,
    val rightTrigger: Int = 0,
    /** From -32768 to 32767. Positive is right and up. */
    val lx: Int = 0,
    val ly: Int = 0,
    val rx: Int = 0,
    val ry: Int = 0,
) {
    /** Two gamepads as one. The stick that is pushed further wins. */
    operator fun plus(other: GamepadState): GamepadState {
        fun far(x: Int, y: Int) = hypot(x.toFloat(), y.toFloat())
        val left = if (far(other.lx, other.ly) > far(lx, ly)) other else this
        val right = if (far(other.rx, other.ry) > far(rx, ry)) other else this
        return GamepadState(
            buttons or other.buttons,
            maxOf(leftTrigger, other.leftTrigger),
            maxOf(rightTrigger, other.rightTrigger),
            left.lx,
            left.ly,
            right.rx,
            right.ry,
        )
    }
}

/** From -1 to 1, to what the host takes. */
fun stickValue(value: Float): Int = (value * 32768).toInt().coerceIn(-32768, 32767)

private fun triggerValue(value: Float): Int = (value * 255).roundToInt().coerceIn(0, 255)

/** Of the way to the edge. Sticks rarely come to rest in the exact middle. */
private const val DEADZONE = 0.05f

private val BUTTONS = mapOf(
    KeyEvent.KEYCODE_BUTTON_A to PadButtons.A,
    KeyEvent.KEYCODE_BUTTON_B to PadButtons.B,
    KeyEvent.KEYCODE_BUTTON_X to PadButtons.X,
    KeyEvent.KEYCODE_BUTTON_Y to PadButtons.Y,
    KeyEvent.KEYCODE_BUTTON_L1 to PadButtons.LEFT_SHOULDER,
    KeyEvent.KEYCODE_BUTTON_R1 to PadButtons.RIGHT_SHOULDER,
    KeyEvent.KEYCODE_BUTTON_START to PadButtons.START,
    KeyEvent.KEYCODE_BUTTON_SELECT to PadButtons.BACK,
    KeyEvent.KEYCODE_BUTTON_MODE to PadButtons.GUIDE,
    KeyEvent.KEYCODE_BUTTON_THUMBL to PadButtons.LEFT_THUMB,
    KeyEvent.KEYCODE_BUTTON_THUMBR to PadButtons.RIGHT_THUMB,
)

private val DPAD = mapOf(
    KeyEvent.KEYCODE_DPAD_UP to PadButtons.DPAD_UP,
    KeyEvent.KEYCODE_DPAD_DOWN to PadButtons.DPAD_DOWN,
    KeyEvent.KEYCODE_DPAD_LEFT to PadButtons.DPAD_LEFT,
    KeyEvent.KEYCODE_DPAD_RIGHT to PadButtons.DPAD_RIGHT,
)

private val PAD_KEYS = BUTTONS + DPAD

/** Turns the keys and axes of one controller into those of an Xbox 360 gamepad. */
class HardwareGamepad(has: (axis: Int) -> Boolean) {
    // Most controllers press a key at the start of the way too, which must not count as all of it.
    private val analogLeft = has(MotionEvent.AXIS_LTRIGGER) || has(MotionEvent.AXIS_BRAKE)
    private val analogRight = has(MotionEvent.AXIS_RTRIGGER) || has(MotionEvent.AXIS_GAS)
    private val rightStick = if (has(MotionEvent.AXIS_Z) && has(MotionEvent.AXIS_RZ)) {
        MotionEvent.AXIS_Z to MotionEvent.AXIS_RZ
    } else {
        MotionEvent.AXIS_RX to MotionEvent.AXIS_RY
    }

    private val held = mutableSetOf<Int>()
    private var moved = GamepadState()

    val state: GamepadState
        get() {
            fun trigger(key: Int, analog: Boolean) = if (!analog && key in held) 255 else 0
            val keys = GamepadState(
                buttons = held.fold(0) { all, key -> all or (PAD_KEYS[key] ?: 0) },
                leftTrigger = trigger(KeyEvent.KEYCODE_BUTTON_L2, analogLeft),
                rightTrigger = trigger(KeyEvent.KEYCODE_BUTTON_R2, analogRight),
            )
            return moved + keys
        }

    fun onKey(code: Int, down: Boolean) {
        if (down) held += code else held -= code
    }

    /** [axis] returns 0 for those that the controller doesn't have. */
    fun onMove(axis: (Int) -> Float) {
        val (hatX, hatY) = axis(MotionEvent.AXIS_HAT_X) to axis(MotionEvent.AXIS_HAT_Y)
        val (lx, ly) = stick(axis(MotionEvent.AXIS_X), axis(MotionEvent.AXIS_Y))
        val (rx, ry) = stick(axis(rightStick.first), axis(rightStick.second))
        moved = GamepadState(
            buttons = (if (hatX < -0.5f) PadButtons.DPAD_LEFT else 0) or
                (if (hatX > 0.5f) PadButtons.DPAD_RIGHT else 0) or
                (if (hatY < -0.5f) PadButtons.DPAD_UP else 0) or
                (if (hatY > 0.5f) PadButtons.DPAD_DOWN else 0),
            leftTrigger = triggerValue(maxOf(axis(MotionEvent.AXIS_LTRIGGER), axis(MotionEvent.AXIS_BRAKE))),
            rightTrigger = triggerValue(maxOf(axis(MotionEvent.AXIS_RTRIGGER), axis(MotionEvent.AXIS_GAS))),
            lx, ly, rx, ry,
        )
    }

    fun release() {
        held.clear()
        moved = GamepadState()
    }

    /** Down is positive on Android, and up on the host. */
    private fun stick(x: Float, y: Float) =
        if (hypot(x, y) < DEADZONE) 0 to 0 else stickValue(x) to stickValue(-y)
}

/** The host's gamepads: a controller keeps its place from its first input until it is unplugged. */
class GamepadSlots(private val out: RemoteInput) {
    private class Slot(val device: Int, val gamepad: HardwareGamepad)

    private val slots = arrayOfNulls<Slot>(4)
    private val sent = Array(slots.size) { GamepadState() }

    /** The gamepad on the screen, which shares the first place with a controller. */
    var virtual = GamepadState()
        set(state) {
            field = state
            send(0)
        }

    fun update(device: Int, has: (axis: Int) -> Boolean, change: HardwareGamepad.() -> Unit) {
        var index = slots.indexOfFirst { it?.device == device }
        if (index < 0) {
            index = slots.indexOfFirst { it == null }
            if (index < 0) return
            slots[index] = Slot(device, HardwareGamepad(has))
        }
        slots[index]?.gamepad?.change()
        send(index)
    }

    fun remove(device: Int) {
        val index = slots.indexOfFirst { it?.device == device }
        if (index < 0) return
        slots[index] = null
        send(index)
    }

    fun deviceAt(index: Int): Int? = slots.getOrNull(index)?.device

    /** Lets go of everything on the host. */
    fun release() {
        slots.forEach { it?.gamepad?.release() }
        virtual = GamepadState()
        slots.indices.forEach(::send)
    }

    private fun send(index: Int) {
        val own = slots[index]?.gamepad?.state ?: GamepadState()
        val state = if (index == 0) own + virtual else own
        if (state == sent[index]) return
        sent[index] = state
        out.gamepad(index, state)
    }
}

/** The controllers of this device, for as long as a session. */
class Gamepads(context: Context, out: RemoteInput) : InputManager.InputDeviceListener {
    private val slots = GamepadSlots(out)
    private val manager = context.getSystemService(InputManager::class.java)

    /** Whether the host has gamepads. */
    var enabled = false
    private var focused = true

    init {
        manager.registerInputDeviceListener(this, Handler(Looper.getMainLooper()))
    }

    fun setVirtual(change: (GamepadState) -> GamepadState) {
        slots.virtual = change(slots.virtual)
    }

    /** Returns whether the key is one of a controller, which would move the focus of the app. */
    fun onKey(event: KeyEvent): Boolean {
        if (!enabled) return false
        val device = event.device?.takeIf(::isGamepad) ?: return false
        // Some keyboards say that they are controllers too.
        val arrows = event.keyCode in DPAD && device.keyboardType == InputDevice.KEYBOARD_TYPE_ALPHABETIC
        if (arrows || event.keyCode !in DPAD && !KeyEvent.isGamepadButton(event.keyCode)) return false
        slots.update(device.id, device::hasAxis) { onKey(event.keyCode, event.action == KeyEvent.ACTION_DOWN) }
        return true
    }

    /** Returns whether the event is one of a controller. */
    fun onMotion(event: MotionEvent): Boolean {
        if (!enabled || !event.isFromSource(InputDevice.SOURCE_JOYSTICK)) return false
        val device = event.device ?: return false
        slots.update(device.id, device::hasAxis) { onMove(event::getAxisValue) }
        return true
    }

    /** Speeds from 0 to 65535, from now on: [low] of the heavy motor and [high] of the light one. */
    fun rumble(index: Int, low: Int, high: Int) {
        if (focused) slots.deviceAt(index)?.let { vibrate(it, low, high) }
    }

    private fun vibrate(id: Int, low: Int, high: Int) {
        val device = InputDevice.getDevice(id) ?: return
        val (strong, weak) = (low shr 8) to (high shr 8)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            vibrate(device.vibratorManager, strong, weak)
        } else {
            @Suppress("DEPRECATION")
            val vibrator = device.vibrator
            val amplitude = maxOf(strong, weak)
            if (amplitude == 0) vibrator.cancel() else vibrator.vibrate(rumbleAt(amplitude))
        }
    }

    @RequiresApi(Build.VERSION_CODES.S)
    private fun vibrate(vibrators: VibratorManager, strong: Int, weak: Int) {
        val ids = vibrators.vibratorIds
        // Android lists the heavy motor first.
        val speeds = if (ids.size == 1) listOf(maxOf(strong, weak)) else listOf(strong, weak)
        val running = ids.zip(speeds).filter { (_, speed) -> speed > 0 }
        if (running.isEmpty()) return vibrators.cancel()
        val motors = CombinedVibration.startParallel()
        running.forEach { (motor, speed) -> motors.addVibrator(motor, rumbleAt(speed)) }
        vibrators.vibrate(motors.combine())
    }

    /** Far longer than games rumble without a change, and it ends if the app can't end it. */
    private fun rumbleAt(amplitude: Int) = VibrationEffect.createOneShot(60_000, amplitude)

    fun focusChanged(focused: Boolean) {
        this.focused = focused
        if (!focused) release()
    }

    /** Lets go of everything on the host, and stops the motors here. */
    fun release() {
        slots.release()
        for (index in 0..3) slots.deviceAt(index)?.let { vibrate(it, 0, 0) }
    }

    fun close() {
        release()
        manager.unregisterInputDeviceListener(this)
    }

    override fun onInputDeviceAdded(deviceId: Int) = Unit
    override fun onInputDeviceChanged(deviceId: Int) = Unit
    override fun onInputDeviceRemoved(deviceId: Int) = slots.remove(deviceId)
}

private fun isGamepad(device: InputDevice) =
    device.supportsSource(InputDevice.SOURCE_GAMEPAD) || device.supportsSource(InputDevice.SOURCE_JOYSTICK)

private fun InputDevice.hasAxis(axis: Int) = getMotionRange(axis, InputDevice.SOURCE_JOYSTICK) != null

/**
 * Where a finger on the D-pad or on the four buttons presses, as bits of the D-pad. [x] and [y] are
 * from the middle, in radiuses, and down is positive. Two neighbours are pressed where the shorter way
 * is more than [diagonal] of the longer one.
 */
fun directions(x: Float, y: Float, diagonal: Float): Int {
    if (hypot(x, y) < 0.2f) return 0
    val horizontal = if (x < 0) PadButtons.DPAD_LEFT else PadButtons.DPAD_RIGHT
    val vertical = if (y < 0) PadButtons.DPAD_UP else PadButtons.DPAD_DOWN
    return when {
        abs(y) < abs(x) * diagonal -> horizontal
        abs(x) < abs(y) * diagonal -> vertical
        else -> horizontal or vertical
    }
}

/** How far a finger pushes a stick on the screen, at most to the edge. Units as in [directions]. */
fun virtualStick(x: Float, y: Float): Pair<Float, Float> {
    val length = hypot(x, y)
    return when {
        length < 0.08f -> 0f to 0f
        length > 1f -> x / length to y / length
        else -> x to y
    }
}
