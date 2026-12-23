package dev.cagents.mobile.android.ssh

import android.content.Context
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import net.schmizz.sshj.common.Buffer
import java.security.MessageDigest
import java.security.PublicKey
import java.util.Base64

/** A trusted host key's fingerprint and its [type], such as `ssh-ed25519`; null in a pin saved before types were. */
data class PinnedKey(val fingerprint: String, val type: String?) {
    /** Its fingerprint when it is, or may be, an Ed25519 key. */
    val ed25519: String? get() = fingerprint.takeIf { type == null || type == HostKeyStore.ED25519 }
}

/**
 * The host keys the phone trusts, one per computer address, shown as
 * OpenSSH's SHA-256 fingerprint so it can be compared with `ssh-keygen -lf`
 * on the computer's key of that type; see [dev.cagents.mobile.client.hostKeyFile]. A
 * pairing code pins its computer's key; a computer set up by hand is
 * trusted on first use.
 */
class HostKeyStore(context: Context) {
    private val prefs = context.getSharedPreferences("host_keys", Context.MODE_PRIVATE)
    private val _revision = MutableStateFlow(0)

    /** Changes whenever a pin does. */
    val revision: StateFlow<Int> = _revision.asStateFlow()

    fun pinned(hostKeyId: String): String? = prefs.getString("$hostKeyId/fingerprint", null)

    fun pinnedType(hostKeyId: String): String? = prefs.getString("$hostKeyId/type", null)

    fun pinnedKey(hostKeyId: String): PinnedKey? = pinned(hostKeyId)?.let { PinnedKey(it, pinnedType(hostKeyId)) }

    fun pin(hostKeyIds: Collection<String>, fingerprint: String, keyType: String) {
        val edit = prefs.edit()
        for (id in hostKeyIds) edit.putString("$id/fingerprint", fingerprint).putString("$id/type", keyType)
        edit.apply()
        _revision.value++
    }

    fun forget(hostKeyIds: Collection<String>) {
        val edit = prefs.edit()
        for (id in hostKeyIds) edit.remove("$id/fingerprint").remove("$id/type")
        edit.apply()
        _revision.value++
    }

    companion object {
        const val ED25519 = "ssh-ed25519"

        fun fingerprint(key: PublicKey): String = fingerprint(Buffer.PlainBuffer().putPublicKey(key).compactData)

        /** OpenSSH's form: `SHA256:` and the unpadded base64 of the key blob's digest. */
        fun fingerprint(blob: ByteArray): String {
            val digest = MessageDigest.getInstance("SHA-256").digest(blob)
            return "SHA256:" + Base64.getEncoder().withoutPadding().encodeToString(digest)
        }
    }
}
