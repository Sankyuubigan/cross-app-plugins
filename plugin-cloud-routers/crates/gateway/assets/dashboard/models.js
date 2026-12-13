// Домен модалки «Модели провайдера»: выбор моделей, которые видит чат/IDE.
//
// Модалка открывается кнопкой «Модели» в карточке провайдера (вкладка
// «Провайдеры»): список одного провайдера, тот же поиск/фильтр/проверки.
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

// Параметры кнопки ⚡ «Стабильность»: короткая серия одинаковых запросов.
// Лимиты API (admin.rs): requests 2..=20, timeout 5..=120, общий бюджет 120 с.
const STABILITY_UI_PARAMS = { requests: 8, pause_ms: 1000, timeout_secs: 30, max_tokens: 8 };

// Номер прогона на провайдера: повторный клик по другой модели перебивает
// панель, и опоздавший ответ первого прогона не должен её затирать.
const stabilitySeq = new Map();

// Тост после «Обновить модели» перечисляет исчезнувших из связок участников
// не бесконечно: дальше лимита — «и ещё N». Полный перечень — бейджи в
// карточках связок (вкладка «Комбо») и журнал шлюза.
const TOAST_LIST_LIMIT = 5;

/** «a; b; c» — не больше TOAST_LIST_LIMIT строк, остаток одной сводкой. */
function briefList(items) {
  const shown = items.slice(0, TOAST_LIST_LIMIT).join('; ');
  const rest = items.length - TOAST_LIST_LIMIT;
  return rest > 0 ? `${shown} и ещё ${rest}` : shown;
}

// ──────────────────────────── модалка моделей ────────────────────────────

/** Открыть модалку «Модели» для одного провайдера (кнопка в его карточке). */
export function openModelsModal(providerId) {
  const p = state.config.providers.find(x => x.id === providerId);
  if (!p) return;
  state.modelsProvider = providerId;
  $('#models-modal-title').textContent = `Модели: ${p.name}`;
  $('#models-modal-id').textContent = p.id;
  const search = $('#models-search');
  if (search) search.value = '';
  const health = $('#models-health-filter');
  if (health) health.value = 'all';
  $('#models-modal').hidden = false;
  renderModelsList();
}

export function closeModelsModal() {
  state.modelsProvider = null;
  const modal = $('#models-modal');
  if (modal) modal.hidden = true;
  const list = $('#models-list');
  if (list) list.innerHTML = '';
}

/** Перерисовать список, если модалка открыта. Вызывается из refreshAll. */
export function refreshModelsModal() {
  if (state.modelsProvider) renderModelsList();
}

/**
 * «Обновить модели»: запросить актуальный список у провайдера модалки
 * (`POST /api/providers/:id/models/refresh`) и перечитать конфиг. Модалка
 * при этом НЕ закрывается: refreshAll зовёт refreshModelsModal и список
 * перерисовывается сам. Кнопка «Обновить модели» раньше жила в карточке
 * провайдера; в модалке её место — список моделей тут, а не шапка карточки.
 * Видимость новых id не раздаётся: структурно они неотмечены (см. шапку
 * файла), показ — ручной галочкой.
 */
async function refreshModels(btn) {
  const id = state.modelsProvider;
  if (!id) return;
  busy(btn, true);
  try {
    const r = await api(`/api/providers/${encodeURIComponent(id)}/models/refresh`, { method: 'POST' });
    const head = `Получено ${r.count} ${plural(r.count, 'модель', 'модели', 'моделей')} за ${r.latency_ms} мс`;
    // `vanished` — участники связок, потерявшие модель ИМЕННО этим обновлением
    // (уже помеченные раньше не повторяются). Не ошибка: модели обновились и
    // сохранены, но связка потеряла участника — владелец обязан это увидеть.
    // Постоянная пометка остаётся в карточках связок.
    const gone = r.vanished || [];
    toast(gone.length ? `${head}. Исчезли из связок: ${briefList(gone)}` : head,
      gone.length ? 'warn' : 'ok');
    await refreshAll();
    notifyHost('models-changed');
  } catch (e) { fail('Не удалось получить модели', e); }
  finally { busy(btn, false); }
}

