package dev.cagents.mobile.client

import dev.cagents.mobile.protocol.ErrorCode

/**
 * The idempotency key a message to go on with a saved conversation is sent
 * under. Sent again after its answer was lost, or after a refusal, it keeps
 * its key, so the computer answers for the agent it may have started then.
 * Once an agent started, or failed to, the next message is another start,
 * the same words included.
 */
class ResumeKey(private val newKey: () -> String) {
    private data class Held(val conversation: String, val prompt: String, val key: String)

    private var held: Held? = null

    /** Runs [send] with the key for going on with [conversation] from [prompt]. */
    suspend fun <T> under(conversation: String, prompt: String, send: suspend (key: String) -> T): T {
        val attempt = held?.takeIf { it.conversation == conversation && it.prompt == prompt }
            ?: Held(conversation, prompt, newKey()).also { held = it }
        val answer = try {
            send(attempt.key)
        } catch (e: RequestFailed) {
            if (e.code == ErrorCode.StartFailed) held = null
            throw e
        }
        held = null
        return answer
    }
}
