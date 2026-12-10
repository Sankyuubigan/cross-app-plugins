# AI_UI_RULES — обязательные правила GPUI-UI (кит gpui-kit)

> Этот файл скармливается ИИ-агенту в начале любой задачи на GPUI-интерфейс.
> Кит: `D:\Projects\cross-app-plugins\gpui-kit` (Cargo-пакет `my-gpui-kit`).

## 0. Перед работой

- Прочитай скиллы `gpui-kit` (Coding Guides) и `gpui-kit-design-guides` (Design Guides):
  где лежат и как вызывать — `from_Tauri_to_GPUI.md` §0.1 (рядом с крейтом).
- Точные сигнатуры API сверяй по сорцам подключённой версии (NEVER INVENT AN API).

## 1. ЗАПРЕЩЕНО

1. Верстать цвета/шрифты с нуля или оставлять дефолтную угольную тему `#09090B` —
   только `setup_theme(mode, cx)` + `palette` из крейта.
2. Рисовать свою шапку окна — только `AppShell` (вкладки, тема ☀/🌙, min/max/close).
3. Кнопки на 100% ширины контейнера внутри `v_flex()` — оборачивать в `h_flex()`
   или ограничивать ширину.
4. RadioGroup/простыни радиокнопок для 3+ вариантов — только `Select`/`SelectState`.
5. Popup/Select/тултипы/модалки поверх активного `gpui-webview` (Airspace Rule) —
   перед открытием `hide()`, после закрытия `show()`.
6. Блокирующие диалоги (rfd, MessageBoxW) в gpui listeners — только асинхронные
   `prompt_for_paths` + oneshot/WeakEntity (урок краша 15.11.26).
7. Терять подписки — каждая `cx.subscribe` хранится в `_subscriptions: Vec<Subscription>`.
8. `unwrap()`/`expect()` вне тестов; ошибки — в лог, не глотать.

## 2. ОБЯЗАТЕЛЬНО

1. `setup_theme(mode, cx)` первой строкой при старте окна (одна строка — тема целиком).
2. `AppShell` для каркаса окна; drag окна — только по пустой зоне шапки (см. урок).
3. `AppCard` для карточек (bg secondary + border + rounded 6 + p 3).
4. Поля ввода/списки/деревья — «утопленный слой»: `bg(input)` + `border_1()` + скругление.
5. Страницы настроек — ограничение ширины `max_w(px(920.))`.
6. Акценты: `primary` (синий) — главные действия и активная вкладка; `success` (зелёный) —
   сохранить/применить; вторичные кнопки — нейтральные с рамкой.
7. Шрифт и размеры задаёт тема (Segoe UI 14px / Consolas 14px) — не переопределять
   без причины.
8. Каждое изменение стейта, влияющее на UI, — `cx.notify()`.

## 3. Версии и уроки

- Пин: `gpui-kit = "=0.9.1"` (gpui-pre 0.3.12 транзитивно). Обновление — осознанное,
  раз в 1–2 месяца, не «вчера с GitHub».
- **WCA::Drag**: hit-test возвращает drag-область, если WCA-hitbox есть в стеке под
  мышью (gpui-pre window.rs:2258) — вешать `window_control_area(Drag)` только на
  отдельный пустой div; дети drag-контейнера на Windows некликабельны (клики уходят
  в HTCAPTION).
- **Рамка окна — AppShell**: системный кант Windows тёмный и в тёмной теме не спасает
  от слияния с тёмными фонами; корень AppShell рисует hairline `border_1` из
  `theme().border` (детерминированно в обеих темах, 15.11.26).
- **Theme::change сбрасывает палитру**: кастом ставить только через `Theme::update`
  ПОСЛЕ change (всё внутри `setup_theme`).
- Кнопки окна: `window.minimize_window() / zoom_window() / remove_window()`.

## 4. Иконки окна: НЕ путать три разных слоя

