package com.iris.android.ui

import android.content.res.Configuration
import androidx.activity.compose.BackHandler
import androidx.activity.compose.LocalActivity
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.interaction.PressInteraction
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxScope
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.aspectRatio
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.ime
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawingPadding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.rotate
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.iris.android.IrisViewModel
import com.iris.android.MainActivity
import com.iris.android.R
import com.iris.android.input.MediaKey
import com.iris.android.input.SoftKeyboard
import com.iris.android.session.Phase
import com.iris.android.session.RemoteControl
import com.iris.android.session.TrackpadView
import com.iris.android.session.toggleKeyboard
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.collectLatest

/** As keyboards do. */
private const val REPEAT_AFTER_MS = 400L
private const val REPEAT_EVERY_MS = 60L

@Composable
fun RemoteControlScreen(model: IrisViewModel, remote: RemoteControl) {
    val state by remote.state.collectAsStateWithLifecycle()
    val activity = LocalActivity.current as MainActivity
    var pad by remember(remote) { mutableStateOf<TrackpadView?>(null) }
    val typing = WindowInsets.ime.getBottom(LocalDensity.current) > 0
    val wide = LocalConfiguration.current.orientation == Configuration.ORIENTATION_LANDSCAPE
    val keys = remote.softKeyboard
    KeepScreenOn()
    BackHandler(onBack = model::endSession)
    DisposableEffect(remote) {
        activity.remoteControl = remote
        onDispose { activity.remoteControl = null }
    }

    Box(Modifier.fillMaxSize().background(Palette.Background)) {
        if (state.phase != Phase.Live) {
            Status(model, state.phase, state.hostName)
            return@Box
        }
        Column(
            Modifier.fillMaxSize().safeDrawingPadding().imePadding().padding(horizontal = 12.dp),
            verticalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                Text(
                    state.hostName,
                    Modifier.weight(1f).padding(start = 4.dp),
                    style = MaterialTheme.typography.titleMedium,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
                IconButton({ pad?.toggleKeyboard(!typing) }) {
                    Icon(painterResource(R.drawable.ic_keyboard), if (typing) "Hide keyboard" else "Show keyboard")
                }
                IconButton(model::endSession) {
                    Icon(painterResource(R.drawable.ic_unplug), "Disconnect", tint = Palette.Danger)
                }
            }
            // The keyboard needs the room, and has a space bar and Enter of its own.
            Row(
                Modifier.weight(1f),
                horizontalArrangement = Arrangement.spacedBy(16.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                if (wide && !typing) DPad(keys, Modifier.widthIn(max = 208.dp))
                // Always in the same place, because another trackpad would lose the keyboard.
                Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    Trackpad(remote, Modifier.weight(1f)) { pad = it }
                    if (wide && !typing) SpaceBar(keys)
                }
                if (wide && !typing) {
                    VolumeKeys(keys)
                    TrackKeys(keys)
                }
            }
            if (!wide && !typing) {
                Row(
                    Modifier.weight(1f).align(Alignment.CenterHorizontally),
                    horizontalArrangement = Arrangement.spacedBy(20.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    VolumeKeys(keys)
                    DPad(keys, Modifier.weight(1f, fill = false).widthIn(max = 240.dp))
                    TrackKeys(keys)
                }
                SpaceBar(keys)
            }
            val centered = Modifier.align(Alignment.CenterHorizontally)
            ModifierBar(keys, remote.isMac, state.softModifiers, centered, arrows = typing)
        }
    }
}

@Composable
private fun Trackpad(remote: RemoteControl, modifier: Modifier, onCreated: (TrackpadView) -> Unit) = Surface(
    modifier.fillMaxWidth(),
    shape = RoundedCornerShape(24.dp),
    color = Palette.Surface,
    border = BorderStroke(1.dp, Palette.Border),
) {
    AndroidView(
        factory = { TrackpadView(it, remote).also(onCreated) },
        modifier = Modifier.fillMaxSize().semantics { contentDescription = "Trackpad" },
    )
    // Text takes no touches from what is under it.
    Box(Modifier.padding(16.dp), contentAlignment = Alignment.BottomCenter) {
        Text(
            "Two fingers scroll, or right-click with a tap. Tap, then hold and move to drag.",
            color = Palette.Muted,
            style = MaterialTheme.typography.bodySmall,
            textAlign = TextAlign.Center,
        )
    }
}

/** The arrows around Enter. */
@Composable
private fun DPad(keyboard: SoftKeyboard, modifier: Modifier) = Surface(
    modifier.aspectRatio(1f),
    shape = CircleShape,
    color = Palette.Card,
    contentColor = Palette.Text,
) {
    Box {
        Arrow(keyboard, 0xFF52, "Up", 0f, Alignment.TopCenter)
        Arrow(keyboard, 0xFF53, "Right", 90f, Alignment.CenterEnd)
        Arrow(keyboard, 0xFF54, "Down", 180f, Alignment.BottomCenter)
        Arrow(keyboard, 0xFF51, "Left", 270f, Alignment.CenterStart)
        Surface(
            onClick = { keyboard.press(0xFF0D) },
            modifier = Modifier.align(Alignment.Center).fillMaxSize(0.36f),
            shape = CircleShape,
            color = MaterialTheme.colorScheme.primaryContainer,
        ) { Centered { Text("Enter", style = MaterialTheme.typography.labelLarge, maxLines = 1) } }
    }
}

@Composable
private fun BoxScope.Arrow(keyboard: SoftKeyboard, keySym: Int, label: String, degrees: Float, side: Alignment) {
    val key = rememberRepeatingKey(keyboard, keySym)
    IconButton(key::click, Modifier.align(side).fillMaxSize(0.32f), interactionSource = key.touches) {
        Icon(painterResource(R.drawable.ic_collapse), label, Modifier.size(32.dp).rotate(degrees))
    }
}

/** A key that a tap presses once, and holding presses again and again. */
private class RepeatingKey(private val keyboard: SoftKeyboard, private val keySym: Int) {
    val touches = MutableInteractionSource()

    /** Lifting the finger is a click too, which would be one press too many. */
    private var repeated = false

    fun click() {
        if (!repeated) keyboard.press(keySym)
        repeated = false
    }

    suspend fun repeatWhileHeld() = touches.interactions.collectLatest { touch ->
        if (touch !is PressInteraction.Press) return@collectLatest
        repeated = false
        delay(REPEAT_AFTER_MS)
        repeated = true
        try {
            while (true) {
                keyboard.repeat(keySym)
                delay(REPEAT_EVERY_MS)
            }
        } finally {
            keyboard.endRepeat()
        }
    }
}

@Composable
private fun rememberRepeatingKey(keyboard: SoftKeyboard, keySym: Int): RepeatingKey {
    val key = remember(keyboard, keySym) { RepeatingKey(keyboard, keySym) }
    LaunchedEffect(key) { key.repeatWhileHeld() }
    return key
}

@Composable
private fun VolumeKeys(keyboard: SoftKeyboard) = Rocker(
    keyboard,
    Triple(MediaKey.VOLUME_UP, R.drawable.ic_volume, "Volume up"),
    Triple(MediaKey.MUTE, R.drawable.ic_volume_off, "Mute"),
    Triple(MediaKey.VOLUME_DOWN, R.drawable.ic_volume_down, "Volume down"),
)

@Composable
private fun TrackKeys(keyboard: SoftKeyboard) = Rocker(
    keyboard,
    Triple(MediaKey.NEXT, R.drawable.ic_next, "Next"),
    Triple(MediaKey.PLAY_PAUSE, R.drawable.ic_play_pause, "Play or pause"),
    Triple(MediaKey.PREVIOUS, R.drawable.ic_previous, "Previous"),
)

/** One tall button with several keys. */
@Composable
private fun Rocker(keyboard: SoftKeyboard, vararg keys: Triple<MediaKey, Int, String>) = Surface(
    Modifier.width(64.dp).heightIn(max = 208.dp),
    shape = CircleShape,
    color = Palette.Card,
    contentColor = Palette.Text,
) {
    Column {
        for ((key, icon, label) in keys) {
            val repeats = key == MediaKey.VOLUME_UP || key == MediaKey.VOLUME_DOWN
            val repeating = if (repeats) rememberRepeatingKey(keyboard, key.keySym) else null
            Surface(
                onClick = { repeating?.click() ?: keyboard.press(key.keySym) },
                interactionSource = repeating?.touches,
                modifier = Modifier.weight(1f).fillMaxWidth(),
                color = Color.Transparent,
                contentColor = Palette.Text,
            ) { Centered { Icon(painterResource(icon), label) } }
        }
    }
}

@Composable
private fun SpaceBar(keyboard: SoftKeyboard) = Surface(
    onClick = { keyboard.press(0x20) },
    modifier = Modifier.fillMaxWidth().height(48.dp),
    shape = CircleShape,
    color = Palette.Card,
    contentColor = Palette.Text,
) { Centered { Text("Space", style = MaterialTheme.typography.labelLarge) } }

@Composable
private fun Centered(content: @Composable () -> Unit) = Box(contentAlignment = Alignment.Center) { content() }
