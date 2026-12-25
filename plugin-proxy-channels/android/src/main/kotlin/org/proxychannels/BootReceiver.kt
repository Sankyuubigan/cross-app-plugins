package org.proxychannels

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent

/** BootReceiver стартует канал ТОЛЬКО если пользователь оставил автозапуск включённым. */
class BootReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        if (intent.action != Intent.ACTION_BOOT_COMPLETED) return
        val prefs = context.getSharedPreferences("proxy_channels", Context.MODE_PRIVATE)
        if (!prefs.getBoolean("autostart", false)) return
        val channel = prefs.getString("active_channel", "combo") ?: "combo"
        ChannelsForegroundService.startProxyOnly(context, channel)
    }
}
