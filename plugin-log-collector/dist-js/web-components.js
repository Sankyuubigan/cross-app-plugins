import { getLastLogsPath, isLogsShareSupported, logFront, onLogMessage, readLogTail, saveLogsToFile, shareLogsFile, } from './index';
/**
 * <logs-panel></logs-panel>
 *
 * Фреймворк-агностичная вкладка «Логи»: последние строки единого логгера
 * (событие `logs:message`) + кнопки Копировать / Сохранить / Поделиться /
 * Очистить и подсказка с путём dev-зеркала (core rules §2.5.1).
 *
 * «Поделиться» показывается только там, где есть системный share-sheet
 * (Android) — на десктопе её роль играет «Сохранить» с диалогом; кнопка,
 * которая всегда отвечает отказом, — обманка.
 *
 * Тематизируется CSS-переменными хоста:
 *   --text, --text-muted, --border, --font, --mono-font,
 *   --logs-toolbar-bg, --logs-btn-bg, --logs-area-bg, --logs-area-text.
 */
class LogsPanel extends HTMLElement {
    constructor() {
        super(...arguments);
        this.unlisten = null;
        this.lines = [];
        this.nearBottom = true;
        this.maxLines = 4000;
    }
    connectedCallback() {
        if (!this.shadowRoot) {
            this.root = this.attachShadow({ mode: 'open' });
        }
        else {
            this.root = this.shadowRoot;
        }
        this.render();
    }
    disconnectedCallback() {
        this.unlisten?.();
        this.unlisten = null;
    }
    render() {
        this.root.innerHTML = `
      <style>
        :host { display: flex; flex-direction: column; height: 100%; min-height: 0;
               min-width: 0; width: 100%; box-sizing: border-box;
               font-family: var(--font, system-ui, sans-serif); }
        /* Тулбар ПЕРЕНОСИТСЯ, а не выдавливает кнопки за край.
           Причина дефекта (Android, 03.12.2026): строка была flex-nowrap, у
           подсказки не было min-width, а spacer жадно забирал остаток — при
           узком экране суммарная ширина кнопок превышала контейнер, и правый
           край обрезался родительским overflow:hidden. Перенос делает обрезку
           структурно невозможной при любой ширине, без медиа-запросов хоста. */
        .toolbar { display: flex; flex-wrap: wrap; align-items: center; gap: 8px;
                   padding: 6px 10px; box-sizing: border-box; min-width: 0;
                   background: var(--logs-toolbar-bg, #2a2d2e);
                   border-bottom: 1px solid var(--border, #3a3d3e);
                   border-top-left-radius: 8px; border-top-right-radius: 8px; }
        .title { font-weight: 600; color: var(--text, #e0e0e0); font-size: 13px;
                 white-space: nowrap; flex: 0 0 auto; }
        .hint { color: var(--text-muted, #9a9a9a); font-size: 11px; overflow: hidden;
                text-overflow: ellipsis; white-space: nowrap;
                /* flex-grow заменяет прежний .spacer: подсказка забирает свободное
                   место, но может сжаться до нуля (min-width:0), не выталкивая
                   кнопки из строки. */
                flex: 1 1 120px; min-width: 0; }
        button { font: inherit; font-size: 12px; padding: 4px 10px; cursor: pointer;
                 border: 1px solid var(--border, #3a3d3e); border-radius: 6px;
                 background: var(--logs-btn-bg, #3a3d3e); color: var(--text, #e0e0e0);
                 flex: 0 0 auto; white-space: nowrap; }
        button:hover { filter: brightness(1.15); }
        textarea { flex: 1; resize: none; width: 100%; min-width: 0; box-sizing: border-box;
                   border: none; padding: 8px; background: var(--logs-area-bg, #1e1e1e);
                   color: var(--logs-area-text, #d4d4d4);
                   font-family: var(--mono-font, Consolas, monospace); font-size: 12px;
                   line-height: 1.45; outline: none;
                   border-bottom-left-radius: 8px; border-bottom-right-radius: 8px; }
      </style>
      <div class="toolbar">
        <span class="title">Логи системы</span>
        <span class="hint" id="hint"></span>
        <button id="copy">Копировать</button>
        <button id="share" style="display:none">Поделиться</button>
        <button id="save">Сохранить</button>
        <button id="clear">Очистить</button>
      </div>
      <textarea id="area" readonly spellcheck="false" placeholder="Здесь появится лог приложения…"></textarea>`;
        const area = this.root.getElementById('area');
        area.addEventListener('scroll', () => {
            this.nearBottom = area.scrollHeight - area.scrollTop - area.clientHeight < 40;
        });
        this.root.getElementById('copy').addEventListener('click', () => {
            void this.onCopy();
        });
        this.root.getElementById('share').addEventListener('click', () => {
            void this.onShare();
        });
        this.root.getElementById('save').addEventListener('click', () => {
            void this.onSave();
        });
        this.root.getElementById('clear').addEventListener('click', () => {
            this.onClear();
        });
        // Кнопка шаринга — только там, где системный шит существует (Android).
        // Проверка асинхронная: панель рендерится до готовности плагина.
        void isLogsShareSupported()
            .then((supported) => {
            if (!supported)
                return;
            const btn = this.root.getElementById('share');
            if (btn)
                btn.style.display = '';
        })
            .catch(() => {
            /* нет команды (старый плагин) — кнопка остаётся скрытой */
        });
        void getLastLogsPath()
            .then((p) => {
            if (p)
                this.root.getElementById('hint').textContent = `Файл: ${p}`;
        })
            .catch(() => { });
        void this.loadHistory();
        void onLogMessage((line) => this.appendLine(line))
            .then((u) => {
            this.unlisten = u;
        })
            .catch((e) => {
            logFront(`[logs-panel] не удалось подписаться на лог: ${String(e)}`);
        });
    }
    /**
     * Подтягивает строки, записанные ДО подписки (pre-Tauri старт, setup) —
     * иначе вкладка «Логи» выглядит пустой (core §2.5). Подписка идёт первой,
     * поэтому live-строки уже лежат в буфере; пересечение с хвостом файла
     * (максимальный суффикс history, совпадающий с префиксом буфера) вырезается,
     * чтобы не задвоить строки.
     */
    async loadHistory() {
        let history;
        try {
            history = (await readLogTail(this.maxLines)).split('\n').filter((l) => l.trim() !== '');
        }
        catch (e) {
            logFront(`[logs-panel] не удалось загрузить историю лога: ${String(e)}`);
            return;
        }
        if (history.length === 0)
            return;
        let overlap = 0;
        const maxOverlap = Math.min(history.length, this.lines.length);
        for (let n = maxOverlap; n > 0; n--) {
            if (history.slice(history.length - n).join('\n') === this.lines.slice(0, n).join('\n')) {
                overlap = n;
                break;
            }
        }
        this.lines = history.concat(this.lines.slice(overlap));
        this.nearBottom = true;
        this.renderLines();
    }
    renderLines() {
        const area = this.root.getElementById('area');
        if (!area)
            return;
        if (this.lines.length > this.maxLines) {
            this.lines = this.lines.slice(this.lines.length - this.maxLines);
        }
        area.value = this.lines.length ? `${this.lines.join('\n')}\n` : '';
        area.scrollTop = area.scrollHeight;
    }
    appendLine(line) {
        this.lines.push(line);
        const area = this.root.getElementById('area');
        if (!area)
            return;
        let trimmed = false;
        if (this.lines.length > this.maxLines) {
            const overflow = this.lines.length - this.maxLines;
            this.lines.splice(0, overflow);
            trimmed = true;
        }
        if (trimmed) {
            area.value = this.lines.join('\n');
        }
        else {
            area.value += `${line}\n`;
        }
        if (this.nearBottom) {
            area.scrollTop = area.scrollHeight;
        }
    }
    onClear() {
        this.lines = [];
        this.nearBottom = true;
        const area = this.root.getElementById('area');
        if (area) {
            area.value = '';
            area.scrollTop = 0;
        }
    }
    async onCopy() {
        const text = this.lines.join('\n');
        try {
            await navigator.clipboard.writeText(text);
            logFront(`[logs-panel] логи скопированы в буфер обмена (${this.lines.length} строк)`);
        }
        catch (e) {
            logFront(`[logs-panel] не удалось скопировать логи: ${String(e)}`);
        }
    }
    async onSave() {
        const content = this.lines.join('\n');
        const saved = await saveLogsToFile(content).catch(() => null);
        if (saved)
            logFront(`[logs-panel] логи сохранены в ${saved}`);
    }
    /**
     * Поделиться логами (Android share-sheet: Telegram, почта и т.п.).
     *
     * Источник — тот же буфер, что видит пользователь. Пустой буфер не
     * отправляем: отказ честно пишется и в UI-лог, и в системный лог —
     * юзер не должен решить, что файл ушёл.
     */
    async onShare() {
        if (this.lines.length === 0) {
            logFront('[logs-panel] «Поделиться» пропущено: буфер логов пуст');
            return;
        }
        try {
            const name = await shareLogsFile(this.lines.join('\n'));
            logFront(`[logs-panel] логи переданы в системный шит: ${name}`);
        }
        catch (e) {
            logFront(`[logs-panel] не удалось поделиться логами: ${String(e)}`);
        }
    }
}
if (!customElements.get('logs-panel')) {
    customElements.define('logs-panel', LogsPanel);
}
