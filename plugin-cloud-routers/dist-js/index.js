import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
/**
 * Плагин `plugin-cloud-routers` — шлюз облачных LLM.
 *
 * Все вызовы идут через `plugin:cloud-routers|<command>` (identifier из `Builder::new("cloud-routers")`).
 * Установка самодостаточна (портативный node.exe + npm-бандл), сервер стартует
 * лениво по требованию и гасится при выходе приложения.
 */
/** Tauri-событие прогресса установки: `{ router, stage, done, total, text }`. */
export const PROGRESS_EVENT = 'cloud-routers-progress';
/** Tauri-событие порции стриминга: `{ router, text, author, kind }`. */
export const CHUNK_EVENT = 'cloud-routers-chunk';
/** Tauri-событие «открыть дашборд вкладкой в хосте»: `{ router, base_url }`. */
export const OPEN_DASHBOARD_EVENT = 'cloud-routers-open-dashboard';
// LOGIN_STATE_EVENT / LoginStatePayload / onLoginState живут в ./login_events
// (SSOT-модуль без цикла: док-контракт там же). Реэкспорт сохраняет внешнее
// API пакета. Причина переезда — TDZ-кейс 18.10.2026 (см. login_events.ts).
export { LOGIN_STATE_EVENT, onLoginState } from './login_events';
// SSOT списка роутеров переехал в ./router-allowlist — модуль без зависимостей
// (ни DOM, ни @tauri-apps/*): его импортирует node:test без jsdom. Реэкспорт
// сохраняет внешнее API пакета (`ROUTER_IDS`, `RouterId`).
export { ROUTER_IDS } from './router-allowlist';
// ─────────────────────────────── Команды ───────────────────────────────
/** Статус шлюза (для индикатора). Сервер НЕ запускает. */
export function getStatus(router) {
    return invoke('plugin:cloud-routers|get_status', { router });
}
/**
 * Установить / обновить роутер (портативный Node.js + npm-бандл).
 * @param force переустановить даже при совпадающей версии
 */
export function installOrUpdate(router, force = false) {
    return invoke('plugin:cloud-routers|install_or_update', { router, force });
}
/**
 * Переустановить роутер «с нуля»: остановить сервер, снести установку и
 * каталог данных (настройки дашборда, включая пароль; сохранённые комбо),
 * поставить последнюю версию заново. Первый старт после переустановки
 * выключает экран логина.
 *
 * Операция НЕОБРАТИМО удаляет данные роутера — UI обязан предупредить
 * пользователя до вызова (панель делает это двойным подтверждением).
 */
export function reinstall(router) {
    return invoke('plugin:cloud-routers|reinstall', { router });
}
/** Ленивый автозапуск по требованию (no-op, если сервер уже жив). */
export function ensureStarted(router) {
    return invoke('plugin:cloud-routers|ensure_started', { router });
}
/** Остановить сервер. */
export function stop(router) {
    return invoke('plugin:cloud-routers|stop', { router });
}
/**
 * Сменить папку установки и проверить наличие роутера по новому пути.
 * Возвращает статус, пересчитанный под выбранную папку (installed/running).
 */
export function setRouterDir(router, path) {
    return invoke('plugin:cloud-routers|set_router_dir', { router, path });
}
/**
 * Включить/выключить автозапуск роутера при старте приложения-хоста.
 *
 * Это НЕ {@link ensureStarted} (ленивый подъём при выборе комбо): здесь
 * сохраняется намерение «поднимать при каждом запуске приложения», и сам подъём
 * делает backend в своём старте. Возвращает обновлённый статус, где флаг уже
 * прочитан из конфига — UI не держит второго источника правды.
 */
export function setStartOnLaunch(router, enabled) {
    return invoke('plugin:cloud-routers|set_start_on_launch', { router, enabled });
}
/**
 * Включить/выключить автообновление нативного шлюза при старте приложения.
 *
 * Только для нативного шлюза: node-роутер обновляется из npm явным действием
 * пользователя. Возвращает обновлённый статус (флаг прочитан из конфига).
 */
