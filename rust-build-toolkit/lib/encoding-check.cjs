// Проверка кодировки файлов проекта (UTF-8 strict, без BOM, без mojibake / кракозябр CP1251)

const fs = require('fs');
const path = require('path');

// Папки и файлы, которые не нужно проверять.
// ВАЖНО: папка проекта "test" исключается лишь частично — вендорные архивы
// zapret внутри неё пропускаются по расширениям, но собственные исходники
// (например .py) проверяются наравне со всем остальным.
const EXCLUDE_DIRS = ['node_modules', 'target', '.git', 'dist', 'build', '.vite', '.next', 'out',
    // Скрап-папка проекта (по core §1.2): промежуточные файлы пайплайна,
    // отладочные дампы, машинный вывод. По конвенции она под gitignore,
    // исходников там не бывает, а бинарные артефакты (WAV, SRT-дампы)
    // только мешали проверке. Проверять в ней нечего.
    'temp'];
const EXCLUDE_EXTENSIONS = ['.png', '.jpg', '.jpeg', '.ico', '.exe', '.sys', '.dll', '.bin', '.zip', '.7z', '.rar', '.wixobj', '.wixpdb', '.pdf', '.woff', '.woff2', '.ttf', '.log', '.sqlite', '.db',
    // Медиа и бинарные ресурсы. Перечислены явно, потому что список расширений
    // неполон по определению, но основную защиту даёт isBinary() ниже.
    '.wav', '.mp3', '.mp4', '.mkv', '.avi', '.webm', '.mov', '.m4a', '.flac', '.ogg',
    '.onnx', '.icns', '.gguf', '.bin2', '.safetensors', '.pt', '.pth', '.npy', '.npz'];
// Файлы-логи сборки: сюда попадает перенаправленный stdout/stderr, их кодировка
// не имеет отношения к исходникам и всегда будет битой из-за консоли Windows.
const EXCLUDE_FILES = ['build_out.txt', 'build_err.txt', 'npm-debug.log', 'yarn-error.log',
    // Зеркало лога приложения (plugin-log-collector). Содержит stdout/stderr
    // внешних процессов — llama-server печатает ANSI-цветом, и escape-последовательности
    // попадают в файл как есть. Это вывод программы, а не исходник:
    // кодировка тут не имеет отношения к тому, что проверяем.
    'last_logs.txt'];
const SOURCE_EXTENSIONS = ['.rs', '.ts', '.tsx', '.js', '.jsx', '.mjs', '.cjs', '.json', '.nsh', '.bat', '.cmd', '.ps1', '.py', '.html', '.css', '.yml', '.yaml', '.toml', '.txt', '.md', '.ini', '.cfg'];

// ---------------------------------------------------------------------------
// Слой `.gitignore`
// ---------------------------------------------------------------------------
// Зачем он, если выше есть EXCLUDE_DIRS/EXCLUDE_EXTENSIONS/EXCLUDE_FILES:
// это перечисления того, что уже сломалось. Каждый новый тип артефакта
// (venv, веса моделей, перенаправленный вывод консоли, логи стендов) требует
// дописывать ещё одну строку в чужой файл — список заведомо неполон, и правки
// копятся в разных проектах отдельно.
//
// `.gitignore` отвечает на тот же вопрос («это не наш исходник») и уже ведётся
// пользователем руками. Читать его — значит не заводить второй список.
//
// ОГРАНИЧЕНИЕ (осознанное): читается только `.gitignore` в корне проекта.
// Вложенные не читаются, как и `.git/info/exclude` и глобальные исключения git.
// Для цели «не сканировать артефакты» этого достаточно; при появлении проекта,
// где артефакты описаны во вложенном файле, — доработать здесь.

const GITIGNORE_NAME = '.gitignore';

/** Экранирует символ для RegExp. */
function escapeRe(char) {
    return char.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}

