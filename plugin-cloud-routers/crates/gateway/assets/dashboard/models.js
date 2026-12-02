// Домен вкладки «Модели» дашборда: выбор моделей, которые видит чат/IDE.
//
// Разделение файлов — «по домену» (как providers.js/combos.js). Единственный
// источник правды — REST API шлюза: выбор хранится в ProviderConfig.visible_models
// (белый список id моделей — «что показывать»), записывается PATCH-ем
// /api/providers/:id и применяется на бэкенде В ЕДИНСТВЕННОМ построителе списка
// list_combos (core/src/models.rs) — через него идут /v1/models, /api/combos и
// файловый фолбэк хоста. Дропдаун чата обновляется живо: notifyHost → хост
// перечитывает /api/combos.
//
// Семантика: галочка = модель видна в списке чата/IDE; неотмеченная модель
// исчезает ТОЛЬКО из списка, маршрутизация не трогается (resolve_combo конфиг
// читает напрямую) — старые сессии и IDE с прямым id продолжают работать.
// Пустой visible_models = показывать ничего (едино правило без веток). Инвариант
// «Обновить модели» не раздаёт видимость (баг 13→24) держится моделью данных:
// новый id апстрима структурно неотмечен.
//
// Stale-выбор («пометить нерабочими»): модель, отмеченная юзером, но исчезнувшая
// у апстрима, ОСТАЁТСЯ отмеченной в visible_models (чекбокса у неё нет — список
// рисуется из p.models); когда модель вернётся, она снова видима сама.
//
// Копирование комбо-id (25.11.2026): клик по НАЗВАНИЮ модели кладёт в буфер
// `провайдер/модель` — ровно ту строку, что понимает хост/IDE (разделитель —
// первый `/`: id моделей реальных апстримов сам содержит слэши, id провайдера —
// никогда). Галочка видимости переключается кликом по самому чекбоксу: у
// <label> клик по названию по умолчанию активирует чекбокс, и обработчик
// копирования это поведение ОТМЕНЯЕТ намеренно — иначе копирование молча
// меняло бы выбор моделей.

import {
  $, $$, state, api, esc, plural, fail, busy, notifyHost, toast, copyToClipboard,
} from './utils.js';
// Циклический импорт безопасен: refreshAll — function-декларация в app.js,
// к моменту любого вызова модуль с ней уже вычислен (паттерн combos.js).
import { refreshAll } from './app.js';

// Дебаунс PATCH на провайдера: серия кликов по галочкам = один PATCH и одна
// запись конфига на диск. Ключ Map — id провайдера.
const SAVE_DEBOUNCE_MS = 500;
const saveTimers = new Map();

// Вердикты «Проверить выбранные модели» — ТОЛЬКО в памяти страницы.
// Вердикт — снимок состояния на момент проверки: после перезапуска шлюза или
// смены ключа он не обязан быть правдой, поэтому на диск не пишется и при
// перезагрузке дашборда честно исчезает.
// providerId -> Map(model -> result из POST /api/providers/:id/models/check).
const modelChecks = new Map();

// ───────────────────────────── рендер вкладки ─────────────────────────────

/** Перерисовать вкладку «Модели». Вызывается из refreshAll (app.js). */
export function renderModels() {
  renderModelsList();
}

function renderModelsList() {
  const list = $('#models-list');
  const ready = state.config.providers.filter(p => p.models_count > 0);
  if (!ready.length) {
    list.innerHTML = '<div class="gw-empty">Моделей пока нет.<br>' +
      'Добавьте провайдера и нажмите «Обновить модели» — список опрашивается у провайдера, а не берётся из каталога.</div>';
    applyModelsFilter();
    return;
  }
  list.innerHTML = ready.map(providerCard).join('');
  // Пометки проверки переживают перерисовку: кэш в памяти, DOM — производный.
  for (const providerId of modelChecks.keys()) applyModelMarks(providerId);
  applyModelsFilter();
}

/** Allowlist провайдера как Set: id, отмеченные для чата. Пусто = не показывать
 *  ничего. Id вне p.models — stale-выбор (исчез у апстрима, остался отмеченным). */
