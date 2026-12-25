// Автопочинка кодировки проекта: строгий UTF-8 без BOM + восстановление
// mojibake (двойное кодирование UTF-8 -> CP1251). Обратная сторона
// encoding-check.cjs — та же карта файлового множества (collectProjectFiles),
// те же анализаторы (analyzeFile/repairFileText): что check считает
// нарушением, то fix и чинит, списки не разъезжаются.
//
// Использование:
//   node lib/encoding-fix.cjs --project <корень проекта> [--dry-run]
//
// --dry-run — только показать план изменений, файлы не трогать.
// Выходной код: 0 — чинить нечего / всё починено; 1 — остались проблемы,
// которые скрипт чинить не умеет (не-UTF-8 байты, управляющие символы
// вне мохибейк-прогонов) — их править вручную; 2 — неверные аргументы.

const fs = require('fs');
const path = require('path');
const {
    collectProjectFiles,
    analyzeFile,
    repairFileText,
    isBinary,
    SOURCE_EXTENSIONS,
} = require('./encoding-check.cjs');

function usage() {
    return [
        'Usage: node lib/encoding-fix.cjs --project <корень проекта> [--dry-run]',
        '  --project  корень проекта (по умолчанию — текущий каталог)',
        '  --dry-run  только показать план изменений, файлы не трогать',
    ].join('\n');
}

function parseArgs(argv) {
    const args = { project: null, dryRun: false, help: false };
    for (let i = 0; i < argv.length; i++) {
        const a = argv[i];
        if (a === '--project') {
            args.project = argv[++i];
        } else if (a === '--dry-run') {
            args.dryRun = true;
        } else if (a === '--help' || a === '-h') {
            args.help = true;
        } else {
            throw new Error(`Неизвестный аргумент: ${a}\n${usage()}`);
        }
    }
    return args;
}

function preview(s) {
    return s.length > 60 ? s.slice(0, 60) + '...' : s;
}

/**
 * Починить кодировки всех текстовых файлов проекта.
 *
 * Возвращает { changedFiles, fixedFragments, manual } — числа и список
 * проблем, которые авто-починка не покрывает (их нужно показать юзеру,
 * а не молча проглотить).
 */
function fixProject(root, opts = {}) {
    const dryRun = opts.dryRun === true;
    const log = opts.log || console.log;

    const { ignore, stats, files } = collectProjectFiles(root);
    log(
        `[encoding-fix] Сканирую ${root}: файлов ${stats.files}` +
        (ignore ? `, пропущено по .gitignore: каталогов ${stats.skippedDirs}, файлов ${stats.skippedFiles}` : '')
    );

    let changedFiles = 0;
    let fixedFragments = 0;
    const manual = [];

    for (const file of files) {
        const relPath = path.relative(root, file);
        let buffer;
        try {
            buffer = fs.readFileSync(file);
        } catch (e) {
            manual.push(`${relPath} :: не читается: ${e.message}`);
            continue;
        }

        // Бинарники не трогаем — у них нет кодировки (тот же признак, что в check).
        if (isBinary(buffer)) continue;

        const decoder = new TextDecoder('utf-8', { fatal: true });
        let text;
        try {
            text = decoder.decode(buffer);
        } catch (e) {
            manual.push(`${relPath} :: файл не является валидным UTF-8 — перекодируй вручную`);
            continue;
        }

        // BOM убираем ровно как это делает check (он молча удаляет при проверке).
        let hasBom = false;
        if (buffer.length >= 3 && buffer[0] === 0xef && buffer[1] === 0xbb && buffer[2] === 0xbf) {
            buffer = buffer.slice(3);
            text = decoder.decode(buffer);
            hasBom = true;
        }

        // Mojibake чиним только в тех расширениях, которые проверяет check.
        let issues = [];
        if (SOURCE_EXTENSIONS.includes(path.extname(file).toLowerCase())) {
            issues = analyzeFile(text);
        }
        if (!hasBom && issues.length === 0) continue;

        const repaired = repairFileText(text);
        const remaining = analyzeFile(repaired);
        const remainingCtrl = remaining.filter((i) => i.kind === 'ctrl');
        const remainingOther = remaining.filter((i) => i.kind !== 'ctrl');
        const fixed = issues.length - remaining.length;

        // Управляющие символы вне мохибейк-прогонов и недоделанные фрагменты
        // авто-починка не умеет — их честно показываем, а не глотаем.
        for (const issue of remainingCtrl.slice(0, 5)) {
            manual.push(`${relPath} :: line ${issue.line}: управляющие символы ${issue.raw} — удали вручную`);
        }
        if (remainingOther.length > 0) {
            for (const issue of remainingOther.slice(0, 5)) {
                manual.push(`${relPath} :: line ${issue.line}: не чинится: "${preview(issue.raw)}"`);
            }
            continue; // полу-починенный файл не пишем
        }
        if (!hasBom && repaired === text) continue; // остались только ctrl-замечания

        if (dryRun) {
            log(`[encoding-fix] (dry-run) ${relPath}: фрагментов ${fixed}${hasBom ? ', BOM будет удалён' : ''}`);
            for (const issue of issues.slice(0, 5)) {
                log(`    line ${issue.line}: "${preview(issue.raw)}" -> "${issue.kind === 'ctrl' ? '<ctrl>' : preview(issue.fixed)}"`);
            }
            if (issues.length > 5) log(`    ... и ещё ${issues.length - 5} фрагмент(ов)`);
            changedFiles++;
            fixedFragments += fixed;
            continue;
        }

        fs.writeFileSync(file, Buffer.from(repaired, 'utf8'));
        changedFiles++;
        fixedFragments += fixed;
        log(`[encoding-fix] ${relPath}: починено фрагментов ${fixed}${hasBom ? ', удалён BOM' : ''}`);
    }

    const suffix = dryRun ? ' (dry-run, файлы не изменялись)' : '';
    log(`[encoding-fix] Файлов изменено: ${changedFiles}, фрагментов починено: ${fixedFragments}${suffix}`);
    if (manual.length > 0) {
        log(`[encoding-fix] Требуют ручной правки (${manual.length}):`);
        for (const line of manual) log(`  ${line}`);
    }
    return { changedFiles, fixedFragments, manual };
}

if (require.main === module) {
    let args;
    try {
        args = parseArgs(process.argv.slice(2));
    } catch (e) {
        console.error(String(e.message));
        process.exit(2);
    }
    if (args.help) {
        console.log(usage());
        process.exit(0);
    }
    const root = path.resolve(args.project || process.cwd());
    if (!fs.existsSync(root)) {
        console.error(`[encoding-fix] Каталог не найден: ${root}\n${usage()}`);
        process.exit(2);
    }
    const result = fixProject(root, { dryRun: args.dryRun });
    process.exit(result.manual.length > 0 ? 1 : 0);
}

module.exports = { fixProject, parseArgs, usage };
