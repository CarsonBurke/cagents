package dev.cagents.mobile.android

import dev.cagents.mobile.android.push.PushFacts
import dev.cagents.mobile.android.push.PushPlan
import dev.cagents.mobile.android.push.PushStatus
import dev.cagents.mobile.android.push.PushStep
import dev.cagents.mobile.android.push.Receipt
import dev.cagents.mobile.android.push.Refusal
import dev.cagents.mobile.android.push.Subscription
import dev.cagents.mobile.protocol.ErrorCode
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNull
import kotlin.test.assertTrue

class PushPlanTest {
    private val ready = Subscription("pc", "key", "https://push.example/1", "p256dh", "auth")

    private val on = PushFacts(
        enabled = true,
        allowed = true,
        instance = "pc",
        vapid = "key",
        subscription = null,
        unavailable = false,
        challenge = "c1",
        registeredOn = null,
        fingerprint = "SHA256:phone",
        receipt = null,
    )

    @Test
    fun turningOnSubscribesForTheComputersKey() {
        assertEquals(PushStep.Subscribe("pc", "key"), PushPlan.next(on))
        assertEquals(PushStatus.TurningOn, PushPlan.status(on))
    }

    @Test
    fun theComputerHearsOfTheEndpointOnceItIsReady() {
        assertNull(PushPlan.next(on.copy(subscription = Subscription("pc", "key"))))
        assertEquals(PushStep.Register(ready, "SHA256:phone", "c1"), PushPlan.next(on.copy(subscription = ready)))
        // On only once the computer has taken it, not when the distributor has made it.
        assertEquals(PushStatus.TurningOn, PushPlan.status(on.copy(subscription = ready)))
        assertEquals(PushStatus.On, PushPlan.status(on.copy(subscription = ready, receipt = ready.receipt("SHA256:phone"))))
    }

    @Test
    fun aRefusedRegistrationSaysSoRatherThanOn() {
        val refused = on.copy(subscription = ready, refusal = Refusal.NotPaired)
        assertEquals(PushStatus.Refused, PushPlan.status(refused))
        assertEquals(PushStatus.Refused, PushPlan.status(refused.copy(receipt = ready.receipt("SHA256:phone"))))
        assertEquals(PushStatus.Off, PushPlan.status(refused.copy(enabled = false)))
    }

    @Test
    fun onlyAnUnknownPhoneOrKeyAsksToPairAgain() {
        assertEquals(Refusal.NotPaired, PushPlan.refusal(ErrorCode.NotFound))
        assertEquals(Refusal.NotPaired, PushPlan.refusal(ErrorCode.NotAllowed))
        for (code in listOf(ErrorCode.Unavailable, ErrorCode.Internal, ErrorCode.Unknown)) {
            assertEquals(Refusal.Failed, PushPlan.refusal(code), code.name)
        }
        assertEquals(PushStatus.Failed, PushPlan.status(on.copy(subscription = ready, refusal = Refusal.Failed)))
    }

    @Test
    fun anEndpointTheComputerWontSendToSaysSoRatherThanThatItTriesAgain() {
        assertEquals(Refusal.Unsuitable, PushPlan.refusal(ErrorCode.BadRequest))
        assertEquals(PushStatus.Unsuitable, PushPlan.status(on.copy(subscription = ready, refusal = Refusal.Unsuitable)))
    }

    @Test
    fun aComputerThatOffersNoChallengeAsksToBeUpdatedRatherThanWaitedFor() {
        val unsigned = on.copy(subscription = ready, challenge = null, unsigned = true)
        assertNull(PushPlan.next(unsigned))
        assertEquals(PushStatus.NeedsUpdate, PushPlan.status(unsigned))
    }

    @Test
    fun aDistributorAskedAgainStaysUnavailableUntilItGivesAnEndpoint() {
        val again = on.copy(askedAgain = true)
        assertEquals(PushStep.Subscribe("pc", "key"), PushPlan.next(again))
        assertEquals(PushStatus.Unavailable, PushPlan.status(again))
        assertEquals(PushStatus.Unavailable, PushPlan.status(again.copy(subscription = Subscription("pc", "key"))))
        assertEquals(PushStatus.TurningOn, PushPlan.status(again.copy(subscription = ready)))
    }

