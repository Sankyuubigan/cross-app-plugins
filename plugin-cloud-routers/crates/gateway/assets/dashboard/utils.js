// Общие утилиты дашборда шлюза (ES-модуль).
//
// Разделение файлов — «по домену», а не «по размеру»:
//   utils.js     — DOM-хелперы, fetch, тосты (импортируют все);
//   providers.js — карточки провайдеров, ключи, OAuth, модалки;
//   models.js    — вкладка «Модели»: отбор моделей, видимых в чате;
//   app.js       — вкладки, релей, журнал, каталог пресетов, init.
//
// Файлы ничего не запоминают между перезагрузками: единственный источник
// правды — REST API шлюза (см. src/admin.rs). После изменения конфигурации
// хост уведомляется через postMessage (notifyHost).

import { bindBackdropClose } from './backdrop-close.js';
export { bindBackdropClose };

export const $ = (sel) => document.querySelector(sel);
export const $$ = (sel) => Array.from(document.querySelectorAll(sel));

export const state = {
  config: null,
  status: null,
  presets: null,
  events: [],
  lastSeq: 0,
  logTimer: null,
  // Автоскролл журнала: true — пользователь на «дне» и хочет следить за
  // новыми строками; false — читает середину, автоскролл выключен.
  logFollow: true,
  // Флаг «это наш программный скролл»: защищает от ложного выключения
  // слежения, когда renderLog сам догоняет пользователя до дна.
  logAutoScrolling: false,
  // Слоты релеев (/api/relay/slots): селект привязки в карточке провайдера
  // рисует опции из relaySlots, activeRelay — слот по умолчанию.
  relaySlots: [],
  activeRelay: null,
  // Комбо релеев (/api/relay/slots → combos) и вид активного релея
  // ('slot' | 'combo' | null): селект привязки в карточке провайдера и
  // вкладка «Релей» рисуют их из этих полей.
  relayCombos: [],
  activeRelayKind: null,
  // Последний результат проверки слота «Релей» (id → {text, cls}) — живой
  // статус зонда, а не конфиг: живёт в памяти вкладки до следующей проверки
  // или перезагрузки страницы, перерисовка карточек его восстанавливает.
  relayTestResults: new Map(),
  // Снимок `/api/metrics` (RAM-кольцо шлюза) и таймер его поллинга: капсулы
  // скорости/отказов в карточках провайдеров обновляются раз в 5 с.
  metrics: null,
  metricsTimer: null,
  // Снимок `/api/usage` (персистентная книга токенов за UTC-сутки) и его
  // таймер: меняется только на запросах, поэтому опрашивается реже — раз
  // в 30 с. Здесь «сколько ключ съел», а не «как быстро отвечает».
  usage: null,
  usageTimer: null,
  // Открытая модалка «Модели» (id провайдера) — единственный провайдер, чей
  // список моделей сейчас на экране; null — модалка закрыта. Живёт в памяти
  // вкладки: после перезагрузки дашборда показывать нечего.
  modelsProvider: null,
};

export async function api(path, options = {}) {
  let res;
  try {
    res = await fetch(path, {
      headers: { 'content-type': 'application/json' },
      ...options,
    });
  } catch (e) {
    // Сетевой отказ (упавший шлюз) ≠ HTTP-ошибка: страница больше не может
    // спросить сервер ни о чём, поэтому единственный честный выход — офлайн-
    // режим с автоперезагрузкой (зомби-страница стала возможной ровно из-за
    // отсутствия этого различия: инцидент «отказано в подключении» 25.10.26).
    markOffline();
    throw new Error('шлюз недоступен');
  }
  const text = await res.text();
  let body = null;
  if (text) {
    try { body = JSON.parse(text); } catch { body = { error: text }; }
  }
  if (!res.ok) {
    throw new Error((body && body.error) || `HTTP ${res.status}`);
  }
  return body;
}

let offlineTimer = null;

