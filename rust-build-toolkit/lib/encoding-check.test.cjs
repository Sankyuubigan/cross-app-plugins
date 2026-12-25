const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawnSync } = require('node:child_process');
const { test } = require('node:test');
const assert = require('node:assert/strict');
const {
    analyzeFile,
    findMojibakeRuns,
    repairLine,
    collectProjectFiles,
    checkProjectEncodings,
    CP1251_HIGH,
} = require('./encoding-check.cjs');
const { fixProject } = require('./encoding-fix.cjs');

const cp1251 = new TextDecoder('windows-1251');
const corrupt = (text) => cp1251.decode(Buffer.from(text, 'utf8'));
const fixCli = path.join(__dirname, 'encoding-fix.cjs');

function makeTmpDir(t) {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'encoding-fix-test-'));
    t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
    return dir;
}

test('normal Russian text with typographic punctuation is not mojibake', () => {
    const punctuation = ['…', '—', '–', '‘', '’', '“', '”', '‚', '„', '†', '‡', '•', '‰', '‹', '›', '€', '™'];
    for (const mark of punctuation) {
        for (const word of ['КОНТЕЙНЕР', 'контейнер']) {
            const text = `Статус: ${word}${mark} Проверка завершена.`;
            assert.deepEqual(analyzeFile(text), [], `${word}${mark} is valid UTF-8 text`);
        }
    }
});

test('actual UTF-8 to CP1251 corruption is still detected', () => {
    for (const text of ['Тест', 'Блокировка']) {
        const corrupted = corrupt(text);
        assert.notEqual(corrupted, text, 'fixture must exercise CP1251 reinterpreting UTF-8');
        assert.ok(findMojibakeRuns(corrupted).length > 0, corrupted);
    }
});

test('recognized mojibake retains its repair round-trip', () => {
    for (const text of ['Блокировка', 'Проверка']) {
        assert.equal(repairLine(corrupt(text)).text, text);
    }
});

test('CP1251 high table (0x80-0xBF) matches the canonical windows-1251 mapping', () => {
    assert.equal(CP1251_HIGH.length, 64);
    for (let i = 0; i < CP1251_HIGH.length; i++) {
        const byte = 0x80 + i;
        if (byte === 0x98) {
            // 0x98 — дыра windows-1251 (bridge в C1); TextDecoder отдаёт U+0098.
            assert.equal(CP1251_HIGH[i], -1);
            continue;
        }
        const canonical = cp1251.decode(Buffer.from([byte])).codePointAt(0);
        assert.equal(CP1251_HIGH[i], canonical, `0x${byte.toString(16)}`);
    }
});

test('all Russian letters round-trip through mojibake repair', () => {
    const letters = 'АБВГДЕЁЖЗИЙКЛМНОПРСТУФХЦЧШЩЪЫЬЭЮЯабвгдеёжзийклмнопрстуфхцчшщъыьэюя';
    assert.equal(repairLine(corrupt(letters)).text, letters);
    for (const letter of letters) {
        const word = `а${letter}а`;
        assert.equal(repairLine(corrupt(word)).text, word, letter);
    }
});

test('short fragments missed by the old heuristic are detected and repaired', () => {
    for (const text of ['нет', 'с', 'м', 'таз', 'ИТОГ']) {
        const corrupted = corrupt(text);
        assert.notEqual(corrupted, text);
        assert.ok(findMojibakeRuns(corrupted).length > 0, `run for ${text}`);
        assert.equal(repairLine(corrupted).text, text, `repair for ${text}`);
        const issues = analyzeFile(`x ${corrupted} y`);
        assert.ok(issues.some((i) => i.kind === 'mojibake'), `issue for ${text}`);
    }
});

test('normal Russian prose and bare Cyrillic are not flagged', () => {
    const samples = [
        'Обычный русский текст: проверка, статус — готово.',
        'Температура 90 °С, угол 90°, «Ряд» и «Сад».',
        'Файл C:\\Users\\Роман\\Отчёты\\итог.md',
        'СУПЕР» КОНТЕЙНЕР… СТАТУС!',
    ];
    for (const sample of samples) {
        assert.deepEqual(analyzeFile(sample), [], sample);
    }
});

test('C1 bridge hole at the edge of a mojibake run is included', () => {
    // «И» = D0 98 -> CP1251 «Р» + U+0098: дыра на краю слова перед пробелом.
    const word = corrupt('перед ЛЮБЫМИ');
    assert.equal(repairLine(`${word} git/gh`).text, 'перед ЛЮБЫМИ git/gh');
    assert.equal(repairLine(`x ${corrupt('И')} y`).text, 'x И y');
});

test('Kazakh, Ukrainian and Belarusian text with non-Russian Cyrillic is not flagged', () => {
    const samples = [
        'Сі',
        'Рі',
        'Сіздің жауабыңыз',
        'Рівне, Рідний дім',
        'Ґрунт і врожай',
        'Беларускае слова ў',
    ];
    for (const sample of samples) {
        assert.deepEqual(analyzeFile(sample), [], sample);
    }
});

