import { type UnlistenFn } from '@tauri-apps/api/event';
export interface ErrorReportInput {
    errorType: string;
    message: string;
    stack?: string | null;
    severity?: string;
    kind?: string;
}
/** Подписка на строки лога от единого кастомного log::Log (core rules §2.5). */
export declare function onLogMessage(cb: (line: string) => void): Promise<UnlistenFn>;
/** Разрешённый путь dev-зеркала (test/last_logs.txt) или пустая строка. */
export declare function getLastLogsPath(): Promise<string>;
/** Путь exe-файла лога (например king_orch.log) или null. */
export declare function getLogFilePath(): Promise<string | null>;
/**
 * Хвост лога текущей сессии (последние `maxLines` строк). Нужен вкладке «Логи»:
 * к моменту подключения панели события `logs:message` ещё не содержат старт сессии.
 */
export declare function readLogTail(maxLines: number): Promise<string>;
/** Запись строки лога из frontend через единый логгер (level по умолчанию «FE»). */
export declare function logFront(msg: string): void;
/** Запись строки лога с произвольным уровнем (FE/WARN/ERROR…). Никогда не бросает. */
export declare function logFrontendEvent(level: string, msg: string): Promise<void>;
/** Включить/выключить облачную отправку (синхронизирует flаг allow_error_reports хоста). */
export declare function setReportingEnabled(enabled: boolean): Promise<void>;
/** Анонимное analytics-событие (Aptabase). Возвращает false, если отключено или ошибка. */
export declare function trackEvent(name: string, props?: Record<string, unknown>): Promise<boolean>;
/**
 * Отправка ошибки в облако.
 * kind: "crash" | "unhandled" | "taskException" | "handled",
 * severity: "fatal" | "error".
 * Снимок буфера breadcrumbs прикладывается к отчёту автоматически.
 */
export declare function trackError(report: ErrorReportInput): Promise<void>;
/** Диалог «Сохранить как» + запись текста лога в выбранный файл. Возвращает путь. */
export declare function saveLogsToFile(content: string): Promise<string | null>;
/**
 * Умеет ли платформа отдавать файл логов в системный share-sheet
 * (Android: Telegram, почта, мессенджеры). На десктопе механики нет —
 * там уже есть «Сохранить», второй путь не строим.
 */
export declare function isLogsShareSupported(): Promise<boolean>;
/**
 * Поделиться логами: буфер панели пишется в файл кэша приложения и уходит
 * в системный выбор приложения. Возвращает имя переданного файла.
 *
 * Бросает при отказе (пустой буфер, не-Android, нет приложений для шаринга).
 * Молчаливый catch здесь запрещён: пользователь обязан узнать, что файл
 * никуда не ушёл.
 */
export declare function shareLogsFile(content: string): Promise<string>;
/**
 * Поделиться произвольным текстом файлом (имя и MIME задаёт вызывающий):
 * тот же нативный примитив, что у логов. Web Share в Android WebView для
 * файлов недоступен — фронт ходит сюда, а не в `navigator.share`.
 * Возвращает имя переданного файла; бросает при отказе.
 */
export declare function shareTextFile(content: string, fileName: string, mime: string): Promise<string>;
/** Один раз на старте приложения: window.onerror + unhandledrejection → лог + облако + дамп. */
export declare function initFrontendErrorCapture(): void;
import './web-components';
