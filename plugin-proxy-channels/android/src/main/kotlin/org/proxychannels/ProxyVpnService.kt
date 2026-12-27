package org.proxychannels

import android.app.Notification
import android.app.PendingIntent
import android.content.ComponentName
import android.content.Intent
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.net.VpnService
import android.os.Build
import android.os.ParcelFileDescriptor
import android.service.quicksettings.TileService
import android.util.Log

/**
 * VPN-режим (антислежка, приоритет №1):
 *  - только allowlist через addAllowedApplication (RU-приложения MAX/Avito/VK/
 *    банки/Госуслуги в список НЕ входят);
 *  - UID каждого входящего пакета проверяется через
 *    ConnectivityManager.getConnectionOwnerUid() (API 29+); пакеты от UID вне
 *    allowlist и INVALID_UID молча DROP;
 *  - все outbound-сокеты mihomo/byedpi/aether проходят protect(fd) через JNI;
 *  - IPv6 тоже заводится в TUN (иначе allowlist-трафик по IPv6 шёл бы мимо VPN).
 */
class ProxyVpnService : VpnService() {
    companion object {
        private const val TAG = "ProxyChannelsVpn"
        const val ACTION_STOP = "org.proxychannels.STOP_VPN"
        @Volatile var active: Boolean = false
            private set
        @Volatile private var activeInstance: ProxyVpnService? = null

        /**
         * Снимок allowlist-UID для нативного per-flow фильтра hev-socks5-tunnel.
         * Отсортирован (binarySearch). Пустой массив = DROP всего (fail-closed).
         */
        @Volatile private var allowedUidsStatic: IntArray = IntArray(0)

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

        /**
         * JNI-callback из libhev-socks5-tunnel.so (через libproxy_jni.so):
         * вызывается ОДИН раз на новое соединение/поток (TCP — до открытия
         * SOCKS5-upstream, UDP — при создании новой UDP-сессии).
         * Fail-closed: нет активного VPN, нет владельца сокета (INVALID_UID)
         * или UID вне allowlist → false (нативный слой делает DROP).
         */
        @JvmStatic
        fun isUidAllowedStatic(
            protocol: Int,
            srcIp: String,
            srcPort: Int,
            dstIp: String,
            dstPort: Int,
        ): Boolean {
            val svc = activeInstance ?: return false
            if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) return false
            val cm = svc.getSystemService(ConnectivityManager::class.java) ?: return false
            val uid = try {
                val local = java.net.InetSocketAddress(java.net.InetAddress.getByName(srcIp), srcPort)
                val remote = java.net.InetSocketAddress(java.net.InetAddress.getByName(dstIp), dstPort)
                cm.getConnectionOwnerUid(protocol, local, remote)
            } catch (e: Exception) {
                android.os.Process.INVALID_UID
            }
            if (uid == android.os.Process.INVALID_UID) return false
            return allowedUidsStatic.binarySearch(uid) >= 0
        }

        /**
         * Перечитать allowlist-пакеты из SharedPreferences, пересобрать
         * отсортированный массив UID и сбросить TTL-кэш вердиктов в нативном слое.
         * Без активного VPN — только очистка (fail-closed).
         */
        @JvmStatic
        fun refreshAllowedUids() {
            val svc = activeInstance
            if (svc == null) {
                allowedUidsStatic = IntArray(0)
                invalidateNativeUidCache()
                return
            }
            svc.refreshAllowedUids(svc.allowlistedPackages())
        }

