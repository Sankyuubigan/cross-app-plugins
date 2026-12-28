// Вкладка «Статистика»: сколько запросов к LLM прошло через шлюз по UTC-дням
// и откуда они пришли (по именованным ключам-источникам).
//
// Источник — персистентная книга `token_usage.json` через `GET /api/usage?days=N`
// (`daily` и `clients`). Сервер уже сложил запросы по всем провайдерам и ключам
// за каждый день, поэтому здесь только отрисовка: никакого повторного
// суммирования «провайдер → ключ» (SSOT — бэкенд).
//
// `requests` — все попытки, включая отказы; успешные = requests − failed_requests.
// Входящие запросы источников — отдельный счёт (`clients`): успешные отдельно
// от прочих. День без записи в книге — «нет данных», а не ноль запросов.

import {
  $, $$, state, api, esc, fail, toast, busy, copyToClipboard, confirmAction,
} from './utils.js';

// Окно по умолчанию — неделя; выбранный день живёт до смены периода.
state.statsDays = state.statsDays || 7;
state.statsDay = state.statsDay || null;
// Ключ, показанный один раз после создания источника (в памяти вкладки).
state.lastClientKey = state.lastClientKey || null;
// uid источника в режиме переименования; перерисовка вкладки его не сбивает.
state.editingClient = state.editingClient || null;

const WEEKDAYS = ['вс', 'пн', 'вт', 'ср', 'чт', 'пт', 'сб'];

/** Число с разделителями разрядов (1 234). */
function fmt(n) {
  return Number(n || 0).toLocaleString('ru-RU');
}

/** Короткая подпись больших чисел: 1,2 млн / 345,6 К. */
function humanCount(n) {
  const v = Number(n || 0);
  if (v >= 1e9) return `${(v / 1e9).toFixed(1).replace('.', ',')} млрд`;
  if (v >= 1e6) return `${(v / 1e6).toFixed(1).replace('.', ',')} млн`;
  if (v >= 1e3) return `${(v / 1e3).toFixed(1).replace('.', ',')} К`;
  return fmt(v);
}

/** UTC-дата из `ГГГГ-ММ-ДД` (полдень, чтобы не ловить края суток). */
function parseUtcDay(day) {
  const [y, m, d] = day.split('-').map(Number);
  return new Date(Date.UTC(y, m - 1, d, 12));
}

/** Последние `days` UTC-дней, заканчивая сегодняшним (по `today` сервера). */
function windowDates(today, days) {
  const end = parseUtcDay(today).getTime();
  const out = [];
  for (let i = days - 1; i >= 0; i -= 1) {
    const d = new Date(end - i * 86_400_000);
    out.push({
      key: d.toISOString().slice(0, 10),
      label: `${String(d.getUTCDate()).padStart(2, '0')}.${String(d.getUTCMonth() + 1).padStart(2, '0')}`,
      weekday: WEEKDAYS[d.getUTCDay()],
    });
  }
  return out;
}

/** Сводные цифры за окно из `daily` (сервер уже отфильтровал окно). */
function summarize(daily) {
  const sum = {
    requests: 0, failed: 0, totalTokens: 0, cachedTokens: 0, unknown: 0,
  };
  for (const day of daily) {
    const t = day.totals || {};
    sum.requests += t.requests || 0;
    sum.failed += t.failed_requests || 0;
    sum.totalTokens += t.total_tokens || 0;
    sum.cachedTokens += t.cached_tokens || 0;
    sum.unknown += t.unknown_usage_requests || 0;
  }
  return sum;
}

function capsule(label, value, title = '') {
  return `<div class="gw-stat"${title ? ` title="${esc(title)}"` : ''}>` +
    `<div class="gw-stat-value">${esc(value)}</div>` +
    `<div class="gw-stat-label">${esc(label)}</div></div>`;
}

