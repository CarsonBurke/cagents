package dev.cagents.mobile.android

import dev.cagents.mobile.android.data.SettledRequests
import dev.cagents.mobile.android.data.TextStore
import dev.cagents.mobile.client.SettledOutcome
import dev.cagents.mobile.client.SettledRequest
import kotlin.test.Test
import kotlin.test.assertEquals

class SettledRequestsTest {
    private class MapStore : TextStore {
        val texts = mutableMapOf<String, String>()
        override fun read(key: String) = texts[key]
        override fun write(key: String, value: String) {
            texts[key] = value
        }
    }

    private fun settled(request: String, session: String = "s") =
        SettledRequest(session, request, after = "i1", outcome = SettledOutcome.Denied, subject = "rm -rf build", command = true, note = "Not yet")

    @Test
    fun keptAcrossLaunchesForEachComputer() {
        val store = MapStore()
        val first = SettledRequests(store, computer = "a", changes = 0)
        first.add(settled("r1"), changes = 0)
        first.load("b", changes = 1)
        assertEquals(emptyList(), first.values.value)
        // Answered on what showed of the last computer: not this one's.
        first.add(settled("stale"), changes = 0)
        assertEquals(emptyList(), first.values.value)

        val relaunched = SettledRequests(store, computer = "a", changes = 0)
        assertEquals(listOf(settled("r1")), relaunched.values.value)
    }

    @Test
    fun onlyTheNewestAreKeptAndARequestOnce() {
        val kept = SettledRequests(MapStore(), computer = "a", changes = 0, limit = 2)
        kept.add(settled("r1"), 0)
        kept.add(settled("r2"), 0)
        kept.add(settled("r2").copy(note = "again"), 0)
        kept.add(settled("r3"), 0)
        assertEquals(listOf("r2", "r3"), kept.values.value.map { it.request })
        assertEquals("again", kept.values.value.first().note)
    }

    @Test
    fun aRequestNumberedAgainAndAnsweredFurtherOnKeepsTheEarlierAnswer() {
        val kept = SettledRequests(MapStore(), computer = "a", changes = 0)
        kept.add(settled("acp-permission:1"), 0)
        kept.add(settled("acp-permission:1").copy(after = "i9", at = 90_000), 0)
        assertEquals(listOf("i1", "i9"), kept.values.value.map { it.after })
    }
}
