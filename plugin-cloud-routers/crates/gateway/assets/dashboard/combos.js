// Домен комбо-связок дашборда: список, редактор, сохранение/удаление.
//
// Разделение файлов — «по домену» (как providers.js): связки — свой домен со
// своей модалкой. Единственный источник правды — REST API шлюза
// (/api/combos/config*); страница ничего не запоминает между перезагрузками.
// После сохранения хост уведомляется postMessage (notifyHost) — выпадающий
// список моделей чата перечитает комбо без переоткрытия настроек.
//
// Участник, чья модель исчезла у провайдера (или чей провайдер удалён), — не
// ошибка, а состояние: карточка и редактор его ПОМЕЧАЮТ, шлюз его пропускает,
// а вернувшаяся модель оживает сама после «Обновить модели». Статус каждый раз
// вычисляется из списков моделей провайдеров (memberStatus) — в конфиге и на
// странице ничего не хранится.

import {
  $, $$, state, api, toast, fail, busy, esc, plural, notifyHost, confirmAction,
  bindListDrag,
} from './utils.js';
// Циклический импорт безопасен: refreshAll — function-декларация в app.js,
// к моменту любого вызова модуль с ней уже вычислен.
import { refreshAll } from './app.js';

// ───────────────────────────── список связок ─────────────────────────────

/** Перечитать связки и отрисовать вкладку. Вызывается из refreshAll. */
export async function renderCombos() {
  const list = $('#combos-list');
  let combos;
  try {
    combos = (await api('/api/combos/config')).combos || [];
  } catch (e) {
    fail('Не удалось загрузить связки', e);
    return;
  }
  // Успешность участников берётся из истории метрик шлюза (7 суток, на диске;
  // см. src/metrics.rs): если вкладку открыли первым делом, снимка ещё нет —
  // читаем его один раз (ошибка не критична: карточки покажут «нет данных»,
  // а поллинг метрик догонит).
  if (!state.metrics) {
    try { state.metrics = await api('/api/metrics'); } catch { /* без цифр */ }
  }
  state.userCombos = combos;
  const hint = $('#combos-hint');
  if (hint) {
    hint.textContent = combos.length
      ? `${combos.length} ${plural(combos.length, 'связка', 'связки', 'связок')}` +
        ' · успешность участников: последние 7 суток (история на диске,' +
        ' переживает перезапуск) · метка ⛔ — участник в карантине' +
        ' · «сейчас работает» и «последней сработала» — с запуска шлюза'
      : 'связок нет';
  }
  if (!combos.length) {
    list.innerHTML = '<div class="gw-empty">Связок пока нет.<br>' +
      'Нажмите «Добавить связку», выберите модели провайдеров и их ключи — ' +
      'в чате связка появится как отдельная модель.</div>';
    return;
  }
  list.innerHTML = combos.map(comboCard).join('');
  $$('#combos-list [data-combo-edit]').forEach(btn =>
    btn.addEventListener('click', () => openComboModal(btn.dataset.comboEdit)));
  $$('#combos-list [data-combo-del]').forEach(btn =>
    btn.addEventListener('click', () => deleteCombo(btn.dataset.comboDel, btn)));
  applyComboStats();
}

/** Метрика участника из снимка `/api/metrics`: провайдер + модель.
 *
 *  Метрики пишутся по РАЗРЕШЁННОЙ модели апстрима, поэтому участник
 *  `zro/zro/deepseek-v4.1-flash` (с префиксом провайдера) ищется и по голому
 *  id после первого слэша. Нет записи — нет данных (а не «0% успешных»). */
function metricFor(providerId, modelId) {
  const providers = (state.metrics && state.metrics.providers) || {};
  const pm = providers[providerId];
  if (!pm || !Array.isArray(pm.models)) return null;
  const direct = pm.models.find(x => x.model === modelId);
  if (direct) return direct;
  const prefix = `${providerId}/`;
  const bare = modelId.startsWith(prefix) ? modelId.slice(prefix.length) : null;
  return bare ? (pm.models.find(x => x.model === bare) || null) : null;
}

/** Активный карантин участника из `/api/metrics`.`members` (или null).
 *
 *  Ключ карантина — ровно пара «провайдер + модель» участника, как в шлюзе
 *  (`MemberHealth`), поэтому подстановок/префиксов тут не нужно. */
function quarantineFor(providerId, modelId) {
  const list = (state.metrics && state.metrics.members) || [];
  return list.find(x => x.provider_id === providerId && x.model_id === modelId) || null;
}

/** «45 с» / «4 мин» / «1 ч 5 мин» — остаток карантина для метки. */
function fmtLeft(sec) {
  if (sec < 60) return `${sec} с`;
  const m = Math.round(sec / 60);
  if (m < 60) return `${m} мин`;
  return `${Math.floor(m / 60)} ч ${m % 60} мин`;
}

/** «3 мин назад» — подпись давности по миллисекундам эпохи/возрасту. */
function fmtAgo(ms) {
  if (ms == null) return null;
  const sec = Math.max(0, Math.round(ms / 1000));
  if (sec < 45) return 'только что';
  return `${fmtLeft(sec)} назад`;
}

/** Живая работа комбо из `/api/metrics`.`combos` (или ноль): кто сейчас
 *  обрабатывает запрос и кто последним отдал ответ. Память процесса шлюза
 *  (перезапуск её стирает — это честно подписано в подсказке вкладки). */
function activityFor(comboName) {
  const list = (state.metrics && state.metrics.combos) || [];
  return list.find(x => x.combo === comboName) || null;
}

/** Деградированный маршрут провайдера из `/api/metrics`.`routes` (или null).
 *
 *  Бэкенд — SSOT: ключ маршрута (`proxy:<spec>` / `relay:<id>` / `direct`)
 *  резолвит шлюз (`route_key_for_provider`), дашборд только ищет провайдера
 *  в списке затронутых. Здоровые маршруты в ответ не попадают. */
function routeFor(providerId) {
  const list = (state.metrics && state.metrics.routes) || [];
  return list.find(r => Array.isArray(r.providers) && r.providers.includes(providerId)) || null;
}

