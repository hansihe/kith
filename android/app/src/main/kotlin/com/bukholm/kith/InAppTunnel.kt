package com.bukholm.kith

import android.content.Context
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.Network
import android.util.Log
import uniffi.tunnel_ffi.Tunnel
import uniffi.tunnel_ffi.initLogging

/**
 * The in-app SOCKS proxy and iroh connector (tunnel-ffi), one per process
 * like the GeckoRuntime. Started on first use and never stopped: the
 * process going away closes it.
 */
object InAppTunnel {
    private var tunnel: Tunnel? = null

    /**
     * Returns the running tunnel, starting it first if needed. Blocks
     * (Keystore, binding the proxy), so call it off the main thread.
     */
    @Synchronized
    fun get(context: Context): Tunnel = tunnel ?: start(context.applicationContext).also { tunnel = it }

    private fun start(context: Context): Tunnel {
        // Before the first Tunnel, which sets up logging with the default.
        DebugHooks.tunnelLogFilter()?.let { initLogging(it) }
        // Before any iroh endpoint exists, so its resolver uses the
        // system's DNS servers.
        KithNative.installContext(context)
        val master = MasterSecret(context).loadOrCreate()
        val tunnel = try {
            // Remembered direct addresses: local knowledge, never backed up.
            Tunnel(master, context.noBackupFilesDir.path)
        } finally {
            master.fill(0)
        }
        watchNetwork(context, tunnel)
        Log.i(TAG, "in-app tunnel started on port ${tunnel.proxyConfig().port}")
        return tunnel
    }

    /**
     * iroh can't see network changes on Android, so forward the system's:
     * a new default network, or new addresses or DNS servers on it. The
     * tunnel then also dials unreachable servers again at once.
     */
    private fun watchNetwork(context: Context, tunnel: Tunnel) {
        val connectivity = context.getSystemService(ConnectivityManager::class.java)
        // Registering reports the current network once; that isn't a change.
        // Offline, nothing is reported, so the first network is one.
        val offline = connectivity.activeNetwork == null
        connectivity.registerDefaultNetworkCallback(object : ConnectivityManager.NetworkCallback() {
            private var registered = offline
            private var current: Network? = null
            private var link: LinkProperties? = null

            override fun onAvailable(network: Network) {
                if (registered && current != network) changed("default network is now $network")
                registered = true
                current = network
                link = null
            }

            override fun onLost(network: Network) {
                registered = true
                if (network != current) return
                current = null
                link = null
                changed("lost $network")
            }

            override fun onLinkPropertiesChanged(network: Network, linkProperties: LinkProperties) {
                if (network != current) return
                val previous = link
                link = linkProperties
                if (previous != null && previous != linkProperties) changed("link properties of $network")
            }

            private fun changed(why: String) {
                Log.i(TAG, "network change: $why")
                tunnel.networkChanged()
            }
        })
    }
}

/**
 * The one JNI call outside uniffi: hands iroh's DNS resolver the app
 * context so it can read the system's DNS servers (Android has no
 * /etc/resolv.conf). Without it, iroh falls back to public resolvers.
 */
object KithNative {
    init {
        System.loadLibrary("tunnel_ffi")
    }

    external fun installContext(context: Context)
}