function visibleSet(p) {
  return new Set(p.visible_models || []);
}

/** Свёрнутые карточки вкладки «Модели»: id провайдеров, у которых скрыт список.
 *  Состояние живёт в памяти страницы (как и вердикты проверки): переживает
 *  перерисовку innerHTML, но не перезагрузку дашборда — это выбор вида, а не
 *  настройка конфигурации. */
const collapsedCards = new Set();

/** Карточка провайдера: шапка с бейджем «N из M в чате» + сетка чекбоксов. */
function providerCard(p) {
  const chosen = visibleSet(p);
  const total = p.models.length;
  const shown = p.models.filter(m => chosen.has(m)).length;
  const badge = shown === total
    ? `${total} ${plural(total, 'модель', 'модели', 'моделей')} в чате`
    : `в чате ${shown} из ${total}`;
  // warn вычисляется ЗАРАНЕЕ (а не тернарником внутри class="..."): сканер
  // namespace (server.rs) токенизирует класс-литералы по пробелам, голое слово
  // `total` внутри атрибута — ложный «нарушитель gw-».
  const warn = shown === total ? '' : ' gw-warn';
  const collapsed = collapsedCards.has(p.id);
  const items = p.models.map((m) => {
    // Комбо-id — то, чем модель зовётся снаружи: `{provider_id}/{model_id}`.
    // Та же строка уже показана в шапке карточки («В чате как»), поэтому в
    // буфер уходит именно она, а не голый id модели.
    const combo = `${p.id}/${m}`;
    return (
      `<label class="gw-inline gw-model-item" data-model="${esc(m)}">` +
      `<input type="checkbox" data-model-toggle data-provider="${esc(p.id)}" data-model="${esc(m)}"${chosen.has(m) ? ' checked' : ''}>` +
      `<span data-model-copy="${esc(combo)}" title="${esc(combo)} — клик, чтобы скопировать">${esc(m)}</span>` +
      `</label>`
    );
  }).join('');
  return (
    `<div class="gw-card" data-models-provider="${esc(p.id)}">` +
    `<div class="gw-card-head">` +
    `<span class="gw-name">${esc(p.name)}</span>` +
    `<span class="gw-id">${esc(p.id)}</span>` +
    `<span class="gw-badge${warn}" data-models-badge>${badge}</span>` +
    `<button class="gw-ghost" data-models-fold="${esc(p.id)}"` +
    ` title="Свернуть или развернуть список моделей">${collapsed ? '▸ Развернуть' : '▾ Свернуть'}</button>` +
    `<span class="gw-spacer"></span>` +
    `<button class="gw-ghost" data-models-check="${esc(p.id)}">Проверить выбранные</button>` +
    `<button class="gw-ghost" data-models-showall="${esc(p.id)}">Показать все</button>` +
    `<button class="gw-ghost" data-models-hideall="${esc(p.id)}">Скрыть все</button>` +
    `</div>` +
    `<div class="gw-model-body"${collapsed ? ' hidden' : ''}>` +
    `<div class="gw-kv"><span>В чате как</span><b class="gw-mono">${esc(p.id)}/&lt;модель&gt;</b></div>` +
    `<div class="gw-model-items">${items}</div>` +
    `<div class="gw-model-check-report" data-model-check-report hidden></div>` +
    `</div>` +
    `</div>`
  );
}

/** Показать/скрыть список моделей карточки. `collapsed=false` временно
 *  разворачивает без изменения выбора пользователя (режим поиска). */
function renderFold(card, collapsed) {
  const body = card.querySelector('.gw-model-body');
  if (body) body.hidden = collapsed;
  const btn = card.querySelector('[data-models-fold]');
  if (btn) {
    btn.textContent = collapsed ? '▸ Развернуть' : '▾ Свернуть';
  }
}

/** Клик по «Свернуть/Развернуть»: переключает состояние и перерисовывает. */
function toggleModelsFold(providerId) {
  if (collapsedCards.has(providerId)) collapsedCards.delete(providerId);
  else collapsedCards.add(providerId);
  const card = $(`#models-list .gw-card[data-models-provider="${CSS.escape(providerId)}"]`);
  if (card) renderFold(card, collapsedCards.has(providerId));
}