/** Офлайн-режим: баннер + проба /api/health раз в 2 с → автоперезагрузка.
 *
 * Загруженный дашборд обязан восстанавливаться сам: JS на странице ошибки
 * браузера не исполняется, а перезагрузка сбрасывает курсор журнала и весь
 * локальный стейт — единственный источник правды (REST API) перечитывается
 * целиком. Повторный вызов идемпотентен. */
export function markOffline() {
  const el = $('#offline-banner');
  if (el) el.hidden = false;
  if (offlineTimer) return;
  offlineTimer = setInterval(async () => {
    try {
      const r = await fetch('/api/health', { cache: 'no-store' });
      if (r.ok) {
        clearInterval(offlineTimer);
        offlineTimer = null;
        window.location.reload();
      }
    } catch { /* шлюз всё ещё мёртв — ждём следующей пробы */ }
  }, 2000);
}

/** Отправить ошибку JS дашборда в журнал шлюза (POST /api/ui-error).
 *
 * Best-effort: ошибки сети здесь глотаются всегда — репортёр не имеет права
 * породить новую ошибку или цикл (фактически запись дублируется в журнал
 * через зеркалирование /api/events → лог хоста, E2 25.10.26). */
export function reportUiError(where, e) {
  const message = String((e && (e.stack || e.message)) || e).slice(0, 500);
  try {
    fetch('/api/ui-error', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ where: String(where).slice(0, 120), message }),
    }).catch(() => { /* шлюз может быть мёртв — репортёр молчит */ });
  } catch { /* и синхронно тоже */ }
}

export function toast(message, kind = 'ok') {
  const el = $('#toast');
  el.textContent = message;
  el.className = `gw-toast ${kind === 'err' ? 'gw-err' : kind === 'warn' ? 'gw-warn' : 'gw-ok'}`;
  el.hidden = false;
  clearTimeout(el._t);
  // Предупреждение живёт дольше: это не «готово», а перечень, который надо
  // успеть прочитать (исчезнувшие из связок участники после «Обновить модели»).
  el._t = setTimeout(() => { el.hidden = true; }, kind === 'warn' ? 8000 : 4200);
}

export function fail(where, e) {
  console.error(where, e);
  reportUiError(where, e);
  toast(`${where}: ${e.message || e}`, 'err');
}

export function busy(selector, on) {
  const el = typeof selector === 'string' ? $(selector) : selector;
  if (!el) return;
  el.disabled = on;
  el.classList.toggle('gw-busy', on);
}

// Активное подтверждение: ровно одно на страницу. Модалка одна (разметка в
// index.html), поэтому состояние живёт здесь, а не в каждом домене — иначе
// два одновременных вопроса перепутали бы, какому обработчику отвечает клик.
let activeConfirm = null;

/** Спросить подтверждение необратимого действия своей модалкой.
 *
 *  `window.confirm` в WebView хоста может подавляться — тогда удаление
 *  выглядит «мёртвой» кнопкой. Поэтому единственная точка подтверждения —
 *  эта функция: модалка в стиле дашборда, фокус на «Отмена», Escape и клик по
 *  фону дают отказ. `true` возвращается только по явному клику по опасной
 *  кнопке.
 *
 *  Тексты задаёт вызывающий домен (у него весь контекст: имя провайдера,
 *  число ключей, последствия); здесь — только механика диалога.
 *
 *  Если разметки нет (старая страница после обновления шлюза), отвечаем
 *  `false`: опасное действие без подтверждения не выполняется. */
