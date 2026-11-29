package com.bukholm.kith

import android.content.Context
import android.net.Uri
import android.os.Handler
import android.os.Looper
import android.util.Log
import android.widget.Toast
import androidx.annotation.MainThread
import androidx.annotation.VisibleForTesting
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.MainScope
import kotlinx.coroutines.async
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import org.mozilla.geckoview.StorageController
import uniffi.tunnel_ffi.AppListListener
import uniffi.tunnel_ffi.BundleResult
import uniffi.tunnel_ffi.ConnectionPath
import uniffi.tunnel_ffi.ConnectionState
import uniffi.tunnel_ffi.PageViewListener
import uniffi.tunnel_ffi.PairRefusal
import uniffi.tunnel_ffi.ProbeResult
import uniffi.tunnel_ffi.ServerState
import uniffi.tunnel_ffi.SignedAppListener
import uniffi.tunnel_ffi.SignedAppInfo
import uniffi.tunnel_ffi.StateListener
import uniffi.tunnel_ffi.Tunnel
import uniffi.tunnel_ffi.TunnelException
import uniffi.tunnel_ffi.UpdateResult
import uniffi.tunnel_ffi.inspectBundle
import uniffi.tunnel_ffi.loadApps
import uniffi.tunnel_ffi.inspectLink
import java.io.File
import java.io.IOException
import kotlin.coroutines.cancellation.CancellationException
import kotlin.time.Duration.Companion.seconds

/**
 * The process-wide app controller: the in-app tunnel, which keeps the app
 * list, and the extension's config. Started by whichever activity comes
 * first.
 *
 * The list is the tunnel's (tunnel-ffi's apps.rs): it saves it, adds its
 * apps to the tunnel on start, fetches manifests and icons, and keeps
 * when each connection last worked ([SavedApp.lastSeenMs]). On start this
 * reads it at once ([loadApps]: a window opened cold from a shortcut
 * needs its app and cached manifest for its first frame), then follows
 * the tunnel's copy ([apps]), and does what is Android's: shortcuts
 * follow labels and icons, the update job follows signed apps, removing
 * an app clears its sites' data.
 *
 * Manifests: the window reports what Gecko found ([manifestSeen]); the
 * tunnel fetches the app's manifest itself when that changes, right after
 * adding an app, and once per process per app.
 *
 * Connections: the tunnel reports each app's state ([states]); the
 * windows, the list and the dialogs show it. Retrying is the tunnel's job
 * (it dials unreachable servers again in the background); [retry] is for
 * "try now".
 *
 * Use from the main thread.
 */
object Kith {
    private val scope = MainScope()
    private var started = false
    private lateinit var context: Context

    private val tunnel = CompletableDeferred<Tunnel>()

    /** The tunnel, once running. */
    private var running: Tunnel? = null
    private val _apps = MutableStateFlow<List<SavedApp>?>(null)

    /** The saved apps, in the order they were added; null until loaded. */
    val apps: StateFlow<List<SavedApp>?> = _apps.asStateFlow()

    private val main = Handler(Looper.getMainLooper())
    private val _states = MutableStateFlow<Map<String, ServerState>>(emptyMap())

    /**
     * Each app's connection as the tunnel last reported it, by host; empty
     * until the tunnel runs. Updated on the main thread, in order.
     */
    val states: StateFlow<Map<String, ServerState>> = _states.asStateFlow()

    private val _signed = MutableStateFlow<Map<String, SignedAppInfo>>(emptyMap())

    /**
     * What the tunnel has of each signed app (versions, the last update
     * check), by host; empty until the tunnel runs. Updated on the main
     * thread as the tunnel reports changes.
     */
    val signed: StateFlow<Map<String, SignedAppInfo>> = _signed.asStateFlow()