// ─────────────────────────────── поиск ───────────────────────────────

/** Клиентский фильтр + счётчик: запрос бьётся на слова, каждое слово обязано
 *  найтись в «id модели + id/имя провайдера» без учёта регистра (AND-токены).
 *  Цельный поиск по подстроке здесь сломан по построению: «gemini flash» как
 *  подстрока не встречается в «gemini-2.5-flash» — ни одна модель не
 *  находилась (репорт юзера 08.11.26). Карточка провайдера скрывается целиком,
 *  если ни одна модель не совпала; без запроса — счётчик «N моделей у M
 *  провайдеров». */
function applyModelsFilter() {
  const input = $('#models-search');
  const hint = $('#models-hint');
  if (!input || !hint) return;
  // Слова запроса — независимые требования: «gemini flash» = есть «gemini» И
  // есть «flash». Пустой запрос → tokens = [] → every = истина (все видны).
  const tokens = (input.value || '').trim().toLowerCase().split(/\s+/).filter(Boolean);
  const cards = $$('#models-list .gw-card[data-models-provider]');
  if (!cards.length) { hint.textContent = ''; return; }
  let shown = 0;
  let total = 0;
  cards.forEach((card) => {
    const name = (card.querySelector('.gw-name') || {}).textContent || '';
    const provHay = `${card.dataset.modelsProvider} ${name}`.toLowerCase();
    let inCard = 0;
    card.querySelectorAll('.gw-model-item').forEach((item) => {
      total += 1;
      const hay = `${item.dataset.model} ${provHay}`.toLowerCase();
      const hit = tokens.every(t => hay.includes(t));
      item.classList.toggle('gw-filter-hidden', !hit);
      if (hit) { inCard += 1; }
    });
    card.hidden = tokens.length ? inCard === 0 : false;
    // Поиск обязан показывать совпадения даже в свёрнутой карточке: временно
    // разворачиваем, не меняя выбор пользователя; пустой запрос возвращает
    // сохранённое состояние.
    renderFold(card, tokens.length ? false : collapsedCards.has(card.dataset.modelsProvider));
    shown += inCard;
  });
  hint.textContent = tokens.length
    ? `показано ${shown} из ${total}`
    : `${total} ${plural(total, 'модель', 'модели', 'моделей')} у ${cards.length} провайдеров`;
}

// ─────────────────────────── изменения выбора ───────────────────────────

/** Отмеченное в allowlist вне p.models — stale-выбор (исчез у апстрима,
 *  остался отмеченным): при пересчётах он сохраняется. */
function staleChosen(p) {
  const models = new Set(p.models);
  return (p.visible_models || []).filter(m => !models.has(m));
}

/** Видимость из DOM: отмеченные галочки карточки (включая скрытые фильтром —
 *  их состояние юзер не менял) + stale-выбор. Единственное место, где
 *  visible_models пересобирается из чекбоксов: клик по галочке и булк-кнопки
 *  идут одним путём, иначе «Показать все» и ручной клик разошлись бы. */
function chosenFromDom(card, p) {
  return [...new Set([
    ...[...card.querySelectorAll('.gw-model-item input')]
      .filter(x => x.checked)
      .map(x => x.dataset.model),
    ...staleChosen(p),
  ])];
}

/** Клик по галочке: пересчитать visible_models провайдера из DOM карточки.
 *  Галочки — union DOM-состояния и stale-выбора: id, отмеченные ранее, но
 *  исчезнувшие у апстрима (чекбокса нет — список рисуется из p.models), не
 *  теряются, иначе выбор молча обнулялся бы при первом же churn'е апстрима. */
function onModelToggle(input) {
  const providerId = input.dataset.provider;
  const p = state.config.providers.find(x => x.id === providerId);
  const card = input.closest('.gw-card');
  if (!p || !card) return;
  p.visible_models = chosenFromDom(card, p);
  updateModelsBadge(providerId);
  scheduleSave(providerId);
  // Фильтр не пере-применяется: текст модели не менялся, совпадение с поиском
  // не зависит от галочки.
}