/** Подпись источника: имя из конфига, иначе «Без подписи» / «Удалённый ключ». */
function clientName(uid, meta) {
  if (meta && meta.name) return meta.name;
  if (uid === '__unknown__') return 'Без подписи';
  return 'Удалённый ключ';
}

/** Панель «за выбранный день»: источники (входящие) и разбивка по провайдерам. */
function renderDayPanel(byDate) {
  const box = $('#stats-day');
  if (!box) return;
  const day = state.statsDay;
  const data = day ? byDate.get(day) : null;
  if (!day) { box.hidden = true; box.innerHTML = ''; return; }

  box.hidden = false;
  if (!data) {
    box.innerHTML = `<h3>${esc(day)} — нет данных</h3>` +
      '<div class="gw-hint">В книге учёта за этот UTC-день записей нет.</div>';
    return;
  }

  const t = data.totals || {};
  const requests = t.requests || 0;
  const failed = t.failed_requests || 0;
  const ok = Math.max(0, requests - failed);

  // Входящие по источникам: успешные — основной счёт, остальные отдельно.
  const clientMeta = new Map(
    (Array.isArray(state.stats && state.stats.clients) ? state.stats.clients : [])
      .map(c => [c.uid, c]),
  );
  const clients = Object.entries(data.clients || {})
    .map(([uid, ct]) => ({ uid, ct: ct || {}, meta: clientMeta.get(uid) }))
    .sort((a, b) => (b.ct.ok || 0) - (a.ct.ok || 0) ||
      (b.ct.failed || 0) - (a.ct.failed || 0));
  const clientRows = clients.map(({ uid, ct, meta }) =>
    `<div class="gw-day-row"><span class="gw-day-provider">${esc(clientName(uid, meta))}</span>` +
    `<span class="gw-day-num">${esc(`${fmt(ct.ok || 0)} успешных · ${fmt(ct.failed || 0)} отказано`)}</span></div>`,
  ).join('');

  const providers = Object.entries(data.providers || {})
    .map(([pid, p]) => ({ pid, t: (p && p.totals) || {} }))
    .sort((a, b) => (b.t.requests || 0) - (a.t.requests || 0));

  const rows = providers.map(({ pid, t: pt }) => {
    const req = pt.requests || 0;
    const bad = pt.failed_requests || 0;
    const bits = [`${fmt(req)} запросов`];
    if (bad) bits.push(`отказов ${fmt(bad)}`);
    if (pt.total_tokens) bits.push(`токенов ${humanCount(pt.total_tokens)}`);
    return `<div class="gw-day-row"><span class="gw-day-provider">${esc(pid)}</span>` +
      `<span class="gw-day-num">${esc(bits.join(' · '))}</span></div>`;
  }).join('');

  const head = `${fmt(requests)} запросов · успешно ${fmt(ok)} · отказов ${fmt(failed)}`;
  const tokens = t.total_tokens
    ? ` · токенов ${humanCount(t.total_tokens)} (кэш ${humanCount(t.cached_tokens || 0)})`
    : '';
  box.innerHTML = `<h3>${esc(day)} — ${esc(head)}${esc(tokens)}</h3>` +
    '<div class="gw-day-section">Источники (входящие)</div>' +
    (clientRows || '<div class="gw-hint">Подписанных запросов за этот день нет.</div>') +
    '<div class="gw-day-section">Провайдеры (попытки/токены)</div>' +
    (rows || '<div class="gw-hint">Разбивки по провайдерам нет.</div>');
}

