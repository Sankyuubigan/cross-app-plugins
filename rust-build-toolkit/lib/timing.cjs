// Замер длительности сборки и её этапов.
//
// Один прогон CLI = один отчёт: cli.cjs зовёт begin(command) до команды и
// finish() в finally (отчёт печатается даже при падении — особенно тогда он
// и нужен). Этапы пишутся через time() / timeAsync() (именованные фазы),
// а run.cjs::run() автоматически замеряет каждую дочернюю команду.
//
// Отчёт: таблица в консоль + одна строка в build-timings.log рядом с папкой
// buildtmp (temp проекта) — история сборок без загрязнения git.
//
// Модуль без состояния, когда замер не начат (record/time — no-op): тесты и
// утилиты, дергающие build.cjs напрямую, работают как раньше.

const fs = require('fs');
const path = require('path');

const MAX_LABEL = 90;

let state = null;

function elapsedMs(t0) {
    return Number(process.hrtime.bigint() - t0) / 1e6;
}

function truncate(s, n = MAX_LABEL) {
    const oneLine = String(s).replace(/\s+/g, ' ').trim();
    return oneLine.length > n ? oneLine.slice(0, n - 1) + '…' : oneLine;
}

function begin(command) {
    state = { command, start: process.hrtime.bigint(), entries: [], depth: 0 };
}

function reset() {
    state = null;
}

function record(name, ms, depth) {
    if (!state) return;
    state.entries.push({
        name: truncate(name),
        ms,
        depth: depth === undefined ? state.depth : depth,
    });
}

// Синхронная фаза: имя + функция. Возвращает результат функции.
function time(name, fn) {
    if (!state) return fn();
    const t0 = process.hrtime.bigint();
    state.depth++;
    try {
        return fn();
    } finally {
        state.depth--;
        record(name, elapsedMs(t0), state.depth);
    }
}

// Асинхронная фаза (installer/release/build запускают async-шаги).
async function timeAsync(name, fn) {
    if (!state) return fn();
    const t0 = process.hrtime.bigint();
    state.depth++;
    try {
        return await fn();
    } finally {
        state.depth--;
        record(name, elapsedMs(t0), state.depth);
    }
}

function formatDuration(ms) {
    if (!Number.isFinite(ms) || ms < 0) ms = 0;
    if (ms < 1000) return `${Math.round(ms)} ms`;
    if (ms < 60000) return `${(ms / 1000).toFixed(1)} s`;
    const m = Math.floor(ms / 60000);
    const s = (ms % 60000) / 1000;
    return `${m}m ${s.toFixed(1)}s`;
}

function formatReport() {
    if (!state) return '';
    const total = elapsedMs(state.start);
    const rows = state.entries.map((e) => ({
        left: '  '.repeat(e.depth + 1) + e.name,
        value: formatDuration(e.ms),
    }));
    const width = Math.min(
        70,
        Math.max(24, ...rows.map((r) => r.left.length)),
    );
    const lines = [];
    lines.push(`\n=== Время выполнения: ${state.command} ===`);
    for (const r of rows) {
        lines.push(`  ${r.left.padEnd(width)}  ${r.value.padStart(9)}`);
    }
    lines.push(`  ${'ИТОГО'.padEnd(width)}  ${formatDuration(total).padStart(9)}`);
    return lines.join('\n');
}

function summaryLine() {
    if (!state) return '';
    const stamp = new Date().toISOString().replace('T', ' ').slice(0, 19);
    const total = formatDuration(elapsedMs(state.start));
    const stages = state.entries
        .map((e) => `${'.'.repeat(e.depth)}${e.name}=${formatDuration(e.ms)}`)
        .join('; ');
    return `${stamp} | ${state.command} | ИТОГО ${total}${stages ? ' | ' + stages : ''}`;
}

// Лог таймингов: рядом с папкой сборки (temp/build-timings.log). Нет
// buildTemp (doctor/init) — лог не пишется, только консоль.
function resolveLogFile(cfg) {
    const dir = cfg && cfg.buildTemp ? path.dirname(cfg.buildTemp) : null;
    return dir ? path.join(dir, 'build-timings.log') : null;
}

function finish(opts = {}) {
    if (!state) return '';
    const report = formatReport();
    const line = summaryLine();
    console.log(report);
    if (opts.logFile) {
        try {
            // temp/ может отсутствовать (первый запуск/чистый клон) — создаём.
            fs.mkdirSync(path.dirname(opts.logFile), { recursive: true });
            fs.appendFileSync(opts.logFile, line + '\n', 'utf8');
            console.log(`[timing] Лог: ${opts.logFile}`);
        } catch (e) {
            console.warn(`[timing] WARN: не удалось записать ${opts.logFile}: ${e.message}`);
        }
    }
    state = null;
    return report;
}

module.exports = {
    begin,
    reset,
    record,
    time,
    timeAsync,
    formatDuration,
    formatReport,
    summaryLine,
    resolveLogFile,
    finish,
};
