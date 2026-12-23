package dev.cagents.mobile.android.ui

import dev.cagents.mobile.android.data.ConnectionSettings
import dev.cagents.mobile.android.ssh.HostKeyStore
import dev.cagents.mobile.android.ssh.PinnedKey
import dev.cagents.mobile.android.ssh.names
import dev.cagents.mobile.pairing.PairingCode

/**
 * What to tell the person before pairing with a code: whether it [replaces]
 * the computer this phone uses now (its name), and which of the code's
 * addresses this phone [conflicts] with, trusting another key there.
 */
data class PairingWarnings(val replaces: String?, val conflicts: List<String>) {
    val any: Boolean get() = replaces != null || conflicts.isNotEmpty()

    companion object {
        /**
         * A code [names] the computer it is for by its Ed25519 key, so only
         * an Ed25519 pin conflicts with it: one of another type, trusted on
         * first use, may be the same computer's other key.
         */
        fun of(code: PairingCode, current: ConnectionSettings, pinned: (hostKeyId: String) -> PinnedKey?): PairingWarnings {
            val atCodePort = current.copy(port = code.port)
            val conflicts = code.hosts.filter { host ->
                val pin = pinned(atCodePort.hostKeyId(host))
                pin != null && (pin.type == null || pin.type == HostKeyStore.ED25519) && pin.fingerprint != code.hostKey
            }
            val replaces = current.label.takeIf { current.isComplete && !code.names(current) }
            return PairingWarnings(replaces, conflicts)
        }
    }
}
