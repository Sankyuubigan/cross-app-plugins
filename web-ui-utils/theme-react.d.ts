import type { Theme, ResolvedTheme } from './theme';

export interface UseThemeOptions {
  storageKey?: string;
  defaultTheme?: Theme;
  root?: Element | null;
  media?: MediaQueryList | null;
}

export interface ThemeState {
  theme: Theme;
  resolvedTheme: ResolvedTheme;
  setTheme(theme: Theme): void;
  toggle(): void;
  isDark: boolean;
}

export declare function useTheme(options?: UseThemeOptions): ThemeState;
