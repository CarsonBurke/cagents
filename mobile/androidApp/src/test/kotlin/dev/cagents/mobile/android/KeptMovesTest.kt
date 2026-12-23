package dev.cagents.mobile.android

import dev.cagents.mobile.android.data.KeptMoves
import dev.cagents.mobile.android.data.TextStore
import dev.cagents.mobile.client.SessionMoves
import kotlin.test.Test
import kotlin.test.assertEquals

class KeptMovesTest {
    private val texts = mutableMapOf<String, String>()
    private val store = object : TextStore {
        override fun read(key: String) = texts[key]
        override fun write(key: String, value: String) {
            texts[key] = value
        }
    }

    @Test
    fun eachComputersMovesAreKeptAcrossLaunches() {
        val kept = SessionMoves.Kept(lineages = mapOf("a2" to "a"), moved = mapOf("a1" to "a2"))
        KeptMoves(store).keep("desk", kept)
        assertEquals(kept, KeptMoves(store).of("desk"))
        assertEquals(SessionMoves.Kept(), KeptMoves(store).of("laptop"))
    }

    @Test
    fun whatCantBeReadIsForgotten() {
        KeptMoves(store).keep("desk", SessionMoves.Kept())
        texts.keys.toList().forEach { texts[it] = "not json" }
        assertEquals(SessionMoves.Kept(), KeptMoves(store).of("desk"))
    }
}