export function confirmAction({ title, body = '', confirmText = 'Удалить' } = {}) {
  const modal = $('#confirm-modal');
  const titleEl = $('#confirm-title');
  const bodyEl = $('#confirm-body');
  const ok = $('#btn-confirm-ok');
  const cancel = $('#btn-confirm-cancel');
  if (!modal || !titleEl || !bodyEl || !ok || !cancel) return Promise.resolve(false);

  // Новый вопрос вытесняет предыдущий: старый получает «нет», иначе его промис
  // висел бы вечно, а кнопка-инициатор осталась бы заблокированной.
  if (activeConfirm) activeConfirm.close(false);

  titleEl.textContent = title || 'Подтвердите действие';
  bodyEl.textContent = body;
  bodyEl.hidden = !body;
  ok.textContent = confirmText;

  return new Promise((resolve) => {
    const close = (value) => {
      // Поздний колбэк вытесненного диалога не имеет права закрыть текущий.
      if (!activeConfirm || activeConfirm.close !== close) return;
      activeConfirm = null;
      modal.hidden = true;
      document.removeEventListener('keydown', onKey, true);
      unbindBackdrop();
      ok.removeEventListener('click', onOk);
      cancel.removeEventListener('click', onCancel);
      resolve(value);
    };
    const onKey = (e) => { if (e.key === 'Escape') { e.preventDefault(); close(false); } };
    const unbindBackdrop = bindBackdropClose(modal, () => close(false));
    const onOk = () => close(true);
    const onCancel = () => close(false);

    activeConfirm = { close };
    document.addEventListener('keydown', onKey, true);

    ok.addEventListener('click', onOk);
    cancel.addEventListener('click', onCancel);
    modal.hidden = false;
    cancel.focus(); // безопасный дефолт: Enter нажимает «Отмена»
  });
}

/** Скопировать текст в буфер обмена; `true` — получилось, `false` — нет.
 *
 *  Единственная реализация в дашборде (журнал и вкладка «Модели» ею же
 *  пользуются): страница отдаётся по http с локального шлюза и не всегда живёт
 *  в «secure context», где существует `navigator.clipboard`, поэтому фолбэк на
 *  `execCommand` (копирование через выделение textarea) — не перестраховка, а
 *  рабочий путь в WebView хоста и в старой вкладке браузера.
 *
 *  Исключение не пробрасывается: вызывающий получает честный `false` и решает,
 *  что сказать пользователю (молчаливой «скопировалось» без копии не бывает). */
export async function copyToClipboard(text) {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch {
    const area = document.createElement('textarea');
    area.value = text;
    area.style.position = 'fixed';
    area.style.opacity = '0';
    document.body.appendChild(area);
    area.select();
    let ok = false;
    try { ok = document.execCommand('copy'); } catch { /* нет execCommand */ }
    document.body.removeChild(area);
    return ok;
  }
}

