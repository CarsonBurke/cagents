package dev.cagents.mobile

import dev.cagents.mobile.client.SessionMoves
import dev.cagents.mobile.protocol.Session
import kotlin.test.Test
import kotlin.test.assertEquals

class SessionMovesTest {
    private val moves = SessionMoves()

    @Test
    fun aSessionIsFollowedToTheIdItsLineageHasNow() {
        moves.follow(listOf(Session("a1", lineage = "a"), Session("b1", lineage = "b")))
        assertEquals(mapOf("a1" to "a2"), moves.follow(listOf(Session("a2", lineage = "a"), Session("b1", lineage = "b"))))
        assertEquals(emptyMap(), moves.follow(listOf(Session("a2", lineage = "a"), Session("b1", lineage = "b"))))
        assertEquals(mapOf("a2" to "a3"), moves.follow(listOf(Session("a3", lineage = "a"))))
    }

    @Test
    fun oneThatIsUnlistedForAMomentIsStillFollowed() {
        moves.follow(listOf(Session("a1", lineage = "a")))
        assertEquals(emptyMap(), moves.follow(emptyList()))
        assertEquals(mapOf("a1" to "a2"), moves.follow(listOf(Session("a2", lineage = "a"))))
    }

    @Test
    fun aClosedSessionIsntTakenForAnother() {
        moves.follow(listOf(Session("a1", lineage = "a"), Session("old")))
        assertEquals(emptyMap(), moves.follow(listOf(Session("b1", lineage = "b"), Session("new"))))
    }
}
