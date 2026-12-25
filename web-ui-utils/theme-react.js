// React-хук над theme.js: переключение темы приложения.
// Класс `dark` применяется в layout-effect — до первой отрисовки, чтобы не было
// вспышки светлой темы при старте.

import { useCallback, useEffect, useLayoutEffect, useState } from 'react';
import {
  THEME_DARK,
  THEME_LIGHT,
  THEME_STORAGE_KEY,
  THEME_SYSTEM,
  clearStoredTheme,
  normalizeTheme,
  prefersDark,
  readStoredTheme,
  writeStoredTheme,
} from './theme.js';

function defaultMedia() {
  if (typeof window === 'undefined' || typeof window.matchMedia !== 'function') return null;
  try {
    return window.matchMedia('(prefers-color-scheme: dark)');
  } catch {
    return null;
  }
}

/**
 * @param {{
 *   storageKey?: string,
 *   defaultTheme?: 'light' | 'dark' | 'system',
 *   root?: Element | null,
 *   media?: MediaQueryList | null,
 * }} [options]
 * @returns {{
 *   theme: 'light' | 'dark' | 'system',
 *   resolvedTheme: 'light' | 'dark',
 *   setTheme: (theme: 'light' | 'dark' | 'system') => void,
 *   toggle: () => void,
 *   isDark: boolean,
 * }}
 */
export function useTheme(options = {}) {
  const storageKey = options.storageKey ?? THEME_STORAGE_KEY;
  const defaultTheme = normalizeTheme(options.defaultTheme ?? THEME_SYSTEM);
  const root =
    options.root ?? (typeof document !== 'undefined' ? document.documentElement : null);
  const media = options.media ?? defaultMedia();

  const [theme, setThemeState] = useState(() => {
    const stored = readStoredTheme(storageKey);
    return stored ?? defaultTheme;
  });
  const [systemDark, setSystemDark] = useState(() => prefersDark(media));

  const resolvedTheme =
    theme === THEME_SYSTEM ? (systemDark ? THEME_DARK : THEME_LIGHT) : theme;

  useLayoutEffect(() => {
    if (!root || typeof root.classList !== 'object') return;
    root.classList.toggle('dark', resolvedTheme === THEME_DARK);
    if (root.style) root.style.colorScheme = resolvedTheme;
  }, [root, resolvedTheme]);

  useEffect(() => {
    if (theme !== THEME_SYSTEM || !media || typeof media.addEventListener !== 'function') {
      return undefined;
    }
    const onChange = (event) => setSystemDark(Boolean(event.matches));
    media.addEventListener('change', onChange);
    return () => media.removeEventListener('change', onChange);
  }, [theme, media]);

  const setTheme = useCallback(
    (next) => {
      const normalized = normalizeTheme(next, defaultTheme);
      setThemeState(normalized);
      if (normalized === THEME_SYSTEM) {
        clearStoredTheme(storageKey);
      } else {
        writeStoredTheme(normalized, storageKey);
      }
    },
    [defaultTheme, storageKey],
  );

  const toggle = useCallback(() => {
    setThemeState((prev) => {
      const resolved = prev === THEME_SYSTEM ? (prefersDark(media) ? THEME_DARK : THEME_LIGHT) : prev;
      const next = resolved === THEME_DARK ? THEME_LIGHT : THEME_DARK;
      writeStoredTheme(next, storageKey);
      return next;
    });
  }, [media, storageKey]);

  return {
    theme,
    resolvedTheme,
    setTheme,
    toggle,
    isDark: resolvedTheme === THEME_DARK,
  };
}