/** Карточка источников: список за окно, переименование inline, удаление. */
function renderClients() {
  const box = $('#clients-list');
  if (!box) return;
  // Пока пользователь правит имя, фоновая перерисовка не должна сбить ввод.
  if (state.editingClient) return;
  const rows = Array.isArray(state.stats && state.stats.clients) ? state.stats.clients : [];
  if (!rows.length) {
    box.innerHTML = '<div class="gw-hint">Источников пока нет. Добавьте ZCode, ' +
      'King Orch или другой проект — и увидите, откуда пришли запросы.</div>';
    return;
  }
  box.innerHTML = rows.map((c) => {
    const ok = Number(c.ok || 0);
    const failed = Number(c.failed || 0);
    // P10 (спец B37): «прочих» вводило в заблуждение — это именно отказы
    // доставки (обрыв/отмена/ошибка), а не «прочие» запросы.
    const stats = `${fmt(ok)} успешных · ${fmt(failed)} отказано`;
    if (!c.in_config) {
      return '<div class="gw-client-row gw-client-row--orphan">' +
        `<div class="gw-client-main"><span class="gw-client-name">${esc(c.name)}</span>` +
        '<span class="gw-client-meta">история за период</span></div>' +
        `<span class="gw-client-stats">${esc(stats)}</span></div>`;
    }
    const masked = c.masked
      ? `<code class="gw-client-masked">${esc(c.masked)}</code>`
      : '';
    return `<div class="gw-client-row" data-uid="${esc(c.uid)}">` +
      `<div class="gw-client-main"><span class="gw-client-name">${esc(c.name)}</span>${masked}</div>` +
      `<span class="gw-client-stats">${esc(stats)}</span>` +
      '<div class="gw-client-actions">' +
      `<button class="gw-ghost gw-client-rename" data-uid="${esc(c.uid)}">Переименовать</button>` +
      `<button class="gw-ghost gw-danger gw-client-delete" data-uid="${esc(c.uid)}"` +
      ` data-name="${esc(c.name)}">Удалить</button>` +
      '</div></div>';
  }).join('');
}

/** Одноразовый показ ключа, созданного через «+ Добавить источник». */
function renderNewClientKey() {
  const box = $('#clients-new');
  if (!box) return;
  const info = state.lastClientKey;
  if (!info) { box.hidden = true; box.innerHTML = ''; return; }
  box.hidden = false;
  box.innerHTML =
    `<div class="gw-clients-new-title">Источник «${esc(info.name)}» создан. ` +
    'Ключ показывается один раз — скопируйте его в настройки приложения:</div>' +
    '<div class="gw-clients-new-row">' +
    `<code class="gw-client-secret">${esc(info.key)}</code>` +
    '<button class="gw-primary gw-client-copy">Копировать</button>' +
    '<button class="gw-ghost gw-client-dismiss">Скрыть</button></div>';
}

