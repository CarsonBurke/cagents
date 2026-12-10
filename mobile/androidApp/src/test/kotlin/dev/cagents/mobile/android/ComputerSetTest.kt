package dev.cagents.mobile.android

import dev.cagents.mobile.android.data.ConnectionSettings
import dev.cagents.mobile.android.data.SeenAlerts
import dev.cagents.mobile.android.data.SeenNotices
import dev.cagents.mobile.android.data.SetStore
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertTrue

class ComputerSetTest {
    private class MapStore : SetStore {
        val sets = mutableMapOf<String, Set<String>>()
        override fun read(key: String) = sets[key].orEmpty()
        override fun write(key: String, values: Set<String>) {
            sets[key] = values
        }
    }

    @Test
    fun aWakeReadsTheSeenAlertsForItsOwnComputer() {
        val store = MapStore()
        val seen = SeenAlerts(store, computer = "a", changes = 0)
        seen.set(setOf("request/a"), changes = 0)
        seen.load("b", changes = 1)
        seen.update(changes = 0) { it + "request/stale" }
        seen.update(changes = 1) { it + "request/b" }

        assertEquals(setOf("request/a"), SeenAlerts.read(store, ConnectionSettings.idOf("a")))
        assertEquals(setOf("request/b"), SeenAlerts.read(store, ConnectionSettings.idOf("b")))
    }

    @Test
    fun eachComputerKeepsItsOwn() {
        val store = MapStore()
        val seen = SeenNotices(store, computer = "a", changes = 0)
        seen.set(setOf("a1"), changes = 0)
        seen.load("b", changes = 1)
        assertTrue(seen.values.value.isEmpty())
        seen.set(setOf("b1"), changes = 1)
        // A later launch finds each where it was.
        assertEquals(setOf("a1"), SeenNotices(store, "a", 0).values.value)
        assertEquals(setOf("b1"), SeenNotices(store, "b", 0).values.value)
    }

    @Test
    fun whatShowedOfTheOldComputerIsNotKeptAsTheNewOnes() {
        val store = MapStore()
        val seen = SeenNotices(store, computer = "a", changes = 0)
        seen.load("b", changes = 1)
        // Made from what showed before the switch, it lands nowhere.
        seen.set(setOf("a1"), changes = 0)
        assertTrue(seen.values.value.isEmpty())
        assertTrue(store.sets.isEmpty())
    }

    @Test
    fun aChangeMadeBeforeTheNewComputersSetLoadsIsDropped() {
        val store = MapStore()
        val seen = SeenNotices(store, computer = "a", changes = 0)
        // The new computer's sessions show before its set is loaded.
        seen.set(setOf("b1"), changes = 1)
        assertTrue(store.sets.isEmpty())
        seen.load("b", changes = 1)
        seen.set(setOf("b1"), changes = 1)
        assertEquals(setOf("b1"), seen.values.value)
    }
}
