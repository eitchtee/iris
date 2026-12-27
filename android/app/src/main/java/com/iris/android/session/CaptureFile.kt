package com.iris.android.session

import android.content.ContentValues
import android.content.Context
import android.graphics.Bitmap
import android.media.MediaScannerConnection
import android.net.Uri
import android.os.Build
import android.os.Environment
import android.os.ParcelFileDescriptor
import android.provider.MediaStore
import androidx.annotation.RequiresApi
import java.io.File
import java.io.IOException
import java.time.LocalDateTime
import java.time.format.DateTimeFormatter
import java.util.Locale

/** What a screenshot or recording from [time] is called. */
fun captureName(time: LocalDateTime, extension: String): String =
    "Iris-${DateTimeFormatter.ofPattern("yyyyMMdd-HHmmss", Locale.ROOT).format(time)}.$extension"

enum class CaptureKind(val extension: String, val mime: String, val folder: String) {
    SCREENSHOT("png", "image/png", Environment.DIRECTORY_PICTURES),
    RECORDING("mp4", "video/mp4", Environment.DIRECTORY_MOVIES),
}

/** A new file in the user's gallery, which shows it only once it is [published][publish]. */
sealed interface CaptureFile {
    val name: String
    val descriptor: ParcelFileDescriptor

    fun publish()

    fun discard()

    companion object {
        /** Before Android 10 this needs the permission to write to the storage. */
        fun create(context: Context, kind: CaptureKind): CaptureFile {
            val name = captureName(LocalDateTime.now(), kind.extension)
            return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                Stored(context, kind, name)
            } else {
                Plain(context, kind, name)
            }
        }
    }
}

@RequiresApi(Build.VERSION_CODES.Q)
private class Stored(context: Context, kind: CaptureKind, override val name: String) : CaptureFile {
    private val resolver = context.contentResolver
    private val uri: Uri
    override val descriptor: ParcelFileDescriptor

    init {
        val volume = MediaStore.VOLUME_EXTERNAL_PRIMARY
        val collection = when (kind) {
            CaptureKind.SCREENSHOT -> MediaStore.Images.Media.getContentUri(volume)
            CaptureKind.RECORDING -> MediaStore.Video.Media.getContentUri(volume)
        }
        val values = ContentValues().apply {
            put(MediaStore.MediaColumns.DISPLAY_NAME, name)
            put(MediaStore.MediaColumns.MIME_TYPE, kind.mime)
            put(MediaStore.MediaColumns.RELATIVE_PATH, "${kind.folder}/Iris")
            put(MediaStore.MediaColumns.IS_PENDING, 1)
        }
        uri = resolver.insert(collection, values) ?: throw IOException("The gallery takes no files")
        descriptor = resolver.openFileDescriptor(uri, "rw") ?: throw IOException("The file cannot be written")
    }

    override fun publish() {
        descriptor.close()
        resolver.update(uri, ContentValues().apply { put(MediaStore.MediaColumns.IS_PENDING, 0) }, null, null)
    }

    override fun discard() {
        descriptor.close()
        resolver.delete(uri, null, null)
    }
}

private class Plain(private val context: Context, private val kind: CaptureKind, override val name: String) : CaptureFile {
    @Suppress("DEPRECATION")
    private val file = File(Environment.getExternalStoragePublicDirectory(kind.folder), "Iris/$name")
    override val descriptor: ParcelFileDescriptor

    init {
        file.parentFile?.mkdirs()
        if (!file.createNewFile()) throw IOException("$name exists already")
        descriptor = ParcelFileDescriptor.open(file, ParcelFileDescriptor.MODE_READ_WRITE)
    }

    override fun publish() {
        descriptor.close()
        MediaScannerConnection.scanFile(context, arrayOf(file.path), arrayOf(kind.mime), null)
    }

    override fun discard() {
        descriptor.close()
        file.delete()
    }
}

/** Returns the name of the file. */
fun saveScreenshot(context: Context, bitmap: Bitmap): String {
    val file = CaptureFile.create(context, CaptureKind.SCREENSHOT)
    try {
        val written = ParcelFileDescriptor.AutoCloseOutputStream(file.descriptor.dup()).use {
            bitmap.compress(Bitmap.CompressFormat.PNG, 100, it)
        }
        if (!written) throw IOException("The picture cannot be written")
        file.publish()
    } catch (error: Exception) {
        file.discard()
        throw error
    }
    return file.name
}
