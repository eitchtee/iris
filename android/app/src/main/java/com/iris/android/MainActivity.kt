package com.iris.android

import android.annotation.SuppressLint
import android.graphics.Color
import android.os.Bundle
import android.view.KeyEvent
import android.view.MotionEvent
import androidx.activity.ComponentActivity
import androidx.activity.SystemBarStyle
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.viewModels
import androidx.compose.material3.windowsizeclass.ExperimentalMaterial3WindowSizeClassApi
import androidx.compose.material3.windowsizeclass.WindowWidthSizeClass
import androidx.compose.material3.windowsizeclass.calculateWindowSizeClass
import com.iris.android.session.RemoteControl
import com.iris.android.session.RemoteView
import com.iris.android.ui.IrisApp

class MainActivity : ComponentActivity() {
    private val model: IrisViewModel by viewModels()

    /** Gets the keys while there is one, also when something beside it has the focus. */
    var remoteView: RemoteView? = null

    /** Gets the volume buttons while the remote shows. */
    var remoteControl: RemoteControl? = null

    @OptIn(ExperimentalMaterial3WindowSizeClassApi::class)
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val clear = SystemBarStyle.dark(Color.TRANSPARENT)
        enableEdgeToEdge(clear, clear)
        setContent {
            val width = calculateWindowSizeClass(this).widthSizeClass
            IrisApp(model, compact = width == WindowWidthSizeClass.Compact)
        }
    }

    // Before Compose, which would move the focus with Tab and the arrows. Lint takes the public method
    // of Activity for an internal one of AndroidX.
    @SuppressLint("RestrictedApi")
    override fun dispatchKeyEvent(event: KeyEvent): Boolean =
        remoteView?.onKey(event) == true || remoteControl?.onKey(event) == true || super.dispatchKeyEvent(event)

    override fun dispatchGenericMotionEvent(event: MotionEvent): Boolean =
        remoteView?.onGamepadMotion(event) == true || super.dispatchGenericMotionEvent(event)
}
