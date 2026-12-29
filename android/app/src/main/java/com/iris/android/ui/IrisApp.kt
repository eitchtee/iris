package com.iris.android.ui

import androidx.annotation.DrawableRes
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.calculateEndPadding
import androidx.compose.foundation.layout.calculateStartPadding
import androidx.compose.foundation.layout.consumeWindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.material3.Icon
import androidx.compose.material3.NavigationBar
import androidx.compose.material3.NavigationBarItem
import androidx.compose.material3.NavigationRail
import androidx.compose.material3.NavigationRailItem
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalLayoutDirection
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.iris.android.IrisViewModel
import com.iris.android.R

private enum class Screen(val label: String, @param:DrawableRes val icon: Int) {
    DEVICES("Devices", R.drawable.ic_monitor),
    SETTINGS("Settings", R.drawable.ic_settings),
}

@Composable
fun IrisApp(model: IrisViewModel, compact: Boolean) = IrisTheme {
    val session by model.session.collectAsStateWithLifecycle()
    val monitor by model.monitor.collectAsStateWithLifecycle()
    val remote by model.remote.collectAsStateWithLifecycle()
    val current = session
    val watched = monitor
    val controlled = remote
    when {
        current != null -> SessionScreen(model, current)
        watched != null -> CameraMonitorScreen(model, watched)
        controlled != null -> RemoteControlScreen(model, controlled)
        else -> Home(model, compact)
    }
}

@Composable
private fun Home(model: IrisViewModel, compact: Boolean) {
    var screen by rememberSaveable { mutableStateOf(Screen.DEVICES) }
    Scaffold(
        bottomBar = {
            if (compact) {
                NavigationBar(containerColor = Palette.Surface) {
                    Screen.entries.forEach {
                        NavigationBarItem(
                            selected = screen == it,
                            onClick = { screen = it },
                            icon = { Icon(painterResource(it.icon), null) },
                            label = { Text(it.label) },
                        )
                    }
                }
            }
        },
    ) { insets ->
        Row(Modifier.fillMaxSize()) {
            if (!compact) {
                NavigationRail(containerColor = Palette.Surface) {
                    Screen.entries.forEach {
                        NavigationRailItem(
                            selected = screen == it,
                            onClick = { screen = it },
                            icon = { Icon(painterResource(it.icon), null) },
                            label = { Text(it.label) },
                        )
                    }
                }
            }
            // The rail keeps clear of its side of the screen by itself.
            val direction = LocalLayoutDirection.current
            val content = PaddingValues(
                start = if (compact) insets.calculateStartPadding(direction) else 0.dp,
                top = insets.calculateTopPadding(),
                end = insets.calculateEndPadding(direction),
                bottom = insets.calculateBottomPadding(),
            )
            Box(Modifier.padding(content).consumeWindowInsets(insets)) {
                when (screen) {
                    Screen.DEVICES -> DevicesScreen(model, onUpdate = { screen = Screen.SETTINGS })
                    Screen.SETTINGS -> SettingsScreen(model)
                }
            }
        }
    }
}
