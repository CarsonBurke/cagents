package dev.cagents.mobile.client

import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.PullRequestState
import dev.cagents.mobile.protocol.ReviewState
import dev.cagents.mobile.protocol.WorkDone
import dev.cagents.mobile.protocol.WorkItem
import dev.cagents.mobile.protocol.WorkNext
import dev.cagents.mobile.protocol.WorkPullRequest
import kotlinx.coroutines.CancellationException

/** A step that finishes a branch, in the order they are taken. */
enum class WorkStep { Commit, Push, OpenPullRequest }

/** The steps that can be taken now. */
val WorkNext.steps: List<WorkStep>
    get() = listOfNotNull(
        WorkStep.Commit.takeIf { commit != null },
        WorkStep.Push.takeIf { push != null },
        WorkStep.OpenPullRequest.takeIf { pullRequest != null },
    )

/** What can be done next with an item, and how the step the person took stands. */
data class WorkSteps(
    /** Null until it is read, and once an answer was lost. */
    val next: WorkNext? = null,
    val taking: WorkStep? = null,
    /** Why the last step wasn't taken, or may not have been. */
    val problem: StepProblem? = null,
)

/** Why [step] wasn't taken; or, its answer [lost], that it may have been. */
data class StepProblem(val step: WorkStep, val text: String, val lost: Boolean = false)

/**
 * Takes a [step] by [call], then reads what can be done next, whatever came of
 * it: refused because the work changed, the person is shown it as it is now,
 * and after a lost answer a step no longer offered was taken. [show] is given
 * how it stands on the way. Returns what was done, null when nothing was or it
 * isn't known.
 */
suspend fun takeStep(
    step: WorkStep,
    call: Call,
    held: WorkSteps,
    take: suspend (Call) -> WorkDone,
    readNext: suspend () -> WorkNext,
    explain: (Exception) -> StepProblem,
    show: (WorkSteps) -> Unit,
): WorkDone? {
    show(held.copy(taking = step, problem = null))
    var problem: StepProblem? = null
    val done = try {
        take(call)
    } catch (e: CancellationException) {
        throw e
    } catch (e: Exception) {
        problem = explain(e)
        null
    }
    val next = try {
        readNext()
    } catch (e: CancellationException) {
        throw e
    } catch (_: Exception) {
        null
    }
    show(WorkSteps(next, problem = problem))
    return done
}

/** Whether nothing is left to do with an open pull request but merge it, as far as the list says. */
val WorkPullRequest.ready: Boolean
    get() = state == PullRequestState.Open && !draft && !conflicts &&
        checks.let { it == null || it.failed == 0 && it.pending == 0 && it.cancelled == 0 } &&
        (review == null || review == ReviewState.Approved)

/** Whether an open pull request can't go on until someone changes it, as far as the list says. */
private val WorkPullRequest.stopped: Boolean
    get() = !draft && (conflicts || review == ReviewState.ChangesRequested || checks.let { it != null && it.failed > 0 })

/** Who a pull request waits on, in the order a list shows them. */
enum class WaitsOn { You, Agent, Others }

/**
 * Who the item's open pull request waits on. [agent] is the most pressing
 * state of the agents at work in its checkout.
 *
 * The person: when its agent asks them something, when its problems came back
 * to them or nobody has them, or when nothing is left to do but merge it. Its
 * agent: while it works on it or has its problems. Others: checks and
 * reviewers, or it is still a draft.
 */
fun waitsOn(item: WorkItem, agent: RowState?): WaitsOn {
    val pullRequest = item.pullRequest
    if (pullRequest == null || pullRequest.state != PullRequestState.Open) return WaitsOn.Others
    return when {
        agent != null && agent != RowState.Working -> WaitsOn.You
        agent == RowState.Working -> WaitsOn.Agent
        item.sentBack?.needsYou == true -> WaitsOn.You
        item.sentBack != null -> WaitsOn.Agent
        pullRequest.ready || pullRequest.stopped -> WaitsOn.You
        else -> WaitsOn.Others
    }
}
