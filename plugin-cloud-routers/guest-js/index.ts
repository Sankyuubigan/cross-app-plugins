import { invoke } from '@tauri-apps/api/core'
import { listen } from '@tauri-apps/api/event'
import type { RouterId } from './router-allowlist'

/**
 * Плагин `plugin-cloud-routers` — шлюз облачных LLM.
 *
 * Все вызовы идут через `plugin:cloud-routers|<command>` (identifier из `Builder::new("cloud-routers")`).
 * Установка самодостаточна (портативный node.exe + npm-бандл), сервер стартует
 * лениво по требованию и гасится при выходе приложения.
 */

/** Tauri-событие прогресса установки: `{ router, stage, done, total, text }`. */
export const PROGRESS_EVENT = 'cloud-routers-progress'
/** Tauri-событие порции стриминга: `{ router, text, author, kind }`. */
export const CHUNK_EVENT = 'cloud-routers-chunk'
/** Tauri-событие «открыть дашборд вкладкой в хосте»: `{ router, base_url }`. */
export const OPEN_DASHBOARD_EVENT = 'cloud-routers-open-dashboard'

/** Payload события «открыть дашборд»: роутер и его базовый адрес (роутер к этому
 * моменту уже поднят — адрес проверен health-вызовом на стороне плагина). */
export interface OpenDashboardPayload {
  router: RouterId
  base_url: string
}

// LOGIN_STATE_EVENT / LoginStatePayload / onLoginState живут в ./login_events
// (SSOT-модуль без цикла: док-контракт там же). Реэкспорт сохраняет внешнее
// API пакета. Причина переезда — TDZ-кейс 18.10.2026 (см. login_events.ts).
export { LOGIN_STATE_EVENT, onLoginState } from './login_events'
export type { LoginStatePayload } from './login_events'

// SSOT списка роутеров переехал в ./router-allowlist — модуль без зависимостей
// (ни DOM, ни @tauri-apps/*): его импортирует node:test без jsdom. Реэкспорт
// сохраняет внешнее API пакета (`ROUTER_IDS`, `RouterId`).
export { ROUTER_IDS } from './router-allowlist'
export type { RouterId } from './router-allowlist'

/** Вид роутера: node-бандл из npm либо наш собственный бинарь шлюза. */
export type RouterKind = 'node-bundle' | 'native-gateway'

export interface RouterStatus {
  /** Роутер установлен (для шлюза — наличие бинаря). */
  installed: boolean
  /** Порт отвечает (сервер жив). */
  running: boolean
  version: string | null
  /** Версия портативного Node.js. У шлюза — `null`: у него нет Node. */
  node_version: string | null
  port: number
  base_url: string
  /** Папка установки. */
  path: string
  data_dir: string
  db_present: boolean
  node_present: boolean
  server_present: boolean
  /** Человеко-читаемое сообщение для UI. */
  message: string
  /**
   * Вид роутера.
   *
   * UI обязан смотреть на это поле, а не угадывать вид по наличию
   * `node_present`: у шлюза Node нет, и «Node —» выглядит как у node-роутера с
   * не установленным Node, хотя кнопки у них разные.
   */
  kind: RouterKind
  /** Нужна ли кнопка установки. */
  can_install: boolean
  /** Есть ли смысл в проверке обновления (только у npm-роутеров). */
  can_check_update: boolean
  /** Показывать ли строки Node и БД. */
  has_npm_runtime: boolean
  /**
   * Последняя неудачная попытка обновления.
   *
   * `null` — обновление не проваливалось. Присутствие поля обязано быть
   * видно пользователю: после сбоя состояние иначе неотличимо от «обновлений
   * не было», и человек решает, что ничего не сломалось (core_rules.md §2.2).
   */
  failed_update: FailedUpdateInfo | null
  /**
   * Автозапуск при старте приложения-хоста (чекбокс в панели).
   *
   * Отдельно от ленивого подъёма при выборе комбо: здесь — намерение «поднимать
   * при каждом запуске приложения». Источник правды один: это поле статуса.
   */
  start_on_launch: boolean
  /**
   * Автообновление нативного шлюза при старте приложения-хоста (чекбокс в
   * панели): «мягкое» обновление на ходу — drain, подмена бинаря, рестарт,
   * если шлюз работал. Источник правды один: это поле статуса.
   */
  auto_update: boolean
}

/** Исход последней попытки обновления. */
export interface FailedUpdateInfo {
  /** Версия, до которой пытались обновиться. */
  target_version: string
  /** Unix-время попытки (секунды). */
  at_unix: number
  /** Короткая причина сбоя (с хвостом вывода npm/postinstall). */
  reason: string
}

/**
 * Историческое имя интерфейса статуса.
 *
 * Переименовано в `RouterStatus` вместе с добавлением шлюза: у роутеров больше
 * одного вида, и имя про один из них вводило в заблуждение. Экспорт оставлен
 * для совместимости с существующим кодом хоста.
 */
