package dev.cagents.mobile.android.ui

import dev.cagents.mobile.client.MergeQuestion
import dev.cagents.mobile.protocol.MergeOffer
import kotlin.test.Test
import kotlin.test.assertEquals

class MergeSheetTest {
    private val offer = MergeOffer(number = 12)

    @Test
    fun `a merge whose sheet was closed says how it ended`() {
        assertEquals("#12 wasn't merged. Checks are failing.", mergeUnseen(MergeQuestion(offer = offer, problem = "Checks are failing.")))
        assertEquals("#12 wasn't merged.", mergeUnseen(MergeQuestion(offer = offer)))
        assertEquals("#12 may have merged: the answer was lost.", mergeUnseen(MergeQuestion(offer = offer, problem = "Lost.", lost = true)))
        assertEquals("#12 is merged.", mergeUnseen(MergeQuestion(offer = offer.copy(merged = true))))
    }
}
