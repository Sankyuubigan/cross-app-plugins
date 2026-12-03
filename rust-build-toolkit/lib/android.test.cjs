// Контракт поиска инструментов подписи APK (04.12.2026).
//
// Регресс, который закрывает этот тест (поймано ЖИВЫМ прогоном, не рассуждением):
// на Windows `zipalign` лежит в корне build-tools как `zipalign.exe`, а
// `apksigner` — как `apksigner.bat`. Прежний toolPath проверял только
// `${name}.bat` и `${name}` без расширения, поэтому `fs.existsSync('zipalign')`
// не находил файл и подпись падала с «не найден zipalign» на реальном релизе.
//
// Тест не читает текст скрипта, а строит настоящую временную папку с файлами
// и зовёт реальную функцию — иначе страж ловил бы косметику правок.

const test = require('node:test');
const assert = require('node:assert');
const fs = require('fs');
const os = require('os');
const path = require('path');

const { toolPath } = require('./android.cjs');

function fakeBuildTools(files) {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'build-tools-'));
    for (const f of files) fs.writeFileSync(path.join(dir, f), '');
    return dir;
}

test('zipalign находится как .exe (реальная раскладка Windows SDK)', () => {
    const dir = fakeBuildTools(['zipalign.exe', 'apksigner.bat']);
    assert.strictEqual(toolPath(dir, 'zipalign'), path.join(dir, 'zipalign.exe'));
    assert.strictEqual(toolPath(dir, 'apksigner'), path.join(dir, 'apksigner.bat'));
});

test('.bat имеет приоритет над .exe (apksigner на Windows — батник)', () => {
    const dir = fakeBuildTools(['apksigner.bat', 'apksigner.exe']);
    assert.strictEqual(toolPath(dir, 'apksigner'), path.join(dir, 'apksigner.bat'));
});

test('без расширения находится (Linux/macOS)', () => {
    const dir = fakeBuildTools(['zipalign']);
    assert.strictEqual(toolPath(dir, 'zipalign'), path.join(dir, 'zipalign'));
});

test('отсутствующий инструмент — честная ошибка с путём', () => {
    const dir = fakeBuildTools([]);
    assert.throws(
        () => toolPath(dir, 'zipalign'),
        (e) => e.message.includes('не найден zipalign') && e.message.includes(dir),
    );
});
