package dev.cagents.mobile.android

import dev.cagents.mobile.android.data.Computers
import dev.cagents.mobile.android.data.ConnectionSettings
import dev.cagents.mobile.android.data.SavedComputers
import dev.cagents.mobile.android.ssh.introducedBy
import dev.cagents.mobile.android.ssh.pairedWith
import dev.cagents.mobile.pairing.PairingCode
import dev.cagents.mobile.protocol.Event
import dev.cagents.mobile.protocol.IntroducedComputer
import dev.cagents.mobile.protocol.ServerLine
import dev.cagents.mobile.protocol.decodeServerLine
import kotlinx.coroutines.flow.MutableStateFlow
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertIs
import kotlin.test.assertTrue

class IntroducedByTest {
    private val laptop = IntroducedComputer("laptop", "sam", 22, "SHA256:laptop", listOf("laptop.example", "192.168.1.30"))
    private val server = IntroducedComputer("home-server", "sam", 2222, "SHA256:server", listOf("server.example"))

    private fun code(name: String, hostKey: String) =
        PairingCode(name, "sam", 22, hostKey, listOf("$name.example"), ByteArray(32), 1_800_000_300)

    private val desk = Computers().pairedWith(code("desk", "SHA256:desk"))
    private val deskKey = desk.all.single().key

    private fun Computers.told(vararg computers: IntroducedComputer) = introducedBy(deskKey, computers.toList())
    private fun Computers.named(name: String) = all.single { it.name == name }

    @Test
    fun aNewComputerIsAddedOnceHoweverOftenItIsTold() {
        val both = desk.told(laptop, laptop)
        assertEquals(listOf("desk", "laptop"), both.all.map { it.name })
        assertEquals(both, both.told(laptop))
        // Its key is its own, and the computer that shows stays.
        assertEquals(mapOf(ED to "SHA256:laptop"), both.named("laptop").hostKeys)
        assertTrue(both.named("laptop").ownPins)
        assertEquals("desk", both.current?.name)
        assertEquals(listOf("desk", "laptop", "home-server"), both.told(laptop, server).all.map { it.name })
    }

    @Test
    fun oneThatArrivesByEventAppearsOnce() {
        fun item(name: String, port: Int) =
            """{"name":"$name","user":"sam","port":$port,"host_key":"SHA256:${name.padEnd(43, 'A')}","hosts":["$name.example"]}"""
        val line = """{"type":"event","event":"computers","data":{"computers":[${item("bad", 0)},${item("laptop", 22)}]}}"""
        fun arrives(computers: Computers): Computers {
            val event = assertIs<Event.Computers>(assertIs<ServerLine.EventLine>(decodeServerLine(line)).event)
            return computers.introducedBy(deskKey, event.computers)
        }
        val both = arrives(desk)
        assertEquals(listOf("desk", "laptop"), both.all.map { it.name })
        assertEquals(both, arrives(both))
    }

    @Test
    fun aKnownComputerIsLeftAsItIs() {
        val both = desk.told(laptop)
        assertEquals(both, both.told(laptop.copy(name = "other", user = "kim", port = 2200, hosts = listOf("10.9.9.9"))))
        assertEquals(desk, desk.told(laptop.copy(hostKey = "SHA256:desk")))
        // Set up by hand, and not seen by an Ed25519 key yet.
        val byHand = desk.saving(ConnectionSettings(hosts = listOf("Laptop.example"), user = "sam"))
        assertEquals(byHand, byHand.told(laptop))
        // Another computer at an address of a known one is still another.
        assertEquals(3, both.told(server.copy(port = 22, hosts = laptop.hosts)).all.size)
    }

    @Test
    fun aRemovedComputerStaysAwayUntilItIsPairedByItsCode() {
        val both = desk.told(laptop)
        val without = Computers.of(both.removing(both.named("laptop").key).stored())!!
        assertEquals(listOf("desk"), without.told(laptop).all.map { it.name })
        val again = without.pairedWith(code("laptop", "SHA256:laptop"))
        assertEquals(listOf("desk", "laptop"), again.all.map { it.name })
        assertFalse("SHA256:laptop" in again.removed)
    }

