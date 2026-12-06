package dev.cagents.mobile.android.lock

import androidx.activity.compose.BackHandler
import androidx.activity.compose.LocalActivity
import androidx.biometric.AuthenticationRequest
import androidx.biometric.AuthenticationResult
import androidx.biometric.BiometricPrompt
import androidx.biometric.compose.rememberAuthenticationLauncher
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawingPadding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.Lock
import androidx.compose.material.icons.outlined.LockOpen
import androidx.compose.material3.Button
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.LifecycleResumeEffect
import androidx.lifecycle.compose.collectAsStateWithLifecycle

/** How a BiometricPrompt ended, as the screens act on it. */
sealed interface PromptOutcome {
    data object Confirmed : PromptOutcome

    /** The person closed it; nothing to say. */
    data object Dismissed : PromptOutcome

    /** The phone's screen lock is gone. */
    data object NoCredential : PromptOutcome

    data class Failed(val message: String) : PromptOutcome
}

/** Asks for the person with BiometricPrompt; returns how to ask. */
@Composable
fun rememberUnlockPrompt(onOutcome: (PromptOutcome) -> Unit): (AuthenticationRequest) -> Unit {
    val current by rememberUpdatedState(onOutcome)
    val launcher = rememberAuthenticationLauncher { result -> current(outcomeOf(result)) }
    return remember(launcher) { { request -> launcher.launch(request) } }
}

private fun outcomeOf(result: AuthenticationResult): PromptOutcome = when (result) {
    is AuthenticationResult.Success -> PromptOutcome.Confirmed
    is AuthenticationResult.Error -> when (result.errorCode) {
        BiometricPrompt.ERROR_USER_CANCELED,
        BiometricPrompt.ERROR_NEGATIVE_BUTTON,
        BiometricPrompt.ERROR_CANCELED,
        -> PromptOutcome.Dismissed
        BiometricPrompt.ERROR_NO_DEVICE_CREDENTIAL -> PromptOutcome.NoCredential
        else -> PromptOutcome.Failed(result.errString.toString())
    }
    else -> PromptOutcome.Dismissed
}

/**
 * Stands in for the whole app while [lock] is closed. The app's screens
 * aren't composed behind it, so nothing they show or do, such as marking a
 * conversation read, happens until the person is confirmed.
 */
@Composable
fun LockGate(lock: AppLock, content: @Composable () -> Unit) {
    val gate by lock.gate.collectAsStateWithLifecycle()
    // Back leaves the app as Home would, rather than finishing it, which on
    // Android 10 and 11 would drop what waits behind the lock.
    val activity = LocalActivity.current
    BackHandler(enabled = gate != Gate.Open) { activity?.moveTaskToBack(true) }
    when (gate) {
        Gate.Open -> content()
        Gate.Locked -> LockedScreen(lock)
        Gate.NoScreenLock -> NoScreenLockScreen(lock)
    }
}

@Composable
private fun LockedScreen(lock: AppLock) {
    var problem by remember { mutableStateOf<String?>(null) }
    val prompt = rememberUnlockPrompt { outcome ->
        lock.promptEnded(confirmed = outcome == PromptOutcome.Confirmed)
        when (outcome) {
            PromptOutcome.Confirmed -> lock.unlocked()
            PromptOutcome.Dismissed -> problem = null
            PromptOutcome.NoCredential -> lock.recheck()
            is PromptOutcome.Failed -> problem = outcome.message
        }
    }
    val request = remember { unlockRequest("Unlock cagents") }
    val prompts by lock.prompts.collectAsStateWithLifecycle()
    // Each moment asks once, while the screen is showing; dismissing the
    // prompt leaves the person here, with Unlock.
    LifecycleResumeEffect(prompts) {
        if (lock.claimPrompt()) prompt(request)
        onPauseOrDispose {}
    }

    LockLayout(
        icon = Icons.Outlined.Lock,
        title = "cagents is locked",
        body = "Use your fingerprint, face or screen lock to follow and steer your agents.",
        note = problem,
    ) {
        Button(
            onClick = {
                lock.promptStarted()
                prompt(request)
            },
            modifier = Modifier.fillMaxWidth().height(48.dp),
        ) { Text("Unlock") }
    }
}

@Composable
private fun NoScreenLockScreen(lock: AppLock) {
    val context = LocalContext.current
    // Back from the system's settings, perhaps with a screen lock now.
    LifecycleResumeEffect(lock) {
        lock.recheck()
        onPauseOrDispose {}
    }
    LockLayout(
        icon = Icons.Outlined.LockOpen,
        title = "Set a screen lock to protect cagents",
        body = "cagents asks for your fingerprint, face or screen lock before anyone can follow or steer your " +
            "agents from this phone. This phone has no screen lock, so it can't ask, and anyone holding it can " +
            "use cagents.",
        note = "If you continue, cagents won't ask again until this phone has a screen lock.",
    ) {
        Button(onClick = { context.openScreenLockSettings() }, modifier = Modifier.fillMaxWidth().height(48.dp)) {
            Text("Set a screen lock")
        }
        TextButton(onClick = lock::continueWithoutScreenLock, modifier = Modifier.fillMaxWidth()) {
            Text("Continue without one")
        }
    }
}

@Composable
private fun LockLayout(
    icon: ImageVector,
    title: String,
    body: String,
    note: String?,
    actions: @Composable () -> Unit,
) {
    Surface(Modifier.fillMaxSize(), color = MaterialTheme.colorScheme.surface) {
        Box(Modifier.safeDrawingPadding().verticalScroll(rememberScrollState()), contentAlignment = Alignment.Center) {
            Column(
                Modifier.widthIn(max = 420.dp).padding(horizontal = 32.dp, vertical = 48.dp),
                horizontalAlignment = Alignment.CenterHorizontally,
                verticalArrangement = Arrangement.spacedBy(16.dp),
            ) {
                Surface(shape = CircleShape, color = MaterialTheme.colorScheme.primaryContainer) {
                    Icon(icon, null, Modifier.padding(20.dp).size(40.dp), tint = MaterialTheme.colorScheme.onPrimaryContainer)
                }
                Text(
                    title,
                    style = MaterialTheme.typography.headlineSmall,
                    textAlign = TextAlign.Center,
                    modifier = Modifier.semantics { heading() },
                )
                Text(
                    body,
                    style = MaterialTheme.typography.bodyLarge,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    textAlign = TextAlign.Center,
                )
                Spacer(Modifier.height(8.dp))
                Column(horizontalAlignment = Alignment.CenterHorizontally, verticalArrangement = Arrangement.spacedBy(4.dp)) {
                    actions()
                }
                note?.let {
                    Text(
                        it,
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        textAlign = TextAlign.Center,
                    )
                }
            }
        }
    }
}
