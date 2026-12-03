import type { DownloadEvent } from '@tauri-apps/plugin-updater';
/** Платформа считается мобильной по тому же признаку, что и весь хост. */
export declare function isMobilePlatform(): boolean;
/** Информация об Android-обновлении с хоста (`api/updater_android.rs`). */
export interface AndroidUpdateInfo {
    version: string;
    url: string;
    notes: string;
}
/**
 * Платформенный контракт обновления — единый для desktop и Android.
 *
 * Оба пути отдают этот интерфейс, поэтому стор и UI не раздваиваются:
 * разница только в том, какая команда ушла в Rust.
 */
export interface AppUpdate {
    version: string;
    /** Android: URL APK из latest.json (десктопу не нужен). */
    androidUrl?: string;
    /** Скачивание + запуск установки. `onEvent` — только десктопный прогресс. */
    downloadAndInstall: (onEvent?: (e: DownloadEvent) => void) => Promise<void>;
}
/**
 * Проверить обновление для Android.
 *
 * Хост зовёт `about_updates_core::check_for_update` — ту же цепочку
 * latest.json → GitHub → «нет обновлений», что и десктоп. `signature` для APK
 * не проверяется: подпись APK валидирует ОС при установке.
 */
export declare function androidCheckForUpdate(): Promise<AndroidUpdateInfo | null>;
/**
 * Скачать APK и открыть системный установщик.
 *
 * Прогресс не эмитится: загрузка идёт штатным `downloader` (событие
 * `downloader:progress`), а установку ведёт система после ACTION_VIEW —
 * процентов внутри системного установщика приложению не видно, и рисовать
 * «100%» на нашей стороне было бы выдумкой.
 */
export declare function androidInstallUpdate(url: string, version: string): Promise<string>;
/** Update-объект для Android-обновления (контракт тот же, что у desktop). */
export declare function androidUpdateHandle(info: AndroidUpdateInfo): AppUpdate;