/**
 * Переводит паттерн gitignore в RegExp по правилам git.
 *
 * Поддерживается: `*` (не заходит за `/`), `?`, `**`, классы `[...]`,
 * экранирование `\\`, ведущий `/` (от корня), слэш внутри (корневой паттерн),
 * хвостовой `/` (только каталоги), ведущий `!` (отрицание).
 */
function patternToRegExp(pattern) {
    let out = '';
    for (let i = 0; i < pattern.length; i++) {
        const char = pattern[i];
        if (char === '*') {
            if (pattern[i + 1] === '*') {
                // `**/` — ноль или больше каталогов: `a/**/b` ловит и `a/b`.
                if (pattern[i + 2] === '/') {
                    out += '(?:.*/)?';
                    i += 2;
                } else {
                    out += '.*';
                    i += 1;
                }
            } else {
                out += '[^/]*';
            }
        } else if (char === '?') {
            out += '[^/]';
        } else if (char === '[') {
            const end = pattern.indexOf(']', i + 1);
            if (end === -1) {
                out += '\\[';
            } else {
                let cls = pattern.slice(i + 1, end);
                if (cls[0] === '!') cls = '^' + cls.slice(1);
                out += '[' + cls + ']';
                i = end;
            }
        } else if (char === '\\') {
            if (i + 1 < pattern.length) {
                out += escapeRe(pattern[i + 1]);
                i += 1;
            } else {
                out += '\\\\';
            }
        } else {
            out += escapeRe(char);
        }
    }
    return out;
}

/**
 * Читает `.gitignore` корня проекта в правила проверки.
 *
 * Возвращает `null`, если файла нет: вызывающий код тогда ведёт себя как раньше,
 * и проект без git не ломает чужие инструменты.
 */
function loadGitignore(root) {
    const file = path.join(root, GITIGNORE_NAME);
    if (!fs.existsSync(file)) return null;

    const text = fs.readFileSync(file, 'utf8');
    const rules = [];
    for (const rawLine of text.split(/\r?\n/)) {
        const line = rawLine.trim();
        if (!line || line.startsWith('#')) continue;

        let negate = false;
        let pattern = line;
        if (pattern.startsWith('!')) {
            negate = true;
            pattern = pattern.slice(1);
        }

        let dirOnly = false;
        if (pattern.endsWith('/')) {
            dirOnly = true;
            pattern = pattern.slice(0, -1);
        }
        if (!pattern) continue;

        // Без слэша (кроме хвостового) паттерн совпадает с любым сегментом пути,
        // с ведущим или внутренним — только от корня. Ведущий слэш — это признак
        // якоря, а не часть имени: `/test` значит «каталог test в корне», и
        // оставлять его в теле паттерна значит искать подкаталог `/test` где-то
        // внутри дерева (не сработает никогда).
        let anchored = pattern.includes('/');
        if (pattern.startsWith('/')) {
            anchored = true;
            pattern = pattern.slice(1);
        }
        if (!pattern) continue;

        const body = patternToRegExp(pattern);
        const source = anchored ? `^${body}` : `^(?:.*/)?${body}`;
        rules.push({
            negate,
            dirOnly,
            source: `${source}(?:/.*)?$`,
        });
    }

    return { file, rules };
}

/**
 * Игнорируется ли путь.
 *
 * Два правила git, оба важны и оба нарушались простой реализацией «последнее
 * совпадение выигрывает» по одному пути:
 *
 * 1. «Последнее совпадение выигрывает»: отрицание `!` отменяет более раннее
 *    правило, а не добавляется в конец списка.
 * 2. Исключённый каталог исключает всё содержимое, и re-include внутрь него
 *    невозможен (gitignore(5)): «It is not possible to re-include a file if a
 *    parent directory of that file is excluded». Поэтому сначала проверяются
 *    каталоги-родители, и любое совпадение там — окончательный ответ.
 *
 * Практически правило 2 и так достигается обрезкой в walkDir, но предикат
 * обязан быть верен сам по себе: иначе он врал бы при вызове без обхода.
 */
