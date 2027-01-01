package dev.cagents.mobile.android.ui

import dev.cagents.mobile.protocol.AccountState
import dev.cagents.mobile.protocol.AccountUsage
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertNull

class UsageScreenDetailTest {
    @Test
    fun unavailableAccountsWithoutDetailExplainWhatHappened() {
        assertEquals(
            "Couldn't read usage on desk.",
            accountDetail(AccountUsage("Work", state = AccountState.Unavailable), "desk"),
        )
        assertEquals(
            "Couldn't read usage on desk.",
            accountDetail(AccountUsage("Work", state = AccountState.Unavailable, detail = "   "), "desk"),
        )
        assertEquals(
            "Rate limit probe timed out",
            accountDetail(AccountUsage("Work", state = AccountState.Unavailable, detail = "Rate limit probe timed out"), "desk"),
        )
    }

    @Test
    fun signedOutAndOkAccountsUseExpectedDetails() {
        assertEquals(
            "Sign in again on desk.",
            accountDetail(AccountUsage("Work", state = AccountState.SignedOut), "desk"),
        )
        assertNull(accountDetail(AccountUsage("Work", state = AccountState.Ok), "desk"))
        assertNull(accountDetail(AccountUsage("Work", state = AccountState.Unread), "desk"))
    }
}
