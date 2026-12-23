import test from 'node:test';
import assert from 'node:assert/strict';
import { bindBackdropClose } from '../backdrop-close.js';

function fakeElement() {
  const listeners = new Map();
  return {
    addEventListener(type, fn) {
      if (!listeners.has(type)) listeners.set(type, new Set());
      listeners.get(type).add(fn);
    },
    removeEventListener(type, fn) {
      listeners.get(type)?.delete(fn);
    },
    dispatch(type, target) {
      for (const fn of Array.from(listeners.get(type) || [])) {
        fn({ type, target, currentTarget: this });
      }
    },
  };
}

test('клик по фону закрывает', () => {
  const backdrop = fakeElement();
  let closed = 0;
  bindBackdropClose(backdrop, () => { closed += 1; });

  backdrop.dispatch('pointerdown', backdrop);
  backdrop.dispatch('click', backdrop);

  assert.equal(closed, 1);
});

test('нажатие внутри и отпускание на фоне не закрывает', () => {
  const backdrop = fakeElement();
  const input = fakeElement();
  let closed = 0;
  bindBackdropClose(backdrop, () => { closed += 1; });

  // mousedown внутри input всплывает к backdrop с target=input.
  backdrop.dispatch('pointerdown', input);
  // click после mouseup на backdrop приходит с target=backdrop.
  backdrop.dispatch('click', backdrop);

  assert.equal(closed, 0);
});

test('клик внутри модалки не закрывает', () => {
  const backdrop = fakeElement();
  const input = fakeElement();
  let closed = 0;
  bindBackdropClose(backdrop, () => { closed += 1; });

  backdrop.dispatch('pointerdown', input);
  backdrop.dispatch('click', input);

  assert.equal(closed, 0);
});

test('повторный клик по фону после выделения внутри всё ещё закрывает', () => {
  const backdrop = fakeElement();
  const input = fakeElement();
  let closed = 0;
  bindBackdropClose(backdrop, () => { closed += 1; });

  backdrop.dispatch('pointerdown', input);
  backdrop.dispatch('click', backdrop);
  assert.equal(closed, 0);

  backdrop.dispatch('pointerdown', backdrop);
  backdrop.dispatch('click', backdrop);
  assert.equal(closed, 1);
});

test('cleanup снимает слушатели', () => {
  const backdrop = fakeElement();
  let closed = 0;
  const unbind = bindBackdropClose(backdrop, () => { closed += 1; });

  unbind();
  backdrop.dispatch('pointerdown', backdrop);
  backdrop.dispatch('click', backdrop);

  assert.equal(closed, 0);
});