/** Уникальные деградированные маршруты связки (по ключу маршрута). */
function comboRoutes(combo) {
  const seen = new Set();
  const out = [];
  for (const m of combo.members || []) {
    const r = routeFor(m.provider_id);
    if (r && !seen.has(r.key)) {
      seen.add(r.key);
      out.push(r);
    }
  }
  return out;
}

/** Совпадение участника: провайдер + модель. Активность пишется по
 *  разрешённой паре шлюза — ровно как карантин, без префиксов. */
function sameMember(x, providerId, modelId) {
  return x && x.provider_id === providerId && x.model_id === modelId;
}

/** Обновить цифры успешности и метки карантина в карточках связок без
 *  перерисовки списка. Вызывается поллингом метрик, пока вкладка «Комбо»
 *  видима, и после рендера.
 *
 *  Процент успешности показывается ВСЕГДА (требование владельца 07.12.26):
 *  карантин — дополнительная метка ⛔ рядом, а не замена цифры. Причина —
 *  история метрик тоже живёт на диске, поэтому процент за 7 суток не пропадает
 *  ни при перезапуске, ни во время карантина. */
export function applyComboStats() {
  $$('#combos-list [data-combo-stat]').forEach((el) => {
    el.classList.remove('gw-ok', 'gw-warn', 'gw-err', 'gw-muted');
    const m = metricFor(el.dataset.provider, el.dataset.model);
    if (!m || !m.attempts) {
      el.textContent = 'нет данных';
      el.classList.add('gw-muted');
      el.title = 'За последние 7 суток запросов к этой модели не было ' +
        '(история на диске, переживает перезапуск шлюза)';
    } else {
      // Процент — только из `fail_rate` (SSOT, metrics.rs): дашборд не считает
      // свою формулу, иначе цифра и подсказка разъедутся. В `fail_rate` входят
      // 5xx и 404 «модели нет» (ошибки конфигурации — тоже стабильность).
      const okPct = Math.round((1 - (m.fail_rate ?? 0)) * 100);
      const fails = (m.fails || 0) + (m.model_unavailable || 0);
      // Число запросов на позицию — общее (`attempts`), а не только успешные:
      // владелец хочет видеть объём статистики, на котором посчитан процент.
      // Формы после «из» — родительный падеж: «из 1 запроса», «из 110 запросов».
      el.textContent = `${okPct}% успешных из ${m.attempts} ` +
        plural(m.attempts, 'запроса', 'запросов', 'запросов');
      el.classList.add(okPct >= 90 ? 'gw-ok' : okPct >= 60 ? 'gw-warn' : 'gw-err');
      const parts = [
        `запросов ${m.attempts}`,
        `отказов ${fails}`,
        'окно — последние 7 суток (история на диске, переживает перезапуск)',
      ];
      if (m.key_fails) parts.push(`отказов ключей ${m.key_fails}`);
      if (m.model_unavailable) {
        parts.push(`из них модель недоступна (404) ${m.model_unavailable}`);
      }
      if (m.cancelled) parts.push(`отменено ${m.cancelled}`);
      if (m.last_success_age_ms != null) {
        parts.push(`последний успешный ответ ${fmtAgo(m.last_success_age_ms)}`);
      }
      if (m.last_age_ms != null) {
        parts.push(`последняя попытка ${fmtAgo(m.last_age_ms)}`);
      }
      el.title = parts.join(' · ');
    }
    // Метка карантина — соседний элемент в той же строке: она не трогает
    // саму цифру и исчезает сама, когда шлюз перестаёт отдавать карантин.
    const row = el.parentElement;
    const quar = row && row.querySelector('[data-combo-quar]');
    if (!quar) return;
    const q = quarantineFor(el.dataset.provider, el.dataset.model);
    if (!q) {
      quar.hidden = true;
      quar.textContent = '';
      quar.removeAttribute('title');
    } else {
      quar.hidden = false;
      quar.textContent = `⛔ ${fmtLeft(q.remaining_sec)}`;
      const qparts = [`Участник в карантине: ${q.reason}`];
      if (q.streak) qparts.push(`отказов подряд ${q.streak}`);
      qparts.push(`осталось ${fmtLeft(q.remaining_sec)}`);
      if (q.skips) qparts.push(`пропущено запросов ${q.skips}`);
      qparts.push('к апстриму не обращаемся, пока есть участник ниже');
      quar.title = qparts.join(' · ');
    }
    // Живые метки «сейчас работает» / «последней сработала»: отдельная
    // секция снимка по комбо (карточка знает своё имя из шапки). Если в
    // работе — пульс перекрывает «последней» (правда сейчас важнее).
    const card = el.closest('.gw-card');
    const act = card ? activityFor(
      card.querySelector('.gw-name')?.textContent) : null;
    const nowEl = row.querySelector('[data-combo-now]');
    const lastEl = row.querySelector('[data-combo-last]');
    const isNow = !!(act && (act.now || []).some(x =>
      sameMember(x, el.dataset.provider, el.dataset.model)));
    const isLast = !!(act && !isNow && sameMember(
      act.last_served, el.dataset.provider, el.dataset.model));
    if (nowEl) {
      nowEl.hidden = !isNow;
      nowEl.textContent = isNow ? 'сейчас работает' : '';
      nowEl.title = isNow
        ? 'Позиция сейчас обрабатывает запрос связки (с запуска шлюза)' : '';
    }
    if (lastEl) {
      lastEl.hidden = !isLast;
      if (isLast) {
        const ago = fmtAgo(Date.now() - (act.last_served.at_ms || 0));
        lastEl.textContent = ago || 'последней сработала';
        lastEl.title = 'Последний ответ клиенту в этой связке отдал этот участник' +
          (ago ? ` (${ago})` : '');
      } else {
        lastEl.textContent = '';
        lastEl.title = '';
      }
    }
  });
  // Бейдж релея в шапке связки: отдельный проход, потому что он не привязан
  // к строке участника (связка может быть пустой, а маршрут — общий для
  // нескольких провайдеров). Источник — `routes[]` из `/api/metrics`:
  // здоровые маршруты бэкенд не отдаёт, поэтому «нет записи» = «всё ок».
  $$('#combos-list [data-combo-route]').forEach((el) => {
    const combo = (state.userCombos || []).find(c => c.name === el.dataset.comboRoute);
    const bad = combo ? comboRoutes(combo) : [];
    if (!bad.length) {
      el.hidden = true;
      el.textContent = '';
      el.removeAttribute('title');
      return;
    }
    const r = bad[0];
    el.hidden = false;
    el.textContent = `⚠ релей недоступен · ${fmtLeft(r.remaining_sec)}`;
    const parts = [
      `Маршрут ${r.key} деградирован: ${r.reason}`,
      `осталось ${fmtLeft(r.remaining_sec)}`,
      `затронуты провайдеры: ${(r.providers || []).join(', ')}`,
      'участники на этом маршруте пропускаются без обращения к апстриму',
    ];
    if (bad.length > 1) parts.push(`деградировано маршрутов: ${bad.length}`);
    el.title = parts.join(' · ');
  });
}

