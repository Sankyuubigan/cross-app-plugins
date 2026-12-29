package org.appicon

import android.content.ComponentName
import android.content.Context
import android.content.pm.PackageManager
import android.util.Log

/**
 * Переключение activity-alias пресетов иконки лаунчера.
 *
 * Хост объявляет в своём манифесте по `<activity-alias android:name=".AppIcon<Id>">`
 * на каждый пресет (с тем же targetActivity, иконкой/меткой лаунчера).
 * Имена alias'ов после релиза ЗАМОРОЖЕНЫ (пользовательские шорткаты привязаны
 * к ComponentName).
 *
 * Источник правды — состояние PackageManager: getEnabledAlias() сканирует
 * переданный список суффиксов и возвращает включённый (COMPONENT_ENABLED_STATE_ENABLED).
 * switchTo() включает ЦЕЛЕВОЙ alias ПЕРВЫМ и только затем выключает остальные,
 * чтобы лаунчер никогда не остался без иконки; переключение с DONT_KILL_APP
 * (процесс не убивается, UI не перезапускается).
 */
object AppIconHelper {
    private const val TAG = "AppIcon"

    private fun splitCsv(csv: String): List<String> =
        csv.split(',').map { it.trim() }.filter { it.isNotEmpty() }

    private fun componentOf(context: Context, suffix: String): ComponentName =
        ComponentName(context.packageName, context.packageName + suffix)

    /** Суффикс включённого alias из `aliasesCsv` или null, если ни один не включён явно. */
    @JvmStatic
    fun getEnabledAlias(context: Context, aliasesCsv: String): String? {
        val pm = context.packageManager
        var enabled: String? = null
        for (suffix in splitCsv(aliasesCsv)) {
            val state = try {
                pm.getComponentEnabledSetting(componentOf(context, suffix))
            } catch (e: Exception) {
                Log.w(TAG, "getEnabledAlias($suffix): ${e.message}")
                continue
            }
            if (state == PackageManager.COMPONENT_ENABLED_STATE_ENABLED) {
                enabled = suffix
            }
        }
        return enabled
    }

    /**
     * Включить alias `targetSuffix` и выключить все прочие из `allCsv`.
     * true — состояние реально изменилось.
     */
    @JvmStatic
    fun switchTo(context: Context, targetSuffix: String, allCsv: String): Boolean {
        val pm = context.packageManager
        val all = splitCsv(allCsv)
        if (!all.contains(targetSuffix)) {
            throw IllegalArgumentException("alias $targetSuffix отсутствует в списке пресетов")
        }
        var changed = false

        // 1) Сначала включаем целевой: лаунчер никогда не остаётся без иконки.
        val target = componentOf(context, targetSuffix)
        val targetState = pm.getComponentEnabledSetting(target)
        if (targetState != PackageManager.COMPONENT_ENABLED_STATE_ENABLED) {
            pm.setComponentEnabledSetting(
                target,
                PackageManager.COMPONENT_ENABLED_STATE_ENABLED,
                PackageManager.DONT_KILL_APP
            )
            changed = true
        }

        // 2) Затем выключаем все прочие управляемые alias'ы.
        for (suffix in all) {
            if (suffix == targetSuffix) continue
            val cn = componentOf(context, suffix)
            val state = pm.getComponentEnabledSetting(cn)
            if (state != PackageManager.COMPONENT_ENABLED_STATE_DISABLED) {
                pm.setComponentEnabledSetting(
                    cn,
                    PackageManager.COMPONENT_ENABLED_STATE_DISABLED,
                    PackageManager.DONT_KILL_APP
                )
                changed = true
            }
        }

        Log.i(TAG, "switchTo($targetSuffix): changed=$changed")
        return changed
    }
}
