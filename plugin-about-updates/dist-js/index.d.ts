import { type DownloadEvent } from '@tauri-apps/plugin-updater';
import { type AppUpdate } from './platform';
export { isMobilePlatform, type AppUpdate, type AndroidUpdateInfo } from './platform';
export interface ReleaseInfo {
    version: string;
    pubDate?: string | null;
    notes?: string | null;
    downloadUrl: string;
    isCurrent: boolean;
}
/** Что запускало установку последний раз. */
export type InstallKind = 'rollback' | 'update';
/** Состояние последней установки. */
export type InstallState = 'pending' | 'done' | 'failed';
/** Отчёт о последней установке: вердикт по фактически установленной версии. */
export interface InstallReport {
    kind: InstallKind;
    targetVersion: string;
    previousVersion: string;
    installer: string;
    installerBytes: number;
    nsisArgs: string;
    startedAt: string;
    state: InstallState;
    finishedAt?: string | null;
    currentVersion?: string | null;
    detail?: string | null;
}
/** История релизов GitHub (для отката). Репозиторий задан в tauri.conf.json плагина. */
export declare function getReleaseHistory(): Promise<ReleaseInfo[]>;
/**
 * Откат на конкретный релиз по его URL установщика.
 *
 * `version` обязателен: бэкенд пишет отчёт об установке и на следующем старте
 * сверяет его с фактически установленной версией — без запрошенной версии
 * «откат сработал / не сработал» нечем подтвердить.
 */
export declare function installRelease(downloadUrl: string, version: string): Promise<void>;
/** Отчёт о последней установке (откат/обновление) с вердиктом, либо null. */
export declare function getInstallReport(): Promise<InstallReport | null>;
/** Версия хост-приложения.
 *
 * M2 (PRP Android-gateway): плагин на Android не регистрируется — его команда
 * падает. Фолбэк — хост-команда `get_app_version` (тот же package_info.version,
 * второй правды версии нет).
 */
export declare function getAppVersion(): Promise<string>;
/** Настроенная ссылка «Поддержать автора» (или null, если не задана). */
export declare function getSupportUrl(): Promise<string | null>;
/**
 * Проверка обновления.
 *
 * Android-ветка идёт через хост-команду `android_check_update`, которая зовёт
 * `about_updates_core::check_for_update` — ту же цепочку каналов, что десктоп.
 * Ключ платформы в latest.json — `android-aarch64` (SSOT ядра `latest::platform_key`).
 */
export declare function checkForUpdate(): Promise<AppUpdate | null>;
/**
 * Скачивание и установка обновления (установка — только по явному клику юзера).
 *
 * `onEvent` — прогресс скачивания (Started/Progress/Finished из plugin-updater);
 * фаза установки NSIS-инсталлером плагином не отчитывается, а на Android
 * установку ведёт системный установщик — там прогресс не эмитится вовсе.
 */
export declare function downloadAndInstallUpdate(update: AppUpdate, onEvent?: (progress: DownloadEvent) => void): Promise<void>;
export { updateStore, type UpdateState, type UpdateStatus, type UpdateStoreHooks, } from './update-store';
import './web-components';
