// Вкладка «Статистика»: сколько запросов к LLM прошло через шлюз по UTC-дням.
//
// Источник — персистентная книга `token_usage.json` через `GET /api/usage?days=N`
// (поле `daily`). Сервер уже сложил запросы по всем провайдерам и ключам за
// каждый день, поэтому здесь только отрисовка: никакого повторного суммирования
// «провайдер → ключ» (SSOT — бэкенд).
//
// `requests` — все попытки, включая отказы; успешные = requests − failed_requests.
// День без записи в книге — «нет данных», а не ноль запросов.

import { $, $$, state, api, esc, fail } from './utils.js';

// Окно по умолчанию — неделя; выбранный день живёт до смены периода.
state.statsDays = state.statsDays || 7;
state.statsDay = state.statsDay || null;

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

/** Панель «за выбранный день»: итоги и разбивка по провайдерам. */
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
    (rows || '<div class="gw-hint">Разбивки по провайдерам нет.</div>');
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

/** Обработчики вкладки: период, обновление, выбор дня. */
export function bindStatsExtras() {
  $$('#stats-period button').forEach(btn => btn.addEventListener('click', () => {
    const days = Number(btn.dataset.days) || 7;
    if (days === state.statsDays) return;
    state.statsDays = days;
    state.statsDay = null;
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
}
