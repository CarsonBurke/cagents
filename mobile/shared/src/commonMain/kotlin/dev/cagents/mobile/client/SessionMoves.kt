package dev.cagents.mobile.client

import dev.cagents.mobile.protocol.Session
import kotlinx.serialization.Serializable

/**
 * Follows sessions that go on under another id, as one does when it moves to
 * another account or is started again: what its lists call it changes, its
 * lineage stays. It goes on from [kept], what it knew when the app last ran.
 */
class SessionMoves(kept: Kept = Kept()) {
    /** What following goes on from after the app restarts, for one computer. */
    @Serializable
    data class Kept(
        /** The lineage of each session listed that hasn't gone on elsewhere, the longest unlisted first. */
        val lineages: Map<String, String> = emptyMap(),
        /** Sessions that went on under another id, oldest first: from the old one to the new. */
        val moved: Map<String, String> = emptyMap(),
    )

    var kept: Kept = kept
        private set

    /** Takes in the computer's [sessions]; what went on under another id since, from the old one to the new. */
    fun follow(sessions: List<Session>): Map<String, String> {
        val listed = sessions.mapTo(HashSet()) { it.id }
        val now = sessions.filter { it.lineage.isNotEmpty() }.associateBy { it.lineage }
        val (stillListed, unlisted) = kept.lineages.entries.map { it.toPair() }.partition { it.first in listed }
        val gone = unlisted.mapNotNull { (id, lineage) -> now[lineage]?.let { id to it.id } }.toMap()
        val left = unlisted.filter { it.first !in gone }.takeLast(UNLISTED)
        kept = Kept(
            lineages = (left + stillListed + now.map { (lineage, session) -> session.id to lineage }).toMap(),
            // One that is back under an earlier id is there, so following never leads round in a circle.
            moved = if (gone.isEmpty()) kept.moved else (kept.moved - gone.values.toSet() - gone.keys + gone).toList().takeLast(MOVED).toMap(),
        )
        return gone
    }

    private companion object {
        /** How many sessions that are no longer listed are still looked for. */
        const val UNLISTED = 200

        /** How many moves are known. */
        const val MOVED = 200
    }
}
