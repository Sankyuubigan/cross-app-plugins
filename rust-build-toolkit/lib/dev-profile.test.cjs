// Контракт быстрого dev-профиля (25.12.2026).
//
// Почему env, а не правка Cargo.toml: тулкит общий для всех проектов, а
// Cargo.toml каждого проекта — SSOT релизного профиля. Env-переопределение
// действует ровно на дочерний процесс dev-сборки и не меняет файлы.

const test = require('node:test');
const assert = require('node:assert');

const { devFastEnv, describeDevFast, DEV_FAST_ENV } = require('./dev-profile.cjs');

test('по умолчанию dev-fast включён и переопределяет LTO/CGU/incremental', () => {
    const env = devFastEnv({ devFast: true });
    assert.ok(env);
    assert.strictEqual(env[Object.keys(DEV_FAST_ENV)[0]], 'off');
    assert.strictEqual(env.CARGO_PROFILE_RELEASE_LTO, 'off');
    assert.strictEqual(env.CARGO_PROFILE_RELEASE_CODEGEN_UNITS, '16');
    assert.strictEqual(env.CARGO_PROFILE_RELEASE_INCREMENTAL, 'true');
});

test('process.env наследуется целиком (PATH и т.п.)', () => {
    const env = devFastEnv({ devFast: true });
    assert.strictEqual(env.PATH, process.env.PATH);
});

test('"devFast": false — выключено (null), описание честное', () => {
    assert.strictEqual(devFastEnv({ devFast: false }), null);
    assert.match(describeDevFast(null), /OFF/);
    assert.match(describeDevFast({}), /lto=off/);
});

test('отсутствие поля devFast = включено (дефолт)', () => {
    assert.ok(devFastEnv({}));
});
