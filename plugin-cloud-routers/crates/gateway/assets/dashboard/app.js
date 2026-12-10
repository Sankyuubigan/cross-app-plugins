// Логика встроенного дашборда шлюза: вкладки, релей, журнал,
// каталог пресетов и общий init.
//
// Домен провайдеров (карточки, ключи, OAuth, модалки) живёт в providers.js,
// домен моделей (отбор моделей, видимых в чате) — в models.js, общие хелперы —
// в utils.js: файлы разделены по домену, а не по размеру.
// Один источник правды — REST API шлюза (см. src/admin.rs). Страница ничего
// не запоминает между перезагрузками: после перезапуска порта/состава
// провайдеров она показывает ровно то, что реально настроено.
//
// Встраивание в приложение-хост: после любого изменения конфигурации шлюз
// сообщает родительскому окну через postMessage, и панель хоста обновляет
// свой список комбо без ожидания собственного таймера.

import {
  $, $$, state, api, toast, fail, busy, esc, plural, notifyHost, reportUiError,
  copyToClipboard, confirmAction,
} from './utils.js';
// Циклический импорт безопасен: это function-декларации в providers.js,
// к моменту любого вызова модуль с ними уже вычислен.
import { renderProviders, bindProviderExtras, refreshMetrics, refreshUsage } from './providers.js';
import { renderCombos, bindComboExtras, applyComboStats } from './combos.js';
import { refreshModelsModal, bindModelExtras } from './models.js';

// ────────────────────────────── загрузка ──────────────────────────────

export async function refreshAll() {
  try {
    const [status, config] = await Promise.all([api('/api/status'), api('/api/config')]);
    state.status = status;
    state.config = config;
    // Слоты релеев — ДО рендера провайдеров: селект привязки в карточке
    // рисует опции из state.relaySlots. Слоты не критичны для страницы:
    // при отказе селект показывает только «напрямую», вкладка «Релей» — пустоту.
    let slots = null;
    try { slots = await api('/api/relay/slots'); } catch { /* не критично */ }
    state.relaySlots = slots ? (slots.slots || []) : [];
    state.activeRelay = slots ? (slots.active ?? null) : null;
    renderHeader();
    renderProviders();
    // Модалка «Модели» — только если открыта: конфиг перечитывается по любому
    // изменению (в т.ч. «Обновить модели»), и открытый список обязан обновиться.
    refreshModelsModal();
    await renderCombos();
    renderRelay();
    renderRelaySlots(slots);
  } catch (e) {
    fail('Не удалось загрузить настройки', e);
  }
}

export async function refreshPresets() {
  state.presets = await api('/api/presets');
  renderPresetsHint();
  fillPresetSelect();
  return state.presets;
}

function renderHeader() {
  const s = state.status;
  if (!s) return;
  const c = state.config;
  const comboWord = plural(s.combos_total, 'модель', 'модели', 'моделей');
  $('#subtitle').textContent =
    `версия ${s.version} · порт ${s.port} · ${s.providers_enabled} из ${s.providers_total} провайдеров · ` +
    `${s.combos_total} ${comboWord} · работает ${Math.floor(s.uptime_sec / 60)} мин`;
  // Плашка «Статус релея» убрана (10.12.2026): URL/секрет активного слота
  // показывает его карточка на вкладке «Релей».
  // Путь к полному логу шлюза — как в <logs-panel> плагина log-collector:
  // «Файл: …», чтобы пользователь знал, где лежат ВСЕ события (в RAM-буфере
  // вкладки — только последние, и они сессионные).
  const logPath = $('#log-path');
  if (logPath) logPath.textContent = s.log_path ? `Файл: ${s.log_path}` : '';
}

