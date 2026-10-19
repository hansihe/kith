package dev.irohdirect.browser

import android.content.pm.ActivityInfo
import android.view.Window
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.animateColorAsState
import androidx.compose.animation.expandVertically
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.shrinkVertically
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxScope
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.WindowInsetsSides
import androidx.compose.foundation.layout.displayCutout
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.ime
import androidx.compose.foundation.layout.only
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.systemBars
import androidx.compose.foundation.layout.union
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.layout.windowInsetsTopHeight
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material.icons.automirrored.filled.ArrowForward
import androidx.compose.material.icons.filled.MoreVert
import androidx.compose.material.icons.filled.Refresh
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LocalContentColor
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.ExperimentalComposeUiApi
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.luminance
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.testTagsAsResourceId
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat

/*
 * An app window's chrome: what surrounds the page, chosen by the
 * manifest's display mode and the user's "Show navigation bar" override.
 *
 * | effective display        | chrome                                        |
 * |--------------------------|-----------------------------------------------|
 * | fullscreen               | nothing; system bars hidden (swipe shows them) |
 * | standalone               | nothing                                       |
 * | minimal-ui, browser      | the bar: back, forward, reload, title, menu   |
 *
 * The window is edge to edge: the status bar area is painted theme_color
 * (else the theme's surface) with icons that contrast with it, the bar
 * uses the same colour, the navigation bar area background_color, and the
 * page is padded for the system bars, display cutout and keyboard (under
 * edge to edge, adjustResize no longer resizes the window). Changes
 * animate: the bar slides, colours fade, the page isn't reloaded.
 */

/** How an app's window looks, from [SavedApp]: compare to see whether it changed. */
data class Chrome(
    val display: Display,
    /** Our navigation bar: the user's override, else the display mode. */
    val bar: Boolean,
    /** theme_color (opaque ARGB): status bar area and bar. */
    val themeColor: Int?,
    /** background_color (opaque ARGB): navigation bar area, Connecting and Offline screens. */
    val backgroundColor: Int?,
    /** For `Activity.requestedOrientation`, from the manifest's orientation. */
    val orientation: Int = ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED,
) {
    /**
     * System bars hidden: fullscreen without the bar. Asking for the bar in
     * fullscreen brings the system bars back too.
     */
    val immersive: Boolean get() = display == Display.FULLSCREEN && !bar

    companion object {
        fun of(app: SavedApp) = Chrome(
            display = app.display,
            bar = app.barShown,
            themeColor = app.manifest?.themeColor,
            backgroundColor = app.manifest?.backgroundColor,
            orientation = app.manifest?.screenOrientation ?: ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED,
        )

        /** No manifest, no bar, system bars shown: until the window knows its app. */
        val PLAIN = Chrome(Display.STANDALONE, bar = false, themeColor = null, backgroundColor = null)
    }
}

/**
 * Whether dark text and icons read better on [color] than white ones: its
 * contrast with black beats its contrast with white (WCAG), which is the
 * case from a relative luminance of about 0.18.
 */
fun isLight(color: Color): Boolean = color.luminance() > 0.179f

/** Text and icon colour on [color]: near-black or white. */
fun contentColorOn(color: Color): Color = if (isLight(color)) Color(0xFF1C1B1F) else Color.White

/** theme_color, else the theme's surface. */
@Composable
fun Chrome.topColor(): Color = themeColor?.let(::Color) ?: MaterialTheme.colorScheme.surface

/** background_color, else the theme's background. */
@Composable
fun Chrome.screenColor(): Color = backgroundColor?.let(::Color) ?: MaterialTheme.colorScheme.background

/**
 * The window's layout around the page: status bar area, [bar] (shown
 * per [chrome], sliding in and out), and [content] padded for the system
 * bars, display cutout and keyboard. Also sets the system bars'
 * visibility and icon colours on [window].
 */