    /**
     * Tests only (Kith isn't started there): the list, signed apps and
     * connections that screens reading them show.
     */
    @VisibleForTesting
    internal fun showForTests(
        apps: List<SavedApp>?,
        signed: Map<String, SignedAppInfo> = emptyMap(),
        states: Map<String, ServerState> = emptyMap(),
    ) {
        _apps.value = apps
        _signed.value = signed
        _states.value = states
    }

    /** For screens: the list, the tunnel and the GeckoRuntime. */
    @MainThread
    fun start(context: Context) {
        startCore(context)
        Engine.runtime(this.context)
    }

    /**
     * The list and the tunnel without the GeckoRuntime, for the background
     * update job ([UpdateWorker]). The tunnel dials nothing by itself.
     */
    @MainThread
    fun startCore(context: Context) {
        if (started) return
        started = true
        this.context = context.applicationContext
        moveList(this.context)
        // Small, and windows need it before their first frame.
        val saved = loadApps(this.context.noBackupFilesDir.path)
        _apps.value = saved
        Updates.schedule(this.context, saved)
        scope.launch {
            withContext(Dispatchers.IO) { WebPrompts.clearUploads(this@Kith.context) }
            val started = try {
                withContext(Dispatchers.IO) { InAppTunnel.get(this@Kith.context) }
            } catch (e: Exception) {
                Log.e(TAG, "TUNNEL_START_FAILED $e", e)
                tunnel.completeExceptionally(e)
                return@launch
            }
            started.restored()
            started.setAppsListener(object : AppListListener {
                // The list as it is when the main thread gets to it: never
                // one older than a change it already followed.
                override fun onApps(apps: List<SavedApp>) {
                    main.post { appsChanged(started.apps()) }
                }
            })
            started.setStateListener(object : StateListener {
                override fun onState(host: String, state: ServerState) {
                    main.post { stateChanged(host, state) }
                }
            })
            started.setSignedListener(object : SignedAppListener {
                override fun onSignedApp(host: String, info: SignedAppInfo) {
                    main.post { signedChanged(host, info) }
                }
            })
            started.setPageViewListener(object : PageViewListener {
                // As for the list: the views as they are when the main
                // thread gets to them.
                override fun onPageViews(views: String) {
                    main.post { Engine.setViews(started.pageViews()) }
                }
            })
            _signed.value = saved.filter { it.signed }
                .mapNotNull { app -> started.signedApp(app.host)?.let { app.host to it } }
                .toMap()
            running = started
            tunnel.complete(started)
            pushConfig()
        }
    }

    /**
     * The list and its icons were in [Context.getFilesDir] while the app
     * kept them; the tunnel keeps them with its other state.
     */
    private fun moveList(context: Context) {
        for (name in listOf("apps.json", "icons")) {
            val old = File(context.filesDir, name)
            val new = File(context.noBackupFilesDir, name)
            if (old.exists() && !new.exists() && !old.renameTo(new)) Log.e(TAG, "couldn't move $old to $new")
        }
    }

    /**
     * The list changed (or after a change made here, [syncApps]): follows
     * it, and what Android keeps besides it. Idempotent.
     */
    private fun appsChanged(next: List<SavedApp>) {
        val before = _apps.value.orEmpty()
        if (next == before) return
        _apps.value = next
        val signedHosts = { apps: List<SavedApp> -> apps.filter { it.signed }.map { it.host }.toSet() }
        if (signedHosts(before) != signedHosts(next)) Updates.schedule(context, next)
        val icons = { app: SavedApp -> listOfNotNull(app.iconPath, app.maskablePath) }
        val used = next.flatMap(icons).toSet()
        before.flatMap(icons).filter { it !in used }.forEach(IconCache::evict)
        // Shortcuts follow the label and icons.
        for (app in next) {
            val old = before.find { it.host == app.host } ?: continue
            if (old.label != app.label || old.shortLabel != app.shortLabel || icons(old) != icons(app)) {
                background("SHORTCUT_FAILED ${app.host}") { withContext(Dispatchers.IO) { Shortcuts.update(context, app) } }
            }
        }
        // A backend added here is on its pages' kith.backends before they
        // hear that it was.
        running?.let { Engine.setViews(it.pageViews()) }
    }

