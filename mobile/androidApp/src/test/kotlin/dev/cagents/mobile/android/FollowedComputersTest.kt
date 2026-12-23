package dev.cagents.mobile.android

import dev.cagents.mobile.android.data.Computers
import dev.cagents.mobile.android.data.ConnectionSettings
import dev.cagents.mobile.android.data.SavedComputers
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertNotSame
import kotlin.test.assertSame
import kotlinx.coroutines.flow.MutableStateFlow

class FollowedComputersTest {
    private class Running(first: ConnectionSettings) : Followed {
        override val settings = MutableStateFlow(first)
        override fun changed(now: ConnectionSettings) {
            settings.value = now
        }
    }

    private val desk = ConnectionSettings(hosts = listOf("10.0.0.5"), user = "sam", name = "desk", hostKeys = mapOf(ED to "SHA256:desk"))
    private val laptop = desk.copy(name = "laptop", hostKeys = mapOf(ED to "SHA256:laptop"))
    private val saved = object : SavedComputers {
        override val computers = MutableStateFlow(Computers().saving(desk).saving(laptop))
        override fun update(change: (Computers) -> Computers) {
            computers.value = change(computers.value)
        }
    }
    private val ended = mutableListOf<Running>()
    private val followed = FollowedComputers(saved, ::Running) { ended += it }

    @Test
    fun aComputerRenamedOrMovedKeepsWhatRunsForIt() {
        val (one, other) = followed.all.value
        val key = one.settings.value.key
        followed.update { it.naming(key, "studio") }
        followed.update { it.saving(it.byKey(key)!!.copy(hosts = listOf("10.0.0.9")), it.byKey(key)) }
        assertSame(one, followed.all.value[0])
        assertSame(other, followed.all.value[1])
        assertEquals("studio", one.settings.value.name)
        assertEquals(listOf("10.0.0.9"), one.settings.value.hosts)
        assertEquals(emptyList(), ended)
    }

    /** One that answers at the same address with another key is another computer: nothing under way for the first goes to it. */
    @Test
    fun anotherKeyAtTheSameAddressEndsWhatRanForTheFirst() {
        val (one, other) = followed.all.value
        followed.update { it.trusting(one.settings.value.key, ED, "SHA256:stranger") }
        val now = followed.all.value[0]
        assertNotSame(one, now)
        assertEquals(listOf(one), ended)
        assertEquals("SHA256:desk", one.settings.value.hostKeys[ED])
        assertSame(other, followed.all.value[1])
        assertEquals(null, followed.byId(one.settings.value.computerId))
    }

    @Test
    fun removingOneLeavesTheOtherRunning() {
        val (one, other) = followed.all.value
        followed.update { it.removing(one.settings.value.key) }
        assertEquals(listOf(other), followed.all.value)
        assertEquals(listOf(one), ended)
    }

    private companion object {
        const val ED = "ssh-ed25519"
    }
}
