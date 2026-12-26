package com.iris.android.input

import android.view.MotionEvent

/** Turns the buttons that Android says are held into presses and releases. */
class MouseButtons(private val out: RemoteInput) {
    private var held = 0

    fun update(buttonState: Int) {
        val changed = held xor buttonState
        held = buttonState
        for ((mask, button) in BUTTONS) {
            if (changed and mask != 0) out.mouseButton(button, buttonState and mask != 0)
        }
    }

    /** For when the host has released them all. */
    fun forget() {
        held = 0
    }

    private companion object {
        val BUTTONS = listOf(
            MotionEvent.BUTTON_PRIMARY to Buttons.LEFT,
            MotionEvent.BUTTON_SECONDARY to Buttons.RIGHT,
            MotionEvent.BUTTON_TERTIARY to Buttons.MIDDLE,
            MotionEvent.BUTTON_BACK to Buttons.BACK,
            MotionEvent.BUTTON_FORWARD to Buttons.FORWARD,
        )
    }
}