/** Перерисовать вкладку из `state.stats` (ответ `/api/usage`). */
export function renderStats() {
  const chart = $('#stats-chart');
  if (!chart || !state.stats) return;

  const daily = Array.isArray(state.stats.daily) ? state.stats.daily : [];
  const byDate = new Map(daily.map(d => [d.date, d]));
  const days = state.stats.days || 7;
  const dates = windowDates(state.stats.today, days);
  const sum = summarize(daily);
  const withData = daily.length;

  // Капсулы: период, среднее по дням с данными, отказы, токены.
  const avg = withData ? Math.round(sum.requests / withData) : 0;
  const failShare = sum.requests ? Math.round((sum.failed / sum.requests) * 100) : 0;
  const caps = $('#stats-capsules');
  if (caps) {
    caps.innerHTML = [
      capsule('запросов за период', fmt(sum.requests), 'Все попытки, включая отказы'),
      capsule('в среднем в день', fmt(avg), `По ${withData} дням с данными (UTC)`),
      capsule('отказов', `${fmt(sum.failed)}${sum.requests ? ` · ${failShare}%` : ''}`,
        'Отказы входят в общее число запросов'),
      capsule('токенов', humanCount(sum.totalTokens), 'Вход + выход, включая кэш'),
    ].join('');
  }

  const caption = $('#stats-caption');
  if (caption) {
    caption.textContent = `UTC-дни · ${days} дн. · дней с данными: ${withData}` +
      (sum.unknown ? ` · без usage: ${fmt(sum.unknown)}` : '');
  }

  // Столбики: высота от максимума за окно; отказы — красная часть сверху.
  const max = Math.max(1, ...daily.map(d => (d.totals && d.totals.requests) || 0));
  const dense = days > 7;
  chart.classList.toggle('gw-chart--dense', dense);

  chart.innerHTML = dates.map((d, i) => {
    const data = byDate.get(d.key);
    const t = (data && data.totals) || {};
    const requests = t.requests || 0;
    const failed = t.failed_requests || 0;
    const ok = Math.max(0, requests - failed);
    const selected = state.statsDay === d.key ? ' gw-selected' : '';
    const title = data
      ? `${d.key} (${d.weekday}): ${fmt(requests)} запросов, отказов ${fmt(failed)}, ` +
        `токенов ${fmt(t.total_tokens || 0)}`
      : `${d.key} (${d.weekday}): нет данных`;
    // В плотном режиме подписываем не каждый столбик, чтобы даты не слипались.
    const showLabel = !dense || i % 5 === 0 || i === dates.length - 1;
    const bars = data
      ? `<div class="gw-bar-fill" style="height:${(ok / max) * 100}%"></div>` +
        (failed ? `<div class="gw-bar-fill gw-bar-fill--fail" style="height:${(failed / max) * 100}%"></div>` : '')
      : '<div class="gw-bar-empty"></div>';
    return `<div class="gw-bar-col${selected}" data-day="${esc(d.key)}" title="${esc(title)}">` +
      `<span class="gw-bar-value">${data ? fmt(requests) : '—'}</span>` +
      `<div class="gw-bar-track">${bars}</div>` +
      `<span class="gw-bar-label">${showLabel ? esc(d.label) : ''}</span></div>`;
  }).join('');

  renderDayPanel(byDate);
  renderClients();
  renderNewClientKey();
}

/** Перечитать `/api/usage` за выбранное окно и перерисовать вкладку. */
export async function refreshStats() {
  const days = state.statsDays || 7;
  try {
    state.stats = await api(`/api/usage?days=${days}`);
  } catch (e) {
    fail('Не удалось загрузить статистику', e);
    return;
  }
  renderStats();
}

/** Создать источник: имя + необязательный свой ключ (иначе сгенерирует шлюз). */
async function addClient() {
  const nameEl = $('#client-name');
  const keyEl = $('#client-key');
  const name = (nameEl?.value || '').trim();
  if (!name) {
    toast('Укажите имя источника', 'warn');
    nameEl?.focus();
    return;
  }
  const payload = { name };
  const key = (keyEl?.value || '').trim();
  if (key) payload.key = key;
  busy('#btn-client-add', true);
  try {
    const res = await api('/api/clients', {
      method: 'POST',
      body: JSON.stringify(payload),
    });
    state.lastClientKey = {
      name: (res && res.client && res.client.name) || name,
      key: (res && res.key) || '',
    };
    if (nameEl) nameEl.value = '';
    if (keyEl) keyEl.value = '';
    toast('Источник добавлен');
    await refreshStats();
  } catch (e) {
    fail('Не удалось добавить источник', e);
  } finally {
    busy('#btn-client-add', false);
  }
}

function clientRow(uid) {
  return Array.from(document.querySelectorAll('#clients-list .gw-client-row'))
    .find(el => el.dataset.uid === uid) || null;
}

/** Включить inline-переименование строки источника. */
function startRename(uid) {
  const row = clientRow(uid);
  if (!row) return;
  const nameEl = row.querySelector('.gw-client-name');
  const current = nameEl ? nameEl.textContent : '';
  state.editingClient = uid;
  const main = row.querySelector('.gw-client-main');
  if (main) {
    main.innerHTML = `<input type="text" class="gw-client-edit" maxlength="80" ` +
      `value="${esc(current)}" autocomplete="off">`;
  }
  const actions = row.querySelector('.gw-client-actions');
  if (actions) {
    actions.innerHTML =
      `<button class="gw-primary gw-client-save" data-uid="${esc(uid)}">Сохранить</button>` +
      '<button class="gw-ghost gw-client-cancel">Отмена</button>';
  }
  const input = row.querySelector('.gw-client-edit');
  if (input) { input.focus(); input.select(); }
}

