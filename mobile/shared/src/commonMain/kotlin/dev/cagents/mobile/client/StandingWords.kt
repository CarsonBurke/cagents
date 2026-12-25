package dev.cagents.mobile.client

import dev.cagents.mobile.protocol.Activity
import dev.cagents.mobile.protocol.AgentStanding
import dev.cagents.mobile.protocol.Session

/**
 * What an agent is doing where its [Activity] alone would mislead, in the
 * desktop's words; null where the activity says it all. [background] is the
 * computer's own sentence for what goes on without the agent, which a computer
 * from before [AgentStanding] sends too.
 */
fun standingText(standing: AgentStanding?, background: String?): String? = when (standing) {
    AgentStanding.Starting -> "Starting"
    AgentStanding.Stopping -> "Stopping"
    AgentStanding.Limited -> "Out of usage"
    AgentStanding.Failed -> "Failed"
    AgentStanding.Crashed -> "Crashed"
    AgentStanding.CutOff -> "Cut off"
    AgentStanding.NotConnected -> "Not connected"
    AgentStanding.Background, AgentStanding.LeftRunning -> background ?: "Running something in the background"
    AgentStanding.Scheduled -> background ?: "Runs again by itself"
    AgentStanding.Unknown, null -> background
}?.takeIf { it.isNotBlank() }

/** Whether the agent does nothing itself while something it left running goes on. */
fun inBackground(activity: Activity, standing: AgentStanding?, background: String?): Boolean = when (standing) {
    AgentStanding.Background, AgentStanding.LeftRunning -> true
    // An older computer says so only by the sentence, which an idle one also has when it is due to run again.
    AgentStanding.Unknown, null -> activity == Activity.Working && !background.isNullOrBlank()
    else -> false
}

/** Whether it is at work: one that a usage limit stopped isn't, though its subagents go on. */
val Session.atWork: Boolean get() = !exited && activity == Activity.Working && standing != AgentStanding.Limited

/** Whether its last run went wrong, as the computer says it, and it wasn't tried again since. */
internal val Session.wentWrong: Boolean
    get() = standing == AgentStanding.Failed || standing == AgentStanding.Crashed || standing == AgentStanding.CutOff
