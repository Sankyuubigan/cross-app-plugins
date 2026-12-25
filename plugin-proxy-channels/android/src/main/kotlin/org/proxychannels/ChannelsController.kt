package org.proxychannels

import android.content.Context
import android.content.Intent
import android.os.Build
import android.util.Log

/**
 * Единая точка входа для хоста (King Orch Android / ProxyHydra Android).
 *
 * Хост НЕ вызывает внутренние сервисы напрямую:
 *  - Proxy-only: [startProxyOnly] сохраняет YAML активного канала и поднимает
 *    [ChannelsForegroundService] (без VpnService/TRANSPORT_VPN);
 *  - VPN: [startVpn] пишет allowlist и запускает [ProxyVpnService];
 *  - IPC: [queryExternalSession] спрашивает ProxyHydra Android по signature-AIDL.
 *
 * Если ProxyHydra установлена и её сессия активна, King Orch берёт её
 * loopback-порт+auth; иначе поднимает собственный in-process прокси.
 */
object ChannelsController {
    private const val TAG = "ProxyChannels"

    /** Proxy-only режим: YAML → filesDir/proxy/mihomo.yaml → FGS. */
    @JvmStatic
    fun startProxyOnly(context: Context, activeChannel: String, mihomoYaml: String) {
        ChannelsConfigStore.writeConfig(context, mihomoYaml)
        ChannelsForegroundService.startProxyOnly(context, activeChannel)
    }

    @JvmStatic
    fun stopProxyOnly(context: Context) {
        ChannelsForegroundService.stopProxyOnly(context)
    }

    /**
     * DPI-канал (kind:"dpi", egress_scope: HostlistDesync): ByeDPI/ciadpi из
     * jniLibs на loopback-порту без auth. [argsCsv] — аргументы стратегии
     * (токены через '\n'), включая `--hosts <file>` при наличии хостлиста.
     * Комбо DPI-канал не использует (как и на Windows).
     */
    @JvmStatic
    fun startByedpi(context: Context, activeChannel: String, argsCsv: String) {
        ChannelsForegroundService.startByedpi(context, activeChannel, argsCsv)
    }

    /**
     * Текущая in-process сессия proxy-only (JSON `{port,user,pass,active_channel}`)
     * либо null. Для Rust/JNI-фасада: статус наружу отдаёт только port/channel,
     * пароль остаётся внутри процесса.
     */
    @JvmStatic
    fun activeSessionJson(context: Context): String? =
        ChannelsForegroundService.currentSession?.toJson()

    @JvmStatic
    fun isProxyOnlyActive(context: Context): Boolean =
        ChannelsForegroundService.currentSession != null

    /**
     * VPN-режим (единственный VpnService на профиль). Пустой allowlist —
     * fail-closed: вызов бросает IllegalArgumentException до старта сервиса.
     */
    @JvmStatic
    fun startVpn(context: Context, allowedPackages: Collection<String>) {
        val clean = allowedPackages.map { it.trim() }.filter { it.isNotEmpty() }.distinct()
        if (clean.isEmpty()) {
            throw IllegalArgumentException("empty VPN allowlist; refusing to start VpnService")
        }
        context.getSharedPreferences("proxy_channels", Context.MODE_PRIVATE)
            .edit()
            .putString("allowed_packages", clean.joinToString(","))
            .apply()
        val i = Intent(context, ProxyVpnService::class.java)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) context.startForegroundService(i)
        else context.startService(i)
    }

    @JvmStatic
    fun stopVpn(context: Context) {
        try {
            context.startService(
                Intent(context, ProxyVpnService::class.java).setAction(ProxyVpnService.ACTION_STOP)
            )
        } catch (e: Exception) {
            Log.w(TAG, "stopVpn intent failed: ${e.javaClass.simpleName}")
            context.stopService(Intent(context, ProxyVpnService::class.java))
        }
    }

    /**
     * Запросить сессию у ProxyHydra Android по signature-AIDL.
     * Возвращает JSON `{port,user,pass,active_channel}` либо null, если
     * ProxyHydra не установлена/не запущена/подпись не совпала.
     * Содержимое никогда не логируется.
     */
    @JvmStatic
    fun queryExternalSession(context: Context, proxyHydraPackage: String, timeoutMs: Long = 1500): String? {
        val deadline = System.nanoTime() + timeoutMs * 1_000_000L
        var result: String? = null
        val latch = java.util.concurrent.CountDownLatch(1)
        ChannelsAidlClient.querySessionBlocking(context, proxyHydraPackage, timeoutMs) { raw ->
            result = raw
            latch.countDown()
        }
        val left = (deadline - System.nanoTime()) / 1_000_000L
        if (left > 0) {
            try { latch.await(left, java.util.concurrent.TimeUnit.MILLISECONDS) } catch (_: InterruptedException) {}
        }
        return result
    }
}
