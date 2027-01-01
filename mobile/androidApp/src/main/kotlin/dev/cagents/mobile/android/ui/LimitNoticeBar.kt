package dev.cagents.mobile.android.ui

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.Schedule
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Icon
import androidx.compose.material3.LocalContentColor
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.cagents.mobile.client.LimitNotice
import dev.cagents.mobile.client.LimitWaits
import dev.cagents.mobile.client.limitNotice
import dev.cagents.mobile.client.limitUnsure
import dev.cagents.mobile.client.outOfUsage
import dev.cagents.mobile.client.pairAgainToStartWork
import dev.cagents.mobile.client.startWarning
import dev.cagents.mobile.client.waitingForUsage
import dev.cagents.mobile.protocol.Feature
import dev.cagents.mobile.protocol.LimitWaitChange
import kotlinx.coroutines.delay
import kotlin.time.Duration.Companion.minutes

/**
 * What a chat that ran out of usage waits for, above its composer or what is
 * in its place once it ended, and how to have it go on. The computer waits and acts; this asks how it stands while
 * the agent rests. Nothing shows for a chat no limit stopped.
 */
@Composable
internal fun LimitNoticeBar(
    vm: MainViewModel,
    waits: LimitWaits,
    view: ConversationView,
    /** What the person knows the chat as. */
    title: String,
    /** Whether the computer can be asked now. */
    live: Boolean,
    onUsage: () -> Unit,
) {
    val caps = view.capabilities
    val busy = view.conversation?.state?.busy == true
    val limit = view.limit
    val follows = caps.can(Feature.LimitWaits) && view.provider in LIMITED_PROVIDERS && !busy
    LaunchedEffect(waits, follows, live, limit) {
        if (!follows || !live) return@LaunchedEffect
        do {
            waits.read()
            delay(LOOKS_EVERY)
        } while (limit != null || waits.state.value.wait != null)
    }
    val state by waits.state.collectAsStateWithLifecycle()
    if (busy) return
    val link by vm.link.collectAsStateWithLifecycle()
    val clock = rememberLocalClock(link.clockAhead)
    val allowed = caps.can(Feature.StartWork)
    val provider = view.providerLabel ?: "provider"
    val wait = state.wait.takeIf { follows }
    val notice = when {
        state.starting && wait != null -> LimitNotice("This chat is about to go on.", emptyList())
        wait != null -> limitNotice(wait, provider, allowed, clock)
        // It isn't said how it goes on, as by an older cagents: only when its usage is back.
        limit != null && limit.resetsAt?.let(clock::passed) != true ->
            LimitNotice("${if (limit.goesOn) waitingForUsage(limit.resetsAt, clock) else outOfUsage(limit.resetsAt, clock)}.", emptyList())
        else -> return
    }
    val said = listOfNotNull(
        state.unsure?.let(::limitUnsure),
        state.refused?.let(vm::explainReading),
        notice.text,
        pairAgainToStartWork(caps.computer).takeIf { wait != null && view.startWorkWithheld },
    ).joinToString(" ")

    var confirming by rememberSaveable { mutableStateOf(false) }
    val start = notice.offers.firstOrNull { it.change == LimitWaitChange.Start }
    // Nothing left to start: it doesn't open by itself for a later limit.
    LaunchedEffect(start == null) { if (start == null) confirming = false }
    if (confirming && wait != null && start != null) {
        AlertDialog(
            onDismissRequest = { confirming = false },
            title = { Text("${start.label}?") },
            text = { Text(startWarning(wait, title, provider, state.unsure == LimitWaitChange.Start), Modifier.verticalScroll(rememberScrollState())) },
            confirmButton = {
                TextButton(
                    onClick = {
                        confirming = false
                        waits.change(LimitWaitChange.Start)
                    },
                    enabled = live && state.changing == null,
                ) { Text(start.label) }
            },
            dismissButton = { TextButton(onClick = { confirming = false }) { Text("Cancel") } },
        )
    }

    Surface(
        color = MaterialTheme.colorScheme.secondaryContainer,
        contentColor = MaterialTheme.colorScheme.onSecondaryContainer,
        shape = RoundedCornerShape(12.dp),
        modifier = Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 6.dp),
    ) {
        Column(Modifier.padding(start = 14.dp, end = 14.dp, top = 10.dp, bottom = 4.dp)) {
            Row(horizontalArrangement = Arrangement.spacedBy(10.dp)) {
                Icon(Icons.Outlined.Schedule, null, Modifier.padding(top = 2.dp).size(18.dp))
                Text(
                    said,
                    style = MaterialTheme.typography.bodyMedium,
                    modifier = Modifier.weight(1f).padding(bottom = 6.dp).semantics { liveRegion = LiveRegionMode.Polite },
                )
            }
            // It names the accounts, so only a phone told of them can look.
            val usage = allowed && caps.can(Feature.Usage)
            if (notice.offers.isNotEmpty() || usage) {
                FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp), itemVerticalAlignment = Alignment.CenterVertically) {
                    notice.offers.forEachIndexed { at, offer ->
                        val asking = state.changing == offer.change
                        val label = when {
                            !asking -> offer.label
                            offer.change == LimitWaitChange.Start -> "Starting…"
                            else -> "Saving…"
                        }
                        val press: () -> Unit = {
                            when (offer.change) {
                                // Said first: it sends work, on an account of the person's.
                                LimitWaitChange.Start -> confirming = true
                                LimitWaitChange.Stop, LimitWaitChange.Again -> waits.change(offer.change)
                            }
                        }
                        val enabled = live && state.changing == null
                        if (at == 0) {
                            OutlinedButton(onClick = press, enabled = enabled, modifier = Modifier.heightIn(min = 48.dp)) {
                                Text(label, color = LocalContentColor.current)
                            }
                        } else {
                            TextButton(onClick = press, enabled = enabled, modifier = Modifier.heightIn(min = 48.dp)) { Text(label) }
                        }
                    }
                    if (usage) TextButton(onClick = onUsage, modifier = Modifier.heightIn(min = 48.dp)) { Text("See usage") }
                }
            }
        }
    }
}

/** The providers whose chats the computer keeps waiting for usage. */
private val LIMITED_PROVIDERS = setOf("claude", "codex")

/** How often what it waits for is looked at again while it shows. */
private val LOOKS_EVERY = 1.minutes
