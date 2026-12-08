package dev.cagents.mobile.android.push

/** What the agents' notifications show on a secure lock screen. */
enum class LockScreenContent {
    /** Android's lock-screen setting decides: the full text, or only "An agent needs you". */
    AsSystemDecides,

    /** Only "An agent needs you", whatever that setting says, until the phone is unlocked. */
    NeedsYouOnly;

    companion object {
        /**
         * Someone who locks cagents itself doesn't want what an agent asks
         * read off the lock screen, so the app lock keeps it off whatever
         * Android's setting says.
         */
        fun of(appLockOn: Boolean): LockScreenContent = if (appLockOn) NeedsYouOnly else AsSystemDecides
    }
}

/**
 * What goes with a computer's agents' notifications: the summary a bundle
 * of them collapses to, titled [summary], and under the app lock the public
 * notice a secure lock screen shows instead of them. Neither outlives the
 * agents' notifications.
 */
data class AgentsChrome(val summary: String?, val notice: Boolean) {
    companion object {
        const val NEEDS_YOU = "An agent needs you"

        /** For [showing] agents' notifications under [content]. */
        fun of(showing: Int, content: LockScreenContent): AgentsChrome = when {
            showing <= 0 -> AgentsChrome(summary = null, notice = false)
            else -> AgentsChrome(
                summary = if (showing == 1) NEEDS_YOU else "$showing agents need you",
                notice = content == LockScreenContent.NeedsYouOnly,
            )
        }
    }
}