    /** After changing the list: follows it at once, rather than when the listener's turn comes. */
    private suspend fun syncApps() {
        appsChanged(tunnel().apps())
    }

    /** The tunnel reported a change to the signed app at [host]. */
    private fun signedChanged(host: String, info: SignedAppInfo) {
        // Unsaved ones too: the debug test browser's.
        val before = _signed.value[host]
        _signed.value += host to info
        if (before?.stagedVersion != info.stagedVersion || before?.version != info.version) {
            Log.i(TAG, "SIGNED host=$host version=${info.version} staged=${info.stagedVersion}")
        }
    }

    /** The tunnel reported a new state for [host] (on the main thread). */
    private fun stateChanged(host: String, state: ServerState) {
        val before = _states.value[host]
        _states.value += host to state
        if (before == null || before.connection.label() != state.connection.label()) {
            Log.i(TAG, "STATE host=$host ${state.connection.label()}")
        }
    }

    /** Sends the extension the tunnel's proxy and CA. */
    private suspend fun pushConfig() {
        val proxy = tunnel.await().proxyConfig()
        Engine.configure(ProxyConfig(proxy.port.toInt(), proxy.password, proxy.caDer))
    }

    /** Waits for the running tunnel. Throws if it couldn't start. */
    suspend fun tunnel(): Tunnel = tunnel.await()

    fun find(host: String): SavedApp? = apps.value?.find { it.host == host }

    /**
     * Whether the server behind [link] (a link or a saved app's host)
     * answers and lets this phone in. Gives up after 10 s.
     */
    suspend fun probe(link: String): ProbeResult {
        val result = tunnel().probe(link)
        Log.i(TAG, "PROBE ${link.take(60)} ${result.label()}")
        return result
    }

    /**
     * Dials [host] now (or answers at once if connected) and returns its
     * state once the attempt is over, within 15 s.
     *
     * A signed app has no server: if the tunnel doesn't have its files
     * (restoring found none and couldn't fetch them), this installs it
     * again, and once it is there it counts as connected.
     *
     * @throws TunnelException if the tunnel doesn't serve [host], or a
     * signed app can't be installed.
     */
    suspend fun retry(host: String): ServerState {
        val app = find(host)
        if (app != null && app.signed) {
            val tunnel = tunnel()
            if (tunnel.signedApp(host) == null) {
                tunnel.addLink(app.link)
                Log.i(TAG, "SIGNED_APP_REINSTALLED $host")
            }
            return ServerState(ConnectionState.Connected(ConnectionPath.DIRECT, 0u), null, 0uL)
        }
        val state = tunnel().retry(host)
        Log.i(TAG, "RETRY $host ${state.connection.label()}")
        return state
    }

    /** What the tunnel has of the signed app at [host]; null if it isn't one it has. */
    suspend fun signedApp(host: String): SignedAppInfo? = tunnel().signedApp(host)

    /**
     * Looks for a newer version of the signed app at [host] and fetches
     * it; it applies at the next page load.
     *
     * @throws TunnelException if the source can't be reached or has
     * something invalid.
     */
    suspend fun checkUpdate(host: String): UpdateResult {
        val result = try {
            tunnel().checkUpdate(host)
        } catch (e: TunnelException) {
            Log.i(TAG, "UPDATE_CHECK $host failed: $e")
            throw e
        }
        Log.i(TAG, "UPDATE_CHECK $host $result")
        return result
    }

