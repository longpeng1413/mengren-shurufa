package app.qingjian.inputmethod.clipboard.files

import android.content.Context
import android.net.*
import android.os.Handler
import android.os.Looper
import app.qingjian.inputmethod.core.Native
import app.qingjian.inputmethod.clipboard.sync.ClipboardSync
import java.net.Inet4Address
import org.json.JSONArray
import org.json.JSONObject

/** 只公布当前默认物理网络及内核路由，VPN、蜂窝、无网络均立即撤销。 */
internal object LanNetwork {
    private var manager: ConnectivityManager? = null
    private val main = Handler(Looper.getMainLooper())
    private val reconnect = Runnable { ClipboardSync.reconnect() }
    private val callback = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(network: Network) = networkChanged()
        override fun onLost(network: Network) = networkChanged()
        override fun onLinkPropertiesChanged(network: Network, properties: LinkProperties) = networkChanged()
        override fun onCapabilitiesChanged(network: Network, caps: NetworkCapabilities) = networkChanged()
    }

    @Synchronized fun start(context: Context) {
        if (manager != null) return
        manager = context.getSystemService(ConnectivityManager::class.java)
        runCatching { manager?.registerDefaultNetworkCallback(callback) }.onFailure { manager = null }
        refresh()
    }

    @Synchronized fun stop() {
        main.removeCallbacks(reconnect)
        runCatching { manager?.unregisterNetworkCallback(callback) }
        manager = null
        runCatching { Native.lanFileNetwork("") }
    }

    /** 只同步局域网文件路由，不触发重连。 */
    @Synchronized fun refresh() {
        runCatching { Native.lanFileNetwork(runCatching { snapshot() }.getOrNull().orEmpty()) }
    }

    @Synchronized private fun networkChanged() {
        refresh()
        if (manager == null) return
        main.removeCallbacks(reconnect)
        main.postDelayed(reconnect, RECONNECT_DEBOUNCE_MS)
    }

    private fun snapshot(): String? {
        val cm = manager ?: return null
        val active = cm.activeNetwork ?: return null
        val caps = cm.getNetworkCapabilities(active) ?: return null
        if (caps.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR)) return null
        fun physical(network: Network): Boolean {
            val candidate = cm.getNetworkCapabilities(network) ?: return false
            return candidate.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN) &&
                !candidate.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR) &&
                (candidate.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) ||
                    candidate.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET))
        }
        val net = if (physical(active)) active else {
            if (!caps.hasTransport(NetworkCapabilities.TRANSPORT_VPN)) return null
            // VPN 仍须证明底层确是物理 LAN；选中的套接字单独交给该 Network，由内核决定是否允许。
            if (!caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) &&
                !caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET)) return null
            @Suppress("DEPRECATION")
            cm.allNetworks.singleOrNull(::physical) ?: return null
        }
        val link = cm.getLinkProperties(net) ?: return null
        val routes = JSONArray()
        link.routes.filter { it.destination.address is Inet4Address }.forEach {
            routes.put(JSONArray().put(it.destination.address.hostAddress).put(it.destination.prefixLength)
                .put(it.`interface` == link.interfaceName && (it.gateway?.isAnyLocalAddress ?: true)))
        }
        return JSONObject().put("handle",net.networkHandle).put("local",JSONArray(link.linkAddresses.map { it.address }
            .filterIsInstance<Inet4Address>().map { it.hostAddress })).put("routes",routes).toString()
    }

    private const val RECONNECT_DEBOUNCE_MS = 1_500L
}
