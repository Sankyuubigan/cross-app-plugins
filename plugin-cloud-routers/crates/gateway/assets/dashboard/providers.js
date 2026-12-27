// Домен провайдеров дашборда: карточки, ключи, OAuth, модалки.
//
// Импортирует `refreshAll` из app.js (циклический импорт безопасен:
// это function-декларация в app.js, и к моменту любого вызова модуль
// уже вычислен). Остальное приходит из utils.js.

import {
  $, $$, state, api, toast, fail, busy, esc, plural, humanDuration,
  notifyHost, parseKeySpecs, keySpecsForPayload, keySpecsWithNameButNoSecret,
  confirmAction, bindBackdropClose,
} from './utils.js';
// Циклический импорт app.js безопасен: там это function-декларации,
// hoisted и уже вычисленные к моменту любого вызова из этого файла.
import { refreshAll, refreshPresets, fillPresetSelect } from './app.js';
// Модалка «Модели» — кнопка в карточке провайдера (код и состояние — models.js).
import { openModelsModal } from './models.js';

// ───────────────────────────── провайдеры ─────────────────────────────

function protocolBadge(p) {
  if (p.protocol === 'kiro') return '<span class="gw-badge gw-info">Kiro</span>';
  return '<span class="gw-badge">OpenAI</span>';
}

function authBlock(p) {
  // OAuth-привязка: секретов в ответе нет (только метаданные) — показываем
  // статус и кнопки входа/отвязки. API-ключи — как раньше.
  if (p.auth && p.auth.kind === 'o_auth') {
    const a = p.auth;
    const session = !a.session_present
      ? '<span class="gw-badge gw-err">сессия потеряна — войдите заново</span>'
      : (a.email ? `<span class="gw-hint">${esc(a.email)}</span>` : '<span class="gw-badge gw-ok">привязан</span>');
    const exp = a.expires_at_unix
      ? `<span class="gw-hint">токен до ${new Date(a.expires_at_unix * 1000).toLocaleString()}</span>`
      : '';
    return (
      `<div class="gw-kv"><span>Вход</span><b>Kiro OAuth${a.method ? ` (${esc(String(a.method))})` : ''}</b></div>` +
      `<div class="gw-row">${session} ${exp}` +
      `<span class="gw-spacer"></span>` +
      `<button class="gw-primary gw-btn-oauth-start" data-provider="${esc(p.id)}">Войти заново</button>` +
      `<button class="gw-ghost gw-btn-oauth-drop" data-provider="${esc(p.id)}">Отвязать</button>` +
      `</div>` +
      `<div class="gw-hint">Не вставляйте токен из 9Router: пройдите свой вход — иначе сломаете обе сессии.</div>`
    );
  }
  if (p.protocol === 'kiro') {
    return (
      `<div class="gw-row"><span class="gw-badge gw-warn">не привязан</span><span class="gw-spacer"></span>` +
      `<button class="gw-primary gw-btn-oauth-start" data-provider="${esc(p.id)}">Подключить Kiro (OAuth)</button></div>` +
      `<div class="gw-hint">Свой вход через AWS Builder ID: дашборд покажет код, подтвердите в браузере.</div>`
    );
  }
  // Публичный API: ключей нет by design, и «нужен ключ» здесь была бы ложью —
  // именно из-за неё OVH AI Endpoints выглядел сломанным (08.12.2026).
  if (p.auth && p.auth.kind === 'none') {
    return (
      `<div class="gw-kv"><span>Авторизация</span><b>без ключа (публичный API)</b></div>` +
      `<div class="gw-hint">Шлюз не отправляет заголовок Authorization: провайдер отвечает и без ключа. ` +
      `Переключение режима «ключи ↔ без ключа» ключи не удаляет.</div>`
    );
  }
  return '';
}

/**
 * Ключ в карточке: заданное имя видно рядом с маской
 * («имя — AQ.Ab8…»), безымянный — просто маска.
 */
function keyLine(p, k, cd, u) {
  const label = k.name
    ? `<span class="gw-val"><span class="gw-keyname">${esc(k.name)}</span> — ${esc(k.masked)}</span>`
    : `<span class="gw-val">${esc(k.masked)}</span>`;
  const badges = [
    k.is_active ? '' : '<span class="gw-badge gw-err">выключен</span>',
    cd ? `<span class="gw-badge gw-warn">пауза ${humanDuration(cd)}</span>` : '',
  ].join(' ');
  // Токены за UTC-сутки: «1,7К из 21,8К» (после кэша из всего). Подпись
  // строит сервер (`/api/usage.display.line`), чтобы дашборд не изобретал
  // своё округление.
  const usage = u && u.totals && u.totals.requests
    ? `<span class="gw-usage" data-usage-uid="${esc(k.uid)}" title="${esc(usageTitle(u))}">${esc(u.display.line)}</span>`
    : '';
  // Снимок квоты TokenHarbor — из серверного конфига (`keys[].quota`):
  // SSOT — `KeyRotation.quota`, дашборд ничего не кэширует.
  const quota = p.key_check === 'tokenharbor' ? tokenharborKeyQuotaHtml(k) : '';
  return (
    `<div class="gw-key ${k.is_active ? '' : 'gw-off'}" data-uid="${esc(k.uid)}">` +
    label +
    badges +
    usage +
    quota +
    `<span class="gw-spacer"></span>` +
    `<button class="gw-ghost gw-btn-key-reset" data-provider="${esc(p.id)}" data-key="${esc(k.uid)}"` +
    `${k.is_active && !cd ? ' hidden' : ''}>${k.is_active ? 'Снять паузу' : 'Включить'}</button>` +
    `<button class="gw-danger gw-btn-key-del" data-provider="${esc(p.id)}" data-key="${esc(k.uid)}">Удалить</button>` +
    `</div>`
  );
}

/**
 * Строка статусов проверки ключей (вывод кнопки «Проверить ключи»).
 * Представлена отдельной функцией: её и вызывает checkKeys, и сам блок
 * всегда лежит на своём месте в карточке.
 */
function checkResultsBlock(p) {
  return `<div class="gw-keys gw-check-results" id="check-results-${esc(p.id)}" hidden></div>`;
}

// ───────────────────── метрики скорости и стабильности ─────────────────────
//
// Источник — `GET /api/metrics` (история попыток на provider+model за
// последние 7 суток, см. src/metrics.rs). История лежит на диске и переживает
// перезапуск шлюза, поэтому все подписи говорят «за 7 суток», а не «с запуска
// ЧЧ:ММ» (окно RAM-кольца отменено владельцем 07.12.26).
//
// Правила честности (вердикт эксперта 01.12.26):
//  - 1..4 попыток — цифра ориентировочная: серая капсула и `~` в подписи;
//  - `is_dead` (токенов ноль, отказы есть, usage приходил) — честный `0/min`
//    красным: это факт, а не «мало данных»;
//  - `is_usage_unknown` / Kiro — `—`: скорость НЕИЗВЕСТНА, а не нулевая;
//  - отказы ключей (`key_fails`) — отдельная капсула: в `fail_rate` их нет
//    по построению (мёртвый ключ — свойство ключа, не канала);
//  - 404 «модель недоступна» (`model_unavailable`) в `fail_rate` ВХОДИТ
//    (требование владельца 07.12.26: ошибка конфигурации — тоже стабильность
//    модели), но в подписи называется отдельно, чтобы причина была видна.

/** Скорость в токенах/мин: `850/min`, `1,2К/min`, `14К/min`. */
function fmtSpeed(v) {
  if (v >= 10000) return `${Math.round(v / 1000)}К/min`;
  if (v >= 1000) return `${(v / 1000).toFixed(1).replace('.', ',')}К/min`;
  return `${Math.round(v)}/min`;
}

/** «За 7 суток (на диске)» — общая подпись окна метрик. */
function windowLabel() {
  const m = state.metrics;
  const days = m && typeof m.window_days === 'number' ? m.window_days : 7;
  return `за ${days} суток (на диске)`;
}

/** Подробности снимка — в тултип капсулы (видны при наведении). */
function metricsDetails(m) {
  const parts = [`попыток ${m.attempts}`];
  if (m.fails) parts.push(`отказов провайдера ${m.fails}`);
  if (m.key_fails) parts.push(`отказов ключей ${m.key_fails}`);
  if (m.cancelled) parts.push(`отменено ${m.cancelled}`);
  if (m.no_usage) parts.push(`без usage ${m.no_usage}`);
  if (m.model_unavailable) parts.push(`модель недоступна ${m.model_unavailable}`);
  if (m.fail_rate != null) parts.push(`доля отказов ${Math.round(m.fail_rate * 100)}%`);
  if (m.speed_gen_tok_min != null) parts.push(`генерация ${fmtSpeed(m.speed_gen_tok_min)}`);
  if (m.ttft_ms_med != null) parts.push(`TTFT ${m.ttft_ms_med} мс`);
  if (m.cache_hit_ratio != null) parts.push(`кэш ${Math.round(m.cache_hit_ratio * 100)}%`);
  return parts.join(', ');
}

function cap(cls, title, text) {
  return `<span class="gw-capsule ${cls}" title="${esc(title)}">${text}</span>`;
}

/**
 * Капсулы одной карточки. `null`-снимок — попыток за окно не было:
 * у обычного провайдера метрику прячем, у Kiro показываем честный прочерк
 * (его usage в ответах не приходит). Элемент обновляется на месте —
 * карточки при поллинге не перерисовываются.
 */
function renderMetricsCapsule(el, p, m) {
  if (!m) {
    if (p.protocol !== 'kiro') {
      el.hidden = true;
      el.innerHTML = '';
      return;
    }
    el.hidden = false;
    el.innerHTML = cap('gw-capsule--gray',
      'Kiro: usage в ответах не приходит — скорость неизвестна (это не ноль)',
      '⚡ —');
    return;
  }

  const head = `${windowLabel()}. `;
  const few = m.attempts < 5;
  const details = metricsDetails(m);
  const caps = [];

  if (m.is_dead) {
    caps.push(cap('gw-capsule--err',
      `${head}Токены не приходят ни в одной попытке при отказах — провайдер не работает. ${details}`,
      '⚡ 0/min'));
  } else if (m.speed_eff_tok_min != null) {
    caps.push(cap(few ? 'gw-capsule--gray' : '',
      `${head}${few ? `Мало данных (попыток ${m.attempts}) — цифра ориентировочная. ` : ''}` +
      `Эффективная скорость: completion-токены / (время ответа + ожидание). ${details}`,
      `⚡ ${few ? '~' : ''}${fmtSpeed(m.speed_eff_tok_min)}`));
  } else if (m.is_usage_unknown) {
    caps.push(cap('gw-capsule--gray',
      `${head}usage не приходит — скорость неизвестна (это не ноль). ${details}`,
      '⚡ —'));
  } else {
    caps.push(cap('gw-capsule--gray',
      `${head}Нет попыток, годных для расчёта скорости. ${details}`,
      '⚡ —'));
  }

  // 404 модели — такой же отказ в статистике, поэтому капсула учитывает и его:
  // иначе мёртвая модель с одним `model_unavailable` не получила бы метки.
  const modelUnavailable = m.model_unavailable || 0;
  const failures = (m.fails || 0) + modelUnavailable;
  if (failures > 0) {
    const red = (m.fail_rate ?? 0) >= 0.5;
    const what = modelUnavailable
      ? `Отказы: ${failures} из ${m.attempts}, из них модель недоступна (404) ${modelUnavailable}`
      : `Отказы провайдера: ${failures} из ${m.attempts}`;
    caps.push(cap(red ? 'gw-capsule--err' : 'gw-capsule--warn',
      `${head}${what}. ${details}`,
      `⚠ ${failures}/${m.attempts}`));
  }
  if (m.key_fails > 0) {
    caps.push(cap('gw-capsule--warn',
      `${head}Отказы ключей (мёртвые/исчерпанные) — в долю отказов провайдера не входят. ${details}`,
      `🔑 ${m.key_fails}`));
  }

  el.hidden = false;
  el.innerHTML = caps.join('');
}

/** Разложить последний снимок по карточкам (после рендера и по поллингу). */
export function applyMetrics() {
  if (!state.metrics || !state.config) return;
  const caption = $('#metrics-caption');
  if (caption) {
    caption.textContent = state.metrics ? `⚡ метрики: ${windowLabel()}` : '';
  }
  for (const p of state.config.providers || []) {
    const el = document.getElementById(`metrics-${p.id}`);
    if (el) renderMetricsCapsule(el, p, (state.metrics.providers || {})[p.id]);
  }
}

/** Перечитать `/api/metrics`. Отказ не критичен: капсулы просто не обновятся. */
export async function refreshMetrics() {
  try {
    state.metrics = await api('/api/metrics');
  } catch { return; }
  applyMetrics();
}