@Composable
fun AppWindowFrame(
    chrome: Chrome,
    window: Window,
    bar: @Composable () -> Unit,
    content: @Composable BoxScope.() -> Unit,
) {
    val topTarget = chrome.topColor()
    val bottomTarget = chrome.screenColor()
    SystemBars(window, chrome.immersive, topTarget, bottomTarget)
    val top by animateColorAsState(topTarget, label = "top")
    val bottom by animateColorAsState(bottomTarget, label = "bottom")
    // Fullscreen: black around the page (cutout), like a video player.
    val frame by animateColorAsState(if (chrome.immersive) Color.Black else bottom, label = "frame")
    val sides = WindowInsets.systemBars.union(WindowInsets.displayCutout).only(WindowInsetsSides.Horizontal)
    Column(Modifier.fillMaxSize().background(frame)) {
        if (!chrome.immersive) {
            Spacer(
                Modifier
                    .fillMaxWidth()
                    .background(top)
                    .windowInsetsTopHeight(WindowInsets.systemBars.union(WindowInsets.displayCutout)),
            )
        }
        AnimatedVisibility(
            visible = chrome.bar,
            enter = expandVertically() + fadeIn(),
            exit = shrinkVertically() + fadeOut(),
        ) {
            CompositionLocalProvider(LocalContentColor provides contentColorOn(top)) {
                Box(Modifier.fillMaxWidth().background(top).windowInsetsPadding(sides)) { bar() }
            }
        }
        val insets = if (chrome.immersive) {
            // System bars are hidden (and only overlay when swiped in).
            WindowInsets.displayCutout.union(WindowInsets.ime)
        } else {
            WindowInsets.systemBars.union(WindowInsets.displayCutout).union(WindowInsets.ime)
                .only(WindowInsetsSides.Horizontal + WindowInsetsSides.Bottom)
        }
        Box(Modifier.weight(1f).fillMaxWidth().windowInsetsPadding(insets), content = content)
    }
}

/** System bars: hidden in [immersive], with icons that read on [top] and [bottom]. */
@Composable
private fun SystemBars(window: Window, immersive: Boolean, top: Color, bottom: Color) {
    val view = LocalView.current
    LaunchedEffect(immersive, top, bottom) {
        val controller = WindowCompat.getInsetsController(window, view)
        controller.isAppearanceLightStatusBars = isLight(top)
        controller.isAppearanceLightNavigationBars = isLight(bottom)
        if (immersive) {
            controller.systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
            controller.hide(WindowInsetsCompat.Type.systemBars())
        } else {
            controller.show(WindowInsetsCompat.Type.systemBars())
        }
    }
}

/** What the bar shows and does. */
data class BarState(
    val title: String,
    val canGoBack: Boolean,
    val canGoForward: Boolean,
    /** A connection problem to show as a dot by the title. */
    val problem: AppConnection.Problem? = null,
)

/**
 * The slim navigation bar: back, forward, reload, the page's title (with
 * a dot while the connection isn't good) and the overflow menu ([menu]
 * fills it; `close` closes it). Colours come from [LocalContentColor] (set
 * by [AppWindowFrame]).
 */
@OptIn(ExperimentalComposeUiApi::class)
@Composable
fun ChromeBar(
    state: BarState,
    onBack: () -> Unit,
    onForward: () -> Unit,
    onReload: () -> Unit,
    menu: @Composable ColumnScope.(close: () -> Unit) -> Unit,
) {
    Row(
        Modifier.fillMaxWidth().height(BAR_HEIGHT).padding(horizontal = 4.dp).testTag("chrome_bar"),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        IconButton(onClick = onBack, enabled = state.canGoBack, modifier = Modifier.testTag("bar_back")) {
            Icon(Icons.AutoMirrored.Filled.ArrowBack, contentDescription = "Back")
        }
        IconButton(onClick = onForward, enabled = state.canGoForward, modifier = Modifier.testTag("bar_forward")) {
            Icon(Icons.AutoMirrored.Filled.ArrowForward, contentDescription = "Forward")
        }
        IconButton(onClick = onReload, modifier = Modifier.testTag("bar_reload")) {
            Icon(Icons.Filled.Refresh, contentDescription = "Reload")
        }
        Row(
            Modifier.weight(1f).padding(horizontal = 8.dp),
            horizontalArrangement = Arrangement.spacedBy(8.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            state.problem?.let { StatusDot(it, Modifier.testTag("bar_status_dot")) }
            Text(
                state.title,
                style = MaterialTheme.typography.titleSmall,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
                modifier = Modifier.testTag("bar_title"),
            )
        }
        Box {
            var open by remember { mutableStateOf(false) }
            IconButton(onClick = { open = true }, modifier = Modifier.testTag("bar_menu")) {
                Icon(Icons.Filled.MoreVert, contentDescription = "More")
            }
            DropdownMenu(
                expanded = open,
                onDismissRequest = { open = false },
                // A popup: a semantics root of its own.
                modifier = Modifier.semantics { testTagsAsResourceId = true },
            ) {
                menu { open = false }
            }
        }
    }
}

/** The bar menu's own item, before [AppMenuItems]. */
@Composable
fun ReloadMenuItem(close: () -> Unit, onReload: () -> Unit) {
    DropdownMenuItem(
        text = { Text("Reload") },
        onClick = {
            close()
            onReload()
        },
        modifier = Modifier.testTag("menu_reload"),
    )
}

private val BAR_HEIGHT = 48.dp
