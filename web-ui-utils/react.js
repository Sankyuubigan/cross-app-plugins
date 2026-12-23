import { useEffect, useRef } from 'react';
import { bindBackdropClose } from './backdrop-close.js';

/**
 * React-обёртка над bindBackdropClose.
 *
 * Возвращает ref, который нужно повесить на элемент фона модалки.
 * Если модалка остаётся смонтированной, а открывается/закрывается флагом,
 * передавайте `active` (например, `active={open}` или `active={Boolean(wizard)}`).
 *
 * @template {HTMLElement} T
 * @param {(event: MouseEvent) => void} onClose
 * @param {boolean} [active=true]
 * @returns {import('react').RefObject<T | null>}
 */
export function useBackdropClose(onClose, active = true) {
  const ref = useRef(null);
  const closeRef = useRef(onClose);
  closeRef.current = onClose;

  useEffect(() => {
    if (!active || !ref.current) return undefined;
    return bindBackdropClose(ref.current, (event) => closeRef.current?.(event));
  }, [active]);

  return ref;
}