// ────────────── исчезнувшая цель участника (повисшая ссылка) ──────────────

/** Статус участника связки — ВЫЧИСЛЯЕТСЯ из списков моделей провайдеров
 *  (`state.config`), ничего не хранится. Зеркало предиката шлюза
 *  `ComboMember::model_discovered` (core/src/dangling.rs): список моделей
 *  провайдера — единственный источник правды.
 *
 *  `kind`: `alive` — модель есть в списке своего провайдера; `model` —
 *  провайдер на месте, модели в его списке больше нет; `provider` — провайдера
 *  нет в конфиге. Повисший участник — не ошибка: шлюз его пропускает, а
 *  вернувшаяся модель оживает сама после следующего «Обновить модели».
 *
 *  `keyMissing` (независимая причина повисания): участник ссылается на ключи
 *  (`key_ids` непустой), но НИ ОДНОГО из них у провайдера больше нет —
 *  зеркало dangling `KeyMissing`. В шапке («исчезли все») такой участник
 *  считается исчезнувшим вместе с модельными/провайдерными, иначе связка
 *  без единого живого ключа выглядела бы здоровой. */
function memberStatus(m) {
  const provider = state.config.providers.find(x => x.id === m.provider_id) || null;
  if (!provider) return { kind: 'provider', provider, gone: true, keyMissing: false };
  const discovered = provider.models.includes(m.model_id);
  const keyMissing = Array.isArray(m.key_ids) && m.key_ids.length
    ? !m.key_ids.some(id => provider.keys.some(k => k.id === id))
    : false;
  return {
    kind: discovered ? 'alive' : 'model', provider,
    gone: !discovered || keyMissing, keyMissing,
  };
}

/** Объяснение повисшего участника (null — участник жив): подсказка бейджа
 *  в карточке и строка в редакторе — один текст. */
function goneNote(m, st) {
  if (!st.gone) return null;
  if (st.keyMissing) {
    return `У провайдера «${st.provider.name}» нет ни одного из ключей участника ` +
      `(${(m.key_ids || []).join(', ')}) — ключи удалены. Участник не примет запрос, ` +
      'пока ему не вернут ключ или не выберут другие ключи.';
  }
  if (st.kind === 'model') {
    return `Модели «${m.model_id}» нет в списке моделей провайдера «${st.provider.name}» — ` +
      'участник пропускается, пока она не вернётся. Остальная связка работает.';
  }
  return `Провайдера «${m.provider_id}» нет в шлюзе — участник пропускается. ` +
    'Верните провайдер с тем же id и моделью или уберите участника.';
}

/** «провайдер / модель» в строке участника; исчезнувшая цель зачёркнута:
 *  только модель, если пропала она, — вся пара, если удалён провайдер. */
function memberTargetHtml(m, st) {
  const pName = st.provider ? st.provider.name : m.provider_id;
  if (st.kind === 'provider') {
    return `<span class="gw-combo-gone">${esc(pName)} / ${esc(m.model_id)}</span>`;
  }
  const model = st.kind === 'model'
    ? `<span class="gw-combo-gone">${esc(m.model_id)}</span>`
    : esc(m.model_id);
  return `${esc(pName)} / ${model}`;
}

/** Бейдж повисшего участника в карточке («исчезла у провайдера» /
 *  «провайдер удалён»); для живого — пустая строка. Тон — общий для
 *  предупреждений дашборда `gw-badge gw-warn`: участник не сломан, а ждёт
 *  свою цель. */
function goneBadgeHtml(m, st) {
  if (!st.gone) return '';
  const label = st.kind === 'model' ? 'исчезла у провайдера'
    : st.kind === 'provider' ? 'провайдер удалён'
    : 'ключи удалены';
  return `<span class="gw-badge gw-warn" title="${esc(goneNote(m, st))}">${label}</span>`;
}

/** Бейдж модальности модели участника: «vision» / «только текст» по данным
 *  `GET /models` (`model_supports_images` у провайдера, обновляется кнопкой
 *  «Обновить модели» на вкладке «Модели»). Нет данных — бейджа нет: каталог
 *  молчит о многих провайдерах, неизвестность не равна «только текст». */
function visionBadgeHtml(m, st) {
  const map = st.provider && st.provider.model_supports_images;
  const known = map ? Object.prototype.hasOwnProperty.call(map, m.model_id) : false;
  if (!known) return '';
  return map[m.model_id]
    ? '<span class="gw-badge gw-ok" title="Модель понимает картинки — по данным GET /models провайдера (обновляется кнопкой «Обновить модели»)">vision</span>'
    : '<span class="gw-badge gw-warn" title="Модель не принимает картинки — по данным GET /models провайдера (обновляется кнопкой «Обновить модели»). Запрос с картинкой уйдёт следующему участнику; шлюз картинки не вырезает">только текст</span>';
}

/** Карточка связки: имя + цепочка участников с пометкой ключей и
 *  повисших целей; в шапке — сколько участников исчезло. */
