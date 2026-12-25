export declare const THEME_LIGHT = 'light';
export declare const THEME_DARK = 'dark';
export declare const THEME_SYSTEM = 'system';
export declare const THEME_STORAGE_KEY = 'web-ui-theme';

export type Theme = 'light' | 'dark' | 'system';
export type ResolvedTheme = 'light' | 'dark';

export declare function normalizeTheme(value: unknown, fallback?: Theme): Theme;
export declare function readStoredTheme(storageKey?: string, storage?: Storage | null): ResolvedTheme | null;
export declare function writeStoredTheme(
  theme: ResolvedTheme,
  storageKey?: string,
  storage?: Storage | null,
): boolean;
export declare function clearStoredTheme(storageKey?: string, storage?: Storage | null): boolean;
export declare function prefersDark(media?: MediaQueryList | null): boolean;
export declare function resolveTheme(theme?: Theme, media?: MediaQueryList | null): ResolvedTheme;

export interface ApplyThemeOptions {
  root?: Element | null;
  media?: MediaQueryList | null;
  storage?: Storage | null;
  storageKey?: string;
  persist?: boolean;
}

export declare function applyTheme(theme?: Theme, options?: ApplyThemeOptions): ResolvedTheme;
