package com.iris.android.session

import android.annotation.SuppressLint
import android.content.Context
import android.graphics.Bitmap
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.text.InputType
import android.view.InputDevice
import android.view.KeyCharacterMap
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.PixelCopy
import android.view.PointerIcon
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.ViewGroup
import android.view.inputmethod.BaseInputConnection
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import android.view.inputmethod.InputMethodManager
import androidx.compose.ui.geometry.Offset
import com.iris.android.data.TouchMode
import com.iris.android.input.DirectGestures
import com.iris.android.input.Finger
import com.iris.android.input.HOST_KEYS
import com.iris.android.input.KeyStroke
import com.iris.android.input.MouseButtons
import com.iris.android.input.PalmRejection
import com.iris.android.input.StylusInput
import com.iris.android.input.TouchFrame
import com.iris.android.input.TouchGestures
import com.iris.android.input.TouchPhase
import com.iris.android.input.TouchpadGesture
import com.iris.android.input.TouchpadGestures
import com.iris.android.input.TrackpadGestures
import com.iris.android.input.Viewport
import kotlin.math.roundToInt

/**
 * What [action] is for some of the fingers alone, with the index of the finger that it is about. [index]
 * is where that finger is among them, or -1 if it is another one, and [count] is how many they are.
 */
fun ownAction(action: Int, index: Int, count: Int): Int {
    val down = action == MotionEvent.ACTION_DOWN || action == MotionEvent.ACTION_POINTER_DOWN
    val up = action == MotionEvent.ACTION_UP || action == MotionEvent.ACTION_POINTER_UP
    return when {
        !down && !up -> action
        index < 0 -> MotionEvent.ACTION_MOVE
        count == 1 -> if (down) MotionEvent.ACTION_DOWN else MotionEvent.ACTION_UP
        else -> (if (down) MotionEvent.ACTION_POINTER_DOWN else MotionEvent.ACTION_POINTER_UP) or
            (index shl MotionEvent.ACTION_POINTER_INDEX_SHIFT)
    }
}

/** The remote screen: shows the video, and sends what fingers, stylus, mouse and keyboard do. */
@SuppressLint("ViewConstructor")
class RemoteView(context: Context, private val session: SessionController) : ViewGroup(context) {
    private val density = resources.displayMetrics.density
    private val main = Handler(Looper.getMainLooper())
    private val surface = SurfaceView(context)
    private val pointerView = PointerView(context)

    /** In dp. */
    private val viewport = Viewport()

    private val trackpad = TrackpadGestures(session.pointer, session.input, viewport, ::schedule, onZoom = ::place)
    private val capturedPad = TrackpadGestures(session.pointer, session.input, viewport, ::schedule, hardware = true, onZoom = ::place)
    private val direct = DirectGestures(session.pointer, session.input, viewport, ::schedule, ::place)
    private val touchpad = TouchpadGestures(session.pointer, session.input, viewport, ::schedule, ::place)
    private val palm = PalmRejection()
    private val stylus = StylusInput(session.pointer, session.input)
    private val mouse = MouseButtons(session.input)

    private var stylusUp = true

    /** Gets the rest of a gesture, even if the mode changes in between. */
    private var touching: TouchGestures? = null
    private var touchMode = TouchMode.TRACKPAD
    private var gameMode = false

    /** Android's own pointer has a speed of its own, so only a captured one can get another. */
    private var wantsCapture = false

    /** Until the next click on the remote screen, the pointer can reach the toolbar. */
    private var letGo = false
    private var showsPointer = true
    private var live = false
    private var videoWidth = 0
    private var videoHeight = 0

