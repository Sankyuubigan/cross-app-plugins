// Контракт источника ресурсов для версионирования (04.12.2026).
//
// Регресс, который закрывает этот тест (пойман ЖИВЫМ релизом, не рассуждением):
// `stageVersionedResources` читал ТОЛЬКО `src-tauri/tauri.conf.json`, а
// `mcp_servers/*` объявлен в `src-tauri/tauri.windows.conf.json` (платформенный
// конфиг, который Tauri мержит поверх базового). Ресурс не версионировался и
// уезжал в корень `$INSTDIR`, а гейт `assertVersionedLayout` ронял релиз как
// «агентов-призраков». Гейт был прав — неверен был вход стейджера.
//
// Тест строит настоящие файлы конфигов во временной папке и зовёт реальную
// функцию: текстовый снимок исходника пропустил бы дефект (код выглядел верно,
// неверен был ИСТОЧНИК данных).

const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');

const { mergedBundleResources } = require('./installer.cjs');

function projectWith(baseResources, platformResources) {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'conf-merge-'));
    const tauriDir = path.join(root, 'src-tauri');
    fs.mkdirSync(tauriDir, { recursive: true });
    fs.writeFileSync(
        path.join(tauriDir, 'tauri.conf.json'),
        JSON.stringify({ bundle: { resources: baseResources } }),
    );
    if (platformResources !== null) {
        fs.writeFileSync(
            path.join(tauriDir, 'tauri.windows.conf.json'),
            JSON.stringify({ bundle: { resources: platformResources } }),
        );
    }
    return root;
}

test('ресурсы платформенного конфига попадают в версионирование', () => {
    // Именно эта комбинация ломала релиз 04.12.2026.
    const root = projectWith(
        { '../agents/': 'agents/' },
        { 'mcp_servers/*': 'mcp_servers/' },
    );
    const merged = mergedBundleResources(root);
    assert.equal(merged['mcp_servers/*'], 'mcp_servers/', 'mcp_servers обязан версионироваться, а не уезжать в корень');
    assert.equal(merged['../agents/'], 'agents/');
    fs.rmSync(root, { recursive: true, force: true });
});

test('базовые ресурсы сохраняются при слиянии', () => {
    const root = projectWith(
        { '../agents/': 'agents/', '../sampling_presets.json': 'sampling_presets.json' },
        { 'redist/*': 'redist/' },
    );
    const merged = mergedBundleResources(root);
    assert.equal(Object.keys(merged).length, 3);
    assert.equal(merged['../agents/'], 'agents/');
    assert.equal(merged['redist/*'], 'redist/');
    fs.rmSync(root, { recursive: true, force: true });
});

test('платформенное значение побеждает при совпадении ключа', () => {
    // Так мержит сам Tauri: платформенный конфиг — поверх базового.
    const root = projectWith({ 'x/*': 'a/' }, { 'x/*': 'b/' });
    assert.equal(mergedBundleResources(root)['x/*'], 'b/');
    fs.rmSync(root, { recursive: true, force: true });
});

test('без платформенного конфига работает базовый (Linux/macOS)', () => {
    const root = projectWith({ '../agents/': 'agents/' }, null);
    assert.deepEqual(mergedBundleResources(root), { '../agents/': 'agents/' });
    fs.rmSync(root, { recursive: true, force: true });
});
