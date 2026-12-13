const { test } = require('node:test');
const assert = require('node:assert/strict');
const { analyzeFile, findMojibakeRuns, repairLine } = require('./encoding-check.cjs');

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
    const decoder = new TextDecoder('windows-1251');
    for (const text of ['Тест', 'Блокировка']) {
        const corrupted = decoder.decode(Buffer.from(text, 'utf8'));
        assert.notEqual(corrupted, text, 'fixture must exercise CP1251 reinterpreting UTF-8');
        assert.ok(findMojibakeRuns(corrupted).length > 0, corrupted);
    }
});

test('recognized mojibake retains its repair round-trip', () => {
    const decoder = new TextDecoder('windows-1251');
    for (const text of ['Блокировка', 'Проверка']) {
        const corrupted = decoder.decode(Buffer.from(text, 'utf8'));
        assert.equal(repairLine(corrupted).text, text);
    }
});
