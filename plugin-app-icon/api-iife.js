// api-iife.js — минимальный vanilla-канал плагина (desktop и mobile).
// window.__appIcon.{list,get,set}. Команды идут через Tauri invoke;
// на Android WebView с withGlobalTauri=false есть только __TAURI_INTERNALS__.
(function () {
  "use strict";
  function invoke(cmd, args) {
    var core =
      (window.__TAURI__ && window.__TAURI__.core) ||
      window.__TAURI_INTERNALS__ ||
      {};
    if (!core.invoke) return Promise.reject(new Error("Tauri invoke недоступен"));
    return core.invoke(cmd, args || {});
  }
  window.__appIcon = {
    list: function () {
      return invoke("plugin:app-icon|app_icon_list");
    },
    get: function () {
      return invoke("plugin:app-icon|app_icon_get");
    },
    set: function (id) {
      return invoke("plugin:app-icon|app_icon_set", { id: String(id) });
    },
  };
})();
