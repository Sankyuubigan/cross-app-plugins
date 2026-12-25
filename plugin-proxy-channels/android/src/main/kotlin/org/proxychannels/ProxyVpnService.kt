package org.proxychannels

import android.app.PendingIntent
import android.content.Intent
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.net.VpnService
import android.os.Build
import android.os.ParcelFileDescriptor
import android.util.Log
import java.util.Collections

/**
 * VPN-режим (антислежка, приоритет №1):
 *  - только allowlist через addAllowedApplication (RU-приложения MAX/Avito/VK/
 *    банки/Госуслуги в список НЕ входят);
 *  - UID каждого входящего пакета проверяется через
 *    ConnectivityManager.getConnectionOwnerUid() (API 29+); пакеты от UID вне
 *    allowlist и INVALID_UID молча DROP;
 *  - все outbound-сокеты mihomo/byedpi/aether проходят protect(fd) через JNI.
 */
class ProxyVpnService : VpnService() {
    companion object {
        private const val TAG = "HydraVpn"
        const val ACTION_STOP = "org.proxychannels.STOP_VPN"
        @Volatile var active: Boolean = false
            private set
        @Volatile private var activeInstance: ProxyVpnService? = null

        /** JNI-callback из libmihomo.so: protect(fd) для каждого outbound-сокета. */
        @JvmStatic
        fun protectFd(fd: Int): Boolean {
            val svc = activeInstance ?: return false
            return try {
                svc.protect(fd)
            } catch (e: Exception) {
                false
            }
        }
    }