function comboCard(c) {
  const chain = c.members.map((m, i) => {
    const st = memberStatus(m);
    const p = st.provider;
    // Пометка ключей: «все активные» либо перечисление имён/масок по id.
    const keysNote = !m.key_ids
      ? 'все активные'
      : (m.key_ids.length
          ? m.key_ids.map((id) => {
              const k = p && p.keys.find(x => x.id === id);
              return k ? (k.name || k.masked) : `${id} (удалён)`;
            }).join(', ')
          : '— пусто (участник не примет запрос)');
    const step = `${i + 1}. `;
    const arrow = i === 0 ? '' : '<span class="gw-combo-arrow">→ </span>';
    return `<div class="gw-combo-step">${arrow}<span class="gw-combo-num">${step}</span>` +
      `<span class="gw-mono">${memberTargetHtml(m, st)}</span>` +
      visionBadgeHtml(m, st) +
      goneBadgeHtml(m, st) +
      `<span class="gw-hint"> · ключи: ${esc(keysNote)}</span>` +
      `<span class="gw-combo-stat gw-muted" data-combo-stat` +
      ` data-provider="${esc(m.provider_id)}" data-model="${esc(m.model_id)}">—</span>` +
      // Метка карантина — ДОПОЛНИТЕЛЬНО к проценту (требование владельца):
      // видна только пока шлюз отдаёт участника в `/api/metrics`.`members`.
      // Класс тона ставит applyComboStats, в шаблоне только базовый вид.
      `<span class="gw-combo-quar" data-combo-quar hidden></span>` +
      // Живые метки: «сейчас работает» (гард в теле ответа) и
      // «последней сработала» (вспоминает), ставит applyComboStats.
      `<span class="gw-combo-now" data-combo-now hidden></span>` +
      `<span class="gw-combo-last" data-combo-last hidden></span></div>`;
  }).join('');
  // Шапка: сколько участников повисло — тоном предупреждения; исчезли все —
  // тоном ошибки, такая связка ни на что не ответит.
  const gone = c.members.filter(m => memberStatus(m).gone).length;
  const goneTone = !gone ? '' : gone === c.members.length ? ' gw-err' : ' gw-warn';
  const goneBadge = gone
    ? `<span class="gw-badge${goneTone}" title="У участников исчезла цель: модель пропала из ` +
      'списка своего провайдера или провайдер удалён. Шлюз пропускает их, пока цель не вернётся">' +
      `${gone} ${plural(gone, 'участник исчез', 'участника исчезли', 'участников исчезли')}</span>`
    : '';
  return (
    `<div class="gw-card">` +
    `<div class="gw-card-head">` +
    `<span class="gw-name">${esc(c.name)}</span>` +
    `<span class="gw-id">в чате: ${esc(c.name)}</span>` +
    `<span class="gw-badge">${c.members.length} ${plural(c.members.length, 'участник', 'участника', 'участников')}</span>` +
    goneBadge +
    // Бейдж релея/прокси: живёт в шапке, наполняет applyComboStats из
    // `/api/metrics`.`routes` (RouteHealth). Пока маршрут здоров — скрыт.
    `<span class="gw-badge gw-err" data-combo-route="${esc(c.name)}" hidden></span>` +
    `<span class="gw-spacer"></span>` +
    `<button class="gw-ghost" data-combo-edit="${esc(c.name)}">Изменить</button>` +
    `<button class="gw-danger" data-combo-del="${esc(c.name)}">Удалить</button>` +
    `</div>` +
    `<div class="gw-combo-chain">${chain}</div>` +
    `</div>`
  );
}

// ───────────────────────────── редактор связки ─────────────────────────────
//
// Двухколоночное окно: слева — фиксированный пикер (провайдер → модели
// пачкой, поиск вшит в список, ключи свёрнуты), справа — компактная цепочка
// (порядок = приоритет, drag/стрелки, popover замены модели). Формат
// сохранения прежний: [{provider_id, model_id, key_ids}]; `key_ids: null` —
// все активные ключи, непустой массив — выбранные в порядке отметок.

/** Черновик участников: [{provider_id, model_id, key_ids, keysOpen}].
 *  `keysOpen` — только состояние UI, в конфиг не сохраняется. */
let draftMembers = [];
/** Имя редактируемой связки (null — создание новой). */
let editingName = null;
/** Снимок черновика на момент открытия — для подтверждения закрытия. */
let initialSnapshot = '';

/** Состояние левого пикера (в конфиг не попадает). */
const picker = {
  providerId: '',
  search: '',
  visionOnly: false,
  selected: new Set(), // id моделей в порядке отметок
  keyIds: [],          // выбранные ключи в порядке кликов
  keysOpen: false,
};

/** Открытый popover замены модели: { idx, search } | null. */
let popoverState = null;

function findProvider(id) {
  return state.config.providers.find(p => p.id === id) || null;
}

function pickerProvider() {
  return findProvider(picker.providerId);
}

function openComboModal(name = null) {
  editingName = name;
  const combo = name ? state.userCombos.find(c => c.name === name) : null;
  $('#combo-modal-title').textContent = combo ? `Изменить связку «${name}»` : 'Новая связка';
  const nameInput = $('#combo-name');
  nameInput.value = combo ? combo.name : '';
  // Имя можно менять и при редактировании: бэкенд переименует связку одним
  // PUT (поле `rename_from`), а не создаст дубликат.
  nameInput.disabled = false;
  $('#combo-name-hint').hidden = !combo;

  // Из карточек приходят полные id участников (provider/model) — разбираем
  // обратно в черновик. Пустой строки-заглушки при создании больше нет:
  // участники добавляются только из пикера.
  draftMembers = combo
    ? combo.members.map(m => ({
        provider_id: m.provider_id,
        model_id: m.model_id,
        key_ids: m.key_ids ? [...m.key_ids] : null,
        keysOpen: false,
      }))
    : [];

  // Пикер открывается на провайдере первого участника (при редактировании)
  // или на первом провайдере с моделями — меньше лишних кликов.
  const first = draftMembers[0];
  const firstProv = first ? findProvider(first.provider_id) : null;
  picker.providerId = (firstProv && firstProv.id) ||
    (state.config.providers.find(p => p.models.length) || state.config.providers[0] || {}).id || '';
  picker.search = '';
  picker.visionOnly = false;
  picker.selected = new Set();
  picker.keyIds = [];
  picker.keysOpen = false;
  $('#combo-picker-search').value = '';
  closeModelPopover();

  $('#combo-modal').hidden = false;
  renderModal();
  initialSnapshot = snapshot();
}

