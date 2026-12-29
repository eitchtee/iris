package com.iris.android.ui

import android.Manifest
import android.content.pm.PackageManager
import android.os.Build
import android.view.MotionEvent
import android.widget.Toast
import androidx.activity.compose.BackHandler
import androidx.activity.compose.LocalActivity
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.displayCutoutPadding
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.ime
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.ExperimentalComposeUiApi
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.input.pointer.PointerEventPass
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.input.pointer.pointerInteropFilter
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.viewModelScope
import com.iris.android.IrisViewModel
import com.iris.android.MainActivity
import com.iris.android.R
import com.iris.android.core.Capabilities
import com.iris.android.session.FileBrowser
import com.iris.android.session.Phase
import com.iris.android.session.RemoteView
import com.iris.android.session.SessionController
import com.iris.android.session.saveScreenshot
import com.iris.android.session.toggleKeyboard
import com.iris.android.session.touchModeFor
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

@Composable
fun SessionScreen(model: IrisViewModel, session: SessionController) {
    val state by session.state.collectAsStateWithLifecycle()
    val settings by model.settings.collectAsStateWithLifecycle()
    val touchMode = touchModeFor(state.prefs, settings.touchMode, isTablet())
    val activity = LocalActivity.current as MainActivity
    var view by remember(session) { mutableStateOf<RemoteView?>(null) }
    val files = remember(session) { FileBrowser(activity.applicationContext, model.viewModelScope) }
    var browsing by remember { mutableStateOf(false) }
    var options by remember { mutableStateOf(false) }
    // Opens where the user left it.
    var tab by rememberSaveable { mutableStateOf(OptionsTab.VIEW) }
    var leaving by remember { mutableStateOf(false) }
    val keyboard = WindowInsets.ime.getBottom(LocalDensity.current) > 0
    // The keyboard leaves no room for it, and in view-only mode it would only be in the way.
    val gamepad = state.prefs.virtualGamepad && state.has(Capabilities.GAMEPAD) && !state.viewOnly && !keyboard

    val toast = { text: String -> Toast.makeText(activity.applicationContext, text, Toast.LENGTH_LONG).show() }
    val screenshot: () -> Unit = {
        view?.screenshot { picture ->
            model.viewModelScope.launch {
                val saved = runCatching {
                    checkNotNull(picture) { "There is no picture" }
                    withContext(Dispatchers.IO) { saveScreenshot(activity.applicationContext, picture) }
                }
                toast(saved.fold({ "Saved screenshot: $it" }, { "Could not save the screenshot: ${it.message}" }))
            }
        }
    }
    val withStorage = rememberStorage { toast("Iris may not save files on this device") }

    FullScreen(activity)
    BackHandler {
        if (state.phase == Phase.Live) leaving = true else model.endSession()
    }

    // Without the keyboard, or the host's display would change whenever it opens.
    val measured = Modifier.fillMaxSize().onSizeChanged { session.resize(it.width, it.height) }
    Box(measured.background(Color.Black).imePadding()) {
        AndroidView(
            factory = { RemoteView(it, session).also { created -> view = created } },
            modifier = if (gamepad) Modifier.fillMaxSize().besideGamepad { view } else Modifier.fillMaxSize(),
            update = { it.update(state, touchMode) },
        )
        if (state.phase == Phase.Live) {
            if (gamepad) {
                VirtualGamepadOverlay(session.gamepads, state.prefs.virtualGamepadOpacity, state.prefs.virtualGamepadScale)
            }
            SessionToolbar(
                state = state,
                touchMode = touchMode,
                keyboard = keyboard,
                onDisplay = session::selectDisplay,
                onKeyboard = { view?.toggleKeyboard(!keyboard) },
                onTouchMode = { mode -> session.change { it.copy(touchMode = mode) } },
                onGamepad = { session.change { it.copy(virtualGamepad = !it.virtualGamepad) } },
                onFiles = { browsing = true },
                onOptions = { options = true },
                onStopRecording = session::toggleRecording,
                onDisconnect = model::endSession,
            )
            // Above the gamepad, there is room below the toolbar.
            val place = if (gamepad) Modifier.align(Alignment.TopCenter).padding(top = 64.dp) else Modifier.align(Alignment.BottomCenter)
            Column(place.fillMaxWidth()) {
                if (state.prefs.showStats) streamDetails(state)?.let { StatsHud(it) }
                state.problem?.let { Notice(it, Modifier.align(Alignment.CenterHorizontally)) }
                if (keyboard) {
                    val centered = Modifier.align(Alignment.CenterHorizontally)
                    ModifierBar(session.softKeyboard, session.isMac, state.softModifiers, centered)
                }
            }
        } else {
            Status(model, state.phase, state.hostName)
        }
    }

    DisposableEffect(view) {
        activity.remoteView = view
        onDispose { activity.remoteView = null }
    }
    if (browsing) FilesSheet(files, onDismiss = { browsing = false })
    if (options) {
        SessionOptions(
            session,
            state,
            touchMode,
            tab,
            onTab = { tab = it },
            onScreenshot = { withStorage(screenshot) },
            onRecord = { withStorage(session::toggleRecording) },
            onDismiss = { options = false },
        )
    }
    if (leaving) {
        AlertDialog(
            onDismissRequest = { leaving = false },
            title = { Text("Disconnect from ${state.hostName}?") },
            confirmButton = { TextButton(model::endSession) { Text("Disconnect") } },
            dismissButton = { TextButton({ leaving = false }) { Text("Stay") } },
        )
    }
}