function makeIgnoreTest(ignore) {
    if (!ignore || ignore.rules.length === 0) return null;
    const compiled = ignore.rules.map(rule => ({ ...rule, re: new RegExp(rule.source) }));

    function evaluate(target, isDir) {
        let ignored = false;
        for (const rule of compiled) {
            if (rule.dirOnly && !isDir) continue;
            if (rule.re.test(target)) ignored = !rule.negate;
        }
        return ignored;
    }

    return function isIgnored(relPath, isDir) {
        const parts = relPath.split('/');
        for (let i = 1; i < parts.length; i++) {
            if (evaluate(parts.slice(0, i).join('/'), true)) return true;
        }
        return evaluate(relPath, isDir);
    };
}

// ---------------------------------------------------------------------------
// Таблица CP1251
// ---------------------------------------------------------------------------
// Диапазон 0x80-0xBF: символ -> байт. Индекс массива = байт - 0x80.
// Канонический windows-1251 (WHATWG): в 0xA1-0xA3 — Ў/ў/Ј (U+040E/U+045E/
// U+0408), а не Ё/Ђ/Є. Точность таблицы сторожит тест сверкой с
// TextDecoder('windows-1251') по каждому байту 0x80-0xBF.
// 0x98 в CP1251 не определён (-1): своего символа у него нет, но как «мост»
// он остаётся байтом 0x98 внутри битого прогона (см. runCharToByte/isBridgeChar).
const CP1251_HIGH = [
    // 0x80-0x8F
    0x0402, 0x0403, 0x201a, 0x0453, 0x201e, 0x2026, 0x2020, 0x2021,
    0x20ac, 0x2030, 0x0409, 0x2039, 0x040a, 0x040c, 0x040b, 0x040f,
    // 0x90-0x9F
    0x0452, 0x2018, 0x2019, 0x201c, 0x201d, 0x2022, 0x2013, 0x2014,
    -1, 0x2122, 0x0459, 0x203a, 0x045a, 0x045c, 0x045b, 0x045f,
    // 0xA0-0xAF
    0x00a0, 0x040e, 0x045e, 0x0408, 0x00a4, 0x0490, 0x00a6, 0x00a7,
    0x0401, 0x00a9, 0x0404, 0x00ab, 0x00ac, 0x00ad, 0x00ae, 0x0407,
    // 0xB0-0xBF
    0x00b0, 0x00b1, 0x0406, 0x0456, 0x0491, 0x00b5, 0x00b6, 0x00b7,
    0x0451, 0x2116, 0x0454, 0x00bb, 0x0458, 0x0405, 0x0455, 0x0457,
];

// Обратная карта символ -> байт строится из той же таблицы (единый SSOT),
// плюс А-Я/а-я (0xC0..0xFF). В канонической таблице дублей нет — каждый
// символ получает ровно один байт.
const ENCODE = new Map();
for (let i = 0; i < CP1251_HIGH.length; i++) {
    const code = CP1251_HIGH[i];
    if (code >= 0) ENCODE.set(code, 0x80 + i);
}
for (let c = 0x0410; c <= 0x044f; c++) ENCODE.set(c, 0xc0 + (c - 0x0410)); // А-Я а-я

// Управляющие символы, которые не могут встречаться в исходниках:
// C0 (кроме \t \n \r) и C1 (0x80-0x9F). Последние особенно опасны — это
// "неопределённые" байты CP1251, которые остаются после битой перекодировки
// и ломают вывод в консоль/лог.
const CTRL_CHARS = /[\u0000-\u0008\u000b\u000c\u000e-\u001f\u007f-\u009f]/;