export type NineRouterStatus = RouterStatus

/** Комбо роутера (LLM-набор провайдеров с авто-fallback). */
export interface ComboInfo {
  name: string
  kind?: string | null
  models: string[]
}

export interface ChatMessage {
  role: 'system' | 'user' | 'assistant' | string
  content: string
}

export interface ChatCompletionOptions {
  /** Имя комбо (значение из `getCombos`). */
  model: string
  messages: ChatMessage[]
  maxTokens?: number
  temperature?: number
  /** Автор-метка для события `cloud-routers-chunk` (проброс в UI хоста). */
  author?: string
}

export interface ProgressPayload {
  router: RouterId
  stage: string
  done: number
  total: number
  text: string
}

export interface ChunkPayload {
  router: RouterId
  text: string
  author: string
  kind: string
}

// ─────────────────────────────── Команды ───────────────────────────────

/** Статус шлюза (для индикатора). Сервер НЕ запускает. */
export function getStatus(router: RouterId): Promise<RouterStatus> {
  return invoke<RouterStatus>('plugin:cloud-routers|get_status', { router })
}

/**
 * Установить / обновить роутер (портативный Node.js + npm-бандл).
 * @param force переустановить даже при совпадающей версии
 */
export function installOrUpdate(router: RouterId, force = false): Promise<RouterStatus> {
  return invoke<RouterStatus>('plugin:cloud-routers|install_or_update', { router, force })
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
export function reinstall(router: RouterId): Promise<RouterStatus> {
  return invoke<RouterStatus>('plugin:cloud-routers|reinstall', { router })
}

/** Ленивый автозапуск по требованию (no-op, если сервер уже жив). */
export function ensureStarted(router: RouterId): Promise<RouterStatus> {
  return invoke<RouterStatus>('plugin:cloud-routers|ensure_started', { router })
}

/** Остановить сервер. */
export function stop(router: RouterId): Promise<RouterStatus> {
  return invoke<RouterStatus>('plugin:cloud-routers|stop', { router })
}

/**
 * Сменить папку установки и проверить наличие роутера по новому пути.
 * Возвращает статус, пересчитанный под выбранную папку (installed/running).
 */
export function setRouterDir(router: RouterId, path: string): Promise<RouterStatus> {
  return invoke<RouterStatus>('plugin:cloud-routers|set_router_dir', { router, path })
}

/**
 * Включить/выключить автозапуск роутера при старте приложения-хоста.
 *
 * Это НЕ {@link ensureStarted} (ленивый подъём при выборе комбо): здесь
 * сохраняется намерение «поднимать при каждом запуске приложения», и сам подъём
 * делает backend в своём старте. Возвращает обновлённый статус, где флаг уже
 * прочитан из конфига — UI не держит второго источника правды.
 */
export function setStartOnLaunch(router: RouterId, enabled: boolean): Promise<RouterStatus> {
  return invoke<RouterStatus>('plugin:cloud-routers|set_start_on_launch', { router, enabled })
}

/**
 * Включить/выключить автообновление нативного шлюза при старте приложения.
 *
 * Только для нативного шлюза: node-роутер обновляется из npm явным действием
 * пользователя. Возвращает обновлённый статус (флаг прочитан из конфига).
 */
export function setAutoUpdate(router: RouterId, enabled: boolean): Promise<RouterStatus> {
  return invoke<RouterStatus>('plugin:cloud-routers|set_auto_update', { router, enabled })
}

/** Список LLM-комбо (лениво стартует сервер, если нужно). */
export function getCombos(router: RouterId): Promise<ComboInfo[]> {
  return invoke<ComboInfo[]>('plugin:cloud-routers|get_combos', { router })
}

/**
 * Сохранить API-ключ роутера (нужен для `/v1/chat/completions` через комбо).
 * Пустая строка — очистить сохранённый ключ. Возвращает статус шлюза.
 */
export function setApiKey(router: RouterId, key: string): Promise<RouterStatus> {
  return invoke<RouterStatus>('plugin:cloud-routers|set_api_key', { router, key })
}

/**
 * Ответ проверки обновления: две версии и причина. Старый контракт с одной
 * строкой показывал «доступно v0.1.9» при уже установленной v0.1.9.
 *
 * `kind` — решение установщика: `update` (источник новее), `downgrade`
 * (старше — «Обновить» запрещено), `none` (тот же код), `unknown` (порядок
 * доказать нельзя). UI рисует кнопку обновления только при `update`.
 */
export type UpdateKind = 'update' | 'downgrade' | 'none' | 'unknown'

export interface RouterUpdateInfo {
  hasUpdate: boolean
  installed: string | null
  available: string | null
  reason: string
  kind: UpdateKind
  installedBuiltAt?: number | null
  availableBuiltAt?: number | null
}

/** Проверить наличие обновления роутера. Возвращает обе версии и причину. */
export function checkRouterUpdate(router: RouterId): Promise<RouterUpdateInfo> {
  return invoke<RouterUpdateInfo>('plugin:cloud-routers|check_router_update', { router })
}

/** Версия шлюза, доступная для отката (ответ `listGatewayVersions`). */
export interface GatewayVersionInfo {
  /** Полная версия, как её печатает бинарь. */
  version: string
  /** Идентификатор содержимого (хэш) — аргумент {@link rollbackGateway}. */
  contentId: string
  /** `archive` — сохранена установщиком; `bundled` — версия комплекта хоста. */
  source: 'archive' | 'bundled'
  /** Unix-время архивации; у версии комплекта отсутствует. */
  archivedAt: number | null
}

/**
 * Список версий, на которые можно откатить нативный шлюз (архив + комплект).
 * Активная версия в список не входит.
 */
export function listGatewayVersions(router: RouterId): Promise<GatewayVersionInfo[]> {
  return invoke<GatewayVersionInfo[]>('plugin:cloud-routers|list_gateway_versions', { router })
}

/**
 * Откатить нативный шлюз на версию с указанным `contentId`.
 *
 * Сравнение по хэшу, а не по строке версии: дата хоста у двух записей одного
 * кода может отличаться. Возвращает статус после отката.
 */
export function rollbackGateway(router: RouterId, contentId: string): Promise<RouterStatus> {
  return invoke<RouterStatus>('plugin:cloud-routers|rollback_gateway', { router, contentId })
}

/**
 * Запросить показ веб-дашборда роутера.
 *
 * Команда поднимает роутер, если он не отвечает, и возвращает управление
 * событием {@link OPEN_DASHBOARD_EVENT}: вкладку с дашбордом показывает хост.
 * Сам плагин браузер не запускает.
 */
export function openDashboard(router: RouterId): Promise<void> {
  return invoke<void>('plugin:cloud-routers|open_dashboard', { router })
}

/**
 * Чат через роутер (OpenAI-совместимый, стриминг).
 * Порции текста летят событием `cloud-routers-chunk`; полный ответ тоже возвращается.
 */
export function chatCompletion(router: RouterId, opts: ChatCompletionOptions): Promise<string> {
  return invoke<string>('plugin:cloud-routers|chat_completion', {
    router,
    model: opts.model,
    messages: opts.messages,
    maxTokens: opts.maxTokens,
    temperature: opts.temperature,
    author: opts.author,
  })
}

// ─────────────────────────────── События ───────────────────────────────

/** Подписка на прогресс установки. Возвращает функцию отписки. */
export function onProgress(cb: (p: ProgressPayload) => void): Promise<() => void> {
  return listen<ProgressPayload>(PROGRESS_EVENT, (e) => cb(e.payload))
}

/** Подписка на порции стриминга чата. Возвращает функцию отписки. */
export function onChunk(cb: (c: ChunkPayload) => void): Promise<() => void> {
  return listen<ChunkPayload>(CHUNK_EVENT, (e) => cb(e.payload))
}

/** Подписка на запрос открыть дашборд вкладкой внутри хоста.
 *
 * Событие шлёт плагин после того, как роутер поднят и адрес проверен; хосту
 * остаётся показать вкладку. Возвращает функцию отписки. */
export function onOpenDashboard(cb: (p: OpenDashboardPayload) => void): Promise<() => void> {
  return listen<OpenDashboardPayload>(OPEN_DASHBOARD_EVENT, (e) => cb(e.payload))
}

/** Tauri-событие «состояние жизни шлюза изменилось» (супервизор плагина,
 * тик 3 с, события только на переходах): `{ router, running, port, base_url }`. */
export const STATUS_EVENT = 'cloud-routers-status'

/** Payload события статуса жизни. `running:false` приходит и на смерть
 * (запись процесса была, порт умер), и на штатную остановку. */
export interface StatusPayload {
  router: RouterId
  running: boolean
  port?: number
  base_url: string
}

/** Подписка на события жизни шлюза от супервизора.
 *
 * Получатели: панель (немедленный refresh пилюли вместо 15-с опроса) и хост
 * (перезагрузка застрявших на странице ошибки вкладок дашборда при
 * `running:true`). Возвращает функцию отписки. */
export function onStatusChange(cb: (p: StatusPayload) => void): Promise<() => void> {
  return listen<StatusPayload>(STATUS_EVENT, (e) => cb(e.payload))
}

// onLoginState переехал в ./login_events (реэкспорт стоит выше по файлу).
// Side-effect: импорт пакета регистрирует Web Component <cloud-routers-panel>.
import './web-components'

export {
  getUpdateState,
  onUpdateState,
  setUpdateState,
  checkUpdate,
  initUpdateWatcher,
} from './updates'
export type { PluginUpdateState } from './updates'