function hideComboModal() {
  $('#combo-modal').hidden = true;
  closeModelPopover();
  draftMembers = [];
  editingName = null;
  initialSnapshot = '';
}

function isDirty() {
  return snapshot() !== initialSnapshot;
}

/** Закрытие с подтверждением, если черновик разошёлся со снимком. */
async function requestCloseComboModal() {
  if (isDirty()) {
    const ok = await confirmAction({
      title: 'Закрыть без сохранения?',
      body: 'Изменения в связке не сохранены. Окно закроется, правки пропадут.',
      confirmText: 'Закрыть',
    });
    if (!ok) return;
  }
  hideComboModal();
}

function membersSnapshot() {
  return draftMembers.map(m => ({
    provider_id: m.provider_id,
    model_id: m.model_id,
    key_ids: m.key_ids ? [...m.key_ids] : null,
  }));
}

function snapshot() {
  return JSON.stringify({ name: $('#combo-name').value, members: membersSnapshot() });
}

/** Токены поиска модели: AND, как в фильтре вкладки «Модели». */
function modelFilterTokens(filter) {
  return String(filter || '').toLowerCase().split(/\s+/).filter(Boolean);
}

function renderModal() {
  renderChain();
  renderPicker();
}

// ── левый пикер: провайдер → модели пачкой ───────────────────────────────

/** Модели провайдера после поиска и фильтра «только vision». */
function pickerModels(prov) {
  const tokens = modelFilterTokens(picker.search);
  const visionMap = prov.model_supports_images || {};
  return prov.models.filter(mid => {
    if (picker.visionOnly && visionMap[mid] !== true) return false;
    if (!tokens.length) return true;
    const low = String(mid).toLowerCase();
    return tokens.every(t => low.includes(t));
  });
}

function renderPicker() {
  const sel = $('#combo-picker-provider');
  sel.innerHTML = '<option value="">— выберите —</option>' +
    state.config.providers.map(p =>
      `<option value="${esc(p.id)}"${p.id === picker.providerId ? ' selected' : ''}>` +
      `${esc(p.name)} (${esc(p.id)})</option>`).join('');
  sel.value = picker.providerId || '';

  const prov = pickerProvider();
  const visionMap = prov && prov.model_supports_images ? prov.model_supports_images : null;
  const hasVision = !!visionMap &&
    Object.keys(visionMap).some(id => visionMap[id] === true);
  $('#combo-picker-vision-wrap').hidden = !hasVision;
  if (!hasVision) picker.visionOnly = false;

  renderPickerList();
  renderPickerKeys();
}

/** Перерисовать только список моделей: поиск сохраняет фокус в поле. */
function renderPickerList() {
  const box = $('#combo-picker-list');
  const prov = pickerProvider();
  if (!prov) {
    box.innerHTML = '<div class="gw-combo-picker-empty">Выберите провайдера</div>';
    renderPickerControls();
    return;
  }
  const visionMap = prov.model_supports_images || {};
  const models = pickerModels(prov);
  box.innerHTML = models.length
    ? models.map(mid => {
        const checked = picker.selected.has(mid);
        const count = draftMembers.filter(m =>
          m.provider_id === prov.id && m.model_id === mid).length;
        const vision = visionMap[mid] === true
          ? '<span class="gw-combo-vision-mark" title="Модель понимает картинки — по данным GET /models">vis</span>'
          : '';
        const inDraft = count
          ? `<span class="gw-combo-in-draft">в связке ×${count}</span>`
          : '';
        return '<label class="gw-combo-picker-item">' +
          `<input type="checkbox" class="gw-combo-picker-model" value="${esc(mid)}"` +
          `${checked ? ' checked' : ''}>` +
          `<span class="gw-combo-picker-item-name" title="${esc(mid)}">${esc(mid)}</span>` +
          vision + inDraft +
          '</label>';
      }).join('')
    : '<div class="gw-combo-picker-empty">Ничего не найдено</div>';
  renderPickerControls();
}

function renderPickerControls() {
  const prov = pickerProvider();
  const n = picker.selected.size;
  $('#combo-picker-count').textContent = `Выбрано: ${n}`;
  const add = $('#btn-combo-picker-add');
  add.disabled = !n;
  add.textContent = n ? `Добавить в связку (${n})` : 'Добавить в связку';
  $('#btn-combo-picker-search-clear').hidden = !picker.search;
  $('#btn-combo-picker-clear').disabled = !n;
  $('#combo-picker-vision').checked = picker.visionOnly;

  const total = prov ? prov.keys.length : 0;
  const keysBtn = $('#btn-combo-picker-keys');
  keysBtn.disabled = !prov || !total;
  keysBtn.textContent = !prov || !total
    ? 'ключи: нет'
    : picker.keyIds.length
      ? `ключи: ${picker.keyIds.length} из ${total}`
      : `ключи: все (${total})`;
  $('#combo-picker-keys').hidden = !picker.keysOpen || !prov || !total;
}

