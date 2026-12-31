package dev.cagents.mobile.android.ui

import android.content.Context
import android.text.format.DateFormat
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyListScope
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.ArrowBack
import androidx.compose.material.icons.outlined.DataUsage
import androidx.compose.material.icons.outlined.Refresh
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.LocalContentColor
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedCard
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.pulltorefresh.PullToRefreshBox
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.cagents.mobile.client.ConnectionState
import dev.cagents.mobile.client.DefaultChoice
import dev.cagents.mobile.client.LocalClock
import dev.cagents.mobile.client.accountStatus
import dev.cagents.mobile.client.defaultChoices
import dev.cagents.mobile.client.pairAgainToSeeUsage
import dev.cagents.mobile.client.refilled
import dev.cagents.mobile.client.usageHint
import dev.cagents.mobile.client.windowLeft
import dev.cagents.mobile.client.windowReset
import dev.cagents.mobile.protocol.AccountProvider
import dev.cagents.mobile.protocol.AccountState
import dev.cagents.mobile.protocol.AccountUsage
import dev.cagents.mobile.protocol.UsageWindow
import java.util.TimeZone
import kotlin.time.Duration.Companion.milliseconds

/** Moments as this phone's zone and way of writing time show them at [now], on the computer's clock. */
internal fun localClock(context: Context, now: Long): LocalClock =
    LocalClock(now, DateFormat.is24HourFormat(context)) { TimeZone.getDefault().getOffset(it) }

/** [localClock], kept current to the minute, by a computer's clock [ahead] of the phone's. */
@Composable
internal fun rememberLocalClock(ahead: Long = LocalClockAhead.current): LocalClock {
    val context = LocalContext.current
    val now = rememberNow() + ahead
    return remember(context, now) { localClock(context, now) }
}

/**
 * What each of the computer's accounts has left and when that resets, as the
 * computer last read it: looking here asks no provider.
 */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun UsageScreen(vm: MainViewModel, snackbar: SnackbarHostState, onBack: () -> Unit, onSettings: () -> Unit) {
    val link by vm.link.collectAsStateWithLifecycle()
    val computer by vm.name.collectAsStateWithLifecycle()
    val reading = vm.accountsReading
    val shown by reading.shown.collectAsStateWithLifecycle()
    val clock = rememberLocalClock(link.clockAhead)
    val readable = link.usage && link.startWork
    // The computer keeps its readings current, so they are looked at again while they show.
    LaunchedEffect(reading, readable, link.live, clock) { if (readable && link.live) reading.read() }
    val accounts = shown.accounts.takeIf { readable || !link.live }
    val choosable = accounts.takeIf { link.accountDefault }
    val choosing = shown.choosing
    val choosesNow = link.live && choosing == null
    var pulling by remember { mutableStateOf(false) }
    LaunchedEffect(pulling, shown.reading) { if (!shown.reading) pulling = false }

    Scaffold(
        snackbarHost = { SnackbarHost(snackbar) },
        topBar = {
            Column {
                TopAppBar(
                    navigationIcon = { IconButton(onClick = onBack) { Icon(Icons.AutoMirrored.Outlined.ArrowBack, "Back") } },
                    title = {
                        Column {
                            Text("Usage", maxLines = 1, overflow = TextOverflow.Ellipsis)
                            Text(
                                "On $computer",
                                style = MaterialTheme.typography.labelMedium,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                            )
                        }
                    },
                    actions = {
                        if (readable) {
                            IconButton(
                                onClick = reading::read,
                                enabled = link.live && !shown.reading && choosing == null,
                            ) { Icon(Icons.Outlined.Refresh, "Refresh usage") }
                        }
                    },
                )
                ConnectionBanner(
                    connection = link.connection,
                    hasData = accounts != null,
                    live = link.live,
                    lastHeard = link.lastHeard,
                    computer = computer,
                    onRetry = vm::retryNow,
                    onSettings = onSettings,
                    onReviewHostKey = vm::reviewHostKey,
                )
                if (accounts != null) {
                    Box(Modifier.fillMaxWidth().clearOfSides().heightIn(min = 4.dp)) {
                        if (shown.reading && !pulling) LinearProgressIndicator(Modifier.fillMaxWidth())
                    }
                }
            }
        },
    ) { padding ->
        when {
            accounts != null && accounts.providers.isNotEmpty() -> PullToRefreshBox(
                isRefreshing = pulling && shown.reading,
                onRefresh = {
                    if (readable && link.live && choosing == null) {
                        pulling = true
                        reading.read()
                    }
                },
                modifier = Modifier.fillMaxSize().padding(top = padding.calculateTopPadding()),
            ) {
                LazyColumn(
                    contentPadding = PaddingValues(bottom = padding.calculateBottomPadding() + 16.dp),
                    horizontalAlignment = Alignment.CenterHorizontally,
                    modifier = Modifier.fillMaxSize(),
                ) {
                    shown.failure?.let { failure ->
                        item(key = "failure") { UsageProblem(vm.explainReading(failure), reading::read) }
                    }
                    accounts.providers.forEach { provider ->
                        val choices = choosable?.defaultChoices(provider).orEmpty()
                        providerAccounts(provider, computer, clock) { account ->
                            choices.firstOrNull { it.account == account }?.let { choice ->
                                ChooseDefault(choice, choosing, enabled = choosesNow) { vm.chooseDefault(choice, clock) }
                            }
                        }
                    }
                }
            }
            accounts != null -> EmptyState(
                Icons.Outlined.DataUsage,
                "No accounts yet",
                "Accounts you add on $computer appear here with what they have left.",
                Modifier.padding(padding),
            )
            link.live && !link.usage -> EmptyState(Icons.Outlined.DataUsage, "Usage isn't available", usageHint(computer), Modifier.padding(padding))
            link.live && !link.startWork -> EmptyState(
                Icons.Outlined.DataUsage,
                "Usage isn't shown to this phone",
                if (link.startWorkWithheld) pairAgainToSeeUsage(computer) else "It names your accounts, and $computer only shows those to a phone that may start agents.",
                Modifier.padding(padding),
            )
            shown.failure != null && link.live -> EmptyState(
                Icons.Outlined.DataUsage,
                "Usage couldn't be read",
                shown.failure?.let(vm::explainReading).orEmpty(),
                Modifier.padding(padding),
                action = { TextButton(onClick = reading::read) { Text("Try again") } },
            )
            // Once something has gone wrong, the banner says what and what to do.
            link.live || link.connection == ConnectionState.Connected -> Box(Modifier.fillMaxSize().padding(padding), Alignment.Center) {
                CircularProgressIndicator(Modifier.semantics { contentDescription = "Reading usage" })
            }
            else -> EmptyState(
                Icons.Outlined.DataUsage,
                "Not connected",
                "Usage shows once $computer is connected.",
                Modifier.padding(padding),
            )
        }
    }
}

