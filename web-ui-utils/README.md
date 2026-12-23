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