// ───────────────── токены по ключам за UTC-сутки (`/api/usage`) ─────────────────
//
// Метрики выше — скорость и стабильность за 7 суток (история на диске). Здесь —
// израсходованные токены из персистентной книги `token_usage.json`: она
// переживает перезапуск и отвечает на вопрос «влезает ли ключ в дневную
// квоту». Подпись `1,7К из 21,8К` строит сервер (`display.line`): первое —
// после кэша, второе — всего, включая кэш.

function usageProvider(providerId) {
  return (state.usage && state.usage.providers && state.usage.providers[providerId]) || null;
}

function usageFor(providerId, uid) {
  const p = usageProvider(providerId);
  return (p && (p.keys || []).find(k => k.uid === uid)) || null;
}

/** Тултип: из чего сложились цифры (сырые токены, отказы, лимит). */
function usageTitle(u) {
  const t = (u && u.totals) || {};
  const parts = [`запросов ${t.requests || 0}`];
  if (t.cached_tokens) parts.push(`из кэша ${t.cached_tokens}`);
  if (t.reasoning_tokens) parts.push(`reasoning ${t.reasoning_tokens}`);
  if (t.uncached_tokens != null) parts.push(`после кэша ${t.uncached_tokens}`);
  if (t.unknown_usage_requests) parts.push(`без usage ${t.unknown_usage_requests}`);
  if (t.failed_requests) parts.push(`отказов ${t.failed_requests}`);
  if (t.first_limit_hit_unix) {
    parts.push(`лимит в ${new Date(t.first_limit_hit_unix * 1000).toLocaleTimeString()}`);
  }
  return parts.join(', ');
}

/** Разложить снимок учёта по карточкам: итог провайдера и чип у каждого ключа.
 *
 * Обновляем на месте, а не перерисовываем карточки: поллинг не должен
 * сбрасывать сфокусированные поля и открытые модалки. */
export function applyUsage() {
  if (!state.usage || !state.config) return;
  const caption = $('#usage-caption');
  if (caption) {
    caption.textContent = `токены: UTC-сутки ${state.usage.today} · «после кэша из всего»`;
  }

  for (const el of $$('.gw-usage-total')) {
    const p = usageProvider(el.dataset.usageProvider);
    if (!p || !p.totals || !p.totals.requests) {
      el.textContent = 'нет запросов';
      el.removeAttribute('title');
      continue;
    }
    el.textContent = p.display.line;
    el.title = usageTitle(p);
  }

  for (const row of $$('.gw-key[data-uid]')) {
    const card = row.closest('.gw-card');
    const pid = card && card.dataset.provider;
    const u = pid ? usageFor(pid, row.dataset.uid) : null;
    let chip = row.querySelector('.gw-usage');
    if (!u || !u.totals || !u.totals.requests) {
      if (chip) chip.remove();
      continue;
    }
    if (!chip) {
      chip = document.createElement('span');
      chip.className = 'gw-usage';
      const spacer = row.querySelector('.gw-spacer');
      row.insertBefore(chip, spacer || null);
    }
    chip.textContent = u.display.line;
    chip.title = usageTitle(u);
  }
}

/** Перечитать `/api/usage`. Отказ не критичен: цифры просто не обновятся. */
export async function refreshUsage() {
  try {
    state.usage = await api('/api/usage?days=1');
  } catch { return; }
  applyUsage();
}

function providerCard(p, isFirst, isLast) {
  // Публичный режим — факт конфига, а не догадка: он меняет и бейдж, и состав
  // карточки (ключи у такого провайдера не используются вовсе).
  const keyless = Boolean(p.auth && p.auth.kind === 'none');
  // Капсула статуса — ОДНОВРЕМЕННО переключатель включённости (заявка владельца
  // 10.12.2026): чекбокс стоит левее слова внутри капсулы, отдельного
  // «включён» в шапке больше нет. Слово — состояние маршрутизации (routable),
  // чекбокс — is_enabled: выключенный провайдер показывает «выключен» с пустым
  // чекбоксом в той же капсуле, включённый-но-нерабочий — причину + галочку.
  const toggle =
    `<input type="checkbox" class="gw-prov-toggle" data-provider="${esc(p.id)}"` +
    `${p.is_enabled ? ' checked' : ''}` +
    ` title="Включён: провайдер участвует в маршрутизации">`;
  const status = p.routable
    ? `<label class="gw-badge gw-ok gw-prov-enable" title="Провайдер используется${p.is_enabled ? '' : ' (выключен — включить чекбоксом слева)'}">${toggle}используется</label>`
    : (!p.is_enabled
        ? `<label class="gw-badge gw-prov-enable" title="Провайдер выключен — включить чекбоксом слева">${toggle}выключен</label>`
        : (keyless
            ? `<label class="gw-badge gw-warn gw-prov-enable" title="Откройте «Модели» и нажмите «Обновить модели»">${toggle}откройте «Модели» и обновите модели</label>`
            : ((p.auth && p.auth.kind === 'o_auth')
                ? `<label class="gw-badge gw-warn gw-prov-enable" title="Войдите через OAuth">${toggle}войдите через OAuth</label>`
                : (!p.keys.length
                    ? `<label class="gw-badge gw-warn gw-prov-enable" title="Добавьте ключ">${toggle}нужен ключ</label>`
                    : (p.keys.some(k => k.is_active)
                        ? `<label class="gw-badge gw-warn gw-prov-enable" title="Откройте «Модели» и нажмите «Обновить модели»">${toggle}откройте «Модели» и обновите модели</label>`
                        : `<label class="gw-badge gw-err gw-prov-enable" title="Включите хотя бы один ключ">${toggle}все ключи выключены</label>`)))));
  const cooldownByKey = new Map(p.cooldowns.map(c => [c.uid, c.remaining_sec]));

  const keys = p.keys.map(k => keyLine(p, k, cooldownByKey.get(k.uid), usageFor(p.id, k.uid))).join('');
  // Ключи в публичном режиме не удалены (переключение их сохраняет) — молчать о
  // них нельзя: иначе «где мои ключи?» превращается в поиск по конфигу.
  const keysRow = keyless
    ? (p.keys.length
        ? `<div class="gw-kv"><span>Ключей</span><b>${p.keys.length} — не используются (публичный режим)</b></div>`
        : '')
    : `<div class="gw-kv"><span>Ключей</span><b>${p.keys.length} (активных ${p.keys.filter(k => k.is_active).length})</b></div>`;
  const keysBlock = keyless
    ? `<div class="gw-keys"><div class="gw-hint">Публичный API — ключи не нужны.</div></div>`
    : `<div class="gw-keys">${keys || '<div class="gw-hint">Ключей нет — добавьте хотя бы один.</div>'}</div>`;

  // Полный список моделей здесь НЕ рисуется (запрос владельца 02.12.2026):
  // он уже есть на вкладке «Модели», а в карточке провайдера достаточно
  // счётчика «Моделей: N» ниже. Дублирование съедало высоту плашки без пользы.

  // Релей — селект привязки (27.10.2026): «напрямую», «по умолчанию (… )» или
  // конкретный слот. «По умолчанию» — значение RELAY_ID_DEFAULT: сервер
  // резолвит его в активный слот на каждый запрос, поэтому смена дефолта на
  // вкладке «Релей» меняет маршрут провайдера без перепривязки (заявка
  // 10.12.2026). Воркер-слоты без URL показаны заблокированными: привязывать
  // к ним нечего, маршрут упал бы честной ошибкой «URL релея не задан».
  // Прокси-слот валиден по host:port — подпись показывает адрес, битый
  // блокируется. Опция дефолта заблокирована, пока активного слота нет:
  // выбирать нечего, а маршрут падал бы ошибкой «активного релея нет».
  const isDefault = p.relay_id === '__default__';
  const defaultLabel = !state.activeRelay
    ? 'по умолчанию (нет активного релея)'
    : state.activeRelayKind === 'combo'
      ? `по умолчанию (комбо: ${state.activeRelay})`
      : `по умолчанию (${state.activeRelay})`;
  const relayOptions = (state.relaySlots || [])
    .map(s => {
      const isProxy = s.kind === 'proxy';
      const ok = isProxy ? Boolean(s.host && s.port) : Boolean(s.url);
      const label = isProxy
        ? `${esc(s.id)} ${esc(s.host || '')}:${esc(String(s.port ?? ''))}`
        : `${esc(s.id)}${s.url ? '' : ' (нет URL)'}`;
      return `<option value="${esc(s.id)}" ${ok ? '' : 'disabled'}${
        p.relay_id === s.id ? ' selected' : ''}>${label}</option>`;
    })
    .join('');
  const comboOptions = (state.relayCombos || [])
    .map(c => `<option value="${esc(c.name)}"${
      p.relay_id === c.name ? ' selected' : ''}>${esc(c.name)}</option>`)
    .join('');
  const relayGroups =
    (relayOptions ? `<optgroup label="Релеи">${relayOptions}</optgroup>` : '') +
    (comboOptions ? `<optgroup label="Комбо релеев">${comboOptions}</optgroup>` : '');
  // Ссылка на уже удалённый слот/комбо остаётся помеченной записью: без неё
  // селект молча показывал бы «напрямую» при фактическом relay_id.
  const knownRelay = p.relay_id === '__default__' ||
    (state.relaySlots || []).some(s => s.id === p.relay_id) ||
    (state.relayCombos || []).some(c => c.name === p.relay_id);
  const missingRelay = p.relay_id && !knownRelay
    ? `<option value="${esc(p.relay_id)}" disabled selected>${esc(p.relay_id)} (удалён)</option>`
    : '';
  const relaySelect =
    `<label class="gw-inline">релей ` +
    `<select class="gw-prov-relay" data-provider="${esc(p.id)}">` +
    `<option value="" ${!p.relay_id ? 'selected' : ''}>напрямую</option>` +
    `<option value="__default__" ${state.activeRelay ? '' : 'disabled'}${isDefault ? ' selected' : ''}>${esc(defaultLabel)}</option>` +
    missingRelay + relayGroups +
    `</select></label>`;

  // Кнопка «Проверить ключи» — по `key_check` (род проверки решает бэкенд,
  // дашборд не дублирует эвристику по host'у). Без активных ключей
  // проверять нечего — кнопка заблокирована. У TokenHarbor та же кнопка
  // показывает остаток бесплатной квоты, поэтому подпись тултипа иная.
  const checkTitle = p.key_check === 'tokenharbor'
    ? 'Остаток бесплатной квоты и время до сброса'
    : p.key_check === 'sandbase'
      ? 'Сколько free-запросов сделано за сегодня (UTC) и сколько осталось'
      : p.key_check === 'infron'
        ? 'Баланс аккаунта (гейт ≥ $5 для :free) и оценка остатка дневных запросов через шлюз'
        : 'Проверить ключи';
  const checkKeysBtn = p.key_check && !keyless
    ? `<button class="gw-ghost gw-btn-keys-check" data-provider="${esc(p.id)}"` +
      ` data-kind="${esc(p.key_check)}" title="${esc(checkTitle)}"` +
      `${p.keys.length ? '' : ' disabled'}>Проверить ключи</button>`
    : '';

  // Режим ключей — только при ≥2 ключах: при одном различие не наблюдаемо.
  // `fill_first` — по очереди до лимита токенов, `equal_distribution` — сессия
  // закрепляется за ключом, нагрузка распределяется по RPM (Q5 эксперта),
  // `nearest_reset` — каждый запрос берёт ключ с ближайшим сбросом квоты
  // (TokenHarbor; компаратор в `core::keys`, 03-ответ спеца).
  const keyModeSelect = !keyless && p.keys.length >= 2
    ? `<label class="gw-inline">ключи ` +
      `<select class="gw-prov-key-mode" data-provider="${esc(p.id)}">` +
      `<option value="fill_first"${p.key_mode === 'fill_first' ? ' selected' : ''}>по очереди (лимит токенов)</option>` +
      `<option value="equal_distribution"${p.key_mode === 'equal_distribution' ? ' selected' : ''}>равномерно по сессиям (RPM)</option>` +
      `<option value="nearest_reset"${p.key_mode === 'nearest_reset' ? ' selected' : ''}>по ближайшему сбросу квоты</option>` +
      `</select></label>`
    : '';

  // Переключение режима авторизации: у публичного провайдера ключи не работают,
  // у обычного они нужны. Ключи при переключении сохраняются (сервер их не
  // удаляет), поэтому это безопасная операция — но не молчаливая: confirmAction
  // показывает, что именно изменится.
  const authModeBtn =
    `<button class="gw-ghost gw-btn-auth-mode" data-provider="${esc(p.id)}"` +
    ` title="${keyless
      ? 'Провайдер начнёт ходить с ключом из списка: без ключей он станет неработоспособным'
      : 'Публичный API: шлюз перестанет отправлять заголовок Authorization'}">` +
    `${keyless ? 'Включить ключи' : 'Без ключа (публичный API)'}</button>`;

  return (
    `<div class="gw-card ${p.is_enabled ? '' : 'gw-off'}" data-provider="${esc(p.id)}">` +
    `<div class="gw-card-head">` +
    `<span class="gw-name">${esc(p.name)}</span>` +
    `<span class="gw-id">${esc(p.id)}</span>` +
    protocolBadge(p) +
    status +
    `<span class="gw-move">` +
    `<button class="gw-ghost gw-btn-move" data-provider="${esc(p.id)}" data-direction="up"` +
    ` title="Переставить выше"${isFirst ? ' disabled' : ''}>↑</button>` +
    `<button class="gw-ghost gw-btn-move" data-provider="${esc(p.id)}" data-direction="down"` +
    ` title="Переставить ниже"${isLast ? ' disabled' : ''}>↓</button>` +
    `</span>` +
    `<span class="gw-spacer"></span>` +
    relaySelect +
    `</div>` +
    `<div class="gw-metrics" id="metrics-${esc(p.id)}" hidden></div>` +
    `<div class="gw-kv"><span>Адрес</span><b class="gw-break">${esc(p.base_url)}</b></div>` +
    authBlock(p) +
    `<div class="gw-kv"><span>Моделей</span><b>${p.models_count}</b></div>` +
    keysRow +
    `<div class="gw-kv"><span>Токены за сегодня</span>` +
    `<b class="gw-usage-total" data-usage-provider="${esc(p.id)}">—</b></div>` +
    keyModeSelect +
    `<div class="gw-row">` +
    `<button class="gw-ghost gw-btn-prov-edit" data-provider="${esc(p.id)}"` +
    ` title="Изменить название и базовый URL провайдера">Изменить</button>` +
    `<button class="gw-ghost gw-btn-models-open" data-provider="${esc(p.id)}"` +
    ` title="Список моделей провайдера: видимость в чате, поиск, проверки, обновление списка">Модели</button>` +
    `<button class="gw-ghost gw-btn-test" data-provider="${esc(p.id)}">Проверить связь</button>` +
    checkKeysBtn +
    authModeBtn +
    // «Добавить ключ» у публичного провайдера бессмысленна: ключи не
    // отправляются — кнопка вела бы к ключу, который молча ничего не делает.
    (keyless
      ? ''
      : `<button class="gw-ghost gw-btn-keys-add" data-provider="${esc(p.id)}">Добавить ключ</button>`) +
    `<button class="gw-danger gw-btn-prov-del" data-provider="${esc(p.id)}">Удалить провайдера</button>` +
    `</div>` +
    keysBlock +
    checkResultsBlock(p) +
    `</div>`
  );
}