/** «Показать все»/«Скрыть все»: одно атомарное действие с немедленным
 *  сохранением — отложенный PATCH отменяется, чтобы выбор не потерялся, если
 *  страницу закроют сразу после клика.
 *
 *  Кнопка работает по ТОМУ, ЧТО ВИДНО: модели, скрытые фильтром поиска, она
 *  не трогает. Раньше действие игнорировало фильтр — при запросе, оставившем
 *  три строки из ста, «Показать все» отмечало все сто (баг 25.11.2026).
 *  Пустой запрос фильтр ничего не скрывает → прежнее поведение «все = все».
 *  «Скрыть все» подчиняется тому же правилу: скрыть можно то, что показано.
 *
 *  Stale-выбор (модель ушла с апстрима, осталась отмеченной) переживает оба
 *  действия: чекбокса у него нет, поэтому из DOM он не читается и приходит
 *  из staleChosen внутри chosenFromDom. */
async function bulkVisibility(providerId, hideAll, btn) {
  busy(btn, true);
  const p = state.config.providers.find(x => x.id === providerId);
  if (!p) { busy(btn, false); return; }
  clearTimeout(saveTimers.get(providerId));
  saveTimers.delete(providerId);
  const card = $(`#models-list .gw-card[data-models-provider="${CSS.escape(providerId)}"]`);
  if (card) {
    card.querySelectorAll('.gw-model-item').forEach((item) => {
      // Отсев скрытого фильтром — здесь единственное ветвление «что видно»;
      // класс тот же, которым applyModelsFilter помечает несовпадения.
      if (item.classList.contains('gw-filter-hidden')) return;
      const input = item.querySelector('input[data-model-toggle]');
      if (input) input.checked = !hideAll;
    });
    p.visible_models = chosenFromDom(card, p);
  }
  updateModelsBadge(providerId);
  try {
    await saveVisibleNow(providerId);
  } finally { busy(btn, false); }
}

// ───────────────────── проверка доступности моделей ─────────────────────

/** CSS-класс пометки по вердикту сервера. */
function verdictClass(verdict) {
  if (verdict === 'ok') return 'gw-model-ok';
  if (verdict === 'failed') return 'gw-model-fail';
  return 'gw-model-na';
}

function verdictIcon(verdict) {
  if (verdict === 'ok') return '✓';
  if (verdict === 'failed') return '✕';
  return '⛔';
}

/** Тултип пометки: вердикт + статус/латентность + деталь ошибки. */
function verdictHint(res) {
  const parts = [];
  if (res.verdict === 'ok') parts.push('модель отвечает на chat-запрос');
  else if (res.verdict === 'not_chat_model') parts.push('не чат-модель (embedding/tts/whisper/image/rerank)');
  else parts.push('модель не ответила');
  if (res.status) parts.push(`HTTP ${res.status}`);
  if (res.latency_ms) parts.push(`${res.latency_ms} мс`);
  if (res.detail) parts.push(res.detail);
  return parts.join(' · ');
}

function cachedCheck(providerId, model) {
  const byModel = modelChecks.get(providerId);
  return byModel ? byModel.get(model) : undefined;
}

/** Нанести пометки проверки на строки карточки (DOM — производный от кэша). */
function applyModelMarks(providerId) {
  const card = $(`#models-list .gw-card[data-models-provider="${CSS.escape(providerId)}"]`);
  if (!card) return;
  card.querySelectorAll('.gw-model-item').forEach((item) => {
    item.classList.remove('gw-model-ok', 'gw-model-fail', 'gw-model-na');
    const old = item.querySelector('.gw-model-mark');
    if (old) old.remove();
    const res = cachedCheck(providerId, item.dataset.model);
    if (!res) return;
    item.classList.add(verdictClass(res.verdict));
    const mark = document.createElement('span');
    mark.className = 'gw-model-mark';
    mark.textContent = verdictIcon(res.verdict);
    mark.title = verdictHint(res);
    item.appendChild(mark);
  });
  renderCheckReport(card, providerId);
}

