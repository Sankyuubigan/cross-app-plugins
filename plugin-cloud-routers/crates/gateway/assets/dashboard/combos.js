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

/** Черновик участников модалки: [{provider_id, model_id, key_ids, filter}].
 *  `filter` — поиск по моделям участника (в конфиг не сохраняется). */
let draftMembers = [];
/** Имя редактируемой связки (null — создание новой). */
let editingName = null;

function openComboModal(name = null) {
  editingName = name;
  const combo = name ? state.userCombos.find(c => c.name === name) : null;
  $('#combo-modal-title').textContent = combo ? `Изменить связку «${name}»` : 'Новая связка';
  $('#combo-name').value = combo ? combo.name : '';
  // Из карточек приходят полные id участников (provider/model) — разбираем
  // обратно в черновик. Слэша в id провайдера не бывает (валидация конфига).
  draftMembers = combo
    ? combo.members.map(m => ({
        provider_id: m.provider_id,
        model_id: m.model_id,
        key_ids: m.key_ids ? [...m.key_ids] : null,
        filter: '',
      }))
    : [];
  if (!draftMembers.length) draftMembers.push(blankMember());
  $('#combo-modal').hidden = false;
  renderDraft();
}

function blankMember() {
  return { provider_id: '', model_id: '', key_ids: null, filter: '' };
}

function closeComboModal() {
  $('#combo-modal').hidden = true;
  draftMembers = [];
  editingName = null;
}

/** Токены поиска модели: AND, как в фильтре вкладки «Модели». */
function modelFilterTokens(filter) {
  return String(filter || '').toLowerCase().split(/\s+/).filter(Boolean);
}

/**
 * `<option>` провайдеров для участника.
 *
 * Провайдер участника, которого уже нет в конфиге, остаётся помеченной
 * записью: без неё селект показывал бы «— выберите —» при выбранном в черновике
 * значении, и участник выглядел бы незаполненным.
 */
function providerOptionsHtml(m) {
  const known = state.config.providers.some(p => p.id === m.provider_id);
  const ghost = m.provider_id && !known
    ? `<option value="${esc(m.provider_id)}" selected>${esc(m.provider_id)} (удалён)</option>`
    : '';
  return ghost + state.config.providers
    .map(p => `<option value="${esc(p.id)}"${p.id === m.provider_id ? ' selected' : ''}>` +
      `${esc(p.name)} (${esc(p.id)})</option>`)
    .join('');
}

/**
 * `<option>` для модели участника с учётом поиска.
 *
 * Текущая выбранная модель остаётся в списке ВСЕГДА, даже если не совпала с
 * фильтром: иначе `<select>` потерял бы выбор, а черновик разошёлся бы с UI.
 *
 * Исчезнувшая у провайдера модель держится так же — помеченной записью в
 * начале списка (`sel` пуст — удалён сам провайдер). Такой участник
 * сохраняется свободно: шлюз отказывает только НОВЫМ повисшим ссылкам.
 */
function modelOptionsHtml(sel, m) {
  const known = !!sel && sel.models.includes(m.model_id);
  const ghost = m.model_id && !known
    ? `<option value="${esc(m.model_id)}" selected>${esc(m.model_id)}` +
      `${sel ? ' (исчезла у провайдера)' : ' (провайдер удалён)'}</option>`
    : '';
  if (!sel) return ghost;
  const tokens = modelFilterTokens(m.filter);
  return ghost + sel.models
    .filter(mid => {
      if (mid === m.model_id) return true;
      if (!tokens.length) return true;
      const low = String(mid).toLowerCase();
      return tokens.every(t => low.includes(t));
    })
    .map(mid => `<option value="${esc(mid)}"${mid === m.model_id ? ' selected' : ''}>${esc(mid)}</option>`)
    .join('');
}