export function renderProviders() {
  const list = $('#providers-list');
  const problems = (state.config.problems || []).length
    ? `<div class="gw-card gw-problems"><h3>Проблемы конфигурации</h3>` +
      state.config.problems.map(p => `<div class="gw-hint">• ${esc(p)}</div>`).join('') + `</div>`
    : '';
  const body = state.config.providers.length
    ? state.config.providers
        .map((p, i, arr) => providerCard(p, i === 0, i === arr.length - 1))
        .join('')
    : `<div class="gw-empty">Провайдеров пока нет.<br>` +
      `Нажмите «Добавить провайдера», выберите сервис из каталога, вставьте API-ключ ` +
      `и откройте его «Модели» — там кнопка «Обновить модели».</div>`;
  list.innerHTML = problems + body;
  bindProviderButtons();
  // Капсулы метрик — после вставки карточек: снимок мог прийти раньше
  // рендера (поллинг стартовал до refreshAll), а `renderProviders`
  // пересоздаёт DOM и обязан вернуть капсулы на место.
  applyMetrics();
  // Учёт токенов — та же причина: снимок мог прийти до рендера карточек.
  applyUsage();
  // Снимки проверок квоты — после карточек: renderProviders пересоздаёт DOM,
  // и без восстановления плашки исчезали бы после любой перезагрузки/патча.
  restoreQuotaChecks();
}

function bindProviderButtons() {
  $$('.gw-prov-toggle').forEach(el => el.addEventListener('change', () =>
    patchProvider(el.dataset.provider, { is_enabled: el.checked })));
  // Привязка релея: пустое значение — «напрямую» (null), непустое — id слота.
  $$('.gw-prov-relay').forEach(el => el.addEventListener('change', () =>
    patchProvider(el.dataset.provider, { relay_id: el.value === '' ? null : el.value })));
  // Режим ключей: fill_first ↔ equal_distribution ↔ nearest_reset (пишет в конфиг провайдера).
  $$('.gw-prov-key-mode').forEach(el => el.addEventListener('change', () =>
    patchProvider(el.dataset.provider, { key_mode: el.value })));

  $$('.gw-btn-prov-edit').forEach(el => el.addEventListener('click', () => openProviderEditModal(el.dataset.provider)));
  $$('.gw-btn-models-open').forEach(el => el.addEventListener('click', () => openModelsModal(el.dataset.provider)));
  $$('.gw-btn-move').forEach(el => el.addEventListener('click', () => void moveProvider(el)));
  $$('.gw-btn-test').forEach(el => el.addEventListener('click', () => testProvider(el)));
  $$('.gw-btn-keys-check').forEach(el => el.addEventListener('click', () => {
    // OpenRouter и TokenHarbor проверяются сразу без модалки: эндпоинт
    // ключевой, моделей выбирать не из чего; Gemini открывает выбор моделей.
    if (el.dataset.kind === 'openrouter') runOpenRouterCheck(el.dataset.provider);
    else if (el.dataset.kind === 'tokenharbor') runTokenHarborCheck(el.dataset.provider);
    else if (el.dataset.kind === 'sandbase') runSandBaseCheck(el.dataset.provider);
    else if (el.dataset.kind === 'infron') runInfronCheck(el.dataset.provider);
    else openCheckKeysModal(el.dataset.provider);
  }));
  $$('.gw-btn-prov-del').forEach(el => el.addEventListener('click', () => deleteProvider(el)));
  $$('.gw-btn-key-del').forEach(el => el.addEventListener('click', () => deleteKey(el)));
  $$('.gw-btn-key-reset').forEach(el => el.addEventListener('click', () => resetKey(el)));
  $$('.gw-btn-oauth-start').forEach(el => el.addEventListener('click', () => startOAuth(el)));
  $$('.gw-btn-oauth-drop').forEach(el => el.addEventListener('click', () => dropOAuth(el)));
  $$('.gw-btn-auth-mode').forEach(el => el.addEventListener('click', () => void switchAuthMode(el)));
  $$('.gw-btn-keys-add').forEach(el => el.addEventListener('click', () => openKeysModal(el.dataset.provider)));
}

/** Сменить режим авторизации провайдера: `api_keys` ↔ `none` (публичный API).
 *
 *  Ключи при переключении НЕ удаляются (сервер их сохраняет), поэтому операция
 *  обратима — но не молчалива: тексты подтверждения называют и последствие
 *  (провайдер начнёт/перестанет отправлять Authorization), и судьбу ключей. */
async function switchAuthMode(btn) {
  const id = btn.dataset.provider;
  const p = (state.config.providers || []).find(x => x.id === id);
  if (!p) return;
  const toKeyless = !(p.auth && p.auth.kind === 'none');
  const keysNote = p.keys.length
    ? `Ключи (${p.keys.length}) не удаляются — они останутся в конфиге и снова заработают, если вернуть режим ключей.`
    : 'Ключей у провайдера нет.';
  const ok = await confirmAction({
    title: toKeyless
      ? `Перевести «${p.name}» в публичный режим?`
      : `Включить ключи у «${p.name}»?`,
    body: toKeyless
      ? `Шлюз перестанет отправлять заголовок Authorization: провайдер должен отвечать и без ключа. ${keysNote}`
      : `Шлюз снова начнёт отправлять Authorization выбранным ключом. ${keysNote}`,
    confirmText: toKeyless ? 'Без ключа' : 'Включить ключи',
  });
  if (!ok) return;
  await patchProvider(id, { auth_kind: toKeyless ? 'none' : 'api_keys' });
}

/** Переставить провайдера выше/ниже. Порядок хранится в конфиге (Vec), поэтому
 *  после ответа перечитываем конфиг целиком — локальная перестановка была бы
 *  вторым источником правды. */
async function moveProvider(btn) {
  const id = btn.dataset.provider;
  busy(btn, true);
  try {
    await api(`/api/providers/${encodeURIComponent(id)}/move`, {
      method: 'POST',
      body: JSON.stringify({ direction: btn.dataset.direction }),
    });
    await refreshAll();
  } catch (e) { fail('Не удалось переставить провайдера', e); }
  finally { busy(btn, false); }
}

async function patchProvider(id, patch) {
  try {
    await api(`/api/providers/${encodeURIComponent(id)}`, {
      method: 'PATCH',
      body: JSON.stringify(patch),
    });
    await refreshAll();
    notifyHost('provider-patched');
  } catch (e) { fail('Не удалось сохранить', e); }
}

async function testProvider(btn) {
  const id = btn.dataset.provider;
  busy(btn, true);
  try {
    const r = await api(`/api/providers/${encodeURIComponent(id)}/test`, { method: 'POST' });
    toast(`Связь есть: ${r.latency_ms} мс, моделей ${r.models_count}${r.via_relay ? ' (через релей)' : ''}`);
  } catch (e) { fail('Проверка не удалась', e); }
  finally { busy(btn, false); }
}

// ─────────────────────── проверка Gemini-ключей ───────────────────────

/**
 * Клик «Проверить ключи» открывает модалку выбора моделей (запрос 25.10.2026):
 * остаток лимитов зависит от модели, поэтому модель выбирает пользователь.
 * Предвыбран первый `gemini…`; пустой список моделей — подсказка про
 * «Обновить модели» в модалке «Модели» и запасную модель бэкенда.
 */
let checkKeysFor = null;

function openCheckKeysModal(providerId) {
  const p = state.config.providers.find(x => x.id === providerId);
  if (!p) return;
  checkKeysFor = providerId;
  $('#checkkeys-provider').textContent = ` — ${p.name}`;
  const box = $('#checkkeys-models');
  if (p.models.length) {
    const first = p.models.find(m => String(m).startsWith('gemini')) || p.models[0];
    const shown = p.models.slice(0, 40);
    box.innerHTML = shown.map(m =>
      `<label class="gw-inline"><input type="checkbox" class="gw-checkkeys-model"` +
      ` value="${esc(m)}"${m === first ? ' checked' : ''}> ${esc(m)}</label>`
    ).join('') +
    (p.models.length > shown.length
      ? `<div class="gw-hint">…и ещё ${p.models.length - shown.length} — самые первые в списке</div>`
      : '');
  } else {
    box.innerHTML = '<div class="gw-hint">Список моделей пуст — закройте окно и нажмите ' +
      '«Обновить модели» в модалке «Модели» этого провайдера. Иначе проверка пойдёт по запасной модели бэкенда.</div>';
  }
  $('#checkkeys-modal').hidden = false;
}

function closeCheckKeysModal() {
  $('#checkkeys-modal').hidden = true;
  checkKeysFor = null;
}

/** Бейдж вердикта ключа (общий для строк проверки и инлайн-плашек). */
function checkBadge(verdict) {
  return verdict === 'valid'
    ? '<span class="gw-badge gw-ok">валиден</span>'
    : verdict === 'invalid'
      ? '<span class="gw-badge gw-err">невалиден</span>'
      : verdict === 'valid_limited'
        ? '<span class="gw-badge gw-warn">в лимите</span>'
        : '<span class="gw-badge gw-warn">неизвестно</span>';
}

/** Бейдж вердикта и строка результата (общие для всех секций моделей). */
function checkRowHtml(x) {
  const badge = checkBadge(x.verdict);
  const label = x.name ? `${esc(x.name)} — ${esc(x.masked)}` : esc(x.masked);
  return `<div class="gw-key"><span class="gw-val">${label}</span>${badge}</div>` +
    (x.detail ? `<div class="gw-hint gw-check-detail">${esc(x.detail)}</div>` : '');
}

/**
 * Проверить ключи по выбранным моделям (`:countTokens`, лимит генерации
 * не расходуется). Конфиг от проверки не меняется — refreshAll не нужен;
 * результат группируется по моделям в блоке `gw-check-results` карточки.
 */
