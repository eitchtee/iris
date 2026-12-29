package com.iris.android

import android.view.KeyEvent
import com.iris.android.input.FN_KEYS
import com.iris.android.input.HOST_KEYS
import com.iris.android.input.KeyForwarder
import com.iris.android.input.KeyStroke
import com.iris.android.input.SoftKeyboard
import com.iris.android.input.SoftKeyboard.Modifier
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

private const val ACUTE = 0xB4
private const val DEAD_ACUTE = (1 shl 31) or ACUTE

class KeyboardTest {
    private val out = Recorder()
    private val keys = KeyForwarder(out) { accent, char ->
        if (accent == ACUTE && char == 'a'.code) 'á'.code else 0
    }
    private var held = emptySet<Modifier>()
    private val soft = SoftKeyboard(out) { held = it }

    private fun press(code: Int, typed: Int = 0, base: Int = typed, repeat: Boolean = false): List<String> {
        keys.onKey(KeyStroke(code, down = true, repeat, typed, base))
        return out.take()
    }

    private fun lift(code: Int): List<String> {
        keys.onKey(KeyStroke(code, down = false))
        return out.take()
    }

    @Test
    fun `no two keys share a usage or a keysym by mistake`() {
        assertEquals(HOST_KEYS.size, HOST_KEYS.values.map { it.hidUsage }.toSet().size)
        // Keys of the number pad and of Japanese keyboards that type the same.
        val twice = HOST_KEYS.values.groupBy { it.keySym }.filterValues { it.size > 1 }.keys
        assertEquals(setOf(0x2C, 0x3D, 0x5C), twice)
    }

    @Test
    fun `characters are text and the rest are keys`() {
        assertEquals(listOf("text ç"), press(KeyEvent.KEYCODE_SEMICOLON, 'ç'.code))
        assertEquals(emptyList<String>(), lift(KeyEvent.KEYCODE_SEMICOLON))
        assertEquals(listOf("key ff0d down"), press(KeyEvent.KEYCODE_ENTER, '\n'.code))
        assertEquals(listOf("key ff0d up"), lift(KeyEvent.KEYCODE_ENTER))
        assertEquals(listOf("key ffbe down"), press(KeyEvent.KEYCODE_F1))
        assertEquals(listOf("key ffbe down"), press(KeyEvent.KEYCODE_F1, repeat = true))
        assertFalse(keys.onKey(KeyStroke(KeyEvent.KEYCODE_VOLUME_UP, down = true)))
    }

    @Test
    fun `shortcuts are keys`() {
        assertEquals(listOf("key ffe3 down"), press(KeyEvent.KEYCODE_CTRL_LEFT))
        assertEquals(listOf("key 63 down"), press(KeyEvent.KEYCODE_C, base = 'c'.code))
        assertEquals(listOf("key 63 up"), lift(KeyEvent.KEYCODE_C))
        assertEquals(listOf("key ffe3 up"), lift(KeyEvent.KEYCODE_CTRL_LEFT))
        assertEquals(listOf("text c"), press(KeyEvent.KEYCODE_C, 'c'.code))
    }

    @Test
    fun `AltGr reaches the host only with keys that type nothing`() {
        assertEquals(emptyList<String>(), press(KeyEvent.KEYCODE_ALT_RIGHT))
        assertEquals(listOf("text /"), press(KeyEvent.KEYCODE_Q, '/'.code, base = 'q'.code))
        assertEquals(listOf("key ffea down", "key ffbe down"), press(KeyEvent.KEYCODE_F1))
        lift(KeyEvent.KEYCODE_F1)
        assertEquals(listOf("key ffea up"), lift(KeyEvent.KEYCODE_ALT_RIGHT))
    }

    @Test
    fun `accents go onto the next character`() {
        assertEquals(emptyList<String>(), press(KeyEvent.KEYCODE_APOSTROPHE, DEAD_ACUTE, base = ACUTE))
        assertEquals(listOf("text á"), press(KeyEvent.KEYCODE_A, 'a'.code))
        press(KeyEvent.KEYCODE_APOSTROPHE, DEAD_ACUTE, base = ACUTE)
        assertEquals(listOf("text ´", "text x"), press(KeyEvent.KEYCODE_X, 'x'.code))
    }