function renderModelsList() {
  const list = $('#models-list');
  const p = state.config.providers.find(x => x.id === state.modelsProvider);
  if (!p) { closeModelsModal(); return; }
  if (!p.models_count) {
    list.innerHTML = '<div class="gw-empty">Моделей пока нет.<br>' +
      'Нажмите «Обновить модели» выше — список опрашивается у провайдера, ' +
      'а не берётся из каталога.</div>';
    $('#models-hint').textContent = '';
    return;
  }
  list.innerHTML = providerCard(p);
  // Пометки проверки переживают перерисовку: кэш в памяти, DOM — производный.
  if (modelChecks.has(p.id)) applyModelMarks(p.id);
  applyModelsFilter();
}

/** Allowlist провайдера как Set: id, отмеченные для чата. Пусто = не показывать
 *  ничего. Id вне p.models — stale-выбор (исчез у апстрима, остался отмеченным). */
function visibleSet(p) {
  return new Set(p.visible_models || []);
}

/** Карточка провайдера в модалке: шапка с бейджем «N из M в чате» + сетка
 *  чекбоксов. Провайдер один (модалка открыта для него), поэтому свёртка
 *  списка не нужна — окно и так прокручивается. */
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
  const items = p.models.map((m) => {
    // Комбо-id — то, чем модель зовётся снаружи: `{provider_id}/{model_id}`.
    // Та же строка уже показана в шапке карточки («В чате как»), поэтому в
    // буфер уходит именно она, а не голый id модели.
    const combo = `${p.id}/${m}`;
    return (
      `<label class="gw-inline gw-model-item" data-model="${esc(m)}">` +
      `<input type="checkbox" data-model-toggle data-provider="${esc(p.id)}" data-model="${esc(m)}"${chosen.has(m) ? ' checked' : ''}>` +
      `<span data-model-copy="${esc(combo)}" title="${esc(combo)} — клик, чтобы скопировать">${esc(m)}</span>` +
      `<button type="button" class="gw-ghost gw-model-stab" data-stability-provider="${esc(p.id)}" data-stability-model="${esc(m)}"` +
      ` title="Стабильность: серия из 8 запросов — покажет, лечится ли ошибка повтором. Ключ не раскрывается">⚡</button>` +
      `</label>`
    );
  }).join('');
  return (
    `<div class="gw-card" data-models-provider="${esc(p.id)}">` +
    `<div class="gw-card-head">` +
    `<span class="gw-name">${esc(p.name)}</span>` +
    `<span class="gw-id">${esc(p.id)}</span>` +
    `<span class="gw-badge${warn}" data-models-badge>${badge}</span>` +
    `<span class="gw-spacer"></span>` +
    `<button class="gw-ghost" data-models-check="${esc(p.id)}">Проверить выбранные</button>` +
    `<button class="gw-ghost" data-models-checkall="${esc(p.id)}"` +
    ` title="Статусы ВСЕХ моделей провайдера из его health-каталога (uptime, p50) — без синтетических запросов">Проверить все (каталог)</button>` +
    `<button class="gw-ghost" data-models-showall="${esc(p.id)}">Показать все</button>` +
    `<button class="gw-ghost" data-models-hideall="${esc(p.id)}">Скрыть все</button>` +
    `</div>` +
    `<div class="gw-model-body">` +
    `<div class="gw-stability" data-model-stability-report hidden></div>` +
    `<div class="gw-kv"><span>В чате как</span><b class="gw-mono">${esc(p.id)}/&lt;модель&gt;</b></div>` +
    `<div class="gw-model-items">${items}</div>` +
    `<div class="gw-model-check-report" data-model-check-report hidden></div>` +
    `</div>` +
    `</div>`
  );
}

