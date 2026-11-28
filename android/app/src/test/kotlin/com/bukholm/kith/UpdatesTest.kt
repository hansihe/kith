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

    private fun app(result: CheckResult?, lastOk: Long? = now - hour, staged: ULong? = null) = SignedAppInfo(
        version = 1u,
        stagedVersion = staged,
        source = "https://example.com/",
        lastCheck = result?.let { LastCheckInfo(atMs = now, result = it, warning = null) },
        lastOkMs = lastOk,
    )

    private fun failed(reason: UpdateFailure) = CheckResult.Failed(reason, "detail")

    @Test
    fun aStagedVersionIsReadyWhateverTheLastCheck() {
        assertEquals("Update ready", app(failed(UpdateFailure.INVALID), staged = 2u).listText(now))
    }

    @Test
    fun checksThatWorkedSayNothing() {
        assertNull(app(null).listText(now))
        assertNull(app(CheckResult.UpToDate(1u)).listText(now))
    }

    @Test
    fun noAnswerAndUploadsGetThreeDays() {
        for (reason in listOf(UpdateFailure.UNREACHABLE, UpdateFailure.INCOMPLETE)) {
            assertFalse(reason.name, app(failed(reason), lastOk = now - 2 * day).failing(now))
            assertTrue(reason.name, app(failed(reason), lastOk = now - 3 * day - 1).failing(now))
            // Never worked: nothing to give grace from.
            assertTrue(reason.name, app(failed(reason), lastOk = null).failing(now))
        }
    }

    @Test
    fun otherFailuresShowAtOnce() {
        for (reason in listOf(UpdateFailure.INVALID, UpdateFailure.NO_SOURCE, UpdateFailure.OTHER)) {
            assertEquals(reason.name, "Updates failing", app(failed(reason), lastOk = now).listText(now))
        }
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
}
