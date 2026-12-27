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
    private const val PID_FILE = "byedpi.pid"
    private val proc = AtomicReference<Process?>(null)
    private val drain = AtomicReference<Thread?>(null)
    /** Последний контекст старта: нужен stop() для проверки PID-файла (сирота). */
    private val lastContext = AtomicReference<Context?>(null)

    val isAlive: Boolean get() = proc.get()?.isAlive == true

    /**
     * Валидатор hostlist для `--hosts <file>` (HostlistDesync):
     *  - файл обязан читаться как UTF-8;
     *  - строки не должны содержать `\r` (CRLF-файл ломает парсер ciadpi);
     *  - строка, начинающаяся с `-`, — это случайно попавший флаг, а не домен.
     *
     * Допущение (зафиксировано): формат — домены/подсети по строке, `#` — комментарий,
     * сверено с README hufrea/byedpi; запустить `libbyedpi.so --help` на хосте
     * сборки нельзя (Android PIE-бинарь), поэтому формат проверяется консервативно.
     */
    internal fun validateHostlist(file: File): String? {
        val bytes = try {
            file.readBytes()
        } catch (e: Exception) {
            return "hostlist не читается: ${e.message}"
        }
        val text = try {
            String(bytes, Charsets.UTF_8)
        } catch (e: Exception) {
            return "hostlist не UTF-8: ${e.message}"
        }
        if (text.contains('\r')) return "hostlist содержит CR (ожидается LF)"
        for (line in text.lines()) {
            val l = line.trim()
            if (l.isEmpty() || l.startsWith("#")) continue
            if (l.startsWith("-")) return "hostlist: строка начинается с '-' (флаг?): $l"
        }
        return null
    }

    /** PID-файл: переживает смерть процесса, чтобы добить осиротевший ciadpi. */
    private fun pidFile(context: Context): File = File(context.filesDir, PID_FILE)

    /**
     * Добить осиротевший ciadpi из прошлого запуска (сервис убит, процесс жив):
     * проверяем `/proc/<pid>/cmdline` на `libbyedpi.so` и шлём SIGKILL.
     */
    private fun killOrphan(context: Context) {
        val f = pidFile(context)
        if (!f.isFile) return
        val pid = try {
            f.readText().trim().toIntOrNull()
        } catch (_: Exception) {
            null
        }
        if (pid != null && pid > 0) {
            val cmdline = try {
                File("/proc/$pid/cmdline").readBytes().toString(Charsets.UTF_8)
            } catch (_: Exception) {
                null
            }
            if (cmdline != null && cmdline.contains("libbyedpi.so")) {
                Log.w(TAG, "killing orphan byedpi pid=$pid")
                try {
                    android.os.Process.sendSignal(pid, 9)
                } catch (e: Exception) {
                    Log.e(TAG, "kill orphan failed: ${e.message}")
                }
            }
        }
        try {
            if (!f.delete()) Log.w(TAG, "cannot delete ${f.absolutePath}")
        } catch (_: Exception) {}
    }

    /**
     * Запуск ciadpi на 127.0.0.1:port с переданными аргументами стратегии
     * (токены по строкам; hosts-лист подключается аргументом `--hosts <file>`).
     * Честный отказ: false, если бинарь отсутствует, hostlist битый или
     * процесс умер сразу после старта.
     */
    @Synchronized
    fun start(context: Context, port: Int, args: List<String>): Boolean {
        stop()
        lastContext.set(context.applicationContext ?: context)
        killOrphan(context)
        val exe = File(context.applicationInfo.nativeLibraryDir, "libbyedpi.so")
        if (!exe.isFile) {
            Log.e(TAG, "libbyedpi.so not found in ${context.applicationInfo.nativeLibraryDir}")
            return false
        }
        // Валидация hostlist ДО старта: битый файл = молчаливая дыра десинка.
        val hostsIdx = args.indexOf("--hosts")
        if (hostsIdx >= 0 && hostsIdx + 1 < args.size) {
            val err = validateHostlist(File(args[hostsIdx + 1]))
            if (err != null) {
                Log.e(TAG, "refusing to start byedpi: $err")
                return false
            }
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
        // PID-файл: если сервис убьют, следующий start()/stop() добьёт сироту.
        // `Process.pid()` — Java 9 API: на Android есть с API 26, но Kotlin
        // компилирует под jvmTarget 1.8 (JDK 8 API), поэтому зовём рефлексией.
        try {
            val pid = p.javaClass.getMethod("pid").invoke(p) as? Long
            if (pid != null) {
                pidFile(context).writeText(pid.toString())
            } else {
                Log.w(TAG, "cannot read byedpi pid: null")
            }
        } catch (e: Exception) {
            Log.w(TAG, "cannot write pid file: ${e.javaClass.simpleName}: ${e.message}")
        }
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
                    // Таймаут graceful-destroy истёк — только forcible (API 26+),
                    // повторный destroy() ничего не делает.
                    try {
                        p.destroyForcibly()
                    } catch (e: Exception) {
                        Log.e(TAG, "destroyForcibly failed: ${e.message}")
                    }
                }
            } catch (_: Exception) {}
        }
        lastContext.get()?.let { ctx ->
            val f = pidFile(ctx)
            if (f.isFile) {
                // Свой процесс уже убит — остался только возможный сирота с тем же PID-файлом.
                killOrphan(ctx)
            }
        }
    }
}
