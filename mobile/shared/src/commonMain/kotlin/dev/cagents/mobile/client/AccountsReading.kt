package dev.cagents.mobile.client

import dev.cagents.mobile.protocol.AccountProvider
import dev.cagents.mobile.protocol.AccountState
import dev.cagents.mobile.protocol.AccountUsage
import dev.cagents.mobile.protocol.Accounts
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch

/** Where new agents of [provider] are to start: on [account], or, without one, where the computer picks. Chosen from the accounts of [revision]. */
data class DefaultChoice(val provider: AccountProvider, val account: AccountUsage?, val revision: Long)

/** What the person can choose for [provider], in the order it shows: null in place of an account leaves it to the computer. */
fun Accounts.defaultChoices(provider: AccountProvider): List<DefaultChoice> {
    val from = revision ?: return emptyList()
    // With one account there is nothing to choose between.
    if (provider.accounts.size < 2) return emptyList()
    val accounts = provider.accounts.filter { it.id != null && !it.default }.map { DefaultChoice(provider, it, from) }
    return listOfNotNull(DefaultChoice(provider, null, from).takeUnless { provider.automatic }) + accounts
}

/** What [choice] changed on [computer], said once it is made. */
fun defaultMade(choice: DefaultChoice, computer: String, clock: LocalClock): String {
    val provider = choice.provider
    val account = choice.account
    val new = if (provider.shells) "New ${provider.label} chats, agents and shell terminals" else "New ${provider.label} chats and agents"
    if (account == null) return "$new on $computer each start with the account cagents picks."
    val change = "$new on $computer start with ${account.name}."
    return when (account.state) {
        AccountState.Limited -> {
            val back = account.backAt?.takeUnless(clock::passed)?.let { ", until ${clock.moment(it)}" }.orEmpty()
            "$change It is out of usage now$back, so they start with another account meanwhile."
        }
        AccountState.SignedOut -> "$change It is signed out now, so they start with another account until you sign in again on $computer."
        else -> change
    }
}

/**
 * The choice that puts back what this one replaced, by the accounts as they
 * are [now]. Null when that can't be done, or this one no longer holds, so
 * undoing it would replace another's. An account someone else has signed in
 * to since is not the one it was, though it keeps its ID.
 */
fun DefaultChoice.undone(now: Accounts): DefaultChoice? {
    val revision = now.revision ?: return null
    val current = now.providers.firstOrNull { it.id == provider.id } ?: return null
    val holds = if (account == null) current.automatic else !current.automatic && current.accounts.any { it.default && it.isStill(account) }
    if (!holds) return null
    if (provider.automatic) return DefaultChoice(current, null, revision)
    val before = provider.accounts.firstOrNull { it.default && it.id != null } ?: return null
    return current.accounts.firstOrNull { it.isStill(before) }?.let { DefaultChoice(current, it, revision) }
}

private fun AccountUsage.isStill(account: AccountUsage): Boolean = id == account.id && login == account.login

/** The computer's accounts as last read, and why the latest try to read them failed. */
data class AccountsShown(
    val accounts: Accounts? = null,
    val reading: Boolean = false,
    val failure: Exception? = null,
    /** The default the person chose, until the computer answers. */
    val choosing: DefaultChoice? = null,
)

/** Reads the computer's accounts, keeping the last answer while the next is awaited or fails, and chooses the default ones. */
class AccountsReading(
    private val scope: CoroutineScope,
    private val decide: suspend (DefaultChoice) -> Accounts?,
    private val ask: suspend () -> Accounts,
) {
    private val _shown = MutableStateFlow(AccountsShown())
    val shown: StateFlow<AccountsShown> = _shown.asStateFlow()

    private var asking: Job? = null

    fun read() {
        // What the person chose is answered before anything else, with the accounts as they then are.
        if (_shown.value.choosing != null) return
        asking?.cancel()
        _shown.update { it.copy(reading = true) }
        asking = scope.launch {
            _shown.value = try {
                AccountsShown(ask())
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                AccountsShown(_shown.value.accounts, failure = e)
            }
        }
    }

    /**
     * Makes [choice], and throws why it wasn't made or may not have been;
     * false when another is under way, which it leaves alone. It is asked for
     * once: after a lost answer the accounts are read again, which shows what
     * became of it.
     */
    suspend fun choose(choice: DefaultChoice): Boolean {
        if (_shown.value.choosing != null) return false
        asking?.cancel()
        _shown.update { it.copy(reading = false, choosing = choice) }
        val now = try {
            decide(choice)
        } catch (e: Exception) {
            _shown.update { it.copy(choosing = null) }
            if (e !is CancellationException) read()
            throw e
        }
        _shown.update { if (now != null) AccountsShown(now) else it.copy(choosing = null) }
        if (now == null) read()
        return true
    }
}
