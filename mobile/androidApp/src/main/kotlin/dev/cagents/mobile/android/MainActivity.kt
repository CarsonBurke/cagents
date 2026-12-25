package dev.cagents.mobile.android

import android.content.Intent
import android.os.Build
import android.os.Bundle
import android.view.KeyEvent
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.viewModels
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.lifecycleScope
import androidx.lifecycle.repeatOnLifecycle
import kotlinx.coroutines.launch
import dev.cagents.mobile.android.ui.AppViewModel
import dev.cagents.mobile.android.ui.CagentsApp
import dev.cagents.mobile.android.ui.CagentsTheme
import dev.cagents.mobile.android.ui.EscapeKey
import dev.cagents.mobile.pairing.PairingCode

class MainActivity : ComponentActivity() {
    private val app: AppViewModel by viewModels()
    private val escape = EscapeKey()

    override fun onCreate(savedInstanceState: Bundle?) {
        enableEdgeToEdge()
        super.onCreate(savedInstanceState)
        // A recreated activity has already shown its link.
        if (savedInstanceState == null) offerPairingLink(intent)
        val lock = graph.lock
        // Recents shows no picture of a locked app's last screen.
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            lifecycleScope.launch {
                repeatOnLifecycle(Lifecycle.State.CREATED) {
                    lock.enabled.collect { setRecentsScreenshotEnabled(!it) }
                }
            }
        }
        setContent {
            CagentsTheme {
                CagentsApp(lock, app, escape)
            }
        }
    }

    override fun onStart() {
        super.onStart()
        graph.windowShows(true)
    }

    override fun onStop() {
        graph.windowShows(false)
        super.onStop()
    }

    // Esc that no field, sheet or dialog took acts as Back, which a keyboard
    // without a navigation bar has no other way to give.
    override fun onKeyDown(keyCode: Int, event: KeyEvent): Boolean {
        if (keyCode == KeyEvent.KEYCODE_ESCAPE) {
            event.startTracking()
            return true
        }
        return super.onKeyDown(keyCode, event)
    }

    override fun onKeyUp(keyCode: Int, event: KeyEvent): Boolean {
        if (keyCode == KeyEvent.KEYCODE_ESCAPE && event.isTracking && !event.isCanceled) return escape.press()
        return super.onKeyUp(keyCode, event)
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        offerPairingLink(intent)
    }

    /** A pairing code another app opened, such as the system camera's QR reader. It is confirmed before use. */
    private fun offerPairingLink(intent: Intent?) {
        // Reopened from Recents, the activity gets the link it was first opened with again.
        if (intent == null || intent.flags and Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY != 0) return
        val link = intent.takeIf { it.action == Intent.ACTION_VIEW }?.dataString ?: return
        if (link.startsWith("${PairingCode.SCHEME}:", ignoreCase = true)) app.openPairingLink(link)
    }
}
