package com.bukholm.kith

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class LeaveTest {
    private val app = "ph7se93cagiidtcynzkthopnbndxrx8zmkfced4hed5wiurafsio.alt"
    private val backend = "5a776caca08fd144bc336f9edaaabcb9.$app"

    @Test
    fun otherAppsOpenTheirWindow() {
        assertEquals(Leave.App(app), Leave.of("https", app))
        // Compared without case or a trailing dot.
        assertEquals(Leave.App(app), Leave.of("HTTPS", "${app.uppercase()}."))
    }

    @Test
    fun backendsAndNonHttpsAltUrlsAreDropped() {
        assertTrue(Leave.of("https", backend) is Leave.Drop)
        for (scheme in listOf("http", "wss", "ftp", "intent")) {
            assertTrue(scheme, Leave.of(scheme, app) is Leave.Drop)
        }
    }

    @Test
    fun localSchemesAreDropped() {
        for (scheme in Leave.LOCAL_SCHEMES + listOf("FILE", "Intent")) {
            assertTrue(scheme, Leave.of(scheme, null) is Leave.Drop)
        }
        assertTrue(Leave.of(null, "example.com") is Leave.Drop)
        assertTrue(Leave.of("", "example.com") is Leave.Drop)
    }

    @Test
    fun everythingElseGoesOut() {
        assertEquals(Leave.Out("https", "example.com"), Leave.of("https", "Example.com"))
        assertEquals(Leave.Out("mailto", null), Leave.of("mailto", null))
        assertEquals(Leave.Out("kith", "add"), Leave.of("kith", "add"))
    }

    @Test
    fun targetsNameWhereItGoes() {
        val saved = mapOf(app to "Notes")
        assertEquals("Notes", Leave.of("https", app).target { saved[it] })
        assertEquals(
            "an app that isn't on your list",
            Leave.of("https", "dwyjcywhqdpgcjynghksbmgwdxreo8uxjx3jd3kwsi4sxpoiya7o.alt").target { saved[it] },
        )
        assertEquals("a Kith link", Leave.of("kith", "add").target { null })
        assertEquals("example.com", Leave.of("https", "example.com").target { null })
        assertEquals("a tel: link", Leave.of("tel", null).target { null })
    }
}
