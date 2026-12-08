package dev.cagents.mobile.android.push

/**
 * Notifications this process posted moments ago, by tag. Android may hold a
 * new notification back briefly, as for a notification assistant, before
 * listing it among the active ones. Until it does, it still counts as
 * showing: otherwise the app would take down the summary, and cancelling a
 * summary takes the notifications queued under it down too.
 */
class Settling<T>(
    /** How long, in [clock]'s milliseconds, a post may take to be listed. */
    private val window: Long,
    private val clock: () -> Long,
) {
    private val posts = HashMap<String, Pair<T, Long>>()

    /** [tag] was posted now, as [post]. */
    fun posted(tag: String, post: T) {
        posts[tag] = post to clock()
    }

    /** [tag] was taken down: it no longer shows, listed or not. */
    fun gone(tag: String) {
        posts.remove(tag)
    }

    fun clear() = posts.clear()

    /** What was posted within the window, by tag. */
    fun current(): Map<String, T> {
        val now = clock()
        posts.values.removeAll { (_, at) -> now - at >= window }
        return posts.mapValues { it.value.first }
    }
}
