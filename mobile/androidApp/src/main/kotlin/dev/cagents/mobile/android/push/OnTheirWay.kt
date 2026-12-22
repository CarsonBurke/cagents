package dev.cagents.mobile.android.push

/**
 * The answers given in notifications that are on their way to the computer,
 * at most one under each notification's tag, with the notification that says
 * so: it is kept to say how the answer went even if the person swipes it away
 * meanwhile.
 */
class OnTheirWay<T : Any> {
    private class Given<T>(val token: String, var notification: T?)

    private val given = HashMap<String, Given<T>>()

    /** Whether an answer to the request [token] is on its way. */
    fun has(tag: String, token: String): Boolean = given[tag]?.token == token

    /**
     * An answer to the request [token] is on its way, and [notification]
     * says so. False, changing nothing, when one already was: the first
     * answer is the one the computer gets.
     */
    fun begin(tag: String, token: String, notification: T?): Boolean {
        if (has(tag, token)) return false
        given[tag] = Given(token, notification)
        return true
    }

    /**
     * The app took the notification down, having shown the person the
     * request itself or seen it gone: there is nothing left to tell them.
     */
    fun takenDown(tag: String) {
        given[tag]?.notification = null
    }

    /** Every notification was taken down for good; none says how its answer went. */
    fun clear() = given.clear()

    /** The answer to the request [token] is no longer on its way. What to say how it went in, if anything. */
    fun end(tag: String, token: String): T? = if (has(tag, token)) given.remove(tag)?.notification else null
}
