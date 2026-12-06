package dev.cagents.mobile.android

import android.content.Intent
import android.os.Build
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.viewModels
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.lifecycleScope
import androidx.lifecycle.repeatOnLifecycle
import kotlinx.coroutines.launch
import dev.cagents.mobile.android.ui.CagentsApp
import dev.cagents.mobile.android.ui.CagentsTheme
import dev.cagents.mobile.android.ui.MainViewModel
import dev.cagents.mobile.pairing.PairingCode

class MainActivity : ComponentActivity() {
    private val vm: MainViewModel by viewModels()

    override fun onCreate(savedInstanceState: Bundle?) {
        enableEdgeToEdge()
        super.onCreate(savedInstanceState)
        // A recreated activity has already shown its link.
        if (savedInstanceState == null) {
            offerPairingLink(intent)
            openRequestedConversation(intent)
        }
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
                CagentsApp(lock, vm)
            }
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        offerPairingLink(intent)
        openRequestedConversation(intent)
    }

    /** A conversation to show on opening, such as from a notification the app posted. */
    private fun openRequestedConversation(intent: Intent?) {
        if (intent == null || intent.flags and Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY != 0) return
        intent.getStringExtra(EXTRA_SESSION)?.takeIf { it.isNotBlank() }?.let(vm::requestConversation)
    }

    companion object {
        /** The session whose conversation to open, for an intent that starts this activity. */
        const val EXTRA_SESSION = "dev.cagents.mobile.extra.SESSION"
    }

    /** A pairing code another app opened, such as the system camera's QR reader. It is confirmed before use. */
    private fun offerPairingLink(intent: Intent?) {
        // Reopened from Recents, the activity gets the link it was first opened with again.
        if (intent == null || intent.flags and Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY != 0) return
        val link = intent.takeIf { it.action == Intent.ACTION_VIEW }?.dataString ?: return
        if (link.startsWith("${PairingCode.SCHEME}:", ignoreCase = true)) vm.openPairingLink(link)
    }
}
