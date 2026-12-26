package com.iris.android.ui

import androidx.annotation.DrawableRes
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.gestures.detectDragGestures
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.displayCutoutPadding
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.FilledTonalIconToggleButton
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.IconButtonDefaults
import androidx.compose.material3.IconToggleButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.IntSize
import androidx.compose.ui.unit.dp
import com.iris.android.R
import com.iris.android.core.Capabilities
import com.iris.android.core.DesktopState
import com.iris.android.data.TouchMode
import com.iris.android.input.SoftKeyboard
import com.iris.android.session.SessionController
import com.iris.android.session.SessionState
import kotlin.math.roundToInt

/** Floats over the remote screen. It can be dragged, and settles at the top or the bottom. */
@Composable
fun SessionToolbar(
    state: SessionState,
    touchMode: TouchMode,
    keyboard: Boolean,
    onDisplay: (String) -> Unit,
    onKeyboard: () -> Unit,
    onTouchMode: (TouchMode) -> Unit,
    onFiles: () -> Unit,
    onOptions: () -> Unit,
    onDisconnect: () -> Unit,
) = BoxWithConstraints(Modifier.fillMaxSize().displayCutoutPadding().padding(8.dp)) {
    var collapsed by rememberSaveable { mutableStateOf(false) }
    // From 0 to 1, so that it stays in reach when the screen turns.
    var x by rememberSaveable { mutableFloatStateOf(0.5f) }
    var y by rememberSaveable { mutableFloatStateOf(0f) }
    var size by remember { mutableStateOf(IntSize.Zero) }
    val roomX = (constraints.maxWidth - size.width).coerceAtLeast(1)
    val roomY = (constraints.maxHeight - size.height).coerceAtLeast(1)

    Surface(
        Modifier
            .offset { IntOffset((x * roomX).roundToInt(), (y * roomY).roundToInt()) }
            .onSizeChanged { size = it }
            .pointerInput(roomX, roomY) {
                detectDragGestures(onDragEnd = { y = y.roundToInt().toFloat() }) { change, drag ->
                    change.consume()
                    x = (x + drag.x / roomX).coerceIn(0f, 1f)
                    y = (y + drag.y / roomY).coerceIn(0f, 1f)
                }
            },
        shape = CircleShape,
        color = Palette.Glass,
        border = BorderStroke(1.dp, Color.White.copy(alpha = 0.1f)),
    ) {
        if (collapsed) {
            TextButton({ collapsed = false }, Modifier.semantics { contentDescription = "Show the toolbar" }) {
                Text(state.hostName, color = Palette.Text)
            }
            return@Surface
        }
        Row(Modifier.padding(horizontal = 6.dp), verticalAlignment = Alignment.CenterVertically) {
            Row(Modifier.weight(1f, fill = false).horizontalScroll(rememberScrollState()), verticalAlignment = Alignment.CenterVertically) {
                if (state.displays.size > 1) {
                    state.displays.forEachIndexed { index, display ->
                        IconToggleButton(
                            checked = display.id == state.streamed?.id,
                            onCheckedChange = { onDisplay(display.id) },
                            modifier = Modifier.semantics { contentDescription = display.name },
                            colors = toggleColors(),
                        ) { Text("${index + 1}") }
                    }
                }
                Toggle(R.drawable.ic_keyboard, "Keyboard", keyboard, onKeyboard)
                val direct = touchMode == TouchMode.DIRECT
                IconButton({ onTouchMode(if (direct) TouchMode.TRACKPAD else TouchMode.DIRECT) }) {
                    if (direct) {
                        Icon(painterResource(R.drawable.ic_touch), "Direct Touch. Change to Trackpad")
                    } else {
                        Icon(painterResource(R.drawable.ic_trackpad), "Trackpad. Change to Direct Touch")
                    }
                }
                Locked(state.desktop)
            }
            if (state.has(Capabilities.FILE_TRANSFER)) {
                IconButton(onFiles) { Icon(painterResource(R.drawable.ic_folder), "Files") }
            }
            IconButton(onOptions) { Icon(painterResource(R.drawable.ic_sliders), "Options") }
            IconButton({ collapsed = true }) { Icon(painterResource(R.drawable.ic_collapse), "Collapse the toolbar") }
            IconButton(onDisconnect) {
                Icon(painterResource(R.drawable.ic_power), "Disconnect", tint = Palette.Danger)
            }
        }
    }
}

@Composable
private fun toggleColors() = IconButtonDefaults.iconToggleButtonColors(
    contentColor = Palette.Text,
    checkedContainerColor = MaterialTheme.colorScheme.primaryContainer,
    checkedContentColor = MaterialTheme.colorScheme.onPrimaryContainer,
)

@Composable
private fun Toggle(@DrawableRes icon: Int, label: String, on: Boolean, onClick: () -> Unit) =
    IconToggleButton(on, { onClick() }, colors = toggleColors()) { Icon(painterResource(icon), label) }

@Composable
private fun Locked(desktop: DesktopState) {
    val text = when (desktop) {
        DesktopState.LOCK_SCREEN -> "Locked"
        DesktopState.SECURE_UAC -> "UAC prompt"
        else -> return
    }
    Text(
        text,
        Modifier.padding(horizontal = 10.dp),
        color = Palette.Muted,
        style = MaterialTheme.typography.labelMedium,
        maxLines = 1,
    )
}

/** Everything that is known of the stream. `null` before the host has told. */
fun streamDetails(state: SessionState): String? {
    val stats = state.stats ?: return null
    return listOfNotNull(
        "${stats.fps.roundToInt()} fps",
        "%.1f Mbps".format(stats.bitrateKbps / 1000f),
        stats.codec.label,
        state.transport.label,
        if (state.videoWidth > 0) "${state.videoWidth}×${state.videoHeight}" else null,
        if (stats.encodeMs > 0) "Enc %.1f ms".format(stats.encodeMs) else null,
        stats.rttMs?.let { "RTT ${it.roundToInt()} ms" },
    ).joinToString(" · ")
}

/** The keys that on-screen keyboards lack. */
@Composable
fun ModifierBar(session: SessionController, held: Set<SoftKeyboard.Modifier>, modifier: Modifier) = Surface(
    modifier.padding(6.dp).widthIn(max = 640.dp),
    shape = RoundedCornerShape(14.dp),
    color = Palette.Glass,
) {
    val keyboard = session.softKeyboard
    val meta = if (session.isMac) "Cmd" else "Win"
    Row(Modifier.horizontalScroll(rememberScrollState()), Arrangement.spacedBy(2.dp)) {
        for ((label, key) in listOf(
            "Ctrl" to SoftKeyboard.Modifier.CTRL,
            "Alt" to SoftKeyboard.Modifier.ALT,
            meta to SoftKeyboard.Modifier.META,
        )) {
            FilledTonalIconToggleButton(
                checked = key in held,
                onCheckedChange = { keyboard.toggle(key) },
                shape = RoundedCornerShape(10.dp),
                colors = toggleColors(),
            ) { Text(label, style = MaterialTheme.typography.labelLarge) }
        }
        for ((label, keySym) in KEYS) {
            TextButton(
                onClick = { keyboard.press(keySym) },
                modifier = Modifier.width(42.dp),
                contentPadding = PaddingValues(0.dp),
            ) { Text(label, color = Palette.Text) }
        }
    }
}

private val KEYS = listOf(
    "Esc" to 0xFF1B, "Tab" to 0xFF09, "←" to 0xFF51, "↓" to 0xFF54, "↑" to 0xFF52, "→" to 0xFF53,
)
