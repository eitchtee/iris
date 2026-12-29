package com.iris.android.input

import com.iris.android.input.SoftKeyboard.Modifier

private const val BACKSPACE = 0xFF08
private const val DELETE = 0xFFFF
private const val RETURN = 0xFF0D

/** What the bar shows instead of its usual keys while Fn is on, with keysyms. */
val FN_KEYS = (1..12).map { "F$it" to 0xFFBD + it } + listOf(
    "Home" to 0xFF50, "End" to 0xFF57, "PgUp" to 0xFF55, "PgDn" to 0xFF56, "Ins" to 0xFF63, "PrtSc" to 0xFF61,
)

/** With the keysyms that X11 has for the keys of multimedia keyboards. */
enum class MediaKey(val keySym: Int) {
    PREVIOUS(0x1008FF16),
    PLAY_PAUSE(0x1008FF14),
    NEXT(0x1008FF17),
    MUTE(0x1008FF12),
    VOLUME_DOWN(0x1008FF11),
    VOLUME_UP(0x1008FF13),
}

/** Types what the on-screen keyboard makes, together with the keys of the bar above it. */
class SoftKeyboard(private val out: RemoteInput, private val onModifiers: (Set<Modifier>) -> Unit) {
    enum class Modifier(val keySym: Int) { CTRL(0xFFE3), ALT(0xFFE9), META(0xFFEB), SHIFT(0xFFE1) }

    /** Held on the host until the next key, so that a click can come with them too. */
    private val modifiers = mutableSetOf<Modifier>()

    /** Text that the keyboard may still replace, as it is on the host now. */
    private var composing = ""

    fun toggle(modifier: Modifier) {
        val down = modifiers.add(modifier) || !modifiers.remove(modifier)
        out.key(modifier.keySym, down)
        onModifiers(modifiers.toSet())
    }

    fun press(keySym: Int) {
        composing = ""
        tap(keySym)
        releaseModifiers()
    }

    /** One of many while a key is held. Modifiers stay until [endRepeat], as on a real keyboard. */
    fun repeat(keySym: Int) {
        composing = ""
        tap(keySym)
    }

    fun endRepeat() = releaseModifiers()

    fun compose(text: String) {
        val kept = composing.commonPrefixWith(text).let {
            // Not between the halves of a character.
            if (it.isNotEmpty() && it.last().isHighSurrogate()) it.dropLast(1) else it
        }
        val gone = composing.substring(kept.length)
        repeat(gone.codePointCount(0, gone.length)) { tap(BACKSPACE) }
        type(text.substring(kept.length))
        composing = text
    }

    fun commit(text: String) {
        compose(text)
        composing = ""
    }

    fun finishComposing() {
        composing = ""
    }

    fun delete(before: Int, after: Int) {
        repeat(before) { tap(BACKSPACE) }
        repeat(after) { tap(DELETE) }
        releaseModifiers()
    }

    /** Forgets everything. The caller releases all keys. */
    fun reset() {
        composing = ""
        modifiers.clear()
        onModifiers(emptySet())
    }

    private fun type(text: String) {
        if (text.isEmpty()) return
        if (modifiers.any { it != Modifier.SHIFT }) {
            // Shortcuts are keys. Keyboards start sentences with capitals, which would add Shift.
            text.lowercase().codePoints().forEach { tap(charKeySym(it)) }
            releaseModifiers()
            return
        }
        // The host takes text as it is, also while Shift is held.
        val typed = if (modifiers.isEmpty()) text else text.capitals()
        typed.split('\n').forEachIndexed { index, line ->
            if (index > 0) tap(RETURN)
            if (line.isNotEmpty()) out.text(line)
        }
        releaseModifiers()
    }

    /** Unlike `uppercase`, keeps the number of characters, which corrections count: ß stays ß. */
    private fun String.capitals() = buildString {
        this@capitals.codePoints().forEach { appendCodePoint(Character.toUpperCase(it)) }
    }

    private fun tap(keySym: Int) {
        out.key(keySym, true)
        out.key(keySym, false)
    }

    private fun releaseModifiers() {
        if (modifiers.isEmpty()) return
        modifiers.forEach { out.key(it.keySym, false) }
        modifiers.clear()
        onModifiers(emptySet())
    }
}
