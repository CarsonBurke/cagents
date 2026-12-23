package dev.cagents.mobile.client

import dev.cagents.mobile.protocol.Session

/**
 * Follows sessions that go on under another id, as one does when it moves to
 * another account or is started again: what its lists call it changes, its
 * lineage stays.
 */
class SessionMoves {
    /** The lineage of each session listed so far that hasn't gone on elsewhere. */
    private val lineages = HashMap<String, String>()

    /** Takes in the computer's [sessions]; what went on under another id since, from the old one to the new. */
    fun follow(sessions: List<Session>): Map<String, String> {
        val listed = sessions.mapTo(HashSet()) { it.id }
        val now = sessions.filter { it.lineage.isNotEmpty() }.associateBy { it.lineage }
        val moved = lineages.filterKeys { it !in listed }.mapNotNull { (id, lineage) -> now[lineage]?.let { id to it.id } }.toMap()
        lineages -= moved.keys
        now.forEach { (lineage, session) -> lineages[session.id] = lineage }
        return moved
    }

    /** Forgets every session, as when the computer changes. */
    fun clear() = lineages.clear()
}