async function runCheckKeys() {
  if (!checkKeysFor) return;
  const id = checkKeysFor;
  const models = $$('.gw-checkkeys-model').filter(el => el.checked).map(el => el.value);
  closeCheckKeysModal();

  const out = $(`#check-results-${CSS.escape(id)}`);
  const btn = document.querySelector(`.gw-btn-keys-check[data-provider="${CSS.escape(id)}"]`);
  busy(btn, true);
  if (out) {
    out.hidden = false;
    out.innerHTML = '<div class="gw-hint">проверяем ключи…</div>';
  }
  try {
    const body = models.length ? JSON.stringify({ models }) : undefined;
    const r = await api(`/api/providers/${encodeURIComponent(id)}/keys/check`, { method: 'POST', body });
    const nValid = r.results.filter(x => x.verdict === 'valid').length;
    const nLimited = r.results.filter(x => x.verdict === 'valid_limited').length;
    const nBad = r.results.filter(x => x.verdict === 'invalid').length;
    const nUnknown = r.results.filter(x => x.verdict === 'unknown').length;
    if (out) {
      // Секции по моделям в порядке ответа бэкенда.
      const byModel = new Map();
      r.results.forEach((x) => {
        if (!byModel.has(x.model)) byModel.set(x.model, []);
        byModel.get(x.model).push(x);
      });
      out.innerHTML = [...byModel.entries()].map(([model, rows]) =>
        `<div class="gw-check-model-title">${esc(model)}</div>` +
        rows.map(checkRowHtml).join('')
      ).join('') || '<div class="gw-hint">Проверять было нечего — активных ключей нет.</div>';
    }
    toast(
      `Проверка ключей (${r.models.length} ${plural(r.models.length, 'модель', 'модели', 'моделей')}): ` +
      `валидных ${nValid}, невалидных ${nBad}, в лимите ${nLimited}, неизвестно ${nUnknown}` +
      `${r.via_relay ? ' (через релей)' : ''}`,
      (nValid + nLimited) === r.results.length ? 'ok' : 'err',
    );
  } catch (e) {
    fail('Проверка ключей не удалась', e);
    if (out) { out.innerHTML = ''; out.hidden = true; }
  } finally { busy(btn, false); }
}

// ─────────────────────── проверка ключей OpenRouter ───────────────────────

/** Стр результата одного ключа OpenRouter: вердикт + тир + $-расход + лимит. */
function openrouterRowHtml(x, freeUsage) {
  const base = checkRowHtml(x);
  const i = x.openrouter;
  if (!i) return base;
  const tier = i.is_free_tier === true ? 'free' : i.is_free_tier === false ? 'paid' : 'тир неизвестен';
  const money = v => (v == null ? '—' : `$${Number(v)}`);
  const parts = [tier];
  if (i.usage_daily != null) parts.push(`${money(i.usage_daily)} потрачено сегодня`);
  else if (i.usage != null) parts.push(`${money(i.usage)} потрачено всего`);
  if (i.limit != null) {
    parts.push(
      `осталось ${money(i.limit_remaining)} из ${money(i.limit)}` +
      (i.limit_reset ? ` (сброс: ${esc(i.limit_reset)})` : ''),
    );
  }
  const q = i.free_model_daily_requests;
  if (q) {
    parts.push(`осталось ${q.remaining} из ${q.limit} :free-запросов` +
      (freeUsage ? ` (сброс 00:00 UTC ${esc(nextUtcDay(freeUsage.ymd))})` : ''));
  }
  return base + `<div class="gw-hint gw-check-detail">${parts.join(' · ')}</div>`;
}

/**
 * Инлайн-плашка остатка :free-квоты OpenRouter для строки ключа (справа, как
 * у TokenHarbor/SandBase/Infron). Ширина полосы — остаток, подпись всегда
 * начинается со слова «осталось».
 */
function openrouterInlineHtml(x, freeUsage) {
  const i = x.openrouter;
  const q = i && i.free_model_daily_requests;
  if (!q) return '';
  const remaining = Math.max(0, Number(q.remaining) || 0);
  const limit = Math.max(0, Number(q.limit) || 0);
  const tier = i.is_free_tier === true ? 'free' : i.is_free_tier === false ? 'paid' : 'тир неизвестен';
  const money = v => (v == null ? '—' : `$${Number(v)}`);
  const tip = [
    `Бесплатные запросы OpenRouter за сегодня (UTC): осталось ${remaining} из ${limit}`,
    `тир ${tier}`,
    i.usage_daily != null ? `потрачено сегодня ${money(i.usage_daily)}` : '',
    i.usage != null ? `потрачено всего ${money(i.usage)}` : '',
    freeUsage ? `сброс 00:00 UTC ${nextUtcDay(freeUsage.ymd)}` : '',
  ].filter(Boolean).join('. ');
  return quotaMeterHtml({
    remaining,
    limit,
    label: `осталось ${remaining} из ${limit}`,
    title: tip,
    exhausted: remaining === 0 && limit > 0,
  });
}

/** Нарисовать результат проверки OpenRouter — свежий или из кэша. */
function applyOpenRouterResult(id, r, at) {
  const out = $(`#check-results-${CSS.escape(id)}`);
  const card = document.querySelector(`.gw-card[data-provider="${CSS.escape(id)}"]`);
  const byUid = new Map(r.results.map(x => [x.uid, x]));
  let placed = 0;
  if (card) {
    card.querySelectorAll('.gw-key[data-uid]').forEach((row) => {
      const x = byUid.get(row.dataset.uid);
      if (!x) return;
      const node = setInlineQuota(row, openrouterInlineHtml(x, r.free_usage));
      if (node) placed += 1;
    });
  }
  if (out) {
    out.hidden = false;
    const orphans = r.results.filter(x => !placed || !card
      || !card.querySelector(`.gw-key[data-uid="${CSS.escape(x.uid)}"]`));
    const fu = r.free_usage;
    const resetNote = fu ? ` Сброс квоты :free — 00:00 UTC ${esc(nextUtcDay(fu.ymd))}.` : '';
    out.innerHTML =
      `<div class="gw-row"><span class="gw-hint">Квота бесплатных запросов OpenRouter — ` +
      `аккаунтная (у ключей одного аккаунта совпадает), показана справа в строках ключей.` +
      `${resetNote} Проверено в ${esc(checkTime(at))}.</span>` +
      `<span class="gw-spacer"></span>` +
      `<button class="gw-ghost gw-btn-or-refresh" data-provider="${esc(id)}">Обновить</button></div>` +
      (r.results.length ? '' : '<div class="gw-hint">Проверять было нечего — активных ключей нет.</div>') +
      orphans.map(x => openrouterRowHtml(x, r.free_usage)).join('');
    const rb = out.querySelector('.gw-btn-or-refresh');
    if (rb) rb.addEventListener('click', () => void runOpenRouterCheck(id));
  }
  return placed;
}

/**
 * Дата СЛЕДУЮЩИХ суток UTC по `ymd` окна квоты (`2026-12-09` → `2026-12-10`).
 * Счётчик `free_model_daily_requests` живёт в окне текущих UTC-суток, значит
 * ближайший сброс — 00:00 UTC следующей даты. Печатать рядом со словом «сброс»
 * дату самого окна (как было) — враньё: читается как «сброс уже прошёл».
 * Неразобранную дату возвращаем как есть, а не «Invalid Date».
 */
function nextUtcDay(ymd) {
  const m = /^(\d{4})-(\d{2})-(\d{2})$/.exec(String(ymd || ''));
  if (!m) return String(ymd || '');
  const d = new Date(Date.UTC(Number(m[1]), Number(m[2]) - 1, Number(m[3]) + 1));
  return d.toISOString().slice(0, 10);
}

/**
 * Проверить ключи OpenRouter (`GET /key`, лимит генерации не расходуется) —
 * сразу POST без тела: эндпоинт ключевой, моделей выбирать не из чего.
 * Результаты + строка сводки счётчика бесплатных запросов.
 */
async function runOpenRouterCheck(id) {
  const out = $(`#check-results-${CSS.escape(id)}`);
  const btn = document.querySelector(`.gw-btn-keys-check[data-provider="${CSS.escape(id)}"]`);
  busy(btn, true);
  if (out) {
    out.hidden = false;
    out.innerHTML = '<div class="gw-hint">проверяем ключ…</div>';
  }
  try {
    const r = await api(`/api/providers/${encodeURIComponent(id)}/keys/check`, { method: 'POST' });
    applyOpenRouterResult(id, r, Date.now());
    saveCheckCache(id, 'openrouter', r);
    const nValid = r.results.filter(x => x.verdict === 'valid').length;
    const nLimited = r.results.filter(x => x.verdict === 'valid_limited').length;
    const nBad = r.results.filter(x => x.verdict === 'invalid').length;
    const nUnknown = r.results.filter(x => x.verdict === 'unknown').length;
    toast(
      `Проверка ключей (${r.results.length} ${plural(r.results.length, 'ключ', 'ключа', 'ключей')}): ` +
      `валидных ${nValid}, невалидных ${nBad}, в лимите ${nLimited}, неизвестно ${nUnknown}` +
      `${r.via_relay ? ' (через релей)' : ''}`,
      (nValid + nLimited) === r.results.length ? 'ok' : 'err',
    );
  } catch (e) {
    fail('Проверка ключей не удалась', e);
    if (out) { out.innerHTML = ''; out.hidden = true; }
  } finally { busy(btn, false); }
}

// ──────────────────── остаток квоты ключей TokenHarbor ────────────────────
//
// Платформа отдаёт `GET /api/cli/free-tier` (см. бэкенд tokenharbor_check.rs):
// только проценты (used_pct) и ISO-время сброса окна. Главная величина для
// пользователя — обратный отсчёт до возврата квоты, поэтому он идёт ПЕРВОЙ
// строкой, а полоса used_pct — вторично. Квота аккаунтная: у нескольких
// ключей одного аккаунта блок одинаков (не суммируем — свойство платформы).

/** «2 дн 5 ч» из миллисекунд. Логика — как в `format_time_left_from` бэкенда. */
function fmtTimeLeft(ms) {
  if (ms <= 0) return 'сброс наступил';
  const secs = Math.floor(ms / 1000);
  const days = Math.floor(secs / 86400);
  const hours = Math.floor((secs % 86400) / 3600);
  const mins = Math.floor((secs % 3600) / 60);
  if (days > 0) return `${days} дн ${hours} ч`;
  if (hours > 0) return `${hours} ч ${mins} мин`;
  // Хотя бы минута: «0 мин» при оставшихся секундах читается как «сброшено».
  return `${Math.max(mins, 1)} мин`;
}

// ── SSOT полосы остатка квоты (все провайдеры) ───────────────────────────
//
// Владелец 21.12.26: везде показываем, сколько ОСТАЛОСЬ, а не сколько
// потрачено; зелёная полоса — «заряд батареи» (ширина = остаток/лимит),
// подпись явно содержит слово «осталось». Все четыре рендера (TokenHarbor,
// SandBase, Infron, OpenRouter) обязаны идти только через этот хелпер —
// иначе семантика снова разъедется.

/** Единый рендер: ширина полосы и подпись считаются ТОЛЬКО от remaining/limit. */
function quotaMeterHtml(opts) {
  const lim = Math.max(0, Number(opts.limit) || 0);
  const rem = Math.max(0, Math.min(lim, Number(opts.remaining) || 0));
  const pct = lim > 0 ? Math.round((rem * 100) / lim) : 0;
  const exhausted = !!opts.exhausted;
  const label = opts.label || `осталось ${rem} из ${lim}`;
  return `<span class="gw-quota-inline" title="${esc(opts.title || label)}">` +
    (opts.prefixHtml || '') +
    `<span class="gw-quota-bar${exhausted ? ' gw-quota-bar--err' : ''}">` +
    `<span class="gw-quota-fill${exhausted ? ' gw-quota-fill--err' : ''}"` +
    ` style="width:${pct}%"></span></span>` +
    `<span class="gw-quota-text${exhausted ? ' gw-quota-text--err' : ''}">${esc(label)}</span>` +
    (opts.countdownHtml || '') +
    `</span>`;
}

/** Отсчёт до сброса окна от серверного среза (`reset_at − server_now`). */
function quotaCountdownHtml(resetAt, serverNow, exhausted, idleText) {
  const resetMs = resetAt ? Date.parse(resetAt) : NaN;
  const nowMs = serverNow ? Date.parse(serverNow) : NaN;
  if (!Number.isFinite(resetMs) || !Number.isFinite(nowMs)) {
    return `<span class="gw-quota-countdown gw-quota-countdown--idle">` +
      `${esc(idleText || 'время сброса неизвестно')}</span>`;
  }
  const deadline = Date.now() + Math.max(0, resetMs - nowMs);
  return `<span class="gw-quota-countdown${exhausted ? ' gw-quota-countdown--err' : ''}"` +
    ` data-deadline="${deadline}">до сброса ${esc(fmtTimeLeft(deadline - Date.now()))}</span>`;
}

