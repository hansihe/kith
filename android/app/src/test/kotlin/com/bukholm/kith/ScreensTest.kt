package com.bukholm.kith

import androidx.compose.ui.test.assertIsEnabled
import androidx.compose.ui.test.assertIsNotEnabled
import androidx.compose.ui.test.assertTextContains
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.onNodeWithTag
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import com.github.takahirom.roborazzi.captureScreenRoboImage
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode
import uniffi.tunnel_ffi.CheckResult
import uniffi.tunnel_ffi.ConnectionPath
import uniffi.tunnel_ffi.ConnectionState
import uniffi.tunnel_ffi.LastCheckInfo
import uniffi.tunnel_ffi.ServerState
import uniffi.tunnel_ffi.SignedAppInfo
import uniffi.tunnel_ffi.UpdateFailure

/**
 * The app's screens on the JVM (Robolectric), with [Kith]'s state seeded
 * and the add flow on a fake tunnel. Each also takes a screenshot:
 * `./gradlew recordRoborazziDebug` writes them to src/test/screenshots,
 * verifyRoborazziDebug compares.
 */
@RunWith(RobolectricTestRunner::class)
@GraphicsMode(GraphicsMode.Mode.NATIVE)
// 320 dp wide: under Robolectric a text field in a dialog never settles
// on wider screens (360 dp and up), though it does on devices.
@Config(sdk = [36], qualifiers = "w320dp-h640dp")
class ScreensTest {
    @get:Rule
    val compose = createComposeRule()

    private val now = System.currentTimeMillis()
    private val minute = 60_000L

    @After
    fun nothingShown() = Kith.showForTests(null)

    @Test
    fun leavingAsksAndOpenIsArmedAfterAMoment() {
        val answers = mutableListOf<Boolean>()
        compose.mainClock.autoAdvance = false
        compose.setContent { KithTheme { LeaveDialog("Notes", "example.com") { answers += it } } }
        compose.mainClock.advanceTimeByFrame()
        compose.onNodeWithText("Open example.com?").assertExists()
        compose.onNodeWithTag("leave_open").assertIsNotEnabled()
        compose.mainClock.advanceTimeBy(600)
        compose.onNodeWithTag("leave_open").assertIsEnabled()
        captureScreenRoboImage()
        compose.onNodeWithTag("leave_open").performClick()
        compose.onNodeWithTag("leave_cancel").performClick()
        assertEquals(listOf(true, false), answers)
    }

    @Test
    fun theConfirmSheetIsArmedAgainWhenALinkReplacesIt() {
        val kith = FakeAddBackend(
            plans = mapOf(
                Sample.INVITE_LINK to Sample.confirm(Sample.INVITE_LINK, Sample.irohInfo(invite = true)),
                "kith://add?ticket=t" to Sample.confirm("kith://add?ticket=t", Sample.irohInfo(invite = false)),
            ),
        )
        val model = HomeModel(kith)
        Kith.showForTests(emptyList())
        compose.setContent { KithTheme { HomeScreen(emptyList(), model) { _, _ -> } } }
        compose.runOnIdle { model.submit(Sample.INVITE_LINK) }
        compose.onNodeWithTag("confirm_add").assertIsNotEnabled()
        compose.mainClock.advanceTimeBy(600)
        compose.onNodeWithTag("confirm_add").assertIsEnabled()
        compose.onNodeWithTag("fingerprint").assertTextContains(Sample.IROH_ID.take(4), substring = true)
        captureScreenRoboImage()

        // A page or another app swaps the sheet: no tap counts for a moment.
        compose.runOnIdle { model.submit("kith://add?ticket=t") }
        compose.onNodeWithTag("confirm_add").assertIsNotEnabled()
        compose.mainClock.advanceTimeBy(600)
        compose.onNodeWithTag("confirm_add").assertIsEnabled().performClick()
        compose.waitForIdle()
        assertEquals(listOf("kith://add?ticket=t"), kith.added.map { it.first.link })
        compose.onNodeWithTag("confirm_add").assertIsNotEnabled()
    }

    @Test
    fun theListSaysHowEachAppIs() {
        val apps = listOf(
            Sample.irohApp("Notes").copy(lastSeenMs = now - 5 * minute),
            Sample.signedApp("Recipes"),
            Sample.app(
                host = "x${Sample.IROH_ID.drop(1)}.alt", link = "kith://add?ticket=t", name = "Photos", added = 1,
                lastSeen = now - 3 * 24 * 60 * minute,
            ),
        )
        Kith.showForTests(
            apps,
            signed = mapOf(Sample.SIGNED to signedInfo(staged = 3u)),
            states = mapOf(
                Sample.IROH to ServerState(ConnectionState.Connected(ConnectionPath.DIRECT, 12u), now, 1u),
            ),
        )
        compose.setContent { KithTheme { HomeScreen(apps, HomeModel(FakeAddBackend())) { _, _ -> } } }
        compose.onNodeWithTag("status:${Sample.SIGNED}", useUnmergedTree = true).assertTextContains("Update ready")
        captureScreenRoboImage()
    }

    @Test
    fun appInfoForASignedApp() {
        val app = Sample.signedApp("Recipes")
        Kith.showForTests(listOf(app), signed = mapOf(Sample.SIGNED to signedInfo()))
        val model = HomeModel(FakeAddBackend())
        model.dialog = AppDialog.Info(app.host)
        compose.setContent { KithTheme { HomeScreen(listOf(app), model) { _, _ -> } } }
        compose.onNodeWithTag("info_source").assertTextContains("example.com", substring = true)
        compose.onNodeWithTag("info_version").assertTextContains("2", substring = true)
        compose.onNodeWithTag("info_check_detail").assertTextContains("notes.kith", substring = true)
        captureScreenRoboImage()
    }

    /** A shared app whose computer is off: normal, so no "Updates failing". */
    @Test
    fun appInfoForASharedApp() {
        val app = Sample.signedApp("Sketches")
        val info = signedInfo().copy(
            source = null,
            shared = true,
            lastCheck = LastCheckInfo(
                atMs = now - 10 * minute,
                result = CheckResult.Failed(UpdateFailure.UNREACHABLE, "no answer"),
                warning = null,
            ),
            lastOkMs = now - 2 * 24 * 60 * minute,
        )
        Kith.showForTests(listOf(app), signed = mapOf(Sample.SIGNED to info))
        val model = HomeModel(FakeAddBackend())
        model.dialog = AppDialog.Info(app.host)
        compose.setContent { KithTheme { HomeScreen(listOf(app), model) { _, _ -> } } }
        compose.onNodeWithTag("info_source").assertTextContains("Shared from a computer", substring = true)
        compose.onNodeWithTag("info_last_check").assertTextContains("isn't sharing it now", substring = true)
        compose.onNodeWithTag("info_last_reached").assertTextContains("ago", substring = true)
        compose.onNodeWithTag("check_update").assertExists()
        captureScreenRoboImage()
    }

    private fun signedInfo(staged: ULong? = null) = SignedAppInfo(
        version = 2u,
        stagedVersion = staged,
        source = Sample.SOURCE,
        lastCheck = LastCheckInfo(
            atMs = now - 10 * minute,
            result = CheckResult.Failed(UpdateFailure.INCOMPLETE, "notes.kith is from an older release"),
            warning = null,
        ),
        lastOkMs = now - 60 * minute,
    )
}