// ---------------------------------------------------------------------------
// Валидатор UTF-8: длина корректной последовательности, начинающейся с позиции i.
// Возвращает 0, если байт не может начинать валидную последовательность.
// ---------------------------------------------------------------------------
function utf8SeqLen(bytes, i) {
    const b0 = bytes[i];
    if (b0 === undefined) return 0;
    if (b0 < 0x80) return 1;
    const cont = (n) => (bytes[n] !== undefined && bytes[n] >= 0x80 && bytes[n] <= 0xbf ? 1 : 0);
    if (b0 >= 0xc2 && b0 <= 0xdf) return cont(i + 1) ? 2 : 0;
    if (b0 === 0xe0) return cont(i + 1) && bytes[i + 1] <= 0x9f && cont(i + 2) ? 3 : 0;
    if ((b0 >= 0xe1 && b0 <= 0xec) || b0 === 0xee || b0 === 0xef) {
        return cont(i + 1) && cont(i + 2) ? 3 : 0;
    }
    if (b0 === 0xed) return cont(i + 1) && bytes[i + 1] <= 0x9f && cont(i + 2) ? 3 : 0;
    if (b0 === 0xf0) return cont(i + 1) && bytes[i + 1] >= 0x90 && cont(i + 2) && cont(i + 3) ? 4 : 0;
    if (b0 >= 0xf1 && b0 <= 0xf3) return cont(i + 1) && cont(i + 2) && cont(i + 3) ? 4 : 0;
    if (b0 === 0xf4) return cont(i + 1) && bytes[i + 1] <= 0x8f && cont(i + 2) && cont(i + 3) ? 4 : 0;
    return 0; // 0x80-0xC1 и 0xF5-0xFF не могут начинать последовательность
}

const isCyrillicCode = (code) => code >= 0x0400 && code <= 0x04ff;

// Символы-разделители, которые вклиниваются ВНУТРЬ мохибейк-прогонов при
// многократной перекодировке. Сами по себе они не текст, но и не разрыв:
// соответствующий им байт (0x98, 0x9C, ...) — это хвост предыдущей
// UTF-8-последовательности, поэтому прогон надо восстанавливать вместе с ними.
const isBridgeChar = (code) =>
    code === 0x0020 || code === 0x00a0 || (code >= 0x0080 && code <= 0x009f);

// Максимальные участки "подозрительных" символов: кириллица + спецсимволы CP1251.
// Пробелы и "дыры" CP1251 (U+0080-U+009F) считаются ЧАСТЬЮ участка, если с
// обеих сторон от них идёт кириллица. Причина: при многократной битой
// перекодировке между буквами появляются "мусорные" пробелы/неразрывные
// пробелы. Если рвать по ним участок, мохибейк рассыпается на короткие
// кусочки и перестаёт детектироваться — а именно это нужно ловить.
function suspiciousSpans(line) {
    const spans = [];
    const codes = [];
    for (let i = 0; i < line.length; i++) codes.push(line.charCodeAt(i));

    // C1-дыры (0x80-0x9F) — сами по себе байты мохибейка: например, «И» после
    // двойной перекодировки — это "Р" + U+0098, и дыра может стоять на краю
    // слова перед пробелом. Поэтому это suspicion-символ, а не разделитель;
    // в обычном тексте C1 не бывает (их отдельно ловит проверка ctrl).
    const isSuspicious = (c) => c >= 0 && (isCyrillicCode(c) || ENCODE.has(c) || (c >= 0x0080 && c <= 0x009f));
    const isFiller = isBridgeChar;

    let start = -1;
    for (let i = 0; i <= line.length; i++) {
        const code = i < line.length ? codes[i] : -1;
        let extend = false;
        if (isSuspicious(code)) {
            extend = true;
        } else if (isFiller(code) && start !== -1) {
            // Пробел/-дыра продолжают участок, только если дальше снова кириллица.
            let j = i;
            while (j < line.length && isFiller(codes[j])) j++;
            extend = j < line.length && isSuspicious(codes[j]);
        }
        if (extend) {
            if (start === -1) start = i;
        } else if (start !== -1) {
            if (i - start >= 2) spans.push({ start, end: i });
            start = -1;
        }
    }
    return spans;
}