/** Перерисовать участников в модалке из черновика. */
function renderDraft() {
  const box = $('#combo-members');
  box.innerHTML = draftMembers.map((m, i) => {
    const provs = providerOptionsHtml(m);
    const sel = state.config.providers.find(p => p.id === m.provider_id);
    const models = modelOptionsHtml(sel, m);
    // Повисший участник виден с объяснением: он сохранится как есть. Строка
    // черновика, где провайдер или модель ещё не выбраны, — не повисшая.
    const note = m.provider_id && m.model_id ? goneNote(m, memberStatus(m)) : null;
    const keys = sel
      ? sel.keys.map(k => {
          const checked = m.key_ids ? m.key_ids.includes(k.id) : false;
          const label = k.name ? `${esc(k.name)} — ${esc(k.masked)}` : esc(k.masked);
          const off = k.is_active ? '' : ' gw-hint';
          return `<label class="gw-inline${off}">` +
            `<input type="checkbox" class="gw-combo-key" data-idx="${i}" value="${esc(k.id)}"` +
            `${checked ? ' checked' : ''}${k.is_active ? '' : ' disabled'}> ${label}` +
            `${k.is_active ? '' : ' (выключен)'}</label>`;
        }).join('')
      : '';
    const keysState = m.key_ids === null
      ? '<div class="gw-hint gw-combo-keys-note">все активные ключи</div>'
      : '<div class="gw-hint gw-combo-keys-note">только отмеченные (порядок отметок = порядок попыток)</div>';
    return (
      `<div class="gw-card gw-combo-member">` +
      `<div class="gw-row">` +
      `<span class="gw-combo-num">${i + 1}</span>` +
      // Ручка перетаскивания (10.12.2026): тянется вся карточка, стрелки
      // ↑/↓ оставлены как запасной путь.
      `<span class="gw-combo-drag" data-drag="${i}" role="button" tabindex="0"` +
      ` title="Тащите, чтобы изменить порядок участника">⠿</span>` +
      `<label class="gw-inline">провайдер ` +
      `<select class="gw-combo-prov" data-idx="${i}">` +
      `<option value=""${m.provider_id ? '' : ' selected'}>— выберите —</option>${provs}</select></label>` +
      `<label class="gw-inline">модель ` +
      `<select class="gw-combo-model" data-idx="${i}"${sel ? '' : ' disabled'}>` +
      `<option value=""${m.model_id ? '' : ' selected'}>— выберите —</option>${models}</select></label>` +
      `<input type="text" class="gw-combo-model-search" data-idx="${i}" placeholder="поиск модели"` +
      ` value="${esc(m.filter || '')}"${sel ? '' : ' disabled'}>` +
      `<span class="gw-spacer"></span>` +
      `<button class="gw-ghost" data-move-up="${i}"${i === 0 ? ' disabled' : ''}>↑</button>` +
      `<button class="gw-ghost" data-move-down="${i}"${i === draftMembers.length - 1 ? ' disabled' : ''}>↓</button>` +
      `<button class="gw-danger" data-remove="${i}">✕</button>` +
      `</div>` +
      `<div class="gw-combo-keys">${keys || '<div class="gw-hint">У провайдера нет ключей.</div>'}</div>` +
      keysState +
      (note ? `<div class="gw-hint gw-combo-gone-note">${esc(note)}</div>` : '') +
      `</div>`
    );
  }).join('');
  bindDraft();
}

/**
 * Перестроить options ОДНОГО select модели по фильтру участника.
 *
 * Не вызываем `renderDraft()`: полная перерисовка уничтожила бы `<input>`
 * поиска и сбросила фокус на каждый символ.
 */
function rebuildModelOptions(idx) {
  const el = $(`#combo-members .gw-combo-model[data-idx="${idx}"]`);
  if (!el) return;
  const m = draftMembers[idx];
  const sel = state.config.providers.find(p => p.id === m.provider_id);
  el.innerHTML = `<option value=""${m.model_id ? '' : ' selected'}>— выберите —</option>` +
    modelOptionsHtml(sel, m);
  // Выбор сохраняем: modelOptionsHtml всегда держит текущую модель в списке —
  // живую и исчезнувшую.
  el.value = m.model_id || '';
}