    /**
     * Checks every saved signed app that has a source, one after the
     * other; failures are kept as each app's last check. Returns how many
     * were checked.
     */
    /**
     * [checkAllUpdates] for the list's menu: in Kith's scope, so leaving
     * the screen doesn't cancel it, then says how it went in a toast.
     */
    fun checkAllUpdatesAndSay(context: Context) {
        val app = context.applicationContext
        scope.launch {
            val checked = checkAllUpdates()
            val text = if (checked == 0) "No app has a source to check" else "Checked $checked"
            Toast.makeText(app, text, Toast.LENGTH_SHORT).show()
        }
    }

    suspend fun checkAllUpdates(): Int {
        apps.first { it != null }
        val tunnel = tunnel()
        val hosts = apps.value.orEmpty().filter { it.signed }.map { it.host }
            .filter { tunnel.signedApp(it)?.source != null }
        for (host in hosts) {
            try {
                checkUpdate(host)
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                // Kept as its last check.
            }
        }
        return hosts.size
    }

    /**
     * The escape hatch: updates the signed app at [host] from [link] (its
     * `kith://add` link with another source, or an https URL) and, if
     * that works, makes it the app's source, also the one saved to
     * install it again from.
     *
     * @throws TunnelException if the link isn't one for this app, or its
     * source doesn't have the app.
     */
    suspend fun updateFrom(host: String, link: String): UpdateResult {
        // The tunnel saves the source that worked as the app's.
        val result = tunnel().updateFrom(host, link)
        Log.i(TAG, "UPDATE_FROM $host $result")
        syncApps()
        return result
    }

    /**
     * Updates the signed app at [host] from the `.kith` file at [uri],
     * which must be this app's.
     *
     * @return what installing it did: a newer version waits for the next
     * page load ([BundleResult.Staged]).
     * @throws IOException if the file can't be read.
     * @throws TunnelException if it isn't a bundle of this app.
     */
    suspend fun updateFromFile(host: String, uri: Uri): BundleResult {
        val copy = withContext(Dispatchers.IO) { Bundles.copy(context, uri) }
        try {
            val info = withContext(Dispatchers.IO) { inspectBundle(copy.path) }
            if (info.app.host != host) throw TunnelException.InvalidApp("the file has another app, ${info.app.host}")
            val result = tunnel().addBundle(copy.path)
            Log.i(TAG, "UPDATE_FROM_FILE $host $result")
            return result
        } finally {
            copy.delete()
        }
    }

    /**
     * Dials every app the tunnel reports unreachable now (in the
     * background), e.g. when the list comes to the foreground: its
     * background dialling stops after five minutes without use.
     */
    fun retryUnreachable() {
        for ((host, state) in states.value) {
            if (state.connection !is ConnectionState.Unreachable || find(host) == null) continue
            background("RETRY_FAILED $host") { retry(host) }
        }
    }

    /**
     * Adds an app from [link] (pairing if it carries an invite) and saves
     * it, as [name] if the user named it (null: the manifest's name, once
     * known). An app that is saved already is returned as is, after
     * pairing again if the link has an invite (e.g. after the server
     * removed this phone).
     *
     * Then fetches its manifest in the background (best effort: the
     * window's first load fills the cache otherwise).
     *
     * @throws TunnelException with the reason adding failed.
     */
    suspend fun add(link: String, name: String?): SavedApp =
        // In Kith's scope, so a pairing that went through is saved even if
        // the screen that asked is gone.
        scope.async { addNow(link, name) }.await()

    private suspend fun addNow(link: String, name: String?): SavedApp {
        val added = tunnel().addApp(link, name)
        syncApps()
        if (added.added) addedNew(added.app)
        return added.app
    }

    /**
     * Installs the signed app in the `.kith` file at [path] (a copy in the
     * cache, deleted afterwards), or updates the saved one from it, and
     * saves a new one as [name] if the user named it.
     *
     * @return the app, and whether a newer version than the phone had is
     * waiting for its next page load.
     * @throws TunnelException with the reason installing failed.
     */
    suspend fun addBundle(path: String, name: String?): Pair<SavedApp, Boolean> =
        scope.async { addBundleNow(path, name) }.await()