/** Вставить/заменить инлайн-плашку квоты справа в строке ключа (до распорки). */
function setInlineQuota(row, html) {
  if (!row) return null;
  row.querySelectorAll('.gw-quota-inline').forEach((n) => n.remove());
  if (!html) return null;
  const holder = document.createElement('span');
  holder.innerHTML = html;
  const node = holder.firstElementChild;
  if (!node) return null;
  row.insertBefore(node, row.querySelector('.gw-spacer') || null);
  return node;
}

// ── снимок последней проверки: пережить перезагрузку страницы ──────────────
//
// Плашки квоты живут только в DOM строк ключей. Страницу дашборда может
// перезагрузить не только F5: хост перезагружает iframe по событию
// `running:true`, повторный клик «Web UI» открывает тот же URL заново, а
// `markOffline()` (utils.js) делает location.reload() после кратковременного
// сетевого отказа. Любая из этих перезагрузок стирала показанную квоту, хотя
// снимок ещё актуален. Держим последний ответ `/keys/check` в sessionStorage
// (живёт вкладку, умирает с окном) и возвращаем его при рендере карточек.
//
// Это именно снимок: рядом с заголовком пишем время проверки, а источником
// правды для конфигурации остаётся REST API. Слишком старый снимок (TTL) не
// показываем — за это время данные заведомо устарели.
const CHECK_CACHE_PREFIX = 'gw.keys-check.';
const CHECK_CACHE_TTL_MS = 6 * 60 * 60 * 1000;

function checkCacheKey(providerId) {
  return `${CHECK_CACHE_PREFIX}${providerId}`;
}

function saveCheckCache(providerId, kind, data) {
  try {
    sessionStorage.setItem(checkCacheKey(providerId), JSON.stringify({
      at: Date.now(), kind, data,
    }));
  } catch { /* приватный режим/переполнение: просто не переживём reload */ }
}

function loadCheckCache(providerId) {
  try {
    const raw = sessionStorage.getItem(checkCacheKey(providerId));
    if (!raw) return null;
    const c = JSON.parse(raw);
    if (!c || !c.kind || !c.data || !Array.isArray(c.data.results)) return null;
    if (!Number.isFinite(c.at) || Date.now() - c.at > CHECK_CACHE_TTL_MS) {
      sessionStorage.removeItem(checkCacheKey(providerId));
      return null;
    }
    return c;
  } catch { return null; }
}

function dropCheckCache(providerId) {
  try { sessionStorage.removeItem(checkCacheKey(providerId)); } catch { /* ignore */ }
}

/** Время снимка «ЧЧ:ММ» — подпись к плашкам, чтобы данные не выглядели свежими. */
function checkTime(at) {
  const d = new Date(at);
  const hh = String(d.getHours()).padStart(2, '0');
  const mm = String(d.getMinutes()).padStart(2, '0');
  return `${hh}:${mm}`;
}

/**
 * Сдвинуть серверный срез снимка на возраст кэша: countdown считается как
 * `reset_at − server_now`, и без сдвига после перезагрузки он показывал бы
 * столько же, сколько в момент проверки, то есть врал бы в большую сторону.
 */
function shiftSnapshot(x, at) {
  const elapsed = Math.max(0, Date.now() - at);
  if (elapsed < 1000) return;
  for (const q of [x.allowance, x.sandbase_quota, x.infron_quota]) {
    if (!q || !q.server_now) continue;
    const t = Date.parse(q.server_now);
    if (Number.isFinite(t)) q.server_now = new Date(t + elapsed).toISOString();
  }
}

/**
 * Инлайн-плашка одного ключа: полоса used_pct + остаток % + отсчёт до сброса.
 * Вставляется ПРЯМО В СТРОКУ КЛЮЧА, справа от имени/маски, — второй
 * вертикали под ключами не появляется.
 *
 * Отсчёт тикает от **серверного** среза: `deadline = «локальное сейчас» +
 * (reset_at − server_now)`. Так расхождение часов машины и платформы не
 * сдвигает цифру.
 *
 * Квоты в ответе нет (401/мусор/сеть) — рисуем вердикт и причину текстом:
 * пустое место вместо объяснения было бы хуже ошибки.
 */
function tokenharborInlineHtml(x) {
  const a = x.allowance;
  if (!a) {
    const why = x.detail ? `: ${esc(x.detail)}` : '';
    return `<span class="gw-quota-inline">` + checkBadge(x.verdict) +
      `<span class="gw-th-note">квота не прочитана${why}</span></span>`;
  }
  const remaining = Math.max(0, Math.min(100, Number(a.remaining_pct) || 0));
  const used = Math.max(0, Math.min(100, Number(a.used_pct) || 0));
  const title = `бесплатная квота TokenHarbor: осталось ${remaining}% из 100%`
    + (a.models && a.models.length ? `, :free моделей ${a.models.length}` : '')
    + (a.models_enabled ? '' : ', :free-модели на аккаунте выключены');
  return quotaMeterHtml({
    remaining,
    limit: 100,
    label: `осталось ${remaining}% из 100%`,
    title,
    exhausted: !!a.exhausted,
    countdownHtml: quotaCountdownHtml(
      a.activated ? a.reset_at : null,
      a.server_now,
      !!a.exhausted,
      'окно квоты ещё не начато',
    ),
  });
}

/** Единый тикер отсчётов: пересчёт раз в 30 с от локальных часов. */
let thTicker = null;
function startThTicker() {
  if (thTicker) return;
    thTicker = setInterval(() => {
    $$('.gw-quota-countdown[data-deadline]').forEach((el) => {
      const deadline = Number(el.dataset.deadline);
      if (!Number.isFinite(deadline)) return;
      el.textContent = `до сброса ${fmtTimeLeft(deadline - Date.now())}`;
    });
  }, 30000);
}

/** Возраст снимка по observed_at: «только что», «5 мин назад», «2 ч назад». */
function checkAge(at) {
  const ms = Date.parse(at);
  if (!Number.isFinite(ms)) return 'время неизвестно';
  const age = Math.max(0, Date.now() - ms);
  if (age < 60000) return 'только что';
  const mins = Math.floor(age / 60000);
  if (mins < 60) return `${mins} мин назад`;
  const hours = Math.floor(mins / 60);
  if (hours < 24) return `${hours} ч назад`;
  return `${Math.floor(hours / 24)} дн назад`;
}

/**
 * Инлайн-плашка ключа TokenHarbor по СЕРВЕРНОМУ снимку
 * (`provider.keys[i].quota`, SSOT — `KeyRotation.quota`):
 * `{reset_at, exhausted, models_enabled, used_pct, observed_at}`.
 * `observed_at` — одновременно серверное «сейчас» для обратного отсчёта
 * (`reset_at − observed_at`, как в живом ответе) и подпись времени снимка
 * «обновлено N мин назад (ЧЧ:ММ)».
 */
function tokenharborQuotaInlineHtml(q) {
  const usedRaw = q.used_pct == null ? null : Number(q.used_pct);
  const used = usedRaw == null || !Number.isFinite(usedRaw)
    ? null
    : Math.max(0, Math.min(100, usedRaw));
  const at = checkTime(q.observed_at);
  const age = checkAge(q.observed_at);
  const ageHtml = `<span class="gw-th-note gw-th-age"` +
    ` title="снимок наблюдён ${esc(q.observed_at || '')}">` +
    `обновлено ${esc(age)} (${esc(at)})</span>`;
  const countdown = quotaCountdownHtml(
    q.reset_at,
    q.observed_at,
    !!q.exhausted,
    'окно квоты ещё не начато',
  );
  if (used == null) {
    return `<span class="gw-quota-inline" title="бесплатная квота TokenHarbor: процент не сообщён">` +
      `<span class="gw-quota-text${q.exhausted ? ' gw-quota-text--err' : ''}">остаток неизвестен</span>` +
      countdown + ageHtml + `</span>`;
  }
  const remaining = Math.max(0, 100 - used);
  const title = `бесплатная квота TokenHarbor: осталось ${remaining}% из 100%` +
    (q.models_enabled ? '' : ', :free-модели на аккаунте выключены') +
    `, снимок в ${at}`;
  return quotaMeterHtml({
    remaining,
    limit: 100,
    label: `осталось ${remaining}% из 100%`,
    title,
    exhausted: !!q.exhausted,
    countdownHtml: countdown + ageHtml,
  });
}

/** Плашка квоты в строке ключа: снимок с сервера или честное «ещё не получена». */
function tokenharborKeyQuotaHtml(k) {
  if (k.quota) return tokenharborQuotaInlineHtml(k.quota);
  return `<span class="gw-quota-inline"><span class="gw-th-note">квота ещё не получена</span></span>`;
}

/** Статус серии проверки TokenHarbor по серверному `quota_check`. */
function renderTokenHarborStatus(p) {
  const out = $(`#check-results-${CSS.escape(p.id)}`);
  if (!out) return;
  const qc = p.quota_check;
  if (!qc) { out.hidden = true; out.innerHTML = ''; return; }
  const bits = [];
  if (qc.running) {
    const done = Number(qc.done) || 0;
    const total = Number(qc.total) || 0;
    const trig = qc.trigger === 'background' ? 'авто' : (qc.trigger === 'manual' ? 'вручную' : '');
    const tail = trig ? ` (${trig})` : '';
    bits.push(`<span class="gw-th-progress"><span class="gw-th-spin" aria-hidden="true"></span>` +
      `<span>Проверка: ${done}/${total}${esc(tail)}</span></span>`);
  }
  if (qc.last_finished_at) {
    bits.push(`<span class="gw-hint gw-th-last-finished">последняя проверка ${esc(checkTime(qc.last_finished_at))}</span>`);
  }
  if (qc.last_error) {
    bits.push(`<span class="gw-badge gw-err">ошибка</span>` +
      `<span class="gw-hint gw-th-last-error">${esc(qc.last_error)}</span>`);
  }
  out.hidden = false;
  out.innerHTML =
    `<div class="gw-row">${bits.join('')}<span class="gw-spacer"></span>` +
    `<button class="gw-ghost gw-btn-th-refresh" data-provider="${esc(p.id)}">Обновить</button></div>` +
    `<div class="gw-hint">Квота привязана к аккаунту ключа: у ключей одного аккаунта показания совпадают, ` +
    `у разных аккаунтов — разные. Данные — серверный снимок последней проверки.</div>`;
  const rb = out.querySelector('.gw-btn-th-refresh');
  if (rb) rb.addEventListener('click', () => void runTokenHarborCheck(p.id));
}

/** Тихий перезапрос `/api/config` с перерисовкой провайдеров. */
async function refreshProvidersFromServer() {
  try {
    const config = await api('/api/config');
    state.config = config;
    renderProviders();
  } catch { /* сеть/шлюз недоступен: показываем прежний серверный снимок */ }
}

// ── поллинг статуса серверной серии TokenHarbor ─────────────────────────
//
// Пока серия идёт (`quota_check.running`) и вкладка видима — раз в 4 с
// перечитываем `/api/config`. В idle и на скрытой вкладке таймер не крутится.
const TH_POLL_MS = 4000;
let thPollTimer = null;

function anyTokenharborSeriesRunning() {
  return (state.config?.providers || []).some(p =>
    p.key_check === 'tokenharbor' && p.quota_check && p.quota_check.running);
}

function syncTokenharborPolling() {
  const need = anyTokenharborSeriesRunning() && document.visibilityState === 'visible';
  if (!need) {
    if (thPollTimer) { clearInterval(thPollTimer); thPollTimer = null; }
    return;
  }
  if (thPollTimer) return;
  thPollTimer = setInterval(() => {
    if (document.visibilityState !== 'visible' || !anyTokenharborSeriesRunning()) {
      clearInterval(thPollTimer);
      thPollTimer = null;
      return;
    }
    void refreshProvidersFromServer();
  }, TH_POLL_MS);
}

document.addEventListener('visibilitychange', () => syncTokenharborPolling());

/**
 * Проверить квоту ключей TokenHarbor СТРИМОМ: `POST …/keys/check?stream=1`,
 * тело — NDJSON (одно событие на строку, см. CheckStreamEvent на бэкенде).
 * Серия single-flight на сервере: повторный клик подключается к уже идущей
 * серии (`series_started.attached === true`) — это не ошибка; завершённые
 * ключи приходят replay'ем. Кнопка во время серии остаётся кликабельной.
 * Снимки квот — SSOT на сервере (`GET /api/config` → `keys[].quota`):
 * после `series_done` перечитываем конфиг и рисуем из серверных данных,
 * sessionStorage для TokenHarbor не используется.
 */