/** [choose] offers to start new agents on an account, or, for null, where the computer picks. */
private fun LazyListScope.providerAccounts(
    provider: AccountProvider,
    computer: String,
    clock: LocalClock,
    choose: @Composable (AccountUsage?) -> Unit,
) {
    item(key = "provider/${provider.id}", contentType = "provider") {
        Column(Modifier.widthIn(max = MEASURE).fillMaxWidth().clearOfSides().padding(start = 16.dp, end = 16.dp, top = 16.dp, bottom = 4.dp)) {
            Row(
                Modifier.semantics(mergeDescendants = true) { heading() },
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                if (hasProviderMark(provider.id)) ProviderMark(provider.id, 18.dp)
                Text(provider.label, style = MaterialTheme.typography.titleSmall, color = MaterialTheme.colorScheme.primary)
            }
            if (provider.automatic && provider.accounts.size > 1) {
                Text(
                    "Auto: new work goes to the account with the most room.",
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
            choose(null)
        }
    }
    // Two accounts may have one name, so a name is no key.
    itemsIndexed(provider.accounts, key = { index, _ -> "account/${provider.id}/$index" }, contentType = { _, _ -> "account" }) { _, account ->
        AccountCard(account, provider, computer, clock) { choose(account) }
    }
}

/** Makes [choice] at a press; what it did is said once it is made, with a way back. */
@Composable
private fun ChooseDefault(choice: DefaultChoice, choosing: DefaultChoice?, enabled: Boolean, onChoose: () -> Unit) {
    val account = choice.account
    val under = choosing != null && choosing.provider.id == choice.provider.id && choosing.account?.id == account?.id
    val label = when {
        under -> "Saving…"
        account == null -> "Use Auto"
        else -> "Use for new chats"
    }
    TextButton(
        onClick = onChoose,
        enabled = enabled,
        // Each account has the same button, so it says whose it is.
        modifier = Modifier.heightIn(min = 48.dp).semantics {
            contentDescription = if (account == null) "$label for ${choice.provider.label}" else "$label: ${account.name}"
        },
    ) { Text(label) }
}

@Composable
private fun AccountCard(account: AccountUsage, provider: AccountProvider, computer: String, clock: LocalClock, choose: @Composable () -> Unit) {
    val muted = MaterialTheme.colorScheme.onSurfaceVariant
    OutlinedCard(Modifier.widthIn(max = MEASURE).fillMaxWidth().clearOfSides().padding(horizontal = 12.dp, vertical = 4.dp)) {
        Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Column(Modifier.semantics(mergeDescendants = true) {}, verticalArrangement = Arrangement.spacedBy(4.dp)) {
                FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp), itemVerticalAlignment = Alignment.CenterVertically) {
                    Text(account.name, style = MaterialTheme.typography.titleMedium, fontWeight = FontWeight.Medium)
                    if (account.default) Tag("Used for new chats")
                    account.plan?.let { Text(it, style = MaterialTheme.typography.bodyMedium, color = muted) }
                }
                accountStatus(account, provider, clock)?.let { status ->
                    Text(
                        status,
                        style = MaterialTheme.typography.bodyMedium,
                        color = when (account.state) {
                            AccountState.Limited, AccountState.SignedOut, AccountState.Unavailable -> MaterialTheme.colorScheme.error
                            else -> muted
                        },
                    )
                }
                accountDetail(account, computer)?.let { Text(it, style = MaterialTheme.typography.bodyMedium, color = muted) }
            }
            account.windows.forEach { WindowRow(it, account.observedAt, clock) }
            account.extra?.let { extra ->
                FlowRow(
                    Modifier.fillMaxWidth().semantics(mergeDescendants = true) {},
                    horizontalArrangement = Arrangement.SpaceBetween,
                ) {
                    Text("Extra usage", style = MaterialTheme.typography.bodyMedium)
                    Text(extra, style = MaterialTheme.typography.bodyMedium, color = muted)
                }
            }
            account.observedAt?.let { observed ->
                val updated = "Updated ${describeAge((clock.now - observed).coerceAtLeast(0).milliseconds)}"
                Text(
                    if (account.stale) "$updated, so this may have changed" else updated,
                    style = MaterialTheme.typography.bodySmall,
                    color = muted,
                )
            }
            choose()
        }
    }
}