// Карточка проблем конфигурации рисуется ВМЕСТЕ со списком провайдеров —
// в `renderProviders` (providers.js).
//
// Отдельный `renderProblems` тут был не нужен: он искал карточку по классу
// gw-problems, которого в разметке не бывает (карточки проблем рисует
// `renderProviders` отдельным блоком с `class="gw-problems"`), —
// поэтому селектор всегда возвращал null, функция на каждом обновлении
// вставляла ВТОРУЮ копию карточки, а первая оставалась от `renderProviders`.
// Два рендерера одного контейнера — и есть корень дублей, поэтому удалён
// именно он, а не «починен» селектор.

function renderPresetsHint() {
  const p = state.presets;
  if (!p) return;
  $('#presets-hint').textContent =
    `каталог: ${p.source} · ${p.providers.length} провайдеров · обновлён ${p.updated_at || '—'}`;
  $('#modal-presets-hint').textContent = `${p.providers.length} провайдеров (${p.source})`;
}

// ──────────────────────────────── модели ───────────────────────────────
//
// Домен моделей (openModelsModal/refreshModelsModal/bindModelExtras) живёт в
// models.js: модалка провайдера с чекбоксами видимости, поиском и проверками.

// ──────────────────────────────── релей ────────────────────────────────

function renderRelay() {
  const c = state.config;
  $('#relay-url-input').value = c.vercel_relay_url || '';
}

async function deployRelay() {
  const btn = $('#btn-relay-deploy');
  const out = $('#relay-deploy-result');
  const kind = $('#relay-kind').value;
  const token = $('#relay-token-input').value.trim();
  if (!token) {
    out.textContent = kind === 'cloudflare' ? 'Введите Cloudflare API-токен' : 'Введите токен Vercel';
    out.style.color = 'var(--gw-warning)';
    return;
  }
  busy(btn, true);
  out.textContent = 'разворачиваем…';
  try {
    const body = kind === 'cloudflare'
      ? {
          vercel_token: token,
          kind,
          script: $('#relay-script-input').value.trim() || null,
          account_id: $('#relay-account-input').value.trim() || null,
        }
      : {
          vercel_token: token,
          kind,
          project: $('#relay-project-input').value.trim() || null,
        };
    const r = await api('/api/relay/deploy', { method: 'POST', body: JSON.stringify(body) });
    out.textContent = `готово: ${r.url}`;
    out.style.color = 'var(--gw-success)';
    const deployModal = $('#relay-deploy-modal');
    if (deployModal) deployModal.hidden = true;
    $('#relay-token-input').value = '';
    $('#relay-account-input').value = '';
    await refreshAll();
    notifyHost('relay-deployed');
  } catch (e) {
    // Ошибку показываем целиком: в ней текст ответа платформы (нет прав,
    // неверный токен, «несколько аккаунтов»…), по которому видно, что не так.
    out.textContent = `не удалось: ${e.message}`;
    out.style.color = 'var(--gw-danger)';
  } finally { busy(btn, false); }
}

/** Поля формы видны по выбранной платформе: пользователь деплоит на
 *  Cloudflare — ему не говорят «имя проекта», а просят платформенный
 *  Account ID/имя воркера. */
function relayKindSync() {
  const cf = $('#relay-kind')?.value === 'cloudflare';
  const vercelOnly = $('#relay-vercel-only');
  const cfOnly = $('#relay-cf-only');
  if (!vercelOnly || !cfOnly) return; // разметка вкладки ещё не загружена
  vercelOnly.hidden = cf;
  cfOnly.hidden = !cf;
  const cfAccount = $('#relay-cf-account');
  if (cfAccount) cfAccount.hidden = !cf;
  const tokenInput = $('#relay-token-input');
  if (tokenInput) tokenInput.placeholder = cf ? 'Cloudflare API-токен…' : 'vercel_…';
  const deployBtn = $('#btn-relay-deploy');
  if (deployBtn) deployBtn.textContent = cf ? 'Развернуть на Cloudflare' : 'Развернуть на Vercel';
}

// ─────────────────────── слоты релеев ───────────────────────

const SLOT_KIND_NAMES = { vercel: 'Vercel', cloudflare: 'Cloudflare Workers', proxy: 'Сетевой прокси' };

