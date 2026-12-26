package org.proxychannels

import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.ServiceConnection
import android.os.IBinder
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import kotlinx.coroutines.suspendCancellableCoroutine
import kotlin.coroutines.resume

/**
 * Клиент signature-AIDL к ProxyHydra Android (или любому хосту с тем же
 * release-сертификатом). Пакет хоста передаёт вызывающая сторона: он не
 * захардкожен, чтобы host-приложение могло иметь нейтральный applicationId.
 *
 * Возвращает ChannelSession или null, если сервис недоступен/не разрешён.
 * Никогда не логирует user/pass.
 */
object ChannelsAidlClient {
    const val ACTION_BIND = "org.localnote.helper.SERVICE_BIND"

    /** Таймауты без сна потоков: один общий daemon-планировщик на все запросы. */
    private val scheduler =
        java.util.concurrent.Executors.newSingleThreadScheduledExecutor { r ->
            Thread(r, "aidl-timeout").apply { isDaemon = true }
        }

    suspend fun querySession(context: Context, hostPackage: String, timeoutMs: Long = 1500): ChannelSession? =
        withContext(Dispatchers.IO) {
            suspendCancellableCoroutine { cont ->
                var connection: ServiceConnection? = null
                var done = false
                fun finish(result: ChannelSession?) {
                    if (done) return
                    done = true
                    connection?.let { runCatching { context.unbindService(it) } }
                    if (cont.isActive) cont.resume(result)
                }

                val conn = object : ServiceConnection {
                    override fun onServiceConnected(name: ComponentName?, binder: IBinder?) {
                        try {
                            val iface = IChannelsAidlService.Stub.asInterface(binder)
                            val raw = iface?.getSessionJson()
                            finish(parseSession(raw))
                        } catch (_: Throwable) {
                            finish(null)
                        }
                    }

                    override fun onServiceDisconnected(name: ComponentName?) {
                        finish(null)
                    }

                    override fun onBindingDied(name: ComponentName?) {
                        finish(null)
                    }
                }
                connection = conn

                val intent = Intent(ACTION_BIND).setPackage(hostPackage)
                val ok = try {
                    context.bindService(intent, conn, Context.BIND_AUTO_CREATE)
                } catch (_: SecurityException) {
                    false
                } catch (_: Exception) {
                    false
                }
                if (!ok) {
                    finish(null)
                    return@suspendCancellableCoroutine
                }

                cont.invokeOnCancellation { finish(null) }
                // Таймаут без зависимости от корутинных таймеров хоста и без сна потоков.
                try {
                    scheduler.schedule({ finish(null) }, timeoutMs, java.util.concurrent.TimeUnit.MILLISECONDS)
                } catch (_: Exception) {
                    finish(null)
                }
            }
        }

    /**
     * Не-корутинный вариант для JNI/Java-хостов: колбэк вызывается один раз
     * с сырым JSON сессии или null. Возврат из функции НЕ означает завершение
     * bind — дождитесь колбэка (или используйте [ChannelsController.queryExternalSession]).
     */
    @JvmStatic
    fun querySessionBlocking(
        context: Context,
        servicePackage: String,
        timeoutMs: Long,
        onResult: (String?) -> Unit,
    ) {
        var done = java.util.concurrent.atomic.AtomicBoolean(false)
        var connection: ServiceConnection? = null
        fun finish(raw: String?) {
            if (!done.compareAndSet(false, true)) return
            connection?.let { runCatching { context.unbindService(it) } }
            onResult(raw)
        }
        val conn = object : ServiceConnection {
            override fun onServiceConnected(name: ComponentName?, binder: IBinder?) {
                try {
                    val iface = IChannelsAidlService.Stub.asInterface(binder)
                    finish(iface?.getSessionJson())
                } catch (_: Throwable) {
                    finish(null)
                }
            }
            override fun onServiceDisconnected(name: ComponentName?) { finish(null) }
            override fun onBindingDied(name: ComponentName?) { finish(null) }
        }
        connection = conn
        val ok = try {
            context.bindService(
                Intent(ACTION_BIND).setPackage(servicePackage),
                conn,
                Context.BIND_AUTO_CREATE,
            )
        } catch (_: SecurityException) {
            false
        } catch (_: Exception) {
            false
        }
        if (!ok) {
            finish(null)
            return
        }
        try {
            scheduler.schedule({ finish(null) }, timeoutMs, java.util.concurrent.TimeUnit.MILLISECONDS)
        } catch (_: Exception) {
            finish(null)
        }
    }

    internal fun parseSession(raw: String?): ChannelSession? {
        if (raw.isNullOrBlank()) return null
        return try {
            val v = org.json.JSONObject(raw)
            val port = v.optInt("port", 0)
            val user = v.optString("user", "")
            val pass = v.optString("pass", "")
            val active = v.optString("active_channel", "")
            if (port <= 0 || user.isEmpty() || pass.isEmpty()) null
            else ChannelSession(port, user, pass, active)
        } catch (_: Exception) {
            null
        }
    }
}
