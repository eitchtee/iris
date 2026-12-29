package com.iris.android.session

import android.annotation.SuppressLint
import android.content.Context
import android.view.MotionEvent
import android.view.View
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import com.iris.android.input.Finger
import com.iris.android.input.TouchFrame
import com.iris.android.input.TouchPhase
import com.iris.android.input.TrackpadGestures

/** A touchpad without a picture, which on-screen keyboards type into. */
@SuppressLint("ViewConstructor")
class TrackpadView(context: Context, private val remote: RemoteControl) : View(context) {
    private val density = resources.displayMetrics.density
    private val gestures = TrackpadGestures(remote.pointer, remote.input, viewport = null, ::schedule)

    init {
        isFocusable = true
        isFocusableInTouchMode = true
        defaultFocusHighlightEnabled = false
    }

    private fun schedule(delayMs: Long, action: () -> Unit): () -> Unit {
        val runnable = Runnable(action)
        postDelayed(runnable, delayMs)
        return { removeCallbacks(runnable) }
    }

    @SuppressLint("ClickableViewAccessibility")
    override fun onTouchEvent(event: MotionEvent): Boolean {
        val phase = when (event.actionMasked) {
            MotionEvent.ACTION_DOWN, MotionEvent.ACTION_POINTER_DOWN -> TouchPhase.DOWN
            MotionEvent.ACTION_MOVE -> TouchPhase.MOVE
            MotionEvent.ACTION_POINTER_UP, MotionEvent.ACTION_UP -> TouchPhase.UP
            MotionEvent.ACTION_CANCEL -> TouchPhase.CANCEL
            else -> return true
        }
        val lifted = if (phase == TouchPhase.UP) event.actionIndex else -1
        val fingers = (0 until event.pointerCount).filter { it != lifted }
            .map { Finger(event.getX(it) / density, event.getY(it) / density) }
        gestures.onTouch(TouchFrame(phase, event.eventTime, fingers))
        return true
    }

    override fun onWindowFocusChanged(hasWindowFocus: Boolean) {
        super.onWindowFocusChanged(hasWindowFocus)
        if (hasWindowFocus) return
        gestures.stopMomentum()
        remote.releaseInput()
    }

    override fun onDetachedFromWindow() {
        gestures.stopMomentum()
        super.onDetachedFromWindow()
    }

    override fun onCheckIsTextEditor() = true

    override fun onCreateInputConnection(info: EditorInfo): InputConnection =
        softKeyboardConnection(info, remote.softKeyboard) { remote.live }
}
