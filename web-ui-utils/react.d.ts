import type { RefObject } from 'react';

export declare function useBackdropClose<T extends HTMLElement = HTMLDivElement>(
  onClose: (event: MouseEvent) => void,
  active?: boolean,
): RefObject<T | null>;