    private suspend fun addBundleNow(path: String, name: String?): Pair<SavedApp, Boolean> {
        val added = try {
            tunnel().addAppBundle(path, name)
        } finally {
            File(path).delete()
        }
        syncApps()
        if (added.added) addedNew(added.app)
        return added.app to added.staged
    }

    /** The tunnel just added and saved [app]. */
    private suspend fun addedNew(app: SavedApp) {
        if (app.signed) tunnel().signedApp(app.host)?.let { _signed.value += app.host to it }
        background("SHORTCUT_FAILED ${app.host}") { withContext(Dispatchers.IO) { Shortcuts.added(context, app) } }
    }

    /**
     * Removes an app with its backends: from the tunnel and the list, and
     * clears their origins' data (cookies, storage, cache, service
     * workers).
     */
    fun remove(host: String) {
        scope.launch {
            try {
                removeNow(host)
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                Log.e(TAG, "REMOVE_FAILED $host: $e", e)
            }
        }
    }

    private suspend fun removeNow(host: String) {
        // The tunnel unregisters every host of the app and deletes its icons
        // (and writes the list: off the main thread).
        val removed = withContext(Dispatchers.IO) { tunnel().removeApp(host) }
        syncApps()
        val backends = removed?.backends.orEmpty().map { it.host }
        _states.value -= (backends + host).toSet()
        _signed.value -= host
        try {
            withContext(Dispatchers.IO) { Shortcuts.removed(context, host) }
        } catch (e: Exception) {
            Log.e(TAG, "SHORTCUT_FAILED $host: $e")
        }
        for (origin in backends + host) clearOrigin(origin)
        Log.i(TAG, "APP_REMOVED host=$host")
    }

    /** Clears [host]'s data, logging a failure. */
    private suspend fun clearOrigin(host: String) {
        try {
            Engine.runtime(context).storageController
                .clearDataFromHost(host, StorageController.ClearFlags.ALL)
                .await()
        } catch (e: Exception) {
            Log.e(TAG, "clearing data of $host failed: $e")
        }
    }

    /**
     * Adds the server behind [link] as a backend of the app at [appHost]
     * (pairing with the phone's identity for that pair if the link has an
     * invite) and saves it, as [name] if given. A server that is a backend
     * of the app already is returned as is, after pairing again if the
     * link has an invite. The app's pages see it on `kith.backends` once
     * this returns.
     *
     * @throws TunnelException with the reason adding failed (also for the
     *   app's own server, or an app that isn't on the list).
     */
    suspend fun addBackend(appHost: String, link: String, name: String?): SavedBackend =
        scope.async { addBackendNow(appHost, link, name) }.await()

    private suspend fun addBackendNow(appHost: String, link: String, name: String?): SavedBackend {
        val backend = tunnel().addAppBackend(appHost, link, name)
        // Its pages see it on kith.backends from now on.
        syncApps()
        return backend
    }

    /**
     * Removes the backend at [host] from the app at [appHost]: from the
     * tunnel and the list, and clears its origin's data.
     */
    fun removeBackend(appHost: String, host: String) {
        background("REMOVE_BACKEND_FAILED $host") {
            withContext(Dispatchers.IO) { tunnel().removeAppBackend(appHost, host) }
            syncApps()
            _states.value -= host
            clearOrigin(host)
        }
    }

    /** A page's `kith.addBackend(link)`, waiting for the user in its window. */
    data class BackendRequest(val id: Long, val appHost: String, val link: String)

    private val _backendRequests = MutableStateFlow<Map<String, BackendRequest>>(emptyMap())

    /** Requests waiting for the user, by app host: at most one per app. */
    val backendRequests: StateFlow<Map<String, BackendRequest>> = _backendRequests.asStateFlow()