test('checkProjectEncodings hint points to an existing autofix script', (t) => {
    const dir = makeTmpDir(t);
    fs.writeFileSync(path.join(dir, 'bad.md'), `Проверка: ${corrupt('Блокировка')}\n`, 'utf8');
    const origLog = console.log;
    const origError = console.error;
    console.log = () => {};
    console.error = () => {};
    try {
        assert.throws(
            () => checkProjectEncodings({ projectRoot: dir }),
            (err) => {
                assert.match(err.message, /Автопочинка:/);
                assert.ok(err.message.includes(fixCli), `hint must name ${fixCli}`);
                return true;
            }
        );
    } finally {
        console.log = origLog;
        console.error = origError;
    }
    assert.ok(fs.existsSync(fixCli));
});

test('encoding-fix repairs mojibake files, strips BOM and is idempotent', (t) => {
    const dir = makeTmpDir(t);
    fs.writeFileSync(path.join(dir, 'ok.md'), `${corrupt('Проверка')}\n`, 'utf8');
    fs.writeFileSync(path.join(dir, 'bom.txt'), '\uFEFFобычный текст', 'utf8');

    const logs = [];
    const result = fixProject(dir, { log: (m) => logs.push(m) });
    assert.equal(result.changedFiles, 2);
    assert.equal(result.fixedFragments, 1);
    assert.deepEqual(result.manual, []);
    assert.equal(fs.readFileSync(path.join(dir, 'ok.md'), 'utf8'), 'Проверка\n');
    assert.equal(fs.readFileSync(path.join(dir, 'bom.txt'), 'utf8'), 'обычный текст');

    const again = fixProject(dir, { log: () => {} });
    assert.equal(again.changedFiles, 0);
    assert.equal(again.fixedFragments, 0);
    assert.deepEqual(again.manual, []);
});

test('encoding-fix reports manual problems and leaves those files untouched', (t) => {
    const dir = makeTmpDir(t);
    const ctrlFile = path.join(dir, 'ctrl.md');
    const latinFile = path.join(dir, 'latin.txt');
    const ctrlText = 'текст\u0001\n';
    fs.writeFileSync(ctrlFile, ctrlText, 'utf8');
    fs.writeFileSync(latinFile, Buffer.from([0xc3, 0x28, 0x0a]));

    const result = fixProject(dir, { log: () => {} });
    assert.equal(result.changedFiles, 0);
    assert.equal(result.manual.length, 2);
    assert.ok(result.manual.some((m) => m.includes('ctrl.md') && m.includes('управляющие символы')));
    assert.ok(result.manual.some((m) => m.includes('latin.txt') && m.includes('UTF-8')));
    assert.equal(fs.readFileSync(ctrlFile, 'utf8'), ctrlText);
    assert.deepEqual(fs.readFileSync(latinFile), Buffer.from([0xc3, 0x28, 0x0a]));
});

test('encoding-fix CLI: dry-run leaves files, real run fixes, bad args exit 2', (t) => {
    const dir = makeTmpDir(t);
    const file = path.join(dir, 'bad.md');
    fs.writeFileSync(file, `${corrupt('Тест')}\n`, 'utf8');

    const dry = spawnSync(process.execPath, [fixCli, '--project', dir, '--dry-run'], { encoding: 'utf8' });
    assert.equal(dry.status, 0, dry.stderr);
    assert.match(dry.stdout, /dry-run/);
    assert.equal(fs.readFileSync(file, 'utf8'), `${corrupt('Тест')}\n`);

    const run = spawnSync(process.execPath, [fixCli, '--project', dir], { encoding: 'utf8' });
    assert.equal(run.status, 0, run.stderr);
    assert.equal(fs.readFileSync(file, 'utf8'), 'Тест\n');

    const rerun = spawnSync(process.execPath, [fixCli, '--project', dir], { encoding: 'utf8' });
    assert.equal(rerun.status, 0, rerun.stderr);

    const badArg = spawnSync(process.execPath, [fixCli, '--bogus'], { encoding: 'utf8' });
    assert.equal(badArg.status, 2);

    const missingDir = spawnSync(process.execPath, [fixCli, '--project', path.join(dir, 'no-such-dir')], { encoding: 'utf8' });
    assert.equal(missingDir.status, 2);

    const help = spawnSync(process.execPath, [fixCli, '--help'], { encoding: 'utf8' });
    assert.equal(help.status, 0);
    assert.match(help.stdout, /Usage:/);
});

test('collectProjectFiles honors root .gitignore', (t) => {
    const dir = makeTmpDir(t);
    fs.writeFileSync(path.join(dir, '.gitignore'), 'skip/\n', 'utf8');
    fs.mkdirSync(path.join(dir, 'skip'));
    fs.writeFileSync(path.join(dir, 'skip', 'bad.md'), corrupt('Проверка'), 'utf8');
    fs.writeFileSync(path.join(dir, 'ok.md'), 'текст', 'utf8');

    const { files, stats } = collectProjectFiles(dir);
    const names = files.map((f) => path.basename(f));
    assert.ok(!names.includes('bad.md'), 'skip/ must be ignored');
    assert.ok(names.includes('ok.md'));
    assert.equal(stats.skippedDirs, 1);
});