/** Чек-лист ключей пикера: отмеченные — первыми, в порядке кликов. */
function renderPickerKeys() {
  const box = $('#combo-picker-keys');
  const prov = pickerProvider();
  if (!picker.keysOpen || !prov || !prov.keys.length) {
    box.innerHTML = '';
    box.hidden = true;
    return;
  }
  const byId = new Map(prov.keys.map(k => [k.id, k]));
  const ordered = picker.keyIds.map(id => byId.get(id)).filter(Boolean);
  const rest = prov.keys.filter(k => !picker.keyIds.includes(k.id));
  box.innerHTML = [...ordered, ...rest].map(k => {
    const pos = picker.keyIds.indexOf(k.id);
    const label = k.name ? `${esc(k.name)} — ${esc(k.masked)}` : esc(k.masked);
    const off = k.is_active ? '' : ' gw-hint';
    const num = pos >= 0 ? `<span class="gw-combo-key-order">${pos + 1}.</span> ` : '';
    return `<label class="gw-inline${off}">` +
      `<input type="checkbox" class="gw-combo-picker-key" value="${esc(k.id)}"` +
      `${pos >= 0 ? ' checked' : ''}${k.is_active ? '' : ' disabled'}> ` +
      `${num}${label}${k.is_active ? '' : ' (выключен)'}</label>`;
  }).join('');
  box.hidden = false;
}

/** «+ новые»: отметить все отфильтрованные модели, которых ещё нет в связке. */
function selectPickerNew() {
  const prov = pickerProvider();
  if (!prov) return;
  for (const mid of pickerModels(prov)) {
    const exists = draftMembers.some(m =>
      m.provider_id === prov.id && m.model_id === mid);
    if (!exists) picker.selected.add(mid);
  }
  renderPickerList();
}

/** Пакетное добавление отмеченных моделей — в порядке отметок. */
function addPickerSelection() {
  const prov = pickerProvider();
  if (!prov || !picker.selected.size) return;
  const keyIds = picker.keyIds.length ? [...picker.keyIds] : null;
  let added = 0;
  for (const mid of picker.selected) {
    // Точный дубль (пара + тот же набор ключей в том же порядке) не плодим;
    // та же модель с ДРУГИМИ ключами — законный второй участник.
    const dup = draftMembers.some(m =>
      m.provider_id === prov.id && m.model_id === mid && sameKeys(m.key_ids, keyIds));
    if (dup) continue;
    draftMembers.push({
      provider_id: prov.id,
      model_id: mid,
      key_ids: keyIds ? [...keyIds] : null,
      keysOpen: false,
    });
    added++;
  }
  picker.selected.clear();
  picker.keyIds = [];
  picker.keysOpen = false;
  renderChain();
  renderPicker();
}

function sameKeys(a, b) {
  if (a === null || b === null) return a === b;
  if (a.length !== b.length) return false;
  return a.every((x, i) => x === b[i]);
}

// ── правая колонка: компактная цепочка ───────────────────────────────────

function renderChain() {
  const box = $('#combo-members');
  const top = box.scrollTop;
  box.innerHTML = draftMembers.length
    ? draftMembers.map(memberCardHtml).join('')
    : '<div class="gw-combo-chain-empty">Связка пуста — выберите модели в панели ' +
      'слева и нажмите «Добавить в связку».</div>';
  $('#combo-chain-count').textContent = String(draftMembers.length);
  box.scrollTop = top;
  // Тот же pointer-drag, что у комбо релеев; скроллер — `.gw-combo-chain-scroll`
  // (utils.js ищет ближайший реально прокручиваемый предок).
  bindListDrag('#combo-members', '.gw-combo-member', '[data-drag]', (from, target) => {
    const [moved] = draftMembers.splice(from, 1);
    draftMembers.splice(target, 0, moved);
    renderChain();
  });
}

function memberCardHtml(m, i) {
  const prov = findProvider(m.provider_id);
  const st = memberStatus(m);
  const pName = prov ? prov.name : m.provider_id;
  const modelHtml = prov
    ? `<button type="button" class="gw-combo-model-btn" data-model-btn="${i}"` +
      ` title="Сменить модель">${esc(m.model_id)}</button>`
    : `<span class="gw-combo-gone">${esc(m.model_id)}</span>`;
  const note = goneNote(m, st);
  const total = prov ? prov.keys.length : 0;
  const keysLabel = !prov || !total
    ? 'ключи: нет'
    : m.key_ids === null
      ? `ключи: все (${total})`
      : `ключи: ${m.key_ids.length} из ${total}`;
  return '<div class="gw-combo-member">' +
    '<div class="gw-combo-member-head">' +
    `<span class="gw-combo-drag" data-drag="${i}" role="button" tabindex="0"` +
    ` title="Тащите, чтобы изменить порядок участника">⠿</span>` +
    `<span class="gw-combo-member-index">${i + 1}</span>` +
    '<span class="gw-combo-member-target">' +
    `<span class="gw-combo-member-provider">${esc(pName)}</span>` +
    modelHtml +
    (st.gone ? '' : visionBadgeHtml(m, st)) +
    goneBadgeHtml(m, st) +
    '</span>' +
    '<span class="gw-combo-member-actions">' +
    `<button type="button" data-move-up="${i}" title="Выше"${i === 0 ? ' disabled' : ''}>↑</button>` +
    `<button type="button" data-move-down="${i}" title="Ниже"` +
    `${i === draftMembers.length - 1 ? ' disabled' : ''}>↓</button>` +
    `<button type="button" data-remove="${i}" title="Убрать из связки">✕</button>` +
    '</span></div>' +
    (note ? `<div class="gw-hint gw-combo-gone-note">${esc(note)}</div>` : '') +
    `<button type="button" class="gw-combo-keys-toggle" data-keys-toggle="${i}"` +
    `${!prov || !total ? ' disabled' : ''}>${esc(keysLabel)}</button>` +
    (m.keysOpen ? `<div class="gw-combo-keys">${memberKeysHtml(m, prov, i)}</div>` : '') +
    '</div>';
}

