// Контракт sync-resources (B23, ответ спеца): sync не создаёт папку debug
// в общем target-dir. Пишем только в собираемый профиль (по умолчанию
// release) и в те профили, где уже лежит собранный exe.

const test = require('node:test');
const assert = require('node:assert');
const fs = require('fs');
const os = require('os');
const path = require('path');

const { syncConfiguredResources, syncProfiles } = require('./sync-resources.cjs');

function makeCfg() {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'sync-res-'));
    fs.mkdirSync(path.join(root, 'assets'));
    fs.writeFileSync(path.join(root, 'assets', 'a.txt'), 'a');
    process.env.TAURI_CARGO_TARGET_DIR = path.join(root, 'cargo-target');
    return {
        cfg: {
            kind: 'tauri',
            projectRoot: root,
            syncDirs: ['assets'],
            appExe: 'app',
        },
        target: process.env.TAURI_CARGO_TARGET_DIR,
    };
}

test.afterEach(() => {
    delete process.env.TAURI_CARGO_TARGET_DIR;
});

test('sync пишет в release и НЕ создаёт debug в общем target-dir', () => {
    const { cfg, target } = makeCfg();
    syncConfiguredResources(cfg);
    assert.ok(fs.existsSync(path.join(target, 'release', 'assets', 'a.txt')), 'release/resources есть');
    assert.ok(!fs.existsSync(path.join(target, 'debug')), 'папка debug не создаётся');
    fs.rmSync(cfg.projectRoot, { recursive: true, force: true });
});

test('профиль с уже собранным exe обновляется, без exe — нет', () => {
    const { cfg, target } = makeCfg();
    fs.mkdirSync(path.join(target, 'debug'), { recursive: true });
    fs.writeFileSync(path.join(target, 'debug', 'app.exe'), 'exe');
    const profiles = syncProfiles(cfg).sort();
    assert.deepStrictEqual(profiles, ['debug', 'release'], 'debug с exe тоже синкается');
    syncConfiguredResources(cfg);
    assert.ok(fs.existsSync(path.join(target, 'debug', 'assets', 'a.txt')), 'debug/resources обновлён');
    fs.rmSync(cfg.projectRoot, { recursive: true, force: true });
});

test('syncProfile из конфига/env выбирает собираемый профиль', () => {
    const { cfg, target } = makeCfg();
    assert.deepStrictEqual(syncProfiles(cfg), ['release'], 'дефолт — release');
    cfg.syncProfile = 'release';
    assert.deepStrictEqual(syncProfiles(cfg), ['release'], 'конфиг задаёт профиль');
    const cfgNoProfile = { ...cfg, syncProfile: undefined };
    process.env.FLEET_SYNC_PROFILE = 'bench';
    assert.deepStrictEqual(syncProfiles(cfgNoProfile), ['bench'], 'env работает без конфига');
    delete process.env.FLEET_SYNC_PROFILE;
    fs.rmSync(cfg.projectRoot, { recursive: true, force: true });
});
