package com.iris.android.ui

import android.text.format.Formatter
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.iris.android.R
import com.iris.android.data.RemoteEntry
import com.iris.android.session.FileBrowser

/** Browses the host's files, and moves them in both directions. */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun FilesSheet(files: FileBrowser, onDismiss: () -> Unit) {
    val state by files.state.collectAsStateWithLifecycle()
    var wanted by remember { mutableStateOf<RemoteEntry?>(null) }
    // This type leaves the name as it is.
    val save = rememberLauncherForActivityResult(ActivityResultContracts.CreateDocument("application/octet-stream")) { uri ->
        val entry = wanted
        if (uri != null && entry != null) files.download(entry, uri)
    }
    val pick = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocument()) { uri ->
        if (uri != null) files.upload(uri)
    }
    LaunchedEffect(files) { files.refresh() }

    ModalBottomSheet(
        onDismissRequest = onDismiss,
        sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true),
        containerColor = Palette.Surface,
    ) {
        val folder = state.folder
        val idle = state.transfer == null
        Column(Modifier.fillMaxSize().padding(horizontal = 12.dp).navigationBarsPadding()) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                val parent = folder?.parentPath
                IconButton({ parent?.let(files::open) }, enabled = parent != null) {
                    Icon(painterResource(R.drawable.ic_up), "Up")
                }
                Text(
                    when (val path = folder?.currentPath) {
                        null -> "Files"
                        "" -> "Drives"
                        // Of hosts that share a single folder.
                        "." -> "Shared folder"
                        else -> path
                    },
                    Modifier.weight(1f).padding(horizontal = 4.dp),
                    style = MaterialTheme.typography.titleMedium,
                    maxLines = 1,
                    overflow = TextOverflow.StartEllipsis,
                )
                IconButton({ pick.launch(arrayOf("*/*")) }, enabled = idle && !folder?.currentPath.isNullOrEmpty()) {
                    Icon(painterResource(R.drawable.ic_upload), "Upload a file")
                }
            }
            // Always there, so that the list doesn't jump.
            Box(Modifier.fillMaxWidth().height(4.dp)) {
                if (state.loading || !idle) LinearProgressIndicator(Modifier.fillMaxWidth())
            }
            state.transfer?.let { Text(it, Modifier.padding(12.dp), color = Palette.Muted) }
            state.saved?.let { saved ->
                Message("Saved ${saved.name}", "Open") { files.view(saved) }
            }
            state.problem?.let { Message(it, "Reload", files::refresh) }
            if (folder != null && folder.entries.isEmpty() && state.problem == null) {
                Text("This folder is empty", Modifier.padding(12.dp), color = Palette.Muted)
            }
            LazyColumn {
                items(folder?.entries.orEmpty(), key = { it.path }) { entry ->
                    Entry(entry, enabled = entry.isDir || idle) {
                        if (entry.isDir) {
                            files.open(entry.path)
                        } else {
                            wanted = entry
                            save.launch(entry.name)
                        }
                    }
                }
            }
        }
    }
}

@Composable
private fun Message(text: String, action: String, onAction: () -> Unit) = Row(
    Modifier.fillMaxWidth().padding(start = 12.dp),
    verticalAlignment = Alignment.CenterVertically,
) {
    Text(text, Modifier.weight(1f))
    TextButton(onAction) { Text(action) }
}

@Composable
private fun Entry(entry: RemoteEntry, enabled: Boolean, onClick: () -> Unit) = Row(
    Modifier
        .fillMaxWidth()
        .clickable(enabled, onClickLabel = if (entry.isDir) "Open" else "Download", onClick = onClick)
        .padding(12.dp),
    horizontalArrangement = Arrangement.spacedBy(14.dp),
    verticalAlignment = Alignment.CenterVertically,
) {
    val icon = if (entry.isDir) R.drawable.ic_folder else R.drawable.ic_file
    Icon(painterResource(icon), null, tint = if (entry.isDir) Palette.Accent else Palette.Muted)
    Text(entry.name, Modifier.weight(1f), maxLines = 1, overflow = TextOverflow.MiddleEllipsis)
    if (!entry.isDir) {
        val size = Formatter.formatShortFileSize(LocalContext.current, entry.size)
        Text(size, color = Palette.Muted, style = MaterialTheme.typography.bodySmall)
        Icon(painterResource(R.drawable.ic_download), null, tint = Palette.Muted)
    }
}