function bindDraft() {
  $$('#combo-members .gw-combo-prov').forEach(el => el.addEventListener('change', () => {
    const m = draftMembers[Number(el.dataset.idx)];
    m.provider_id = el.value;
    m.model_id = '';
    m.key_ids = null;
    m.filter = '';
    renderDraft();
  }));
  $$('#combo-members .gw-combo-model').forEach(el => el.addEventListener('change', () => {
    draftMembers[Number(el.dataset.idx)].model_id = el.value;
  }));
  // Поиск по моделям участника: перестраиваем options на каждый ввод, фокус
  // остаётся в поле (renderDraft не вызывается).
  $$('#combo-members .gw-combo-model-search').forEach(el => el.addEventListener('input', () => {
    const i = Number(el.dataset.idx);
    draftMembers[i].filter = el.value;
    rebuildModelOptions(i);
  }));
  $$('#combo-members .gw-combo-key').forEach(el => el.addEventListener('change', () => {
    const i = Number(el.dataset.idx);
    const m = draftMembers[i];
    // Снятие последней отметки возвращает «все активные» (key_ids = null) —
    // иначе участник с пустым списком структурно отклонялся бы бэкендом.
    const checked = $$('#combo-members .gw-combo-key').filter(x => Number(x.dataset.idx) === i && x.checked);
    m.key_ids = checked.length ? checked.map(x => x.value) : null;
    renderDraft();
  }));
  $$('#combo-members [data-move-up]').forEach(el => el.addEventListener('click', () => {
    const i = Number(el.dataset.moveUp);
    [draftMembers[i - 1], draftMembers[i]] = [draftMembers[i], draftMembers[i - 1]];
    renderDraft();
  }));
  $$('#combo-members [data-move-down]').forEach(el => el.addEventListener('click', () => {
    const i = Number(el.dataset.moveDown);
    [draftMembers[i], draftMembers[i + 1]] = [draftMembers[i + 1], draftMembers[i]];
    renderDraft();
  }));
  $$('#combo-members [data-remove]').forEach(el => el.addEventListener('click', () => {
    draftMembers.splice(Number(el.dataset.remove), 1);
    if (!draftMembers.length) draftMembers.push(blankMember());
    renderDraft();
  }));
  // Перетаскивание участника мышью (заявка владельца 10.12.2026): тянется вся
  // карточка за ручку «⠿», соседи плавно раздвигаются (transition на
  // transform), «дырка» списка следует за курсором. Pointer events вместо
  // HTML5 DnD: нативный DnD не даёт тени за курсором и плавной анимации
  // соседей, а в WebView хоста ещё и ненадёжен. Позиция вставки считается по
  // ИСХОДНЫМ центрам карточек (снимок в pointerdown) — без обратной связи от
  // уже сдвинутых соседей; сдвиг соседа = высота тащимой карточки + gap,
  // потому что «дырка» в списке — ровно её слот.
  $$('#combo-members [data-drag]').forEach(handle => {
    handle.addEventListener('pointerdown', (e) => {
      if (e.button !== undefined && e.button !== 0) return;
      const from = Number(handle.dataset.drag);
      if (!Number.isFinite(from) || draftMembers.length < 2) return;
      const box = $('#combo-members');
      const cards = [...box.querySelectorAll('.gw-combo-member')];
      const card = cards[from];
      if (!card) return;
      e.preventDefault();
      const startY = e.clientY;
      const gap = parseFloat(getComputedStyle(box).rowGap) || 10;
      const slot = card.offsetHeight + gap; // высота «дырки» в списке
      const centers = cards.map(c => {
        const r = c.getBoundingClientRect();
        return r.top + r.height / 2;
      });
      // Автоскролл у краёв (11.12.2026, жалоба владельца «приходится тянуть
      // много раз мелкими шагами»): модалка прокручивается сама, пока курсор
      // удерживается в верхней/нижней зоне, иначе за один захват недостижимы
      // первый/последний участник длинного списка. Скроллер — `.gw-modal`
      // (overflow:auto); запасной путь — ближайший предок со скроллом.
      let scroller = card.closest('.gw-modal');
      if (!scroller) {
        for (let p = card.parentElement; p; p = p.parentElement) {
          if (p.scrollHeight > p.clientHeight) { scroller = p; break; }
        }
      }
      const startScroll = scroller ? scroller.scrollTop : 0;
      let target = from;
      let lastY = e.clientY;
      let appliedScroll = startScroll;
      card.classList.add('gw-dragging');
      // Единая точка расстановки: тащимая карточка — строго под курсором в
      // ЭКРАННЫХ координатах (дельта прокрутки добавляется к dy), а индекс
      // вставки — по снимку центров с поправкой на ту же дельту: центры
      // сняты в момент pointerdown, курсор в «контентных» координатах уехал
      // ровно на прокрученную дельту. Без поправки цель залипала бы у
      // исходного видимого окна списка.
      const apply = (clientY) => {
        const sd = scroller ? scroller.scrollTop - startScroll : 0;
        card.style.transition = 'none';
        card.style.transform = `translateY(${clientY - startY + sd}px)`;
        target = centers.filter((c, i) => i !== from && c < clientY + sd).length;
        const shift = target > from ? -slot : slot;
        cards.forEach((c, i) => {
          if (i === from) return;
          const between = target > from
            ? (i > from && i <= target)
            : (i >= target && i < from);
          c.style.transition = 'transform .18s ease';
          c.style.transform = between ? `translateY(${shift}px)` : '';
        });
      };
      // RAF-цикл автоскролла: pointermove при удержанном неподвижном курсоре
      // НЕ приходит, поэтому прокрутку и пересчёт ведёт цикл кадров.
      // Скорость пропорциональна глубине проникновения в краевую зону
      // (EDGE px), потолок — MAXV px/s; dt — реальный интервал кадров.
      const EDGE = 56;
      const MAXV = 1200;
      let rafId = 0;
      let lastT = 0;
      const step = (t) => {
        rafId = requestAnimationFrame(step);
        const dt = lastT ? Math.min(50, t - lastT) : 16;
        lastT = t;
        if (scroller) {
          const r = scroller.getBoundingClientRect();
          let v = 0;
          if (lastY < r.top + EDGE) v = -MAXV * Math.min(1, (r.top + EDGE - lastY) / EDGE);
          else if (lastY > r.bottom - EDGE) v = MAXV * Math.min(1, (lastY - (r.bottom - EDGE)) / EDGE);
          if (v) scroller.scrollTop += v * dt / 1000;
          if (scroller.scrollTop !== appliedScroll) {
            appliedScroll = scroller.scrollTop;
            apply(lastY);
          }
        }
      };
      rafId = requestAnimationFrame(step);
      const onMove = (ev) => {
        lastY = ev.clientY;
        apply(lastY);
        if (scroller) appliedScroll = scroller.scrollTop;
      };
      const cleanup = () => {
        cancelAnimationFrame(rafId);
        card.classList.remove('gw-dragging');
        cards.forEach(c => { c.style.transform = ''; c.style.transition = ''; });
        document.removeEventListener('pointermove', onMove);
        document.removeEventListener('pointerup', onUp);
        document.removeEventListener('pointercancel', onCancel);
        document.removeEventListener('keydown', onKey);
      };
      const finish = (commit) => {
        cleanup();
        if (commit && target !== from) {
          const [moved] = draftMembers.splice(from, 1);
          draftMembers.splice(target, 0, moved);
        }
        renderDraft();
      };
      const onUp = () => finish(true);
      const onCancel = () => finish(false);
      const onKey = (ev) => { if (ev.key === 'Escape') finish(false); };
      document.addEventListener('pointermove', onMove);
      document.addEventListener('pointerup', onUp);
      document.addEventListener('pointercancel', onCancel);
      document.addEventListener('keydown', onKey);
    });
  });
}

