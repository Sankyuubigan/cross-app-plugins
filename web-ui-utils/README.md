# @my-tauri-plugins/web-ui-utils

Общие DOM-утилиты для фронтендов (Tauri WebView и обычный браузер). Без Tauri API и без runtime-зависимостей.

## `bindBackdropClose(backdrop, onClose)`

Закрывает модалку по клику на фон только если нажатие началось на самом фоне. Выделение текста в input/textarea внутри модалки и отпускание мыши на фоне не закрывает окно.

```js
import { bindBackdropClose } from '@my-tauri-plugins/web-ui-utils';

const unbind = bindBackdropClose(modalEl, () => closeModal());
// при удалении/пересоздании модалки: unbind()
```

## `useBackdropClose(onClose, active)`

React-обёртка для Vite/React-проектов. Возвращает `ref`, который вешается на фон модалки.

```tsx
import { useBackdropClose } from '@my-tauri-plugins/web-ui-utils/react';

const backdropRef = useBackdropClose(onClose, open);
return <div ref={backdropRef} className="modal-backdrop">...</div>;
```

Если модалка монтируется/размонтируется целиком, `active` можно не передавать. Если компонент остаётся смонтированным и открывается флагом — передайте `active={open}`.

## `assertTauriProdEmbedded(projectRoot?)`

Node-only fail-closed guard для сборки Tauri-фронтенда (экспорт `@my-tauri-plugins/web-ui-utils/tauri-prod-guard`). Проверяет, что в `src-tauri/Cargo.toml` включён `default = ["custom-protocol"]` с `custom-protocol = ["tauri/custom-protocol"]` и задан `build.frontendDist`. Без этого ручной `cargo build --release` собирает dev-режим Tauri и окно открывает `http://localhost:1420` с `ERR_CONNECTION_REFUSED`, когда Vite не запущен.

```ts
// vite.config.ts
import { assertTauriProdEmbedded } from '@my-tauri-plugins/web-ui-utils/tauri-prod-guard';

export default defineConfig(({ command }) => {
  if (command === 'build') assertTauriProdEmbedded(process.cwd());
  return { /* ... */ };
});
```

`tauri dev` запускает cargo с `--no-default-features`, поэтому devUrl и hot reload продолжают работать.

## Тёмная тема: `theme.js` / `useTheme` / `theme.css`

Инфраструктура темы для React/Tailwind-фронтендов. Светлая тема остаётся дефолтной и не меняется: тёмный слой — CSS-переопределения под `html.dark` (экспорт `@my-tauri-plugins/web-ui-utils/theme.css`). Класс `dark` на `<html>` переключает хук.

### Подключение в приложении

```tsx
// main.tsx — CSS тёмного слоя ДО собственных стилей приложения
import '@my-tauri-plugins/web-ui-utils/theme.css';
import './index.css';
```

```tsx
// компонент шапки
import { Moon, Sun } from 'lucide-react';
import { useTheme } from '@my-tauri-plugins/web-ui-utils/theme/react';

const { isDark, toggle } = useTheme();
// кнопка: onClick={toggle}, иконка: isDark ? <Sun/> : <Moon/>
```

### Поведение

- По умолчанию тема следует системной `prefers-color-scheme: dark`; при смене системной темы (пока выбор не закреплён) UI обновляется на лету.
- Явный выбор пользователя (`setTheme('light' | 'dark')` или `toggle()`) сохраняется в `localStorage` под ключом `web-ui-theme` (константа `THEME_STORAGE_KEY`). `setTheme('system')` очищает сохранённый выбор.
- Класс `dark` и `color-scheme` применяются в `useLayoutEffect` — до первой отрисовки, без вспышки светлой темы.
- `color-scheme: dark` даёт тёмные нативные скроллбары/формы.

### API (`@my-tauri-plugins/web-ui-utils/theme`)

| Функция | Назначение |
| --- | --- |
| `THEME_LIGHT` / `THEME_DARK` / `THEME_SYSTEM` / `THEME_STORAGE_KEY` | Константы значений и ключа storage |
| `normalizeTheme(value, fallback = 'system')` | Приводит значение к допустимой теме |
| `resolveTheme(theme, media?)` | `'system'` → по `media.matches`, иначе само значение |
| `readStoredTheme(storageKey?, storage?)` / `writeStoredTheme(theme, storageKey?, storage?)` / `clearStoredTheme(storageKey?, storage?)` | Чтение/запись/очистка выбора; возвращают `null`/`true`/`false`, ошибки storage не бросают |
| `prefersDark(media?)` | `Boolean(media.matches)` или `false` без media |
| `applyTheme(theme, { root?, media?, storage?, storageKey?, persist? })` | Ставит класс `dark` + `color-scheme` на root (`document.documentElement` по умолчанию) и возвращает resolved-тему |

### API (`@my-tauri-plugins/web-ui-utils/theme/react`)

`useTheme({ storageKey?, defaultTheme?, root?, media? }) → { theme, resolvedTheme, setTheme, toggle, isDark }`.

### Ограничения

- `theme.css` переопределяет конкретный список цветовых утилит Tailwind. Если в компонентах появятся новые цветовые классы (`bg-*`, `text-*`, `border-*`, `ring-*` и т.п.), их нужно добавить в `theme.css` — правило покрытия проверяет тест/скрипт проекта.
- Рамку нативного окна Windows WebView CSS не перекрашивает — она остаётся системной.
- Хук рассчитан на `peerDependencies.react >= 17`; пакет не тянет React как runtime-зависимость.