/** Причины отказов проверки — видимым текстом под списком, не только в
 *  тултипе каждой пометки. Строится из кэша вердиктов, поэтому переживает
 *  перерисовку карточки. */
function renderCheckReport(card, providerId) {
  const box = card.querySelector('[data-model-check-report]');
  if (!box) return;
  const bad = [...card.querySelectorAll('.gw-model-item')]
    .map(item => cachedCheck(providerId, item.dataset.model))
    .filter(r => r && r.verdict !== 'ok');
  box.hidden = !bad.length;
  box.innerHTML = bad.map(r =>
    `<div class="gw-hint">${r.verdict === 'failed' ? '✕' : '⛔'} ` +
    `<b>${esc(r.model)}</b>: ${esc(verdictHint(r))}</div>`
  ).join('');
}

/**
 * «Проверить выбранные модели»: шлёт отмеченные галочками id на шлюз, который
 * делает по одному минимальному chat-запросу на модель (последовательно).
 *
 * Порог подтверждения — больше 10 моделей: каждая — отдельный сетевой вызов
 * до 20 секунд, и молчаливый запуск такого прогона выглядел бы зависанием.
 */
async function checkSelectedModels(providerId, btn) {
  const card = $(`#models-list .gw-card[data-models-provider="${CSS.escape(providerId)}"]`);
  if (!card) return;
  const models = [...card.querySelectorAll('.gw-model-item input[data-model-toggle]')]
    .filter(x => x.checked)
    .map(x => x.dataset.model);
  if (!models.length) {
    toast('Отметьте модели галочками — проверяются отмеченные', 'err');
    return;
  }
  if (models.length > 10 && !window.confirm(
    `Проверить ${models.length} моделей? Каждая — отдельный chat-запрос до 20 секунд; прогон может занять несколько минут.`
  )) return;
  busy(btn, true);
  try {
    const resp = await api(
      `/api/providers/${encodeURIComponent(providerId)}/models/check`,
      { method: 'POST', body: JSON.stringify({ models }) },
    );
    const results = resp.results || [];
    const byModel = modelChecks.get(providerId) || new Map();
    results.forEach(r => byModel.set(r.model, r));
    modelChecks.set(providerId, byModel);
    applyModelMarks(providerId);
    const ok = results.filter(r => r.verdict === 'ok').length;
    const failed = results.filter(r => r.verdict === 'failed').length;
    const na = results.filter(r => r.verdict === 'not_chat_model').length;
    toast(
      `Проверено ${results.length}: ок ${ok}, не ответили ${failed}, не для чата ${na}`,
      failed ? 'err' : 'ok',
    );
  } catch (e) {
    fail('Не удалось проверить модели', e);
  } finally { busy(btn, false); }
}

// ─────────────────────────────── сохранение ───────────────────────────────

function scheduleSave(providerId) {
  clearTimeout(saveTimers.get(providerId));
  saveTimers.set(providerId, setTimeout(() => {
    saveTimers.delete(providerId);
    void saveVisibleNow(providerId);
  }, SAVE_DEBOUNCE_MS));
}

/** PATCH /api/providers/:id с ПОЛНЫМ списком visible_models провайдера.
 *  Семантика PATCH — «замена списка целиком» (admin.rs ProviderPatch), поэтому
 *  последний PATCH несёт полное состояние: гонка «клик во время полёта»
 *  разрешается сама — клик обновляет state до отправки; из ответа DTO берутся
 *  только model-поля (models/models_count), локальный visible_models не
 *  перезаписывается (серверная нормализация trim/dedup для id из p.models
 *  тождественна; stale-выбор вне p.models сервер бережно переносит). */
