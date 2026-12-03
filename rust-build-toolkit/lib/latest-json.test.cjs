// Контракт latest.json при мульти-платформенном релизе (04.12.2026).
//
// Регресс, который эти тесты закрывают: один релиз несёт установщик Windows и
// APK Android. Если запись платформы ПЕРЕЗАПИСЫВАЕТ файл целиком, второй шаг
// молча стирает первый — Windows-клиенты перестают видеть обновления после
// Android-релиза. Поэтому каждая платформа обновляет только свой ключ.

const test = require('node:test');
const assert = require('node:assert');
const fs = require('fs');
const os = require('os');
const path = require('path');

const {
    upsertPlatform,
    readExisting,
    releaseAssetUrl,
    ANDROID_AARCH64,
    WINDOWS_X86_64,
} = require('./latest-json.cjs');
const { apkAssetName } = require('./android.cjs');

function tmpCfg() {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'latest-json-'));
    return {
        repo: 'owner/repo',
        productName: 'King Orch',
        latestJsonPath: path.join(dir, 'latest.json'),
        _dir: dir,
    };
}

test('windows-запись сохраняется после добавления android', () => {
    const cfg = tmpCfg();
    upsertPlatform(cfg, {
        version: '1.0.0',
        platform: WINDOWS_X86_64,
        fileName: 'App_1.0.0_x64-setup.exe',
        signature: 'SIG-WINDOWS',
    });
    upsertPlatform(cfg, {
        version: '1.0.0',
        platform: ANDROID_AARCH64,
        fileName: 'King.Orch_1.0.0_arm64.apk',
        signature: '',
    });

    const latest = readExisting(cfg.latestJsonPath);
    assert.strictEqual(latest.platforms[WINDOWS_X86_64].signature, 'SIG-WINDOWS', 'windows-подпись обязана пережить android-релиз');
    assert.ok(latest.platforms[ANDROID_AARCH64], 'android-запись обязана появиться');
    assert.match(latest.platforms[ANDROID_AARCH64].url, /King\.Orch_1\.0\.0_arm64\.apk$/);
    assert.strictEqual(latest.version, '1.0.0');
});

test('android-запись переживает последующий windows-релиз', () => {
    const cfg = tmpCfg();
    upsertPlatform(cfg, {
        version: '1.0.0', platform: ANDROID_AARCH64,
        fileName: 'King.Orch_1.0.0_arm64.apk', signature: '',
    });
    upsertPlatform(cfg, {
        version: '1.1.0', platform: WINDOWS_X86_64,
        fileName: 'App_1.1.0_x64-setup.exe', signature: 'SIG-2',
    });

    const latest = readExisting(cfg.latestJsonPath);
    assert.ok(latest.platforms[ANDROID_AARCH64], 'android-запись не должна исчезать при windows-релизе');
    assert.strictEqual(latest.platforms[WINDOWS_X86_64].signature, 'SIG-2');
    assert.strictEqual(latest.version, '1.1.0', 'версия манифеста — версия текущего релиза');
});

test('битый latest.json не блокирует релиз', () => {
    const cfg = tmpCfg();
    fs.writeFileSync(cfg.latestJsonPath, '{ это не json', 'utf8');
    const latest = upsertPlatform(cfg, {
        version: '2.0.0', platform: WINDOWS_X86_64,
        fileName: 'App_2.0.0_x64-setup.exe', signature: 'S',
    });
    assert.deepStrictEqual(Object.keys(latest.platforms), [WINDOWS_X86_64]);
});

test('имя ассета без версии отклоняется (URL апдейтера обязан быть версионным)', () => {
    const cfg = tmpCfg();
    assert.throws(
        () => upsertPlatform(cfg, {
            version: '3.0.0', platform: WINDOWS_X86_64,
            fileName: 'App_x64-setup.exe', signature: 'S',
        }),
        /does not contain version/,
    );
});

test('APK-ассет версионный и URL-safe', () => {
    const name = apkAssetName('King Orch', '26.11.19');
    assert.strictEqual(name, 'King.Orch_26.11.19_arm64.apk');
    assert.ok(!/\s/.test(name), 'в имени ассета не должно быть пробелов');
    assert.ok(releaseAssetUrl('o/r', '26.11.19', name).includes('26.11.19'));
});