    @Test
    fun aComputersOldKeyDoesNotComeBackOnceItsNewOneIsTrusted() {
        val both = desk.told(laptop)
        val reinstalled = both.trusting(both.named("laptop").key, ED, "SHA256:reinstalled")
        assertEquals(reinstalled, reinstalled.told(laptop))
    }

    @Test
    fun onlyAComputerPairedByItsCodeIntroduces() {
        val both = desk.told(laptop)
        val introduced = both.named("laptop")
        assertEquals(both, both.introducedBy(introduced.key, listOf(server)))
        // Nor once its connection is edited by hand, or after a restart.
        val edited = both.saving(introduced.copy(hosts = listOf("10.0.0.7")), introduced)
        assertEquals(edited, edited.introducedBy(introduced.key, listOf(server)))
        val restarted = Computers.of(both.stored())!!
        assertEquals(restarted, restarted.introducedBy(introduced.key, listOf(server)))
        assertEquals(desk, desk.introducedBy("gone", listOf(server)))
        // Its own code changes that.
        val paired = both.pairedWith(code("laptop", "SHA256:laptop"))
        assertEquals(3, paired.introducedBy(introduced.key, listOf(server)).all.size)
        // One paired before computers were introduced was paired by its code.
        val older = Computers.of("""{"computers":[{"key":"d","hosts":["desk.example"],"user":"sam","name":"desk","paired":true}]}""")!!
        assertEquals(2, older.introducedBy("d", listOf(server)).all.size)
        // One set up by hand wasn't.
        val byHand = Computers().saving(ConnectionSettings(hosts = listOf("10.0.0.5"), user = "sam"))
        assertEquals(byHand, byHand.introducedBy(byHand.all.single().key, listOf(server)))
    }

    @Test
    fun aComputerThatNamesEverNewOnesFillsNoMoreThanItsShare() {
        val told = (1..100).fold(desk) { computers, n -> computers.told(server.copy(hostKey = "SHA256:$n", hosts = listOf("box-$n.example"))) }
        assertEquals(33, told.all.size)
        // Pairing by code still works.
        assertEquals(34, told.pairedWith(code("own", "SHA256:own")).all.size)
    }

    @Test
    fun oneStoredBeforeItConnectedConnectsAtTheNextStart() {
        val stored = desk.told(laptop).stored()
        val saved = object : SavedComputers {
            override val computers = MutableStateFlow(Computers.of(stored)!!)
            override fun update(change: (Computers) -> Computers) {
                computers.value = change(computers.value)
            }
        }
        class Running(first: ConnectionSettings) : Followed {
            override val settings = MutableStateFlow(first)
            override fun changed(now: ConnectionSettings) {
                settings.value = now
            }
        }
        val next = FollowedComputers(saved, ::Running) {}.all.value.map { it.settings.value }.single { it.name == "laptop" }
        assertTrue(next.isComplete)
        assertEquals(laptop.hosts, next.hostsToTry)
        // Under the same names its key was pinned by.
        assertEquals(desk.told(laptop).named("laptop").hostKeyIds, next.hostKeyIds)
    }

    @Test
    fun theAddressThatWorkedIsTriedFirstNextTime() {
        val both = desk.told(laptop)
        val key = both.named("laptop").key
        val reached = Computers.of(both.reaching(key, "192.168.1.30").stored())!!
        assertEquals(listOf("192.168.1.30", "laptop.example"), reached.named("laptop").hostsToTry)
        // The others keep their order, and what it is called and shown by stays.
        assertEquals(laptop.hosts, reached.named("laptop").hosts)
        assertEquals(key, reached.named("laptop").key)
        assertEquals(listOf("desk.example"), reached.named("desk").hostsToTry)
        assertEquals(laptop.hosts, reached.reaching(key, "laptop.example").named("laptop").hostsToTry)
        // One that is none of its addresses any more counts for nothing.
        assertEquals(reached, reached.reaching(key, "10.9.9.9"))
    }

    private companion object {
        const val ED = "ssh-ed25519"
    }
}