// ─────────────────────────────── поиск ───────────────────────────────

/** Клиентский фильтр + счётчик: запрос бьётся на слова, каждое слово обязано
 *  найтись в «id модели + id/имя провайдера» без учёта регистра (AND-токены).
 *  Цельный поиск по подстроке здесь сломан по построению: «gemini flash» как
 *  подстрока не встречается в «gemini-2.5-flash» — ни одна модель не
 *  находилась (репорт юзера 08.11.26). Карточка провайдера скрывается целиком,
 *  если ни одна модель не совпала; без запроса — счётчик «N моделей у M
 *  провайдеров».
 *
 *  Фильтр живости (25.11.2026): третье измерение поверх поиска — «Все / Живые /
 *  Мёртвые» по вердиктам проверки. Смысл — после «Проверить все» на провайдере
 *  с 199 моделями увидеть список для комбо, а не листать всё. Модели без
 *  вердикта при «Живых»/«Мёртвых» скрываются: о них ничего не известно. */
function applyModelsFilter() {
  const input = $('#models-search');
  const hint = $('#models-hint');
  if (!input || !hint) return;
  // Слова запроса — независимые требования: «gemini flash» = есть «gemini» И
  // есть «flash». Пустой запрос → tokens = [] → every = истина (все видны).
  const tokens = (input.value || '').trim().toLowerCase().split(/\s+/).filter(Boolean);
  const health = $('#models-health-filter');
  const healthMode = health ? health.value : 'all';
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
      let hit = tokens.every(t => hay.includes(t));
      if (hit && healthMode !== 'all') {
        const res = cachedCheck(card.dataset.modelsProvider, item.dataset.model);
        if (!res) hit = false;
        else if (healthMode === 'alive') hit = isAliveVerdict(res.verdict);
        else if (healthMode === 'dead') hit = isDeadVerdict(res.verdict);
      }
      item.classList.toggle('gw-filter-hidden', !hit);
      if (hit) { inCard += 1; }
    });
    card.hidden = (tokens.length || healthMode !== 'all') ? inCard === 0 : false;
    shown += inCard;
  });
  hint.textContent = (tokens.length || healthMode !== 'all')
    ? `показано ${shown} из ${total}`
    : `${total} ${plural(total, 'модель', 'модели', 'моделей')}`;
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
  if (verdict === 'degraded' || verdict === 'rate_limited') return 'gw-model-warn';
  if (verdict === 'not_chat_model' || verdict === 'unknown') return 'gw-model-na';
  return 'gw-model-dead';
}

/** Значок вердикта. Мёртвые модели — череп (крестик пользователю не нравится). */
function verdictIcon(verdict) {
  if (verdict === 'ok') return '✓';
  if (verdict === 'degraded') return '⚠';
  if (verdict === 'rate_limited') return '⏳';
  if (verdict === 'timeout') return '⏱';
  if (verdict === 'not_chat_model') return '⚙';
  if (verdict === 'unknown') return '?';
  if (verdict === 'auth_error') return '⛔';
  // unavailable / upstream_error / bad_request — модель не работает.
  return '💀';
}

/** Человеческий вердикт — тот же, что в журнале шлюза. */
function verdictLabel(verdict) {
  switch (verdict) {
    case 'ok': return 'работает';
    case 'degraded': return 'нестабильна — ретраи помогают';
    case 'unavailable': return 'мертва';
    case 'upstream_error': return 'бэкенд упал';
    case 'timeout': return 'таймаут — очередь';
    case 'auth_error': return 'нет доступа (ключ)';
    case 'rate_limited': return 'лимит — ретраи помогают';
    case 'bad_request': return 'провайдер отклонил запрос';
    case 'not_chat_model': return 'не чат-модель';
    default: return 'статус неизвестен';
  }
}

