package com.bukholm.kith

import org.junit.Assert.assertEquals
import org.junit.Test
import uniffi.tunnel_ffi.Navigation

/** The rules are tunnel-ffi's (navigation.rs, tested there); the wording is ours. */
class NavigationTest {
    private val app = "ph7se93cagiidtcynzkthopnbndxrx8zmkfced4hed5wiurafsio.alt"

    @Test
    fun targetsNameWhereItGoes() {
        val saved = mapOf(app to "Notes")
        assertEquals("Notes", Navigation.App(app).target { saved[it] })
        assertEquals(
            "an app that isn't on your list",
            Navigation.App("dwyjcywhqdpgcjynghksbmgwdxreo8uxjx3jd3kwsi4sxpoiya7o.alt").target { saved[it] },
        )
        assertEquals("a Kith link", Navigation.Out("kith", "add").target { null })
        assertEquals("example.com", Navigation.Out("https", "example.com").target { null })
        assertEquals("a tel: link", Navigation.Out("tel", null).target { null })
    }
}
