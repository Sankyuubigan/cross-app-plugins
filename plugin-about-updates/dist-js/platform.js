/**
 * Платформенная развилка обновлений — ОДНА точка на весь плагин.
 *
 * На десктопе канал — официальный `tauri-plugin-updater` (читает latest.json
 * хоста, ставит NSIS). На Android его нет структурно: NSIS-инсталлер не
 * существует, а обновление — это APK, который система ставит сама через
 * ACTION_VIEW. Поэтому здесь тонкий адаптер: тот же контракт, разная механика
 * под капотом. Второй набор панелей не строим (§0.7): UI один.
 *
 * Команды Android — команды ПЛАГИНА (`plugin:about-updates|…`), а не хоста:
 * адаптер живёт в `plugin-about-updates`, хост не держит второй контур.
 */
import { invoke } from '@tauri-apps/api/core';
/** Платформа считается мобильной по тому же признаку, что и весь хост. */
export function isMobilePlatform() {
    return typeof document !== 'undefined' && document.body.classList.contains('platform-mobile');
}
/**
 * Проверить обновление для Android.
 *
 * Плагин зовёт `about_updates_core::check_for_update` — ту же цепочку
 * latest.json → GitHub → «нет обновлений», что и десктоп. `signature` для APK
 * не проверяется: подпись APK валидирует ОС при установке.
 */
export async function androidCheckForUpdate() {
    return invoke('plugin:about-updates|check_update');
}
/**
 * Скачать APK и открыть системный установщик.
 *
 * Прогресс не эмитится: загрузка идёт штатным `downloader` (событие
 * `downloader:progress`), а установку ведёт система после ACTION_VIEW —
 * процентов внутри системного установщика приложению не видно, и рисовать
 * «100%» на нашей стороне было бы выдумкой.
 */
export async function androidInstallUpdate(url, version) {
    return invoke('plugin:about-updates|install_update', { url, version });
}
/** Update-объект для Android-обновления (контракт тот же, что у desktop). */
export function androidUpdateHandle(info) {
    return {
        version: info.version,
        androidUrl: info.url,
        downloadAndInstall: async () => androidInstallUpdate(info.url, info.version),
    };
}
