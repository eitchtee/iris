package com.iris.android.session

import android.content.ClipData
import android.content.ClipDescription
import android.content.ClipboardManager
import android.content.Context

/**
 * Shares text with the host. Android lets only the app in front read the clipboard, so what was copied
 * elsewhere follows when the user comes back.
 *
 * shortcut: pictures are left out, add them with a content provider when somebody misses them.
 */
class ClipboardSync(context: Context, private val send: (String) -> Unit) {
    private val manager = context.getSystemService(ClipboardManager::class.java)
    private val listener = ClipboardManager.OnPrimaryClipChangedListener(::check)

    /** The host gets only what is copied from here on. */
    private var seen = System.currentTimeMillis()

    var enabled = false

    fun start() = manager.addPrimaryClipChangedListener(listener)

    fun stop() = manager.removePrimaryClipChangedListener(listener)

    /** Call it when the app gets the focus. */
    fun check() {
        val description = manager.primaryClipDescription ?: return
        if (description.timestamp <= seen) return
        seen = description.timestamp
        if (!enabled || isSensitive(description)) return
        val text = manager.primaryClip?.takeIf { it.itemCount > 0 }?.getItemAt(0)?.text ?: return
        // The core drops what has just come from the host.
        send(text.toString())
    }

    fun receive(text: String) {
        if (enabled) manager.setPrimaryClip(ClipData.newPlainText(null, text))
    }

    /** Password managers mark what they copy. */
    private fun isSensitive(description: ClipDescription) =
        description.extras?.getBoolean("android.content.extra.IS_SENSITIVE") ?: false
}
