package dev.cagents.mobile.android

import dev.cagents.mobile.android.data.Computers
import dev.cagents.mobile.android.data.ConnectionSettings
import dev.cagents.mobile.android.ssh.names
import dev.cagents.mobile.android.ssh.pairedWith
import dev.cagents.mobile.pairing.PairingCode
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNotEquals
import kotlin.test.assertNull
import kotlin.test.assertTrue

class ComputersTest {
    private val workstation = ConnectionSettings(hosts = listOf("workstation.example", "192.168.1.20"), user = "sam", name = "workstation")
    private val studio = ConnectionSettings(hosts = listOf("studio.example", "192.168.1.20"), user = "sam", name = "studio", hostKeys = mapOf(ED to "SHA256:studio"))
    private val trusted = mapOf("workstation.example:22" to (ED to "SHA256:workstation"))::get

    @Test
    fun theOnePairedComputerStaysItselfWithoutPairingAgain() {
        val kept = Computers.before(workstation, trusted).current!!
        // Drafts, notifications and what was seen are kept under these two.
        assertEquals(workstation.computer, kept.computer)
        assertEquals(workstation.computerId, kept.computerId)
        // And the trusted keys under these.
        assertEquals(listOf("workstation.example:22", "192.168.1.20:22"), kept.hostKeyIds)
        assertEquals(Computers(), Computers.before(ConnectionSettings(), trusted))
    }

    @Test
    fun anotherComputerIsAddedBesideTheFirst() {
        val both = Computers.before(workstation, trusted).saving(studio)
        assertEquals(listOf("workstation", "studio"), both.all.map { it.name })
        assertEquals("studio", both.current?.name)
        // The same address on another network is another computer's, with a key of its own.
        assertEquals(emptySet(), both.all[0].hostKeyIds.toSet() intersect both.all[1].hostKeyIds.toSet())
    }

    @Test
    fun aComputerReachedAnotherWayIsStillTheSameOne() {
        val both = Computers.before(workstation, trusted).saving(studio)
        val moved = both.saving(both.all[0].copy(hosts = listOf("10.0.0.7"), name = "Desk"), known = both.all[0])
        assertEquals(2, moved.all.size)
        assertEquals(listOf("10.0.0.7"), moved.all[0].hosts)
        assertEquals(both.all[0].computerId, moved.all[0].computerId)
        assertEquals("Desk", moved.current?.name)
        // Its own key at the new address says it is the one it was.
        assertEquals(moved, moved.trusting(moved.all[0].key, ED, "SHA256:workstation"))
    }

    @Test
    fun anotherHostKeyIsAnotherComputerEvenAtTheSameAddress() {
        val both = Computers.before(workstation, trusted).saving(studio)
        val replaced = both.trusting(both.all[0].key, ED, "SHA256:replacement")
        assertNotEquals(both.all[0].computerId, replaced.all[0].computerId)
        assertEquals(both.all[1], replaced.all[1])
        assertEquals("studio", replaced.current?.name)
        // Shown, it still shows.
        val shown = both.choosing(both.all[0].key)
        assertEquals("workstation", shown.trusting(both.all[0].key, ED, "SHA256:replacement").current?.name)
    }

    @Test
    fun aKeyOfAnotherTypeIsNoProofItIsTheSameComputer() {
        val one = Computers.before(workstation, mapOf("workstation.example:22" to ("ecdsa" to "SHA256:e"))::get)
        val moved = one.saving(one.current!!.copy(hosts = listOf("10.0.0.7"), hostKeys = emptyMap()), one.current)
        assertEquals(one.current?.computerId, moved.current?.computerId)
        val trusted = moved.trusting(moved.current!!.key, ED, "SHA256:other").current!!
        assertNotEquals(one.current?.computerId, trusted.computerId)
        assertEquals(mapOf(ED to "SHA256:other"), trusted.hostKeys)
        // Nor does a code that lists its address, for a computer with another key.
        val paired = one.saving(studio, one.current).current!!
        assertNotEquals(one.current?.computerId, paired.computerId)
        assertEquals(studio.hostKeys, paired.hostKeys)
    }

    @Test
    fun withNoKeyEverKnownAnotherAddressIsAnotherComputer() {
        val one = Computers.before(workstation) { null }
        assertEquals(one.current?.computerId, one.saving(one.current!!.copy(name = "Desk"), one.current).current?.computerId)
        assertNotEquals(one.current?.computerId, one.saving(one.current!!.copy(hosts = listOf("10.0.0.7")), one.current).current?.computerId)
        // The first key it presents is its own.
        assertEquals(one.current?.computerId, one.trusting(one.current!!.key, ED, "SHA256:first").current?.computerId)
    }

    @Test
    fun aKeyOnceTrustedForAnotherComputerDoesNotVouchForThisOne() {
        val pins = mapOf("workstation.example:22" to (ED to "SHA256:workstation"), "old.example:22" to (ED to "SHA256:old"))
        val one = Computers.before(workstation, pins::get).current!!
        val moved = one.copy(hosts = one.hosts + "old.example" + "new.example")
        assertEquals(listOf("old.example:22"), moved.strangers(besides = one.hostKeyIds, pins::get))
        assertEquals(emptyList(), moved.strangers(besides = moved.hostKeyIds, pins::get))
    }