// Дискриминант "настоящий мохибейк" vs "случайное совпадение".
//
// Одиночные кириллические буквы иногда случайно дают валидный UTF-8:
//   "СЁ" -> байты D1 A1 -> декодируется как "Я" (ложное срабатывание!)
// Поэтому голой валидности байтов мало — нужен второй признак. Их два,
// каждый закрывает свой класс настоящих прогонов (инцидент B25):
//
// 1. МАРКЕР: C1-дыры или редкие для русского CP1251-символы (Ђ, Ѓ, Ѕ, ј, ў,
//    Ј, Љ...). Обычная типографика сюда НЕ входит: многоточие, тире и кавычки
//    допустимы в нормальном русском тексте и сами по себе ничего не доказуют.
//    Например, «КОНТЕЙНЕР… » содержит "\u0420…" ("Р" + "…"), которое случайно
//    декодируется как "Е", но текст не испорчен.
//    Для длинных прогонов (decoded > 1) маркера достаточно.
//    Для ОДИНОЧНОЙ decoded-буквы годится только однозначно чужой славянским
//    алфавитам маркер (сербско-македонские Ђ Ѓ Ѕ Ј Љ ђ ѓ ѕ ј љ... и C1-дыры):
//    "\u0421\u0403" -> "с", "\u0420\u0458" -> "м" — легитимные хвосты битого
//    прогона. А «і», «ў», «є», «ї», «ґ» живут в украинском/белорусском/казахском:
//    "Рі" из нормального «Рівне» декодируется в "г" и неотличимо от хвоста,
//    поэтому одиночной букве они не доверяют.
// 2. ЧИСТО БУКВЕННЫЙ прогон: decoded состоит только из кириллических букв
//    (между словами — одиночные пробелы), минимум две буквы. Случайность
//    такой структуры в нормальном тексте почти невозможна: кириллический
//    decoded требует лид-байта Р/С (D0/D1), а следом CP1251-байт 0x80-0xBF;
//    в нормальном тексте за Р/С такие байты не идут. Так ловится
//    "\u0421\u201a\u0420\u00b0\u0420\u00b7" -> "таз" — ни одного маркера.
function isStrongMojibake(original, decoded) {
    if (!/[\u0400-\u04ff]/.test(decoded)) return false;

    const bytes = [];
    for (let i = 0; i < original.length; i++) bytes.push(runCharToByte(original.charCodeAt(i)));
    if (bytes.some((b) => b === undefined)) return false;
    const used = Buffer.from(bytes).toString('utf8');
    if (Buffer.compare(Buffer.from(used, 'utf8'), Buffer.from(bytes)) !== 0) return false;
    const cyr = (decoded.match(/[\u0400-\u04ff]/g) || []).length;
    if (cyr === 0) return false;

    // Признак 1: редкий CP1251-символ или C1-дыра в исходном прогоне.
    const MARKER = /[\u0080-\u009f\u0402\u0403\u0405\u0408\u0409\u040a\u040b\u040c\u040f\u0452\u0453\u0454\u0455\u0456\u0457\u0458\u0459\u045a\u045b\u045c\u045e\u045f\u0490\u0491\u040e]/;
    // Только «экзотика» + C1-дыры: см. комментарий над функцией.
    const MARKER_EXOTIC = /[\u0080-\u009f\u0402\u0403\u0405\u0408\u0409\u040a\u040b\u040c\u040f\u0452\u0453\u0455\u0458\u0459\u045a\u045b\u045c\u045f]/;
    if (decoded.length > 1) {
        if (MARKER.test(original)) return cyr / decoded.length >= 0.5;
    } else if (MARKER_EXOTIC.test(original) && /[\u0410-\u044f\u0401\u0451]/.test(decoded)) {
        return true;
    }

    // Признак 2: чисто буквенный прогон (без тире/кавычек/хвостов).
    return cyr >= 2 && /^[\u0400-\u04ff]+(?: [\u0400-\u04ff]+)*$/.test(decoded);
}

