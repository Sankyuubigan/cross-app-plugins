package org.proxychannels

import android.app.Service
import android.content.Intent
import android.os.IBinder
import android.util.Log

/**
 * Signature-AIDL: доступен только приложениям с тем же release-сертификатом
 * (manifest: android:permission=org.localnote.helper.permission.BIND_SERVICE,
 * protectionLevel=signature). Чужое приложение получает SecurityException.
 */
class ChannelsAidlService : Service() {
    private val binder = object : IChannelsAidlService.Stub() {
        override fun getSessionJson(): String? {
            // Дополнительная проверка на уровне кода: permission проверен системой.
            // Нет сессии — null (клиент сам решает, что делать), а не крэш-исключение,
            // которое убивает binder-транзакцию и роняет вызывающее приложение.
            val session = ChannelsForegroundService.currentSession ?: return null
            Log.i(TAG, "AIDL session requested on port ${session.port}")
            return session.toJson()
        }
    }

    override fun onBind(intent: Intent?): IBinder = binder

    companion object {
        private const val TAG = "ProxyChannelsAidl"
        const val ACTION_BIND = "org.localnote.helper.SERVICE_BIND"
    }
}
