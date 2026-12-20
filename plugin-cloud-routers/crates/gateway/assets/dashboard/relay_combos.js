// Домен вкладки «Релей» дашборда: карточки слотов и комбо релеев,
// переключение дефолта, проверка слотов и редактор комбо релеев.
//
// Единственный источник правды — REST API шлюза (/api/relay/slots*,
// /api/relay/combos*). После изменения хост уведомляется postMessage
// (notifyHost). Карточки показывают живой статус деградации из
// /api/metrics.routes (ключ маршрута — SSOT бэкенда: relay:<id> или
// proxy:<spec>).

import {
  $, $$, state, api, toast, fail, busy, esc, plural, notifyHost, confirmAction,
  humanDuration, bindListDrag,
} from './utils.js';
// Циклический импорт безопасен: refreshAll — function-декларация в app.js,
// к моменту любого вызова модуль с ней уже вычислен.
import { refreshAll } from './app.js';

const SLOT_KIND_NAMES = {
  vercel: 'Vercel',
  cloudflare: 'Cloudflare Workers',
  proxy: 'Сетевой прокси',
};

function slotById(id) {
  return (state.relaySlots || []).find(s => s.id === id) || null;
}

/** Слот пригоден для маршрутизации: воркер с абсолютным URL или прокси с
 *  корректной спекой. Зеркало проверки `relay_combo_problems` (бэкенд). */