async function runTokenHarborCheck(id) {
  const out = $(`#check-results-${CSS.escape(id)}`);
  // Строка ключа и карточка — по uid (result.uid с бэкенда: «uid-<id>»).
  const card = document.querySelector(`.gw-card[data-provider="${CSS.escape(id)}"]`);
  const rowFor = (uid) => card
    ? card.querySelector(`.gw-key[data-uid="${CSS.escape(uid)}"]`)
    : null;
  const clearSpin = (row) => {
    if (!row) return;
    row.querySelectorAll('.gw-th-spinbox').forEach((n) => n.remove());
  };
  // Спиннер справа в строке проверяемого ключа (до распорки — кнопки паузы/
  // удаления остаются у правого края, как плашки результата).
  const showSpin = (uid, label) => {
    const row = rowFor(uid);
    if (!row) return;
    clearSpin(row);
    setInlineQuota(row, '');
    const holder = document.createElement('span');
    holder.innerHTML = `<span class="gw-th-spinbox"><span class="gw-th-spin" aria-hidden="true"></span>` +
      `<span class="gw-th-note">${esc(label)}</span></span>`;
    const node = holder.firstElementChild;
    if (node) row.insertBefore(node, row.querySelector('.gw-spacer') || null);
  };
  // Локальный тикающий отсчёт паузы ретрая: отдельный интервал на ключ,
  // снимается при следующем событии по этому ключу или в конце серии.
  const retryTimers = new Map();
  const stopRetryTimer = (uid) => {
    const t = retryTimers.get(uid);
    if (t) { clearInterval(t); retryTimers.delete(uid); }
  };
  const showRetryWait = (uid, waitSecs) => {
    stopRetryTimer(uid);
    showSpin(uid, `лимит частоты: повтор через ${waitSecs} с`);
    const t0 = Date.now();
    const tick = () => {
      const left = Math.max(0, waitSecs - Math.floor((Date.now() - t0) / 1000));
      const row = rowFor(uid);
      const note = row ? row.querySelector('.gw-th-spinbox .gw-th-note') : null;
      if (note) note.textContent = `лимит частоты: повтор через ${left} с…`;
      if (left <= 0) stopRetryTimer(uid);
    };
    tick();
    retryTimers.set(uid, setInterval(tick, 500));
  };
  // Нейтральная заметка о подключении/ходе стрима; серверный статус
  // (`quota_check`) и уже нарисованные снимки при этом не стираются.
  const setStreamNote = (text) => {
    if (!out) return;
    out.hidden = false;
    let note = out.querySelector('.gw-th-stream-note');
    if (!note) {
      out.innerHTML = '<div class="gw-hint gw-th-stream-note"></div>';
      note = out.querySelector('.gw-th-stream-note');
    }
    if (note) note.textContent = text;
  };
  setStreamNote('Подключаемся к проверке квоты…');
  // Результаты по ключам — для финальной сводки тоста.
  const byUid = new Map();
  try {
    const resp = await fetch(
      `/api/providers/${encodeURIComponent(id)}/keys/check?stream=1`,
      { method: 'POST' },
    );
    if (!resp.ok || !resp.body) {
      // Ошибка ПОДГОТОВКИ (404/400 до старта стрима) — прежний текстовый тост.
      let msg = `HTTP ${resp.status}`;
      try { msg = (await resp.json())?.error || msg; } catch { /* тело не JSON */ }
      throw new Error(msg);
    }
    const reader = resp.body.getReader();
    const decoder = new TextDecoder();
    let buf = '';
    let sawDone = false;
    let seriesError = null;
    const handleEvent = (ev) => {
      switch (ev.event) {
        case 'series_started': {
          const total = Number(ev.total) || 0;
          if (ev.attached === true) {
            const done = Number(ev.done) || 0;
            const trig = ev.trigger === 'background'
              ? 'авто'
              : (ev.trigger === 'manual' ? 'вручную' : '');
            const meta = [trig, `${done}/${total}`].filter(Boolean).join(', ');
            setStreamNote('Проверка уже идёт — подключились к текущему запуску' +
              (meta ? ` (${meta})` : ''));
          } else {
            setStreamNote('Проверка идёт построчно: результат по каждому ключу появится сразу, ' +
              'как только платформа ответит. При ограничении частоты этот же ключ повторится после серверной паузы.');
          }
          break;
        }
        case 'key_started':
          stopRetryTimer(ev.uid);
          showSpin(ev.uid, `проверяется… (${ev.index + 1}/${ev.total})`);
          break;
        case 'key_retry_wait':
          showRetryWait(ev.uid, ev.wait_secs);
          break;
        case 'key_done': {
          stopRetryTimer(ev.result.uid);
          const row = rowFor(ev.result.uid);
          clearSpin(row);
          byUid.set(ev.result.uid, ev.result);
          setInlineQuota(row, tokenharborInlineHtml(ev.result));
          startThTicker();
          break;
        }
        case 'series_done':
          sawDone = true;
          break;
        case 'series_error':
          seriesError = ev.error;
          break;
        default:
          break;
      }
    };
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      buf += decoder.decode(value, { stream: true });
      let nl;
      while ((nl = buf.indexOf('\n')) >= 0) {
        const line = buf.slice(0, nl).trim();
        buf = buf.slice(nl + 1);
        if (!line) continue;
        try { handleEvent(JSON.parse(line)); } catch { /* битая строка — пропуск */ }
      }
    }
    buf += decoder.decode();
    if (buf.trim()) {
      try { handleEvent(JSON.parse(buf.trim())); } catch { /* пропуск */ }
    }
    retryTimers.forEach((t) => clearInterval(t));
    if (seriesError) throw new Error(seriesError);
    if (!sawDone && !byUid.size) throw new Error('стрим завершился без результата');
    // Сервер уже записал снимки (`KeyRotation.quota`) и статус серии —
    // перечитываем SSOT и рисуем карточки из `/api/config`.
    await refreshProvidersFromServer();
    const r = { results: [...byUid.values()] };
    const nValid = r.results.filter(x => x.verdict === 'valid').length;
    const nLimited = r.results.filter(x => x.verdict === 'valid_limited').length;
    const nBad = r.results.filter(x => x.verdict === 'invalid').length;
    const nUnknown = r.results.filter(x => x.verdict === 'unknown').length;
    toast(
      `Квота TokenHarbor (${r.results.length} ${plural(r.results.length, 'ключ', 'ключа', 'ключей')}): ` +
      `валидных ${nValid}, невалидных ${nBad}, в лимите ${nLimited}, неизвестно ${nUnknown}`,
      (nValid + nLimited) === r.results.length ? 'ok' : 'err',
    );
  } catch (e) {
    retryTimers.forEach((t) => clearInterval(t));
    card?.querySelectorAll('.gw-th-spinbox').forEach((n) => n.remove());
    fail('Проверка квоты не удалась', e);
    // Серверный снимок/статус не стираем: перечитываем конфиг, если шлюз доступен.
    await refreshProvidersFromServer();
  }
}

// ─────────────── остаток free-запросов ключей SandBase ───────────────
//
// Бэкенд (sandbase_check.rs) читает `GET /v1/account/history` за текущие
// UTC-сутки: `total` = сколько free-запросов уже сделано. Лимит — 200/сутки
// на ОРГАНИЗАЦИЮ, а каждый ключ SandBase — отдельная org, поэтому показания у
// ключей разные, как и у TokenHarbor с разными аккаунтами. Сброс 00:00 UTC.
// Плашка ставится ПРЯМО В СТРОКУ КЛЮЧА, как у TokenHarbor; отсчёт тикает от
// серверного среза (`reset_at − server_now`).

/** Инлайн-плашка одного ключа SandBase: батарея остатка/лимит + остаток + отсчёт. */
function sandbaseInlineHtml(x) {
  const q = x.sandbase_quota;
  if (!q) {
    const why = x.detail ? `: ${esc(x.detail)}` : '';
    return `<span class="gw-quota-inline">` + checkBadge(x.verdict) +
      `<span class="gw-th-note">остаток не прочитан${why}</span></span>`;
  }
  const limit = Math.max(0, Number(q.limit) || 0);
  const used = Math.max(0, Number(q.used) || 0);
  const known = !!q.limit_known;
  const remaining = known ? Math.max(0, Number(q.remaining) || 0) : 0;
  // limit_known=false — использовано больше 200: тир выше Bronze, точный
  // лимит API не отдаёт. Не выдумываем остаток, но подпись всё равно
  // начинается со слова «осталось».
  const label = known
    ? `осталось ${remaining} из ${limit}`
    : `осталось неизвестно (лимит выше ${limit}, использовано ${used})`;
  const title = `Бесплатные запросы SandBase за сегодня (UTC): ` +
    (known
      ? `осталось ${remaining} из ${limit} (лимит Bronze), использовано ${used}`
      : `остаток неизвестен — лимит выше ${limit}, использовано ${used}`) +
    (q.exhausted ? '. Квота исчерпана — free-модель откажет до 00:00 UTC' : '');
  return quotaMeterHtml({
    remaining,
    limit,
    label,
    title,
    exhausted: !!q.exhausted,
    countdownHtml: quotaCountdownHtml(q.reset_at, q.server_now, !!q.exhausted),
  });
}

/** Нарисовать результат проверки SandBase — свежий или из кэша. */
function applySandBaseResult(id, r, at) {
  const out = $(`#check-results-${CSS.escape(id)}`);
  const card = document.querySelector(`.gw-card[data-provider="${CSS.escape(id)}"]`);
  const byUid = new Map(r.results.map(x => [x.uid, x]));
  let placed = 0;
  if (card) {
    card.querySelectorAll('.gw-key[data-uid]').forEach((row) => {
      const x = byUid.get(row.dataset.uid);
      if (!x) return;
      shiftSnapshot(x, at);
      if (setInlineQuota(row, sandbaseInlineHtml(x))) placed += 1;
    });
  }
  startThTicker();
  if (out) {
    out.hidden = false;
    const orphans = r.results.filter(x => !placed || !card
      || !card.querySelector(`.gw-key[data-uid="${CSS.escape(x.uid)}"]`));
    out.innerHTML =
      `<div class="gw-row"><span class="gw-hint">Бесплатные запросы SandBase: лимит 200/сутки ` +
      `на организацию (каждый ключ — отдельный аккаунт), сброс в 00:00 UTC. ` +
      `Проверено в ${esc(checkTime(at))}.</span>` +
      `<span class="gw-spacer"></span>` +
      `<button class="gw-ghost gw-btn-sb-refresh" data-provider="${esc(id)}">Обновить</button></div>` +
      (placed ? '' : '<div class="gw-hint">Проверять было нечего — активных ключей нет.</div>') +
      orphans.map(checkRowHtml).join('');
    const rb = out.querySelector('.gw-btn-sb-refresh');
    if (rb) rb.addEventListener('click', () => void runSandBaseCheck(id));
  }
  return placed;
}

/**
 * Проверить остаток free-запросов SandBase: `POST …/keys/check` без тела.
 * Плашки — в строки ключей по `uid`; блок результатов — под шапку, «Обновить»
 * и сирот-результаты (ключ удалили между запросом и отрисовкой).
 */
async function runSandBaseCheck(id) {
  const out = $(`#check-results-${CSS.escape(id)}`);
  const btn = document.querySelector(`.gw-btn-keys-check[data-provider="${CSS.escape(id)}"]`);
  busy(btn, true);
  if (out) {
    out.hidden = false;
    out.innerHTML = '<div class="gw-hint">читаем историю free-запросов за сегодня…</div>';
  }
  try {
    const r = await api(`/api/providers/${encodeURIComponent(id)}/keys/check`, { method: 'POST' });
    applySandBaseResult(id, r, Date.now());
    saveCheckCache(id, 'sandbase', r);
    const nValid = r.results.filter(x => x.verdict === 'valid').length;
    const nLimited = r.results.filter(x => x.verdict === 'valid_limited').length;
    const nBad = r.results.filter(x => x.verdict === 'invalid').length;
    const nUnknown = r.results.filter(x => x.verdict === 'unknown').length;
    toast(
      `Бесплатные запросы SandBase (${r.results.length} ${plural(r.results.length, 'ключ', 'ключа', 'ключей')}): ` +
      `валидных ${nValid}, невалидных ${nBad}, в лимите ${nLimited}, неизвестно ${nUnknown}` +
      `${r.via_relay ? ' (через релей)' : ''}`,
      (nValid + nLimited) === r.results.length ? 'ok' : 'err',
    );
  } catch (e) {
    fail('Проверка остатка не удалась', e);
    dropCheckCache(id);
    if (out) { out.innerHTML = ''; out.hidden = true; }
  } finally { busy(btn, false); }
}

