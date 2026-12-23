package dev.cagents.mobile.android.ui

import dev.cagents.mobile.android.data.Computers
import dev.cagents.mobile.android.ssh.HostKeyStore
import dev.cagents.mobile.android.ssh.names
import dev.cagents.mobile.pairing.PairingCode

/**
 * What to tell the person before pairing with a code, by the names of the
 * computers this phone has: whether it is one of them, [known], paired
 * again, or another, but [alike] one in its name or an address.
 */
data class PairingWarnings(val known: String?, val alike: String?) {
    /** Whether the person should confirm a code they pointed the camera at. */
    val any: Boolean get() = alike != null

    companion object {
        /**
         * A code [names] the computer it is for by its host key, so another
         * with the same name or address is another computer: the same one
         * reinstalled, one on another network, or one posing as it. Two
         * computers behind one address answer on ports of their own.
         */
        fun of(code: PairingCode, computers: Computers): PairingWarnings {
            computers.all.firstOrNull(code::names)?.let { return PairingWarnings(known = computers.names[it.computerId], alike = null) }
            fun String.plain() = trim().lowercase()
            val addresses = code.hosts.mapTo(HashSet()) { it.plain() }
            // Another account on the same computer is no stranger.
            val others = computers.all.filter { it.hostKeys[HostKeyStore.ED25519] != code.hostKey }
            val alike = others.firstOrNull { it.label.plain() == code.name.plain() }
                ?: others.firstOrNull { one -> one.port == code.port && one.hosts.any { it.plain() in addresses } }
            return PairingWarnings(known = null, alike = alike?.let { computers.names[it.computerId] })
        }
    }
}
