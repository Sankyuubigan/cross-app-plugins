/**
 * Платформенная развилка обновлений — ОДНА точка на весь плагин.
 *
 * На десктопе канал — официальный `tauri-plugin-updater` (читает latest.json
 * хоста, ставит NSIS). На Android его нет структурно: NSIS-инсталлер не
 * существует, а обновление — это APK, который система ставит сама через
 * ACTION_VIEW. Поэтому здесь тонкий адаптер: тот же контракт, разная механика
 * под капотом. Второй набор панелей не строим (§0.7): UI один.
 */
import { invoke } from '@tauri-apps/api/core'
import type { DownloadEvent } from '@tauri-apps/plugin-updater'

/** Платформа считается мобильной по тому же признаку, что и весь хост. */
export function isMobilePlatform(): boolean {
  return typeof document !== 'undefined' && document.body.classList.contains('platform-mobile')
}

/** Информация об Android-обновлении с хоста (`api/updater_android.rs`). */
export interface AndroidUpdateInfo {
  version: string
  url: string
  notes: string
}

/**
 * Платформенный контракт обновления — единый для desktop и Android.
 *
 * Оба пути отдают этот интерфейс, поэтому стор и UI не раздваиваются:
 * разница только в том, какая команда ушла в Rust.
 */
export interface AppUpdate {
  version: string
  /** Android: URL APK из latest.json (десктопу не нужен). */
  androidUrl?: string
  /** Скачивание + запуск установки. `onEvent` — только десктопный прогресс. */
  downloadAndInstall: (onEvent?: (e: DownloadEvent) => void) => Promise<void>
}

/**
 * Проверить обновление для Android.
 *
 * Хост зовёт `about_updates_core::check_for_update` — ту же цепочку
 * latest.json → GitHub → «нет обновлений», что и десктоп. `signature` для APK
 * не проверяется: подпись APK валидирует ОС при установке.
 */
export async function androidCheckForUpdate(): Promise<AndroidUpdateInfo | null> {
  return invoke<AndroidUpdateInfo | null>('android_check_update')
}

/**
 * Скачать APK и открыть системный установщик.
 *
 * Прогресс не эмитится: загрузка идёт штатным `downloader` (событие
 * `downloader:progress`), а установку ведёт система после ACTION_VIEW —
 * процентов внутри системного установщика приложению не видно, и рисовать
 * «100%» на нашей стороне было бы выдумкой.
 */
export async function androidInstallUpdate(url: string, version: string): Promise<string> {
  return invoke<string>('android_install_update', { url, version })
}

/** Update-объект для Android-обновления (контракт тот же, что у desktop). */
export function androidUpdateHandle(info: AndroidUpdateInfo): AppUpdate {
  return {
    version: info.version,
    androidUrl: info.url,
    downloadAndInstall: async () => {
      await androidInstallUpdate(info.url, info.version)
    },
  }
}
