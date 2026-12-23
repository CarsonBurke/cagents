package dev.cagents.mobile.client

import dev.cagents.mobile.protocol.AccountProvider
import dev.cagents.mobile.protocol.AccountState
import dev.cagents.mobile.protocol.AccountUsage
import dev.cagents.mobile.protocol.LimitWait
import dev.cagents.mobile.protocol.LimitWaitChange
import dev.cagents.mobile.protocol.LimitWaitState
import dev.cagents.mobile.protocol.Session
import dev.cagents.mobile.protocol.UsageWindow

// How accounts and usage limits read, in the desktop's words.

/** "Out of usage until 18:00", or without the time while it isn't known; [clock] says when it no longer holds. */
fun outOfUsage(until: Long?, clock: LocalClock): String = when {
    until == null -> "Out of usage"
    clock.passed(until) -> "Usage is due back"
    else -> "Out of usage until ${clock.moment(until)}"
}

/** What stopped [session]'s agent, when a usage limit did, in place of the provider's own words. */
fun limitHeadline(session: Session, clock: LocalClock): String? = session.limit?.let { outOfUsage(it.resetsAt, clock) }

/** The problem [session] reports, in a line: when its usage is back, else what its provider said. */
fun problemText(session: Session, clock: LocalClock): String? =
    session.failure?.takeIf { it.isNotBlank() }?.let { limitHeadline(session, clock) ?: it }

/** What the provider said of a limit whose reset the computer couldn't make a moment of. */
fun limitDetail(session: Session): String? = session.limit?.takeIf { it.resetsAt == null }?.reset?.let { reset ->
    "${session.providerLabel ?: "Its provider"} said it resets $reset."
}

/** What one account's state says that its limits don't; null when they say it all. */
fun accountStatus(account: AccountUsage, provider: AccountProvider, clock: LocalClock): String? = when (account.state) {
    AccountState.SignedOut -> "Signed out"
    AccountState.Unavailable -> "Unavailable"
    AccountState.Unread -> "Not read yet"
    AccountState.Limited -> if (provider.unreported) "No allowance" else outOfUsage(account.backAt, clock)
    AccountState.Ok -> when {
        account.windows.isNotEmpty() -> null
        provider.unreported -> "Usage not reported"
        else -> "No limits"
    }
    AccountState.Unknown -> "Update this app to see how it stands"
}

/** Whether [window] has reset since the account was read at [observedAt], so that what was left then no longer holds. */
fun refilled(window: UsageWindow, observedAt: Long?, clock: LocalClock): Boolean {
    val resets = window.resetsAt ?: return window.refilled
    return window.refilled || (clock.passed(resets) && observedAt != null && observedAt < resets)
}

/** What is left of [window]. */
fun windowLeft(window: UsageWindow, observedAt: Long?, clock: LocalClock): String =
    if (refilled(window, observedAt, clock)) "Refilled" else "${window.leftPercent.coerceIn(0, 100)}% left"

/** When [window] resets: how long until then within a day, after that the moment; null when it isn't known. */
fun windowReset(window: UsageWindow, observedAt: Long?, clock: LocalClock): String? {
    if (refilled(window, observedAt, clock)) return "since the last check"
    val resets = window.resetsAt?.takeUnless(clock::passed) ?: return null
    return if (resets - clock.now < DAY_MS) {
        "resets in ${clock.remaining(resets)}, at ${clock.moment(resets)}"
    } else {
        "resets ${clock.moment(resets)}"
    }
}

/** What a chat's notice offers: [label] on the button that asks for [change]. */
data class LimitOffer(val label: String, val change: LimitWaitChange)

/** What a chat that ran out of usage says above its composer, and what can be done about it, the main one first. */
data class LimitNotice(val text: String, val offers: List<LimitOffer>)

/**
 * What [wait] says, of [provider]'s accounts. [allowed] is whether this
 * phone may change how it goes on, and so is told of the accounts.
 */
