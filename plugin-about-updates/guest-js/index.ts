import { invoke } from '@tauri-apps/api/core'
import { check, type DownloadEvent } from '@tauri-apps/plugin-updater'
import {
  androidCheckForUpdate,
  androidUpdateHandle,
  isMobilePlatform,
  type AppUpdate,
  type InstallOutcome,
} from './platform'

export {
  isMobilePlatform,
  type AppUpdate,
  type AndroidUpdateInfo,
  type InstallOutcome,
} from './platform'

export interface ReleaseInfo {
  version: string
  pubDate?: string | null
  notes?: string | null
  downloadUrl: string
  isCurrent: boolean
}

/** Что запускало установку последний раз. */
export type InstallKind = 'rollback' | 'update'

/** Состояние последней установки. */
export type InstallState = 'pending' | 'done' | 'failed'

/** Чем запускалась установка (зеркало Rust `InstallMechanism`). */
export type InstallMechanism = 'nsis' | 'androidPackageInstaller'

/** Отчёт о последней установке: вердикт по фактически установленной версии. */
export interface InstallReport {
  kind: InstallKind
  targetVersion: string
  previousVersion: string
  installer: string
  installerBytes: number
  /** Аргументы запуска: NSIS `/P /UPDATE /R` либо ACTION_VIEW + MIME + URI. */
  launchArgs: string
  startedAt: string
  state: InstallState
  finishedAt?: string | null
  currentVersion?: string | null
  detail?: string | null
  /** Механизм установки; старые отчёты (до Android-отката) — `nsis`. */
  mechanism: InstallMechanism
}

/** История релизов GitHub (для отката). Репозиторий задан в tauri.conf.json плагина. */
export async function getReleaseHistory(): Promise<ReleaseInfo[]> {
  return invoke<ReleaseInfo[]>('plugin:about-updates|get_release_history')
}

/**
 * Откат на конкретный релиз по его URL установщика.
 *
 * `version` обязателен: бэкенд пишет отчёт об установке и на следующем старте
 * сверяет его с фактически установленной версией — без запрошенной версии
 * «откат сработал / не сработал» нечем подтвердить.
 *
 * Возвращает `restart` (десктоп: приложение закрывается) либо
 * `installer-opened` (Android: системный установщик открыт, приложение живёт).
 */
export async function installRelease(
  downloadUrl: string,
  version: string,
): Promise<InstallOutcome> {
  return invoke<InstallOutcome>('plugin:about-updates|install_release', { downloadUrl, version })
}

/** Отчёт о последней установке (откат/обновление) с вердиктом, либо null. */
export async function getInstallReport(): Promise<InstallReport | null> {
  return invoke<InstallReport | null>('plugin:about-updates|get_install_report')
}

/** Версия хост-приложения (SSOT — package_info хоста, плагин на всех платформах). */
export async function getAppVersion(): Promise<string> {
  return invoke<string>('plugin:about-updates|get_app_version')
}

/** Настроенная ссылка «Поддержать автора» (или null, если не задана). */
export async function getSupportUrl(): Promise<string | null> {
  return invoke<string | null>('plugin:about-updates|get_support_url')
}

/**
 * Проверка обновления.
 *
 * Android-ветка идёт через команду плагина `check_update`, которая зовёт
 * `about_updates_core::check_for_update` — ту же цепочку каналов, что десктоп.
 * Ключ платформы в latest.json — `android-aarch64` (SSOT ядра `latest::platform_key`).
 */
export async function checkForUpdate(): Promise<AppUpdate | null> {
  if (isMobilePlatform()) {
    const info = await androidCheckForUpdate()
    return info ? androidUpdateHandle(info) : null
  }
  const found = await check()
  if (!found) return null
  return {
    version: found.version,
    downloadAndInstall: async (onEvent?: (e: DownloadEvent) => void) => {
      await found.downloadAndInstall(onEvent)
      // Десктоп: NSIS запущен, приложение сейчас закроется и перезапустится.
      return 'restart' as const
    },
  }
}

/**
 * Скачивание и установка обновления (установка — только по явному клику юзера).
 *
 * `onEvent` — прогресс скачивания (Started/Progress/Finished из plugin-updater);
 * фаза установки NSIS-инсталлером плагином не отчитывается, а на Android
 * установку ведёт системный установщик — там прогресс не эмитится вовсе.
 */
export async function downloadAndInstallUpdate(
  update: AppUpdate,
  onEvent?: (progress: DownloadEvent) => void,
): Promise<InstallOutcome> {
  return update.downloadAndInstall(onEvent)
}

// Модульный стор обновлений — SSOT состояния обновления/отката для хостов:
// unmount UI не убивает стейт, гварды гонок внутри (см. update-store.ts).
export {
  updateStore,
  type UpdateState,
  type UpdateStatus,
  type UpdateStoreHooks,
} from './update-store'

// Регистрируем Web Component при импорте пакета.
import './web-components'
