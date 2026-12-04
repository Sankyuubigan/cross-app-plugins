// Контракт квотирования ИМЕНИ КОМАНДЫ на единой границе spawn'а (04.12.2026).
//
// Регресс, который закрывает этот тест (пойман живым релизом, не рассуждением):
// `buildCmd` квотил только аргументы, а саму команду склеивал как есть. На этой
// машине node лежит в `C:\Program Files\nodejs\node.exe`, поэтому
// `run(cfg, process.execPath, [script, ...])` уходил в cmd.exe строкой
//   C:\Program Files\nodejs\node.exe D:\...\android-build.cjs --apk true
// и cmd пытался выполнить `"C:\Program"`:
//   «"C:\Program" не является внутренней или внешней командой, исполняемой
//     программой или пакетным файлом.»
// Релиз падал на шаге Android уже ПОСЛЕ сборки установщика и шлюза.
//
// Почему гейт на строке, а не на живом прогоне: живой прогон требует 20+ минут
// сборки. Инвариант «команда с пробелом обязана быть заквочена» проверяется
// детерминированно и покрывает ВСЕ вызовы тулкита, а не один android.cjs.

const test = require('node:test');
const assert = require('node:assert');

const { buildCmd } = require('./run.cjs');

test('команда с пробелом в пути квотируется (process.execPath в Program Files)', () => {
    const cmd = 'C:\\Program Files\\nodejs\\node.exe';
    const full = buildCmd(cmd, ['D:\\proj\\scripts\\android-build.cjs', '--apk', 'true']);
    assert.ok(
        full.startsWith('"C:\\Program Files\\nodejs\\node.exe" '),
        `команда обязана быть в кавычках, получено: ${full}`,
    );
    // Аргументы идут ПОСЛЕ закрывающей кавычки команды — иначе cmd съест
    // первый аргумент как часть пути. Аргумент без пробелов не квотируется.
    assert.ok(
        full.startsWith('"C:\\Program Files\\nodejs\\node.exe" D:\\proj\\scripts\\android-build.cjs '),
        `аргументы должны идти после квоты команды: ${full}`,
    );
});

test('обычная команда без спецсимволов не меняется', () => {
    assert.equal(buildCmd('npm', ['run', 'build']), 'npm run build');
    assert.equal(buildCmd('cargo', ['build', '--release']), 'cargo build --release');
    assert.equal(buildCmd('git', ['push', 'origin', 'main']), 'git push origin main');
});

test('массив как команда квотится поэлементно', () => {
    const full = buildCmd(['C:\\Program Files\\PowerShell\\pwsh.exe', '-NoProfile'], []);
    assert.equal(full, '"C:\\Program Files\\PowerShell\\pwsh.exe" -NoProfile');
});

test('команда без аргументов тоже квотится', () => {
    assert.equal(buildCmd('C:\\My Tools\\tool.exe', []), '"C:\\My Tools\\tool.exe"');
});

test('аргументы с пробелами квотируются независимо от команды', () => {
    const full = buildCmd('git', ['commit', '-m', 'fix: два слова']);
    assert.equal(full, 'git commit -m "fix: два слова"');
});