export function esc(s) {
  return String(s ?? '').replace(/&/g, '&amp;').replace(/</g, '&lt;')
    .replace(/>/g, '&gt;').replace(/"/g, '&quot;');
}

export function plural(n, one, few, many) {
  const m10 = n % 10, m100 = n % 100;
  if (m10 === 1 && m100 !== 11) return one;
  if (m10 >= 2 && m10 <= 4 && (m100 < 10 || m100 >= 20)) return few;
  return many;
}

/** Остаток паузы по-человечески: «45 с» / «4 мин» / «2 ч 5 мин». */
export function humanDuration(sec) {
  const s = Math.max(0, Math.round(Number(sec) || 0));
  if (s < 60) return `${s} с`;
  const m = Math.round(s / 60);
  if (m < 60) return `${m} мин`;
  const h = Math.floor(m / 60);
  const rm = m % 60;
  return rm ? `${h} ч ${rm} мин` : `${h} ч`;
}

/** Сообщить хосту, что список провайдеров изменился. */
export function notifyHost(reason) {
  if (window.parent && window.parent !== window) {
    try {
      window.parent.postMessage(
        { source: 'cloud-routers-gateway', type: 'config-changed', reason },
        '*'
      );
    } catch { /* хост может быть в песочнице — это не повод ломать UI */ }
  }
}

/**
 * Разобрать текстовое поле ключей формата «имя|секрет» (по строке на ключ).
 *
 * Каждая строка: `имя|ключ` или просто `ключ`. Разделитель — ПЕРВЫЙ `|`,
 * по краям обрезаются пробелы. Возврат — массив `{ name, secret }`, где
 * `name` — строка или null. Пустые строки пропускаются; строка вида
 * «имя|» (с именем, но без секрета) возвращается как есть — валидность
 * решает вызывающий, чтобы пользователь увидел ошибку, а не молчаливую
 * потерю ключа.
 */
export function parseKeySpecs(text) {
  return String(text || '')
    .split('\n')
    .map(line => line.trim())
    .filter(Boolean)
    .map((line) => {
      const cut = line.indexOf('|');
      if (cut === -1) {
        return { name: null, secret: line.trim() };
      }
      let name = line.slice(0, cut).trim();
      const secret = line.slice(cut + 1).trim();
      return { name: name || null, secret };
    });
}

/** Непустые строки с именем, но без секрета — читаемый список для ошибки. */
export function keySpecsWithNameButNoSecret(parsed) {
  return parsed.filter(x => x.name && !x.secret).map(x => x.name);
}

/**
 * Элементы для POST: именованный → `{ name, secret }`, безымянный → строка.
 * Секрет обязателен: записи без секрета дросселируются НЕ здесь, а до вызова.
 */
export function keySpecsForPayload(parsed) {
  return parsed
    .filter(x => x.secret)
    .map(x => (x.name === null ? x.secret : { name: x.name, secret: x.secret }));
}

/**
 * Перетаскивание элементов списка мышью (pointer-drag с RAF-автоскроллом).
 *
 * Общий механизм для редактора связок и комбо релеев: тянется элемент за
 * ручку `handleSelector`, соседи плавно раздвигаются (transition на
 * transform), «дырка» списка следует за курсором. Pointer events вместо
 * HTML5 DnD: нативный DnD не даёт тени за курсором и плавной анимации
 * соседей, а в WebView хоста ещё и ненадёжен. Позиция вставки считается по
 * ИСХОДНЫМ центрам элементов (снимок в pointerdown) — без обратной связи от
 * уже сдвинутых соседей; сдвиг соседа = высота тащимого элемента + gap,
 * потому что «дырка» в списке — ровно его слот. При завершении с изменением
 * порядка вызывается onReorder(from, target); перерисовку делает вызывающий.
 */
export function bindListDrag(box, itemSelector, handleSelector, onReorder) {
  const container = typeof box === 'string' ? $(box) : box;
  if (!container) return;
  const handles = Array.from(container.querySelectorAll(handleSelector));
  handles.forEach((handle) => {
    handle.addEventListener('pointerdown', (e) => {
      if (e.button !== undefined && e.button !== 0) return;
      const cards = [...container.querySelectorAll(itemSelector)];
      const from = handles.indexOf(handle);
      if (from < 0 || cards.length < 2) return;
      const card = cards[from];
      if (!card) return;
      e.preventDefault();
      const startY = e.clientY;
      const gap = parseFloat(getComputedStyle(container).rowGap) || 10;
      const slot = card.offsetHeight + gap; // высота «дырки» в списке
      const centers = cards.map(c => {
        const r = c.getBoundingClientRect();
        return r.top + r.height / 2;
      });
      // Автоскролл у краёв (11.12.2026, жалоба владельца «приходится тянуть
      // много раз мелкими шагами»): список прокручивается сам, пока курсор
      // удерживается в верхней/нижней зоне, иначе за один захват недостижимы
      // первый/последний элемент длинного списка. Скроллер — ближайший предок,
      // который РЕАЛЬНО прокручивается (у редактора связки это
      // `.gw-combo-chain-scroll`); `.gw-modal` — только запасной путь для
      // старых модалок, где прокручивается всё окно.
      let scroller = null;
      for (let p = card.parentElement; p; p = p.parentElement) {
        if (p.scrollHeight > p.clientHeight + 1) { scroller = p; break; }
      }
      if (!scroller) scroller = card.closest('.gw-modal');
      const startScroll = scroller ? scroller.scrollTop : 0;
      let target = from;
      let lastY = e.clientY;
      let appliedScroll = startScroll;
      card.classList.add('gw-dragging');
      // Единая точка расстановки: тащимый элемент — строго под курсором в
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
        if (commit && target !== from) onReorder(from, target);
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