async function saveVisibleNow(providerId) {
  const p = state.config.providers.find(x => x.id === providerId);
  if (!p) return;
  try {
    const dto = await api(`/api/providers/${encodeURIComponent(providerId)}`, {
      method: 'PATCH',
      body: JSON.stringify({ visible_models: p.visible_models }),
    });
    // Из ответа берём ТОЛЬКО model-поля: локальный visible_models — истина
    // клиента (серверная нормализация trim/dedup для id из p.models
    // тождественна), а keys и прочие поля карточек провайдеров вкладка не
    // редактирует.
    p.models = dto.models;
    p.models_count = dto.models_count;
    updateModelsBadge(providerId);
    notifyHost('models-visibility-changed');
  } catch (e) {
    // Честность: молчаливой потери галочек не бывает — тост с причиной и
    // перерисовка вкладки из реального состояния сервера.
    fail('Не удалось сохранить выбор моделей', e);
    await refreshAll();
  }
}

// ─────────────────────────────── бейдж ───────────────────────────────

/** Обновить бейдж «N из M в чате» без полного рендера: полный рендер стирал бы
 *  курсор поиска и был бы заметен глазу на каждый клик. */
function updateModelsBadge(providerId) {
  const p = state.config.providers.find(x => x.id === providerId);
  if (!p) return;
  const card = $(`#models-list .gw-card[data-models-provider="${CSS.escape(providerId)}"]`);
  if (!card) return;
  const badge = card.querySelector('[data-models-badge]');
  if (!badge) return;
  const chosen = visibleSet(p);
  const total = p.models.length;
  const shown = p.models.filter(m => chosen.has(m)).length;
  badge.textContent = shown === total
    ? `${total} ${plural(total, 'модель', 'модели', 'моделей')} в чате`
    : `в чате ${shown} из ${total}`;
  badge.classList.toggle('gw-warn', shown !== total);
}

// ─────────────────────────────── биндинг ───────────────────────────────

/** Вызывается один раз из init() app.js: поиск + делегирование на контейнер
 *  списка. Делегирование — потому что renderModels перерисовывает innerHTML:
 *  прямые слушатели на чекбоксах погибли бы при первом же рендере. */
export function bindModelExtras() {
  $('#models-search').addEventListener('input', applyModelsFilter);
  const list = $('#models-list');
  // change ВСПЛЫВАЕТ (в отличие от focus/blur), поэтому делегированный change
  // честен; для булк-кнопок — click.
  list.addEventListener('change', (e) => {
    const t = e.target;
    if (t instanceof HTMLInputElement && t.dataset.modelToggle !== undefined) {
      onModelToggle(t);
    }
  });
  list.addEventListener('click', (e) => {
    // Копирование стоит ПЕРВЫМ: название модели живёт внутри <label>, и
    // отменить активацию чекбокса нужно до разбора остальных кликов.
    const nameEl = e.target.closest('[data-model-copy]');
    if (nameEl) {
      // Без этого клик по span активирует связанный чекбокс label'а —
      // копирование переключало бы видимость модели.
      e.preventDefault();
      void copyModelId(nameEl);
      return;
    }
    const show = e.target.closest('[data-models-showall]');
    const hide = e.target.closest('[data-models-hideall]');
    const check = e.target.closest('[data-models-check]');
    const fold = e.target.closest('[data-models-fold]');
    if (fold) toggleModelsFold(fold.dataset.modelsFold);
    else if (check) void checkSelectedModels(check.dataset.modelsCheck, check);
    else if (show) void bulkVisibility(show.dataset.modelsShowall, false, show);
    else if (hide) void bulkVisibility(hide.dataset.modelsHideall, true, hide);
  });
}

/** Клик по названию модели: скопировать комбо-id `провайдер/модель`.
 *
 *  Копируется ровно то, что видно в title/шапке карточки — то, что хост и IDE
 *  принимают как id модели. Тост честный: при отказе буфера (нет ни Clipboard
 *  API, ни execCommand) пользователь видит ошибку, а не «скопировано». */
async function copyModelId(el) {
  const combo = el.dataset.modelCopy;
  if (!combo) return;
  const ok = await copyToClipboard(combo);
  toast(
    ok ? `Скопировано: ${combo}` : 'Не удалось скопировать (буфер обмена недоступен)',
    ok ? 'ok' : 'err'
  );
}
