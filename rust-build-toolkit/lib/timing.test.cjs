// Контракт замера времени сборки (24.12.2026).
//
// Зачем: без замеров «сборка идёт очень долго» — без цифр. Отчёт обязан
// показать длительность каждой фазы (prep, каждая дочерняя команда, подпись,
// NSIS...) и итог; лог копится в temp/build-timings.log между запусками.

const test = require('node:test');
const assert = require('node:assert');
const fs = require('fs');
const os = require('os');
const path = require('path');

const timing = require('./timing.cjs');

test('formatDuration: ms / s / m', () => {
    assert.equal(timing.formatDuration(42), '42 ms');
    assert.equal(timing.formatDuration(1500), '1.5 s');
    assert.equal(timing.formatDuration(125000), '2m 5.0s');
    assert.equal(timing.formatDuration(-5), '0 ms');
});

test('time/timeAsync пишут этапы с длительностью и вложенностью', async () => {
    timing.begin('build');
    const v = timing.time('prep', () => {
        timing.time('prep: npm', () => 1);
        return 7;
    });
    assert.strictEqual(v, 7);
    const a = await timing.timeAsync('async step', async () => {
        timing.record('[cmd] cargo build --release', 1234);
        return 'ok';
    });
    assert.strictEqual(a, 'ok');

    const report = timing.finish();
    assert.match(report, /Время выполнения: build/);
    assert.match(report, /prep\b/);
    assert.match(report, /prep: npm/);
    assert.match(report, /\[cmd\] cargo build --release/);
    assert.match(report, /async step/);
    assert.match(report, /ИТОГО/);
    timing.reset();
});

test('finish дописывает строку в лог-файл', () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'timing-'));
    const logFile = path.join(dir, 'build-timings.log');
    timing.begin('build');
    timing.time('prep', () => {});
    timing.finish({ logFile });
    timing.begin('installer');
    timing.time('sign', () => {});
    timing.finish({ logFile });

    const lines = fs.readFileSync(logFile, 'utf8').trim().split('\n');
    assert.strictEqual(lines.length, 2);
    assert.match(lines[0], /\| build \| ИТОГО /);
    assert.match(lines[0], /prep=/);
    assert.match(lines[1], /\| installer \| ИТОГО /);
    assert.match(lines[1], /sign=/);
    timing.reset();
});

test('без begin замер — no-op (не падает, finish пустой)', () => {
    timing.reset();
    timing.record('x', 10);
    assert.strictEqual(timing.time('y', () => 5), 5);
    assert.strictEqual(timing.formatReport(), '');
    assert.strictEqual(timing.finish(), '');
});

test('resolveLogFile: рядом с buildTemp, без него — null', () => {
    assert.strictEqual(timing.resolveLogFile({}), null);
    const got = timing.resolveLogFile({ buildTemp: path.join('D:', 'proj', 'temp', 'buildtmp') });
    assert.strictEqual(got, path.join('D:', 'proj', 'temp', 'build-timings.log'));
});