/** Тултип пометки: вердикт + статус/латентность + деталь ошибки. */
function verdictHint(res) {
  const parts = [verdictLabel(res.verdict)];
  if (res.source === 'catalog') parts.push('из health-каталога провайдера');
  else if (res.source === 'probe') parts.push('живая проба');
  if (res.uptime_24h !== undefined && res.uptime_24h !== null) {
    parts.push(`uptime 24ч ${Math.round(res.uptime_24h * 100)}%`);
  }
  if (res.latency_p50_ms) parts.push(`p50 ${(res.latency_p50_ms / 1000).toFixed(1)} с`);
  if (res.best_provider) parts.push(`лучший бэкенд: ${res.best_provider}`);
  if (res.status) parts.push(`HTTP ${res.status}`);
  if (res.latency_ms) parts.push(`${res.latency_ms} мс`);
  if (res.detail) parts.push(res.detail);
  return parts.join(' · ');
}

/** Модель «жива» для фильтра: работает или лечится ретраями. */
function isAliveVerdict(verdict) {
  return verdict === 'ok' || verdict === 'degraded' || verdict === 'rate_limited';
}

/** Модель «мертва» для фильтра: провайдер не отдаёт её вовсе / бэкенд упал. */
function isDeadVerdict(verdict) {
  return verdict === 'unavailable' || verdict === 'upstream_error' || verdict === 'bad_request';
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
    item.classList.remove('gw-model-ok', 'gw-model-warn', 'gw-model-na', 'gw-model-dead');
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

/** Сводка проверки НАД списком: сколько живых, нестабильных, мёртвых.
 *  Именно она отвечает на вопрос «что вообще брать в комбо».
 *
 *  Место — до сетки чекбоксов, а не после: у foglare 199 моделей, и сводка под
 *  списком оставалась за пределами экрана — после клика «Проверить все»
 *  пользователь не видел результата.
 *
 *  Два числа: по моделям «в чате» (`visible_models` — то, что реально доступно
 *  чату/IDE) и по всему каталогу провайдера. Без первого разделения сводка
 *  «Проверено 199: живы 51» не отвечала на главный вопрос — «а из моих шести
 *  сколько живых». */
function renderCheckSummary(providerId) {
  const card = $(`#models-list .gw-card[data-models-provider="${CSS.escape(providerId)}"]`);
  if (!card) return;
  let box = card.querySelector('[data-model-check-summary]');
  const byModel = modelChecks.get(providerId);
  if (!box) {
    box = document.createElement('div');
    box.className = 'gw-model-check-summary gw-hint';
    box.dataset.modelCheckSummary = '';
    const body = card.querySelector('.gw-model-body');
    if (!body) return;
    const items = body.querySelector('.gw-model-items');
    body.insertBefore(box, items || body.firstChild);
  }
  if (!byModel || !byModel.size) {
    box.hidden = true;
    return;
  }
  const all = [...byModel.values()];
  const alive = all.filter(r => isAliveVerdict(r.verdict)).length;
  const dead = all.filter(r => isDeadVerdict(r.verdict)).length;
  const rest = all.length - alive - dead;
  const p = state.config.providers.find(x => x.id === providerId);
  const chosen = new Set((p && p.visible_models) || []);
  const inChat = all.filter(r => chosen.has(r.model));
  const names = (rows) => rows.map(r => r.model).join(', ') || 'нет';
  let text = '';
  if (inChat.length) {
    const chatAlive = inChat.filter(r => isAliveVerdict(r.verdict));
    const chatShaky = chatAlive.filter(
      r => r.verdict === 'degraded' || r.verdict === 'rate_limited',
    );
    const chatDead = inChat.filter(r => isDeadVerdict(r.verdict));
    text =
      `В чате ${inChat.length}: живы ${chatAlive.length}` +
      (chatShaky.length ? ` (нестабильны ${chatShaky.length})` : '') +
      ` · мертвы ${chatDead.length}`;
    text += chatDead.length ? ` — мёртвые: ${names(chatDead)}` : ` — ${names(chatAlive)}`;
    text += ' · ';
  }
  text += `каталог ${all.length}: живы ${alive}, мертвы ${dead}` +
    (rest ? `, без вердикта ${rest}` : '');
  box.hidden = false;
  box.textContent = text;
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
    `<div class="gw-hint">${verdictIcon(r.verdict)} ` +
    `<b>${esc(r.model)}</b>: ${esc(verdictHint(r))}</div>`
  ).join('');
  renderCheckSummary(providerId);
}

