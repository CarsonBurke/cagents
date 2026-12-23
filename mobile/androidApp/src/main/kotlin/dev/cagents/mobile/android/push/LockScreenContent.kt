package dev.cagents.mobile.android.push

import android.app.Notification

/** What the app's notifications show on a secure lock screen, each with the [visibility] Android knows it by. */
enum class LockScreenContent(val visibility: Int) {
    /** Android's lock-screen setting decides: the full text, or only "An agent needs you". */
    AsSystemDecides(Notification.VISIBILITY_PRIVATE),

    /**
     * Nothing, whatever that setting says, until the phone is unlocked:
     * only a [LockedNotice] shows there.
     */
    NeedsYouOnly(Notification.VISIBILITY_SECRET);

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
 * All a secure lock screen says of a computer's agents under the app lock:
 * which computer, and that an agent there needs the person. Never what it
 * asks, its chat or its project, and it offers no answers.
 */
data class LockedNotice(val title: String, val text: String?) {
    companion object {
        const val NEEDS_ANSWER = "An agent needs an answer"

        /** For the computer called [computer], where an agent [asks] something, or else only failed. */
        fun of(computer: String?, asks: Boolean): LockedNotice {
            val says = if (asks) NEEDS_ANSWER else AgentsChrome.NEEDS_YOU
            return if (computer == null) LockedNotice(says, null) else LockedNotice(computer, says)
        }
    }
}

/**
 * What goes with a computer's agents' notifications: the summary a bundle
 * of them collapses to, titled [summary], and under the app lock the public
 * notice a secure lock screen shows instead of them, until the app is
 * opened. Neither outlives the agents' notifications.
 */
data class AgentsChrome(val summary: String?, val notice: Boolean) {
    companion object {
        const val NEEDS_YOU = "An agent needs you"

        /** For [showing] agents' notifications under [content], [unseen] of them posted since the app was last open. */
        fun of(showing: Int, unseen: Int, content: LockScreenContent): AgentsChrome = when {
            showing <= 0 -> AgentsChrome(summary = null, notice = false)
            else -> AgentsChrome(
                summary = if (showing == 1) NEEDS_YOU else "$showing agents need you",
                notice = unseen > 0 && content == LockScreenContent.NeedsYouOnly,
            )
        }
    }
}