    /** Hosts of the app windows that are started (visible). */
    private val visibleWindows = mutableMapOf<String, Int>()

    /** The window of [host] became visible ([visible]) or stopped being. */
    fun windowVisible(host: String, visible: Boolean) {
        val count = (visibleWindows[host] ?: 0) + if (visible) 1 else -1
        if (count > 0) {
            visibleWindows[host] = count
            return
        }
        visibleWindows.remove(host)
        // Nobody is there to answer: the page hears no.
        _backendRequests.value[host]?.let { request ->
            _backendRequests.value -= host
            Engine.backendResult(request.id, "cancelled")
            Log.i(TAG, "BACKEND_REQUEST_CANCELLED app=$host (window hidden)")
        }
    }

    /**
     * A page of [appHost] asked to add [link] as a backend. Its window
     * asks the user, if it is visible; otherwise the request fails.
     */
    fun backendRequested(id: Long, appHost: String, link: String) {
        val tunnel = running
        val refuse = when {
            tunnel == null -> "Kith isn't ready"
            else -> tunnel.backendRequestRefusal(appHost, link)
        } ?: when {
            appHost !in visibleWindows -> "the app's window isn't in front"
            appHost in _backendRequests.value -> "another request is waiting for the user"
            else -> null
        }
        if (refuse != null) {
            Log.i(TAG, "BACKEND_REQUEST_REFUSED app=$appHost $refuse")
            Engine.backendResult(id, "error", error = refuse)
            return
        }
        Log.i(TAG, "BACKEND_REQUEST app=$appHost")
        _backendRequests.value += appHost to BackendRequest(id, appHost, link)
    }

    /**
     * The user answered [request]: [accepted] adds the backend (as [name])
     * and tells the page. Returns an error message if adding failed (the
     * page is told too).
     */
    suspend fun answerBackendRequest(request: BackendRequest, accepted: Boolean, name: String? = null): String? =
        // In Kith's scope: the page hears the answer even if the dialog is gone.
        scope.async { answerNow(request, accepted, name) }.await()

    private suspend fun answerNow(request: BackendRequest, accepted: Boolean, name: String?): String? {
        if (_backendRequests.value[request.appHost] != request) return null
        // Answered: hiding the window can't cancel it any more.
        _backendRequests.value -= request.appHost
        if (!accepted) {
            Engine.backendResult(request.id, "cancelled")
            Log.i(TAG, "BACKEND_REQUEST_CANCELLED app=${request.appHost}")
            return null
        }
        return try {
            val backend = addBackend(request.appHost, request.link, name)
            Engine.backendResult(request.id, "added", host = backend.host)
            null
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            Log.e(TAG, "BACKEND_REQUEST_FAILED app=${request.appHost}: $e")
            Engine.backendResult(request.id, "error", error = describe(e))
            describe(e)
        }
    }

    /**
     * Waits until `.alt` hosts can load: the extension has the tunnel's
     * proxy and trusts its CA. Returns false on timeout (then a load fails
     * closed rather than going anywhere else).
     */
    suspend fun awaitReady(): Boolean =
        withTimeoutOrNull(READY_TIMEOUT) { Engine.awaitConfigured() } != null

    /**
     * The window of [host] was opened (created, or brought back): records
     * when, and makes it the first recent shortcut.
     */
    fun opened(host: String) {
        background("OPENED_FAILED $host") {
            val app = withContext(Dispatchers.IO) { tunnel().appOpened(host) } ?: return@background
            syncApps()
            withContext(Dispatchers.IO) { Shortcuts.opened(context, app) }
        }
    }

    /**
     * Asks the launcher to pin a shortcut to [host]; [unsupported] runs
     * (on the main thread) if it can't.
     */
    fun requestPin(host: String, unsupported: () -> Unit = {}) {
        background("SHORTCUT_FAILED $host") {
            val app = find(host) ?: return@background
            if (!withContext(Dispatchers.IO) { Shortcuts.requestPin(context, app) }) unsupported()
        }
    }