/**
 * «Проверить выбранные модели»: шлёт отмеченные галочками id на шлюз, который
 * берёт вердикт из health-каталога провайдера (если он есть), иначе делает
 * минимальный streaming chat-запрос на каждую модель.
 *
 * Порог подтверждения — больше 10 моделей: проба идёт последовательно, и
 * молчаливый запуск такого прогона выглядел бы зависанием.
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
    `Проверить ${models.length} моделей? Каждая — отдельный chat-запрос до 60 секунд; прогон может занять несколько минут.`
  )) return;
  busy(btn, true);
  try {
    const resp = await api(
      `/api/providers/${encodeURIComponent(providerId)}/models/check`,
      { method: 'POST', body: JSON.stringify({ models }) },
    );
    applyCheckResults(providerId, resp.results || []);
    toastCheckSummary(providerId);
  } catch (e) {
    fail('Не удалось проверить модели', e);
  } finally { busy(btn, false); }
}

/**
 * «Проверить все (каталог)»: один запрос — статусы всех моделей провайдера из
 * его health-каталога. У провайдера без каталога шлюз отвечает 400 с
 * объяснением — показываем его текстом, а не «ошибкой сети».
 */
async function checkAllModels(providerId, btn) {
  busy(btn, true);
  try {
    const resp = await api(
      `/api/providers/${encodeURIComponent(providerId)}/models/check-all`,
      { method: 'POST' },
    );
    applyCheckResults(providerId, resp.results || []);
    toastCheckSummary(providerId);
  } catch (e) {
    fail('Не удалось проверить все модели', e);
  } finally { busy(btn, false); }
}

/** Положить результаты в кэш и обновить пометки/сводку. */
function applyCheckResults(providerId, results) {
  const byModel = modelChecks.get(providerId) || new Map();
  results.forEach(r => byModel.set(r.model, r));
  modelChecks.set(providerId, byModel);
  applyModelMarks(providerId);
  applyModelsFilter();
}

/** Тост по сводке: «сколько живых/мёртвых» — сначала про модели «в чате»
 *  (это то, что реально доступно IDE), затем про весь каталог. */
function toastCheckSummary(providerId) {
  const all = [...((modelChecks.get(providerId) || new Map()).values())];
  const p = state.config.providers.find(x => x.id === providerId);
  const chosen = new Set((p && p.visible_models) || []);
  const inChat = all.filter(r => chosen.has(r.model));
  const chatAlive = inChat.filter(r => isAliveVerdict(r.verdict)).length;
  const chatDead = inChat.filter(r => isDeadVerdict(r.verdict)).length;
  const alive = all.filter(r => isAliveVerdict(r.verdict)).length;
  const dead = all.filter(r => isDeadVerdict(r.verdict)).length;
  const chatPart = inChat.length
    ? `В чате ${inChat.length}: живы ${chatAlive}, мертвы ${chatDead}`
    : `Живы ${alive}, мертвы ${dead}`;
  toast(`${chatPart} · каталог ${all.length}: живы ${alive}, мертвы ${dead}`, chatDead ? 'err' : 'ok');
}

// ───────────────────────── стабильность модели (⚡) ─────────────────────────

