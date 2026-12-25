// Тема: чтение/сохранение выбора и применение класса `dark` на <html>.
// Файл сознательно без React/DOM-зависимостей: хук живёт в `theme-react.js`,
// а этот модуль можно использовать и в тестах, и в non-React средах.

export const THEME_LIGHT = 'light';
export const THEME_DARK = 'dark';
export const THEME_SYSTEM = 'system';
export const THEME_STORAGE_KEY = 'web-ui-theme';

const THEMES = new Set([THEME_LIGHT, THEME_DARK, THEME_SYSTEM]);

/** Приводит произвольное значение к легальной теме или возвращает fallback. */
export function normalizeTheme(value, fallback = THEME_SYSTEM) {
  return THEMES.has(value) ? value : fallback;
}

function defaultStorage() {
  try {
    return globalThis.localStorage ?? null;
  } catch {
    return null;
  }
}

/** Возвращает сохранённую тему ('light' | 'dark') или null. */
export function readStoredTheme(storageKey = THEME_STORAGE_KEY, storage = undefined) {
  const s = storage ?? defaultStorage();
  if (!s) return null;
  try {
    const value = s.getItem(storageKey);
    if (value === THEME_LIGHT || value === THEME_DARK) return value;
    return null;
  } catch {
    return null;
  }
}

/** Сохраняет только осмысленную тему; возвращает true при успехе. */
export function writeStoredTheme(theme, storageKey = THEME_STORAGE_KEY, storage = undefined) {
  const s = storage ?? defaultStorage();
  if (!s) return false;
  if (theme !== THEME_LIGHT && theme !== THEME_DARK) return false;
  try {
    s.setItem(storageKey, theme);
    return true;
  } catch {
    return false;
  }
}

/** Убирает сохранённый выбор (возврат к системной теме). */
export function clearStoredTheme(storageKey = THEME_STORAGE_KEY, storage = undefined) {
  const s = storage ?? defaultStorage();
  if (!s) return false;
  try {
    s.removeItem(storageKey);
    return true;
  } catch {
    return false;
  }
}

/** Уважает ли система тёмную тему по умолчанию. */
export function prefersDark(media = undefined) {
  const m =
    media ??
    (typeof window !== 'undefined' && typeof window.matchMedia === 'function'
      ? window.matchMedia('(prefers-color-scheme: dark)')
      : null);
  if (!m) return false;
  try {
    return Boolean(m.matches);
  } catch {
    return false;
  }
}

/** 'system' разворачивается в 'light' | 'dark'; иначе — как есть. */
export function resolveTheme(theme = THEME_SYSTEM, media = undefined) {
  const normalized = normalizeTheme(theme);
  if (normalized === THEME_SYSTEM) {
    return prefersDark(media) ? THEME_DARK : THEME_LIGHT;
  }
  return normalized;
}

/**
 * Применяет тему к корню: класс `dark`, `color-scheme`, опционально сохранение.
 * `root` обычно `document.documentElement`; тесты могут подставить фейк.
 */
export function applyTheme(theme = THEME_SYSTEM, options = {}) {
  const {
    root = typeof document !== 'undefined' ? document.documentElement : null,
    media = undefined,
    storage = undefined,
    storageKey = THEME_STORAGE_KEY,
    persist = false,
  } = options;
  const resolved = resolveTheme(theme, media);
  if (root && typeof root.classList === 'object') {
    root.classList.toggle('dark', resolved === THEME_DARK);
  }
  if (root && root.style && typeof root.style.setProperty === 'function') {
    root.style.setProperty('color-scheme', resolved);
  } else if (root && root.style) {
    root.style.colorScheme = resolved;
  }
  if (persist) {
    if (normalizeTheme(theme) === THEME_SYSTEM) {
      clearStoredTheme(storageKey, storage);
    } else {
      writeStoredTheme(normalizeTheme(theme), storageKey, storage);
    }
  }
  return resolved;
}
