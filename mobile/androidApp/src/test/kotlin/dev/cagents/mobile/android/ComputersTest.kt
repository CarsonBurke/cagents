package dev.cagents.mobile.android

import dev.cagents.mobile.android.data.Computers
import dev.cagents.mobile.android.data.ConnectionSettings
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertNotEquals
import kotlin.test.assertNull

class ComputersTest {
    private val workstation = ConnectionSettings(hosts = listOf("workstation.example", "192.168.1.20"), user = "sam", name = "workstation")
    private val studio = ConnectionSettings(hosts = listOf("studio.example", "192.168.1.20"), user = "sam", name = "studio")

    @Test
    fun theOnePairedComputerStaysItselfWithoutPairingAgain() {
        val kept = Computers.before(workstation).current!!
        // Drafts, notifications and what was seen are kept under these two.
        assertEquals(workstation.computer, kept.computer)
        assertEquals(workstation.computerId, kept.computerId)
        // And the trusted keys under these.
        assertEquals(listOf("workstation.example:22", "192.168.1.20:22"), kept.hostKeyIds)
        assertEquals(Computers(), Computers.before(ConnectionSettings()))
    }

    @Test
    fun anotherComputerIsAddedBesideTheFirst() {
        val both = Computers.before(workstation).saving(studio)
        assertEquals(listOf("workstation", "studio"), both.all.map { it.name })
        assertEquals("studio", both.current?.name)
        // The same address on another network is another computer's, with a key of its own.
        assertEquals(emptySet(), both.all[0].hostKeyIds.toSet() intersect both.all[1].hostKeyIds.toSet())
    }

    @Test
    fun aComputerReachedAnotherWayIsStillTheSameOne() {
        val both = Computers.before(workstation).saving(studio)
        val moved = both.saving(workstation.copy(hosts = listOf("10.0.0.7"), command = " "), known = both.all[0])
        assertEquals(2, moved.all.size)
        assertEquals(listOf("10.0.0.7"), moved.all[0].hosts)
        assertEquals(ConnectionSettings.DEFAULT_COMMAND, moved.all[0].command)
        assertEquals(both.all[0].computerId, moved.all[0].computerId)
        assertEquals("workstation", moved.current?.name)
        // One then set up at the first's old addresses isn't taken for it.
        val again = moved.saving(workstation.copy(name = "new"))
        assertEquals(3, again.all.size)
        assertNotEquals(again.all[0].computerId, again.all[2].computerId)
    }

    @Test
    fun removingTheOneThatShowsLeavesAnother() {
        val both = Computers.before(workstation).saving(studio)
        assertEquals("workstation", both.removing(both.current!!.key).current?.name)
        assertEquals("studio", both.removing(both.all[0].key).current?.name)
        assertNull(both.removing(both.all[0].key).removing(both.all[1].key).current)
    }

    @Test
    fun aNameIsThePhonesOwn() {
        val named = Computers.before(workstation).let { it.naming(it.all[0].key, " Desk ") }
        assertEquals("Desk", named.current?.name)
        assertEquals(named, named.naming(named.all[0].key, "  "))
        assertEquals(workstation.computerId, named.current?.computerId)
    }

    @Test
    fun whatWasSavedComesBack() {
        val saved = Computers.before(workstation).saving(studio).let { it.choosing(it.all[0].key) }
        assertEquals(saved, Computers.of(saved.stored()))
        assertEquals(Computers(), Computers.of(Computers().stored()))
        assertNull(Computers.of("{"))
    }
}