// ─────────────── баланс и остаток free-запросов Infron ───────────────
//
// Бэкенд (infron_check.rs) читает `GET api.onerouter.pro/v1/balance`
// (`{account_name, credit_balance}`) — истина платформы по обычному ключу.
// Точного остатка дневных запросов платформа не отдаёт, поэтому `used` —
// локальная оценка из учёта шлюза: успешные запросы за UTC-сутки по ключам
// этого аккаунта (пул 1000/день на аккаунт, не на ключ). Плашка честно
// подписывает оценку «через шлюз». Баланс < $5 — красный: :free-модели
// недоступны, но вердикт ключа остаётся валиден (Q3 спеца).

/** Инлайн-плашка одного ключа Infron: баланс + батарея остатка + отсчёт. */
function infronInlineHtml(x) {
  const q = x.infron_quota;
  if (!q) {
    const why = x.detail ? `: ${esc(x.detail)}` : '';
    return `<span class="gw-quota-inline">` + checkBadge(x.verdict) +
      `<span class="gw-th-note">баланс не прочитан${why}</span></span>`;
  }
  const limit = Math.max(0, Number(q.limit) || 0);
  const used = Math.max(0, Number(q.used) || 0);
  const known = !!q.limit_known;
  const remaining = known ? Math.max(0, Number(q.remaining) || 0) : 0;
  const exhausted = known && remaining === 0;
  const balanceText = q.credit_balance == null
    ? 'баланс неизвестен'
    : `баланс $${Number(q.credit_balance).toFixed(2)}` +
      (q.balance_ok ? '' : ' (< $5 — :free недоступны)');
  const label = known
    ? `осталось ≈ ${remaining} из ${limit}`
    : `осталось неизвестно (лимит выше ${limit}, через шлюз ${used})`;
  const tip = [
    `День пула :free Infron (UTC): `
      + (known
        ? `осталось ≈ ${remaining} из ${limit} (использовано через шлюз ${used})`
        : `остаток неизвестен — использовано через шлюз ${used}, выше лимита ${limit}`)
      + (Number(q.account_keys) > 1
        ? `, сумма по ${q.account_keys} ключам этого аккаунта` : ''),
    q.credit_balance == null
      ? 'Баланс не прочитан (причина — в вердикте ключа)'
      : `Баланс аккаунта $${Number(q.credit_balance).toFixed(2)}`
        + (q.balance_ok ? '' : ' — ниже гейта $5: :free-модели недоступны'),
    `Успешных ${used}, упавших попыток сегодня ${Number(q.failed_today) || 0}`
      + (q.first_limit_hit_unix
        ? `, первый limit-hit ${esc(new Date(Number(q.first_limit_hit_unix) * 1000).toISOString())}`
        : ''),
    'Запросы мимо шлюза в оценку не входят — это оценка снизу.',
  ].join('. ');
  const gateBad = q.credit_balance != null && !q.balance_ok;
  const balanceCls = gateBad || exhausted ? ' gw-inf-bal--err' : '';
  return quotaMeterHtml({
    remaining,
    limit,
    label,
    title: tip,
    exhausted,
    prefixHtml: `<span class="gw-inf-bal${balanceCls}">${esc(balanceText)}</span>`,
    countdownHtml: quotaCountdownHtml(q.reset_at, q.server_now, exhausted),
  });
}

/** Нарисовать результат проверки Infron — свежий или из кэша. */
function applyInfronResult(id, r, at) {
  const out = $(`#check-results-${CSS.escape(id)}`);
  const card = document.querySelector(`.gw-card[data-provider="${CSS.escape(id)}"]`);
  const byUid = new Map(r.results.map(x => [x.uid, x]));
  let placed = 0;
  if (card) {
    card.querySelectorAll('.gw-key[data-uid]').forEach((row) => {
      const x = byUid.get(row.dataset.uid);
      if (!x) return;
      shiftSnapshot(x, at);
      if (setInlineQuota(row, infronInlineHtml(x))) placed += 1;
    });
  }
  startThTicker();
  if (out) {
    out.hidden = false;
    const orphans = r.results.filter(x => !placed || !card
      || !card.querySelector(`.gw-key[data-uid="${CSS.escape(x.uid)}"]`));
    out.innerHTML =
      `<div class="gw-row"><span class="gw-hint">Баланс Infron и оценка дневного пула :free ` +
      `(1000/аккаунт, сброс 00:00 UTC): баланс ≥ $5 нужен для :free; «через шлюз» — ` +
      `локальная оценка успешных запросов. Проверено в ${esc(checkTime(at))}.</span>` +
      `<span class="gw-spacer"></span>` +
      `<button class="gw-ghost gw-btn-inf-refresh" data-provider="${esc(id)}">Обновить</button></div>` +
      (placed ? '' : '<div class="gw-hint">Проверять было нечего — активных ключей нет.</div>') +
      orphans.map(checkRowHtml).join('');
    const rb = out.querySelector('.gw-btn-inf-refresh');
    if (rb) rb.addEventListener('click', () => void runInfronCheck(id));
  }
  return placed;
}

/**
 * Проверить баланс и оценку пула Infron: `POST …/keys/check` без тела.
 * Плашки — в строки ключей по `uid`; блок результатов — под шапку, «Обновить»
 * и сирот-результаты (ключ удалили между запросом и отрисовкой).
 */
async function runInfronCheck(id) {
  const out = $(`#check-results-${CSS.escape(id)}`);
  const btn = document.querySelector(`.gw-btn-keys-check[data-provider="${CSS.escape(id)}"]`);
  busy(btn, true);
  if (out) {
    out.hidden = false;
    out.innerHTML = '<div class="gw-hint">читаем баланс Infron и считаем запросы через шлюз…</div>';
  }
  try {
    const r = await api(`/api/providers/${encodeURIComponent(id)}/keys/check`, { method: 'POST' });
    applyInfronResult(id, r, Date.now());
    saveCheckCache(id, 'infron', r);
    const nValid = r.results.filter(x => x.verdict === 'valid').length;
    const nLimited = r.results.filter(x => x.verdict === 'valid_limited').length;
    const nBad = r.results.filter(x => x.verdict === 'invalid').length;
    const nUnknown = r.results.filter(x => x.verdict === 'unknown').length;
    toast(
      `Баланс Infron (${r.results.length} ${plural(r.results.length, 'ключ', 'ключа', 'ключей')}): ` +
      `валидных ${nValid}, невалидных ${nBad}, в лимите ${nLimited}, неизвестно ${nUnknown}` +
      `${r.via_relay ? ' (через релей)' : ''}`,
      (nValid + nLimited) === r.results.length ? 'ok' : 'err',
    );
  } catch (e) {
    fail('Проверка баланса не удалась', e);
    dropCheckCache(id);
    if (out) { out.innerHTML = ''; out.hidden = true; }
  } finally { busy(btn, false); }
}

/**
 * Вернуть снимки проверок квоты после пересоздания карточек (renderProviders)
 * или перезагрузки страницы. Свежая проверка кладёт снимок сама; здесь — только
 * восстановление. При смене типа провайдера кэш не рисуем: плашка не совпадёт
 * с кнопкой проверки в карточке.
 */
function restoreQuotaChecks() {
  for (const p of (state.config?.providers || [])) {
    // TokenHarbor: квоты и статус серии — только из серверного `/api/config`
    // (`keys[].quota`, `quota_check`); sessionStorage-кэш не читаем.
    if (p.key_check === 'tokenharbor') {
      renderTokenHarborStatus(p);
      continue;
    }
    const btn = document.querySelector(
      `.gw-btn-keys-check[data-provider="${CSS.escape(p.id)}"]`);
    if (!btn) continue;
    const c = loadCheckCache(p.id);
    if (!c) continue;
    if (c.kind === 'sandbase' && btn.dataset.kind === 'sandbase') {
      applySandBaseResult(p.id, c.data, c.at);
    } else if (c.kind === 'infron' && btn.dataset.kind === 'infron') {
      applyInfronResult(p.id, c.data, c.at);
    } else if (c.kind === 'openrouter' && btn.dataset.kind === 'openrouter') {
      applyOpenRouterResult(p.id, c.data, c.at);
    }
  }
  startThTicker();
  syncTokenharborPolling();
}

// ─────────────────────── OAuth Kiro ───────────────────────

let oauthTimer = null;

function stopOAuthPolling() {
  if (oauthTimer) { clearInterval(oauthTimer); oauthTimer = null; }
  $('#oauth-modal').hidden = true;
}

async function startOAuth(btn) {
  const id = btn.dataset.provider;
  busy(btn, true);
  try {
    const r = await api(`/api/providers/${encodeURIComponent(id)}/oauth/start`, {
      method: 'POST',
      body: JSON.stringify({ region: 'us-east-1' }),
    });
    $('#oauth-user-code').textContent = r.user_code;
    $('#oauth-uri').textContent = r.verification_uri_complete || r.verification_uri;
    $('#oauth-open').href = r.verification_uri_complete || r.verification_uri;
    $('#oauth-status').textContent = 'Ожидание подтверждения в браузере…';
    $('#oauth-modal').hidden = false;
    stopOAuthPolling();
    // Поллинг раз в 5 секунд: чаще AWS просит замедлиться (slow_down).
    oauthTimer = setInterval(() => void pollOAuth(id, r.session_id), 5000);
  } catch (e) { fail('Не удалось начать вход', e); }
  finally { busy(btn, false); }
}

async function pollOAuth(id, sessionId) {
  try {
    const r = await api(`/api/providers/${encodeURIComponent(id)}/oauth/poll`, {
      method: 'POST',
      body: JSON.stringify({ session_id: sessionId }),
    });
    if (r.status === 'done') {
      stopOAuthPolling();
      toast('Kiro подключён. Откройте «Модели» и нажмите «Обновить модели».');
      await refreshAll();
      notifyHost('provider-patched');
    }
  } catch (e) {
    stopOAuthPolling();
    fail('Вход не удался', e);
  }
}

async function dropOAuth(btn) {
  const id = btn.dataset.provider;
  if (!(await confirmAction({
    title: `Отвязать Kiro-сессию «${id}»?`,
    body: 'Токены будут удалены. Чтобы снова пользоваться подпиской, вход придётся пройти заново.',
    confirmText: 'Отвязать',
  }))) return;
  busy(btn, true);
  try {
    await api(`/api/providers/${encodeURIComponent(id)}/oauth/disconnect`, { method: 'POST' });
    toast('Сессия удалена');
    await refreshAll();
    notifyHost('provider-patched');
  } catch (e) { fail('Не удалось отвязать', e); }
  finally { busy(btn, false); }
}

async function deleteProvider(btn) {
  const id = btn.dataset.provider;
  const p = state.config.providers.find(x => x.id === id);
  const name = (p || {}).name || id;
  const keys = ((p && p.keys) || []).length;
  if (!(await confirmAction({
    title: `Удалить провайдера «${name}»?`,
    body: keys
      ? `Вместе с ним удалятся ${keys} ${plural(keys, 'ключ', 'ключа', 'ключей')}. Связки, где он участвует, могут стать нерабочими.`
      : 'Ключей у провайдера нет. Связки, где он участвует, могут стать нерабочими.',
  }))) return;
  busy(btn, true);
  try {
    await api(`/api/providers/${encodeURIComponent(id)}`, { method: 'DELETE' });
    toast('Провайдер удалён');
    await refreshAll();
    notifyHost('provider-deleted');
  } catch (e) { fail('Не удалось удалить', e); }
  finally { busy(btn, false); }
}

async function deleteKey(btn) {
  const { provider, key } = btn.dataset;
  const p = state.config.providers.find(x => x.id === provider) || {};
  const k = (p.keys || []).find(x => x.uid === key) || {};
  const label = k.name || k.masked || key;
  if (!(await confirmAction({
    title: 'Удалить ключ?',
    body: `Ключ «${label}» провайдера «${p.name || provider}» будет удалён без возможности восстановления.`,
  }))) return;
  busy(btn, true);
  try {
    await api(`/api/providers/${encodeURIComponent(provider)}/keys/${encodeURIComponent(key)}`,
      { method: 'DELETE' });
    toast('Ключ удалён');
    await refreshAll();
    notifyHost('key-deleted');
  } catch (e) { fail('Не удалось удалить ключ', e); }
  finally { busy(btn, false); }
}