function slotOk(s) {
  if (!s) return false;
  if (s.kind === 'proxy') {
    const type = s.proxy_type || '';
    const port = Number(s.port);
    return (type === 'socks5' || type === 'http') &&
      Boolean(s.host && String(s.host).trim()) &&
      Number.isFinite(port) && port >= 1 && port <= 65535;
  }
  return Boolean(s.url && /^https?:\/\//i.test(String(s.url).trim()));
}

/** Ключ маршрута слота — тот же формат, что у шлюза (route_key_for_slot). */
function slotRouteKey(s) {
  if (s.kind === 'proxy') {
    return `proxy:${s.proxy_type || ''}://${s.host || ''}:${s.port ?? ''}`;
  }
  return `relay:${s.id}`;
}

function degradedForKey(key) {
  const list = (state.metrics && state.metrics.routes) || [];
  return list.find(r => r.key === key) || null;
}

function degradedForSlot(s) {
  return s ? degradedForKey(slotRouteKey(s)) : null;
}

function degradedBadge(r) {
  if (!r) return '';
  const title = r.reason ? ` title="${esc(r.reason)}"` : '';
  return `<span class="gw-badge gw-err"${title}>⚠ недоступен · ${esc(humanDuration(r.remaining_sec))}</span>`;
}

function providersUsing(name) {
  return ((state.config && state.config.providers) || [])
    .filter(p => p.relay_id === name)
    .map(p => p.id);
}

function providersRow(name) {
  const list = providersUsing(name);
  if (!list.length) return '';
  return `<div class="gw-kv"><span>Провайдеры</span><b class="gw-break">${esc(list.join(', '))}</b></div>`;
}

function slotShort(s) {
  if (!s) return 'слот не найден';
  if (s.kind === 'proxy') {
    return `${s.proxy_type || 'proxy'}://${s.host || ''}:${s.port ?? ''}`;
  }
  return SLOT_KIND_NAMES[s.kind] || s.kind;
}

// ───────────────────────────── карточки ─────────────────────────────

function slotCard(s) {
  const isProxy = s.kind === 'proxy';
  const isDefault = Boolean(s.active);
  const urlRow = s.url
    ? `<div class="gw-kv"><span>URL</span><b class="gw-break"><a href="${esc(s.url)}" target="_blank" rel="noopener">${esc(s.url)}</a></b></div>`
    : '';
  const cfRows = s.kind === 'cloudflare'
    ? (s.cf_script_name ? `<div class="gw-kv"><span>Воркер</span><b>${esc(s.cf_script_name)}</b></div>` : '') +
      (s.cf_account_id ? `<div class="gw-kv"><span>Аккаунт</span><b>${esc(s.cf_account_id)}</b></div>` : '')
    : '';
  const proxyRows = isProxy
    ? `<div class="gw-kv"><span>Тип</span><b>${esc(String(s.proxy_type || '').toUpperCase())}</b></div>` +
      `<div class="gw-kv"><span>Хост</span><b class="gw-break">${esc(s.host || '')}:${esc(String(s.port ?? ''))}</b></div>`
    : '';
  const secret = s.relay_secret_set ? 'задан' : 'не задан — релей отвечает 503 на каждый запрос';
  const open = isDefault ? '<div class="gw-card gw-relay-default">' : '<div class="gw-card">';
  return open +
    `<div class="gw-card-head"><span class="gw-name">${esc(SLOT_KIND_NAMES[s.kind] || s.kind)}</span>` +
    `<span class="gw-id">${esc(s.id)}</span>` +
    `${isDefault ? '<span class="gw-badge gw-relay-default-badge">★ ПО УМОЛЧАНИЮ</span>' : ''}` +
    degradedBadge(degradedForSlot(s)) +
    `</div>` +
    proxyRows + urlRow + cfRows +
    (isProxy ? '' : `<div class="gw-kv"><span>Секрет RELAY_TOKEN</span><b>${secret}</b></div>`) +
    providersRow(s.id) +
    `<div class="gw-relay-actions">` +
    `<button class="gw-ghost" data-slot-test="${esc(s.id)}">Проверить</button>` +
    `${isDefault ? '' : `<button class="gw-ghost" data-slot-activate="${esc(s.id)}">Назначить по умолчанию</button>`}` +
    `<button class="gw-ghost" data-slot-delete="${esc(s.id)}">Удалить</button>` +
    `</div>` +
    // Результат последней проверки (зонд в памяти вкладки) — класс и текст
    // восстанавливаются после innerHTML: namespace-страж запрещает
    // интерполяцию классов в шаблоне class="...".
    `<div class="gw-test-result" data-test-result="${esc(s.id)}"></div></div>`;
}

function comboCard(c) {
  const isDefault = Boolean(c.active);
  const steps = (c.members || []).map((id, i) => {
    const slot = slotById(id);
    const name = slot ? slot.id : id;
    const kindText = slot ? slotShort(slot) : 'слот не найден';
    const r = slot ? degradedForSlot(slot) : null;
    const status = r
      ? `<span class="gw-relay-step-status" title="${esc(r.reason || '')}">⚠ недоступен · ${esc(humanDuration(r.remaining_sec))}</span>`
      : '';
    const arrow = i === 0 ? '' : '<span class="gw-relay-arrow">→</span>';
    return `<div class="gw-relay-step">${arrow}` +
      `<span class="gw-relay-step-num">${i + 1}.</span>` +
      `<span class="gw-relay-step-id">${esc(name)}</span>` +
      `<span class="gw-relay-step-kind">(${esc(kindText)})</span>` +
      status + `</div>`;
  }).join('');
  const open = isDefault ? '<div class="gw-card gw-relay-default">' : '<div class="gw-card">';
  return open +
    `<div class="gw-card-head"><span class="gw-name">${esc(c.name)}</span>` +
    `<span class="gw-badge gw-relay-combo-badge">КОМБО</span>` +
    `<span class="gw-id">${c.members.length} ${plural(c.members.length, 'релей', 'релея', 'релеев')}</span>` +
    `${isDefault ? '<span class="gw-badge gw-relay-default-badge">★ ПО УМОЛЧАНИЮ</span>' : ''}` +
    `</div>` +
    providersRow(c.name) +
    `<div class="gw-relay-chain">${steps}</div>` +
    `<div class="gw-relay-actions">` +
    `<button class="gw-ghost" data-relay-combo-edit="${esc(c.name)}">Изменить</button>` +
    `${isDefault ? '' : `<button class="gw-ghost" data-relay-combo-activate="${esc(c.name)}">Назначить по умолчанию</button>`}` +
    `<button class="gw-ghost" data-relay-combo-delete="${esc(c.name)}">Удалить</button>` +
    `</div></div>`;
}

/** Перерисовать карточки слотов и комбо релеев. Вызывается из refreshAll и
 *  при открытии вкладки «Релей» после свежих метрик. */
export function renderRelaySlots(r) {
  const box = $('#relay-slots');
  if (!box) return;
  const slots = (r && r.slots) || [];
  const combos = (r && r.combos) || [];
  if (!slots.length && !combos.length) {
    box.innerHTML =
      '<div class="gw-empty">Релеев и комбо релеев ещё нет — разверните авто-деплоем, ' +
      'вставьте URL вручную или добавьте комбо релеев.</div>';
    return;
  }
  box.innerHTML = slots.map(slotCard).join('') + combos.map(comboCard).join('');
  $$('#relay-slots [data-test-result]').forEach((el) => {
    const last = state.relayTestResults.get(el.dataset.testResult);
    if (last) {
      el.textContent = last.text;
      el.className = `gw-test-result ${last.cls}`;
    }
  });
  $$('#relay-slots [data-slot-test]').forEach(btn =>
    btn.addEventListener('click', () => void testRelaySlot(btn.dataset.slotTest, btn)));
  $$('#relay-slots [data-slot-activate]').forEach(btn =>
    btn.addEventListener('click', () => void activateRelay(btn.dataset.slotActivate, btn)));
  $$('#relay-slots [data-slot-delete]').forEach(btn =>
    btn.addEventListener('click', () => void deleteRelaySlot(btn.dataset.slotDelete, btn)));
  $$('#relay-slots [data-relay-combo-edit]').forEach(btn =>
    btn.addEventListener('click', () => openRelayComboModal(btn.dataset.relayComboEdit)));
  $$('#relay-slots [data-relay-combo-activate]').forEach(btn =>
    btn.addEventListener('click', () => void activateRelay(btn.dataset.relayComboActivate, btn)));
  $$('#relay-slots [data-relay-combo-delete]').forEach(btn =>
    btn.addEventListener('click', () => void deleteRelayCombo(btn.dataset.relayComboDelete, btn)));
}

// ─────────────────────────── действия слотов ───────────────────────────

async function activateRelay(id, btn) {
  busy(btn, true);
  try {
    await api('/api/relay/slots/activate', { method: 'POST', body: JSON.stringify({ id }) });
    toast(`Релей по умолчанию: ${id}`);
    await refreshAll();
    notifyHost('relay-slot-activated');
  } catch (e) { fail('Не удалось переключить релей', e); }
  finally { busy(btn, false); }
}

/** Проверка слота «Релей» (POST /api/relay/slots/test): сервер сам различает
 *  вид слота — прокси (проба через прокси на ipify) или воркер Vercel/CF
 *  (сквозная проба с секретом слота — IP выхода воркера; без секрета —
 *  availability-проба). Результат пишется строкой в карточку слота и живёт
 *  до следующей проверки/перезагрузки страницы: статус «проходит/заблокирован»
 *  не должен исчезать с тостом. Ошибка = «НЕ ПРОХОДИТ» с полной причиной. */
async function testRelaySlot(id, btn) {
  const out = document.querySelector(`[data-test-result="${CSS.escape(id)}"]`);
  const show = (text, cls) => {
    state.relayTestResults.set(id, { text, cls });
    if (out) {
      out.textContent = text;
      out.className = `gw-test-result ${cls}`;
    }
  };
  busy(btn, true);
  try {
    const r = await api('/api/relay/slots/test', { method: 'POST', body: JSON.stringify({ id }) });
    if (r.ip) {
      show(`Проходит: IP выхода ${r.ip}, ${r.latency_ms} мс`, 'gw-test-result-ok');
      toast(`Релей «${id}»: проходит`);
    } else {
      show(`${r.note || 'Отвечает'}`, 'gw-test-result-warn');
    }
  } catch (e) {
    show(`НЕ ПРОХОДИТ: ${e.message || e}`, 'gw-test-result-err');
    toast(`Релей «${id}»: не проходит`, 'err');
  } finally { busy(btn, false); }
}

async function deleteRelaySlot(id, btn) {
  const slot = slotById(id);
  const affectedCombos = (state.relayCombos || []).filter(c => (c.members || []).includes(id));
  const deletedCombos = affectedCombos.filter(c => (c.members || []).length <= 1);
  const trimmedCombos = affectedCombos.filter(c => (c.members || []).length > 1);
  const deletedNames = new Set(deletedCombos.map(c => c.name));
  const unboundProviders = ((state.config && state.config.providers) || [])
    .filter(p => p.relay_id === id || deletedNames.has(p.relay_id))
    .map(p => p.id);
  const lines = [];
  if (slot && slot.kind === 'proxy') {
    lines.push('Это сетевой прокси: сам прокси-сервер не удаляется, только слот в шлюзе.');
  } else {
    lines.push('Воркер на Vercel/Cloudflare останется работать; чтобы его убрать, удаляйте деплой в панели соответствующего сервиса.');
  }
  if (affectedCombos.length) {
    const parts = [];
    if (deletedCombos.length) {
      parts.push(`удалятся как опустевшие: ${deletedCombos.map(c => `«${c.name}»`).join(', ')}`);
    }
    if (trimmedCombos.length) {
      parts.push(`слот будет убран из цепочки: ${trimmedCombos.map(c => `«${c.name}»`).join(', ')}`);
    }
    lines.push(`Комбо релеев, где участвует слот: ${parts.join('; ')}.`);
  }
  if (unboundProviders.length) {
    lines.push(`Провайдеры, которые потеряют привязку и пойдут напрямую: ${unboundProviders.join(', ')}.`);
  } else {
    lines.push('Привязанных провайдеров нет.');
  }
  if (slot && slot.active) {
    lines.push('Этот слот сейчас «по умолчанию» — активный релей будет снят.');
  }
  lines.push('Удалится только привязка в шлюзе.');
  if (!(await confirmAction({
    title: `Удалить релей «${id}»?`,
    body: lines.join('\n'),
  }))) return;
  busy(btn, true);
  try {
    await api('/api/relay/slots/delete', { method: 'POST', body: JSON.stringify({ id }) });
    toast('Релей удалён');
    await refreshAll();
    notifyHost('relay-slot-deleted');
  } catch (e) { fail('Не удалось удалить релей', e); }
  finally { busy(btn, false); }
}

// ─────────────────────────── комбо релеев ───────────────────────────

let draftSlots = [];
let editingName = null;

function openRelayComboModal(name = null) {
  editingName = name;
  const combo = name ? (state.relayCombos || []).find(c => c.name === name) : null;
  $('#relay-combo-modal-title').textContent =
    combo ? `Изменить комбо релеев «${name}»` : 'Новое комбо релеев';
  const nameInput = $('#relay-combo-name');
  nameInput.value = combo ? combo.name : '';
  nameInput.disabled = Boolean(combo);
  $('#relay-combo-name-hint').hidden = !combo;
  draftSlots = combo ? [...(combo.members || [])] : [];
  if (!draftSlots.length) draftSlots.push('');
  $('#relay-combo-modal').hidden = false;
  renderRelayDraft();
}

function closeRelayComboModal() {
  const modal = $('#relay-combo-modal');
  if (modal) modal.hidden = true;
  draftSlots = [];
  editingName = null;
}

function slotOptionsHtml(idx) {
  const current = draftSlots[idx] || '';
  const slots = state.relaySlots || [];
  const known = slots.some(s => s.id === current);
  const ghost = current && !known
    ? `<option value="${esc(current)}" selected>${esc(current)} (слот не найден)</option>`
    : '';
  const options = slots.map((s) => {
    const usedElsewhere = draftSlots.some((x, j) => j !== idx && x === s.id);
    const ok = slotOk(s);
    const isCurrent = s.id === current;
    const disabled = usedElsewhere || (!ok && !isCurrent);
    let label = `${s.id} (${slotShort(s)})`;
    if (!ok) label += ' — недоступен';
    if (usedElsewhere) label += ' — уже выбран';
    return `<option value="${esc(s.id)}"${disabled ? ' disabled' : ''}` +
      `${isCurrent ? ' selected' : ''}>${esc(label)}</option>`;
  }).join('');
  return `<option value=""${current ? '' : ' selected'}>— выберите слот —</option>` +
    ghost + options;
}

function renderRelayDraft() {
  const box = $('#relay-combo-members');
  if (!box) return;
  box.innerHTML = draftSlots.map((id, i) => {
    const slot = slotById(id);
    const broken = id && (!slot || !slotOk(slot));
    let note = '';
    if (id && !slot) {
      note = '<div class="gw-hint gw-combo-gone-note">Слот не найден — выберите другой или удалите шаг.</div>';
    } else if (slot && !slotOk(slot)) {
      note = `<div class="gw-hint gw-combo-gone-note">Слот «${esc(slot.id)}» сейчас недоступен: ` +
        (slot.kind === 'proxy' ? 'проверьте тип, хост и порт прокси.' : 'не задан корректный URL воркера.') +
        '</div>';
    }
    return (
      `<div class="gw-card gw-relay-member">` +
      `<div class="gw-row">` +
      `<span class="gw-relay-step-num">${i + 1}.</span>` +
      `<span class="gw-relay-drag" data-relay-drag="${i}" role="button" tabindex="0"` +
      ` title="Тащите, чтобы изменить порядок шага">⠿</span>` +
      `<select class="gw-relay-member-slot" data-idx="${i}">${slotOptionsHtml(i)}</select>` +
      `<span class="gw-spacer"></span>` +
      `<button class="gw-ghost" data-relay-move-up="${i}"${i === 0 ? ' disabled' : ''}>↑</button>` +
      `<button class="gw-ghost" data-relay-move-down="${i}"${i === draftSlots.length - 1 ? ' disabled' : ''}>↓</button>` +
      `<button class="gw-danger" data-relay-remove="${i}">✕</button>` +
      `</div>` +
      (broken ? note : '') +
      `</div>`
    );
  }).join('');
  bindRelayDraft();
}

function bindRelayDraft() {
  $$('#relay-combo-members .gw-relay-member-slot').forEach(el =>
    el.addEventListener('change', () => {
      draftSlots[Number(el.dataset.idx)] = el.value;
      renderRelayDraft();
    }));
  $$('#relay-combo-members [data-relay-move-up]').forEach(el =>
    el.addEventListener('click', () => {
      const i = Number(el.dataset.relayMoveUp);
      [draftSlots[i - 1], draftSlots[i]] = [draftSlots[i], draftSlots[i - 1]];
      renderRelayDraft();
    }));
  $$('#relay-combo-members [data-relay-move-down]').forEach(el =>
    el.addEventListener('click', () => {
      const i = Number(el.dataset.relayMoveDown);
      [draftSlots[i], draftSlots[i + 1]] = [draftSlots[i + 1], draftSlots[i]];
      renderRelayDraft();
    }));
  $$('#relay-combo-members [data-relay-remove]').forEach(el =>
    el.addEventListener('click', () => {
      draftSlots.splice(Number(el.dataset.relayRemove), 1);
      if (!draftSlots.length) draftSlots.push('');
      renderRelayDraft();
    }));
  bindListDrag('#relay-combo-members', '.gw-relay-member', '[data-relay-drag]', (from, target) => {
    const [moved] = draftSlots.splice(from, 1);
    draftSlots.splice(target, 0, moved);
    renderRelayDraft();
  });
}

/** Клиентская валидация — зеркало Rust-валидации имени/состава комбо релеев. */
function validateRelayDraft() {
  const raw = $('#relay-combo-name').value;
  const name = raw.trim();
  if (!name) return 'Введите имя комбо релеев';
  if (name !== raw) return 'Имя не должно содержать пробелы по краям';
  if (name.includes('/')) return 'Имя не должно содержать «/»';
  if (name === '__default__') return 'Имя «__default__» зарезервировано';
  if ((state.relaySlots || []).some(s => s.id === name)) {
    return `Имя «${name}» совпадает с id слота релея`;
  }
  const same = (state.relayCombos || []).find(c => c.name === name);
  if (same && editingName !== name) return `Комбо релеев «${name}» уже есть`;
  if (!draftSlots.length) return 'Добавьте хотя бы один слот';
  const seen = new Set();
  for (let i = 0; i < draftSlots.length; i++) {
    const id = draftSlots[i];
    if (!id) return `Шаг ${i + 1}: выберите слот`;
    if (seen.has(id)) return `Шаг ${i + 1}: слот «${id}» указан несколько раз`;
    seen.add(id);
    if (!slotById(id)) return `Шаг ${i + 1}: слот «${id}» не найден`;
  }
  return null;
}

async function saveRelayCombo() {
  const problem = validateRelayDraft();
  if (problem) {
    toast(problem, 'err');
    return;
  }
  const btn = $('#btn-relay-combo-save');
  const name = $('#relay-combo-name').value.trim();
  const body = JSON.stringify({ members: draftSlots });
  busy(btn, true);
  try {
    await api(`/api/relay/combos/${encodeURIComponent(name)}`, { method: 'PUT', body });
    closeRelayComboModal();
    toast(`Комбо релеев «${name}» сохранено`);
    await refreshAll();
    notifyHost('relay-combo-saved');
  } catch (e) {
    fail('Не удалось сохранить комбо релеев', e);
  } finally { busy(btn, false); }
}

async function deleteRelayCombo(name, btn) {
  const combo = (state.relayCombos || []).find(c => c.name === name);
  const bound = providersUsing(name);
  const isDefault = Boolean(combo && combo.active) ||
    (state.activeRelay === name && state.activeRelayKind === 'combo');
  const lines = [];
  if (isDefault) {
    lines.push('Это комбо сейчас выбрано «по умолчанию» — активный релей будет снят.');
  }
  if (bound.length) {
    lines.push(`Провайдеры, привязанные к комбо, потеряют привязку и пойдут напрямую: ${bound.join(', ')}.`);
  } else {
    lines.push('Привязанных провайдеров нет.');
  }
  lines.push('Слоты, из которых состоит комбо, не удаляются.');
  if (!(await confirmAction({
    title: `Удалить комбо релеев «${name}»?`,
    body: lines.join('\n'),
  }))) return;
  busy(btn, true);
  try {
    await api(`/api/relay/combos/${encodeURIComponent(name)}`, { method: 'DELETE' });
    toast('Комбо релеев удалено');
    await refreshAll();
    notifyHost('relay-combo-deleted');
  } catch (e) { fail('Не удалось удалить комбо релеев', e); }
  finally { busy(btn, false); }
}

/** Вызывается один раз из init() app.js: статические кнопки модалки комбо. */
export function bindRelayComboExtras() {
  $('#btn-open-relay-combo-modal')?.addEventListener('click', () => openRelayComboModal(null));
  $('#btn-relay-combo-add-member')?.addEventListener('click', () => {
    draftSlots.push('');
    renderRelayDraft();
  });
  $('#btn-relay-combo-cancel')?.addEventListener('click', closeRelayComboModal);
  $('#btn-relay-combo-save')?.addEventListener('click', () => void saveRelayCombo());
  $('#relay-combo-modal')?.addEventListener('click', (e) => {
    if (e.target.id === 'relay-combo-modal') closeRelayComboModal();
  });
}