function renderRelaySlots(r) {
  const box = $('#relay-slots');
  if (!box) return;
  const slots = (r && r.slots) || [];
  if (!slots.length) {
    box.innerHTML =
      '<div class="gw-empty">Релеев ещё нет — разверните авто-деплоем или вставьте URL вручную.</div>';
    return;
  }
  box.innerHTML = slots.map((s) => {
    const isProxy = s.kind === 'proxy';
    const urlRow = s.url
      ? `<div class="gw-kv"><span>URL</span><b class="gw-break"><a href="${esc(s.url)}" target="_blank" rel="noopener">${esc(s.url)}</a></b></div>`
      : '';
    const cfRows = s.kind === 'cloudflare'
      ? (s.cf_script_name ? `<div class="gw-kv"><span>Воркер</span><b>${esc(s.cf_script_name)}</b></div>` : '') +
        (s.cf_account_id ? `<div class="gw-kv"><span>Аккаунт</span><b>${esc(s.cf_account_id)}</b></div>` : '')
      : '';
    // Прокси-слот маршрутизируется по host:port — вместо URL и секрета.
    const proxyRows = isProxy
      ? `<div class="gw-kv"><span>Тип</span><b>${esc(String(s.proxy_type || '').toUpperCase())}</b></div>` +
        `<div class="gw-kv"><span>Хост</span><b class="gw-break">${esc(s.host || '')}:${esc(String(s.port ?? ''))}</b></div>`
      : '';
    const secret = s.relay_secret_set ? 'задан' : 'не задан — релей отвечает 503 на каждый запрос';
    return `<div class="gw-card">` +
      `<div class="gw-card-head"><span class="gw-name">${esc(SLOT_KIND_NAMES[s.kind] || s.kind)}</span>` +
      `<span class="gw-id">${esc(s.id)}</span>` +
      `${s.active ? '<span class="gw-badge">по умолчанию</span>' : ''}</div>` +
      proxyRows + urlRow + cfRows +
      (isProxy ? '' : `<div class="gw-kv"><span>Секрет RELAY_TOKEN</span><b>${secret}</b></div>`) +
      `<div class="gw-row">` +
      `<button class="gw-ghost" data-slot-test="${esc(s.id)}">Проверить</button>` +
      `${s.active ? '' : `<button class="gw-ghost" data-slot-activate="${esc(s.id)}">Назначить по умолчанию</button>`}` +
      `<button class="gw-ghost" data-slot-delete="${esc(s.id)}">Удалить</button>` +
      `</div>` +
      // Результат последней проверки (зонд в памяти вкладки) — класс и текст
      // восстанавливаются после innerHTML, см. ниже: namespace-страж
      // (server.rs) запрещает интерполяцию классов в шаблоне class="...".
      `<div class="gw-test-result" data-test-result="${esc(s.id)}"></div></div>`;
  }).join('');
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
    btn.addEventListener('click', () => void activateRelaySlot(btn.dataset.slotActivate, btn)));
  $$('#relay-slots [data-slot-delete]').forEach(btn =>
    btn.addEventListener('click', () => void deleteRelaySlot(btn.dataset.slotDelete, btn)));
}

async function activateRelaySlot(id, btn) {
  busy(btn, true);
  try {
    await api('/api/relay/slots/activate', { method: 'POST', body: JSON.stringify({ id }) });
    toast(`Релей по умолчанию: ${id}`);
    await refreshAll();
    notifyHost('relay-slot-activated');
  } catch (e) { fail('Не удалось переключить релей', e); }
  finally { busy(btn, false); }
}

/** Добавить прокси-слот (POST /api/relay/slots/create). Поля формы: имя,
 *  тип, хост, порт, опциональные логин/пароль. Локальная проверка — чтобы не
 *  гонять заведомо пустую форму на сервер; серверная валидация остаётся SSOT. */