Именно смешение этих слоёв даёт «иконку с 7 попытки» в чужих проектах.

| Слой | Одна строка в хосте | Что реально делает |
|---|---|---|
| Иконка exe/ярлыков/панели задач (GPUI) | `build.rs`: `window_icon_core::embed::embed_exe_icon("assets/icon.ico")` | вшивает ресурс `1 ICON` — `LoadImageW(MAKEINTRESOURCE(1))` в gpui-pre |
| Иконка окна/кнопки таскбара (runtime) | `open_window`: `my_gpui_kit::window_icon::install_window_icon(window)` | `WM_SETICON` SMALL+BIG из Resources exe |
| Иконка трея | `my_gpui_kit::window_icon::TrayIconHandle::from_exe(16)` → `Shell_NotifyIconW` | отдельный HICON; **не заменяет** первые два |

Правила:
1. Не писать свой `build.rs` с `winresource` в хосте — только вызов `embed_exe_icon`.
2. Не называть `apply_window_icons`/`install_window_icon` «иконкой трея» — это разные API.
3. `window-icon` фича кита включается в `my-gpui-kit` корневого Cargo.toml хоста.
4. Если иконка пустая: проверить ресурс `1 ICON` в exe, затем лог `[WINDOW_ICON]`;
   не «пробовать ещё один вариант API» наугад. Контракт — `window-icon-core/README.md`.

## 5. Клавиатура, фокус и Copy (урок волны 9, ТЗ спеца 08)

GPUI диспатчит `on_key_down`, события клавиш и `on_action(...)` **только вдоль
focus_path** — цепочки от `window.focused(cx)` к корню окна. Элемент вне этой
цепочки мышь слышит, а клавиатуру — нет вообще.

1. **Root обязан иметь FocusHandle.** В `gpui-base` Root несёт
   `focus_handle: FocusHandle` (`cx.focus_handle().tab_stop(false)` в `Root::new`,
   сразу `focus_handle.focus(window, cx)`), а корневой `div().id("root")` —
   `.track_focus(&self.focus_handle)`. Без этого при пустом фокусе
   (`window.focused(cx) == None`, напр. клик по SelectableText/пузырю чата)
   focus_path пуст, и корневые `on_key_down`/`on_action(Copy)` мертвы в живом
   Win32-диспетче — при зелёных headless-тестах (`simulate_keystrokes` с прямым
   фокусом маскирует баг). Мышь при этом работает (hit-test не требует фокуса).
2. **Диагностика клавиш — на уровне Window.** `window.on_key_event(...)` в paint
   (рядом с `window.on_mouse_event` слоя) действует один кадр на всё окно и
   **не зависит от focus_path** — показывает факт прихода keystroke, его имя
   и `window.focused(cx)`/`window.is_window_active()`. `div().on_key_down` без
   фокуса для диагностики бесполезен.
3. **RU-раскладка на Windows/Linux.** `Ctrl+C` часто приходит кириллической
   «с» (U+0441), а не латинской «c». В `Root::init` биндятся оба:
   `KeyBinding::new("ctrl-c", Copy, None)` и `KeyBinding::new("ctrl-с", Copy, None)`
   (кириллическая с). На macOS — `cmd-c`.
4. **Один SSOT копирования.** `TextSelection::copy_selection(window, cx)` —
   единая точка (Root::on_action_copy и ПКМ-меню слоя). Частные обработчики
   Copy (напр. в TextView) обязаны звать её и пробрасывать при `false`,
   а не писать свой `selected_text + write_to_clipboard`. Input — только
   когда выделено внутри поля ввода, иначе `cx.propagate()`.
5. **Тесты клавиш — через реальный dispatch.** Регресс-тест обязан идти через
   `simulate_keystrokes("ctrl-c")` в окне с настоящим `Root` и без фокуса в
   Input (не прямым вызовом copy_selection), плюс вариант с кириллическим
   keystroke. Прямой вызов маскирует отсутствие focus_path.