/** Чек-лист ключей участника: отмеченные — первыми, в порядке кликов. */
function memberKeysHtml(m, prov, idx) {
  if (!prov || !prov.keys.length) {
    return '<div class="gw-hint">У провайдера нет ключей.</div>';
  }
  const ids = m.key_ids || [];
  const byId = new Map(prov.keys.map(k => [k.id, k]));
  const ordered = ids.map(id => byId.get(id)).filter(Boolean);
  const rest = prov.keys.filter(k => !ids.includes(k.id));
  return [...ordered, ...rest].map(k => {
    const pos = ids.indexOf(k.id);
    const label = k.name ? `${esc(k.name)} — ${esc(k.masked)}` : esc(k.masked);
    const off = k.is_active ? '' : ' gw-hint';
    const num = pos >= 0 ? `<span class="gw-combo-key-order">${pos + 1}.</span> ` : '';
    return `<label class="gw-inline${off}">` +
      `<input type="checkbox" class="gw-combo-member-key" data-idx="${idx}"` +
      ` value="${esc(k.id)}"${pos >= 0 ? ' checked' : ''}` +
      `${k.is_active ? '' : ' disabled'}> ${num}${label}` +
      `${k.is_active ? '' : ' (выключен)'}</label>`;
  }).join('');
}

function onChainClick(e) {
  const modelBtn = e.target.closest('[data-model-btn]');
  if (modelBtn) {
    openModelPopover(Number(modelBtn.dataset.modelBtn), modelBtn);
    return;
  }
  const up = e.target.closest('[data-move-up]');
  if (up) {
    const i = Number(up.dataset.moveUp);
    [draftMembers[i - 1], draftMembers[i]] = [draftMembers[i], draftMembers[i - 1]];
    renderChain();
    return;
  }
  const down = e.target.closest('[data-move-down]');
  if (down) {
    const i = Number(down.dataset.moveDown);
    [draftMembers[i], draftMembers[i + 1]] = [draftMembers[i + 1], draftMembers[i]];
    renderChain();
    return;
  }
  const remove = e.target.closest('[data-remove]');
  if (remove) {
    draftMembers.splice(Number(remove.dataset.remove), 1);
    renderChain();
    renderPickerList();
    return;
  }
  const keys = e.target.closest('[data-keys-toggle]');
  if (keys) {
    const m = draftMembers[Number(keys.dataset.keysToggle)];
    if (!m) return;
    m.keysOpen = !m.keysOpen;
    renderChain();
  }
}

function onChainKeyChange(e) {
  const el = e.target.closest('.gw-combo-member-key');
  if (!el) return;
  const i = Number(el.dataset.idx);
  const m = draftMembers[i];
  if (!m) return;
  // Порядок отметок = порядок попыток ключей; снятие последней отметки
  // возвращает «все активные» (null), пустой массив бэкенд не принимает.
  let ids = m.key_ids ? [...m.key_ids] : [];
  if (el.checked) {
    if (!ids.includes(el.value)) ids.push(el.value);
  } else {
    ids = ids.filter(x => x !== el.value);
  }
  m.key_ids = ids.length ? ids : null;
  renderChain();
}

// ── popover замены модели: поиск вшит в меню ──────────────────────────────

function openModelPopover(idx, anchorEl) {
  const m = draftMembers[idx];
  const prov = m && findProvider(m.provider_id);
  if (!prov) return;
  popoverState = { idx, search: '' };
  $('#combo-popover-search').value = '';
  $('#combo-model-popover').hidden = false;
  renderPopoverList();
  positionPopover(anchorEl);
  const input = $('#combo-popover-search');
  requestAnimationFrame(() => input.focus({ preventScroll: true }));
}

function closeModelPopover() {
  popoverState = null;
  const pop = $('#combo-model-popover');
  if (pop) pop.hidden = true;
}

function renderPopoverList() {
  if (!popoverState) return;
  const list = $('#combo-popover-list');
  const m = draftMembers[popoverState.idx];
  const prov = m ? findProvider(m.provider_id) : null;
  if (!prov) {
    list.innerHTML = '<div class="gw-combo-picker-empty">Провайдер удалён</div>';
    return;
  }
  const tokens = modelFilterTokens(popoverState.search);
  const visionMap = prov.model_supports_images || {};
  const models = prov.models.filter(mid => {
    if (!tokens.length) return true;
    const low = String(mid).toLowerCase();
    return tokens.every(t => low.includes(t));
  });
  list.innerHTML = models.length
    ? models.map(mid => {
        const vision = visionMap[mid] === true
          ? '<span class="gw-combo-vision-mark">vis</span>'
          : '';
        const current = mid === m.model_id
          ? '<span class="gw-combo-popover-current">текущая</span>'
          : '';
        return `<button type="button" class="gw-combo-popover-item"` +
          ` data-pick-model="${esc(mid)}">` +
          `<span class="gw-combo-popover-item-name">${esc(mid)}</span>` +
          vision + current + '</button>';
      }).join('')
    : '<div class="gw-combo-picker-empty">Ничего не найдено</div>';
}

/** Меню кнопки: вниз, если под ней есть место, иначе вверх. */
function positionPopover(anchorEl) {
  const pop = $('#combo-model-popover');
  const r = anchorEl.getBoundingClientRect();
  const margin = 8;
  const width = 300;
  const left = Math.max(margin, Math.min(r.left, window.innerWidth - width - margin));
  const below = window.innerHeight - r.bottom - margin;
  const above = r.top - margin;
  pop.style.left = `${left}px`;
  if (below < 260 && above > below) {
    pop.style.top = 'auto';
    pop.style.bottom = `${window.innerHeight - r.top + 4}px`;
  } else {
    pop.style.bottom = 'auto';
    pop.style.top = `${r.bottom + 4}px`;
  }
}

function pickModel(mid) {
  if (!popoverState) return;
  const m = draftMembers[popoverState.idx];
  if (!m) {
    closeModelPopover();
    return;
  }
  m.model_id = mid;
  closeModelPopover();
  renderChain();
  renderPickerList();
}

/** Клиентская валидация = зеркальная копия Rust-валидации конфига: не пустое
 * имя, без «/», уникальное, хотя бы один участник, у каждого выбраны
 * провайдер и модель. */
function validateDraft() {
  const name = $('#combo-name').value.trim();
  if (!name) return 'Введите имя связки';
  if (name.includes('/')) return 'Имя не должно содержать «/»';
  const sameName = state.userCombos.find(c => c.name === name);
  if (sameName && sameName.name !== editingName) return `Связка «${name}» уже есть`;
  if (!draftMembers.length) return 'Добавьте хотя бы одну модель в связку';
  for (let i = 0; i < draftMembers.length; i++) {
    const m = draftMembers[i];
    if (!m.provider_id) return `Участник ${i + 1}: выберите провайдера`;
    if (!m.model_id) return `Участник ${i + 1}: выберите модель`;
  }
  return null;
}

