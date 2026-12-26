package com.iris.android.input

import android.view.KeyEvent

/** Set in what a dead key types, which is the accent for the next character. */
private const val COMBINING_ACCENT = 1 shl 31

/** A press or release, without what only Android can tell. */
class KeyStroke(
    val code: Int,
    val down: Boolean,
    val repeat: Boolean = false,
    /** What the key types with the modifiers that are held. 0 for nothing. */
    val typed: Int = 0,
    /** What the key types without any. */
    val base: Int = 0,
)

/**
 * Turns the keys of a keyboard into what the host needs: typed text as text, whatever the layout, and
 * everything else as keysyms. Games get the physical keys.
 */
class KeyForwarder(
    private val out: RemoteInput,
    /** Puts an accent on a character. Returns 0 if there is no such character. */
    private val combine: (accent: Int, char: Int) -> Int,
) {
    /** Change these two only after [reset]. */
    var game = false
    var swapCtrlMeta = false

    /** How to release each key that is held on the host. */
    private val held = mutableMapOf<Int, () -> Unit>()
    private val modifiers = mutableSetOf<Int>()
    private var accent = 0

    /** Returns whether the key is one for the host. */
    fun onKey(stroke: KeyStroke): Boolean {
        val key = HOST_KEYS[swapped(stroke.code)]
        if (!stroke.down) {
            modifiers -= stroke.code
            held.remove(stroke.code)?.invoke()
            return key != null || stroke.typed != 0
        }
        if (game) {
            if (key == null) return false
            if (!stroke.repeat) press(stroke.code, key.hidUsage, out::rawKey)
            return true
        }
        return desktopKey(stroke, key)
    }

    private fun desktopKey(stroke: KeyStroke, key: HostKey?): Boolean {
        when (stroke.code) {
            // Android has put it into what the keys type.
            KeyEvent.KEYCODE_CAPS_LOCK, KeyEvent.KEYCODE_NUM_LOCK -> return true
            in MODIFIERS -> {
                modifiers += stroke.code
                // AltGr mostly makes characters, which the host would take for shortcuts with Alt.
                if (stroke.code != KeyEvent.KEYCODE_ALT_RIGHT && !stroke.repeat) {
                    press(stroke.code, key!!.keySym, out::key)
                }
                return true
            }
        }
        val altGr = KeyEvent.KEYCODE_ALT_RIGHT in modifiers
        val shortcut = modifiers.any { it in SHORTCUT_MODIFIERS }
        if (stroke.typed != 0 && !shortcut && stroke.code !in CONTROL_KEYS) {
            type(stroke.typed)
            return true
        }
        val keySym = if (stroke.base > ' '.code) charKeySym(stroke.base) else key?.keySym ?: return false
        if (altGr && KeyEvent.KEYCODE_ALT_RIGHT !in held) {
            press(KeyEvent.KEYCODE_ALT_RIGHT, HOST_KEYS.getValue(KeyEvent.KEYCODE_ALT_RIGHT).keySym, out::key)
        }
        accent = 0
        press(stroke.code, keySym, out::key)
        return true
    }

    private fun type(typed: Int) {
        if (typed and COMBINING_ACCENT != 0) {
            // Two dead keys in a row type the first.
            if (accent != 0) out.text(String(Character.toChars(accent)))
            accent = typed and COMBINING_ACCENT.inv()
            return
        }
        val combined = if (accent != 0) combine(accent, typed) else typed
        if (combined == 0) out.text(String(Character.toChars(accent)))
        out.text(String(Character.toChars(if (combined == 0) typed else combined)))
        accent = 0
    }

    private fun press(code: Int, number: Int, send: (Int, Boolean) -> Unit) {
        send(number, true)
        held[code] = { send(number, false) }
    }

    /** Lets go of everything on the host. */
    fun reset() {
        held.clear()
        modifiers.clear()
        accent = 0
        out.releaseAll()
    }

    private fun swapped(code: Int) = if (!swapCtrlMeta) code else SWAPPED[code] ?: code

    private companion object {
        val SWAPPED = mapOf(
            KeyEvent.KEYCODE_CTRL_LEFT to KeyEvent.KEYCODE_META_LEFT,
            KeyEvent.KEYCODE_META_LEFT to KeyEvent.KEYCODE_CTRL_LEFT,
            KeyEvent.KEYCODE_CTRL_RIGHT to KeyEvent.KEYCODE_META_RIGHT,
            KeyEvent.KEYCODE_META_RIGHT to KeyEvent.KEYCODE_CTRL_RIGHT,
        )
        val SHORTCUT_MODIFIERS = SWAPPED.keys + KeyEvent.KEYCODE_ALT_LEFT
        val MODIFIERS = SHORTCUT_MODIFIERS + setOf(
            KeyEvent.KEYCODE_ALT_RIGHT,
            KeyEvent.KEYCODE_SHIFT_LEFT,
            KeyEvent.KEYCODE_SHIFT_RIGHT,
        )

        /** Android has characters for these, but programs wait for the keys. */
        val CONTROL_KEYS = setOf(
            KeyEvent.KEYCODE_ENTER,
            KeyEvent.KEYCODE_NUMPAD_ENTER,
            KeyEvent.KEYCODE_TAB,
            KeyEvent.KEYCODE_ESCAPE,
            KeyEvent.KEYCODE_DEL,
            KeyEvent.KEYCODE_FORWARD_DEL,
        )
    }
}

fun charKeySym(char: Int): Int = when (char) {
    in 0x20..0x7E, in 0xA0..0xFF -> char
    else -> 0x01000000 or char
}
