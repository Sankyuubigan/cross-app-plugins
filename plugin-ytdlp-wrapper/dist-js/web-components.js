import { cancelDownload, checkYtdlpUpdate, downloadVideo, fetchSubscriptionChannels, getYtdlpStatus, grabYtdlpCookies, importYtdlpCookies, installDeno, installYtdlp, installYtdlpUpdate, loadSubscriptionChannels, setFfmpegPath, setYtdlpDir, setYtdlpProxy, } from './index';
import { invoke } from '@tauri-apps/api/core';
import { open as openDialog } from '@tauri-apps/plugin-dialog';
import { listen } from '@tauri-apps/api/event';
const STYLE = `
  :host { display: block; color: var(--text, #eee); font-family: var(--font, system-ui, sans-serif); font-size: 13px; }
  .row { display: flex; gap: 8px; align-items: center; flex-wrap: wrap; }
  .row + .row { margin-top: 8px; }
  label { color: var(--text-muted, #999); min-width: 80px; }
  button { padding: 6px 12px; cursor: pointer; border-radius: 6px; border: 1px solid var(--border, #333);
           background: var(--bg-elevated, #2a2a2a); color: var(--text, #eee); font: inherit; font-size: 13px; }
  button.primary { background: var(--primary, #4a90d9); color: #fff; border-color: var(--primary, #4a90d9); }
  button.danger { background: var(--danger, #b54242); color: #fff; border-color: var(--danger, #b54242); }
  button:disabled { opacity: .5; cursor: default; }
  select, input[type=text] { padding: 6px; border-radius: 6px; border: 1px solid var(--border, #333);
           background: var(--bg-elevated, #1c1c1c); color: var(--text, #eee); font: inherit; font-size: 13px; }
  .progress-container { display: none; margin-top: 10px; }
  .progress-status { color: var(--text-muted, #999); font-size: 12px; margin-bottom: 5px; word-break: break-all; }
  .progress-track { height: 8px; border-radius: 6px; background: var(--border, #333); overflow: hidden; }
  .progress-bar { height: 100%; width: 0%; background: var(--primary, #4a90d9); transition: width .1s linear; }
  .hint { color: var(--text-muted, #999); font-size: 12px; white-space: pre-line; }
  .badge-ok { color: #4caf50; }
  .badge-err { color: #b54242; }
  .badge-warn { color: #ff9800; }
  .section-title { font-size: 15px; font-weight: 600; color: var(--text, #eee); margin: 0 0 10px 0; }
`;
function esc(s) {
    return s.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;').replace(/"/g, '&quot;');
}
function formatBytes(n) {
    if (!isFinite(n) || n <= 0)
        return '0 B';
    const units = ['B', 'KB', 'MB', 'GB'];
    let i = 0;
    while (n >= 1024 && i < units.length - 1) {
        n /= 1024;
        i++;
    }
    return `${n.toFixed(1)} ${units[i]}`;
}
function toast(msg, kind = 'success') {
    const el = document.createElement('div');
    el.textContent = msg;
    el.style.cssText =
        `position:fixed; right:16px; bottom:16px; z-index:5000; max-width:420px; padding:10px 14px;` +
            `border-radius:8px; font:13px var(--font, system-ui, sans-serif); box-shadow:0 3px 14px rgba(0,0,0,.4);` +
            `background:${kind === 'success' ? 'var(--primary, #4a90d9)' : 'var(--danger, #b54242)'}; color:#fff;`;
    document.body.appendChild(el);
    setTimeout(() => el.remove(), 3500);
}
// ─────────────────────────────────────────────────────────────────────────────
// <ytdlp-panel> — статус/установка/обновление yt-dlp
// ─────────────────────────────────────────────────────────────────────────────
class YtdlpPanel extends HTMLElement {
    constructor() {
        super(...arguments);
        this.busy = false;
    }
    connectedCallback() {
        if (this.root)
            return;
        this.root = this.attachShadow({ mode: 'open' });
        this.root.innerHTML = `
      <style>${STYLE}</style>
      <div>
        <h3 class="section-title">Управление yt-dlp</h3>
        <div class="row"><label>Статус:</label><span id="status" class="hint">Проверка…</span></div>
        <div class="row"><label>Версия:</label><span id="version" class="hint">—</span></div>
        <div class="row"><label>Путь:</label><span id="path" class="hint" style="word-break:break-all; flex:1;"></span></div>
        <div class="row"><label>FFmpeg:</label><span id="ffmpeg" class="hint">—</span></div>
        <div class="row"><label>Deno:</label><span id="deno" class="hint">—</span></div>
        <div class="row">
          <label>Прокси:</label>
          <input type="text" id="proxyInput" placeholder="http://127.0.0.1:2080 (пусто = напрямую)"
                 style="flex:1; min-width:180px;">
          <button id="setProxy">Сохранить</button>
        </div>
        <h3 class="section-title" style="margin-top:12px;">Кукисы YouTube (анти-бот)</h3>
        <div class="row">
          <label>Браузер:</label>
          <select id="cookieBrowser">
            <option value="chrome">Chrome</option>
            <option value="edge">Edge</option>
            <option value="firefox">Firefox</option>
            <option value="brave">Brave</option>
            <option value="opera">Opera</option>
            <option value="opera_gx">Opera GX</option>
            <option value="vivaldi">Vivaldi</option>
            <option value="chromium">Chromium</option>
            <option value="arc">Arc</option>
            <option value="librewolf">LibreWolf</option>
            <option value="zen">Zen</option>
          </select>
        </div>
        <div class="row">
          <label>Папка User Data:</label>
          <input type="text" id="cookieProfileDir" placeholder="…\Google\Chrome\User Data — любой Chromium-форк" style="flex:1; min-width:180px;">
          <button id="browseCookieDir">Обзор</button>
        </div>
        <div class="row">
          <button id="grabCookies" class="primary">Забрать кукисы</button>
          <button id="importCookies">Импорт cookies.txt</button>
          <input type="file" id="cookiesFileInput" accept=".txt,text/plain" style="display:none;">
          <span id="cookieStatus" class="hint" style="flex:1; word-break:break-all;"></span>
        </div>
        <div class="hint" style="margin-top:6px;">
          Браузер можно не закрывать: в расширении LocalBookmarksHub Sender нажми
          «Забрать кукисы YouTube» — оно отправит их в приложение. «Импорт cookies.txt» —
          запасной вариант файлом. «Забрать кукисы» читает базу браузера напрямую и
          работает, только когда браузер закрыт.
        </div>
        <div class="row" style="margin-top:10px;">
          <button id="install" class="primary">Установить yt-dlp</button>
          <button id="checkUpdate" style="display:none;">Проверить обновление</button>
          <button id="installUpdate" class="primary" style="display:none;">Обновить</button>
          <button id="installDeno">Установить Deno</button>
          <button id="setDir">Изменить путь</button>
          <button id="setFfmpeg">Путь к FFmpeg</button>
        </div>
        <div id="progress" class="progress-container">
          <div class="progress-status" id="progressStatus">Подготовка…</div>
          <div class="progress-track"><div class="progress-bar" id="progressBar"></div></div>
        </div>
      </div>`;
        this.root.getElementById('install').addEventListener('click', () => this.onInstall());
        this.root.getElementById('checkUpdate').addEventListener('click', () => this.onCheckUpdate());
        this.root.getElementById('installUpdate').addEventListener('click', () => this.onInstallUpdate());
        this.root.getElementById('installDeno').addEventListener('click', () => this.onInstallDeno());
        this.root.getElementById('setDir').addEventListener('click', () => this.onSetDir());
        this.root.getElementById('setFfmpeg').addEventListener('click', () => this.onSetFfmpeg());
        this.root.getElementById('setProxy').addEventListener('click', () => this.onSetProxy());
        this.root.getElementById('browseCookieDir').addEventListener('click', () => this.onBrowseCookieDir());
        this.root.getElementById('grabCookies').addEventListener('click', () => this.onGrabCookies());
        this.root.getElementById('importCookies').addEventListener('click', () => {
            ;
            this.root.getElementById('cookiesFileInput').click();
        });
        this.root.getElementById('cookiesFileInput').addEventListener('change', (ev) => {
            void this.onImportCookies(ev);
        });
        void this.refresh();
    }
    disconnectedCallback() { }
    showProgress(on) {
        this.root.getElementById('progress').style.display = on ? 'block' : 'none';
    }
    setProgress(pct) {
        const bar = this.root.getElementById('progressBar');
        bar.style.width = `${pct}%`;
    }
    async refresh() {
        let st;
        try {
            st = await getYtdlpStatus();
        }
        catch (e) {
            this.root.getElementById('status').textContent = `Ошибка: ${e}`;
            return;
        }
        this.root.getElementById('status').textContent = st.message;
        this.root.getElementById('version').textContent = st.version ?? '—';
        this.root.getElementById('path').textContent = st.exe_path;
        const ffmpegEl = this.root.getElementById('ffmpeg');
        if (st.ffmpeg_installed) {
            ffmpegEl.innerHTML = `<span class="badge-ok">Найден</span> ${esc(st.ffmpeg_path ?? '')}`;
        }
        else {
            ffmpegEl.innerHTML = '<span class="badge-warn">Не найден (нужен для склейки)</span>';
        }
        const denoEl = this.root.getElementById('deno');
        if (st.deno_installed) {
            denoEl.innerHTML = `<span class="badge-ok">Установлен</span> ${esc(st.deno_path ?? '')}`;
        }
        else {
            denoEl.innerHTML = '<span class="badge-warn">Не установлен (нужен для n-sig)</span>';
        }
        const proxyInput = this.root.getElementById('proxyInput');
        proxyInput.value = st.proxy ?? '';
        // Префилл источника кукисов (сохранён командой grab_ytdlp_cookies).
        const cookieBrowser = this.root.getElementById('cookieBrowser');
        if (st.cookie_browser)
            cookieBrowser.value = st.cookie_browser;
        const cookieDir = this.root.getElementById('cookieProfileDir');
        cookieDir.value = st.cookie_profile_dir ?? '';
        const installed = st.installed;
        this.root.getElementById('install').style.display = installed ? 'none' : 'inline-block';
        this.root.getElementById('checkUpdate').style.display = installed ? 'inline-block' : 'none';
        this.root.getElementById('installUpdate').style.display = 'none';
    }
    async onInstall() {
        if (this.busy)
            return;
        this.busy = true;
        const btn = this.root.getElementById('install');
        btn.disabled = true;
        this.showProgress(true);
        this.setProgress(0);
        this.root.getElementById('progressStatus').textContent = 'Скачивание yt-dlp...';
        try {
            await installYtdlp();
            toast('yt-dlp установлен!');
            await this.refresh();
        }
        catch (e) {
            toast(`Ошибка установки: ${e}`, 'error');
        }
        finally {
            btn.disabled = false;
            this.busy = false;
            this.showProgress(false);
        }
    }
    async onCheckUpdate() {
        if (this.busy)
            return;
        this.busy = true;
        const btn = this.root.getElementById('checkUpdate');
        btn.disabled = true;
        try {
            const newVer = await checkYtdlpUpdate();
            if (newVer) {
                this.root.getElementById('status').textContent = `Доступно обновление: ${newVer}`;
                this.root.getElementById('installUpdate').style.display = 'inline-block';
            }
            else {
                this.root.getElementById('status').textContent = 'yt-dlp актуален';
            }
        }
        catch (e) {
            toast(`Ошибка проверки: ${e}`, 'error');
        }
        finally {
            btn.disabled = false;
            this.busy = false;
        }
    }
    async onInstallUpdate() {
        if (this.busy)
            return;
        this.busy = true;
        const btn = this.root.getElementById('installUpdate');
        btn.disabled = true;
        this.showProgress(true);
        this.setProgress(0);
        this.root.getElementById('progressStatus').textContent = 'Обновление yt-dlp...';
        try {
            await installYtdlpUpdate();
            toast('yt-dlp обновлён!');
            await this.refresh();
        }
        catch (e) {
            toast(`Ошибка обновления: ${e}`, 'error');
        }
        finally {
            btn.disabled = false;
            this.busy = false;
            this.showProgress(false);
        }
    }
    async onInstallDeno() {
        if (this.busy)
            return;
        this.busy = true;
        const btn = this.root.getElementById('installDeno');
        btn.disabled = true;
        this.showProgress(true);
        this.setProgress(0);
        this.root.getElementById('progressStatus').textContent = 'Скачивание Deno...';
        try {
            await installDeno();
            toast('Deno установлен!');
            await this.refresh();
        }
        catch (e) {
            toast(`Ошибка установки Deno: ${e}`, 'error');
        }
        finally {
            btn.disabled = false;
            this.busy = false;
            this.showProgress(false);
        }
    }
    async onSetDir() {
        try {
            const sel = await openDialog({ directory: true });
            if (!sel)
                return;
            const path = Array.isArray(sel) ? sel[0] : sel;
            if (!path)
                return;
            await setYtdlpDir(path);
            toast('Путь к yt-dlp изменён');
            await this.refresh();
        }
        catch (e) {
            toast(`Ошибка: ${e}`, 'error');
        }
    }
    async onSetFfmpeg() {
        try {
            const sel = await openDialog({ directory: true });
            if (!sel)
                return;
            const path = Array.isArray(sel) ? sel[0] : sel;
            if (!path)
                return;
            await setFfmpegPath(path);
            toast('Путь к FFmpeg изменён');
            await this.refresh();
        }
        catch (e) {
            toast(`Ошибка: ${e}`, 'error');
        }
    }
    async onSetProxy() {
        const input = this.root.getElementById('proxyInput');
        try {
            await setYtdlpProxy(input.value.trim());
            toast('Прокси для yt-dlp сохранён (пусто = качать напрямую)');
            await this.refresh();
        }
        catch (e) {
            toast(`Ошибка: ${e}`, 'error');
        }
    }
    async onBrowseCookieDir() {
        try {
            const sel = await openDialog({ directory: true });
            if (!sel)
                return;
            const path = Array.isArray(sel) ? sel[0] : sel;
            if (!path)
                return;
            this.root.getElementById('cookieProfileDir').value = path;
        }
        catch (e) {
            toast(`Ошибка: ${e}`, 'error');
        }
    }
    async onGrabCookies() {
        const btn = this.root.getElementById('grabCookies');
        const statusEl = this.root.getElementById('cookieStatus');
        const browser = this.root.getElementById('cookieBrowser').value;
        const dir = this.root.getElementById('cookieProfileDir').value.trim();
        if (btn.disabled)
            return;
        btn.disabled = true;
        statusEl.textContent = 'Захват кукисов…';
        try {
            // Папка User Data приоритетнее имени браузера (любой Chromium-форк,
            // как в dpi_gui). Значения кукисов сюда не приходят — только количества.
            const res = await grabYtdlpCookies(dir ? null : browser, dir || null);
            const parts = [`${res.count} кукисов для youtube.com — источник: ${res.source}`];
            if (res.notes.length)
                parts.push(res.notes.join(' '));
            statusEl.textContent = parts.join('. ');
            if (res.count > 0) {
                toast(`Кукисы сохранены: ${res.count} шт.`);
            }
            else {
                toast(res.notes.join(' ') || 'Кукисов не найдено', 'error');
            }
        }
        catch (e) {
            statusEl.textContent = '';
            toast(`Ошибка: ${e}`, 'error');
        }
        finally {
            btn.disabled = false;
        }
    }
    async onImportCookies(ev) {
        const input = ev.target;
        const file = input.files?.[0];
        if (!file)
            return;
        const statusEl = this.root.getElementById('cookieStatus');
        statusEl.textContent = `Читаю ${file.name}…`;
        try {
            const text = await file.text();
            const res = await importYtdlpCookies(text);
            const parts = [`Импортировано ${res.count} кукисов из ${file.name}`];
            if (res.notes.length)
                parts.push(res.notes.join(' '));
            statusEl.textContent = parts.join('. ');
            if (res.notes.length) {
                toast(res.notes.join(' '), 'error');
            }
            else if (res.count > 0) {
                toast(`cookies.txt импортирован: ${res.count} шт.`);
            }
        }
        catch (e) {
            statusEl.textContent = '';
            toast(`Импорт не удался: ${e}`, 'error');
        }
        finally {
            input.value = '';
        }
    }
}
// ─────────────────────────────────────────────────────────────────────────────
// <ytdlp-download-panel> — скачивание YouTube-видео
// ─────────────────────────────────────────────────────────────────────────────
class YtdlpDownloadPanel extends HTMLElement {
    constructor() {
        super(...arguments);
        this.busy = false;
    }
    connectedCallback() {
        if (this.root)
            return;
        this.root = this.attachShadow({ mode: 'open' });
        this.root.innerHTML = `
      <style>${STYLE}</style>
      <div>
        <h3 class="section-title">Скачивание видео</h3>
        <div class="row">
          <label>URL видео:</label>
          <input type="text" id="url" placeholder="https://www.youtube.com/watch?v=..." style="flex:1; min-width:300px;">
        </div>
        <div class="row">
          <label>Формат:</label>
          <select id="format">
            <option value="mp4">MP4 (Без конвертации)</option>
            <option value="best">Лучший (Любой формат)</option>
            <option value="mp3">Только Аудио (MP3)</option>
          </select>
          <label>Качество:</label>
          <select id="quality">
            <option value="max">Максимальное</option>
            <option value="1080">1080p</option>
            <option value="720">720p</option>
            <option value="480">480p</option>
            <option value="360">360p</option>
          </select>
        </div>
        <div class="row">
          <label>Авторизация:</label>
          <select id="authMode">
            <option value="none">Без авторизации</option>
            <option value="browser">Из браузера</option>
            <option value="file">Cookies.txt</option>
          </select>
          <span id="browserHint" class="hint" style="display:none; flex:1;">
            Кукисы, сохранённые на вкладке Ютуб («Забрать кукисы»)
          </span>
          <select id="browserSelect" style="display:none;">
            <option value="chrome">Chrome</option>
            <option value="edge">Edge</option>
            <option value="firefox">Firefox</option>
            <option value="brave">Brave</option>
            <option value="opera">Opera</option>
            <option value="vivaldi">Vivaldi</option>
          </select>
          <input type="text" id="cookiesFile" placeholder="Путь к cookies.txt" style="display:none; flex:1;">
          <button id="browseCookies" style="display:none;">Обзор</button>
        </div>
        <div class="row">
          <label>Сохранить в:</label>
          <input type="text" id="outputDir" placeholder="Папка для сохранения" style="flex:1;">
          <button id="browseDir">Обзор</button>
        </div>
        <div class="row" style="margin-top:10px;">
          <button id="download" class="primary" style="min-width:120px;">Скачать</button>
          <button id="cancel" class="danger" style="display:none;">Отмена</button>
        </div>
        <div id="progress" class="progress-container">
          <div class="progress-status" id="progressStatus">Ожидание...</div>
          <div class="progress-track"><div class="progress-bar" id="progressBar"></div></div>
        </div>
      </div>`;
        this.root.getElementById('download').addEventListener('click', () => this.onDownload());
        this.root.getElementById('cancel').addEventListener('click', () => this.onCancel());
        this.root.getElementById('browseDir').addEventListener('click', () => this.onBrowseDir());
        this.root.getElementById('browseCookies').addEventListener('click', () => this.onBrowseCookies());
        this.root.getElementById('authMode').addEventListener('change', () => this.onAuthChange());
        const authMode = this.root.getElementById('authMode');
        authMode.addEventListener('change', () => this.onAuthChange());
        void this.setupListeners();
        void this.loadDefaults();
    }
    disconnectedCallback() {
        this.unlisten?.();
        this.unlistenProgress?.();
        this.unlistenStatus?.();
        this.unlistenFinished?.();
        this.unlistenError?.();
        this.unlistenCancelled?.();
    }
    async setupListeners() {
        this.unlistenProgress = await listen('ytdlp:download-progress', (e) => {
            const pct = e.payload;
            const bar = this.root.getElementById('progressBar');
            bar.style.width = `${pct}%`;
        });
        this.unlistenStatus = await listen('ytdlp:download-status', (e) => {
            this.root.getElementById('progressStatus').textContent = e.payload;
        });
        this.unlistenFinished = await listen('ytdlp:download-finished', () => {
            this.root.getElementById('progressStatus').textContent = 'Готово! Видео скачано.';
            this.setBusy(false);
            toast('Видео успешно скачано!');
        });
        this.unlistenError = await listen('ytdlp:download-error', (e) => {
            const msg = e.payload;
            this.root.getElementById('progressStatus').textContent = `Ошибка: ${msg}`;
            this.setBusy(false);
            toast(`Ошибка: ${msg}`, 'error');
        });
        this.unlistenCancelled = await listen('ytdlp:download-cancelled', () => {
            this.root.getElementById('progressStatus').textContent = 'Отменено';
            this.setBusy(false);
        });
    }
    async loadDefaults() {
        try {
            const cfg = await invoke('plugin:ytdlp|get_ytdlp_status', {});
            const outputDir = this.root.getElementById('outputDir');
            if (cfg.download_path) {
                outputDir.value = cfg.download_path;
            }
            // Кукисы уже забраны — режим «Из браузера» по умолчанию: без кукисов
            // yt-dlp качает как аноним и упирается в anti-bot/троттлинг CDN
            // (проба 23:15: кукисы забраны, а скачивание прошло без --cookies).
            if (cfg.cookie_browser || cfg.cookie_profile_dir) {
                const authMode = this.root.getElementById('authMode');
                authMode.value = 'browser';
                this.onAuthChange();
            }
        }
        catch { /* ignore */ }
    }
    onAuthChange() {
        const mode = this.root.getElementById('authMode').value;
        const browserHint = this.root.getElementById('browserHint');
        const browserSelect = this.root.getElementById('browserSelect');
        const cookiesFile = this.root.getElementById('cookiesFile');
        const browseCookies = this.root.getElementById('browseCookies');
        // «Из браузера» использует кукисы, сохранённые на вкладке Ютуб
        // (rookie-захват как в dpi_gui) — выбор браузера в диалоге не нужен.
        browserHint.style.display = mode === 'browser' ? 'inline' : 'none';
        browserSelect.style.display = mode === 'browser' ? 'none' : 'inline-block';
        cookiesFile.style.display = mode === 'file' ? 'inline-block' : 'none';
        browseCookies.style.display = mode === 'file' ? 'inline-block' : 'none';
    }
    setBusy(busy) {
        this.busy = busy;
        const dlBtn = this.root.getElementById('download');
        const cancelBtn = this.root.getElementById('cancel');
        dlBtn.disabled = busy;
        dlBtn.style.display = busy ? 'none' : 'inline-block';
        cancelBtn.style.display = busy ? 'inline-block' : 'none';
        this.root.getElementById('progress').style.display = busy ? 'block' : 'none';
    }
    async onBrowseDir() {
        try {
            const sel = await openDialog({ directory: true });
            if (!sel)
                return;
            const path = Array.isArray(sel) ? sel[0] : sel;
            if (!path)
                return;
            this.root.getElementById('outputDir').value = path;
        }
        catch (e) {
            toast(`Ошибка: ${e}`, 'error');
        }
    }
    async onBrowseCookies() {
        try {
            const sel = await openDialog({ filters: [{ name: 'Text', extensions: ['txt'] }] });
            if (!sel)
                return;
            const path = Array.isArray(sel) ? sel[0] : sel;
            if (!path)
                return;
            this.root.getElementById('cookiesFile').value = path;
        }
        catch (e) {
            toast(`Ошибка: ${e}`, 'error');
        }
    }
    async onDownload() {
        if (this.busy)
            return;
        const url = this.root.getElementById('url').value.trim();
        if (!url) {
            toast('Введите URL видео', 'error');
            return;
        }
        const format = this.root.getElementById('format').value;
        const quality = this.root.getElementById('quality').value;
        const outputDir = this.root.getElementById('outputDir').value.trim();
        const authMode = this.root.getElementById('authMode').value;
        const cookiesFile = this.root.getElementById('cookiesFile').value.trim();
        if (!outputDir) {
            toast('Укажите папку для сохранения', 'error');
            return;
        }
        if (authMode === 'file' && !cookiesFile) {
            toast('Укажите путь к cookies.txt', 'error');
            return;
        }
        this.setBusy(true);
        this.root.getElementById('progressBar').style.width = '0%';
        this.root.getElementById('progressStatus').textContent = 'Подготовка...';
        try {
            await downloadVideo({
                url,
                format,
                quality,
                outputDir,
                authMode,
                // «Из браузера»: бэкенд сам подставит сохранённый cookies.txt
                // (вкладка Ютуб → «Забрать кукисы»).
                browser: null,
                cookiesFile: authMode === 'file' ? cookiesFile : null,
            });
        }
        catch (e) {
            toast(`Ошибка скачивания: ${e}`, 'error');
            this.setBusy(false);
        }
    }
    async onCancel() {
        try {
            await cancelDownload();
        }
        catch (e) {
            toast(`Ошибка отмены: ${e}`, 'error');
        }
    }
}
// ─────────────────────────────────────────────────────────────────────────────
// <ytdlp-subscriptions-panel> — каналы подписок аккаунта + поиск по названию
// ─────────────────────────────────────────────────────────────────────────────
class YtdlpSubscriptionsPanel extends HTMLElement {
    constructor() {
        super(...arguments);
        this.channels = [];
        this.loading = false;
        this.query = '';
    }
    connectedCallback() {
        if (this.root)
            return;
        this.root = this.attachShadow({ mode: 'open' });
        this.root.innerHTML = `
      <style>${STYLE}
        .subs-list { margin-top: 10px; border: 1px solid var(--border, #333); border-radius: 8px; overflow: hidden; }
        .subs-scroll { max-height: 420px; overflow-y: auto; }
        .subs-item { display: flex; align-items: center; gap: 10px; padding: 6px 10px;
                     border-top: 1px solid var(--border, #2c2c2c); }
        .subs-item:first-child { border-top: none; }
        .subs-item img, .subs-avatar { width: 32px; height: 32px; border-radius: 50%;
                     object-fit: cover; background: #222; flex: 0 0 auto; }
        .subs-item .name { flex: 1; min-width: 0; overflow: hidden; text-overflow: ellipsis;
                     white-space: nowrap; cursor: pointer; color: var(--primary, #4a90d9); }
        .subs-item .name:hover { text-decoration: underline; }
        .subs-empty { padding: 14px; color: var(--text-muted, #999); }
        .subs-count { color: var(--text-muted, #999); font-size: 12px; }
      </style>
      <div>
        <h3 class="section-title">Подписки YouTube</h3>
        <div class="row">
          <button id="load" class="primary">Загрузить подписки</button>
          <input type="text" id="search" placeholder="Поиск по названию канала…"
                 style="flex:1; min-width:220px;" disabled>
          <span id="count" class="subs-count"></span>
        </div>
        <div id="status" class="hint" style="margin-top:8px;">
          Кукисы — «Забрать кукисы YouTube» в расширении LocalBookmarksHub Sender
          (браузер можно не закрывать) или «Импорт cookies.txt»; прокси — поле
          «Прокси» выше (применяется и к подпискам).
        </div>
        <div id="listWrap" class="subs-list" style="display:none;">
          <div id="list" class="subs-scroll"></div>
        </div>
      </div>`;
        this.root.getElementById('load').addEventListener('click', () => this.onLoad());
        this.root.getElementById('search').addEventListener('input', () => this.onSearch());
        void this.restoreCache();
    }
    // Показать последний сохранённый список сразу после открытия вкладки.
    async restoreCache() {
        try {
            const cached = await loadSubscriptionChannels();
            if (!cached.length || this.channels.length)
                return;
            this.channels = cached;
            this.root.getElementById('search').disabled = false;
            this.root.getElementById('status').textContent =
                `Список из кэша: ${cached.length} каналов. «Загрузить подписки» обновит его.`;
            this.renderList();
        }
        catch {
            // Кэш необязателен: без него компонент работает как раньше.
        }
    }
    onSearch() {
        const input = this.root.getElementById('search');
        this.query = input.value.trim().toLowerCase();
        this.renderList();
    }
    async onLoad() {
        if (this.loading)
            return;
        this.loading = true;
        const btn = this.root.getElementById('load');
        const status = this.root.getElementById('status');
        btn.disabled = true;
        btn.textContent = 'Загружаю…';
        status.textContent = 'Обновляю кукисы из расширения…';
        try {
            // YouTube ротирует cookie в браузере, и старый jar перестаёт логинить.
            // Просим расширение прислать актуальный; если его нет — тихо идём дальше
            // с сохранённым файлом.
            await invoke('request_youtube_cookies');
        }
        catch {
            // Расширение не подключено.
        }
        status.textContent = 'Запрашиваю feed/channels через yt-dlp…';
        try {
            this.channels = await fetchSubscriptionChannels();
            this.root.getElementById('search').disabled = false;
            status.textContent = '';
            this.renderList();
        }
        catch (e) {
            this.channels = [];
            status.innerHTML = `<span class="badge-err">${esc(String(e))}</span>`;
            this.renderList();
        }
        finally {
            this.loading = false;
            btn.disabled = false;
            btn.textContent = 'Загрузить подписки';
        }
    }
    renderList() {
        const wrap = this.root.getElementById('listWrap');
        const list = this.root.getElementById('list');
        const count = this.root.getElementById('count');
        if (!this.channels.length) {
            wrap.style.display = 'none';
            list.innerHTML = '';
            count.textContent = '';
            return;
        }
        const filtered = this.query
            ? this.channels.filter((c) => c.title.toLowerCase().includes(this.query))
            : this.channels;
        count.textContent = `${filtered.length} из ${this.channels.length}`;
        wrap.style.display = 'block';
        if (!filtered.length) {
            list.innerHTML = `<div class="subs-empty">Ничего не найдено по запросу «${esc(this.query)}»</div>`;
            return;
        }
        list.innerHTML = filtered
            .map((c) => {
            const avatar = c.thumbnail
                ? `<img src="${esc(c.thumbnail)}" alt="" loading="lazy">`
                : `<div class="subs-avatar"></div>`;
            return `<div class="subs-item">${avatar}<a class="name" href="${esc(c.url)}" data-url="${esc(c.url)}" title="${esc(c.title)}">${esc(c.title)}</a></div>`;
        })
            .join('');
        list.querySelectorAll('a.name').forEach((a) => {
            a.addEventListener('click', (ev) => {
                ev.preventDefault();
                this.openUrl(a.dataset.url ?? '');
            });
        });
    }
    openUrl(url) {
        if (!url)
            return;
        const tauri = window.__TAURI__;
        if (tauri?.shell?.open) {
            void tauri.shell.open(url).catch((e) => toast(`Не удалось открыть ссылку: ${e}`, 'error'));
        }
        else {
            window.open(url, '_blank');
        }
    }
}
if (!customElements.get('ytdlp-panel')) {
    customElements.define('ytdlp-panel', YtdlpPanel);
}
if (!customElements.get('ytdlp-download-panel')) {
    customElements.define('ytdlp-download-panel', YtdlpDownloadPanel);
}
if (!customElements.get('ytdlp-subscriptions-panel')) {
    customElements.define('ytdlp-subscriptions-panel', YtdlpSubscriptionsPanel);
}
export { esc, formatBytes, toast };