    @Test
    fun onlyThisComputersOwnNewEndpointIsUntold() {
        val told = on.copy(subscription = ready, challenge = null, receipt = ready.receipt("SHA256:phone"))
        assertFalse(PushPlan.untold(told))
        val moved = told.copy(subscription = ready.copy(endpoint = "https://push.example/2"))
        assertTrue(PushPlan.untold(moved))
        assertTrue(PushPlan.untold(told.copy(receipt = null)))
        assertTrue(PushPlan.untold(told.copy(fingerprint = "SHA256:new")))
        // Another computer's, one made for another key, or one not wanted any more.
        assertFalse(PushPlan.untold(moved.copy(instance = "laptop")))
        assertFalse(PushPlan.untold(moved.copy(vapid = "rotated")))
        assertFalse(PushPlan.untold(moved.copy(enabled = false)))
        assertFalse(PushPlan.untold(moved.copy(allowed = false)))
        assertFalse(PushPlan.untold(moved.copy(subscription = Subscription("pc", "key"))))
    }

    @Test
    fun aReadyEndpointWaitsForTheNextConnectionAndSaysSo() {
        assertEquals(PushStatus.WaitingForComputer, PushPlan.status(on.copy(subscription = ready, challenge = null)))
        assertEquals(PushStatus.TurningOn, PushPlan.status(on.copy(subscription = Subscription("pc", "key"), challenge = null)))
    }

    @Test
    fun theComputerHearsOnlyWhileConnectedAndOncePerConnection() {
        assertNull(PushPlan.next(on.copy(subscription = ready, challenge = null)))
        val registered = on.copy(subscription = ready, receipt = ready.receipt("SHA256:phone"), registeredOn = "c1")
        assertNull(PushPlan.next(registered))
        // The next connection hears of it again, signed for that connection.
        assertEquals(PushStep.Register(ready, "SHA256:phone", "c2"), PushPlan.next(registered.copy(challenge = "c2")))
        // A new endpoint, or a new phone key, is news to it.
        assertEquals(
            PushStep.Register(ready, "SHA256:phone", "c1"),
            PushPlan.next(on.copy(subscription = ready, receipt = Receipt("pc", "SHA256:phone", "https://push.example/0"))),
        )
        assertEquals(
            PushStep.Register(ready, "SHA256:phone", "c1"),
            PushPlan.next(on.copy(subscription = ready, receipt = Receipt("pc", "SHA256:old", ready.endpoint!!))),
        )
    }

    @Test
    fun aNewKeyOrComputerStartsOver() {
        assertEquals(PushStep.Unsubscribe("pc"), PushPlan.next(on.copy(subscription = ready, vapid = "rotated")))
        assertEquals(PushStep.Unsubscribe("pc"), PushPlan.next(on.copy(subscription = ready, instance = "laptop")))
        assertEquals(PushStep.Subscribe("laptop", "key"), PushPlan.next(on.copy(instance = "laptop")))
    }

    @Test
    fun turningOffUndoesBothAndTellsTheComputerWhenItCan() {
        val off = on.copy(enabled = false, subscription = ready, receipt = ready.receipt("SHA256:phone"))
        assertEquals(PushStep.Unsubscribe("pc"), PushPlan.next(off))
        assertEquals(PushStep.Unregister("SHA256:phone", "c1"), PushPlan.next(off.copy(subscription = null)))
        assertNull(PushPlan.next(off.copy(subscription = null, challenge = null)))
        assertNull(PushPlan.next(off.copy(subscription = null, receipt = null)))
        assertEquals(PushStatus.Off, PushPlan.status(off))
    }

    @Test
    fun blockedNotificationsNeverRegister() {
        val blocked = on.copy(allowed = false)
        assertNull(PushPlan.next(blocked))
        assertEquals(PushStatus.Blocked, PushPlan.status(blocked))
        // Blocked after registering: undone, and the computer told.
        val since = blocked.copy(subscription = ready, receipt = ready.receipt("SHA256:phone"))
        assertEquals(PushStep.Unsubscribe("pc"), PushPlan.next(since))
        assertEquals(PushStep.Unregister("SHA256:phone", "c1"), PushPlan.next(since.copy(subscription = null)))
    }

    @Test
    fun aComputerThatStoppedWakingPhonesIsLetGo() {
        val stopped = on.copy(vapid = null, subscription = ready, receipt = ready.receipt("SHA256:phone"))
        assertEquals(PushStep.Unsubscribe("pc"), PushPlan.next(stopped))
    }

    @Test
    fun withoutADistributorItSaysWhatItNeeds() {
        val unavailable = on.copy(unavailable = true)
        assertNull(PushPlan.next(unavailable))
        assertEquals(PushStatus.Unavailable, PushPlan.status(unavailable))
    }

    @Test
    fun anotherComputersReceiptIsNotThisOnes() {
        val off = on.copy(enabled = false, receipt = Receipt("laptop", "SHA256:phone", "https://push.example/1"))
        assertNull(PushPlan.next(off))
    }
}
