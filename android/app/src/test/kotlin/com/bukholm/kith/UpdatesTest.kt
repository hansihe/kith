package com.bukholm.kith

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.tunnel_ffi.CheckResult
import uniffi.tunnel_ffi.LastCheckInfo
import uniffi.tunnel_ffi.SignedAppInfo
import uniffi.tunnel_ffi.UpdateFailure

class UpdatesTest {
    private val now = 1_800_000_000_000L
    private val hour = 60 * 60_000L
    private val day = 24 * hour

    private fun app(result: CheckResult?, failingFrom: Long? = null, staged: ULong? = null) = SignedAppInfo(
        version = 1u,
        stagedVersion = staged,
        source = "https://example.com/",
        lastCheck = result?.let { LastCheckInfo(atMs = now, result = it, warning = null) },
        lastOkMs = now - hour,
        failingFromMs = failingFrom,
    )

    private fun failed(reason: UpdateFailure) = CheckResult.Failed(reason, "detail")

    @Test
    fun aStagedVersionIsReadyWhateverTheLastCheck() {
        assertEquals("Update ready", app(failed(UpdateFailure.INVALID), failingFrom = now, staged = 2u).listText(now))
    }

    @Test
    fun checksThatWorkedSayNothing() {
        assertNull(app(null).listText(now))
        assertNull(app(CheckResult.UpToDate(1u)).listText(now))
    }

    /** When is the tunnel's rule (tunnel-ffi's `adding.rs`); the list follows it. */
    @Test
    fun failingFromWhenTheTunnelSays() {
        val offline = failed(UpdateFailure.UNREACHABLE)
        assertFalse(app(offline, failingFrom = now + day).failing(now))
        assertTrue(app(offline, failingFrom = now).failing(now))
        assertEquals("Updates failing", app(offline, failingFrom = now - day).listText(now))
    }

    @Test
    fun lastCheckText() {
        val at = now - 5 * 60_000
        assertEquals("5 min ago: up to date", LastCheckInfo(at, CheckResult.UpToDate(1u), null).text(now))
        assertEquals("just now: version 3 downloaded", LastCheckInfo(now, CheckResult.Staged(3u), null).text(now))
        assertEquals(
            "just now: the source's new release isn't complete yet",
            LastCheckInfo(now, failed(UpdateFailure.INCOMPLETE), null).text(now),
        )
    }

    @Test
    fun sharedAppsExpectNoAnswer() {
        val offline = LastCheckInfo(now, failed(UpdateFailure.UNREACHABLE), null)
        assertEquals("just now: no answer from the source", offline.text(now))
        assertEquals("just now: the computer isn't sharing it now", offline.text(now, shared = true))
        assertEquals(
            "just now: the install secret changed: scan the new code",
            LastCheckInfo(now, failed(UpdateFailure.SECRET_REFUSED), null).text(now, shared = true),
        )
        val shared = app(null).copy(source = null, shared = true)
        assertTrue(shared.checks)
        assertFalse(shared.copy(shared = false).checks)
    }
}