/** One limit: what is left of it, as a bar too, and when it resets. */
@Composable
private fun WindowRow(window: UsageWindow, observedAt: Long?, clock: LocalClock) {
    val left = windowLeft(window, observedAt, clock)
    val reset = windowReset(window, observedAt, clock)
    val refilled = refilled(window, observedAt, clock)
    val out = window.leftPercent <= 0 && !refilled
    Column(
        // Read as one: the label, what is left and the reset are one fact.
        Modifier.clearAndSetSemantics { contentDescription = listOfNotNull(window.label, left, reset).joinToString(", ") },
        verticalArrangement = Arrangement.spacedBy(4.dp),
    ) {
        FlowRow(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween) {
            Text(window.label, style = MaterialTheme.typography.bodyMedium)
            Text(left, style = MaterialTheme.typography.bodyMedium, color = if (out) MaterialTheme.colorScheme.error else LocalContentColor.current)
        }
        LinearProgressIndicator(
            progress = { if (refilled) 1f else window.leftPercent.coerceIn(0, 100) / 100f },
            modifier = Modifier.fillMaxWidth(),
        )
        reset?.let {
            Text(it.replaceFirstChar(Char::uppercase), style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
    }
}

@Composable
private fun Tag(text: String) {
    Surface(
        color = MaterialTheme.colorScheme.secondaryContainer,
        contentColor = MaterialTheme.colorScheme.onSecondaryContainer,
        shape = RoundedCornerShape(6.dp),
    ) { Text(text, style = MaterialTheme.typography.labelMedium, modifier = Modifier.padding(horizontal = 6.dp, vertical = 2.dp)) }
}

/** Why what shows couldn't be read again. */
@Composable
private fun UsageProblem(message: String, onAgain: () -> Unit) {
    Surface(
        color = MaterialTheme.colorScheme.errorContainer,
        contentColor = MaterialTheme.colorScheme.onErrorContainer,
        shape = MaterialTheme.shapes.medium,
        modifier = Modifier.fillMaxWidth().clearOfSides().padding(horizontal = 16.dp, vertical = 8.dp),
    ) {
        Row(Modifier.heightIn(min = 48.dp).padding(start = 12.dp, end = 4.dp), verticalAlignment = Alignment.CenterVertically) {
            Text(message, style = MaterialTheme.typography.bodyMedium, modifier = Modifier.weight(1f).padding(vertical = 8.dp).semantics { liveRegion = LiveRegionMode.Polite })
            TextButton(onClick = onAgain) { Text("Try again", color = LocalContentColor.current) }
        }
    }
}

/** Why an account is signed out or unavailable, falling back to a clear note when the computer sent no detail. */
internal fun accountDetail(account: AccountUsage, computer: String): String? =
    account.detail?.takeIf { it.isNotBlank() } ?: when (account.state) {
        AccountState.SignedOut -> "Sign in again on $computer."
        AccountState.Unavailable -> "Couldn't read usage on $computer."
        else -> null
    }

/** How wide a card gets on a tablet, as Settings' form. */
private val MEASURE = 640.dp
