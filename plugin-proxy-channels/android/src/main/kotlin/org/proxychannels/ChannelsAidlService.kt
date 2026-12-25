package org.proxychannels

import android.app.Service
import android.content.Intent
import android.os.IBinder
import android.util.Log

/**
 * Signature-AIDL: доступен только приложениям с тем же release-сертификатом
 * (manifest: android:permission=org.proxychannels.permission.BIND_CHANNELS,
 * protectionLevel=signature). Чужое приложение получает SecurityException.
 */
class ChannelsAidlService : Service() {
    private val binder = object : IChannelsAidlService.Stub() {
        override fun getSessionJson(): String {
            // Дополнительная проверка на уровне кода: permission проверен системой.
            val session = ChannelsForegroundService.currentSession
                ?: throw IllegalStateException("no active channel session")
            Log.i(TAG, "AIDL session requested on port ${session.port}")
            return session.toJson()
        }
    }

    override fun onBind(intent: Intent?): IBinder = binder

    companion object {
        private const val TAG = "HydraAidl"
        const val ACTION_BIND = "org.proxychannels.ChannelsAidlService"
    }
}