export function setAutoUpdate(router, enabled) {
    return invoke('plugin:cloud-routers|set_auto_update', { router, enabled });
}
/** Список LLM-комбо (лениво стартует сервер, если нужно). */
export function getCombos(router) {
    return invoke('plugin:cloud-routers|get_combos', { router });
}
/**
 * Сохранить API-ключ роутера (нужен для `/v1/chat/completions` через комбо).
 * Пустая строка — очистить сохранённый ключ. Возвращает статус шлюза.
 */
export function setApiKey(router, key) {
    return invoke('plugin:cloud-routers|set_api_key', { router, key });
}
/** Проверить наличие обновления роутера. Возвращает обе версии и причину. */
export function checkRouterUpdate(router) {
    return invoke('plugin:cloud-routers|check_router_update', { router });
}
/**
 * Список версий, на которые можно откатить нативный шлюз (архив + комплект).
 * Активная версия в список не входит.
 */
export function listGatewayVersions(router) {
    return invoke('plugin:cloud-routers|list_gateway_versions', { router });
}
/**
 * Откатить нативный шлюз на версию с указанным `contentId`.
 *
 * Сравнение по хэшу, а не по строке версии: дата хоста у двух записей одного
 * кода может отличаться. Возвращает статус после отката.
 */
export function rollbackGateway(router, contentId) {
    return invoke('plugin:cloud-routers|rollback_gateway', { router, contentId });
}
/**
 * Запросить показ веб-дашборда роутера.
 *
 * Команда поднимает роутер, если он не отвечает, и возвращает управление
 * событием {@link OPEN_DASHBOARD_EVENT}: вкладку с дашбордом показывает хост.
 * Сам плагин браузер не запускает.
 */
export function openDashboard(router) {
    return invoke('plugin:cloud-routers|open_dashboard', { router });
}
/**
 * Чат через роутер (OpenAI-совместимый, стриминг).
 * Порции текста летят событием `cloud-routers-chunk`; полный ответ тоже возвращается.
 */
export function chatCompletion(router, opts) {
    return invoke('plugin:cloud-routers|chat_completion', {
        router,
        model: opts.model,
        messages: opts.messages,
        maxTokens: opts.maxTokens,
        temperature: opts.temperature,
        author: opts.author,
    });
}
// ─────────────────────────────── События ───────────────────────────────
/** Подписка на прогресс установки. Возвращает функцию отписки. */
export function onProgress(cb) {
    return listen(PROGRESS_EVENT, (e) => cb(e.payload));
}
/** Подписка на порции стриминга чата. Возвращает функцию отписки. */
export function onChunk(cb) {
    return listen(CHUNK_EVENT, (e) => cb(e.payload));
}
/** Подписка на запрос открыть дашборд вкладкой внутри хоста.
 *
 * Событие шлёт плагин после того, как роутер поднят и адрес проверен; хосту
 * остаётся показать вкладку. Возвращает функцию отписки. */
export function onOpenDashboard(cb) {
    return listen(OPEN_DASHBOARD_EVENT, (e) => cb(e.payload));
}
/** Tauri-событие «состояние жизни шлюза изменилось» (супервизор плагина,
 * тик 3 с, события только на переходах): `{ router, running, port, base_url }`. */
export const STATUS_EVENT = 'cloud-routers-status';
/** Подписка на события жизни шлюза от супервизора.
 *
 * Получатели: панель (немедленный refresh пилюли вместо 15-с опроса) и хост
 * (перезагрузка застрявших на странице ошибки вкладок дашборда при
 * `running:true`). Возвращает функцию отписки. */
export function onStatusChange(cb) {
    return listen(STATUS_EVENT, (e) => cb(e.payload));
}
// onLoginState переехал в ./login_events (реэкспорт стоит выше по файлу).
// Side-effect: импорт пакета регистрирует Web Component <cloud-routers-panel>.
import './web-components';
export { getUpdateState, onUpdateState, setUpdateState, checkUpdate, initUpdateWatcher, } from './updates';