// Байтовое представление символа прогона. Мост-символы (пробел/NBSP/U+0098..)
// отображаются в собственные байты 0x20/0xA0/0x98.. — это хвосты, которые
// и образуют "рваный" UTF-8, и должны участвовать в обратном декодировании.
function runCharToByte(code) {
    if (ENCODE.has(code)) return ENCODE.get(code);
    if (isBridgeChar(code)) return code === 0x00a0 ? 0xa0 : code;
    return undefined;
}

// Внутри участка ищем максимальные подпоследовательности байтов, которые
// декодируются как валидный UTF-8. Именно они и есть мохибейк.
function findMojibakeRuns(line) {
    const runs = [];
    for (const span of suspiciousSpans(line)) {
        const raw = line.slice(span.start, span.end);
        const bytes = [];
        for (let i = 0; i < raw.length; i++) bytes.push(runCharToByte(raw.charCodeAt(i)));

        let i = 0;
        while (i < bytes.length) {
            const len = utf8SeqLen(bytes, i);
            if (len === 0) { i++; continue; }
            // Собираем максимальный валидный прогон
            let end = i;
            while (end < bytes.length) {
                const l = utf8SeqLen(bytes, end);
                if (l === 0) break;
                end += l;
            }
            const segStart = span.start + i;
            const segEnd = span.start + end;
            const original = line.slice(segStart, segEnd);
            const decoded = Buffer.from(bytes.slice(i, end)).toString('utf8');
            if (decoded !== original && /[\u0400-\u04ff]/.test(decoded) && isStrongMojibake(original, decoded)) {
                runs.push({ start: segStart, end: segEnd, text: original, fixed: decoded });
            }
            i = end;
        }
    }
    return runs;
}

function repairMojibakeRun(run) {
    return run.fixed;
}

// Восстановление целой строки: заменяем все мохибейк-фрагменты.
function repairLine(line) {
    const runs = findMojibakeRuns(line);
    if (runs.length === 0) return { text: line, repaired: false, runs: [] };
    let out = '';
    let pos = 0;
    for (const run of runs) {
        out += line.slice(pos, run.start) + run.fixed;
        pos = run.end;
    }
    out += line.slice(pos);
    return { text: out, repaired: true, runs };
}

/**
 * Бинарный ли файл — по содержимому, а не по расширению.
 *
 * Зачем: список EXCLUDE_EXTENSIONS по определению неполон. В проектах лежат
 * файлы без расширения (движок пишет рядом с WAV `.cv3reftext`), и новые
 * форматы моделей появляются быстрее, чем их вносят в список. Список расширений
 * тогда превращается в ловушку: любой новый бинарник роняет build/test/doctor
 * с «нарушением кодировки», хотя нарушения нет — файл просто не текст.
 *
 * Признак бинарника — NUL-байт в первом блоке. Так же поступает git
 * (core.bigFileThreshold + is_binary): текст в UTF-8 не содержит нулей,
 * а WAV/MP4/ONNX/GGUF содержат их с первых байт.
 *
 * Эвристика, а не спецификация: гипотетический текстовый файл с NUL внутри
 * будет пропущен. Для проверки кодировки цена такого пропуска несопоставима
 * меньше цены ложного падения сборки на каждом медиафайле в temp/.
 */
function isBinary(buffer) {
    const probe = buffer.length > 8192 ? buffer.subarray(0, 8192) : buffer;
    for (let i = 0; i < probe.length; i++) {
        if (probe[i] === 0) return true;
    }
    return false;
}

