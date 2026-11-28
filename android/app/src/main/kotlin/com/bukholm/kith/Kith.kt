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
import kotlinx.coroutines.awaitAll
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import org.mozilla.geckoview.StorageController
import uniffi.tunnel_ffi.BundleResult
import uniffi.tunnel_ffi.ConnectionPath
import uniffi.tunnel_ffi.ConnectionState
import uniffi.tunnel_ffi.LinkInfo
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
import uniffi.tunnel_ffi.inspectLink
import java.io.File
import java.io.IOException
import kotlin.coroutines.cancellation.CancellationException
import kotlin.time.Duration.Companion.minutes
import kotlin.time.Duration.Companion.seconds

/**
 * The process-wide app controller: the saved app list, the in-app tunnel
 * and the extension's config. Started by whichever activity comes first.
 *
 * On start it loads the list (at once: a window opened cold from a
 * shortcut needs its app and cached manifest for its first frame), then
 * re-adds every saved app to the tunnel (each on its own, so a bad entry
 * only loses that app) and sends the extension the proxy and every host.
 * Each add or remove sends the new full host list.
 *
 * Manifests: the window reports what Gecko found ([manifestSeen]); our own
 * fetch ([ManifestFetcher]) runs right after adding an app, when Gecko's
 * manifest changed, and once per process per app (for display_override,
 * which Gecko drops). Icons are downloaded when the chosen one changes or
 * its file is missing, and shortcuts follow the label and icon.
 *
 * Connections: the tunnel reports each app's state ([states]); the
 * windows, the list and the dialogs show it. When a connection last
 * worked is saved on the list ([SavedApp.lastSeen]): soon after it
 * changes, and every few minutes while connected, not on every change.
 * Retrying is the tunnel's job (it dials unreachable servers again in the
 * background); [retry] is for "try now".
 *
 * Use from the main thread. Every write to the list goes through
 * [changes], in order.
 */
object Kith {
    private val scope = MainScope()
    private var started = false
    private lateinit var context: Context
    private lateinit var store: AppStore
    /** Serializes changes to the list and the store file. */
    private val changes = Mutex()

    private val tunnel = CompletableDeferred<Tunnel>()
    private val fetcher by lazy { ManifestFetcher(Engine.runtime(context)) }
    /**
     * Apps whose manifest was fetched from the server in this process
     * (successfully: a failed fetch at add time doesn't count).
     */
    private val refreshed = mutableSetOf<String>()
    /** Running manifest fetches, by host. */
    private val fetching = mutableMapOf<String, Job>()
    /** One icon download at a time per app. */
    private val iconLocks = mutableMapOf<String, Mutex>()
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