function cancelRename() {
  state.editingClient = null;
  renderClients();
}

async function saveRename(uid) {
  const row = clientRow(uid);
  const input = row ? row.querySelector('.gw-client-edit') : null;
  const name = (input?.value || '').trim();
  if (!name) {
    toast('Имя источника не может быть пустым', 'warn');
    input?.focus();
    return;
  }
  try {
    await api(`/api/clients/${encodeURIComponent(uid)}`, {
      method: 'PATCH',
      body: JSON.stringify({ name }),
    });
    state.editingClient = null;
    toast('Источник переименован');
    await refreshStats();
  } catch (e) {
    fail('Не удалось переименовать источник', e);
  }
}

async function removeClient(uid, name) {
  const ok = await confirmAction({
    title: `Удалить источник «${name}»?`,
    body: 'Его запросы перестанут подписываться (пойдут как «Без подписи»), ' +
      'но история за период останется в статистике.',
    confirmText: 'Удалить источник',
  });
  if (!ok) return;
  try {
    await api(`/api/clients/${encodeURIComponent(uid)}`, { method: 'DELETE' });
    toast('Источник удалён');
    await refreshStats();
  } catch (e) {
    fail('Не удалось удалить источник', e);
  }
}

/** Обработчики вкладки: период, обновление, выбор дня, источники. */
export function bindStatsExtras() {
  $$('#stats-period button').forEach(btn => btn.addEventListener('click', () => {
    const days = Number(btn.dataset.days) || 7;
    if (days === state.statsDays) return;
    state.statsDays = days;
    state.statsDay = null;
    state.editingClient = null;
    $$('#stats-period button').forEach(b => b.classList.toggle('gw-active', b === btn));
    void refreshStats();
  }));

  $('#btn-stats-refresh')?.addEventListener('click', () => void refreshStats());

  $('#stats-chart')?.addEventListener('click', (e) => {
    const col = e.target.closest('.gw-bar-col');
    if (!col) return;
    const day = col.dataset.day;
    state.statsDay = state.statsDay === day ? null : day;
    renderStats();
  });

  $('#btn-client-add')?.addEventListener('click', () => void addClient());
  const addOnEnter = (e) => {
    if (e.key === 'Enter') { e.preventDefault(); void addClient(); }
  };
  $('#client-name')?.addEventListener('keydown', addOnEnter);
  $('#client-key')?.addEventListener('keydown', addOnEnter);

  $('#stats-clients')?.addEventListener('click', (e) => {
    const target = e.target.closest('button');
    if (!target) return;
    if (target.classList.contains('gw-client-rename')) {
      startRename(target.dataset.uid);
    } else if (target.classList.contains('gw-client-save')) {
      void saveRename(target.dataset.uid);
    } else if (target.classList.contains('gw-client-cancel')) {
      cancelRename();
    } else if (target.classList.contains('gw-client-delete')) {
      void removeClient(target.dataset.uid, target.dataset.name || '');
    } else if (target.classList.contains('gw-client-copy')) {
      const key = state.lastClientKey && state.lastClientKey.key;
      if (!key) return;
      void copyToClipboard(key).then((ok) => {
        toast(ok ? 'Ключ скопирован' : 'Не удалось скопировать — выделите ключ вручную',
          ok ? 'ok' : 'warn');
      });
    } else if (target.classList.contains('gw-client-dismiss')) {
      state.lastClientKey = null;
      renderNewClientKey();
    }
  });

  $('#stats-clients')?.addEventListener('keydown', (e) => {
    if (!state.editingClient) return;
    if (e.key === 'Enter') {
      e.preventDefault();
      void saveRename(state.editingClient);
    } else if (e.key === 'Escape') {
      e.preventDefault();
      cancelRename();
    }
  });
}
