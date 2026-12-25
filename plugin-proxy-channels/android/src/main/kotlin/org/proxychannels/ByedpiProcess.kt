package org.proxychannels

import android.content.Context
import android.util.Log
import java.io.File
import java.util.concurrent.atomic.AtomicReference

/**
 * Движок DPI-канала: `libbyedpi.so` — PIE-исполняемый ciadpi (hufrea/byedpi, MIT)
 * из `jniLibs/arm64-v8a` (W^X: exec разрешён из nativeLibraryDir, НЕ из filesDir).
 * Без JNI-экспортов — запускается ProcessBuilder'ом как локальный SOCKS5
 * (без аутентификации: ciadpi её не поддерживает; защита — loopback + случайный порт).
 *
 * Исходящие сокеты ciadpi идут от UID нашего пакета, который исключён из TUN
 * (`addDisallowedApplication(packageName)`) — зацикливания и protect(fd) не требуется.
 */
object ByedpiProcess {
    private const val TAG = "ProxyChannels"
    private val proc = AtomicReference<Process?>(null)
    private val drain = AtomicReference<Thread?>(null)

    val isAlive: Boolean get() = proc.get()?.isAlive == true

    /**
     * Запуск ciadpi на 127.0.0.1:port с переданными аргументами стратегии
     * (токены по строкам; hosts-лист подключается аргументом `--hosts <file>`).
     * Честный отказ: false, если бинарь отсутствует или умер сразу после старта.
     */
    @Synchronized
    fun start(context: Context, port: Int, args: List<String>): Boolean {
        stop()
        val exe = File(context.applicationInfo.nativeLibraryDir, "libbyedpi.so")
        if (!exe.isFile) {
            Log.e(TAG, "libbyedpi.so not found in ${context.applicationInfo.nativeLibraryDir}")
            return false
        }
        val cmd = ArrayList<String>(args.size + 5)
        cmd.add(exe.absolutePath)
        cmd.add("--ip"); cmd.add("127.0.0.1")
        cmd.add("--port"); cmd.add(port.toString())
        cmd.addAll(args)
        val p: Process = try {
            ProcessBuilder(cmd).redirectErrorStream(true).start()
        } catch (e: Exception) {
            Log.e(TAG, "byedpi exec failed: ${e.javaClass.simpleName}: ${e.message}")
            return false
        }
        proc.set(p)
        // Слив вывода: полный пайп блокирует ciadpi после заполнения буфера.
        val t = Thread {
            try {
                p.inputStream.bufferedReader().forEachLine { line ->
                    if (line.isNotBlank()) Log.i(TAG, "byedpi: $line")
                }
            } catch (_: Exception) {}
        }
        t.isDaemon = true
        t.start()
        drain.set(t)
        try {
            Thread.sleep(400)
        } catch (_: InterruptedException) {}
        if (!p.isAlive) {
            Log.e(TAG, "byedpi exited immediately (exit=${p.exitValue()}) — см. строки выше")
            stop()
            return false
        }
        Log.i(TAG, "byedpi started on 127.0.0.1:$port")
        return true
    }

    @Synchronized
    fun stop() {
        drain.getAndSet(null)?.let { it.interrupt() }
        proc.getAndSet(null)?.let { p ->
            try {
                p.destroy()
                val done = arrayOf(false)
                val w = Thread { try { p.waitFor(); done[0] = true } catch (_: Exception) {} }
                w.isDaemon = true; w.start()
                w.join(1500)
                if (!done[0]) {
                    @Suppress("DEPRECATION") p.destroy()
                }
            } catch (_: Exception) {}
        }
    }
}