        /** Сброс TTL-кэша вердиктов в libproxy_jni.so (ошибка — только лог). */
        private fun invalidateNativeUidCache() {
            try {
                ProxyNative.invalidateUidCache()
            } catch (e: Throwable) {
                Log.w(TAG, "invalidateUidCache failed: ${e.javaClass.simpleName}")
            }
        }
    }

    private val lock = Any()
    private var tun: ParcelFileDescriptor? = null
    private var networkCallback: ConnectivityManager.NetworkCallback? = null
    private var allowedUids: IntArray = IntArray(0)
    /** Последняя обработанная сеть: первичный onAvailable при старте VPN — не повод пересобирать TUN. */
    private var lastNetwork: Network? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == ACTION_STOP) {
            stopVpn()
            return START_NOT_STICKY
        }
        // FGS-уведомление обязано появиться в первые 5с, ДО allowlist/establish:
        // иначе при медленном packageManager/пустом allowlist — RemoteServiceException.
        promoteToForeground()
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) {
            Log.e(TAG, "VPN mode requires API 29+ (getConnectionOwnerUid)")
            stopSelf()
            return START_NOT_STICKY
        }
        synchronized(lock) {
            startVpnLocked()
        }
        registerNetworkCallback()
        return START_STICKY
    }

    private fun buildVpnNotification(): Notification {
        ensureNotificationChannel()
        return Notification.Builder(this, ChannelsForegroundService.CHANNEL_ID)
            .setContentTitle("Фоновая служба")
            .setContentText("Служба работает")
            .setSmallIcon(android.R.drawable.stat_sys_upload_done)
            .build()
    }

    /** systemExempted — официальный FGS-тип Android 14+ для VpnService. */
    private fun promoteToForeground() {
        val notification = buildVpnNotification()
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            startForeground(
                2,
                notification,
                android.content.pm.ServiceInfo.FOREGROUND_SERVICE_TYPE_SYSTEM_EXEMPTED,
            )
        } else {
            // До API 34 тип systemExempted не существует — обычный startForeground.
            startForeground(2, notification)
        }
    }

    /** Вызывается ТОЛЬКО под synchronized(lock). */
    private fun startVpnLocked() {
        val session = ChannelsForegroundService.currentSession
        if (session == null) {
            Log.e(TAG, "no active proxy-only session; refusing to build VPN without SOCKS upstream")
            stopSelf()
            return
        }
        val builder = Builder()
            .setSession("Network")
            .setMtu(1500)
            .addAddress("10.111.222.1", 30)
            .addRoute("0.0.0.0", 0)
            // IPv6 заводится в TUN: иначе allowlist-приложения с IPv6 шли бы
            // мимо VPN (утечка). hev-socks5-tunnel форвардит IPv6 в SOCKS5
            // (ATYP=4), mihomo проксирует; если у апстрима нет IPv6 — соединение
            // падает закрыто (fail-closed), а не утекает напрямую.
            .addAddress("fdfe:dcba:9876::1", 126)
            .addRoute("::", 0)
            .addDnsServer("1.1.1.1")
            // Loopback и собственный пакет исключены из TUN: mihomo/ciadpi
            // продолжают слушать loopback-порт сессии (proxy-only не ломается).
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
        if (!ProxyNative.startVpnTunnel(tun!!.fd, session.port, session.user, session.pass)) {
            Log.e(TAG, "native tunnel failed to start")
            stopVpn()
            return
        }
        requestTileRefresh()
    }

    /** Пакетный фильтр UID: вызывается нативным TUN-циклом (hev-socks5-tunnel). */
    @Suppress("unused")
    fun isUidAllowed(protocol: Int, srcIp: String, srcPort: Int, dstIp: String, dstPort: Int): Boolean =
        isUidAllowedStatic(protocol, srcIp, srcPort, dstIp, dstPort)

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
                        "Служба",
                        android.app.NotificationManager.IMPORTANCE_LOW,
                    )
                )
            }
        }
    }

    private fun refreshAllowedUids(packages: Set<String>) {
        // Сначала чистим: если резолв упадёт на середине, старый allowlist не должен жить.
        allowedUids = IntArray(0)
        allowedUidsStatic = IntArray(0)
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
        val sorted = uids.distinct().sorted().toIntArray()
        allowedUids = sorted
        allowedUidsStatic = sorted
        // Вердикты, закэшированные по старому allowlist, больше не валидны.
        invalidateNativeUidCache()
    }

    private fun registerNetworkCallback() {
        val cm = getSystemService(ConnectivityManager::class.java) ?: return
        val cb = object : ConnectivityManager.NetworkCallback() {
            override fun onAvailable(network: Network) {
                synchronized(lock) {
                    val prev = lastNetwork
                    if (prev == null) {
                        // Первичный onAvailable той же сети, на которой поднят VPN:
                        // TUN уже собран, пересборка не нужна (двойной рестарт).
                        lastNetwork = network
                        Log.i(TAG, "network callback: initial network recorded")
                        return
                    }
                    if (prev == network) {
                        Log.i(TAG, "network callback: duplicate onAvailable ignored")
                        return
                    }
                    lastNetwork = network
                    // Wi-Fi <-> LTE: пересобрать TUN, не оставляя утечек.
                    Log.i(TAG, "network changed -> rebuild VPN")
                    rebuildTunLocked()
                }
            }
        }
        val req = NetworkRequest.Builder()
            .addCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
            .build()
        cm.registerNetworkCallback(req, cb)
        networkCallback = cb
    }

    /** Вызывается ТОЛЬКО под synchronized(lock). */
    private fun rebuildTunLocked() {
        val session = ChannelsForegroundService.currentSession ?: return
        val old = tun
        // Меняется только TUN (Wi-Fi <-> LTE); proxy-only mihomo остаётся жив
        // и продолжает слушать loopback-порт сессии. Перезапускаем лишь hev-туннель.
        ProxyNative.stopVpnTunnel()
        try { old?.close() } catch (_: Exception) {}
        tun = null
        active = false
        startVpnLocked()
        if (active) Log.i(TAG, "VPN rebuilt on ${session.port}")
    }

    override fun onRevoke() {
        // Система отозвала VPN (другой VPN / профиль работы) — честно гасим.
        stopVpn()
        super.onRevoke()
    }

    private fun stopVpn() {
        synchronized(lock) {
            active = false
            try { stopForeground(true) } catch (_: Exception) {}
            ProxyNative.stopVpnTunnel()
            activeInstance = null
            // Нативный callback уже снят (stopVpnTunnel → set_uid_filter(NULL));
            // чистим и Kotlin-снимок allowlist, чтобы вердикты не пережили VPN.
            allowedUids = IntArray(0)
            allowedUidsStatic = IntArray(0)
            invalidateNativeUidCache()
            networkCallback?.let {
                try { getSystemService(ConnectivityManager::class.java)?.unregisterNetworkCallback(it) } catch (_: Exception) {}
            }
            networkCallback = null
            lastNetwork = null
            try { tun?.close() } catch (_: Exception) {}
            tun = null
        }
        requestTileRefresh()
        stopSelf()
    }

    /** Обновить плитку «Чистый режим» сразу после старта/остановки VPN. */
    private fun requestTileRefresh() {
        try {
            TileService.requestListeningState(
                this,
                ComponentName(this, CleanModeTileService::class.java),
            )
        } catch (e: Exception) {
            Log.w(TAG, "tile refresh failed: ${e.message}")
        }
    }

    override fun onDestroy() {
        stopVpn()
        super.onDestroy()
    }
}