    init {
        isFocusable = true
        isFocusableInTouchMode = true
        // Android would draw a frame around the screen for keyboards.
        defaultFocusHighlightEnabled = false
        addView(surface)
        addView(pointerView)
        surface.holder.addCallback(object : SurfaceHolder.Callback {
            override fun surfaceCreated(holder: SurfaceHolder) = session.setSurface(holder.surface)
            override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) = Unit
            override fun surfaceDestroyed(holder: SurfaceHolder) = session.setSurface(null)
        })
        // The one of the host shows instead.
        pointerIcon = PointerIcon.getSystemIcon(context, PointerIcon.TYPE_NULL)
    }

    fun update(state: SessionState, touchMode: TouchMode) {
        if (state.phase != Phase.Live || touchMode != this.touchMode || state.gameMode != gameMode) stopMomentum()
        this.touchMode = touchMode
        val wasLive = live
        live = state.phase == Phase.Live
        keepScreenOn = live && state.prefs.keepClientAwake
        showsPointer = !state.prefs.showHostCursor && !state.gameMode
        pointerView.look = state.pointerLook
        gameMode = state.gameMode
        session.pointer.sensitivity = state.prefs.pointerSensitivity
        val capture = live && !state.viewOnly && (gameMode || state.prefs.pointerSensitivity != 1f)
        if (capture != wantsCapture) {
            wantsCapture = capture
            letGo = false
            syncCapture()
        }
        if (live && !wasLive) requestFocus()
        val display = state.streamed
        val width = if (state.videoWidth > 0) state.videoWidth else display?.width ?: 0
        val height = if (state.videoHeight > 0) state.videoHeight else display?.height ?: 0
        if (width != videoWidth || height != videoHeight) {
            videoWidth = width
            videoHeight = height
            // The buffers keep the size of the video, and the display hardware scales them.
            if (width > 0 && height > 0) surface.holder.setFixedSize(width, height)
            fit()
        }
        place()
    }

    /** Hands over the picture in the size of the video, or `null` if there is none. */
    fun screenshot(onPicture: (Bitmap?) -> Unit) {
        if (videoWidth <= 0 || videoHeight <= 0 || !surface.holder.surface.isValid) return onPicture(null)
        val picture = Bitmap.createBitmap(videoWidth, videoHeight, Bitmap.Config.ARGB_8888)
        PixelCopy.request(surface, picture, { result ->
            onPicture(picture.takeIf { result == PixelCopy.SUCCESS })
        }, main)
    }

    private fun schedule(delayMs: Long, action: () -> Unit): () -> Unit {
        val runnable = Runnable(action)
        main.postDelayed(runnable, delayMs)
        return { main.removeCallbacks(runnable) }
    }

    private fun stopMomentum() {
        trackpad.stopMomentum()
        capturedPad.stopMomentum()
        direct.stopMomentum()
        touchpad.stopMomentum()
    }

    /** Whichever device scrolled last, any other that is used now ends it. */
    private fun stopMomentumOn(event: MotionEvent) {
        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN, MotionEvent.ACTION_BUTTON_PRESS, MotionEvent.ACTION_SCROLL -> stopMomentum()
        }
    }

    // Layout

    override fun onLayout(changed: Boolean, left: Int, top: Int, right: Int, bottom: Int) {
        pointerView.layout(0, 0, width, height)
        layoutSurface()
    }

    override fun onSizeChanged(width: Int, height: Int, oldWidth: Int, oldHeight: Int) = fit()

    private fun fit() {
        viewport.resize(width / density, height / density, videoWidth, videoHeight)
        layoutSurface()
        place()
    }

    private fun layoutSurface() {
        val left = (viewport.left * density).roundToInt()
        val top = (viewport.top * density).roundToInt()
        val right = left + (viewport.width * density).roundToInt()
        val bottom = top + (viewport.height * density).roundToInt()
        // Without a size there would be no surface to decode to.
        if (right > left && bottom > top) surface.layout(left, top, right, bottom) else surface.layout(0, 0, width, height)
    }

    /** Puts everything where the zoom and the pointer are now. */
    private fun place() {
        layoutSurface()
        pointerView.visibility = if (showsPointer && live && viewport.width > 0) VISIBLE else INVISIBLE
        pointerView.scale = viewport.width * density / session.pointer.width
        val x = viewport.left + session.pointer.x * viewport.width
        val y = viewport.top + session.pointer.y * viewport.height
        pointerView.moveTo(x * density, y * density)
    }

    /** Only when [move] moves the pointer, or two fingers could not pan away from it. Game mode never moves it. */
    private inline fun followingPointer(move: () -> Unit) {
        val pointer = session.pointer
        val (x, y) = pointer.x to pointer.y
        move()
        if (pointer.x != x || pointer.y != y) viewport.followPointer(pointer.x, pointer.y)
    }

    // Pointers

    /**
     * Takes [event] without the fingers that are on the gamepad, which would become part of the gestures.
     * [fingers] is where the others are, those of this view.
     */
    fun onTouchBeside(fingers: List<Offset>, event: MotionEvent) {
        val own = fingers.map { finger ->
            (0 until event.pointerCount).minBy { (Offset(event.getX(it), event.getY(it)) - finger).getDistanceSquared() }
        }.distinct().sorted()
        if (own.isEmpty() || own.size == event.pointerCount) {
            dispatchTouchEvent(event)
            return
        }
        val part = MotionEvent.obtain(
            event.downTime,
            event.eventTime,
            ownAction(event.actionMasked, own.indexOf(event.actionIndex), own.size),
            own.size,
            Array(own.size) { MotionEvent.PointerProperties().also { to -> event.getPointerProperties(own[it], to) } },
            Array(own.size) { MotionEvent.PointerCoords().also { to -> event.getPointerCoords(own[it], to) } },
            event.metaState,
            event.buttonState,
            event.xPrecision,
            event.yPrecision,
            event.deviceId,
            event.edgeFlags,
            event.source,
            event.flags,
        )
        dispatchTouchEvent(part)
        part.recycle()
    }

    override fun onInterceptTouchEvent(event: MotionEvent) = true

    @SuppressLint("ClickableViewAccessibility")
    override fun onTouchEvent(event: MotionEvent): Boolean {
        if (event.actionMasked == MotionEvent.ACTION_DOWN) requestFocus()
        return pointerEvent(event)
    }

    override fun onGenericMotionEvent(event: MotionEvent): Boolean =
        event.isFromSource(InputDevice.SOURCE_CLASS_POINTER) && pointerEvent(event)

    private fun pointerEvent(event: MotionEvent): Boolean {
        if (!live) return true
        stopMomentumOn(event)
        if (event.actionMasked == MotionEvent.ACTION_SCROLL) {
            wheel(event)
            return true
        }
        if (touchpadEvent(event)) return true
        val stylusIndex = (0 until event.pointerCount).firstOrNull {
            val tool = event.getToolType(it)
            tool == MotionEvent.TOOL_TYPE_STYLUS || tool == MotionEvent.TOOL_TYPE_ERASER
        }
        when {
            stylusIndex != null -> stylusEvent(event, stylusIndex)
            // Touchpads that act as a mouse say that they are fingers.
            event.isFromSource(InputDevice.SOURCE_MOUSE) -> mouseEvent(event)
            else -> touchEvent(event, if (touchMode == TouchMode.DIRECT && !gameMode) direct else trackpad)
        }
        place()
        return true
    }

    private fun stylusEvent(event: MotionEvent, index: Int) {
        stopMomentum()
        // The hand was there first.
        touching?.onTouch(TouchFrame(TouchPhase.CANCEL, event.eventTime, emptyList()))
        touching = null
        val action = event.actionMasked
        val own = event.actionIndex == index
        val leaves = action == MotionEvent.ACTION_HOVER_EXIT || action == MotionEvent.ACTION_CANCEL ||
            action == MotionEvent.ACTION_UP || action == MotionEvent.ACTION_POINTER_UP && own
        palm.onStylus(event.eventTime, !leaves)
        when (action) {
            MotionEvent.ACTION_CANCEL -> return stylus.cancel()
            MotionEvent.ACTION_HOVER_ENTER -> stylus.enter()
            // Comes before every touch too, and has nothing new.
            MotionEvent.ACTION_HOVER_EXIT -> return
        }
        when (action) {
            MotionEvent.ACTION_DOWN, MotionEvent.ACTION_POINTER_DOWN -> if (own) stylusUp = false
            MotionEvent.ACTION_HOVER_ENTER, MotionEvent.ACTION_HOVER_MOVE -> stylusUp = true
        }
        if (leaves) stylusUp = true
        stylus.onStylus(
            x = viewport.remoteX(event.getX(index) / density),
            y = viewport.remoteY(event.getY(index) / density),
            touching = !stylusUp,
            barrel = event.buttonState and
                (MotionEvent.BUTTON_STYLUS_PRIMARY or MotionEvent.BUTTON_SECONDARY) != 0,
        )
    }

    private fun mouseEvent(event: MotionEvent) {
        if (event.actionMasked == MotionEvent.ACTION_HOVER_EXIT) return
        if (event.actionMasked == MotionEvent.ACTION_DOWN && letGo) {
            letGo = false
            syncCapture()
        }
        // While captured, the position stays where it was.
        if (!hasPointerCapture()) {
            session.pointer.moveTo(
                viewport.remoteX(event.x / density),
                viewport.remoteY(event.y / density),
            )
        }
        val buttons = when (event.actionMasked) {
            MotionEvent.ACTION_CANCEL -> 0
            // Remote controls and automation press without saying with which button.
            MotionEvent.ACTION_DOWN, MotionEvent.ACTION_MOVE ->
                if (event.buttonState != 0) event.buttonState else MotionEvent.BUTTON_PRIMARY
            else -> event.buttonState
        }
        mouse.update(buttons)
    }

    private fun wheel(event: MotionEvent) = session.input.mouseScroll(
        event.getAxisValue(MotionEvent.AXIS_HSCROLL),
        event.getAxisValue(MotionEvent.AXIS_VSCROLL),
    )

    /** Returns whether the event belongs to a gesture that Android has recognised on a touchpad. */
    private fun touchpadEvent(event: MotionEvent): Boolean {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.UPSIDE_DOWN_CAKE) return false
        val phase = when (event.actionMasked) {
            MotionEvent.ACTION_DOWN -> TouchPhase.DOWN
            // A pinch has a second made-up finger, which comes and goes within the gesture.
            MotionEvent.ACTION_MOVE, MotionEvent.ACTION_POINTER_DOWN, MotionEvent.ACTION_POINTER_UP -> TouchPhase.MOVE
            MotionEvent.ACTION_UP -> TouchPhase.UP
            MotionEvent.ACTION_CANCEL -> TouchPhase.CANCEL
            else -> return false
        }
        val gesture = when (event.classification) {
            MotionEvent.CLASSIFICATION_TWO_FINGER_SWIPE -> TouchpadGesture.SCROLL
            MotionEvent.CLASSIFICATION_PINCH -> TouchpadGesture.PINCH
            else -> null
        }
        // Each sample counts from the one before it.
        var scrollX = event.getAxisValue(MotionEvent.AXIS_GESTURE_SCROLL_X_DISTANCE)
        var scrollY = event.getAxisValue(MotionEvent.AXIS_GESTURE_SCROLL_Y_DISTANCE)
        var scale = event.getAxisValue(MotionEvent.AXIS_GESTURE_PINCH_SCALE_FACTOR)
        for (index in 0 until event.historySize) {
            scrollX += event.getHistoricalAxisValue(MotionEvent.AXIS_GESTURE_SCROLL_X_DISTANCE, index)
            scrollY += event.getHistoricalAxisValue(MotionEvent.AXIS_GESTURE_SCROLL_Y_DISTANCE, index)
            scale *= event.getHistoricalAxisValue(MotionEvent.AXIS_GESTURE_PINCH_SCALE_FACTOR, index)
        }
        return touchpad.onTouch(
            phase,
            event.eventTime,
            gesture,
            at = Finger(event.x / density, event.y / density),
            scrolled = Finger(scrollX / density, scrollY / density),
            scale = scale,
        )
    }

    private fun touchEvent(event: MotionEvent, wanted: TouchGestures) {
        val action = event.actionMasked
        if (!palm.allowsFingers(event.eventTime, first = action == MotionEvent.ACTION_DOWN)) return
        val gestures = if (action == MotionEvent.ACTION_DOWN) wanted.also { touching = it } else touching ?: return
        fun send(phase: TouchPhase, except: Int = -1) {
            val fingers = (0 until event.pointerCount).filter { it != except }
                .map { Finger(event.getX(it) / density, event.getY(it) / density) }
            val frame = TouchFrame(phase, event.eventTime, fingers)
            if (gestures === direct) gestures.onTouch(frame) else followingPointer { gestures.onTouch(frame) }
        }
        when (action) {
            MotionEvent.ACTION_DOWN, MotionEvent.ACTION_POINTER_DOWN -> send(TouchPhase.DOWN)
            MotionEvent.ACTION_MOVE -> send(TouchPhase.MOVE)
            MotionEvent.ACTION_POINTER_UP, MotionEvent.ACTION_UP -> send(TouchPhase.UP, except = event.actionIndex)
            MotionEvent.ACTION_CANCEL -> send(TouchPhase.CANCEL)
        }
        if (action == MotionEvent.ACTION_UP || action == MotionEvent.ACTION_CANCEL) touching = null
    }

    // Capture, for game mode and for another sensitivity

    private fun syncCapture() {
        if (wantsCapture && !letGo && hasWindowFocus()) {
            requestFocus()
            requestPointerCapture()
        } else {
            releasePointerCapture()
        }
    }

    override fun onCapturedPointerEvent(event: MotionEvent): Boolean {
        if (!live) return true
        stopMomentumOn(event)
        if (event.actionMasked == MotionEvent.ACTION_SCROLL) {
            wheel(event)
            return true
        }
        if (touchpadEvent(event)) return true
        if (event.isFromSource(InputDevice.SOURCE_TOUCHPAD)) {
            // Where the fingers are on the pad.
            touchEvent(event, capturedPad)
            if (event.buttonState != 0) capturedPad.pressed()
            mouse.update(event.buttonState)
            place()
            return true
        }
        // The position is how far the mouse has moved since the last event.
        var dx = event.x
        var dy = event.y
        for (index in 0 until event.historySize) {
            dx += event.getHistoricalX(index)
            dy += event.getHistoricalY(index)
        }
        followingPointer { session.pointer.moveBy(dx, dy) }
        mouse.update(event.buttonState)
        place()
        return true
    }

    override fun onDetachedFromWindow() {
        stopMomentum()
        // The window would keep the pointer after the session.
        releasePointerCapture()
        super.onDetachedFromWindow()
    }

    override fun onWindowFocusChanged(hasWindowFocus: Boolean) {
        super.onWindowFocusChanged(hasWindowFocus)
        session.focusChanged(hasWindowFocus)
        if (!hasWindowFocus) {
            stopMomentum()
            // The host has let go of the buttons with the keys.
            mouse.forget()
            stylus.cancel()
        }
        syncCapture()
    }

    // Keyboard

    // On-screen keyboards would take the keys of real ones and turn them into text.
    override fun onKeyPreIme(keyCode: Int, event: KeyEvent): Boolean = onKey(event)

    /** Returns whether the key is for the host. */
    fun onKey(event: KeyEvent): Boolean {
        // Some mice send Back for their buttons, which are handled as buttons.
        if (event.isFromSource(InputDevice.SOURCE_MOUSE)) return true
        if (!live) return false
        if (session.gamepads.onKey(event)) return true
        // With Ctrl, what is left of it would zoom.
        if (event.action == KeyEvent.ACTION_DOWN) stopMomentum()
        val escapes = event.keyCode == KeyEvent.KEYCODE_G && event.isCtrlPressed && event.isAltPressed && event.isShiftPressed
        if (wantsCapture && escapes) {
            if (event.action == KeyEvent.ACTION_DOWN) {
                if (gameMode) {
                    session.changeGameMode(false)
                } else {
                    letGo = true
                    syncCapture()
                }
            }
            return true
        }
        return when (event.action) {
            KeyEvent.ACTION_DOWN, KeyEvent.ACTION_UP -> session.keys.onKey(
                KeyStroke(
                    code = event.keyCode,
                    down = event.action == KeyEvent.ACTION_DOWN,
                    repeat = event.repeatCount > 0,
                    typed = event.unicodeChar,
                    base = event.getUnicodeChar(0) and KeyCharacterMap.COMBINING_ACCENT_MASK,
                ),
            )
            else -> false
        }
    }

    /** Returns whether the event is one of a gamepad, whatever has the focus. */
    fun onGamepadMotion(event: MotionEvent): Boolean = live && session.gamepads.onMotion(event)

    fun toggleKeyboard(show: Boolean) {
        val manager = context.getSystemService(InputMethodManager::class.java)
        if (show) {
            requestFocus()
            manager.showSoftInput(this, 0)
        } else {
            manager.hideSoftInputFromWindow(windowToken, 0)
        }
    }

    override fun onCheckIsTextEditor() = true

    override fun onCreateInputConnection(info: EditorInfo): InputConnection {
        // Suggestions would replace words that are on the host already.
        info.inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD or
            InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS or InputType.TYPE_TEXT_FLAG_MULTI_LINE
        info.imeOptions = EditorInfo.IME_FLAG_NO_EXTRACT_UI or EditorInfo.IME_FLAG_NO_FULLSCREEN or
            EditorInfo.IME_ACTION_NONE
        val keyboard = session.softKeyboard
        return object : BaseInputConnection(this, false) {
            override fun setComposingText(text: CharSequence, newCursorPosition: Int): Boolean {
                if (live) keyboard.compose(text.toString())
                return true
            }

            override fun commitText(text: CharSequence, newCursorPosition: Int): Boolean {
                if (live) keyboard.commit(text.toString())
                return true
            }

            override fun finishComposingText(): Boolean {
                keyboard.finishComposing()
                return true
            }

            override fun deleteSurroundingText(beforeLength: Int, afterLength: Int): Boolean {
                if (live) keyboard.delete(beforeLength, afterLength)
                return true
            }

            override fun sendKeyEvent(event: KeyEvent): Boolean {
                val key = HOST_KEYS[event.keyCode]
                if (event.unicodeChar != 0 && event.keyCode != KeyEvent.KEYCODE_ENTER) {
                    if (live && event.action == KeyEvent.ACTION_DOWN) {
                        keyboard.commit(String(Character.toChars(event.unicodeChar)))
                    }
                } else if (key != null && live && event.action == KeyEvent.ACTION_DOWN) {
                    keyboard.press(key.keySym)
                }
                return true
            }
        }
    }
}
