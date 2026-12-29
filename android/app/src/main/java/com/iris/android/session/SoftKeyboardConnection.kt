package com.iris.android.session

import android.text.InputType
import android.view.KeyEvent
import android.view.View
import android.view.inputmethod.BaseInputConnection
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import android.view.inputmethod.InputMethodManager
import com.iris.android.input.HOST_KEYS
import com.iris.android.input.SoftKeyboard

fun View.toggleKeyboard(show: Boolean) {
    val manager = context.getSystemService(InputMethodManager::class.java)
    if (show) {
        requestFocus()
        manager.showSoftInput(this, 0)
    } else {
        manager.hideSoftInputFromWindow(windowToken, 0)
    }
}

/** For a view that types what on-screen keyboards make on the host. */
fun View.softKeyboardConnection(info: EditorInfo, keyboard: SoftKeyboard, live: () -> Boolean): InputConnection {
    // Suggestions would replace words that are on the host already.
    info.inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD or
        InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS or InputType.TYPE_TEXT_FLAG_MULTI_LINE
    info.imeOptions = EditorInfo.IME_FLAG_NO_EXTRACT_UI or EditorInfo.IME_FLAG_NO_FULLSCREEN or
        EditorInfo.IME_ACTION_NONE
    return object : BaseInputConnection(this, false) {
        override fun setComposingText(text: CharSequence, newCursorPosition: Int): Boolean {
            if (live()) keyboard.compose(text.toString())
            return true
        }

        override fun commitText(text: CharSequence, newCursorPosition: Int): Boolean {
            if (live()) keyboard.commit(text.toString())
            return true
        }

        override fun finishComposingText(): Boolean {
            keyboard.finishComposing()
            return true
        }

        override fun deleteSurroundingText(beforeLength: Int, afterLength: Int): Boolean {
            if (live()) keyboard.delete(beforeLength, afterLength)
            return true
        }

        override fun sendKeyEvent(event: KeyEvent): Boolean {
            val key = HOST_KEYS[event.keyCode]
            if (event.unicodeChar != 0 && event.keyCode != KeyEvent.KEYCODE_ENTER) {
                if (live() && event.action == KeyEvent.ACTION_DOWN) {
                    keyboard.commit(String(Character.toChars(event.unicodeChar)))
                }
            } else if (key != null && live() && event.action == KeyEvent.ACTION_DOWN) {
                keyboard.press(key.keySym)
            }
            return true
        }
    }
}
