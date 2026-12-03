import { invoke } from '@tauri-apps/api/core';
import { check } from '@tauri-apps/plugin-updater';
import { androidCheckForUpdate, androidUpdateHandle, isMobilePlatform, } from './platform';
export { isMobilePlatform } from './platform';
/** История релизов GitHub (для отката). Репозиторий задан в tauri.conf.json плагина. */
export async function getReleaseHistory() {
    return invoke('plugin:about-updates|get_release_history');
}
/**
 * Откат на конкретный релиз по его URL установщика.
 *
 * `version` обязателен: бэкенд пишет отчёт об установке и на следующем старте
 * сверяет его с фактически установленной версией — без запрошенной версии
 * «откат сработал / не сработал» нечем подтвердить.
 */
export async function installRelease(downloadUrl, version) {
    return invoke('plugin:about-updates|install_release', { downloadUrl, version });
}
/** Отчёт о последней установке (откат/обновление) с вердиктом, либо null. */
export async function getInstallReport() {
    return invoke('plugin:about-updates|get_install_report');
}
/** Версия хост-приложения.
 *
 * M2 (PRP Android-gateway): плагин на Android не регистрируется — его команда
 * падает. Фолбэк — хост-команда `get_app_version` (тот же package_info.version,
 * второй правды версии нет).
 */
export async function getAppVersion() {
    try {
        return await invoke('plugin:about-updates|get_app_version');
    }
    catch {
        return invoke('get_app_version');
    }
}
/** Настроенная ссылка «Поддержать автора» (или null, если не задана). */
export async function getSupportUrl() {
    return invoke('plugin:about-updates|get_support_url');
}
/**
 * Проверка обновления.
 *
 * Android-ветка идёт через хост-команду `android_check_update`, которая зовёт
 * `about_updates_core::check_for_update` — ту же цепочку каналов, что десктоп.
 * Ключ платформы в latest.json — `android-aarch64` (SSOT ядра `latest::platform_key`).
 */
export async function checkForUpdate() {
    if (isMobilePlatform()) {
        const info = await androidCheckForUpdate();
        return info ? androidUpdateHandle(info) : null;
    }
    const found = await check();
    if (!found)
        return null;
    return {
        version: found.version,
        downloadAndInstall: (onEvent) => found.downloadAndInstall(onEvent),
    };
}
/**
 * Скачивание и установка обновления (установка — только по явному клику юзера).
 *
 * `onEvent` — прогресс скачивания (Started/Progress/Finished из plugin-updater);
 * фаза установки NSIS-инсталлером плагином не отчитывается, а на Android
 * установку ведёт системный установщик — там прогресс не эмитится вовсе.
 */
export async function downloadAndInstallUpdate(update, onEvent) {
    await update.downloadAndInstall(onEvent);
}
// Модульный стор обновлений — SSOT состояния обновления/отката для хостов:
// unmount UI не убивает стейт, гварды гонок внутри (см. update-store.ts).
export { updateStore, } from './update-store';
// Регистрируем Web Component при импорте пакета.
import './web-components';