async function addProxySlot(btn) {
  const out = $('#proxy-add-result');
  const id = $('#proxy-name-input').value.trim();
  const host = $('#proxy-host-input').value.trim();
  const port = Number($('#proxy-port-input').value);
  if (!id || !host || !port || port < 1 || port > 65535) {
    out.textContent = 'Заполните имя, хост и порт (1–65535).';
    out.style.color = 'var(--gw-danger)';
    return;
  }
  busy(btn, true);
  try {
    await api('/api/relay/slots/create', {
      method: 'POST',
      body: JSON.stringify({
        id,
        proxy_type: $('#proxy-type-input').value,
        host,
        port,
        username: $('#proxy-user-input').value.trim() || null,
        password: $('#proxy-password-input').value || null,
      }),
    });
    out.textContent = `Прокси «${id}» добавлен.`;
    out.style.color = '';
    for (const sel of ['#proxy-name-input', '#proxy-host-input', '#proxy-user-input', '#proxy-password-input']) {
      $(sel).value = '';
    }
    $('#proxy-port-input').value = '';
    const proxyModal = $('#proxy-modal');
    if (proxyModal) proxyModal.hidden = true;
    toast(`Прокси добавлен: ${id}`);
    await refreshAll();
    notifyHost('relay-slot-created');
  } catch (e) {
    out.textContent = `не удалось: ${e.message}`;
    out.style.color = 'var(--gw-danger)';
  } finally { busy(btn, false); }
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
  const slot = (state.relaySlots || []).find((s) => s.id === id);
  const extra = slot && slot.kind === 'proxy'
    ? 'Это сетевой прокси: сам прокси-сервер не удаляется, только слот в шлюзе.'
    : 'Воркер на Vercel/Cloudflare останется работать; чтобы его убрать, удаляйте деплой в панели соответствующего сервиса.';
  if (!(await confirmAction({
    title: `Удалить релей «${id}»?`,
    body: `${extra}\nУдалится только привязка в шлюзе. Провайдеры, привязанные к этому релею, потеряют привязку и пойдут напрямую.`,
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

async function saveRelayUrl() {
  const btn = $('#btn-relay-save');
  busy(btn, true);
  try {
    await api('/api/config', {
      method: 'PUT',
      body: JSON.stringify({ vercel_relay_url: $('#relay-url-input').value.trim() }),
    });
    toast('URL релея сохранён');
    await refreshAll();
    notifyHost('relay-url-saved');
  } catch (e) { fail('Не удалось сохранить', e); }
  finally { busy(btn, false); }
}

/**
 * Показать секрет релея для ручного развёртывания.
 *
 * Секрет лежит в `/api/relay/token`, а не в `/api/config`: конфиг отдаётся на
 * каждом обновлении страницы и виден любому локальному процессу, поэтому
 * секрет из него исключён (правило раздела «Секреты» в `admin.rs`). Здесь
 * пользователь спросил конкретно — он вписывает `RELAY_TOKEN` в панель Vercel.
 */
async function showRelayToken() {
  const btn = $('#btn-relay-show-token');
  const out = $('#relay-token-manual');
  busy(btn, true);
  try {
    const r = await api('/api/relay/token');
    out.textContent = r.token;
    out.hidden = false;
    btn.textContent = 'Скрыть секрет';
  } catch (e) {
    out.textContent = `Не удалось получить секрет: ${e.message}`;
    out.style.color = 'var(--gw-danger)';
    out.hidden = false;
  } finally { busy(btn, false); }
}

// ──────────────────────────── каталог пресетов ────────────────────────────

/**
 * Поиск по каталогу: каталог после sync — сотни провайдеров, листать
 * `<select>` вручную непригодно. Запрос бьётся на слова, каждое слово —
 * независимое требование (AND): цельный поиск по подстроке сломан по
 * построению для составных запросов — «flash llama» как подстрока не
 * встретится в «llama-3.3-flash» (тот же дефект, что у вкладки «Модели»,
 * репорт юзера 08.11.26). Ищет по имени, id и base_url без учёта регистра.
 *
 * Выбранное значение принудительно остаётся в списке, даже если под фильтр
 * не попадает: иначе `<select>` молча терял бы выбор пользователя при каждом
 * вводе символа.
 */
export function presetMatches(p, q) {
  // q из fillPresetSelect приходит уже trim().toLowerCase(); split здесь —
  // защита от других будущих вызовов: пустые токены отфильтровываются, и
  // пустой запрос честно возвращает true (токенов нет — требований нет).
  const tokens = String(q || '').toLowerCase().split(/\s+/).filter(Boolean);
  if (!tokens.length) return true;
  const hay = `${p.name || ''} ${p.id || ''} ${p.default_base_url || ''}`.toLowerCase();
  return tokens.every(t => hay.includes(t));
}

export function fillPresetSelect() {
  const sel = $('#preset-select');
  const search = $('#preset-search');
  const q = (search && search.value || '').trim().toLowerCase();
  const providers = (state.presets && state.presets.providers) || [];
  const current = sel.value;
  const visible = providers.filter(p => p.id === current || presetMatches(p, q));
  sel.innerHTML = '<option value="">— выберите из списка —</option>' +
    visible.map(p =>
      `<option value="${esc(p.id)}" data-base="${esc(p.default_base_url)}" data-name="${esc(p.name)}"` +
      ` data-keyless="${p.keyless ? '1' : ''}"` +
      ` data-docs="${esc(p.api_docs_url || '')}">${esc(p.name)}</option>`).join('');
  sel.value = current;
  const hint = $('#preset-count');
  if (hint) {
    hint.textContent = q
      ? `показано ${visible.length} из ${providers.length}`
      : `${providers.length} провайдеров`;
  }
}

/**
 * Обновить каталог провайдеров.
 *
 * Показывает прогресс с секундами прямо в строке каталога (шаг 3 плана):
 * источники каталога — это сеть, sync легко идёт дольше секунды, и без
 * обратной связи кнопка выглядела зависшей. При неудаче текст каталога
 * восстанавливается прежним — прежние данные не исчезают.
 */
export async function syncPresets(btn) {
  busy(btn, true);
  // Бэкап текстов до старта: именно их восстановим при ошибке.
  const hintMain = $('#presets-hint'), hintModal = $('#modal-presets-hint');
  const prevMain = hintMain.textContent, prevModal = hintModal.textContent;
  const started = Date.now();
  hintMain.textContent = 'обновляем каталог провайдеров… 0 с';
  hintModal.textContent = 'обновляем каталог… 0 с';
  const tick = setInterval(() => {
    const sec = Math.floor((Date.now() - started) / 1000);
    hintMain.textContent = `обновляем каталог провайдеров… ${sec} с`;
    hintModal.textContent = `обновляем каталог… ${sec} с`;
  }, 1000);
  try {
    const r = await api('/api/presets/sync', { method: 'POST' });
    const failed = (r.attempts || []).filter(a => !a.ok);
    let msg = `Каталог обновлён: ${r.count} провайдеров (+${r.added} / -${r.removed}), источник ${r.from_url}`;
    if (failed.length) {
      msg += `; не ответили: ${failed.map(a => a.url).join(', ')}`;
    }
    toast(msg, failed.length ? 'err' : 'ok');
    await refreshPresets();
  } catch (e) {
    fail('Не удалось обновить каталог', e);
    hintMain.textContent = prevMain;
    hintModal.textContent = prevModal;
  } finally {
    clearInterval(tick);
    busy(btn, false);
  }
}

// ──────────────────────────────── журнал ────────────────────────────────

/** Подписан ли пользователь на «дно» журнала (см. nearBottom в utils.js).
 *
 * Автопрокрутка живёт по тому же принципу, что в <logs-panel> плагина
 * log-collector: пока пользователь смотрит на дно — новые строки подтягиваются
 * вниз сами; как только он прокрутил вверх читать — автоскролл выключается, и
 * никакой перерисовка его не «ебашит вниз» (инцидент: журнал обновлялся
 * каждые 3 с и читатать было невозможно). */
function logNearBottom(box) {
  return box.scrollHeight - box.scrollTop - box.clientHeight < 40;
}

/** Обновить чекбокс «Следить за новыми» по фактическому положению скролла.
 *  Чекбокс не должен врать: он всегда показывает, включён ли автоскролл. */
function syncAutoscrollCheckbox(box) {
  const cb = $('#log-autoscroll');
  if (!cb) return;
  const near = logNearBottom(box);
  state.logFollow = near;
  cb.checked = near;
}

export async function loadEvents(append = false) {
  try {
    const q = append && state.lastSeq ? `?since=${state.lastSeq}` : '?limit=200';
    const r = await api('/api/events' + q);
    if (append) state.events = state.events.concat(r.events);
    else state.events = r.events;
    state.lastSeq = r.last_seq;
    renderLog();
  } catch (e) { fail('Не удалось загрузить журнал', e); }
}

function renderLog() {
  const box = $('#log-list');
  // Запоминаем «прилипание к дну» ДО перерисовки: innerHTML сбрасывает
  // scrollTop, и без этого чтение с середины было невозможно.
  const stick = state.logFollow !== false && logNearBottom(box);
  box.innerHTML = state.events.map(e => {
    const t = new Date(e.ts_ms);
    const hh = String(t.getHours()).padStart(2, '0');
    const mm = String(t.getMinutes()).padStart(2, '0');
    const ss = String(t.getSeconds()).padStart(2, '0');
    // Level префиксуется той же конвенцией gw-: чужой CSS не должен ни на
    // один класс нашей страницы нацеливаться — в том числе на «warn»/«error».
    const lvl = e.level === 'warn' || e.level === 'error' ? `gw-${esc(e.level)}` : '';
    return `<div class="gw-line ${lvl}"><span class="gw-time">${hh}:${mm}:${ss}</span>${esc(e.message)}</div>`;
  }).join('') || logEmptyHint();
  // Автоскролл — только когда пользователь на дне (или явно включил слежение):
  // перерисовка «середины» журнала не должна телепортировать его вниз.
  if (stick || state.logFollow) {
    // Шлём scroll-событие вниз СВОИМ скроллом — не даём ему «выключить»
    // слежение: пользователь не трогал полосу, это мы догнали его до дна.
    state.logAutoScrolling = true;
    box.scrollTop = box.scrollHeight;
    requestAnimationFrame(() => { state.logAutoScrolling = false; });
  }
}

/** Пустой журнал — не молчание, а факт «сессия с ЧЧ:ММ» (журнал RAM-овый,
 * очищается при рестарте шлюза; запрос 25.10.26 E4: пустота неотличима от
 * поломки). Старт сессии считаем из uptime статуса шлюза. */
function logEmptyHint() {
  const s = state.status;
  if (s && typeof s.uptime_sec === 'number') {
    const started = new Date(Date.now() - s.uptime_sec * 1000);
    const hh = String(started.getHours()).padStart(2, '0');
    const mm = String(started.getMinutes()).padStart(2, '0');
    return `<div class="gw-hint">Журнал пуст: сессия шлюза с ${hh}:${mm} ` +
      `(журнал сессионный, очищается при перезапуске шлюза).</div>`;
  }
  return '<div class="gw-hint">Журнал пуст.</div>';
}

function startLogPolling() {
  if (state.logTimer) clearInterval(state.logTimer);
  state.logTimer = setInterval(() => {
    if (!$('#page-log').hidden) void loadEvents(true);
  }, 3000);
}

/** Метрики провайдеров: раз в 5 с и только пока вкладка «Провайдеры» видима.
 *
 * Источник — RAM-кольцо шлюза (`/api/metrics`): обновляется на каждой
 * попытке, поэтому 5 с — это «свежо», а не «раз в сутки». Скрытая вкладка
 * не опрашивается вовсе — фоновая страница не должна грузить шлюз. */
function startMetricsPolling() {
  if (state.metricsTimer) clearInterval(state.metricsTimer);
  state.metricsTimer = setInterval(() => {
    if (!$('#page-providers').hidden) { void refreshMetrics(); return; }
    // Комбо показывает успешность участников из того же снимка: обновляем
    // цифры без перерисовки списка (иначе поллинг «дёргал» бы карточки).
    if (!$('#page-combos').hidden) {
      void refreshMetrics().then(() => applyComboStats());
    }
  }, 5000);
}

/** Учёт токенов: раз в 30 с и только на видимой вкладке «Провайдеры».
 *
 * Источник — персистентная книга `/api/usage` (UTC-сутки). Цифры меняются
 * только запросами, поэтому 30 с достаточно; чаще — лишний шум, реже —
 * владелец не увидит, что ключ приблизился к дневной квоте. */
function startUsagePolling() {
  if (state.usageTimer) clearInterval(state.usageTimer);
  state.usageTimer = setInterval(() => {
    if (!$('#page-providers').hidden) void refreshUsage();
  }, 30000);
}

/** Панель журнала: пользовательский скролл главнее автоскролла.
 *
 * Корень бага «ебашит вниз»: renderLog перерисовывался каждые 3 с и всегда
 * телепортировал вниз, а оторванный от дна пользователь не мог ничего
 * прочитать. Теперь: прокрутил вверх — автоскролл выключается (чекбокс
 * «Следить за новыми» снимается, чтобы не врать), вернулся к дну — включается.
 * Клик по чекбоксу — явное «следить» даже с середины (до следующего скролла). */
function bindLogPanel() {
  const box = $('#log-list');
  const cb = $('#log-autoscroll');
  if (!box) return;
  state.logFollow = cb ? cb.checked : true;

  box.addEventListener('scroll', () => {
    const near = logNearBottom(box);
    // Программный скролл (renderLog) тоже триггерит scroll — различаем по
    // флагу: наш автоскролл не должен «выключать сам себя».
    if (state.logAutoScrolling) return;
    state.logFollow = near;
    if (cb) cb.checked = near;
  });

  if (cb) {
    cb.addEventListener('change', () => {
      state.logFollow = cb.checked;
      if (cb.checked) box.scrollTop = box.scrollHeight;
    });
  }

  const copyBtn = $('#btn-log-copy');
  if (copyBtn) {
    copyBtn.addEventListener('click', () => void copyLog());
  }
}

/** Скопировать видимый журнал в буфер обмена (по образцу <logs-panel>:
 *  «Копировать» копирует ВСЁ, что показано, а не только выделенное).
 *  Сам буфер — `copyToClipboard` (utils.js): одна реализация с фолбэком на
 *  execCommand на весь дашборд, здесь только текст и тост. */
async function copyLog() {
  const text = state.events
    .map(e => {
      const t = new Date(e.ts_ms);
      const hh = String(t.getHours()).padStart(2, '0');
      const mm = String(t.getMinutes()).padStart(2, '0');
      const ss = String(t.getSeconds()).padStart(2, '0');
      return `${hh}:${mm}:${ss} ${e.message}`;
    })
    .join('\n');
  if (!text) { toast('Журнал пуст — копировать нечего'); return; }
  const ok = await copyToClipboard(text);
  toast(
    ok ? `Журнал скопирован (${state.events.length} строк)`
      : 'Не удалось скопировать (буфер обмена недоступен)',
    ok ? 'ok' : 'err'
  );
}

// ──────────────────────────────── вкладки ────────────────────────────────

function initTabs() {
  $$('#tabs button').forEach(btn => btn.addEventListener('click', () => {
    $$('#tabs button').forEach(b => b.classList.toggle('gw-active', b === btn));
    $$('.gw-page').forEach(p => { p.hidden = p.id !== `page-${btn.dataset.tab}`; });
    if (btn.dataset.tab === 'log') void loadEvents(false);
    // Возврат на «Провайдеры» — сразу свежие метрики и токены, без ожидания тика.
    if (btn.dataset.tab === 'providers') { void refreshMetrics(); void refreshUsage(); }
    // Комбо: успешность участников считается по свежему снимку метрик.
    if (btn.dataset.tab === 'combos') {
      void refreshMetrics().then(() => applyComboStats());
    }
  }));
}

function init() {
  initTabs();
  bindProviderExtras();
  bindLogPanel();
  bindModelExtras();
  bindComboExtras();
  $('#btn-sync-presets').addEventListener('click', (e) => void syncPresets(e.currentTarget));
  $('#btn-modal-sync').addEventListener('click', (e) => void syncPresets(e.currentTarget));

  // Модалки вкладки «Релей» (10.12.2026): кнопки на странице открывают формы;
  // формы живут в модалках под страницей, их кнопки действий прежние.
  const openModal = (sel) => { const m = $(sel); if (m) m.hidden = false; };
  const closeModal = (sel) => { const m = $(sel); if (m) m.hidden = true; };
  $('#btn-open-proxy-modal')?.addEventListener('click', () => openModal('#proxy-modal'));
  $('#btn-open-deploy-modal')?.addEventListener('click', () => openModal('#relay-deploy-modal'));
  $('#btn-open-manual-modal')?.addEventListener('click', () => openModal('#relay-manual-modal'));
  $('#btn-proxy-modal-cancel')?.addEventListener('click', () => closeModal('#proxy-modal'));
  $('#btn-deploy-modal-cancel')?.addEventListener('click', () => closeModal('#relay-deploy-modal'));
  $('#btn-manual-modal-cancel')?.addEventListener('click', () => closeModal('#relay-manual-modal'));
  // Клик по фону вокруг модалки релеев — закрытие (как у остальных модалок —
  // только явные кнопки; фон здесь лишь у этих трёх форм создания).
  for (const sel of ['#proxy-modal', '#relay-deploy-modal', '#relay-manual-modal']) {
    $(sel)?.addEventListener('click', (e) => { if (e.target === e.currentTarget) closeModal(sel); });
  }
  $('#btn-relay-deploy').addEventListener('click', () => void deployRelay());
  $('#btn-relay-save').addEventListener('click', () => void saveRelayUrl());
  $('#btn-proxy-add').addEventListener('click', (e) => void addProxySlot(e.currentTarget));
  $('#relay-kind').addEventListener('change', relayKindSync);
  relayKindSync();
  $('#btn-relay-show-token').addEventListener('click', (e) => {
    const out = $('#relay-token-manual');
    if (out.hidden) { void showRelayToken(); return; }
    out.hidden = true;
    out.textContent = '';
    e.currentTarget.textContent = 'Показать секрет RELAY_TOKEN';
  });
  $('#btn-log-refresh').addEventListener('click', () => void loadEvents(false));

  $('#btn-restart').addEventListener('click', async () => {
    const btn = $('#btn-restart');
    if (!(await confirmAction({
      title: 'Перезапустить шлюз?',
      body: 'Прокси в этот момент будет недоступна: текущие запросы оборвутся. Страница перезагрузится сама.',
      confirmText: 'Перезапустить',
    }))) return;
    busy(btn, true);
    try {
      await api('/api/restart', { method: 'POST' });
      toast('Шлюз перезапускается…');
      setTimeout(() => window.location.reload(), 4000);
    } catch (e) { fail('Не удалось перезапустить', e); busy(btn, false); }
  });

  void refreshAll();
  void refreshMetrics();
  void refreshUsage();
  void refreshPresets().catch(() => { /* каталог не критичен для старта */ });
  startLogPolling();
  startMetricsPolling();
  startUsagePolling();
}

document.addEventListener('DOMContentLoaded', init);

// Любая JS-ошибка дашборда уходит в журнал шлюза (→ зеркалом в лог хоста):
// раньше отказ дашборда был невидим нигде, кроме консоли, которую никто не
// открывает (E2 25.10.26). Репортёр best-effort и цикл породить не может.
window.addEventListener('error', (e) => reportUiError('window.onerror', e.error || e.message));
window.addEventListener('unhandledrejection', (e) => reportUiError('unhandledrejection', e.reason));
