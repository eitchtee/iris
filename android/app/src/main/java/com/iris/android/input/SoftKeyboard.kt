package com.iris.android.input

import com.iris.android.input.SoftKeyboard.Modifier

private const val BACKSPACE = 0xFF08
private const val DELETE = 0xFFFF
private const val RETURN = 0xFF0D

/** Types what the on-screen keyboard makes, together with the keys of the bar above it. */
class SoftKeyboard(private val out: RemoteInput, private val onModifiers: (Set<Modifier>) -> Unit) {
    enum class Modifier(val keySym: Int) { CTRL(0xFFE3), ALT(0xFFE9), META(0xFFEB) }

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
        if (modifiers.isNotEmpty()) {
            // Shortcuts are keys. Keyboards start sentences with capitals, which would add Shift.
            text.lowercase().codePoints().forEach { tap(charKeySym(it)) }
            releaseModifiers()
            return
        }
        text.split('\n').forEachIndexed { index, line ->
            if (index > 0) tap(RETURN)
            if (line.isNotEmpty()) out.text(line)
        }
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
