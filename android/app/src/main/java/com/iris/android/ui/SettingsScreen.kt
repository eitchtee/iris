package com.iris.android.ui

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.iris.android.BuildConfig
import com.iris.android.IrisViewModel
import com.iris.android.R
import com.iris.android.data.HostSessionPrefs
import com.iris.android.data.TouchMode
import com.iris.android.data.UpdateState
import com.iris.android.data.Updater
import com.iris.android.session.touchModeFor

@Composable
fun SettingsScreen(model: IrisViewModel) {
    val settings by model.settings.collectAsStateWithLifecycle()
    val copy = rememberCopy()
    Column(
        Modifier.verticalScroll(rememberScrollState()).padding(16.dp).widthIn(max = 560.dp),
        verticalArrangement = Arrangement.spacedBy(24.dp),
    ) {
        Section("Touch") {
            val mode = touchModeFor(HostSessionPrefs(), settings.touchMode, isTablet())
            Segments(TouchMode.entries, mode, TouchMode::label, onSelect = model::setTouchMode)
        }
        Section("Device ID") {
            Row(
                Modifier.fillMaxWidth().clickable(onClickLabel = "Copy") { copy(model.deviceId) }.heightIn(min = 48.dp),
                Arrangement.spacedBy(12.dp),
                Alignment.CenterVertically,
            ) {
                Text(model.deviceId, Modifier.weight(1f), fontFamily = FontFamily.Monospace)
                Icon(painterResource(R.drawable.ic_copy), null, Modifier.size(20.dp), tint = Palette.Muted)
            }
        }
        Section("Updates") {
            val update by model.updater.state.collectAsStateWithLifecycle()
            Update(model.updater, update)
            HorizontalDivider()
            Option("Check for updates automatically", settings.checkForUpdates, onChange = model::setCheckForUpdates)
        }
    }
}

@Composable
private fun Update(updater: Updater, state: UpdateState) {
    val status = when (state) {
        UpdateState.Unknown -> null
        UpdateState.Checking -> "Checking…"
        UpdateState.UpToDate -> "Iris is up to date"
        is UpdateState.Failed -> state.reason
        is UpdateState.Available -> state.problem
        is UpdateState.Downloading -> "Downloading v${state.release.version}: ${state.percent}%"
        is UpdateState.Ready -> null
    }
    val busy = state is UpdateState.Checking || state is UpdateState.Downloading
    Row(Modifier.fillMaxWidth(), Arrangement.spacedBy(12.dp), Alignment.CenterVertically) {
        Column(Modifier.weight(1f)) {
            Text("Iris v${BuildConfig.VERSION_NAME}")
            status?.let { Text(it, color = Palette.Muted, style = MaterialTheme.typography.bodySmall) }
        }
        OutlinedButton({ updater.check() }, enabled = !busy) { Text("Check for updates") }
    }
    when (state) {
        is UpdateState.Available -> Button(updater::download) { Text("Download & Install v${state.release.version}") }
        is UpdateState.Downloading -> LinearProgressIndicator({ state.percent / 100f }, Modifier.fillMaxWidth())
        is UpdateState.Ready -> Button(updater::install) { Text("Install v${state.release.version}") }
        else -> {}
    }
}

@Composable
private fun Section(title: String, content: @Composable ColumnScope.() -> Unit) =
    Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
        Text(title, style = MaterialTheme.typography.titleMedium)
        Surface(
            Modifier.fillMaxWidth(),
            shape = RoundedCornerShape(18.dp),
            color = Palette.Surface,
            contentColor = Palette.Text,
            border = BorderStroke(1.dp, Palette.Border),
        ) {
            Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(10.dp), content = content)
        }
    }

/** Whatever way the device is held. */
@Composable
fun isTablet() = LocalConfiguration.current.smallestScreenWidthDp >= 600