    /** "Show navigation bar" for [host]: true or false, or null to follow the manifest. */
    fun setShowBar(host: String, show: Boolean?) {
        background("SHOW_BAR_FAILED $host") {
            withContext(Dispatchers.IO) { tunnel().setShowBar(host, show) }
            syncApps()
            Log.i(TAG, "SHOW_BAR host=$host value=$show")
        }
    }

    /**
     * Clears [host]'s site data (cookies, storage, cache, service
     * workers), keeping the app. Returns when done; runs to the end even
     * if the caller goes away.
     */
    suspend fun clearData(host: String) {
        scope.async {
            Engine.runtime(context).storageController
                .clearDataFromHost(host, StorageController.ClearFlags.ALL)
                .await()
            Log.i(TAG, "DATA_CLEARED host=$host")
        }.await()
    }

    /**
     * The window of [host] loaded a page whose manifest Gecko processed
     * ([manifest], as JSON): the tunnel fetches the app's manifest again
     * when this changes, and the list follows, with the icons.
     */
    fun manifestSeen(host: String, manifest: String) {
        background("MANIFEST_FAILED $host") { tunnel().manifestSeen(host, manifest) }
    }

    /** Runs [block] in Kith's scope, logging (not throwing) a failure as [what]. */
    private fun background(what: String, block: suspend () -> Unit): Job = scope.launch {
        try {
            block()
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            Log.e(TAG, "$what: $e", e)
        }
    }

    /** A message for the user; logs keep the details. */
    fun describe(e: Throwable): String = when (e) {
        is TunnelException.InvalidLink -> "That isn't a Kith link or ticket."
        is TunnelException.PairingRefused -> when (e.reason) {
            PairRefusal.UNKNOWN_INVITE -> "The server doesn't know this invite. It may have been revoked or mistyped."
            PairRefusal.EXPIRED -> "This invite has expired. Ask for a new one."
            PairRefusal.USED_UP -> "This invite has been used already. Ask for a new one."
            PairRefusal.DENIED -> "The server refused this phone."
        }
        // A signed app's source (the tunnel says "fetching <url>: …").
        is TunnelException.Unreachable -> if (e.detail.startsWith("fetching ")) {
            "Couldn't download the app. Check the connection, or try again later."
        } else {
            "Couldn't reach the server. It may be offline; try again later."
        }
        is TunnelException.InvalidApp ->
            "The app's source doesn't have the app this link names: a signature or a file doesn't match."
        is TunnelException.NoSource ->
            "This app was installed from a file, and its files aren't on this phone. Open its .kith file to " +
                "install it again."
        is TunnelException.OlderVersion ->
            "That source has an older version of this app than this phone, so the app keeps getting updates " +
                "from where it does now."
        is TunnelException.Other -> "Something went wrong: ${e.detail}"
        else -> "Something went wrong: ${e.message ?: e::class.simpleName}"
    }

    private val READY_TIMEOUT = 30.seconds
}

/**
 * For logs: `idle`, `connecting`, `connected path=direct`,
 * `unreachable error=…` or `not_paired`. Round-trip times are left out,
 * so labels only differ when the state does.
 */
fun ConnectionState.label(): String = when (this) {
    ConnectionState.Idle -> "idle"
    ConnectionState.Connecting -> "connecting"
    is ConnectionState.Connected -> "connected path=${path.name.lowercase()}"
    is ConnectionState.Unreachable -> "unreachable error=$error"
    is ConnectionState.NotPaired -> "not_paired"
}

/** For logs: `reachable`, `not_paired` or `unreachable (<reason>)`. */
fun ProbeResult.label(): String = when (this) {
    ProbeResult.Reachable -> "reachable"
    ProbeResult.NotPaired -> "not_paired"
    is ProbeResult.Unreachable -> "unreachable ($reason)"
}