    @Test
    fun `Ctrl and Meta swap on their own side, for games too`() {
        keys.swapCtrlMeta = true
        assertEquals(listOf("key ffeb down"), press(KeyEvent.KEYCODE_CTRL_LEFT))
        assertEquals(listOf("key ffeb up"), lift(KeyEvent.KEYCODE_CTRL_LEFT))
        keys.game = true
        assertEquals(listOf("raw e4 down"), press(KeyEvent.KEYCODE_META_RIGHT))
        assertEquals(listOf("raw e4 up"), lift(KeyEvent.KEYCODE_META_RIGHT))
        assertEquals(listOf("raw 1a down"), press(KeyEvent.KEYCODE_W, 'w'.code))
        assertEquals(emptyList<String>(), press(KeyEvent.KEYCODE_W, 'w'.code, repeat = true))
    }

    @Test
    fun `after a reset no key is released twice`() {
        press(KeyEvent.KEYCODE_SHIFT_LEFT)
        keys.reset()
        assertEquals(listOf("release all"), out.take())
        assertEquals(emptyList<String>(), lift(KeyEvent.KEYCODE_SHIFT_LEFT))
    }

    @Test
    fun `the bar holds modifiers until the next key`() {
        soft.toggle(Modifier.CTRL)
        assertEquals(setOf(Modifier.CTRL), held)
        assertEquals(listOf("key ffe3 down"), out.take())
        soft.commit("C")
        assertEquals(listOf("key 63 down", "key 63 up", "key ffe3 up"), out.take())
        assertTrue(held.isEmpty())
        soft.toggle(Modifier.ALT)
        soft.toggle(Modifier.ALT)
        assertEquals(listOf("key ffe9 down", "key ffe9 up"), out.take())
    }

    @Test
    fun `the Fn keys send the same as those of a real keyboard`() {
        val codes = (1..12).associate { "F$it" to KeyEvent.KEYCODE_F1 + it - 1 } + mapOf(
            "Home" to KeyEvent.KEYCODE_MOVE_HOME,
            "End" to KeyEvent.KEYCODE_MOVE_END,
            "PgUp" to KeyEvent.KEYCODE_PAGE_UP,
            "PgDn" to KeyEvent.KEYCODE_PAGE_DOWN,
            "Ins" to KeyEvent.KEYCODE_INSERT,
            "PrtSc" to KeyEvent.KEYCODE_SYSRQ,
        )
        assertEquals(codes.mapValues { HOST_KEYS.getValue(it.value).keySym }, FN_KEYS.toMap())
    }

    @Test
    fun `the Fn keys go with the held modifiers and let go of them`() {
        val fn = FN_KEYS.toMap()
        soft.toggle(Modifier.ALT)
        soft.press(fn.getValue("F4"))
        assertEquals(listOf("key ffe9 down", "key ffc1 down", "key ffc1 up", "key ffe9 up"), out.take())
        assertTrue(held.isEmpty())
        soft.toggle(Modifier.CTRL)
        soft.toggle(Modifier.SHIFT)
        soft.press(fn.getValue("Home"))
        assertEquals(
            listOf("key ffe3 down", "key ffe1 down", "key ff50 down", "key ff50 up", "key ffe3 up", "key ffe1 up"),
            out.take(),
        )
    }

    @Test
    fun `Shift alone types one capital`() {
        soft.toggle(Modifier.SHIFT)
        soft.compose("a")
        soft.compose("ab")
        assertEquals(listOf("key ffe1 down", "text A", "key ffe1 up", "text b"), out.take())
        assertTrue(held.isEmpty())
    }

    @Test
    fun `text that the keyboard changes is corrected on the host`() {
        soft.compose("hel")
        soft.compose("help")
        assertEquals(listOf("text hel", "text p"), out.take())
        soft.commit("hero")
        assertEquals(List(2) { listOf("key ff08 down", "key ff08 up") }.flatten() + "text ro", out.take())
        soft.commit("a\nb")
        assertEquals(listOf("text a", "key ff0d down", "key ff0d up", "text b"), out.take())
        // These share their first half, and count as one character.
        soft.compose("😀")
        soft.compose("😁")
        assertEquals(listOf("text 😀", "key ff08 down", "key ff08 up", "text 😁"), out.take())
    }

    @Test
    fun `modifiers stay held while a key repeats`() {
        soft.toggle(Modifier.SHIFT)
        soft.repeat(0xFF53)
        soft.repeat(0xFF53)
        val step = listOf("key ff53 down", "key ff53 up")
        assertEquals(listOf("key ffe1 down") + step + step, out.take())
        soft.endRepeat()
        assertEquals(listOf("key ffe1 up"), out.take())
        assertEquals(emptySet<Modifier>(), held)
    }
}
