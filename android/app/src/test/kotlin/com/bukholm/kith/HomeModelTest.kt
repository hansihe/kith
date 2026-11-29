package com.bukholm.kith

import com.bukholm.kith.HomeModel.Step
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.test.UnconfinedTestDispatcher
import kotlinx.coroutines.test.resetMain
import kotlinx.coroutines.test.runTest
import kotlinx.coroutines.test.setMain
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import uniffi.tunnel_ffi.AddPlan
import uniffi.tunnel_ffi.ProbeResult
import java.io.IOException

/**
 * The add flow, against a fake tunnel ([FakeAddBackend]): what a link
 * means is the tunnel's plan (tested in tunnel-ffi's `adding.rs`); this is
 * how the sheet follows it.
 */
@OptIn(ExperimentalCoroutinesApi::class)
class HomeModelTest {
    private val probeLink = "kith://add?ticket=t"
    private val movedLink = "kith://add?app=${Sample.SIGNED_ID}&src=https%3A%2F%2Fmirror.example%2F"
    private val kith: FakeAddBackend = FakeAddBackend(
        plans = mapOf(
            Sample.INVITE_LINK to Sample.confirm(Sample.INVITE_LINK, Sample.irohInfo(invite = true)),
            probeLink to Sample.confirm(probeLink, Sample.irohInfo(invite = false)),
        ),
    )
    private val model: HomeModel = HomeModel(kith)

    @Before
    fun mainIsATestDispatcher() = Dispatchers.setMain(UnconfinedTestDispatcher())

    @After
    fun mainAgain() = Dispatchers.resetMain()

    private val confirm get() = model.step as Step.Confirm

    @Test
    fun aMistypedLinkStaysInThePasteFieldWithWhy() {
        model.startPaste()
        model.submit("  kith-nonsense ")
        assertEquals(Step.Paste("kith-nonsense", "Failed: not a link: kith-nonsense"), model.step)
        model.edit("kith-")
        assertEquals(Step.Paste("kith-", null), model.step)
    }

    @Test
    fun aNewAppIsConfirmedUnderItsDefaultName() {
        model.submit(Sample.INVITE_LINK)
        assertEquals(Sample.defaultName(Sample.IROH_ID), confirm.name)
        assertFalse(confirm.saved)
        // An invite pairs when adding: nothing to ask the server first.
        assertTrue(kith.probed.isEmpty())
    }

    @Test
    fun withoutAnInviteTheServerIsAskedFirst() {
        model.submit(probeLink)
        assertNull(confirm.probe)
        assertEquals(listOf(probeLink), kith.probed)
        kith.probeAnswer.complete(ProbeResult.NotPaired)
        assertEquals(ProbeResult.NotPaired, confirm.probe)
    }

    @Test
    fun aProbeForAnotherLinkDoesntLandOnThisOne() {
        model.submit(probeLink)
        model.submit(Sample.INVITE_LINK)
        kith.probeAnswer.complete(ProbeResult.Reachable)
        assertEquals(Sample.INVITE_LINK, confirm.link)
        assertNull(confirm.probe)
    }

    @Test
    fun aSavedAppsLinkJustOpensIt() = runTest {
        kith.plans += probeLink to AddPlan.Open(Sample.irohApp())
        model.submit(probeLink)
        assertNull(model.step)
        assertEquals(Sample.IROH, model.open.first().app.host)
    }

    @Test
    fun aSavedAppsInviteOffersToPairAgain() {
        kith.plans += Sample.INVITE_LINK to
            Sample.confirm(Sample.INVITE_LINK, Sample.irohInfo(invite = true), saved = Sample.irohApp("Notes"))
        model.submit(Sample.INVITE_LINK)
        assertTrue(confirm.saved)
        assertEquals("Notes", confirm.name)
    }

    @Test
    fun aSignedAppsLinkWithAnotherSourceUpdatesFromThere() = runTest {
        kith.plans += movedLink to Sample.confirm(
            movedLink, Sample.signedInfo(source = "https://mirror.example/"), saved = Sample.signedApp(), newSource = true,
        )
        model.submit(movedLink)
        assertTrue(confirm.newSource && confirm.saved)
        model.confirm()
        kith.addAnswer.complete(Unit)
        val open = model.open.first()
        assertTrue(kith.added.single().first.newSource)
        assertTrue("a staged version reloads the window", open.reload)
    }

    @Test
    fun addingCantBeDismissedOrSwappedAndOpensTheApp() = runTest {
        model.submit(Sample.INVITE_LINK)
        model.rename("  Notes ")
        model.confirm()
        assertTrue(confirm.adding)
        model.dismiss()
        model.rename("Something else")
        assertEquals("  Notes ", confirm.name)

        kith.addAnswer.complete(Unit)
        assertNull(model.step)
        assertEquals(Sample.IROH, model.open.first().app.host)
        // As typed: the tunnel trims it, and keeps the default name from
        // counting as the user's.
        assertEquals("  Notes ", kith.added.single().second)
    }

    @Test
    fun aLinkThatComesWhileAddingDoesntReplaceIt() {
        model.submit(Sample.INVITE_LINK)
        model.confirm()
        model.submit(probeLink)
        assertTrue(confirm.adding)
        assertEquals(Sample.INVITE_LINK, confirm.link)
    }

    @Test
    fun aFailedAddCanBeTriedAgain() {
        model.submit(Sample.INVITE_LINK)
        model.confirm()
        kith.addAnswer.completeExceptionally(IOException("no route"))
        assertFalse(confirm.adding)
        assertEquals("Failed: no route", confirm.error)
    }
}
