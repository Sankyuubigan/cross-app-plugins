// Регистрирует <proxy-channels-panel> при импорте пакета.
import "./panel.js";

// Minimal JS API for plugin-proxy-channels (invoke через Tauri).
export function getStatus() {
  return window.__TAURI_INTERNALS__.invoke("plugin:proxy-channels|get_status");
}
export function start() {
  return window.__TAURI_INTERNALS__.invoke("plugin:proxy-channels|start");
}
export function stop() {
  return window.__TAURI_INTERNALS__.invoke("plugin:proxy-channels|stop");
}
export function openDashboard() {
  return window.__TAURI_INTERNALS__.invoke("plugin:proxy-channels|open_dashboard");
}