    @Test
    fun anotherAccountThereIsAnotherComputer() {
        val one = Computers.before(workstation, trusted)
        assertNotEquals(one.current?.computerId, one.saving(one.current!!.copy(user = "kim"), one.current).current?.computerId)
        assertNotEquals(one.current?.computerId, one.saving(one.current!!.copy(command = "other"), one.current).current?.computerId)
    }

    @Test
    fun twoWithTheSameNameAndAddressesStayApart() {
        val both = Computers().saving(studio).saving(studio.copy(hostKeys = mapOf(ED to "SHA256:twin")))
        assertEquals(2, both.all.map { it.computerId }.toSet().size)
        assertEquals(emptySet(), both.all[0].hostKeyIds.toSet() intersect both.all[1].hostKeyIds.toSet())
        // Paired again after it was removed, one is the computer it was.
        assertEquals(both.all[0].computerId, both.removing(both.all[0].key).saving(studio).all[1].computerId)
    }

    @Test
    fun aPairingCodeIsForTheComputerWithItsHostKey() {
        val one = Computers.before(workstation, trusted).current!!
        fun code(hostKey: String, user: String = "sam", hosts: List<String> = listOf("workstation.example")) =
            PairingCode("workstation", user, 22, hostKey, hosts, ByteArray(32), 1_800_000_300)
        assertTrue(code("SHA256:workstation", hosts = listOf("10.9.9.9")).names(one))
        assertFalse(code("SHA256:other").names(one))
        assertFalse(code("SHA256:workstation", user = "kim").names(one))
        // One of another type may be another computer's.
        assertFalse(code("SHA256:any").names(one.copy(hostKeys = mapOf("ecdsa" to "SHA256:e"))))
        // With no key known, by where it is.
        assertTrue(code("SHA256:any").names(one.copy(hostKeys = emptyMap())))
        assertFalse(code("SHA256:any", hosts = listOf("10.9.9.9")).names(one.copy(hostKeys = emptyMap())))
    }

    @Test
    fun pairingAgainKeepsWhatThePersonSetAndAllThatIsKept() {
        val code = PairingCode("workstation", "sam", 2222, "SHA256:workstation", listOf("10.9.9.9"), ByteArray(32), 1_800_000_300)
        val one = Computers.before(workstation.copy(name = "Desk", command = "/opt/cagents mobile bridge"), trusted)
        val again = one.saving(studio).pairedWith(code)
        assertEquals(listOf("Desk", "studio"), again.all.map { it.name })
        assertEquals(one.current?.computerId, again.current?.computerId)
        assertEquals("/opt/cagents mobile bridge", again.current?.command)
        assertEquals(listOf("10.9.9.9") to 2222, again.current?.run { hosts to port })
        // Any other is added, by its code's name.
        assertEquals("workstation", Computers().pairedWith(code).current?.name)
    }

    @Test
    fun removingTheOneThatShowsLeavesAnother() {
        val both = Computers.before(workstation, trusted).saving(studio)
        assertEquals("workstation", both.removing(both.current!!.key).current?.name)
        assertEquals("studio", both.removing(both.all[0].key).current?.name)
        assertNull(both.removing(both.all[0].key).removing(both.all[1].key).current)
    }

    @Test
    fun aNameIsThePhonesOwn() {
        val named = Computers.before(workstation, trusted).let { it.naming(it.all[0].key, " Desk ") }
        assertEquals("Desk", named.current?.name)
        assertEquals(named, named.naming(named.all[0].key, "  "))
        assertEquals(workstation.computerId, named.current?.computerId)
    }

    @Test
    fun computersWithTheSameNameAreToldApart() {
        val one = Computers().saving(studio).saving(workstation)
        assertEquals(listOf("studio", "workstation"), one.names.values.toList())
        val placed = one.saving(studio.copy(hosts = listOf("10.0.0.7"), hostKeys = mapOf(ED to "SHA256:twin")))
        assertEquals(listOf("studio (studio.example)", "workstation", "studio (10.0.0.7)"), placed.names.values.toList())
        // Even at the same address, on two networks.
        val alike = Computers().saving(studio).saving(studio.copy(hostKeys = mapOf(ED to "SHA256:twin")))
        assertEquals(2, alike.names.values.toSet().size)
    }

    @Test
    fun aComputerSetUpTwiceByHandIsOne() {
        val one = Computers().saving(studio)
        val again = one.saving(studio.copy(hosts = listOf("10.0.0.7"), name = "", hostKeys = emptyMap()))
        assertEquals(2, again.all.size)
        val known = again.trusting(again.all[1].key, ED, "SHA256:studio")
        assertEquals(listOf(one.all[0].computerId), known.all.map { it.computerId })
        assertTrue("10.0.0.7" in known.all[0].hosts)
        assertEquals("studio", known.all[0].name)
    }

    @Test
    fun whatWasSavedComesBack() {
        val saved = Computers.before(workstation, trusted).saving(studio).let { it.choosing(it.all[0].key) }
        assertEquals(saved, Computers.of(saved.stored()))
        assertEquals(Computers(), Computers.of(Computers().stored()))
        assertNull(Computers.of("{"))
    }

    private companion object {
        const val ED = "ssh-ed25519"
    }
}
