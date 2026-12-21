/**
 * Разрешённые роутеры панели `<cloud-routers-panel>`: разбор атрибута `routers`
 * и мобильный фильтр.
 *
 * Модуль намеренно БЕЗ зависимостей (ни DOM, ни `@tauri-apps/*`): его импортирует
 * `node:test` без jsdom (`test/router-allowlist.test.mjs`), а панель — в браузере.
 * Поэтому SSOT списка роутеров живёт здесь, а `./index` его реэкспортирует.
 */

/**
 * Идентификаторы роутеров — единственный источник истины (тип выводится из списка).
 *
 * 9Router выпилен 21.12.2026: в плагине остался единственный роутер — наш
 * нативный шлюз. Список сохранён, чтобы добавление второго роутера снова
 * начиналось с одной строки здесь.
 */
export const ROUTER_IDS = ['gateway'] as const

/** Идентификатор роутера. */
export type RouterId = (typeof ROUTER_IDS)[number]

/** Нативный шлюз плагина: единственный роутер. */
export const NATIVE_GATEWAY: RouterId = 'gateway'

/**
 * Список роутеров, которые панель имеет право показывать.
 *
 * `attr` — значение атрибута `routers` (список `RouterId` через запятую) или
 * `null`, если атрибута нет. `mobile` — хост помечен `body.platform-mobile`.
 *
 * Правила:
 * - атрибута нет / он пуст / в нём нет ни одного знакомого id → фильтра нет
 *   (обратная совместимость: опечатка в хосте не должна прятать роутеры);
 * - незнакомые id игнорируются, порядок — как в `ROUTER_IDS`, а не в атрибуте;
 * - после фильтра пусто (например, `routers="9router"` на mobile) → fallback
 *   `gateway`: пустой список сломал бы панель (нет ни вкладок, ни активного
 *   роутера).
 */
export function parseRouterAllowlist(attr: string | null, mobile: boolean): RouterId[] {
  const known = ROUTER_IDS.filter((id) => !(mobile && id !== NATIVE_GATEWAY))
  const requested = (attr ?? '')
    .split(',')
    .map((part) => part.trim().toLowerCase())
    .filter((part): part is RouterId => (ROUTER_IDS as readonly string[]).includes(part))
  const ids = requested.length ? known.filter((id) => requested.includes(id)) : known
  return ids.length ? ids : [NATIVE_GATEWAY]
}
