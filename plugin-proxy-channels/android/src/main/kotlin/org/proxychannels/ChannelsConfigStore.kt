package org.proxychannels

import android.content.Context
import android.util.Log
import java.io.File

/**
 * Хранилище активного mihomo YAML для in-process proxy-only ядра.
 *
 * Хост (ProxyHydra Android / King Orch Android) пишет сюда подготовленный
 * конфиг ДО старта [ChannelsForegroundService]. Запись атомарная (tmp + rename),
 * чтобы JNI-старт никогда не прочитал половину файла. Секреты в лог не попадают.
 */
object ChannelsConfigStore {
    private const val TAG = "ProxyChannelsConfig"
    const val DIR_NAME = "proxy"
    const val FILE_NAME = "mihomo.yaml"

    fun configFile(context: Context): File = File(File(context.filesDir, DIR_NAME), FILE_NAME)

    /** Атомарно сохранить YAML активного канала. Пустой/нечитаемый конфиг — ошибка. */
    @JvmStatic
    fun writeConfig(context: Context, yaml: String): File {
        if (yaml.isBlank()) throw IllegalArgumentException("empty mihomo config")
        val dir = File(context.filesDir, DIR_NAME)
        if (!dir.exists() && !dir.mkdirs()) {
            throw IllegalStateException("cannot create ${dir.absolutePath}")
        }
        val target = File(dir, FILE_NAME)
        val tmp = File(dir, "$FILE_NAME.tmp")
        tmp.writeText(yaml, Charsets.UTF_8)
        if (!tmp.renameTo(target)) {
            // На некоторых ФС rename поверх существующего файла не работает.
            if (target.exists() && !target.delete()) {
                tmp.delete()
                throw IllegalStateException("cannot replace ${target.absolutePath}")
            }
            if (!tmp.renameTo(target)) {
                tmp.delete()
                throw IllegalStateException("cannot rename ${tmp.absolutePath}")
            }
        }
        Log.i(TAG, "mihomo config written (${target.length()} bytes)")
        return target
    }

    /** Удалить активный конфиг (используется при чистом режиме/остановке). */
    @JvmStatic
    fun clearConfig(context: Context) {
        val f = configFile(context)
        if (f.exists() && !f.delete()) Log.w(TAG, "cannot delete ${f.absolutePath}")
    }
}