    /** Last-seen times newer than the list's, waiting to be saved, by host. */
    private val unsavedSeen = mutableMapOf<String, Long>()
    private var savingSeen: Job? = null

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
        store = AppStore(this.context)
        // Small, and windows need it before their first frame.
        val saved = store.load()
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
            restore(started, saved)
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
            _signed.value = saved.filter { it.signed }
                .mapNotNull { app -> started.signedApp(app.host)?.let { app.host to it } }
                .toMap()
            tunnel.complete(started)
            pushConfig()
            refreshSeen()
        }
    }

    /** The tunnel reported a change to the signed app at [host]. */
    private fun signedChanged(host: String, info: SignedAppInfo) {
        // Unsaved ones too: the debug test browser's.
        val before = _signed.value[host]
        _signed.value += host to info
        pushStates()
        if (before?.stagedVersion != info.stagedVersion || before?.version != info.version) {
            Log.i(TAG, "SIGNED host=$host version=${info.version} staged=${info.stagedVersion}")
        }
    }

    /** The tunnel reported a new state for [host] (on the main thread). */
    private fun stateChanged(host: String, state: ServerState) {
        val before = _states.value[host]
        _states.value += host to state
        pushStates()
        if (before == null || before.connection.label() != state.connection.label()) {
            Log.i(TAG, "STATE host=$host ${state.connection.label()}")
        }
        state.lastConnectedMs?.let { seen(host, it) }
    }

    /**
     * A connection to [host] worked at [ms]: saved with the list within
     * [SEEN_SAVE_DELAY], together with any others by then.
     */
    private fun seen(host: String, ms: Long) {
        val app = find(host) ?: return
        if (ms <= (app.lastSeen ?: Long.MIN_VALUE) || ms <= (unsavedSeen[host] ?: Long.MIN_VALUE)) return
        unsavedSeen[host] = ms
        if (savingSeen?.isActive == true) return
        savingSeen = background("LAST_SEEN_FAILED") {
            delay(SEEN_SAVE_DELAY)
            val pending = unsavedSeen.toMap()
            unsavedSeen.clear()
            changes.withLock {
                val list = apps.value.orEmpty()
                val next = list.map { app ->
                    val ms = pending[app.host]
                    if (ms != null && ms > (app.lastSeen ?: Long.MIN_VALUE)) app.copy(lastSeen = ms) else app
                }
                if (next != list) {
                    withContext(Dispatchers.IO) { store.save(next) }
                    _apps.value = next
                }
            }
            Log.i(TAG, "LAST_SEEN_SAVED ${pending.keys.joinToString(",")}")
        }
    }

    /**
     * While connected, nothing is reported, so connected apps count as
     * seen now every [SEEN_REFRESH]: a process that is killed loses at
     * most that much.
     */
    private suspend fun refreshSeen() {
        while (true) {
            delay(SEEN_REFRESH)
            val now = System.currentTimeMillis()
            for ((host, state) in states.value) {
                if (state.connection is ConnectionState.Connected) seen(host, now)
            }
        }
    }

    /** Re-adds saved apps and their backends (no invites, so nothing is dialled yet). */
    private suspend fun restore(tunnel: Tunnel, saved: List<SavedApp>) {
        // Host to how to add it.
        val adds: List<Pair<String, suspend () -> Unit>> = saved.flatMap { app ->
            listOf<Pair<String, suspend () -> Unit>>(app.host to { tunnel.addLink(app.link) }) +
                app.backends.map { backend -> backend.host to { tunnel.addBackend(app.host, backend.link) } }
        }
        val failed = coroutineScope {
            adds.map { (host, add) ->
                async {
                    try {
                        add()
                        null
                    } catch (e: CancellationException) {
                        throw e
                    } catch (e: Exception) {
                        Log.e(TAG, "RESTORE_FAILED $host: $e")
                        host
                    }
                }
            }.awaitAll().filterNotNull()
        }
        Log.i(TAG, "APPS_RESTORED ${adds.size - failed.size}/${adds.size}")
    }

    /**
     * Sends the extension every host's state and every app's backends, for
     * the pages' `window.kith`.
     */
    private fun pushStates() {
        val saved = apps.value.orEmpty().associate { it.host to it.backends }
        val backends = (saved.keys + unsavedBackends.keys).associateWith { host ->
            saved[host].orEmpty() + unsavedBackends[host].orEmpty()
        }
        Engine.setStates(_states.value, backends, _signed.value)
    }

    /** Backends the debug test browser added without saving, by app host. */
    private val unsavedBackends = mutableMapOf<String, List<SavedBackend>>()

    /**
     * For the debug test browser: lists [host], already added to the
     * tunnel, as a backend of [appHost] on its pages' `kith.backends`,
     * without saving it.
     */
    @MainThread
    internal fun addUnsavedBackend(appHost: String, host: String) {
        val backend = SavedBackend(host, link = "", name = null, added = System.currentTimeMillis())
        unsavedBackends[appHost] = unsavedBackends[appHost].orEmpty().filter { it.host != host } + backend
        pushStates()
    }

    /**
     * Sends the extension the proxy and every host the tunnel serves (also
     * after the debug build's test browser adds links of its own).
     */
    internal suspend fun pushConfig() {
        val tunnel = tunnel.await()
        val proxy = tunnel.proxyConfig()
        Engine.configure(ProxyConfig(proxy.port.toInt(), proxy.username, proxy.password), tunnel.hosts())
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
                pushConfig()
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
        val result = tunnel().updateFrom(host, link)
        Log.i(TAG, "UPDATE_FROM $host $result")
        val source = tunnel().signedApp(host)?.source
        if (source != null) {
            update(host) { app ->
                app.copy(link = inspectLink("kith://add?app=${app.endpointId}&src=${Uri.encode(source)}").savedLink)
            }
        }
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
    suspend fun add(link: String, info: LinkInfo, name: String?): SavedApp =
        // In Kith's scope, so a pairing that went through is saved even if
        // the screen that asked is gone.
        scope.async { addNow(link, info, name) }.await()

    private suspend fun addNow(link: String, info: LinkInfo, name: String?): SavedApp {
        apps.first { it != null }
        find(info.host)?.let { saved ->
            if (info.hasInvite) {
                tunnel().addLink(link)
                Log.i(TAG, "APP_PAIRED_AGAIN host=${saved.host}")
            }
            return saved
        }
        val host = tunnel().addLink(link)
        return saveNew(host, info, name)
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
    suspend fun addBundle(path: String, info: LinkInfo, name: String?): Pair<SavedApp, Boolean> =
        scope.async { addBundleNow(path, info, name) }.await()

    private suspend fun addBundleNow(path: String, info: LinkInfo, name: String?): Pair<SavedApp, Boolean> {
        apps.first { it != null }
        val result = try {
            tunnel().addBundle(path)
        } finally {
            File(path).delete()
        }
        Log.i(TAG, "BUNDLE_ADDED host=${info.host} $result")
        val staged = result is BundleResult.Staged
        find(info.host)?.let { return it to staged }
        return saveNew(info.host, info, name) to staged
    }

    /** Saves the app the tunnel just added at [host], and tells everyone. */
    private suspend fun saveNew(host: String, info: LinkInfo, name: String?): SavedApp {
        val app = SavedApp(
            host = host,
            link = info.savedLink,
            name = name?.trim()?.ifEmpty { null } ?: defaultName(info.endpointId),
            added = System.currentTimeMillis(),
            named = !name.isNullOrBlank(),
        )
        changes.withLock {
            val list = (apps.value.orEmpty().filter { it.host != host }) + app
            withContext(Dispatchers.IO) { store.save(list) }
            _apps.value = list
        }
        Log.i(TAG, "APP_ADDED host=$host name=${app.name} named=${app.named}")
        if (app.signed) {
            tunnel().signedApp(host)?.let { _signed.value += host to it }
            Updates.schedule(context, apps.value.orEmpty())
        }
        pushConfig()
        background("SHORTCUT_FAILED $host") { withContext(Dispatchers.IO) { Shortcuts.added(context, app) } }
        refresh(host)
        return app
    }

    /**
     * Removes an app with its backends: from the tunnel, the list and the
     * extension's allowlist, and clears their origins' data (cookies,
     * storage, cache, service workers).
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
        val backends = find(host)?.backends.orEmpty().map { it.host }
        changes.withLock {
            val list = apps.value.orEmpty().filter { it.host != host }
            withContext(Dispatchers.IO) { store.save(list) }
            _apps.value = list
        }
        fetching.remove(host)?.cancel()
        refreshed.remove(host)
        _states.value -= (backends + host).toSet()
        _signed.value -= host
        pushStates()
        Updates.schedule(context, apps.value.orEmpty())
        unsavedSeen.remove(host)
        try {
            withContext(Dispatchers.IO) { Shortcuts.removed(context, host) }
        } catch (e: Exception) {
            Log.e(TAG, "SHORTCUT_FAILED $host: $e")
        }
        tunnel().removeApp(host)
        pushConfig()
        for (origin in backends + host) clearOrigin(origin)
        // An icon download in progress deletes its file itself once it finds the app gone.
        withContext(Dispatchers.IO) { AppIcons.delete(context, host) }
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
        apps.first { it != null }
        val app = find(appHost) ?: throw TunnelException.Other("$appHost isn't on the list")
        val info = uniffi.tunnel_ffi.inspectLink(link)
        // Registers it in the tunnel (and pairs) before anything is saved.
        val host = tunnel().addBackend(appHost, link)
        app.backends.find { it.host == host }?.let { saved ->
            Log.i(TAG, "BACKEND_PAIRED_AGAIN host=$host")
            return saved
        }
        val backend = SavedBackend(
            host = host,
            link = info.savedLink,
            name = name?.trim()?.ifEmpty { null },
            added = System.currentTimeMillis(),
        )
        val (_, after) = update(appHost) { it.copy(backends = it.backends.filter { b -> b.host != host } + backend) }
            ?: run {
                // The app was removed meanwhile.
                tunnel().remove(host)
                throw TunnelException.Other("$appHost isn't on the list")
            }
        Log.i(TAG, "BACKEND_ADDED app=$appHost host=$host backends=${after.backends.size}")
        pushConfig()
        pushStates()
        return backend
    }

    /**
     * Removes the backend at [host] from the app at [appHost]: from the
     * tunnel, the list and the allowlist, and clears its origin's data.
     */
    fun removeBackend(appHost: String, host: String) {
        background("REMOVE_BACKEND_FAILED $host") {
            update(appHost) { it.copy(backends = it.backends.filter { b -> b.host != host }) }
            _states.value -= host
            pushStates()
            tunnel().remove(host)
            pushConfig()
            clearOrigin(host)
            Log.i(TAG, "BACKEND_REMOVED app=$appHost host=$host")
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
        val server = runCatching { uniffi.tunnel_ffi.inspectLink(link) }.getOrNull()
        val refuse = when {
            find(appHost) == null -> "not an app on the list"
            server == null -> "not a Kith link"
            server.host == appHost -> "that is the app's own server"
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
     * Waits until [host] can load: the tunnel serves it and the extension
     * has it on the allowlist. Returns false on timeout (then a load fails
     * closed rather than going anywhere else).
     */
    suspend fun awaitReady(host: String): Boolean =
        withTimeoutOrNull(READY_TIMEOUT) { Engine.awaitHosts(listOf(host)) } != null

    fun defaultName(endpointId: String) = com.bukholm.kith.defaultName(endpointId)

    /**
     * The window of [host] was opened (created, or brought back): records
     * when, and makes it the first recent shortcut.
     */
    fun opened(host: String) {
        background("OPENED_FAILED $host") {
            val (_, app) = update(host) { it.copy(lastOpened = System.currentTimeMillis()) } ?: return@background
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
            update(host) { it.copy(showBar = show) }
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
     * ([AppManifest.fromGecko], already checked to be this app's). Saves
     * it if it differs from the cache (keeping the cached
     * display_override), then fetches icons and updates shortcuts as
     * needed. Our own fetch follows when it changed, and on the first
     * report in this process.
     */
    fun manifestSeen(host: String, manifest: AppManifest) {
        background("MANIFEST_FAILED $host") {
            var changed = false
            val (before, after) = update(host) { app ->
                val cached = app.manifest
                changed = cached == null || !cached.sameAs(manifest)
                if (!changed && cached?.source == AppManifest.Source.GECKO) {
                    app
                } else {
                    app.copy(
                        manifest = manifest
                            .copy(displayOverride = cached?.displayOverride.orEmpty())
                            .keepingFilesOf(cached),
                    )
                }
            } ?: return@background
            Log.i(TAG, "MANIFEST host=$host source=gecko changed=$changed display=${after.display.value}")
            manifestStored(before, after)
            if (changed || host !in refreshed) refresh(host)
        }
    }

    /** Fetches [host]'s manifest ourselves, unless that's running already. */
    private fun refresh(host: String) {
        if (fetching[host]?.isActive == true) return
        fetching[host] = background("MANIFEST_FETCH_FAILED $host") {
            if (!awaitReady(host)) {
                Log.w(TAG, "MANIFEST_FETCH host=$host result=not_ready")
                return@background
            }
            val fetched = fetcher.manifest(host) ?: return@background
            refreshed.add(host)
            var changed = false
            val (before, after) = update(host) { app ->
                val cached = app.manifest
                // With Gecko's manifest cached, only display_override is new.
                val next = if (cached?.source == AppManifest.Source.GECKO) {
                    cached.copy(displayOverride = fetched.displayOverride)
                } else {
                    fetched.keepingFilesOf(cached)
                }
                changed = cached == null || !cached.sameAs(next) || cached.displayOverride != next.displayOverride
                if (changed) app.copy(manifest = next) else app
            } ?: return@background
            Log.i(TAG, "MANIFEST host=$host source=fetch changed=$changed display=${after.display.value}")
            manifestStored(before, after)
        }
    }

    /**
     * After a manifest was stored: downloads icons that are missing, and
     * updates shortcuts if the label or an icon changed.
     */
    private suspend fun manifestStored(before: SavedApp, after: SavedApp) {
        // Null: removed meanwhile (its shortcuts are disabled; leave them).
        val app = downloadIcons(after.host) ?: return
        val iconsOf = { a: SavedApp -> a.manifest?.icon?.file to a.manifest?.maskable?.file }
        if (app.label != before.label || app.shortLabel != before.shortLabel || iconsOf(app) != iconsOf(before)) {
            withContext(Dispatchers.IO) { Shortcuts.update(context, app) }
        }
    }

    /**
     * Downloads [host]'s chosen icons that have no file yet (or lost it),
     * and deletes files no longer used. Returns the app as it is after.
     */
    private suspend fun downloadIcons(host: String): SavedApp? = iconLock(host).withLock {
        for (kind in IconKind.entries) {
            val app = find(host) ?: return@withLock null
            val icon = app.manifest?.icon(kind) ?: continue
            val present = withContext(Dispatchers.IO) { AppIcons.file(context, host, icon) != null }
            if (present) continue
            val bytes = fetcher.icon(host, icon.src) ?: continue
            val file = withContext(Dispatchers.IO) { AppIcons.store(context, host, kind, icon.src, bytes) }
            if (file == null) {
                Log.w(TAG, "ICON_REJECTED host=$host kind=${kind.purpose} src=${icon.src}")
                continue
            }
            if (find(host) == null) {
                // Removed meanwhile.
                withContext(Dispatchers.IO) { AppIcons.delete(context, host) }
                return@withLock null
            }
            update(host) { a ->
                val manifest = a.manifest
                val current = manifest?.icon(kind)
                if (current?.src == icon.src) a.copy(manifest = manifest.withIcon(kind, current.copy(file = file))) else a
            }
            Log.i(TAG, "ICON_SAVED host=$host kind=${kind.purpose} file=$file src=${icon.src}")
        }
        val app = find(host) ?: return@withLock null
        val keep = setOfNotNull(app.manifest?.icon?.file, app.manifest?.maskable?.file)
        withContext(Dispatchers.IO) { AppIcons.prune(context, host, keep) }
        app
    }

    private fun iconLock(host: String) = iconLocks.getOrPut(host) { Mutex() }

    /**
     * Changes [host]'s entry with [change] and saves the list, if the app
     * is still on it and something changed. Returns the entry before and
     * after (the same when unchanged), or null if it isn't on the list.
     */
    private suspend fun update(host: String, change: (SavedApp) -> SavedApp): Pair<SavedApp, SavedApp>? =
        changes.withLock {
            val list = apps.value.orEmpty()
            val before = list.find { it.host == host } ?: return@withLock null
            val after = change(before)
            if (after != before) {
                val next = list.map { if (it.host == host) after else it }
                withContext(Dispatchers.IO) { store.save(next) }
                _apps.value = next
            }
            before to after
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
    private val SEEN_SAVE_DELAY = 15.seconds
    private val SEEN_REFRESH = 5.minutes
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
