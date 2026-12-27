package org.proxychannels

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.Service
import android.content.Context
import android.content.Intent
import android.os.Build
import android.os.IBinder
import android.util.Log

/**
 * Proxy-only режим (основной, слой 5): SOCKS5 только на 127.0.0.1:<random>
 * с auth, БЕЗ VpnService. Не создаёт tun0 и не выставляет TRANSPORT_VPN.
 * Void: HevSocks5Tunnel не используется в этом режиме; движок — libmihomo.so
 * (c-shared), все сокеты слушают loopback.
 */
class ChannelsForegroundService : Service() {
    companion object {
        private const val TAG = "ProxyChannels"
        const val CHANNEL_ID = "proxy_channels_fgs"
        const val ACTION_START = "org.proxychannels.START_PROXY_ONLY"
        const val ACTION_STOP = "org.proxychannels.STOP_PROXY_ONLY"
        const val EXTRA_CHANNEL = "channel"
        const val EXTRA_CONFIG = "config_path"
        const val EXTRA_ENGINE = "engine"
        const val EXTRA_ARGS = "args_csv"

        @Volatile var currentSession: ChannelSession? = null
            private set

        fun startProxyOnly(ctx: Context, activeChannel: String, configPath: String? = null) {
            val i = Intent(ctx, ChannelsForegroundService::class.java)
                .setAction(ACTION_START)
                .putExtra(EXTRA_CHANNEL, activeChannel)
            if (configPath != null) i.putExtra(EXTRA_CONFIG, configPath)
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) ctx.startForegroundService(i)
            else ctx.startService(i)
        }

        /** DPI-канал (kind:"dpi"): ciadpi из jniLibs, args — токены через '\n'. */
        fun startByedpi(ctx: Context, activeChannel: String, argsCsv: String) {
            val i = Intent(ctx, ChannelsForegroundService::class.java)
                .setAction(ACTION_START)
                .putExtra(EXTRA_CHANNEL, activeChannel)
                .putExtra(EXTRA_ENGINE, "byedpi")
                .putExtra(EXTRA_ARGS, argsCsv)
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) ctx.startForegroundService(i)
            else ctx.startService(i)
        }

        fun stopProxyOnly(ctx: Context) {
            ctx.stopService(Intent(ctx, ChannelsForegroundService::class.java))
        }
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onCreate() {
        super.onCreate()
        createChannel()
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        when (intent?.action) {
            ACTION_STOP -> {
                stopSelf()
                return START_NOT_STICKY
            }
            else -> {
                val active = intent?.getStringExtra(EXTRA_CHANNEL) ?: "combo"
                val configPath = intent?.getStringExtra(EXTRA_CONFIG)
                    ?: ChannelsConfigStore.configFile(this).absolutePath
                // FGS обязан показать уведомление в течение 5с после startForegroundService.
                startForeground(1, buildNotification())
                // Повторный/сменный ACTION_START: прежний движок обязан умереть ДО
                // старта нового, иначе два mihomo/ciadpi делят loopback и порт.
                stopEngines()
                if (intent?.getStringExtra(EXTRA_ENGINE) == "byedpi") {
                    val args = (intent.getStringExtra(EXTRA_ARGS) ?: "")
                        .split('\n').map { it.trim() }.filter { it.isNotEmpty() }
                    val session = ChannelSessionFactory.newByedpiSession(active)
                    if (!ByedpiProcess.start(this, session.port, args)) {
                        // Честный отказ: мёртвый ciadpi не считается работающим каналом.
                        Log.e(TAG, "byedpi failed to start")
                        stopSelf()
                        return START_NOT_STICKY
                    }
                    // Сессия публикуется ТОЛЬКО после живой проверки старта.
                    currentSession = session
                    // Порт логируем, auth для ciadpi нет (loopback + случайный порт).
                    Log.i(TAG, "byedpi proxy-only started on loopback port ${session.port}")
                    return START_STICKY
                }
                if (!java.io.File(configPath).isFile) {
                    // Честный отказ: без YAML активного канала mihomo поднимать нечего.
                    Log.e(TAG, "active mihomo config not found: $configPath")
                    stopSelf()
                    return START_NOT_STICKY
                }
                val session = ChannelSessionFactory.newSession(active)
                val ok = ProxyNative.startMihomoProxyOnly(configPath, session.port, session.user, session.pass)
                if (!ok) {
                    // Честный отказ: не притворяемся, что канал работает.
                    Log.e(TAG, "mihomo proxy-only failed to start")
                    currentSession = null
                    stopSelf()
                    return START_NOT_STICKY
                }
                // Сессия публикуется ТОЛЬКО после живого старта движка
                // (иначе wait_active_session_json в Rust ловит пустой порт).
                currentSession = session
                Log.i(TAG, "proxy-only started on loopback port ${session.port}") // user/pass НЕ логируем
            }
        }
        return START_STICKY
    }

    override fun onDestroy() {
        stopEngines()
        super.onDestroy()
    }

    /** Полный сброс движков и сессии: единая точка для рестарта и onDestroy. */
    private fun stopEngines() {
        currentSession = null
        ByedpiProcess.stop()
        ProxyNative.stopMihomo()
    }

    private fun createChannel() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            val mgr = getSystemService(NotificationManager::class.java)
            val ch = NotificationChannel(CHANNEL_ID, "Служба", NotificationManager.IMPORTANCE_LOW)
            mgr.createNotificationChannel(ch)
        }
    }

    private fun buildNotification(): Notification {
        val b = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O)
            Notification.Builder(this, CHANNEL_ID) else @Suppress("DEPRECATION") Notification.Builder(this)
        return b.setContentTitle("Фоновая служба")
            .setContentText("Служба работает")
            .setSmallIcon(android.R.drawable.stat_sys_upload_done)
            .build()
    }
}

/** JNI-мост к libmihomo.so / libbyedpi.so / libhev-socks5-tunnel.so (jniLibs, API 29+ W^X). */
object ProxyNative {
    init {
        System.loadLibrary("proxy_jni")
    }

    external fun startMihomoProxyOnly(configPath: String, port: Int, user: String, pass: String): Boolean
    external fun stopMihomo()
    external fun startVpnTunnel(fd: Int, socksPort: Int, user: String, pass: String): Boolean
    external fun stopVpnTunnel()
    external fun protectSocket(fd: Int): Boolean

    /** Сброс TTL-кэша вердиктов UID-фильтра в libproxy_jni.so. */
    external fun invalidateUidCache()
}