/**
 * Рекурсивный обход с отсечением по `.gitignore`.
 *
 * Отсечение происходит ДО рекурсии: иначе обход всё равно прочитал бы десятки
 * тысяч файлов вендорного `.venv`, чтобы выбросить их по имени. `stats` виден
 * наружу — исключение обязано быть наблюдаемым, а не молчаливым (core §2.2).
 */
function walkDir(root, dir = root, fileList = [], ignore = null, stats = null) {
    if (!fs.existsSync(dir)) return fileList;
    const counters = stats || { files: 0, skippedDirs: 0, skippedFiles: 0 };
    const entries = fs.readdirSync(dir, { withFileTypes: true });
    for (const entry of entries) {
        const full = path.join(dir, entry.name);
        const rel = path.relative(root, full).split(path.sep).join('/');
        if (ignore && ignore(rel, entry.isDirectory())) {
            counters[entry.isDirectory() ? 'skippedDirs' : 'skippedFiles']++;
            continue;
        }
        if (entry.isDirectory()) {
            if (EXCLUDE_DIRS.includes(entry.name)) continue;
            walkDir(root, full, fileList, ignore, counters);
        } else if (entry.isFile()) {
            const ext = path.extname(entry.name).toLowerCase();
            if (EXCLUDE_EXTENSIONS.includes(ext)) continue;
            if (EXCLUDE_FILES.includes(entry.name.toLowerCase())) continue;
            counters.files++;
            fileList.push(full);
        }
    }
    return fileList;
}

function analyzeFile(text) {
    const lines = text.split('\n');
    const issues = [];
    for (let i = 0; i < lines.length; i++) {
        for (const run of findMojibakeRuns(lines[i])) {
            issues.push({ line: i + 1, raw: run.text, fixed: run.fixed, kind: 'mojibake' });
        }
        // Отдельная проверка: управляющие символы (C0/C1) в исходниках недопустимы.
        // Остатки битой перекодировки дают именно их.
        if (CTRL_CHARS.test(lines[i])) {
            const bad = Array.from(lines[i]).filter((c) => CTRL_CHARS.test(c));
            issues.push({
                line: i + 1,
                raw: bad.map((c) => 'U+' + c.codePointAt(0).toString(16).toUpperCase().padStart(4, '0')).join(','),
                fixed: null,
                kind: 'ctrl',
            });
        }
    }
    return issues;
}

function repairFileText(text) {
    return text.split('\n').map((line) => repairLine(line).text).join('\n');
}

/**
 * Сбор текстовых файлов проекта: корневой `.gitignore` + EXCLUDE-списки.
 * Единая точка для проверки (checkProjectEncodings) и автопочинки
 * (encoding-fix.cjs) — списки исключений не должны разъезжаться.
 */
function collectProjectFiles(root) {
    const ignore = loadGitignore(root);
    const isIgnored = makeIgnoreTest(ignore);
    const stats = { files: 0, skippedDirs: 0, skippedFiles: 0 };
    const files = walkDir(root, root, [], isIgnored, stats);
    return { ignore, isIgnored, stats, files };
}

