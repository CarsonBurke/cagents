package dev.cagents.mobile.android.ui

import dev.cagents.mobile.client.AttentionEntry

/** What Attention and the list of computers say of one computer. */
internal data class Standing(
    /** Which computer it is, by its ID. */
    val id: String,
    val name: String,
    val link: Link,
    /** It can't be reached for now, and what is known of it is from before. */
    val away: Boolean,
    val attention: MainViewModel.Attention,
    /** How many of its agents are working. */
    val working: Int,
    /** Whether anything waits there, or is new since the person last looked. */
    val unseen: Boolean,
) {
    val needsYou: Int get() = attention.inbox.count
}

/** One thing a computer's agent asks or tells the person. An entry's own keys mean nothing on another computer. */
internal data class PlacedEntry(val computer: String, val entry: AttentionEntry) {
    val key: String get() = "$computer/${entry.key}"
}

/**
 * What needs the person on any computer, each computer's in its own order
 * and among them the newest first. What one asked that can't be reached is
 * [away]: it can't be answered now, so it doesn't count.
 */
internal data class MergedAttention(
    val needsYou: List<PlacedEntry>,
    val away: List<Standing>,
    val failed: List<PlacedEntry>,
    val finished: List<PlacedEntry>,
    /** Whether anything that can be acted on is waiting, or new since the person last looked. */
    val unseen: Boolean,
) {
    /** What the navigation badge counts. */
    val count: Int get() = needsYou.size

    companion object {
        fun of(all: List<Standing>): MergedAttention {
            // The only one says so itself, above its list.
            val (away, here) = all.partition { it.away && all.size > 1 }
            return MergedAttention(
                needsYou = merge(here) { it.attention.inbox.needsYou },
                away = away,
                failed = merge(all) { it.attention.inbox.failed },
                finished = merge(all) { it.attention.inbox.finished },
                unseen = here.any { it.unseen },
            )
        }

        private fun merge(all: List<Standing>, entries: (Standing) -> List<AttentionEntry>): List<PlacedEntry> {
            val left = all.map { one -> ArrayDeque(entries(one).map { PlacedEntry(one.id, it) }) }
            return buildList {
                while (true) {
                    val next = left.filter { it.isNotEmpty() }.maxByOrNull { it.first().entry.session?.activeAt ?: 0L } ?: break
                    add(next.removeFirst())
                }
            }
        }
    }
}