async function resetKey(btn) {
  const { provider, key } = btn.dataset;
  busy(btn, true);
  try {
    await api(`/api/providers/${encodeURIComponent(provider)}/keys/${encodeURIComponent(key)}/reset`,
      { method: 'POST' });
    toast('Ключ включён, пауза снята');
    await refreshAll();
    notifyHost('key-reset');
  } catch (e) { fail('Не удалось включить ключ', e); }
  finally { busy(btn, false); }
}

// ─────────────────────── модалка «Добавить ключ» ───────────────────────

/**
 * Массовое добавление ключей: в textarea — по ключу на строку, формат
 * «имя|секрет» или просто «секрет». Раньше здесь был window.prompt(1 ключ
 * за клик) — для пакетного переноса из AI Studio это было не выражаемым.
 */
let keysModalFor = null;

function openKeysModal(providerId) {
  keysModalFor = providerId;
  $('#keys-input').value = '';
  $('#keys-modal').hidden = false;
  $('#keys-input').focus();
}

function closeKeysModal() {
  $('#keys-modal').hidden = true;
  keysModalFor = null;
}

async function saveKeys() {
  if (!keysModalFor) return;
  const btn = $('#btn-keys-save');
  const parsed = parseKeySpecs($('#keys-input').value);
  if (!parsed.length) {
    toast('Впишите хотя бы один ключ (формат: имя|ключ или просто ключ)', 'err');
    return;
  }
  // Строка с именем, но без секрета — ошибка валидации, а не молчаливое
  // выбрасывание: пользователь должен увидеть потерю и исправить строку.
  const broken = keySpecsWithNameButNoSecret(parsed);
  if (broken.length) {
    const list = broken.map(b => `«${b}»`).join(', ');
    toast(`В строках ${list} нет секрета после | — исправьте или уберите имя`, 'err');
    return;
  }
  busy(btn, true);
  try {
    const r = await api(
      `/api/providers/${encodeURIComponent(keysModalFor)}/keys`,
      { method: 'POST', body: JSON.stringify({ keys: keySpecsForPayload(parsed) }) },
    );
    closeKeysModal();
    // Ключи уже записаны на диск (ответ 2xx), поэтому форма ответа не повод
    // объявлять ошибку. `added_keys` приходит с новой версии шлюза: старый его
    // не слал, и `r.added_keys.length` бросал TypeError уже ПОСЛЕ записи —
    // пользователь видел «не удалось», повторял и упирался в дедуп.
    const addedKeys = Array.isArray(r.added_keys) ? r.added_keys : [];
    const added = typeof r.added === 'number' ? r.added : addedKeys.length;
    toast(`Добавлено ${added} ${plural(added, 'ключ', 'ключа', 'ключей')}` +
      (addedKeys.length ? `: ${addedKeys.join(', ')}` : ''));
    await refreshAll();
    notifyHost('keys-added');
  } catch (e) { fail('Не удалось добавить ключи', e); }
  finally { busy(btn, false); }
}

// ─────────────── модалка добавления провайдера ───────────────

function openAddModal() {
  $('#new-id').value = '';
  $('#new-name').value = '';
  $('#new-base-url').value = '';
  $('#new-keys').value = '';
  $('#new-docs').hidden = true;
  $('#preset-search').value = '';
  // Режим — в исходное «API-ключи»: форма чистится целиком, иначе прошлый
  // выбор «без ключа» утекал бы в следующего провайдера (ровно та же ловушка,
  // что была у неочищенных полей id/base_url).
  $('#new-auth').value = 'api_keys';
  applyAddAuthMode();
  fillPresetSelect();
  $('#preset-select').value = '';
  // Показываем окно ДО загрузки каталога. Раньше `await refreshPresets()` стоял
  // выше этой строки, и любая задержка или сбой сети съедал показ целиком:
  // кнопка «Добавить провайдера» выглядела как нерабочая.
  $('#add-modal').hidden = false;
  if (!state.presets) {
    refreshPresets().catch((e) => fail('Не удалось загрузить каталог провайдеров', e));
  }
}

function closeAddModal() {
  $('#add-modal').hidden = true;
}

/**
 * Показать выбранный режим авторизации в модалке добавления.
 *
 * Публичный режим прячет и опустошает поле ключей: ключ в публичном режиме не
 * отправляется, и оставить его на экране значило бы обещать то, чего не будет.
 */
function applyAddAuthMode(presetNote = '') {
  const keyless = $('#new-auth').value === 'none';
  const keysLabel = $('#new-keys-label');
  const keys = $('#new-keys');
  const hint = $('#new-auth-hint');
  if (keysLabel) keysLabel.hidden = keyless;
  if (keys) {
    keys.disabled = keyless;
    if (keyless) keys.value = '';
  }
  if (hint) {
    hint.textContent = keyless
      ? (presetNote ||
        'Публичный API: шлюз не отправляет заголовок Authorization, ключ не нужен.')
      : '';
  }
}

async function saveNewProvider() {
  const btn = $('#btn-modal-save');
  // При публичном режиме ключей в теле не бывает: сервер отвергает такую пару
  // (400 «уберите keys»), и доводить до него незачем.
  const authKind = $('#new-auth').value === 'none' ? 'none' : 'api_keys';
  const parsed = authKind === 'none' ? [] : parseKeySpecs($('#new-keys').value);
  const broken = keySpecsWithNameButNoSecret(parsed);
  if (broken.length) {
    const list = broken.map(b => `«${b}»`).join(', ');
    toast(`В строках ${list} нет секрета после | — исправьте или уберите имя`, 'err');
    return;
  }
  const body = {
    preset_id: $('#preset-select').value || null,
    id: $('#new-id').value.trim() || null,
    name: $('#new-name').value.trim() || null,
    base_url: $('#new-base-url').value.trim() || null,
    // Режим шлём всегда, а не полагаемся на серверный дефолт от пресета:
    // дашборд не должен зависеть от того, знает ли каталог про публичность
    // конкретного провайдера.
    auth_kind: authKind,
    keys: keySpecsForPayload(parsed),
  };
  if (!body.preset_id && !body.base_url) {
    toast('Выберите провайдера из каталога или впишите адрес вручную', 'err');
    return;
  }
  busy(btn, true);
  try {
    await api('/api/providers', { method: 'POST', body: JSON.stringify(body) });
    closeAddModal();
    toast('Провайдер добавлен. Откройте его «Модели» и нажмите «Обновить модели».');
    await refreshAll();
    notifyHost('provider-added');
  } catch (e) { fail('Не удалось добавить провайдера', e); }
  finally { busy(btn, false); }
}

// ─────────────── модалка редактирования провайдера ───────────────

let editProviderId = null;
let editOriginalBaseUrl = '';

/** Сравнивать базовые URL для PATCH нужно нормализованно: бэкенд снимает
 *  хвостовые «/», а PATCH с base_url (даже тем же) очищает models и
 *  visible_models. Иначе правка одного имени стирала бы список моделей. */
function normalizeBaseUrlForCompare(value) {
  return String(value || '').trim().replace(/\/+$/, '');
}

function updateEditBaseUrlHint() {
  const input = $('#edit-base-url');
  const hint = $('#edit-base-url-hint');
  if (!input || !hint) return;
  const changed = normalizeBaseUrlForCompare(input.value) !==
    normalizeBaseUrlForCompare(editOriginalBaseUrl);
  hint.hidden = !changed;
}

function openProviderEditModal(providerId) {
  const p = (state.config.providers || []).find(x => x.id === providerId);
  if (!p) return;
  const idEl = $('#edit-provider-id');
  const nameInput = $('#edit-name');
  const urlInput = $('#edit-base-url');
  if (!nameInput || !urlInput) return;
  editProviderId = p.id;
  editOriginalBaseUrl = p.base_url || '';
  if (idEl) idEl.textContent = p.id;
  nameInput.value = p.name || '';
  urlInput.value = p.base_url || '';
  updateEditBaseUrlHint();
  $('#provider-edit-modal').hidden = false;
  nameInput.focus();
}

function closeProviderEditModal() {
  const modal = $('#provider-edit-modal');
  if (modal) modal.hidden = true;
  editProviderId = null;
  editOriginalBaseUrl = '';
}

async function saveProviderEdit() {
  if (!editProviderId) return;
  const p = (state.config.providers || []).find(x => x.id === editProviderId);
  if (!p) { closeProviderEditModal(); return; }
  const name = ($('#edit-name').value || '').trim();
  const baseUrl = ($('#edit-base-url').value || '').trim();
  if (!name) {
    toast('Название провайдера не может быть пустым', 'err');
    $('#edit-name').focus();
    return;
  }
  if (!baseUrl) {
    toast('Базовый URL не может быть пустым', 'err');
    $('#edit-base-url').focus();
    return;
  }
  const patch = {};
  if (name !== p.name) patch.name = name;
  if (normalizeBaseUrlForCompare(baseUrl) !== normalizeBaseUrlForCompare(p.base_url)) {
    patch.base_url = baseUrl;
  }
  if (!Object.keys(patch).length) {
    closeProviderEditModal();
    return;
  }
  const baseChanged = Object.prototype.hasOwnProperty.call(patch, 'base_url');
  const id = editProviderId;
  const btn = $('#btn-edit-provider-save');
  busy(btn, true);
  try {
    await api(`/api/providers/${encodeURIComponent(id)}`, {
      method: 'PATCH',
      body: JSON.stringify(patch),
    });
    closeProviderEditModal();
    toast(baseChanged
      ? 'Провайдер сохранён. Список моделей очищен — откройте «Модели» и нажмите «Обновить модели».'
      : 'Провайдер сохранён');
    await refreshAll();
    notifyHost('provider-patched');
  } catch (e) { fail('Не удалось сохранить провайдера', e); }
  finally { busy(btn, false); }
}

// ─────────────── статические привязки домена провайдеров ───────────────

/** Вызывается один раз из init() app.js: кнопки модалок и поиск каталога. */
export function bindProviderExtras() {
  $('#btn-add-provider').addEventListener('click', () => openAddModal());

  const editModal = $('#provider-edit-modal');
  if (editModal) {
    $('#btn-edit-provider-save').addEventListener('click', () => void saveProviderEdit());
    $('#btn-edit-provider-cancel').addEventListener('click', closeProviderEditModal);
    bindBackdropClose(editModal, closeProviderEditModal);
    $('#edit-base-url').addEventListener('input', updateEditBaseUrlHint);
  }
  $('#btn-modal-cancel').addEventListener('click', closeAddModal);
  $('#btn-modal-save').addEventListener('click', () => void saveNewProvider());
  bindBackdropClose($('#add-modal'), closeAddModal);

  $('#new-auth').addEventListener('change', () => applyAddAuthMode());

  $('#preset-search').addEventListener('input', () => fillPresetSelect());
  $('#preset-select').addEventListener('change', (e) => {
    const opt = e.target.selectedOptions[0];
    if (!opt || !opt.value) return;
    // Подставляем name/base_url из каталога: пользователю остаётся вставить ключ.
    $('#new-name').value = opt.dataset.name || '';
    $('#new-base-url').value = opt.dataset.base || '';
    // Публичный провайдер (OVH AI Endpoints) из каталога: предвыбираем «без ключа»
    // и объясняем почему — иначе человек упрётся в «нет активных ключей».
    const keyless = opt.dataset.keyless === '1';
    $('#new-auth').value = keyless ? 'none' : 'api_keys';
    applyAddAuthMode(
      keyless
        ? `${opt.dataset.name || opt.value} — публичный API: ключ не нужен, шлюз не отправляет Authorization.`
        : ''
    );
    // `$('#new-id')`, а не `('#new-id')`: строка всегда истинна, `!` по ней даёт
    // `false`, и условие не выполнялось НИКОГДА — выбранный сервис не
    // подставлялся в поле id. Надо было спрашивать значение поля, а не строку.
    if (!$('#new-id').value) $('#new-id').value = opt.value;
    const docs = $('#new-docs');
    if (opt.dataset.docs) {
      docs.textContent = `Документация провайдера: ${opt.dataset.docs}`;
      docs.hidden = false;
    } else {
      docs.hidden = true;
    }
  });

  $('#btn-oauth-cancel').addEventListener('click', stopOAuthPolling);
  bindBackdropClose($('#oauth-modal'), stopOAuthPolling);

  $('#btn-keys-cancel').addEventListener('click', closeKeysModal);
  $('#btn-keys-save').addEventListener('click', () => void saveKeys());
  bindBackdropClose($('#keys-modal'), closeKeysModal);

  $('#btn-checkkeys-cancel').addEventListener('click', closeCheckKeysModal);
  $('#btn-checkkeys-run').addEventListener('click', () => void runCheckKeys());
  bindBackdropClose($('#checkkeys-modal'), closeCheckKeysModal);
}