/** Runs what it is given once the app may save files, which only versions before Android 10 ask the user about. */
@Composable
private fun rememberStorage(onDenied: () -> Unit): (() -> Unit) -> Unit {
    val activity = LocalActivity.current as MainActivity
    var waiting by remember { mutableStateOf<(() -> Unit)?>(null) }
    val permission = Manifest.permission.WRITE_EXTERNAL_STORAGE
    val ask = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) { granted ->
        if (granted) waiting?.invoke() else onDenied()
        waiting = null
    }
    return { save ->
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q ||
            activity.checkSelfPermission(permission) == PackageManager.PERMISSION_GRANTED
        ) {
            save()
        } else {
            waiting = save
            ask.launch(permission)
        }
    }
}

/**
 * Gives the view only its own fingers. Compose hands Android views all that are on the screen, and none
 * if the first one is somewhere else.
 */
@OptIn(ExperimentalComposeUiApi::class)
@Composable
private fun Modifier.besideGamepad(view: () -> RemoteView?): Modifier {
    val fingers = remember { mutableListOf<Offset>() }
    return pointerInput(Unit) {
        awaitPointerEventScope {
            while (true) {
                // Before the filter, which gets the same event next.
                val changes = awaitPointerEvent(PointerEventPass.Initial).changes
                fingers.clear()
                changes.mapTo(fingers) { it.position }
            }
        }
    }.pointerInteropFilter { event ->
        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN, MotionEvent.ACTION_POINTER_DOWN, MotionEvent.ACTION_MOVE,
            MotionEvent.ACTION_POINTER_UP, MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL,
            -> {
                view()?.onTouchBeside(fingers, event)
                true
            }
            // The wheel and the mouse in the air take the usual way.
            else -> false
        }
    }
}

/** Hides the bars of the system for as long as the session shows. */
@Composable
private fun FullScreen(activity: MainActivity) = DisposableEffect(activity) {
    val controller = WindowCompat.getInsetsController(activity.window, activity.window.decorView)
    controller.systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
    controller.hide(WindowInsetsCompat.Type.systemBars())
    onDispose { controller.show(WindowInsetsCompat.Type.systemBars()) }
}

/** Not a Surface, which would keep touches from the remote screen. */
@Composable
private fun StatsHud(text: String) = Text(
    text,
    Modifier
        .displayCutoutPadding()
        .padding(8.dp)
        .background(Palette.Glass.copy(alpha = 0.6f), RoundedCornerShape(12.dp))
        .padding(horizontal = 10.dp, vertical = 4.dp),
    style = MaterialTheme.typography.labelSmall,
)

@Composable
private fun Notice(text: String, modifier: Modifier) = Surface(
    modifier.padding(16.dp),
    shape = RoundedCornerShape(12.dp),
    color = Palette.Glass,
) { Text(text, Modifier.padding(horizontal = 14.dp, vertical = 10.dp)) }

/** What the user waits for, or why the session is over. */
@Composable
fun Status(model: IrisViewModel, phase: Phase, hostName: String) = Box(
    Modifier.fillMaxSize().background(Color.Black.copy(alpha = 0.7f)),
    contentAlignment = Alignment.Center,
) {
    Column(
        Modifier.padding(24.dp).widthIn(max = 420.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.spacedBy(16.dp),
    ) {
        val (title, detail) = when (phase) {
            Phase.Connecting, Phase.Live -> "Connecting to $hostName" to null
            Phase.AwaitingApproval ->
                "Waiting for approval on $hostName" to "Check that it shows this device ID:"
            Phase.Reconnecting -> "Reconnecting to $hostName" to null
            is Phase.Ended -> "Not connected to $hostName" to phase.reason
        }
        if (phase is Phase.Ended) {
            Icon(painterResource(R.drawable.ic_unplug), null, Modifier.size(44.dp), tint = Palette.Muted)
        } else {
            CircularProgressIndicator()
        }
        Text(title, style = MaterialTheme.typography.titleLarge, textAlign = TextAlign.Center)
        detail?.let { Text(it, color = Palette.Muted, textAlign = TextAlign.Center) }
        if (phase == Phase.AwaitingApproval) {
            Text(model.deviceId, fontFamily = FontFamily.Monospace, style = MaterialTheme.typography.headlineSmall)
        }
        OutlinedButton(model::endSession) { Text(if (phase is Phase.Ended) "Close" else "Cancel", color = Palette.Text) }
    }
}
