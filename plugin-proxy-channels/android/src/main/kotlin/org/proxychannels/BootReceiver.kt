package org.proxychannels

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.util.Log

/**
 * BootReceiver стартует канал ТОЛЬКО если пользователь оставил автозапуск включённым.
 *
 * Настройки UI пишет в SharedPreferences("proxy_channels"):
 *  - `autostart` (Boolean);
 *  - `active_channel` (String) — id активного канала;
 *  - `engine` (String) — "byedpi" для DPI-канала, иначе mihomo;
 *  - `args` (String) — аргументы ciadpi (токены через '\n') для engine=="byedpi".
 */
class BootReceiver : BroadcastReceiver() {
    companion object {
        private const val TAG = "ProxyChannels"
    }

    override fun onReceive(context: Context, intent: Intent) {
        if (intent.action != Intent.ACTION_BOOT_COMPLETED) return
        val prefs = context.getSharedPreferences("proxy_channels", Context.MODE_PRIVATE)
        if (!prefs.getBoolean("autostart", false)) return
        val channel = prefs.getString("active_channel", "combo") ?: "combo"
        val engine = prefs.getString("engine", "") ?: ""
        if (engine == "byedpi") {
            val args = prefs.getString("args", "") ?: ""
            Log.i(TAG, "boot autostart: byedpi channel=$channel")
            ChannelsForegroundService.startByedpi(context, channel, args)
        } else {
            Log.i(TAG, "boot autostart: mihomo channel=$channel")
            ChannelsForegroundService.startProxyOnly(context, channel)
        }
    }
}