/** Серия одинаковых запросов к одной модели (POST /models/stability).
 *
 *  Отвечает на вопрос, который не виден по одной пробе: лечится ли отказ
 *  СЛЕДУЮЩЕЙ попыткой — то есть стоит ли добавлять этот код ошибки в ретраи
 *  шлюза. Секрет ключа не покидает шлюз: в отчёте только id/имя ключа. */
async function checkStability(providerId, model, btn) {
  const card = $(`#models-list .gw-card[data-models-provider="${CSS.escape(providerId)}"]`);
  if (!card) return;
  const panel = card.querySelector('[data-model-stability-report]');
  if (!panel) return;
  const seq = (stabilitySeq.get(providerId) || 0) + 1;
  stabilitySeq.set(providerId, seq);
  const current = () => stabilitySeq.get(providerId) === seq;
  // Панель — наверху карточки, а не под строкой: у foglare 199 моделей, и
  // отчёт под кликом остался бы за пределами экрана (та же причина, что у
  // сводки «Проверить все»).
  panel.hidden = false;
  panel.innerHTML =
    `<div class="gw-hint">⚡ Проверяем стабильность <b>${esc(model)}</b> — ` +
    `до ${STABILITY_UI_PARAMS.requests} запросов подряд, не дольше 120 секунд…</div>`;
  busy(btn, true);
  try {
    const report = await api(
      `/api/providers/${encodeURIComponent(providerId)}/models/stability`,
      { method: 'POST', body: JSON.stringify({ model, ...STABILITY_UI_PARAMS }) },
    );
    if (current()) renderStabilityReport(panel, report);
  } catch (e) {
    if (current()) {
      panel.innerHTML =
        `<div class="gw-stability-verdict gw-stability-verdict--err">` +
        `${esc(e.message || 'Не удалось проверить стабильность')}</div>` +
        `<button type="button" class="gw-ghost" data-stability-close>Закрыть</button>`;
    }
    fail('Не удалось проверить стабильность', e);
  } finally { busy(btn, false); }
}

/** Тон вердикта → цвет полосы (успех/предупреждение/опасность/нет данных). */
function stabilityTone(code) {
  if (code === 'stable') return 'ok';
  if (code === 'dead' || code === 'no_cure') return 'err';
  if (code === 'transient' || code === 'partial') return 'warn';
  return 'muted';
}

/** Итог одной попытки теми же словами, что печатает консольный инструмент. */
function stabilityAttemptVerdict(a) {
  if (a.ok) return 'ok';
  if (a.kind === 'empty') return 'пусто';
  if (a.kind === 'transport') return 'сеть';
  if (a.kind === 'timeout') return 'таймаут';
  return 'ошибка';
}

/** «Лечится ли отказ следующей попыткой» — главный вывод серии. */
function stabilityRetryText(err) {
  if (!err.failures_with_next) return 'следующей попытки не было — данных мало';
  if (err.cured_by_next === err.failures_with_next) {
    return `✅ лечится повтором ${err.cured_by_next}/${err.failures_with_next}`;
  }
  if (err.cured_by_next > 0) {
    return `⚠ лечится частично ${err.cured_by_next}/${err.failures_with_next}`;
  }
  return `✗ повтором не лечится 0/${err.failures_with_next}`;
}

