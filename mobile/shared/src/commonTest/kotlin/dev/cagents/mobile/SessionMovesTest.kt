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
    fun oneThatMovedWhileTheAppWasGoneIsFollowed() {
        moves.follow(listOf(Session("a1", lineage = "a"), Session("b1", lineage = "b")))
        moves.follow(listOf(Session("a2", lineage = "a"), Session("b1", lineage = "b")))
        val restarted = SessionMoves(moves.kept)
        assertEquals(mapOf("a1" to "a2"), restarted.kept.moved)
        assertEquals(mapOf("b1" to "b2"), restarted.follow(listOf(Session("a2", lineage = "a"), Session("b2", lineage = "b"))))
        assertEquals(mapOf("a1" to "a2", "b1" to "b2"), restarted.kept.moved)
    }

    @Test
    fun oneThatIsBackUnderAnEarlierIdLeadsNowhereElse() {
        moves.follow(listOf(Session("a1", lineage = "a")))
        moves.follow(listOf(Session("a2", lineage = "a")))
        moves.follow(listOf(Session("a1", lineage = "a")))
        assertEquals(mapOf("a2" to "a1"), moves.kept.moved)
    }

    @Test
    fun onlySoManyThatAreNoLongerListedAreKept() {
        moves.follow((0..999).map { Session("s$it", lineage = "l$it") })
        moves.follow(listOf(Session("new", lineage = "n")))
        assertEquals(201, moves.kept.lineages.size)
        assertEquals("n", moves.kept.lineages["new"])
    }

    @Test
    fun oneListedBesideItsSuccessorIsFollowedOnceItGoes() {
        moves.follow(listOf(Session("a1", lineage = "a")))
        moves.follow(listOf(Session("a1", lineage = "a"), Session("a2", lineage = "a")))
        assertEquals(mapOf("a1" to "a2"), moves.follow(listOf(Session("a2", lineage = "a"))))
    }

    @Test
    fun aClosedSessionIsntTakenForAnother() {
        moves.follow(listOf(Session("a1", lineage = "a"), Session("old")))
        assertEquals(emptyMap(), moves.follow(listOf(Session("b1", lineage = "b"), Session("new"))))
    }
}
