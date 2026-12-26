package com.iris.android.data

import com.iris.android.core.json
import java.io.IOException
import kotlinx.serialization.SerialName
import kotlinx.serialization.Serializable

data class RemoteEntry(val name: String, val path: String, val isDir: Boolean, val size: Long)

/** A folder of the host. An empty [currentPath] stands for the list of drives. */
data class RemoteFolder(val currentPath: String, val parentPath: String?, val entries: List<RemoteEntry>)

/** Either has an [error], or looks as in `docs/PROTOCOL.md`. */
@Serializable
private class FileAnswer(
    val error: String? = null,
    @SerialName("current_path") val currentPath: String? = null,
    @SerialName("parent_path") val parentPath: String? = null,
    val entries: List<Entry> = emptyList(),
) {
    @Serializable
    class Entry(val name: String, val path: String? = null, @SerialName("is_dir") val isDir: Boolean, val size: Long)
}

private fun parse(answer: String): FileAnswer {
    val parsed = json.decodeFromString<FileAnswer>(answer)
    parsed.error?.let { throw IOException(it) }
    return parsed
}

/** Reads what the core returns for the folder [asked]. */
fun parseFolder(answer: String, asked: String): RemoteFolder {
    val parsed = parse(answer)
    val (current, parent) = when {
        parsed.currentPath != null -> parsed.currentPath to parsed.parentPath
        // Hosts up to version 0.1.1 share a single folder and do not tell where in it this is.
        asked.isEmpty() || asked == "." -> "." to null
        else -> asked to asked.substringBeforeLast('/', ".")
    }
    val entries = parsed.entries.map {
        RemoteEntry(it.name, it.path ?: joinRemote(current, it.name), it.isDir, it.size)
    }
    return RemoteFolder(current, parent, entries)
}

/** Throws what the core says about a transfer that failed. */
fun checkTransfer(answer: String) {
    if (answer != "ok") parse(answer)
}

fun joinRemote(folder: String, name: String): String {
    if (folder.isEmpty()) throw IOException("Open a drive or folder on the host first")
    val windows = folder.startsWith("""\\""") || folder.startsWith(""":\""", 1)
    // Would name something else there.
    if ('/' in name || windows && name.any { it in """\:""" }) {
        throw IOException("The host does not allow this file name")
    }
    val separator = if (windows) "\\" else "/"
    return folder.removeSuffix(separator) + separator + name
}