    private var tun: ParcelFileDescriptor? = null
    private var networkCallback: ConnectivityManager.NetworkCallback? = null
    private var allowedUids: IntArray = IntArray(0)

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == ACTION_STOP) {
            stopVpn()
            return START_NOT_STICKY
        }
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) {
            Log.e(TAG, "VPN mode requires API 29+ (getConnectionOwnerUid)")
            stopSelf()
            return START_NOT_STICKY
        }
        startVpn()
        registerNetworkCallback()
        return START_STICKY
    }

    private fun startVpn() {
        val session = ChannelsForegroundService.currentSession
        if (session == null) {
            Log.e(TAG, "no active proxy-only session; refusing to build VPN without SOCKS upstream")
            stopSelf()
            return
        }
        val builder = Builder()
            .setSession("Channels")
            .setMtu(1500)
            .addAddress("10.111.222.1", 30)
            .addRoute("0.0.0.0", 0)
            .addDnsServer("1.1.1.1")
            // Loopback и собственный пакет исключены из TUN.
            .addDisallowedApplication(packageName)
        // Allowlist: перечисление разрешённых пакетов передаётся из настроек хоста.
        // Fail-closed: пустой allowlist нельзя трактовать как «весь трафик в VPN».
        val packages = allowlistedPackages()
        if (packages.isEmpty()) {
            Log.e(TAG, "empty VPN allowlist; refusing to establish TUN")
            stopSelf()
            return
        }
        for (pkg in packages) {
            try {
                builder.addAllowedApplication(pkg)
            } catch (e: Exception) {
                Log.w(TAG, "skip allowlist package: $pkg")
            }
        }
        refreshAllowedUids(packages)
        val launch = packageManager.getLaunchIntentForPackage(packageName)
        if (launch != null) {
            builder.setConfigureIntent(
                PendingIntent.getActivity(this, 0, launch, PendingIntent.FLAG_IMMUTABLE)
            )
        }
        tun = builder.establish()
        if (tun == null) {
            Log.e(TAG, "VpnService.Builder.establish() returned null")
            stopSelf()
            return
        }
        active = true
        activeInstance = this
        // startForegroundService() на API 26+ требует startForeground() за 5с,
        // иначе RemoteServiceException (VpnService — обычный Service).
        ensureNotificationChannel()
        val notification = android.app.Notification.Builder(this, ChannelsForegroundService.CHANNEL_ID)
            .setContentTitle("Hydra VPN")
            .setContentText("Allowlist tunnel active")
            .setSmallIcon(android.R.drawable.stat_sys_upload_done)
            .build()
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            startForeground(2, notification, android.content.pm.ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE)
        } else {
            startForeground(2, notification)
        }
        if (!ProxyNative.startVpnTunnel(tun!!.fd, session.port, session.user, session.pass)) {
            Log.e(TAG, "native tunnel failed to start")
            stopVpn()
        }
    }

    /** Пакетный фильтр UID: вызывается нативным TUN-циклом (hev-socks5-tunnel). */
    @Suppress("unused")
    fun isUidAllowed(protocol: Int, srcIp: String, srcPort: Int, dstIp: String, dstPort: Int): Boolean {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) return false
        val cm = getSystemService(ConnectivityManager::class.java) ?: return false
        val uid = try {
            val local = java.net.InetSocketAddress(java.net.InetAddress.getByName(srcIp), srcPort)
            val remote = java.net.InetSocketAddress(java.net.InetAddress.getByName(dstIp), dstPort)
            cm.getConnectionOwnerUid(protocol, local, remote)
        } catch (e: Exception) {
            android.os.Process.INVALID_UID
        }
        if (uid == android.os.Process.INVALID_UID) return false
        return allowedUids.binarySearch(uid) >= 0
    }

    /** Хост пишет allowlist в SharedPreferences("proxy_channels", allowed_packages CSV). */
    private fun allowlistedPackages(): Set<String> {
        val raw = getSharedPreferences("proxy_channels", MODE_PRIVATE)
            .getString("allowed_packages", "") ?: ""
        return raw.split(',')
            .map { it.trim() }
            .filter { it.isNotEmpty() }
            .toSet()
    }

    private fun ensureNotificationChannel() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            val mgr = getSystemService(android.app.NotificationManager::class.java) ?: return
            if (mgr.getNotificationChannel(ChannelsForegroundService.CHANNEL_ID) == null) {
                mgr.createNotificationChannel(
                    android.app.NotificationChannel(
                        ChannelsForegroundService.CHANNEL_ID,
                        "Channels",
                        android.app.NotificationManager.IMPORTANCE_LOW,
                    )
                )
            }
        }
    }

    private fun refreshAllowedUids(packages: Set<String>) {
        val uids = ArrayList<Int>(packages.size)
        for (pkg in packages) {
            try {
                val info = packageManager.getPackageInfo(pkg, 0)
                val uid = info.applicationInfo?.uid ?: continue
                uids.add(uid)
            } catch (e: Exception) {
                Log.w(TAG, "cannot resolve allowlist uid for $pkg")
            }
        }
        allowedUids = uids.distinct().sorted().toIntArray()
    }

    private fun registerNetworkCallback() {
        val cm = getSystemService(ConnectivityManager::class.java) ?: return
        val cb = object : ConnectivityManager.NetworkCallback() {
            override fun onAvailable(network: Network) {
                // Wi-Fi <-> LTE: пересобрать TUN, не оставляя утечек.
                Log.i(TAG, "network changed -> rebuild VPN")
                rebuildTun()
            }
        }
        val req = NetworkRequest.Builder()
            .addCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
            .build()
        cm.registerNetworkCallback(req, cb)
        networkCallback = cb
    }

    private fun rebuildTun() {
        val session = ChannelsForegroundService.currentSession ?: return
        val old = tun
        // Меняется только TUN (Wi-Fi <-> LTE); proxy-only mihomo остаётся жив
        // и продолжает слушать loopback-порт сессии. Перезапускаем лишь hev-туннель.
        ProxyNative.stopVpnTunnel()
        old?.close()
        tun = null
        active = false
        startVpn()
        if (active) Log.i(TAG, "VPN rebuilt on ${session.port}")
    }

    override fun onRevoke() {
        // Система отозвала VPN (другой VPN / профиль работы) — честно гасим.
        stopVpn()
        super.onRevoke()
    }

    private fun stopVpn() {
        active = false
        try { stopForeground(true) } catch (_: Exception) {}
        ProxyNative.stopVpnTunnel()
        activeInstance = null
        networkCallback?.let {
            try { getSystemService(ConnectivityManager::class.java)?.unregisterNetworkCallback(it) } catch (_: Exception) {}
        }
        networkCallback = null
        try { tun?.close() } catch (_: Exception) {}
        tun = null
        stopSelf()
    }

    override fun onDestroy() {
        stopVpn()
        super.onDestroy()
    }
}
