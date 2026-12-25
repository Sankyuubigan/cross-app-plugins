// Web Component <proxy-channels-panel>: статус демона каналов + запуск/стоп.
// Общий UI для ProxyHydra и King Orch.
function invoke(cmd, args) {
  const core =
    (typeof window !== "undefined" && window.__TAURI__ && window.__TAURI__.core) ||
    (typeof window !== "undefined" && window.__TAURI_INTERNALS__) ||
    {};
  if (!core.invoke) return Promise.reject(new Error("Tauri invoke недоступен"));
  return core.invoke(cmd, args || {});
}

export class ProxyChannelsPanel extends HTMLElement {
  connectedCallback() {
    if (!this.shadowRoot) {
      this.attachShadow({ mode: "open" }).innerHTML =
        '<style>:host{display:block;font:14px system-ui;padding:12px}pre{background:#111;color:#ddd;padding:10px;border-radius:8px;overflow:auto;max-height:280px}button{margin-right:6px;padding:6px 10px;border-radius:6px;cursor:pointer}</style>' +
        '<h3>Каналы Hydra</h3><div><button data-a="status">Обновить</button><button data-a="start">Запустить</button><button data-a="stop">Стоп</button></div><pre>—</pre>';
      this.shadowRoot.querySelectorAll("button").forEach((b) => {
        b.addEventListener("click", async () => {
          const out = this.shadowRoot.querySelector("pre");
          try {
            const a = b.dataset.a;
            const r = a === "status"
              ? await invoke("plugin:proxy-channels|get_status")
              : await invoke("plugin:proxy-channels|" + a);
            out.textContent = JSON.stringify(r, null, 2);
          } catch (e) {
            out.textContent = String(e);
          }
        });
      });
    }
    this.refresh();
  }
  async refresh() {
    try {
      const r = await invoke("plugin:proxy-channels|get_status");
      const out = this.shadowRoot && this.shadowRoot.querySelector("pre");
      if (out) out.textContent = JSON.stringify(r, null, 2);
    } catch (e) {
      const out = this.shadowRoot && this.shadowRoot.querySelector("pre");
      if (out) out.textContent = String(e);
    }
  }
}

if (typeof customElements !== "undefined" && !customElements.get("proxy-channels-panel")) {
  customElements.define("proxy-channels-panel", ProxyChannelsPanel);
}
