// Тест чистого разбора атрибута `routers` у <cloud-routers-panel>.
// Без jsdom и без Tauri: импортируется только dependency-free модуль из dist-js.
// Запуск: node --test test/router-allowlist.test.mjs (из plugin-cloud-routers).
import test from 'node:test'
import assert from 'node:assert/strict'

import { parseRouterAllowlist } from '../dist-js/router-allowlist.js'

test('атрибута нет → единственный роутер gateway', () => {
  assert.deepEqual(parseRouterAllowlist(null, false), ['gateway'])
})

test('routers="gateway" → gateway', () => {
  assert.deepEqual(parseRouterAllowlist('gateway', false), ['gateway'])
})

test('выпиленный 9router игнорируется', () => {
  assert.deepEqual(parseRouterAllowlist('9router,gateway', false), ['gateway'])
})

test('мусор в атрибуте → фильтр не применяется', () => {
  assert.deepEqual(parseRouterAllowlist('nonsense, ,', false), ['gateway'])
})

test('mobile=true → gateway', () => {
  assert.deepEqual(parseRouterAllowlist(null, true), ['gateway'])
})

test('mobile=true + routers="9router" → fallback gateway (пусто после фильтра)', () => {
  assert.deepEqual(parseRouterAllowlist('9router', true), ['gateway'])
})

test('порядок и регистр не важны, незнакомые id игнорируются', () => {
  assert.deepEqual(parseRouterAllowlist(' Gateway , 9ROUTER ,omniroute', false), ['gateway'])
})
