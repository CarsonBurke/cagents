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
