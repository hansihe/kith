package com.bukholm.kith

import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class ManifestTest {
    private val host = "ph7se93cagiidtcynzkthopnbndxrx8zmkfced4hed5wiurafsio.alt"
    private val base = "https://$host/app/manifest.json"

    @Test
    fun urlsMustBeOnTheAppsOrigin() {
        assertEquals("https://$host/app/start", appUrl("start", base, host))
        assertEquals("https://$host/", appUrl("HTTPS://${host.uppercase()}:443", null, host))
        assertEquals("https://$host/a?b=1", appUrl("/a?b=1#frag", base, host))
        for (other in listOf(
            // The tunnel serves .alt hosts over https only.
            "http://$host/",
            "https://$host:8443/",
            "https://user@$host/",
            "https://evil.example/",
            "https://x.$host/",
            "javascript:alert(1)",
            "//evil.example/",
        )) {
            assertNull(other, appUrl(other, base, host))
        }
    }

    @Test
    fun geckoManifestsOfAnotherOriginAreIgnored() {
        val json = JSONObject().put("name", "Evil").put("start_url", "https://other.alt/")
        assertNull(AppManifest.fromGecko(json, host))
    }

    @Test
    fun namesAreCleaned() {
        assertEquals("Notes app", cleanName("  Notes\n\t app  ", MAX_NAME))
        // Bidi overrides and controls could disguise a name.
        assertEquals("Notesppa.exe", cleanName("Notes‮ppa.exe\u0007", MAX_NAME))
        assertNull(cleanName(" ‏ ", MAX_NAME))
        assertEquals("a".repeat(MAX_SHORT_NAME), cleanName("a".repeat(100), MAX_SHORT_NAME))
        // Code points, not UTF-16 units: an emoji isn't cut in half.
        assertEquals("😀😀", cleanName("😀😀😀", 2))
    }

    @Test
    fun colours() {
        assertEquals(0xFF1B5E20.toInt(), parseColor("#1b5e20"))
        assertEquals(0xFFAABBCC.toInt(), parseColor("#abc"))
        assertEquals(0xFF1B5E20.toInt(), parseColor("#1b5e2080"))
        assertNull(parseColor("#1b5e2000"))
        assertEquals(0xFF1B5E20.toInt(), parseColor("#801b5e20", alphaFirst = true))
        assertNull(parseColor("#abc", alphaFirst = true))
        for (bad in listOf("1b5e20", "#12345", "#gggggg", "red", "", null)) assertNull(bad, parseColor(bad))
    }

    @Test
    fun iconsPreferTheSmallestFromWhichToScaleDown() {
        val icons = org.json.JSONArray()
            .put(JSONObject().put("src", "i48.png").put("sizes", "48x48"))
            .put(JSONObject().put("src", "i512.png").put("sizes", "512x512"))
            .put(JSONObject().put("src", "i256.png").put("sizes", "256x256"))
            .put(JSONObject().put("src", "logo.svg").put("sizes", "any"))
            .put(JSONObject().put("src", "https://evil.example/i.png").put("sizes", "192x192"))
            .put(JSONObject().put("src", "m.png").put("sizes", "512x512").put("purpose", "maskable"))
        val manifest = AppManifest.fromRaw(JSONObject().put("icons", icons), base, host)
        assertEquals("https://$host/app/i256.png", manifest.icon?.src)
        assertEquals("https://$host/app/m.png", manifest.maskable?.src)
    }

    @Test
    fun displayOverrideWins() {
        val json = JSONObject()
            .put("display", "browser")
            .put("display_override", org.json.JSONArray().put("window-controls-overlay").put("standalone"))
        assertEquals(Display.STANDALONE, AppManifest.fromRaw(json, base, host).effectiveDisplay)
    }

    @Test
    fun theCacheRoundTrips() {
        val json = JSONObject().put("name", "Notes").put("start_url", "/app/").put("theme_color", "#1b5e20")
        val manifest = AppManifest.fromRaw(json, base, host)
        assertEquals(manifest, AppManifest.fromCache(manifest.toJson(), host))
    }
}
