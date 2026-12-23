// Общий DOM-хелпер для закрытия модалок по клику на фон.
//
// Почему не просто `backdrop.addEventListener('click', ...)`:
// если пользователь нажал кнопку мыши внутри модалки (например, выделяя
// текст в input/textarea), а отпустил её на backdrop, браузер по спецификации
// шлёт `click` на ближайшего общего предка mousedown/mouseup — то есть на
// backdrop. Проверка `e.target === backdrop` проходит, и модалка закрывается
// во время обычного выделения текста.
//
// Guard запоминает, что `pointerdown` начался именно на самом backdrop, и
// закрывает только если `click` тоже пришёл на backdrop. Нажатие внутри
// модалки (или drag изнутри наружу) закрытия не вызывает.

/**
 * Привязать закрытие модалки по клику на её фон.
 *
 * @param {HTMLElement} backdrop Элемент фона (обычно `.modal-backdrop` / `.modal-overlay`).
 * @param {(event: MouseEvent) => void} onClose Вызывается только по настоящему клику на фон.
 * @returns {() => void} Функция отвязки слушателей.
 */
export function bindBackdropClose(backdrop, onClose) {
  if (!backdrop) return () => {};

  let pressedOnBackdrop = false;

  const onPointerDown = (event) => {
    pressedOnBackdrop = event.target === backdrop;
  };

  const onClick = (event) => {
    const shouldClose = pressedOnBackdrop && event.target === backdrop;
    pressedOnBackdrop = false;
    if (shouldClose) onClose(event);
  };

  const onPointerCancel = () => {
    pressedOnBackdrop = false;
  };

  backdrop.addEventListener('pointerdown', onPointerDown);
  backdrop.addEventListener('pointercancel', onPointerCancel);
  backdrop.addEventListener('click', onClick);

  return () => {
    backdrop.removeEventListener('pointerdown', onPointerDown);
    backdrop.removeEventListener('pointercancel', onPointerCancel);
    backdrop.removeEventListener('click', onClick);
  };
}
