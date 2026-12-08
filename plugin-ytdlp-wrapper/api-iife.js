// Generated from guest-js/ by esbuild (npm run build:global). Do not edit by hand.
"use strict";
(() => {
  // guest-js/shims/core.ts
  var g = window;
  function coreInvoke(...args) {
    const core = g.__TAURI__?.core;
    if (core?.invoke) return core.invoke(...args);
    const internals = g.__TAURI_INTERNALS__;
    if (internals?.invoke) return internals.invoke(...args);
    return Promise.reject(new Error("window.__TAURI__.core.invoke \u043D\u0435\u0434\u043E\u0441\u0442\u0443\u043F\u0435\u043D"));
  }
  function invoke(cmd, args) {
    return coreInvoke(cmd, args ?? {});
  }

  // guest-js/shims/dialog.ts
  var g2 = window;
  async function open(opts) {
    const dialog = g2.__TAURI__?.dialog;
    if (!dialog?.open) throw new Error("window.__TAURI__.dialog.open \u043D\u0435\u0434\u043E\u0441\u0442\u0443\u043F\u0435\u043D");
    return dialog.open(opts);
  }

  // guest-js/shims/event.ts
  var g3 = window;
  async function listen(name, cb) {
    const event = g3.__TAURI__?.event ?? g3.__TAURI_INTERNALS__?.event;
    if (!event?.listen) throw new Error("window.__TAURI__.event.listen \u043D\u0435\u0434\u043E\u0441\u0442\u0443\u043F\u0435\u043D");
    return event.listen(name, (e) => cb(e));
  }

  // guest-js/web-components.ts
  var STYLE = `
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
    return s.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;");
  }
  function toast(msg, kind = "success") {
    const el = document.createElement("div");
    el.textContent = msg;
    el.style.cssText = `position:fixed; right:16px; bottom:16px; z-index:5000; max-width:420px; padding:10px 14px;border-radius:8px; font:13px var(--font, system-ui, sans-serif); box-shadow:0 3px 14px rgba(0,0,0,.4);background:${kind === "success" ? "var(--primary, #4a90d9)" : "var(--danger, #b54242)"}; color:#fff;`;
    document.body.appendChild(el);
    setTimeout(() => el.remove(), 3500);
  }
  var YtdlpPanel = class extends HTMLElement {
    constructor() {
      super(...arguments);
      this.busy = false;
    }
    connectedCallback() {
      if (this.root) return;
      this.root = this.attachShadow({ mode: "open" });
      this.root.innerHTML = `
      <style>${STYLE}</style>
      <div>
        <h3 class="section-title">\u0423\u043F\u0440\u0430\u0432\u043B\u0435\u043D\u0438\u0435 yt-dlp</h3>
        <div class="row"><label>\u0421\u0442\u0430\u0442\u0443\u0441:</label><span id="status" class="hint">\u041F\u0440\u043E\u0432\u0435\u0440\u043A\u0430\u2026</span></div>
        <div class="row"><label>\u0412\u0435\u0440\u0441\u0438\u044F:</label><span id="version" class="hint">\u2014</span></div>
        <div class="row"><label>\u041F\u0443\u0442\u044C:</label><span id="path" class="hint" style="word-break:break-all; flex:1;"></span></div>
        <div class="row"><label>FFmpeg:</label><span id="ffmpeg" class="hint">\u2014</span></div>
        <div class="row"><label>Deno:</label><span id="deno" class="hint">\u2014</span></div>
        <div class="row">
          <label>\u041F\u0440\u043E\u043A\u0441\u0438:</label>
          <input type="text" id="proxyInput" placeholder="http://127.0.0.1:2080 (\u043F\u0443\u0441\u0442\u043E = \u043D\u0430\u043F\u0440\u044F\u043C\u0443\u044E)"
                 style="flex:1; min-width:180px;">
          <button id="setProxy">\u0421\u043E\u0445\u0440\u0430\u043D\u0438\u0442\u044C</button>
        </div>
        <h3 class="section-title" style="margin-top:12px;">\u041A\u0443\u043A\u0438\u0441\u044B YouTube (\u0430\u043D\u0442\u0438-\u0431\u043E\u0442)</h3>
        <div class="row">
          <label>\u0411\u0440\u0430\u0443\u0437\u0435\u0440:</label>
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
          <label>\u041F\u0430\u043F\u043A\u0430 User Data:</label>
          <input type="text" id="cookieProfileDir" placeholder="\u2026GoogleChromeUser Data \u2014 \u043B\u044E\u0431\u043E\u0439 Chromium-\u0444\u043E\u0440\u043A" style="flex:1; min-width:180px;">
          <button id="browseCookieDir">\u041E\u0431\u0437\u043E\u0440</button>
        </div>
        <div class="row">
          <button id="grabCookies" class="primary">\u0417\u0430\u0431\u0440\u0430\u0442\u044C \u043A\u0443\u043A\u0438\u0441\u044B</button>
          <button id="importCookies">\u0418\u043C\u043F\u043E\u0440\u0442 cookies.txt</button>
          <input type="file" id="cookiesFileInput" accept=".txt,text/plain" style="display:none;">
          <span id="cookieStatus" class="hint" style="flex:1; word-break:break-all;"></span>
        </div>
        <div class="hint" style="margin-top:6px;">
          \u0411\u0440\u0430\u0443\u0437\u0435\u0440 \u043C\u043E\u0436\u043D\u043E \u043D\u0435 \u0437\u0430\u043A\u0440\u044B\u0432\u0430\u0442\u044C: \u0432 \u0440\u0430\u0441\u0448\u0438\u0440\u0435\u043D\u0438\u0438 LocalBookmarksHub Sender \u043D\u0430\u0436\u043C\u0438
          \xAB\u0417\u0430\u0431\u0440\u0430\u0442\u044C \u043A\u0443\u043A\u0438\u0441\u044B YouTube\xBB \u2014 \u043E\u043D\u043E \u043E\u0442\u043F\u0440\u0430\u0432\u0438\u0442 \u0438\u0445 \u0432 \u043F\u0440\u0438\u043B\u043E\u0436\u0435\u043D\u0438\u0435. \xAB\u0418\u043C\u043F\u043E\u0440\u0442 cookies.txt\xBB \u2014
          \u0437\u0430\u043F\u0430\u0441\u043D\u043E\u0439 \u0432\u0430\u0440\u0438\u0430\u043D\u0442 \u0444\u0430\u0439\u043B\u043E\u043C. \xAB\u0417\u0430\u0431\u0440\u0430\u0442\u044C \u043A\u0443\u043A\u0438\u0441\u044B\xBB \u0447\u0438\u0442\u0430\u0435\u0442 \u0431\u0430\u0437\u0443 \u0431\u0440\u0430\u0443\u0437\u0435\u0440\u0430 \u043D\u0430\u043F\u0440\u044F\u043C\u0443\u044E \u0438
          \u0440\u0430\u0431\u043E\u0442\u0430\u0435\u0442, \u0442\u043E\u043B\u044C\u043A\u043E \u043A\u043E\u0433\u0434\u0430 \u0431\u0440\u0430\u0443\u0437\u0435\u0440 \u0437\u0430\u043A\u0440\u044B\u0442.
        </div>
        <div class="row" style="margin-top:10px;">
          <button id="install" class="primary">\u0423\u0441\u0442\u0430\u043D\u043E\u0432\u0438\u0442\u044C yt-dlp</button>
          <button id="checkUpdate" style="display:none;">\u041F\u0440\u043E\u0432\u0435\u0440\u0438\u0442\u044C \u043E\u0431\u043D\u043E\u0432\u043B\u0435\u043D\u0438\u0435</button>
          <button id="installUpdate" class="primary" style="display:none;">\u041E\u0431\u043D\u043E\u0432\u0438\u0442\u044C</button>
          <button id="installDeno">\u0423\u0441\u0442\u0430\u043D\u043E\u0432\u0438\u0442\u044C Deno</button>
          <button id="setDir">\u0418\u0437\u043C\u0435\u043D\u0438\u0442\u044C \u043F\u0443\u0442\u044C</button>
          <button id="setFfmpeg">\u041F\u0443\u0442\u044C \u043A FFmpeg</button>
        </div>
        <div id="progress" class="progress-container">
          <div class="progress-status" id="progressStatus">\u041F\u043E\u0434\u0433\u043E\u0442\u043E\u0432\u043A\u0430\u2026</div>
          <div class="progress-track"><div class="progress-bar" id="progressBar"></div></div>
        </div>
      </div>`;
      this.root.getElementById("install").addEventListener("click", () => this.onInstall());
      this.root.getElementById("checkUpdate").addEventListener("click", () => this.onCheckUpdate());
      this.root.getElementById("installUpdate").addEventListener("click", () => this.onInstallUpdate());
      this.root.getElementById("installDeno").addEventListener("click", () => this.onInstallDeno());
      this.root.getElementById("setDir").addEventListener("click", () => this.onSetDir());
      this.root.getElementById("setFfmpeg").addEventListener("click", () => this.onSetFfmpeg());
      this.root.getElementById("setProxy").addEventListener("click", () => this.onSetProxy());
      this.root.getElementById("browseCookieDir").addEventListener("click", () => this.onBrowseCookieDir());
      this.root.getElementById("grabCookies").addEventListener("click", () => this.onGrabCookies());
      this.root.getElementById("importCookies").addEventListener("click", () => {
        ;
        this.root.getElementById("cookiesFileInput").click();
      });
      this.root.getElementById("cookiesFileInput").addEventListener("change", (ev) => {
        void this.onImportCookies(ev);
      });
      void this.refresh();
    }
    disconnectedCallback() {
    }
    showProgress(on) {
      this.root.getElementById("progress").style.display = on ? "block" : "none";
    }
    setProgress(pct) {
      const bar = this.root.getElementById("progressBar");
      bar.style.width = `${pct}%`;
    }
    async refresh() {
      let st;
      try {
        st = await getYtdlpStatus();
      } catch (e) {
        this.root.getElementById("status").textContent = `\u041E\u0448\u0438\u0431\u043A\u0430: ${e}`;
        return;
      }
      this.root.getElementById("status").textContent = st.message;
      this.root.getElementById("version").textContent = st.version ?? "\u2014";
      this.root.getElementById("path").textContent = st.exe_path;
      const ffmpegEl = this.root.getElementById("ffmpeg");
      if (st.ffmpeg_installed) {
        ffmpegEl.innerHTML = `<span class="badge-ok">\u041D\u0430\u0439\u0434\u0435\u043D</span> ${esc(st.ffmpeg_path ?? "")}`;
      } else {
        ffmpegEl.innerHTML = '<span class="badge-warn">\u041D\u0435 \u043D\u0430\u0439\u0434\u0435\u043D (\u043D\u0443\u0436\u0435\u043D \u0434\u043B\u044F \u0441\u043A\u043B\u0435\u0439\u043A\u0438)</span>';
      }
      const denoEl = this.root.getElementById("deno");
      if (st.deno_installed) {
        denoEl.innerHTML = `<span class="badge-ok">\u0423\u0441\u0442\u0430\u043D\u043E\u0432\u043B\u0435\u043D</span> ${esc(st.deno_path ?? "")}`;
      } else {
        denoEl.innerHTML = '<span class="badge-warn">\u041D\u0435 \u0443\u0441\u0442\u0430\u043D\u043E\u0432\u043B\u0435\u043D (\u043D\u0443\u0436\u0435\u043D \u0434\u043B\u044F n-sig)</span>';
      }
      const proxyInput = this.root.getElementById("proxyInput");
      proxyInput.value = st.proxy ?? "";
      const cookieBrowser = this.root.getElementById("cookieBrowser");
      if (st.cookie_browser) cookieBrowser.value = st.cookie_browser;
      const cookieDir = this.root.getElementById("cookieProfileDir");
      cookieDir.value = st.cookie_profile_dir ?? "";
      const installed = st.installed;
      this.root.getElementById("install").style.display = installed ? "none" : "inline-block";
      this.root.getElementById("checkUpdate").style.display = installed ? "inline-block" : "none";
      this.root.getElementById("installUpdate").style.display = "none";
    }
    async onInstall() {
      if (this.busy) return;
      this.busy = true;
      const btn = this.root.getElementById("install");
      btn.disabled = true;
      this.showProgress(true);
      this.setProgress(0);
      this.root.getElementById("progressStatus").textContent = "\u0421\u043A\u0430\u0447\u0438\u0432\u0430\u043D\u0438\u0435 yt-dlp...";
      try {
        await installYtdlp();
        toast("yt-dlp \u0443\u0441\u0442\u0430\u043D\u043E\u0432\u043B\u0435\u043D!");
        await this.refresh();
      } catch (e) {
        toast(`\u041E\u0448\u0438\u0431\u043A\u0430 \u0443\u0441\u0442\u0430\u043D\u043E\u0432\u043A\u0438: ${e}`, "error");
      } finally {
        btn.disabled = false;
        this.busy = false;
        this.showProgress(false);
      }
    }
    async onCheckUpdate() {
      if (this.busy) return;
      this.busy = true;
      const btn = this.root.getElementById("checkUpdate");
      btn.disabled = true;
      try {
        const newVer = await checkYtdlpUpdate();
        if (newVer) {
          this.root.getElementById("status").textContent = `\u0414\u043E\u0441\u0442\u0443\u043F\u043D\u043E \u043E\u0431\u043D\u043E\u0432\u043B\u0435\u043D\u0438\u0435: ${newVer}`;
          this.root.getElementById("installUpdate").style.display = "inline-block";
        } else {
          this.root.getElementById("status").textContent = "yt-dlp \u0430\u043A\u0442\u0443\u0430\u043B\u0435\u043D";
        }
      } catch (e) {
        toast(`\u041E\u0448\u0438\u0431\u043A\u0430 \u043F\u0440\u043E\u0432\u0435\u0440\u043A\u0438: ${e}`, "error");
      } finally {
        btn.disabled = false;
        this.busy = false;
      }
    }
    async onInstallUpdate() {
      if (this.busy) return;
      this.busy = true;
      const btn = this.root.getElementById("installUpdate");
      btn.disabled = true;
      this.showProgress(true);
      this.setProgress(0);
      this.root.getElementById("progressStatus").textContent = "\u041E\u0431\u043D\u043E\u0432\u043B\u0435\u043D\u0438\u0435 yt-dlp...";
      try {
        await installYtdlpUpdate();
        toast("yt-dlp \u043E\u0431\u043D\u043E\u0432\u043B\u0451\u043D!");
        await this.refresh();
      } catch (e) {
        toast(`\u041E\u0448\u0438\u0431\u043A\u0430 \u043E\u0431\u043D\u043E\u0432\u043B\u0435\u043D\u0438\u044F: ${e}`, "error");
      } finally {
        btn.disabled = false;
        this.busy = false;
        this.showProgress(false);
      }
    }
    async onInstallDeno() {
      if (this.busy) return;
      this.busy = true;
      const btn = this.root.getElementById("installDeno");
      btn.disabled = true;
      this.showProgress(true);
      this.setProgress(0);
      this.root.getElementById("progressStatus").textContent = "\u0421\u043A\u0430\u0447\u0438\u0432\u0430\u043D\u0438\u0435 Deno...";
      try {
        await installDeno();
        toast("Deno \u0443\u0441\u0442\u0430\u043D\u043E\u0432\u043B\u0435\u043D!");
        await this.refresh();
      } catch (e) {
        toast(`\u041E\u0448\u0438\u0431\u043A\u0430 \u0443\u0441\u0442\u0430\u043D\u043E\u0432\u043A\u0438 Deno: ${e}`, "error");
      } finally {
        btn.disabled = false;
        this.busy = false;
        this.showProgress(false);
      }
    }
    async onSetDir() {
      try {
        const sel = await open({ directory: true });
        if (!sel) return;
        const path = Array.isArray(sel) ? sel[0] : sel;
        if (!path) return;
        await setYtdlpDir(path);
        toast("\u041F\u0443\u0442\u044C \u043A yt-dlp \u0438\u0437\u043C\u0435\u043D\u0451\u043D");
        await this.refresh();
      } catch (e) {
        toast(`\u041E\u0448\u0438\u0431\u043A\u0430: ${e}`, "error");
      }
    }
    async onSetFfmpeg() {
      try {
        const sel = await open({ directory: true });
        if (!sel) return;
        const path = Array.isArray(sel) ? sel[0] : sel;
        if (!path) return;
        await setFfmpegPath(path);
        toast("\u041F\u0443\u0442\u044C \u043A FFmpeg \u0438\u0437\u043C\u0435\u043D\u0451\u043D");
        await this.refresh();
      } catch (e) {
        toast(`\u041E\u0448\u0438\u0431\u043A\u0430: ${e}`, "error");
      }
    }
    async onSetProxy() {
      const input = this.root.getElementById("proxyInput");
      try {
        await setYtdlpProxy(input.value.trim());
        toast("\u041F\u0440\u043E\u043A\u0441\u0438 \u0434\u043B\u044F yt-dlp \u0441\u043E\u0445\u0440\u0430\u043D\u0451\u043D (\u043F\u0443\u0441\u0442\u043E = \u043A\u0430\u0447\u0430\u0442\u044C \u043D\u0430\u043F\u0440\u044F\u043C\u0443\u044E)");
        await this.refresh();
      } catch (e) {
        toast(`\u041E\u0448\u0438\u0431\u043A\u0430: ${e}`, "error");
      }
    }
    async onBrowseCookieDir() {
      try {
        const sel = await open({ directory: true });
        if (!sel) return;
        const path = Array.isArray(sel) ? sel[0] : sel;
        if (!path) return;
        this.root.getElementById("cookieProfileDir").value = path;
      } catch (e) {
        toast(`\u041E\u0448\u0438\u0431\u043A\u0430: ${e}`, "error");
      }
    }
    async onGrabCookies() {
      const btn = this.root.getElementById("grabCookies");
      const statusEl = this.root.getElementById("cookieStatus");
      const browser = this.root.getElementById("cookieBrowser").value;
      const dir = this.root.getElementById("cookieProfileDir").value.trim();
      if (btn.disabled) return;
      btn.disabled = true;
      statusEl.textContent = "\u0417\u0430\u0445\u0432\u0430\u0442 \u043A\u0443\u043A\u0438\u0441\u043E\u0432\u2026";
      try {
        const res = await grabYtdlpCookies(dir ? null : browser, dir || null);
        const parts = [`${res.count} \u043A\u0443\u043A\u0438\u0441\u043E\u0432 \u0434\u043B\u044F youtube.com \u2014 \u0438\u0441\u0442\u043E\u0447\u043D\u0438\u043A: ${res.source}`];
        if (res.notes.length) parts.push(res.notes.join(" "));
        statusEl.textContent = parts.join(". ");
        if (res.count > 0) {
          toast(`\u041A\u0443\u043A\u0438\u0441\u044B \u0441\u043E\u0445\u0440\u0430\u043D\u0435\u043D\u044B: ${res.count} \u0448\u0442.`);
        } else {
          toast(res.notes.join(" ") || "\u041A\u0443\u043A\u0438\u0441\u043E\u0432 \u043D\u0435 \u043D\u0430\u0439\u0434\u0435\u043D\u043E", "error");
        }
      } catch (e) {
        statusEl.textContent = "";
        toast(`\u041E\u0448\u0438\u0431\u043A\u0430: ${e}`, "error");
      } finally {
        btn.disabled = false;
      }
    }
    async onImportCookies(ev) {
      const input = ev.target;
      const file = input.files?.[0];
      if (!file) return;
      const statusEl = this.root.getElementById("cookieStatus");
      statusEl.textContent = `\u0427\u0438\u0442\u0430\u044E ${file.name}\u2026`;
      try {
        const text = await file.text();
        const res = await importYtdlpCookies(text);
        const parts = [`\u0418\u043C\u043F\u043E\u0440\u0442\u0438\u0440\u043E\u0432\u0430\u043D\u043E ${res.count} \u043A\u0443\u043A\u0438\u0441\u043E\u0432 \u0438\u0437 ${file.name}`];
        if (res.notes.length) parts.push(res.notes.join(" "));
        statusEl.textContent = parts.join(". ");
        if (res.notes.length) {
          toast(res.notes.join(" "), "error");
        } else if (res.count > 0) {
          toast(`cookies.txt \u0438\u043C\u043F\u043E\u0440\u0442\u0438\u0440\u043E\u0432\u0430\u043D: ${res.count} \u0448\u0442.`);
        }
      } catch (e) {
        statusEl.textContent = "";
        toast(`\u0418\u043C\u043F\u043E\u0440\u0442 \u043D\u0435 \u0443\u0434\u0430\u043B\u0441\u044F: ${e}`, "error");
      } finally {
        input.value = "";
      }
    }
  };
  var YtdlpDownloadPanel = class extends HTMLElement {
    constructor() {
      super(...arguments);
      this.busy = false;
    }
    connectedCallback() {
      if (this.root) return;
      this.root = this.attachShadow({ mode: "open" });
      this.root.innerHTML = `
      <style>${STYLE}</style>
      <div>
        <h3 class="section-title">\u0421\u043A\u0430\u0447\u0438\u0432\u0430\u043D\u0438\u0435 \u0432\u0438\u0434\u0435\u043E</h3>
        <div class="row">
          <label>URL \u0432\u0438\u0434\u0435\u043E:</label>
          <input type="text" id="url" placeholder="https://www.youtube.com/watch?v=..." style="flex:1; min-width:300px;">
        </div>
        <div class="row">
          <label>\u0424\u043E\u0440\u043C\u0430\u0442:</label>
          <select id="format">
            <option value="mp4">MP4 (\u0411\u0435\u0437 \u043A\u043E\u043D\u0432\u0435\u0440\u0442\u0430\u0446\u0438\u0438)</option>
            <option value="best">\u041B\u0443\u0447\u0448\u0438\u0439 (\u041B\u044E\u0431\u043E\u0439 \u0444\u043E\u0440\u043C\u0430\u0442)</option>
            <option value="mp3">\u0422\u043E\u043B\u044C\u043A\u043E \u0410\u0443\u0434\u0438\u043E (MP3)</option>
          </select>
          <label>\u041A\u0430\u0447\u0435\u0441\u0442\u0432\u043E:</label>
          <select id="quality">
            <option value="max">\u041C\u0430\u043A\u0441\u0438\u043C\u0430\u043B\u044C\u043D\u043E\u0435</option>
            <option value="1080">1080p</option>
            <option value="720">720p</option>
            <option value="480">480p</option>
            <option value="360">360p</option>
          </select>
        </div>
        <div class="row">
          <label>\u0410\u0432\u0442\u043E\u0440\u0438\u0437\u0430\u0446\u0438\u044F:</label>
          <select id="authMode">
            <option value="none">\u0411\u0435\u0437 \u0430\u0432\u0442\u043E\u0440\u0438\u0437\u0430\u0446\u0438\u0438</option>
            <option value="browser">\u0418\u0437 \u0431\u0440\u0430\u0443\u0437\u0435\u0440\u0430</option>
            <option value="file">Cookies.txt</option>
          </select>
          <span id="browserHint" class="hint" style="display:none; flex:1;">
            \u041A\u0443\u043A\u0438\u0441\u044B, \u0441\u043E\u0445\u0440\u0430\u043D\u0451\u043D\u043D\u044B\u0435 \u043D\u0430 \u0432\u043A\u043B\u0430\u0434\u043A\u0435 \u042E\u0442\u0443\u0431 (\xAB\u0417\u0430\u0431\u0440\u0430\u0442\u044C \u043A\u0443\u043A\u0438\u0441\u044B\xBB)
          </span>
          <select id="browserSelect" style="display:none;">
            <option value="chrome">Chrome</option>
            <option value="edge">Edge</option>
            <option value="firefox">Firefox</option>
            <option value="brave">Brave</option>
            <option value="opera">Opera</option>
            <option value="vivaldi">Vivaldi</option>
          </select>
          <input type="text" id="cookiesFile" placeholder="\u041F\u0443\u0442\u044C \u043A cookies.txt" style="display:none; flex:1;">
          <button id="browseCookies" style="display:none;">\u041E\u0431\u0437\u043E\u0440</button>
        </div>
        <div class="row">
          <label>\u0421\u043E\u0445\u0440\u0430\u043D\u0438\u0442\u044C \u0432:</label>
          <input type="text" id="outputDir" placeholder="\u041F\u0430\u043F\u043A\u0430 \u0434\u043B\u044F \u0441\u043E\u0445\u0440\u0430\u043D\u0435\u043D\u0438\u044F" style="flex:1;">
          <button id="browseDir">\u041E\u0431\u0437\u043E\u0440</button>
        </div>
        <div class="row" style="margin-top:10px;">
          <button id="download" class="primary" style="min-width:120px;">\u0421\u043A\u0430\u0447\u0430\u0442\u044C</button>
          <button id="cancel" class="danger" style="display:none;">\u041E\u0442\u043C\u0435\u043D\u0430</button>
        </div>
        <div id="progress" class="progress-container">
          <div class="progress-status" id="progressStatus">\u041E\u0436\u0438\u0434\u0430\u043D\u0438\u0435...</div>
          <div class="progress-track"><div class="progress-bar" id="progressBar"></div></div>
        </div>
      </div>`;
      this.root.getElementById("download").addEventListener("click", () => this.onDownload());
      this.root.getElementById("cancel").addEventListener("click", () => this.onCancel());
      this.root.getElementById("browseDir").addEventListener("click", () => this.onBrowseDir());
      this.root.getElementById("browseCookies").addEventListener("click", () => this.onBrowseCookies());
      this.root.getElementById("authMode").addEventListener("change", () => this.onAuthChange());
      const authMode = this.root.getElementById("authMode");
      authMode.addEventListener("change", () => this.onAuthChange());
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
      this.unlistenProgress = await listen("ytdlp:download-progress", (e) => {
        const pct = e.payload;
        const bar = this.root.getElementById("progressBar");
        bar.style.width = `${pct}%`;
      });
      this.unlistenStatus = await listen("ytdlp:download-status", (e) => {
        this.root.getElementById("progressStatus").textContent = e.payload;
      });
      this.unlistenFinished = await listen("ytdlp:download-finished", () => {
        this.root.getElementById("progressStatus").textContent = "\u0413\u043E\u0442\u043E\u0432\u043E! \u0412\u0438\u0434\u0435\u043E \u0441\u043A\u0430\u0447\u0430\u043D\u043E.";
        this.setBusy(false);
        toast("\u0412\u0438\u0434\u0435\u043E \u0443\u0441\u043F\u0435\u0448\u043D\u043E \u0441\u043A\u0430\u0447\u0430\u043D\u043E!");
      });
      this.unlistenError = await listen("ytdlp:download-error", (e) => {
        const msg = e.payload;
        this.root.getElementById("progressStatus").textContent = `\u041E\u0448\u0438\u0431\u043A\u0430: ${msg}`;
        this.setBusy(false);
        toast(`\u041E\u0448\u0438\u0431\u043A\u0430: ${msg}`, "error");
      });
      this.unlistenCancelled = await listen("ytdlp:download-cancelled", () => {
        this.root.getElementById("progressStatus").textContent = "\u041E\u0442\u043C\u0435\u043D\u0435\u043D\u043E";
        this.setBusy(false);
      });
    }
    async loadDefaults() {
      try {
        const cfg = await invoke("plugin:ytdlp|get_ytdlp_status", {});
        const outputDir = this.root.getElementById("outputDir");
        if (cfg.download_path) {
          outputDir.value = cfg.download_path;
        }
        if (cfg.cookie_browser || cfg.cookie_profile_dir) {
          const authMode = this.root.getElementById("authMode");
          authMode.value = "browser";
          this.onAuthChange();
        }
      } catch {
      }
    }
    onAuthChange() {
      const mode = this.root.getElementById("authMode").value;
      const browserHint = this.root.getElementById("browserHint");
      const browserSelect = this.root.getElementById("browserSelect");
      const cookiesFile = this.root.getElementById("cookiesFile");
      const browseCookies = this.root.getElementById("browseCookies");
      browserHint.style.display = mode === "browser" ? "inline" : "none";
      browserSelect.style.display = mode === "browser" ? "none" : "inline-block";
      cookiesFile.style.display = mode === "file" ? "inline-block" : "none";
      browseCookies.style.display = mode === "file" ? "inline-block" : "none";
    }
    setBusy(busy) {
      this.busy = busy;
      const dlBtn = this.root.getElementById("download");
      const cancelBtn = this.root.getElementById("cancel");
      dlBtn.disabled = busy;
      dlBtn.style.display = busy ? "none" : "inline-block";
      cancelBtn.style.display = busy ? "inline-block" : "none";
      this.root.getElementById("progress").style.display = busy ? "block" : "none";
    }
    async onBrowseDir() {
      try {
        const sel = await open({ directory: true });
        if (!sel) return;
        const path = Array.isArray(sel) ? sel[0] : sel;
        if (!path) return;
        this.root.getElementById("outputDir").value = path;
      } catch (e) {
        toast(`\u041E\u0448\u0438\u0431\u043A\u0430: ${e}`, "error");
      }
    }
    async onBrowseCookies() {
      try {
        const sel = await open({ filters: [{ name: "Text", extensions: ["txt"] }] });
        if (!sel) return;
        const path = Array.isArray(sel) ? sel[0] : sel;
        if (!path) return;
        this.root.getElementById("cookiesFile").value = path;
      } catch (e) {
        toast(`\u041E\u0448\u0438\u0431\u043A\u0430: ${e}`, "error");
      }
    }
    async onDownload() {
      if (this.busy) return;
      const url = this.root.getElementById("url").value.trim();
      if (!url) {
        toast("\u0412\u0432\u0435\u0434\u0438\u0442\u0435 URL \u0432\u0438\u0434\u0435\u043E", "error");
        return;
      }
      const format = this.root.getElementById("format").value;
      const quality = this.root.getElementById("quality").value;
      const outputDir = this.root.getElementById("outputDir").value.trim();
      const authMode = this.root.getElementById("authMode").value;
      const cookiesFile = this.root.getElementById("cookiesFile").value.trim();
      if (!outputDir) {
        toast("\u0423\u043A\u0430\u0436\u0438\u0442\u0435 \u043F\u0430\u043F\u043A\u0443 \u0434\u043B\u044F \u0441\u043E\u0445\u0440\u0430\u043D\u0435\u043D\u0438\u044F", "error");
        return;
      }
      if (authMode === "file" && !cookiesFile) {
        toast("\u0423\u043A\u0430\u0436\u0438\u0442\u0435 \u043F\u0443\u0442\u044C \u043A cookies.txt", "error");
        return;
      }
      this.setBusy(true);
      this.root.getElementById("progressBar").style.width = "0%";
      this.root.getElementById("progressStatus").textContent = "\u041F\u043E\u0434\u0433\u043E\u0442\u043E\u0432\u043A\u0430...";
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
          cookiesFile: authMode === "file" ? cookiesFile : null
        });
      } catch (e) {
        toast(`\u041E\u0448\u0438\u0431\u043A\u0430 \u0441\u043A\u0430\u0447\u0438\u0432\u0430\u043D\u0438\u044F: ${e}`, "error");
        this.setBusy(false);
      }
    }
    async onCancel() {
      try {
        await cancelDownload();
      } catch (e) {
        toast(`\u041E\u0448\u0438\u0431\u043A\u0430 \u043E\u0442\u043C\u0435\u043D\u044B: ${e}`, "error");
      }
    }
  };
  var YtdlpSubscriptionsPanel = class extends HTMLElement {
    constructor() {
      super(...arguments);
      this.channels = [];
      this.loading = false;
      this.query = "";
    }
    connectedCallback() {
      if (this.root) return;
      this.root = this.attachShadow({ mode: "open" });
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
        <h3 class="section-title">\u041F\u043E\u0434\u043F\u0438\u0441\u043A\u0438 YouTube</h3>
        <div class="row">
          <button id="load" class="primary">\u0417\u0430\u0433\u0440\u0443\u0437\u0438\u0442\u044C \u043F\u043E\u0434\u043F\u0438\u0441\u043A\u0438</button>
          <input type="text" id="search" placeholder="\u041F\u043E\u0438\u0441\u043A \u043F\u043E \u043D\u0430\u0437\u0432\u0430\u043D\u0438\u044E \u043A\u0430\u043D\u0430\u043B\u0430\u2026"
                 style="flex:1; min-width:220px;" disabled>
          <span id="count" class="subs-count"></span>
        </div>
        <div id="status" class="hint" style="margin-top:8px;">
          \u041A\u0443\u043A\u0438\u0441\u044B \u2014 \xAB\u0417\u0430\u0431\u0440\u0430\u0442\u044C \u043A\u0443\u043A\u0438\u0441\u044B YouTube\xBB \u0432 \u0440\u0430\u0441\u0448\u0438\u0440\u0435\u043D\u0438\u0438 LocalBookmarksHub Sender
          (\u0431\u0440\u0430\u0443\u0437\u0435\u0440 \u043C\u043E\u0436\u043D\u043E \u043D\u0435 \u0437\u0430\u043A\u0440\u044B\u0432\u0430\u0442\u044C) \u0438\u043B\u0438 \xAB\u0418\u043C\u043F\u043E\u0440\u0442 cookies.txt\xBB; \u043F\u0440\u043E\u043A\u0441\u0438 \u2014 \u043F\u043E\u043B\u0435
          \xAB\u041F\u0440\u043E\u043A\u0441\u0438\xBB \u0432\u044B\u0448\u0435 (\u043F\u0440\u0438\u043C\u0435\u043D\u044F\u0435\u0442\u0441\u044F \u0438 \u043A \u043F\u043E\u0434\u043F\u0438\u0441\u043A\u0430\u043C).
        </div>
        <div id="listWrap" class="subs-list" style="display:none;">
          <div id="list" class="subs-scroll"></div>
        </div>
      </div>`;
      this.root.getElementById("load").addEventListener("click", () => this.onLoad());
      this.root.getElementById("search").addEventListener("input", () => this.onSearch());
      void this.restoreCache();
    }
    // Показать последний сохранённый список сразу после открытия вкладки.
    async restoreCache() {
      try {
        const cached = await loadSubscriptionChannels();
        if (!cached.length || this.channels.length) return;
        this.channels = cached;
        this.root.getElementById("search").disabled = false;
        this.root.getElementById("status").textContent = `\u0421\u043F\u0438\u0441\u043E\u043A \u0438\u0437 \u043A\u044D\u0448\u0430: ${cached.length} \u043A\u0430\u043D\u0430\u043B\u043E\u0432. \xAB\u0417\u0430\u0433\u0440\u0443\u0437\u0438\u0442\u044C \u043F\u043E\u0434\u043F\u0438\u0441\u043A\u0438\xBB \u043E\u0431\u043D\u043E\u0432\u0438\u0442 \u0435\u0433\u043E.`;
        this.renderList();
      } catch {
      }
    }
    onSearch() {
      const input = this.root.getElementById("search");
      this.query = input.value.trim().toLowerCase();
      this.renderList();
    }
    async onLoad() {
      if (this.loading) return;
      this.loading = true;
      const btn = this.root.getElementById("load");
      const status = this.root.getElementById("status");
      btn.disabled = true;
      btn.textContent = "\u0417\u0430\u0433\u0440\u0443\u0436\u0430\u044E\u2026";
      status.textContent = "\u041E\u0431\u043D\u043E\u0432\u043B\u044F\u044E \u043A\u0443\u043A\u0438\u0441\u044B \u0438\u0437 \u0440\u0430\u0441\u0448\u0438\u0440\u0435\u043D\u0438\u044F\u2026";
      try {
        await invoke("request_youtube_cookies");
      } catch {
      }
      status.textContent = "\u0417\u0430\u043F\u0440\u0430\u0448\u0438\u0432\u0430\u044E feed/channels \u0447\u0435\u0440\u0435\u0437 yt-dlp\u2026";
      try {
        this.channels = await fetchSubscriptionChannels();
        this.root.getElementById("search").disabled = false;
        status.textContent = "";
        this.renderList();
      } catch (e) {
        this.channels = [];
        status.innerHTML = `<span class="badge-err">${esc(String(e))}</span>`;
        this.renderList();
      } finally {
        this.loading = false;
        btn.disabled = false;
        btn.textContent = "\u0417\u0430\u0433\u0440\u0443\u0437\u0438\u0442\u044C \u043F\u043E\u0434\u043F\u0438\u0441\u043A\u0438";
      }
    }
    renderList() {
      const wrap = this.root.getElementById("listWrap");
      const list = this.root.getElementById("list");
      const count = this.root.getElementById("count");
      if (!this.channels.length) {
        wrap.style.display = "none";
        list.innerHTML = "";
        count.textContent = "";
        return;
      }
      const filtered = this.query ? this.channels.filter((c) => c.title.toLowerCase().includes(this.query)) : this.channels;
      count.textContent = `${filtered.length} \u0438\u0437 ${this.channels.length}`;
      wrap.style.display = "block";
      if (!filtered.length) {
        list.innerHTML = `<div class="subs-empty">\u041D\u0438\u0447\u0435\u0433\u043E \u043D\u0435 \u043D\u0430\u0439\u0434\u0435\u043D\u043E \u043F\u043E \u0437\u0430\u043F\u0440\u043E\u0441\u0443 \xAB${esc(this.query)}\xBB</div>`;
        return;
      }
      list.innerHTML = filtered.map((c) => {
        const avatar = c.thumbnail ? `<img src="${esc(c.thumbnail)}" alt="" loading="lazy">` : `<div class="subs-avatar"></div>`;
        return `<div class="subs-item">${avatar}<a class="name" href="${esc(c.url)}" data-url="${esc(c.url)}" title="${esc(c.title)}">${esc(c.title)}</a></div>`;
      }).join("");
      list.querySelectorAll("a.name").forEach((a) => {
        a.addEventListener("click", (ev) => {
          ev.preventDefault();
          this.openUrl(a.dataset.url ?? "");
        });
      });
    }
    openUrl(url) {
      if (!url) return;
      const tauri = window.__TAURI__;
      if (tauri?.shell?.open) {
        void tauri.shell.open(url).catch((e) => toast(`\u041D\u0435 \u0443\u0434\u0430\u043B\u043E\u0441\u044C \u043E\u0442\u043A\u0440\u044B\u0442\u044C \u0441\u0441\u044B\u043B\u043A\u0443: ${e}`, "error"));
      } else {
        window.open(url, "_blank");
      }
    }
  };
  if (!customElements.get("ytdlp-panel")) {
    customElements.define("ytdlp-panel", YtdlpPanel);
  }
  if (!customElements.get("ytdlp-download-panel")) {
    customElements.define("ytdlp-download-panel", YtdlpDownloadPanel);
  }
  if (!customElements.get("ytdlp-subscriptions-panel")) {
    customElements.define("ytdlp-subscriptions-panel", YtdlpSubscriptionsPanel);
  }

  // guest-js/index.ts
  function getYtdlpStatus() {
    return invoke("plugin:ytdlp|get_ytdlp_status");
  }
  function installYtdlp() {
    return invoke("plugin:ytdlp|install_ytdlp");
  }
  function checkYtdlpUpdate() {
    return invoke("plugin:ytdlp|check_ytdlp_update");
  }
  function installYtdlpUpdate() {
    return invoke("plugin:ytdlp|install_ytdlp_update");
  }
  function setYtdlpDir(path) {
    return invoke("plugin:ytdlp|set_ytdlp_dir", { path });
  }
  function setFfmpegPath(path) {
    return invoke("plugin:ytdlp|set_ffmpeg_path", { path });
  }
  function setYtdlpProxy(proxy) {
    return invoke("plugin:ytdlp|set_ytdlp_proxy", { proxy });
  }
  function grabYtdlpCookies(browser, profileDir) {
    return invoke("plugin:ytdlp|grab_ytdlp_cookies", {
      browser,
      profileDir
    });
  }
  function importYtdlpCookies(content) {
    return invoke("plugin:ytdlp|import_ytdlp_cookies", { content });
  }
  function fetchSubscriptionChannels() {
    return invoke("plugin:ytdlp|fetch_subscription_channels");
  }
  function loadSubscriptionChannels() {
    return invoke("plugin:ytdlp|load_subscription_channels");
  }
  function installDeno() {
    return invoke("plugin:ytdlp|install_deno");
  }
  function fetchVideoInfo(url) {
    return invoke("plugin:ytdlp|fetch_video_info", { url });
  }
  function downloadVideo(params) {
    return invoke("plugin:ytdlp|download_video", {
      url: params.url,
      format: params.format,
      quality: params.quality,
      outputDir: params.outputDir,
      authMode: params.authMode,
      browser: params.browser ?? null,
      cookiesFile: params.cookiesFile ?? null
    });
  }
  function cancelDownload() {
    return invoke("plugin:ytdlp|cancel_download");
  }

  // guest-js/iife-entry.ts
  var g4 = window;
  if ("__TAURI__" in window) {
    const tauri = g4.__TAURI__;
    if (tauri && !tauri["ytdlp"]) {
      Object.defineProperty(tauri, "ytdlp", {
        configurable: true,
        value: {
          cancelDownload,
          checkYtdlpUpdate,
          downloadVideo,
          fetchVideoInfo,
          getYtdlpStatus,
          installDeno,
          installYtdlp,
          installYtdlpUpdate,
          setFfmpegPath,
          setYtdlpDir
        }
      });
    }
  }
})();
