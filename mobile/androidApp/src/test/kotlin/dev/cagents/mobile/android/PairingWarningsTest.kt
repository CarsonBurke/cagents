package dev.cagents.mobile.android

import dev.cagents.mobile.android.data.Computers
import dev.cagents.mobile.android.data.ConnectionSettings
import dev.cagents.mobile.android.ui.PairingWarnings
import dev.cagents.mobile.pairing.PairingCode
import kotlin.test.Test
import kotlin.test.assertEquals

class PairingWarningsTest {
    private val home = "SHA256:homehomehomehomehomehomehomehomehomehome123"
    private val other = "SHA256:otherotherotherotherotherotherotherother12"
    private val workstation = ConnectionSettings(
        hosts = listOf("workstation.tail1234.ts.net", "192.168.1.20"),
        user = "person",
        name = "workstation",
        hostKeys = mapOf("ssh-ed25519" to home),
    )
    private val phone = Computers().saving(workstation)

    private fun code(hostKey: String = home, name: String = "workstation", hosts: List<String> = workstation.hosts, user: String = "person", port: Int = 22) =
        PairingCode(name, user, port, hostKey, hosts, ByteArray(32), 1_800_000_300)

    private val nothing = PairingWarnings(known = null, alike = null)

    @Test
    fun aComputerThePhoneHasIsPairedAgainWhateverItsNameAndAddresses() {
        assertEquals(PairingWarnings(known = "workstation", alike = null), PairingWarnings.of(code(name = "renamed", hosts = listOf("10.0.0.7")), phone))
    }

    @Test
    fun anotherOnePosingAsAComputerThePhoneHasIsPointedOut() {
        val alike = PairingWarnings(known = null, alike = "workstation")
        assertEquals(alike, PairingWarnings.of(code(hostKey = other), phone))
        assertEquals(alike, PairingWarnings.of(code(hostKey = other, name = "Workstation ", hosts = listOf("203.0.113.9")), phone))
        assertEquals(alike, PairingWarnings.of(code(hostKey = other, name = "nas", hosts = listOf("Workstation.Tail1234.ts.net")), phone))
    }

    @Test
    fun aPlainlyDifferentComputerNeedsNoWarning() {
        assertEquals(nothing, PairingWarnings.of(code(hostKey = other, name = "laptop", hosts = listOf("10.0.0.7")), phone))
        assertEquals(nothing, PairingWarnings.of(code(hostKey = other, name = "laptop", port = 2222), phone))
        assertEquals(nothing, PairingWarnings.of(code(), Computers()))
    }

    @Test
    fun anotherAccountOnTheSameComputerIsNoStranger() {
        assertEquals(nothing, PairingWarnings.of(code(user = "someone"), phone))
    }

    /** Set up by hand, the phone trusted a key of another type, which doesn't say whether the code is for the same computer. */
    @Test
    fun aComputerKnownByAKeyOfAnotherTypeMayBeAnother() {
        val byHand = Computers().saving(workstation.copy(hostKeys = mapOf("ecdsa-sha2-nistp256" to other)))
        assertEquals(PairingWarnings(known = null, alike = "workstation"), PairingWarnings.of(code(), byHand))
    }
}