fun limitNotice(wait: LimitWait, provider: String, allowed: Boolean, clock: LocalClock): LimitNotice {
    val until = wait.until
    val back = wait.back || (until != null && clock.passed(until))
    val moment = until?.let(clock::inSentence)
    val out = when {
        wait.own -> "${wait.account ?: "This conversation’s account"} is out of usage."
        wait.ready.isNotEmpty() -> "This conversation ran out of usage. ${listed(wait.ready, "and")} ${if (wait.ready.size == 1) "has" else "have"} usage left."
        // Without the accounts' names it isn't known whether one has room.
        !allowed -> "This conversation ran out of usage."
        else -> "Every $provider account is out of usage."
    }
    val carryOn = wait.ready.singleOrNull()?.takeUnless { wait.own }?.let { "Carry on with $it" }
    fun start(label: String) = LimitOffer(carryOn ?: label, LimitWaitChange.Start)
    val stop = LimitOffer("Don’t continue", LimitWaitChange.Stop)
    val (text, offers) = when (wait.state) {
        LimitWaitState.Waiting -> if (back) {
            "Usage is due back. Continues by itself in a moment." to listOf(start("Start now"), stop)
        } else {
            val goesOn = when {
                moment != null && wait.account != null && !wait.own -> "Continues by itself $moment, when ${wait.account} resets."
                moment != null -> "Continues by itself $moment, when it resets."
                wait.own -> "When it resets isn’t known, so cagents checks now and then and continues by itself once it has usage again."
                else -> "When one resets isn’t known, so cagents checks now and then and continues by itself once one has usage again."
            }
            "$out $goesOn" to listOf(start("Try now"), stop)
        }
        LimitWaitState.Ended -> if (back) {
            "Usage is due back. This conversation stays stopped until you start it." to listOf(start("Start now"))
        } else {
            val again = LimitOffer("Continue by itself again", LimitWaitChange.Again)
            val resets = moment?.takeIf { wait.ready.isEmpty() }?.let { " Usage resets $it." }.orEmpty()
            "$out$resets This conversation won’t continue by itself." to
                if (wait.ready.isEmpty() || wait.own) listOf(again) else listOf(start("Start now"), again)
        }
        LimitWaitState.Overdue -> {
            val since = moment?.let { "Usage came back $it" } ?: "Usage has been back for more than a day"
            "$since, so this conversation waits for you to start it." to listOf(start("Start now"))
        }
        LimitWaitState.Unsure ->
            "cagents can’t tell whether this conversation was already asked to continue. Look at its last messages before you start it." to
                listOf(start("Start now"))
        LimitWaitState.Unknown -> "This conversation ran out of usage. Look on your computer for how it goes on." to emptyList<LimitOffer>()
    }
    return LimitNotice(text, if (allowed) offers else emptyList())
}

/** What starting [title] now does, said before it is asked for; [unsure] when an earlier start may have been carried out. */
fun startWarning(wait: LimitWait, title: String, provider: String, unsure: Boolean = false): String {
    val chat = "“$title”"
    val place = when {
        wait.own -> "$chat goes on with ${wait.account ?: "its own account"}."
        wait.ready.size == 1 -> "$chat moves to ${wait.ready.single()}, and the same conversation goes on there."
        wait.ready.isEmpty() -> "cagents looks for a $provider account with usage left. If one has some, $chat goes on there."
        else -> "cagents picks an account with usage left: ${listed(wait.ready, "or")}. $chat moves there, and the same conversation goes on."
    }
    val asked = "Its agent is asked to finish what it was doing, which uses that account’s usage."
    val twice = "It may already have been asked to: look at its last messages first.".takeIf { unsure || wait.state == LimitWaitState.Unsure }
    return listOfNotNull(place, asked, twice).joinToString(" ")
}

/** [names] in a sentence: "Home", "Home or Work", "Home, Side or Work". */
private fun listed(names: List<String>, last: String): String =
    if (names.size < 2) names.joinToString() else "${names.dropLast(1).joinToString()} $last ${names.last()}"

private const val DAY_MS = 24 * 60 * 60 * 1_000L