/** Клиентская валидация = зеркальная копия Rust-валидации конфига: не пустое
 * имя, без «/», уникальное, у каждого участника выбраны провайдер и модель. */
function validateDraft() {
  const name = $('#combo-name').value.trim();
  if (!name) return 'Введите имя связки';
  if (name.includes('/')) return 'Имя не должно содержать «/»';
  const sameName = state.userCombos.find(c => c.name === name);
  if (sameName && sameName.name !== editingName) return `Связка «${name}» уже есть`;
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
  const body = JSON.stringify({
    members: draftMembers.map(m => ({
      provider_id: m.provider_id,
      model_id: m.model_id,
      key_ids: m.key_ids,
    })),
  });
  busy(btn, true);
  try {
    await api(`/api/combos/config/${encodeURIComponent(name)}`, { method: 'PUT', body });
    closeComboModal();
    toast(`Связка «${name}» сохранена`);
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
  $('#btn-combo-add-member').addEventListener('click', () => {
    draftMembers.push(blankMember());
    renderDraft();
  });
  $('#btn-combo-cancel').addEventListener('click', closeComboModal);
  $('#btn-combo-save').addEventListener('click', () => void saveCombo());
  $('#combo-modal').addEventListener('click', (e) => { if (e.target.id === 'combo-modal') closeComboModal(); });
}