async function saveCombo() {
  const problem = validateDraft();
  if (problem) {
    toast(problem, 'err');
    return;
  }
  const btn = $('#btn-combo-save');
  const name = $('#combo-name').value.trim();
  const oldName = editingName;
  const renaming = !!oldName && oldName !== name;
  const body = JSON.stringify({
    members: membersSnapshot(),
    ...(renaming ? { rename_from: oldName } : {}),
  });
  busy(btn, true);
  try {
    await api(`/api/combos/config/${encodeURIComponent(name)}`, { method: 'PUT', body });
    hideComboModal();
    toast(renaming
      ? `Связка «${oldName}» переименована в «${name}»`
      : `Связка «${name}» сохранена`);
    await refreshAll();
    notifyHost('combos-changed');
  } catch (e) {
    fail('Не удалось сохранить связку', e);
  } finally { busy(btn, false); }
}

async function deleteCombo(name, btn) {
  if (!(await confirmAction({
    title: `Удалить связку «${name}»?`,
    body: 'Из чата исчезнет модель с этим именем. Участники (провайдеры и ключи) не затрагиваются.',
  }))) return;
  busy(btn, true);
  try {
    await api(`/api/combos/config/${encodeURIComponent(name)}`, { method: 'DELETE' });
    toast('Связка удалена');
    await refreshAll();
    notifyHost('combos-changed');
  } catch (e) { fail('Не удалось удалить связку', e); }
  finally { busy(btn, false); }
}

/** Вызывается один раз из init() app.js: статические кнопки домена связок. */
export function bindComboExtras() {
  $('#btn-add-combo').addEventListener('click', () => openComboModal(null));
  $('#btn-combo-close-x').addEventListener('click', () => void requestCloseComboModal());
  $('#btn-combo-cancel').addEventListener('click', () => void requestCloseComboModal());
  $('#btn-combo-save').addEventListener('click', () => void saveCombo());
  $('#combo-modal').addEventListener('click', (e) => {
    if (e.target.id === 'combo-modal') void requestCloseComboModal();
  });

  // Пикер: провайдер и поиск. Поиск перерисовывает только список — фокус в
  // поле не теряется; смена провайдера сбрасывает отметки, ключи и фильтры.
  $('#combo-picker-provider').addEventListener('change', (e) => {
    picker.providerId = e.target.value;
    picker.search = '';
    picker.visionOnly = false;
    picker.selected.clear();
    picker.keyIds = [];
    picker.keysOpen = false;
    $('#combo-picker-search').value = '';
    renderPicker();
  });
  $('#combo-picker-search').addEventListener('input', (e) => {
    picker.search = e.target.value;
    renderPickerList();
  });
  $('#btn-combo-picker-search-clear').addEventListener('click', () => {
    picker.search = '';
    $('#combo-picker-search').value = '';
    renderPickerList();
    $('#combo-picker-search').focus();
  });
  $('#combo-picker-vision').addEventListener('change', (e) => {
    picker.visionOnly = e.target.checked;
    renderPickerList();
  });
  $('#btn-combo-picker-select-new').addEventListener('click', selectPickerNew);
  $('#btn-combo-picker-clear').addEventListener('click', () => {
    picker.selected.clear();
    renderPickerList();
  });
  $('#combo-picker-list').addEventListener('change', (e) => {
    const el = e.target.closest('.gw-combo-picker-model');
    if (!el) return;
    if (el.checked) picker.selected.add(el.value);
    else picker.selected.delete(el.value);
    renderPickerControls();
  });
  $('#btn-combo-picker-keys').addEventListener('click', () => {
    picker.keysOpen = !picker.keysOpen;
    renderPickerKeys();
    renderPickerControls();
  });
  $('#combo-picker-keys').addEventListener('change', (e) => {
    const el = e.target.closest('.gw-combo-picker-key');
    if (!el) return;
    let ids = [...picker.keyIds];
    if (el.checked) {
      if (!ids.includes(el.value)) ids.push(el.value);
    } else {
      ids = ids.filter(x => x !== el.value);
    }
    picker.keyIds = ids;
    renderPickerKeys();
    renderPickerControls();
  });
  $('#btn-combo-picker-add').addEventListener('click', addPickerSelection);

  // Цепочка: делегирование — карточки перерисовываются, слушатели не копятся.
  $('#combo-members').addEventListener('click', onChainClick);
  $('#combo-members').addEventListener('change', onChainKeyChange);

  // Popover замены модели: поиск внутри меню и выбор строки.
  $('#combo-popover-search').addEventListener('input', (e) => {
    if (!popoverState) return;
    popoverState.search = e.target.value;
    renderPopoverList();
  });
  $('#combo-popover-list').addEventListener('click', (e) => {
    const el = e.target.closest('[data-pick-model]');
    if (el) pickModel(el.dataset.pickModel);
  });
  document.addEventListener('keydown', (e) => {
    // Escape сначала закрывает popover, окно остаётся открытым.
    if (e.key === 'Escape' && popoverState) {
      e.preventDefault();
      closeModelPopover();
    }
  });
  document.addEventListener('pointerdown', (e) => {
    if (!popoverState) return;
    const pop = $('#combo-model-popover');
    if (pop.contains(e.target) || e.target.closest('[data-model-btn]')) return;
    closeModelPopover();
  });
  // Позиция popover привязана к viewport: прокрутка/ресайз его отрывают —
  // закрываем, чтобы меню не висело в стороне от кнопки.
  document.addEventListener('scroll', (e) => {
    if (!popoverState) return;
    const pop = $('#combo-model-popover');
    if (pop.contains(e.target)) return;
    closeModelPopover();
  }, true);
  window.addEventListener('resize', () => {
    if (popoverState) closeModelPopover();
  });
}