/** Отчёт серии: таблица попыток, разбор ошибок, оценка и вердикт. */
function renderStabilityReport(panel, r) {
  const rows = (r.attempts || []).map((a) => {
    const detail = a.detail || '';
    return (
      `<tr class="${a.ok ? 'gw-stability-ok' : 'gw-stability-bad'}">` +
      `<td>${a.index}</td>` +
      `<td>${(a.at_ms / 1000).toFixed(1)} с</td>` +
      `<td>${a.status == null ? '—' : a.status}</td>` +
      `<td>${esc(a.code || '—')}</td>` +
      `<td>${a.latency_ms}</td>` +
      `<td>${esc(stabilityAttemptVerdict(a))}</td>` +
      `<td class="gw-stability-detail" title="${esc(detail)}">${esc(detail)}</td>` +
      `</tr>`
    );
  }).join('');
  const errors = (r.errors || []).map((err) =>
    `<div class="gw-stability-error">` +
    `<b>${esc(err.signature)}</b> ×${err.count} — ${esc(err.advice)}` +
    `<span class="gw-hint">${stabilityRetryText(err)}</span>` +
    `</div>`
  ).join('');
  const estimate = r.estimate
    ? `<div class="gw-hint">Оценка (если отказы независимы): одна попытка ≈ ` +
      `${r.estimate.one_pct.toFixed(0)}%, после 1 повтора ≈ ${r.estimate.after_one_pct.toFixed(0)}%, ` +
      `после 2 ≈ ${r.estimate.after_two_pct.toFixed(0)}%</div>`
    : '';
  const truncated = r.truncated ? ' · <b>серия прервана общим бюджетом</b>' : '';
  panel.innerHTML =
    `<div class="gw-stability-head">` +
    `<b>⚡ Стабильность: ${esc(r.model)}</b>` +
    `<span class="gw-hint">${esc(r.provider)} (${esc(r.protocol)}) · ${esc(r.key_label)} · маршрут: ${esc(r.route)}</span>` +
    `<span class="gw-spacer"></span>` +
    `<button type="button" class="gw-ghost" data-stability-close>Закрыть</button>` +
    `</div>` +
    `<div class="gw-hint">Успешно ${r.ok_count}/${r.total} (${r.success_pct.toFixed(0)}%) · ` +
    `${(r.duration_ms / 1000).toFixed(1)} с · пауза ${r.pause_ms} мс · таймаут ${r.timeout_secs} с${truncated}</div>` +
    `<table class="gw-stability-table">` +
    `<thead><tr><th>#</th><th>Время</th><th>HTTP</th><th>Код</th><th>мс</th><th>Итог</th><th>Деталь</th></tr></thead>` +
    `<tbody>${rows}</tbody></table>` +
    (errors
      ? `<div class="gw-stability-errors">${errors}</div>${estimate}`
      : '<div class="gw-hint">Ошибок нет.</div>') +
    `<div class="gw-stability-verdict gw-stability-verdict--${stabilityTone(r.verdict_code)}">` +
    `Вывод: ${esc(r.verdict)}</div>`;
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
 *  списка. Делегирование — потому что renderModelsList перерисовывает innerHTML:
 *  прямые слушатели на чекбоксах погибли бы при первом же рендере. */
export function bindModelExtras() {
  $('#models-search').addEventListener('input', applyModelsFilter);
  const health = $('#models-health-filter');
  if (health) health.addEventListener('change', applyModelsFilter);
  const close = $('#btn-models-close');
  if (close) close.addEventListener('click', closeModelsModal);
  const refresh = $('#btn-models-refresh');
  if (refresh) refresh.addEventListener('click', () => void refreshModels(refresh));
  const modal = $('#models-modal');
  if (modal) {
    modal.addEventListener('click', (e) => { if (e.target.id === 'models-modal') closeModelsModal(); });
  }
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
    // Стабильность — первой: кнопка ⚡ живёт внутри <label>, и её клик не
    // должен активировать чекбокс видимости.
    const stab = e.target.closest('[data-stability-model]');
    if (stab) {
      e.preventDefault();
      void checkStability(stab.dataset.stabilityProvider, stab.dataset.stabilityModel, stab);
      return;
    }
    const stabClose = e.target.closest('[data-stability-close]');
    if (stabClose) {
      const panel = stabClose.closest('[data-model-stability-report]');
      if (panel) {
        panel.hidden = true;
        panel.innerHTML = '';
      }
      return;
    }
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
    const checkAll = e.target.closest('[data-models-checkall]');
    if (checkAll) void checkAllModels(checkAll.dataset.modelsCheckall, checkAll);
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
