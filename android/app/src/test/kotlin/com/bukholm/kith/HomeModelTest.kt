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
import uniffi.tunnel_ffi.ProbeResult
import java.io.IOException

/** The add flow, against a fake tunnel ([FakeAddBackend]). */
@OptIn(ExperimentalCoroutinesApi::class)
class HomeModelTest {
    private val probeLink = "kith://add?ticket=t"
    private val signedLink = "kith://add?app=${Sample.SIGNED_ID}&src=https%3A%2F%2Fexample.com%2Fnotes%2F"
    private val movedLink = "kith://add?app=${Sample.SIGNED_ID}&src=https%3A%2F%2Fmirror.example%2F"
    private val kith = FakeAddBackend(
        links = mapOf(
            Sample.INVITE_LINK to Sample.irohInfo(invite = true),
            probeLink to Sample.irohInfo(invite = false),
            signedLink to Sample.signedInfo(),
            movedLink to Sample.signedInfo(source = "https://mirror.example/"),
        ),
    )
    private val model = HomeModel(kith)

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
        kith.apps += Sample.irohApp()
        model.submit(probeLink)
        assertNull(model.step)
        assertEquals(Sample.IROH, model.open.first().app.host)
    }

    @Test
    fun aSavedAppsInviteOffersToPairAgain() {
        kith.apps += Sample.irohApp("Notes")
        model.submit(Sample.INVITE_LINK)
        assertTrue(confirm.saved)
        assertEquals("Notes", confirm.name)
    }

    @Test
    fun aSignedAppsLinkWithAnotherSourceUpdatesFromThere() = runTest {
        kith.apps += Sample.signedApp()
        kith.sources = mapOf(Sample.SIGNED to Sample.SOURCE)
        // Its own source: just open it.
        model.submit(signedLink)
        assertNull(model.step)
        model.open.first()

        model.submit(movedLink)
        assertTrue(confirm.newSource)
        model.confirm()
        kith.addAnswer.complete(Unit)
        val open = model.open.first()
        assertEquals(listOf(Sample.SIGNED to movedLink), kith.updated)
        assertTrue("a staged version reloads the window", open.reload)
        assertTrue(kith.added.isEmpty())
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
        assertEquals("Notes", kith.added.single().third)
    }

    @Test
    fun theDefaultNameIsntTheUsersChoice() {
        model.submit(Sample.INVITE_LINK)
        model.confirm()
        assertNull("the manifest's name shows once known", kith.added.single().third)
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