function checkProjectEncodings(cfg) {
    const root = cfg.projectRoot;
    console.log(`[encoding-check] Scanning project files in ${root} for strict UTF-8 & Mojibake...`);

    const { ignore, isIgnored, stats, files } = collectProjectFiles(root);
    if (isIgnored) {
        console.log(`[encoding-check] .gitignore loaded (${ignore.rules.length} rule(s)) — artifacts under it are not scanned`);
    } else {
        console.log('[encoding-check] .gitignore absent or empty — scanning by EXCLUDE_DIRS/EXTENSIONS/FILES only');
    }

    console.log(
        `[encoding-check] Проверяется файлов: ${stats.files}` +
        (isIgnored ? `, пропущено по .gitignore: каталогов ${stats.skippedDirs}, файлов ${stats.skippedFiles}` : '')
    );

    let errorCount = 0;
    const report = [];

    for (const file of files) {
        const relPath = path.relative(root, file);
        let buffer;
        try {
            buffer = fs.readFileSync(file);
        } catch (e) {
            continue;
        }

        // Бинарники не проверяем: у них нет кодировки, о которой имеет смысл
        // говорить. Ловим по содержимому — расширений на все форматы не наберётся.
        if (isBinary(buffer)) continue;

        // 1. Строгая валидность UTF-8
        const decoder = new TextDecoder('utf-8', { fatal: true });
        let text;
        try {
            text = decoder.decode(buffer);
        } catch (e) {
            console.error(`[ERROR] Not valid UTF-8: ${relPath}`);
            report.push(`  ${relPath} :: файл не является валидным UTF-8`);
            errorCount++;
            continue;
        }

        // 2. BOM
        if (buffer.length >= 3 && buffer[0] === 0xef && buffer[1] === 0xbb && buffer[2] === 0xbf) {
            buffer = buffer.slice(3);
            text = decoder.decode(buffer);
            fs.writeFileSync(file, buffer);
            console.log(`[encoding-check] Auto-removed UTF-8 BOM from: ${relPath}`);
        }

        // 3. Mojibake (двойное кодирование UTF-8 -> CP1251)
        const ext = path.extname(file).toLowerCase();
        if (!SOURCE_EXTENSIONS.includes(ext)) continue;

        const issues = analyzeFile(text);
        if (issues.length > 0) {
            errorCount++;
            console.error(`[ERROR] Mojibake detected: ${relPath} (${issues.length} fragment(s))`);
            const fileReport = [`  ${relPath} :: найдено фрагментов: ${issues.length}`];
            for (const issue of issues.slice(0, 5)) {
                const preview = issue.raw.length > 60 ? issue.raw.slice(0, 60) + '...' : issue.raw;
                const fixedText = issue.kind === 'ctrl'
                    ? '<управляющие символы — удалите вручную>'
                    : (issue.fixed.length > 60 ? issue.fixed.slice(0, 60) + '...' : issue.fixed);
                console.error(`    line ${issue.line}: "${preview}" -> "${fixedText}"`);
                fileReport.push(`    line ${issue.line}: "${preview}"`);
                fileReport.push(`      ожидается: "${fixedText}"`);
            }
            if (issues.length > 5) {
                const rest = issues.length - 5;
                console.error(`    ... и ещё ${rest} фрагмент(ов)`);
                fileReport.push(`    ... и ещё ${rest} фрагмент(ов)`);
            }
            report.push(...fileReport);
        }
    }

    if (errorCount > 0) {
        const details = report.length ? '\n' + report.join('\n') : '';
        throw new Error(
            `[ENCODING-CHECK] Найдено ${errorCount} файл(ов) с нарушениями кодировки!` +
            `\nВсе исходники должны быть в UTF-8 без BOM и без moхибейк (кракозябр).` +
            `\nМохибейк = русский текст прошёл двойное кодирование UTF-8 -> CP1251.` +
            `\nТакие строки попадают в интерфейс пользователя как "\u0420\u201d\u0420\u0455\u0420\u0458\u0420\u00b5\u0420\u0405".` +
            `\nИсправь кодировку этих файлов (пересохрани в UTF-8) и повтори сборку.` +
            `\nАвтопочинка: node "${path.join(__dirname, 'encoding-fix.cjs')}" --project "${root}"` +
            `${details}`
        );
    }

    console.log('[encoding-check] All project files passed strict UTF-8 check successfully.');
}

module.exports = {
    checkProjectEncodings,
    collectProjectFiles,
    analyzeFile,
    repairFileText,
    repairLine,
    findMojibakeRuns,
    repairMojibakeRun,
    isBinary,
    loadGitignore,
    makeIgnoreTest,
    walkDir,
    CP1251_HIGH,
    SOURCE_EXTENSIONS,
};
