package dev.cagents.mobile.android

import androidx.compose.runtime.saveable.SaverScope
import dev.cagents.mobile.android.data.ConnectionSettings
import dev.cagents.mobile.android.ui.ConnectionForm
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertTrue

class ConnectionFormTest {
    private val byHand = ConnectionSettings(hosts = listOf("10.0.2.2"), port = 2222, user = "old")
    private val paired = ConnectionSettings(hosts = listOf("192.168.1.20", "workstation.local"), user = "me", name = "workstation")

    @Test
    fun theFieldsFollowAComputerPairedWhileTheyWereOpen() {
        val edited = ConnectionForm.of(byHand).copy(user = "olde")

        val shown = edited.following(paired)

        assertEquals("192.168.1.20, workstation.local", shown.host)
        assertEquals("me", shown.user)
        assertEquals("22", shown.port)
        // Saving now would keep the paired computer rather than restore the old one.
        assertFalse(shown.changed)
        assertEquals(paired.copy(name = ""), shown.draft)
    }

    @Test
    fun editsStayWhileTheSavedConnectionIsTheSame() {
        val edited = ConnectionForm.of(byHand).copy(host = "10.0.2.3")

        assertEquals(edited, edited.following(byHand.copy()))
        assertTrue(edited.changed)
    }

    @Test
    fun aPairedComputersKeyIsVouchedForOnlyAtItsOwnAddresses() {
        val form = ConnectionForm.of(paired)

        assertTrue(form.copy(port = "2200").draft.paired)
        assertFalse(form.copy(host = "10.0.0.9").draft.paired)
    }

    @Test
    fun aSavedComputersFieldsAreUnchangedUntilEdited() {
        val saved = paired.copy(key = "workstation", hostKeys = mapOf("ssh-ed25519" to "SHA256:one"), ownPins = true, byCode = true)
        val form = ConnectionForm.of(saved)
        assertFalse(form.changed)
        val edited = form.copy(user = "you")
        assertTrue(edited.changed)
        // A key learned meanwhile keeps the edits; another computer doesn't.
        assertEquals(edited, edited.following(saved.copy(hostKeys = saved.hostKeys + ("ecdsa" to "SHA256:two"))))
        assertEquals(edited, edited.following(saved.copy(reachedAt = "workstation.local")))
        assertFalse(edited.following(saved.copy(key = "studio")).changed)
    }

    @Test
    fun theFieldsSurviveTheActivity() {
        val edited = ConnectionForm.of(paired.copy(key = "workstation", ownPins = true)).copy(user = "you")
        val kept = with(ConnectionForm.Saver) { SaverScope { true }.save(edited) }
        assertEquals(edited, ConnectionForm.Saver.restore(kept!!))
    }

    @Test
    fun spacesAroundTheCommandAreNoChange() {
        assertFalse(ConnectionForm.of(paired).copy(command = " ${paired.command} ").changed)
        assertFalse(ConnectionForm.of(paired).advanced)
    }
}
