package dev.cagents.mobile.android.lock

import android.app.KeyguardManager
import android.content.Context
import android.content.Intent
import android.os.Build
import android.provider.Settings
import androidx.biometric.AuthenticationRequest
import androidx.biometric.AuthenticationRequest.Biometric.Fallback
import androidx.biometric.AuthenticationRequest.Biometric.Strength

/** The lock's choices, in the app's private preferences. */
class StoredLockPreferences(context: Context) : LockPreferences {
    private val prefs = context.getSharedPreferences("app_lock", Context.MODE_PRIVATE)

    override var enabled: Boolean
        get() = prefs.getBoolean("enabled", true)
        set(value) = prefs.edit().putBoolean("enabled", value).apply()

    override var acknowledgedNoScreenLock: Boolean
        get() = prefs.getBoolean("acknowledged_no_screen_lock", false)
        set(value) {
            if (value != acknowledgedNoScreenLock) prefs.edit().putBoolean("acknowledged_no_screen_lock", value).apply()
        }
}

/** Whether the phone has a PIN, pattern or password, without which BiometricPrompt has nothing to fall back on. */
fun Context.hasScreenLock(): Boolean = getSystemService(KeyguardManager::class.java)?.isDeviceSecure == true

/**
 * A prompt that takes a strong biometric or the screen lock. Android 10
 * can't offer the screen lock beside strong biometrics alone, and given a
 * weak one with the screen lock, androidx.biometric shows Android's own
 * screen lock check there, so Android 10 asks for the screen lock.
 */
fun unlockRequest(title: String, subtitle: String? = null): AuthenticationRequest =
    AuthenticationRequest.biometricRequest(title, Fallback.DeviceCredential) {
        setMinStrength(if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) Strength.Class3() else Strength.Class2)
        setSubtitle(subtitle)
    }

/** The system screen for choosing a screen lock, or its security settings where that isn't offered. */
fun Context.openScreenLockSettings() {
    val choose = Intent(android.app.admin.DevicePolicyManager.ACTION_SET_NEW_PASSWORD)
    runCatching { startActivity(choose) }.recoverCatching { startActivity(Intent(Settings.ACTION_SECURITY_SETTINGS)) }
}
