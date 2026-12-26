package com.iris.android.session

import android.content.ActivityNotFoundException
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.provider.DocumentsContract
import android.provider.OpenableColumns
import android.widget.Toast
import com.iris.android.core.IrisCore
import com.iris.android.data.RemoteEntry
import com.iris.android.data.RemoteFolder
import com.iris.android.data.checkTransfer
import com.iris.android.data.joinRemote
import com.iris.android.data.parseFolder
import java.io.File
import java.io.IOException
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

data class FilesState(
    val folder: RemoteFolder? = null,
    val loading: Boolean = false,
    val problem: String? = null,
    /** What is on its way. */
    val transfer: String? = null,
    /** The last download. */
    val saved: Saved? = null,
) {
    data class Saved(val name: String, val uri: Uri)
}

/**
 * The files of the host that the session is with. [scope] has to outlast the screen, so that transfers
 * go on without it. They end with the session.
 *
 * shortcut: one transfer at a time and without a percentage, add a queue if users move many files.
 */
class FileBrowser(private val context: Context, private val scope: CoroutineScope) {
    private val mutableState = MutableStateFlow(FilesState())
    val state: StateFlow<FilesState> = mutableState
    private var listing: Job? = null

    /** The core works with paths, and the documents of other apps have none. */
    private val temporary = File(context.cacheDir, "transfers")

    init {
        // Of an app that was killed.
        temporary.deleteRecursively()
    }

    fun refresh() = open(state.value.folder?.currentPath.orEmpty())

    fun open(path: String) {
        listing?.cancel()
        mutableState.update { it.copy(loading = true, problem = null) }
        listing = scope.launch {
            try {
                val folder = withContext(Dispatchers.IO) { parseFolder(IrisCore.listFiles(path), path) }
                mutableState.update { it.copy(folder = folder, loading = false) }
            } catch (error: CancellationException) {
                throw error
            } catch (error: Exception) {
                mutableState.update { it.copy(loading = false, problem = error.message) }
            }
        }
    }

    fun download(entry: RemoteEntry, to: Uri) = transfer("Downloading ${entry.name}") {
        withContext(Dispatchers.IO) { save(entry.path, to) }
        mutableState.update { it.copy(saved = FilesState.Saved(entry.name, to)) }
        toast("Saved ${entry.name}")
    }

    fun upload(from: Uri) {
        val folder = state.value.folder?.currentPath ?: return
        transfer("Uploading") {
            val name = withContext(Dispatchers.IO) { send(from, folder) }
            toast("Uploaded $name")
            if (state.value.folder?.currentPath == folder) refresh()
        }
    }

    private fun transfer(label: String, run: suspend () -> Unit) {
        if (state.value.transfer != null) return
        mutableState.update { it.copy(transfer = label, saved = null, problem = null) }
        scope.launch {
            try {
                run()
            } catch (error: CancellationException) {
                throw error
            } catch (error: Exception) {
                mutableState.update { it.copy(problem = error.message) }
                toast(error.message ?: "The transfer failed")
            } finally {
                mutableState.update { it.copy(transfer = null) }
            }
        }
    }

    private fun <T> withTemporary(use: (File) -> T): T {
        temporary.mkdirs()
        val file = File.createTempFile("file", null, temporary)
        try {
            return use(file)
        } finally {
            file.delete()
        }
    }

    private fun save(path: String, to: Uri) = withTemporary { file ->
        val resolver = context.contentResolver
        var written = false
        try {
            checkTransfer(IrisCore.downloadFile(path, file.path))
            val output = resolver.openOutputStream(to, "wt") ?: throw IOException("The file cannot be written")
            written = true
            output.use { file.inputStream().use { input -> input.copyTo(it) } }
        } catch (error: Exception) {
            // The user may have picked an existing file, which is worth keeping until it is written to.
            runCatching {
                val empty = resolver.openFileDescriptor(to, "r")?.use { it.statSize == 0L } == true
                if (written || empty) DocumentsContract.deleteDocument(resolver, to)
            }
            throw error
        }
    }

    /** Returns the name of the file. */
    private fun send(from: Uri, folder: String): String = withTemporary { file ->
        val resolver = context.contentResolver
        val name = resolver.query(from, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)
            ?.use { if (it.moveToFirst()) it.getString(0) else null }
            ?: throw IOException("The file has no name")
        val to = joinRemote(folder, name)
        val input = resolver.openInputStream(from) ?: throw IOException("The file cannot be read")
        input.use { file.outputStream().use { output -> it.copyTo(output) } }
        checkTransfer(IrisCore.uploadFile(file.path, to))
        name
    }

    fun view(saved: FilesState.Saved) {
        val intent = Intent(Intent.ACTION_VIEW)
            .setDataAndType(saved.uri, context.contentResolver.getType(saved.uri))
            .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_ACTIVITY_NEW_TASK)
        try {
            context.startActivity(intent)
        } catch (_: ActivityNotFoundException) {
            toast("No app can open ${saved.name}")
        }
    }

    private fun toast(text: String) = Toast.makeText(context, text, Toast.LENGTH_LONG).show()
}
