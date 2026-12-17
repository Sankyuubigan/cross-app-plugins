#!/usr/bin/env python3
"""code_audit — аудит мёртвого и дублирующегося кода в репозитории.

Кросс-проектный CLI: только чтение, только stdlib, никаких зависимостей.
Рассчитан на Rust-деревья (M1–M6); сканы M5/M6 (дубли блоков и строковых
литералов) применимы и к другим языкам — задаются через `--text-ext`.

Запуск (Windows, консоль cp1251 — обязательно `-I -X utf8`):
    python -I -X utf8 <путь>/code_audit.py --root . > audit.txt
    python -I -X utf8 <путь>/code_audit.py --root D:/Projects/some-repo --src src,lib

Секции вывода:
  M1 orphan-файлы      — .rs, не подключённые ни одним `mod`/`#[path="…"]`
  M2 глушители линта   — `#[allow(dead_code)]` и что именно под ними
  M3 мёртвый контракт  — pub-элементы без ссылок (D1/D2), файл-локальные (E1/E2),
                         только-для-тестов (C)
  M4 дубли тел функций — exact (текст) и shape (литералы стёрты)
  M5 дубли блоков      — окна ≥N нормализованных строк, совпавшие в РАЗНЫХ файлах
  M6 дубли литералов   — строковые литералы ≥N символов в ≥2 файлах
  M7 tauri-команды     — только с `--tauri`: `#[tauri::command]` без регистрации
                         в `generate_handler!`
  M8 cargo-зависимости — use-имя крейта из Cargo.toml не встречается ни в одном .rs
                         (текстовая замена `cargo-shear`/`cargo-machete`)
  M9 дубли версий      — по Cargo.lock: один крейт в 2+ версиях (аналог `cargo tree -d`)
  M10 npm-зависимости  — package.json dep/devDep без упоминаний в исходниках (knip)
  M11 TS-экспорты      — `export` без импортёров вне своего файла (knip)
  M12 гигиена репо     — advisory: `[lints]`, clippy-pedantic, rust-toolchain, deny.toml,
                         justfile/CI, removeUnusedCommands, knip/oxlint, Dart-манифест
                         (M8–M12 отключаются флагом `--no-extra`)

Метки в отчёте: **П** — доказано машинно, **К** — кандидат (нужна проверка
динамических ссылок: строковые имена, рефлексия, регистрация в списках).

Границы (честно): статический анализ по тексту. Имена, которые проект зовёт
строкой (invoke("…"), yaml-маршрутизация, config-ключи), видны только как
упоминание в текстовых файлах — такие находки попадают в D2/E2, а не в «мёртвый».
"""
from __future__ import annotations

import argparse
import collections
import hashlib
import json
import os
import re
import sys

DQ, SQ = '"', "'"

DEFAULT_SKIP = ('node_modules', 'target', 'dist', 'build', 'out', '.git', '.gradle',
                'venv', '.venv', '__pycache__', 'obj', 'bin', 'archive', 'temp', '.idea',
                'tasks', 'gen')
def is_test_path(p: str) -> bool:
    r"""Тест-файл. Правило НАМЕРЕННО узкое: `test.rs`/`*_test.rs` — это боевой код
    (например, `api/test.rs` — раннер pipeline-тестов, `pipeline_test.rs` — домен),
    тесты же — каталог `tests/`, файл `*tests.rs`, для TS — `*.test.ts`/`*.spec.ts`.
    Широкий шаблон (`test\.rs$`) ошибочно записывает боевые файлы в «только тесты»."""
    p = p.replace('\\', '/')
    return ('/tests/' in p or p.endswith('tests.rs') or '/tests.' in p
            or p.endswith('.test.ts') or p.endswith('.test.tsx') or '.spec.' in p)

TEXT_EXT = ('.ts', '.tsx', '.js', '.jsx', '.yaml', '.yml', '.json', '.md', '.html',
            '.css', '.txt', '.py', '.java', '.kt', '.cs', '.go', '.toml', '.cfg', '.ini')


def text_relevant(fp: str) -> bool:
    """Упоминание имени в логе прогона или в сгенерированном бандле — не ссылка на
    код. Логи, артефакты test/ (кроме .test.ts) и папки сборки в индекс не идут."""
    fp = fp.replace('\\', '/')
    if re.search(r'(^|/)test/', fp) and not fp.endswith('.test.ts'):
        return False
    if fp.endswith('.log'):
        return False
    for frag in ('/node_modules/', '/dist/', '/gen/', '/assets/index-', '/build/'):
        if frag in fp:
            return False
    return True

# ────────────────────────────── лексер ──────────────────────────────
def scan(src: str):
    """Стирает комментарии и содержимое литералов, СОХРАНЯЯ структуру строк
    (переводы строк не удаляются — иначе поедут номера строк в отчёте).

    -> (code, literals[(line, text)])"""
    n, out, i, line = len(src), list(src), 0, 1
    lits: list[tuple[int, str]] = []
    while i < n:
        c = src[i]
        two = src[i:i + 2]
        if two == '//':
            while i < n and src[i] != '\n':
                out[i] = ' '
                i += 1
            continue
        if two == '/*':
            depth = 0
            while i < n:
                if src[i:i + 2] == '/*':
                    depth += 1
                    out[i] = out[i + 1] = ' '
                    i += 2
                    continue
                if src[i:i + 2] == '*/':
                    depth -= 1
                    out[i] = out[i + 1] = ' '
                    i += 2
                    if depth == 0:
                        break
                    continue
                if src[i] == '\n':
                    line += 1
                out[i] = ' '
                i += 1
            continue
        m = re.match(r'r(#*)"', src[i:])           # raw string Rust
        if m:
            hashes, start, start_line = m.group(1), i, line
            i += m.end()
            close = '"' + hashes
            j = src.find(close, i)
            j = n if j < 0 else j + len(close)
            lits.append((start_line, src[i:j - len(close)]))
            for k in range(start, j):
                if src[k] == '\n':
                    line += 1
                else:
                    out[k] = ' '
            i = j
            continue
        if c == DQ:
            start_line, i, buf = line, i + 1, []
            while i < n:
                if src[i] == '\\':
                    if src[i + 1:i + 2] == '\n':   # продолжение строки — строку не рвём
                        line += 1
                        out[i] = ' '
                        i += 2
                        continue
                    buf.append(src[i + 1] if i + 1 < n else '')
                    out[i] = out[i + 1] = ' '
                    i += 2
                    continue
                if src[i] == DQ:
                    out[i] = ' '
                    i += 1
                    break
                if src[i] == '\n':                 # в Rust это десинк; структуру храним
                    line += 1
                    i += 1
                    continue
                buf.append(src[i])
                out[i] = ' '
                i += 1
            lits.append((start_line, ''.join(buf)))
            continue
        if c == SQ:
            mt = re.match(r"'([A-Za-z_][A-Za-z0-9_]*)", src[i:])
            if mt and src[i + mt.end():i + mt.end() + 1] != SQ:   # 'a — лайфтайм, 'a' — литерал
                i += 1
                continue
            i += 1
            while i < n:
                if src[i] == '\\':
                    out[i] = out[i + 1] = ' '
                    i += 2
                    continue
                if src[i] == SQ:
                    out[i] = ' '
                    i += 1
                    break
                if src[i] == '\n':
                    line += 1
                    i += 1
                    continue
                out[i] = ' '
                i += 1
            continue
        if c == '\n':
            line += 1
        i += 1
    return ''.join(out), lits


FN = re.compile(r'\b(?:pub(?:\s*\([^)]*\))?\s+)?(?:async\s+|unsafe\s+|const\s+|extern\s+"[A-Za-z-]*"\s+)*fn\s+([A-Za-z_][A-Za-z0-9_]*)')
DECL = re.compile(r'\b(pub(?:\s*\([^)]*\))?)\s+(?:async\s+|unsafe\s+|const\s+|extern\s+"[A-Za-z-]*"\s+)*'
                  r'(fn|struct|enum|trait|const|static|type)\s+([A-Za-z_][A-Za-z0-9_]*)')
TOKEN = re.compile(r'\b[A-Za-z_][A-Za-z0-9_]*\b')
ALLOW = re.compile(r'#\s*\[\s*allow\s*\(([^)]*)\)\s*\]')


def func_bodies(code: str):
    """-> [(имя, начало, конец)] по стёртому коду (brace-matching)."""
    out = []
    for m in FN.finditer(code):
        j = code.find('{', m.end())
        k = code.find(';', m.end())
        if j == -1 or (k != -1 and k < j):
            continue
        depth, p = 0, j
        while p < len(code):
            if code[p] == '{':
                depth += 1
            elif code[p] == '}':
                depth -= 1
                if depth == 0:
                    break
            p += 1
        out.append((m.group(1), m.start(), p + 1))
    return out


def norm_ws(t: str) -> str:
    return re.sub(r'\s+', ' ', t).strip()


# ─────────────── зависимости и гигиена: M8–M12 (внешний арсенал) ───────────────
def read_text(p: str) -> str:
    try:
        with open(p, encoding='utf-8', errors='replace') as f:
            return f.read()
    except OSError:
        return ''


def files_named(root: str, names: set[str], skip: set[str]) -> list[str]:
    out = []
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames[:] = [d for d in dirnames if d not in skip and not d.startswith('.')]
        for fn in filenames:
            if fn in names:
                out.append(os.path.join(dirpath, fn).replace(os.sep, '/'))
    return sorted(out)


def load_toml(p: str):
    try:
        import tomllib                      # stdlib 3.11+
        with open(p, 'rb') as f:
            return tomllib.load(f)
    except Exception:
        return None


DEP_SECTIONS = ('dependencies', 'dev-dependencies', 'build-dependencies')


def cargo_deps(manifest: dict):
    """-> [(секция, имя-ключа, спека)] включая target.*.dependencies."""
    out = []
    for sec in DEP_SECTIONS:
        for name, spec in (manifest.get(sec) or {}).items():
            out.append((sec, name, spec))
    for cfg, tbl in (manifest.get('target') or {}).items():
        if not isinstance(tbl, dict):
            continue
        for sec in DEP_SECTIONS:
            for name, spec in (tbl.get(sec) or {}).items():
                out.append(('target["%s"].%s' % (cfg, sec), name, spec))
    return out


BARREL_LINE = re.compile(r'^\s*(?://.*|/\*.*\*/|export\s+(?:\*|\{)[^;]*\bfrom\b[^;]*;?|'
                         r'import\b[^;]*;?|export\s+type\s+\{[^;]*\bfrom\b[^;]*;?)\s*$')


def is_barrel(text: str) -> bool:
    """Файл-баррель: только реэкспорты `export … from` (и импорты) — сам ничего
    не экспортирует по существу. Нужен, чтобы не считать `export *` использованием."""
    body = [l for l in text.split('\n') if l.strip()]
    if not body or not any(re.match(r'\s*export\s+(?:\*|\{)', l) for l in body):
        return False
    return all(BARREL_LINE.match(l) for l in body)


TS_DECL = re.compile(r'^[ \t]*export\s+(?:declare\s+)?(?:async\s+)?'
                     r'(?:const|let|var|function|class|interface|type|enum)\s+([A-Za-z_$][\w$]*)', re.M)
TS_LIST = re.compile(r'^[ \t]*export\s*(?:type\s*)?\{([^}]*)\}', re.M)
TS_REF = re.compile(r'^[ \t]*export\s+\*[^;]*\bfrom\b[^;]*[\'"]([^\'"]+)[\'"]', re.M)
# TS-идентификатор шире Rust-токена: имена с `$` (`$`, `$$`, `$el`) — обычное дело в
# DOM-коде. TOKEN их не берёт, поэтому поиск импортёров в M11 ведётся по TS_ID —
# иначе живой экспорт выглядел бы мёртвым (проверено на `plugin-cloud-routers`).
TS_ID = re.compile(r'[A-Za-z_$][\w$]*')


def ts_export_names(text: str) -> set[str]:
    names = set(TS_DECL.findall(text))
    for grp in TS_LIST.findall(text):
        for item in grp.split(','):
            item = re.sub(r'^type\s+', '', item.strip())
            if not item:
                continue
            nm = re.split(r'\s+as\s+', item)[-1].strip()
            if re.fullmatch(r'[A-Za-z_$][\w$]*', nm):
                names.add(nm)
    return names


def npm_names(spec: str) -> list[str]:
    """Кандидаты на упоминание пакета в коде: имя целиком и хвост после области."""
    if spec.startswith('@types/'):
        return [spec, spec[len('@types/'):]]
    if spec.startswith('@') and '/' in spec:
        return [spec, spec.split('/', 1)[1]]
    return [spec]


# ────────────────────────────── файлы ──────────────────────────────
def collect(root: str, src_dirs: list[str], exts: tuple[str, ...], skip: set[str]):
    files = []
    for sd in src_dirs:
        base = os.path.normpath(os.path.join(root, sd)) if sd not in ('', '.') else root
        for dirpath, dirnames, filenames in os.walk(base):
            dirnames[:] = [d for d in dirnames if d not in skip and not d.startswith('.')]
            for fn in filenames:
                if os.path.splitext(fn)[1].lower() in exts:
                    files.append(os.path.join(dirpath, fn).replace(os.sep, '/'))
    return sorted(set(files))


def rel(p: str, root: str) -> str:
    r = os.path.relpath(p, root).replace(os.sep, '/')
    return r


def main(argv=None):
    ap = argparse.ArgumentParser(description='Аудит мёртвого и дублирующегося кода (read-only).')
    ap.add_argument('--root', default='.', help='корень репозитория (по умолчанию .)')
    ap.add_argument('--src', default='.', help='каталоги с исходниками через запятую (по умолчанию весь корень)')
    ap.add_argument('--skip', default=','.join(DEFAULT_SKIP), help='каталоги-исключения через запятую')
    ap.add_argument('--min-body-lines', type=int, default=8, help='минимальный размер тела функции для M4')
    ap.add_argument('--window', type=int, default=10, help='размер окна строк для M5')
    ap.add_argument('--min-literal', type=int, default=40, help='минимальная длина литерала для M6')
    ap.add_argument('--text-ext', default='.rs', help='расширения для сканов (через запятую; для M1–M4 нужен .rs)')
    ap.add_argument('--tauri', action='store_true', help='добавить M7: проверка регистрации #[tauri::command]')
    ap.add_argument('--no-extra', action='store_true',
                    help='не запускать M8–M12 (Cargo/npm-зависимости, дубли версий, TS-экспорты, гигиена)')
    args = ap.parse_args(argv)

    root = os.path.abspath(args.root)
    skip = {s.strip() for s in args.skip.split(',') if s.strip()}
    src_dirs = [s.strip() for s in args.src.split(',') if s.strip()]
    exts = tuple(e.strip() if e.strip().startswith('.') else '.' + e.strip()
                 for e in args.text_ext.split(',') if e.strip())
    exts = tuple(e.lower() for e in exts)

    files = collect(root, src_dirs, exts, skip)
    rust = [f for f in files if f.endswith('.rs')]
    src, code, lits = {}, {}, {}
    for p in files:
        t = open(p, encoding='utf-8', errors='replace').read()
        src[p] = t
        c, l = scan(t)
        code[p], lits[p] = c, l
    print('=== code_audit ===')
    print('корень          :', root)
    print('каталоги скана  :', ','.join(src_dirs))
    print('файлы (%s): %d   из них .rs: %d' % (','.join(exts), len(files), len(rust)))
    print('строк в файлах  :', sum(len(t.splitlines()) for t in src.values()))

    # ── M1: orphan-файлы ──────────────────────────────────────────────
    print('\n=== M1. ORPHAN-ФАЙЛЫ (не подключены ни одним mod) ===')
    decl_names = collections.defaultdict(set)
    path_attrs = collections.defaultdict(set)
    for p in rust:
        if not p.endswith('.rs'):
            continue
        for m in re.finditer(r'\bmod\s+([A-Za-z_][A-Za-z0-9_]*)\s*;', code[p]):
            decl_names[os.path.dirname(p)].add(m.group(1))
        for m in re.finditer(r'#\s*\[\s*path\s*=\s*"([^"]+)"\s*\]', src[p]):
            path_attrs[os.path.dirname(p)].add(
                os.path.normpath(os.path.join(os.path.dirname(p), m.group(1))).replace(os.sep, '/'))
    orphans = []
    for p in rust:
        base = os.path.basename(p)
        if base == 'mod.rs' or base in ('main.rs', 'lib.rs', 'build.rs'):
            continue
        stem, parent = base[:-3], os.path.dirname(p)
        ok = stem in decl_names.get(parent, set())
        if not ok:
            for cand in (parent + '.rs', parent + '/mod.rs'):
                if cand in code and stem in decl_names.get(os.path.dirname(cand), set()):
                    ok = True
                    break
        if not ok and p in path_attrs.get(parent, set()):
            ok = True
        if not ok:
            orphans.append(p)
    print('orphan: %d' % len(orphans))
    for p in orphans:
        print('    П', rel(p, root))

    # ── M2: глушители линта ───────────────────────────────────────────
    print('\n=== M2. ГЛУШИТЕЛИ: #[allow(dead_code)] и что под ними ===')
    m2_rows = []
    for p in rust:
        lines = src[p].split('\n')
        for i, l in enumerate(code[p].split('\n')):
            m = ALLOW.search(l)
            if not m or 'dead_code' not in m.group(1):
                continue
            tail = '\n'.join(lines[i + 1:i + 4])
            mm = re.search(r'fn\s+([A-Za-z_][A-Za-z0-9_]*)', tail) or \
                re.search(r'(?:struct|enum|const|static|type)\s+([A-Za-z_][A-Za-z0-9_]*)', tail)
            m2_rows.append((rel(p, root), i + 1, mm.group(1) if mm else '?', lines[i].strip()))
    print('сайтов: %d' % len(m2_rows))
    for r, ln, nm, c in m2_rows:
        print('    К  %s:%d  ->  %s   [%s]' % (r, ln, nm, c))

    # ── M3: мёртвый контракт ──────────────────────────────────────────
    print('\n=== M3. PUB-КОНТРАКТ БЕЗ ССЫЛОК ===')
    decls = []
    for p in rust:
        for m in DECL.finditer(code[p]):
            ln = code[p][:m.start()].count('\n') + 1
            decls.append((m.group(3), p, ln, m.group(2), m.group(1)))
    occ_files = collections.defaultdict(set)
    for p in rust:
        for m in TOKEN.finditer(code[p]):
            occ_files[m.group(0)].add(p)
    # текстовые ссылки: имена, которые проект может звать строкой. Сканируется
    # ВЕСЬ корень (не только --src): конфиги, схемы, доки и `invoke("имя")` лежат вне
    # каталога исходников. Отсев логов/сборок — text_relevant().
    text_hits = collections.defaultdict(set)
    n_text = 0
    for p in collect(root, ['.'], TEXT_EXT, skip):
        if not text_relevant(p):
            continue
        n_text += 1
        for name in set(TOKEN.findall(open(p, encoding='utf-8', errors='replace').read())):
            text_hits[name].add(rel(p, root))
    D1, D2, E1, E2, C = [], [], [], [], []
    for name, p, ln, kind, vis in decls:
        outside = occ_files.get(name, set()) - {p}
        if outside and all(is_test_path(x) for x in outside):
            C.append((name, p, ln, kind, vis))
            continue
        if outside:
            continue
        hits = text_hits.get(name, set())
        own = len(re.findall(r'\b' + re.escape(name) + r'\b', code[p]))
        row = (name, rel(p, root), ln, kind, vis, hits, own)
        if own <= 1:
            (D2 if hits else D1).append(row)
        else:
            (E2 if hits else E1).append(row)
    print('объявлений pub*: %d | текстовых файлов проверено: %d' % (len(decls), n_text))
    print('-- D1. мёртвые: нет ссылок ни в коде, ни в источниках (%d)' % len(D1))
    for name, p, ln, kind, vis, _h, _o in D1:
        print('    П  %-44s %s:%d  %s %s' % (name, p, ln, vis, kind))
    print('-- D2. нет ссылок в коде, но имя есть в текстовых файлах (%d)' % len(D2))
    for name, p, ln, kind, vis, hits, _o in D2:
        print('    К  %-44s %s:%d  %s %s' % (name, p, ln, vis, kind))
        print('        текст (%d): %s' % (len(hits), ', '.join(sorted(hits)[:3])))
    print('-- E1. файл-локальные pub: имя живёт только внутри своего файла (%d)' % len(E1))
    for name, p, ln, kind, vis, _h, own in E1:
        print('    К  %-44s %s:%d  %s %s  (упоминаний в файле: %d)' % (name, p, ln, vis, kind, own))
    print('-- E2. файл-локальные pub + имя есть в текстах (%d)' % len(E2))
    for name, p, ln, kind, vis, hits, own in E2:
        print('    К  %-44s %s:%d  %s %s  (%d в файле; текст: %s)'
              % (name, p, ln, vis, kind, own, ', '.join(sorted(hits)[:2])))
    print('-- C. только тесты (%d)' % len(C))
    for name, p, ln, kind, vis in C:
        print('    К  %-44s %s:%d  %s %s' % (name, p, ln, vis, kind))

    # ── M4: дубли тел функций ─────────────────────────────────────────
    print('\n=== M4. ДУБЛИ ТЕЛ ФУНКЦИЙ ===')
    bodies = []
    for p in rust:
        for name, a, b in func_bodies(code[p]):
            line_cnt = code[p][a:b].count('\n')
            if line_cnt < args.min_body_lines:
                continue
            bodies.append((name, rel(p, root), code[p][:a].count('\n') + 1, line_cnt,
                           hashlib.sha256(norm_ws(src[p][a:b]).encode('utf-8')).hexdigest(),
                           hashlib.sha256(norm_ws(code[p][a:b]).encode('utf-8')).hexdigest(),
                           is_test_path(p)))
    for label, idx in (('shape (литералы/комментарии стёрты)', 5), ('exact (текст как есть)', 4)):
        groups = collections.defaultdict(list)
        for row in bodies:
            groups[row[idx]].append(row)
        dups = {k: v for k, v in groups.items() if len(v) > 1}
        prod = {k: v for k, v in dups.items() if not all(r[6] for r in v)}
        print('-- %s: кластеров %d (с боевым кодом %d), тел %d'
              % (label, len(dups), len(prod), sum(len(v) for v in dups.values())))
        for _k, v in sorted(prod.items(), key=lambda kv: -len(kv[1]))[:20]:
            v = sorted(v, key=lambda r: -r[3])
            print('    П  [%d копий, %d строк] %s' % (len(v), v[0][3], v[0][0]))
            for r in v[:6]:
                print('         %s:%d (%d стр.)' % (r[1], r[2], r[3]))

    # ── M5: дубли блоков ──────────────────────────────────────────────
    print('\n=== M5. ДУБЛИ БЛОКОВ >=%d СТРОК (между РАЗНЫМИ файлами) ===' % args.window)
    W = args.window
    win = collections.defaultdict(list)
    for p in files:
        lines = []
        for i, l in enumerate(code[p].split('\n'), start=1):
            s = norm_ws(l)
            if re.sub(r'[^A-Za-z0-9_]', '', s) == '':
                continue
            lines.append((i, s))
        for i in range(len(lines) - W + 1):
            win['\n'.join(x[1] for x in lines[i:i + W])].append((p, lines[i][0]))
    pairs = collections.defaultdict(list)
    for _h, v in win.items():
        by_file = collections.defaultdict(list)
        for p, a in v:
            by_file[p].append(a)
        fs = sorted(by_file)
        if len(fs) < 2:
            continue
        for i in range(len(fs)):
            for j in range(i + 1, len(fs)):
                for a1 in by_file[fs[i]]:
                    for a2 in by_file[fs[j]]:
                        pairs[(fs[i], fs[j])].append((a1, a2))
    ranges = []
    for (f1, f2), lst in pairs.items():
        by_delta = collections.defaultdict(list)
        for a1, a2 in lst:
            by_delta[a2 - a1].append(a1)
        for delta, starts in by_delta.items():
            starts = sorted(set(starts))
            cur = [starts[0]]
            for s in starts[1:]:
                if s - cur[-1] <= W:
                    cur.append(s)
                else:
                    ranges.append((f1, cur[0], cur[-1] + W - 1, f2, cur[0] + delta, cur[-1] + delta + W - 1, len(cur)))
                    cur = [s]
            ranges.append((f1, cur[0], cur[-1] + W - 1, f2, cur[0] + delta, cur[-1] + delta + W - 1, len(cur)))
    ranges.sort(key=lambda r: -(r[6]))
    print('диапазонов-дублей (пар файлов): %d' % len(ranges))
    for f1, a1, b1, f2, a2, b2, _n in ranges[:25]:
        tag = '  [тест↔тест]' if (is_test_path(f1) and is_test_path(f2)) else \
              ('  [тест↔код]' if (is_test_path(f1) or is_test_path(f2)) else '')
        print('    П  ~%d строк: %s:%d-%d  <->  %s:%d-%d%s'
              % (b1 - a1 + 1, rel(f1, root), a1, b1, rel(f2, root), a2, b2, tag))

    # ── M6: дубли литералов ───────────────────────────────────────────
    print('\n=== M6. ДУБЛИ СТРОКОВЫХ ЛИТЕРАЛОВ >=%d СИМВОЛОВ ===' % args.min_literal)
    lit_map = collections.defaultdict(list)
    for p in files:
        for ln, t in lits[p]:
            t2 = t.strip()
            if len(t2) >= args.min_literal:
                lit_map[t2].append((rel(p, root), ln))
    multi = {t: v for t, v in lit_map.items() if len(set(x[0] for x in v)) > 1}
    print('литералов в >=2 файлах: %d' % len(multi))
    for t, v in sorted(multi.items(), key=lambda kv: -len(kv[1]))[:20]:
        print('    П  [%d файлов] %s' % (len(v), t[:100].replace('\n', ' ')))
        for f, ln in v[:4]:
            print('         %s:%d' % (f, ln))
        if len(v) > 4:
            print('         … ещё', len(v) - 4)

    # ── M7: регистрация tauri-команд (опционально) ────────────────────
    if args.tauri:
        print('\n=== M7. TAURI-КОМАНДЫ БЕЗ РЕГИСТРАЦИИ ===')
        cmds = []
        for p in rust:
            raw = src[p]
            for m in re.finditer(r'#\s*\[\s*(?:tauri::)?command[^\]]*\]\s*(?:pub\s+)?(?:async\s+)?fn\s+([A-Za-z_][A-Za-z0-9_]*)', raw):
                cmds.append((m.group(1), rel(p, root)))
        all_src = ''.join(code[p] for p in rust)
        handlers = set()
        for m in re.finditer(r'generate_handler!\s*\[(.*?)\]', all_src, re.S):
            handlers |= set(TOKEN.findall(m.group(1)))
        miss = [(n, p) for n, p in cmds if n not in handlers]
        print('команд: %d | имён в generate_handler!: %d | без регистрации: %d'
              % (len(cmds), len(handlers), len(miss)))
        for n, p in sorted(miss):
            print('    П  %-40s %s' % (n, p))

    # ── M8–M12: зависимости, дубли версий, TS-экспорты, гигиена репозитория ─
    # Текстовые замены внешнего арсенала (cargo-shear/cargo-machete, `cargo tree -d`,
    # knip, конфиги линтеров). Ни компилятор, ни внешние тулы не запускаются — только
    # чтение файлов, поэтому находки M8/M10/M11 — кандидаты (К), а не вердикт линта.
    if args.no_extra:
        print('\nготово (M8–M12 пропущены: --no-extra).')
        return 0

    all_rs = collect(root, ['.'], ('.rs',), skip)
    for p in all_rs:
        if p not in code:
            t = read_text(p)
            src[p] = t
            cc, ll = scan(t)
            code[p], lits[p] = cc, ll
    rs_tok = collections.defaultdict(set)
    for p in all_rs:
        for m in TOKEN.finditer(code[p]):
            rs_tok[m.group(0)].add(p)

    # M8. Cargo-зависимости: use-имя крейта обязано встречаться хоть в одном .rs
    print('\n=== M8. CARGO-ЗАВИСИМОСТИ (замена cargo-shear/cargo-machete, текстовая) ===')
    manifests = [m for m in collect(root, ['.'], ('.toml',), skip)
                 if os.path.basename(m) == 'Cargo.toml']
    print('манифестов: %d | .rs в индексе: %d' % (len(manifests), len(all_rs)))
    unused, only_tests, feat_only, n_deps = [], [], [], 0
    for mf in manifests:
        data = load_toml(mf)
        if data is None:
            print('    !  %s — TOML не разобран (tomllib доступен с Python 3.11)' % rel(mf, root))
            continue
        mf_txt = read_text(mf)
        for sec, key, spec in cargo_deps(data):
            n_deps += 1
            real = spec.get('package') if isinstance(spec, dict) else None
            use = (real or key).replace('-', '_')
            where = rs_tok.get(use, set())
            if not where:
                if re.search(r'dep:%s\b' % re.escape(key), mf_txt):
                    feat_only.append((rel(mf, root), key))
                else:
                    unused.append((rel(mf, root), sec, key, real))
            elif sec == 'dependencies' and all(is_test_path(x) for x in where):
                only_tests.append((rel(mf, root), key, sorted(rel(x, root) for x in where)[:2]))
    print('зависимостей (вкл. target-таблицы): %d' % n_deps)
    print('-- К. use-имя не встречается ни в одном .rs: %d' % len(unused))
    for mf, sec, key, real in unused[:40]:
        print('    К  %-38s %-24s %s%s' % (key, sec, mf, '  (package = "%s")' % real if real else ''))
    print('-- К. объявлено в [dependencies], а упомянуто только в тест-файлах: %d' % len(only_tests))
    for mf, key, w in only_tests[:20]:
        print('    К  %-32s %s   (%s)' % (key, mf, ', '.join(w)))
    print('-- К. только через features (`dep:`), консюмер текстом не виден: %d' % len(feat_only))
    for mf, key in feat_only[:20]:
        print('    К  %-32s %s' % (key, mf))
    print('  границы: переименованные считаются по реальному имени; не видно deps, нужных')
    print('           только для feature-unification чужих крейтов; cargo/сборка не запускались.')

    # M9. Дубли версий крейтов из Cargo.lock
    print('\n=== M9. ДУБЛИ ВЕРСИЙ КРЕЙТОВ (Cargo.lock; аналог `cargo tree -d`) ===')
    locks = files_named(root, {'Cargo.lock'}, skip)
    if not locks:
        print('    Cargo.lock не найден — проверка невозможна')
    for lk in locks:
        pairs = re.findall(r'\[\[package\]\]\s*\nname = "([^"]+)"\s*\nversion = "([^"]+)"',
                           read_text(lk))
        by_name = collections.defaultdict(set)
        for n, v in pairs:
            by_name[n].add(v)
        dups = {n: sorted(v) for n, v in by_name.items() if len(v) > 1}
        print('    %s: пакетов %d | имён с >1 версией: %d' % (rel(lk, root), len(pairs), len(dups)))
        for n, vs in sorted(dups.items(), key=lambda kv: (-len(kv[1]), kv[0]))[:15]:
            print('      К  %-34s %d версии: %s' % (n, len(vs), ', '.join(vs)))
        if len(dups) > 15:
            print('      … ещё имён: %d' % (len(dups) - 15))

    # M10/M11. Фронтенд: npm-зависимости и TS-экспорты
    web_exts = ('.ts', '.tsx', '.js', '.jsx', '.mjs', '.cjs', '.html', '.css', '.vue', '.svelte')
    web = collect(root, ['.'], web_exts, skip)
    web_txt = {p: read_text(p) for p in web}
    pkgs = files_named(root, {'package.json'}, skip)

    print('\n=== M10. NPM-ЗАВИСИМОСТИ (аналог knip по зависимостям) ===')
    if not pkgs:
        print('    package.json не найден')
    for pk in pkgs:
        try:
            data = json.loads(read_text(pk))
        except ValueError:
            continue
        if not isinstance(data, dict):
            continue
        deps = list((data.get('dependencies') or {}))
        dev = list((data.get('devDependencies') or {}))
        if not deps and not dev:
            continue
        base = os.path.dirname(pk)
        local = [p for p in web if p.startswith(base + '/')]
        hay = '\n'.join(web_txt[p] for p in local) + '\n' + ' '.join(
            str(v) for v in (data.get('scripts') or {}).values())
        miss = [(s, 'deps' if s in deps else 'devDeps') for s in deps + dev
                if not any(c in hay for c in npm_names(s))]
        print('    %s: deps %d + devDeps %d | исходников %d | без упоминаний: %d'
              % (rel(pk, root), len(deps), len(dev), len(local), len(miss)))
        for s, sec in miss:
            print('      К  %-38s (%s)' % (s, sec))
    print('  границы: пакет, нужный только CLI-вызову из конфига вне исходников, станет')
    print('           кандидатом (ложный) — сверить руками; lock-файл в поиск не берётся.')

    print('\n=== M11. TS/JS-ЭКСПОРТЫ БЕЗ ИМПОРТЁРОВ (аналог knip по экспортам) ===')
    ts_files = [p for p in web if p.endswith(('.ts', '.tsx', '.js', '.jsx', '.mjs', '.cjs',
                                              '.vue', '.svelte'))]
    tok = collections.defaultdict(set)
    for p in ts_files:
        for m in TS_ID.finditer(web_txt[p]):
            tok[m.group(0)].add(p)
    barrels = {p for p in ts_files if is_barrel(web_txt[p])}
    star_reach = set()
    for p in ts_files:
        for m in TS_REF.finditer(web_txt[p]):
            t = os.path.normpath(os.path.join(os.path.dirname(p), m.group(1))).replace(os.sep, '/')
            for cand in (t, t + '.ts', t + '.tsx', t + '/index.ts', t + '/index.tsx'):
                if cand in web_txt:
                    star_reach.add(cand)
    n_exports, dead, weak = 0, [], []
    for p in ts_files:
        names = sorted(ts_export_names(web_txt[p]))
        n_exports += len(names)
        for nm in names:
            where = tok.get(nm, set()) - {p}
            strong = where - barrels
            if not where:
                dead.append((nm, rel(p, root), 'импортёров нет'))
            elif not strong:
                weak.append((nm, rel(p, root),
                             'только `export *`' if p in star_reach else 'только баррель'))
    print('файлов: %d | баррелей: %d | экспортов: %d | без импортёров: %d | слабых: %d'
          % (len(ts_files), len(barrels), n_exports, len(dead), len(weak)))
    for nm, f, why in dead[:40]:
        print('    К  %-30s %s  [%s]' % (nm, f, why))
    if len(dead) > 40:
        print('    … ещё: %d' % (len(dead) - 40))
    for nm, f, why in weak[:15]:
        print('    К  %-30s %s  [%s]' % (nm, f, why))
    if len(weak) > 15:
        print('    … ещё слабых: %d' % (len(weak) - 15))
    print('  границы: имя, зовущееся строкой/DOM-атрибутом, текстом не видно; экспорт,')
    print('           живой только через баррель/`export *`, помечен слабым, а не мёртвым.')

    # M12. Гигиена репозитория: что из арсенала подключено (по факту файлов)
    print('\n=== M12. ГИГИЕНА РЕПОЗИТОРИЯ (advisory-чеклист по арсеналу спеца) ===')
    toml_txt = '\n'.join(read_text(m) for m in collect(root, ['.'], ('.toml',), skip))
    pkg_txt = '\n'.join(read_text(p) for p in pkgs)
    try:
        root_entries = set(os.listdir(root))
    except OSError:
        root_entries = set()

    def has(fname, extra=()):
        return bool(files_named(root, {fname, *extra}, skip))

    tauri_conf = [p for p in collect(root, ['.'], ('.json',), skip)
                  if os.path.basename(p) == 'tauri.conf.json']
    checks = [
        ('[lints] / unreachable_pub',
         bool(re.search(r'\[(?:workspace\.)?lints[.\]]|unreachable_pub', toml_txt)),
         'видимость сужается линтом, а не только аудитом'),
        ('clippy pedantic', 'pedantic' in toml_txt, '[workspace.lints.clippy] pedantic'),
        ('rust-toolchain.toml', has('rust-toolchain.toml', ('rust-toolchain',)), 'фиксация тулчейна'),
        ('deny.toml (cargo-deny)', has('deny.toml'), 'лицензии/версии/advisories'),
        ('justfile / CI-гейт', has('justfile', ('Justfile', 'Makefile'))
         or bool(root_entries & {'.github', '.gitlab-ci.yml'}), 'автопрогон гейтов'),
        ('tauri removeUnusedCommands',
         any('removeUnusedCommands' in read_text(p) for p in tauri_conf),
         'вырезает неиспользуемые команды плагинов из бандла'),
        ('knip / oxlint / biome',
         has('knip.json', ('knip.jsonc', 'biome.json', 'oxlint.json'))
         or bool(re.search(r'"(?:knip|oxlint|eslint|biome)"', pkg_txt)),
         'мёртвые файлы/экспорты/npm-пакеты фронта'),
        ('Cargo.lock в репо', has('Cargo.lock'), 'база для M9'),
        ('pubspec.yaml (Dart)', has('pubspec.yaml'), 'раздел спеца про Flutter применим'),
    ]
    have = sum(1 for _l, ok, _w in checks if ok)
    for label, ok, what in checks:
        print('    %-30s %s   %s' % (label, 'ЕСТЬ' if ok else 'НЕТ ', what))
    print('итог: практик арсенала подключено %d из %d' % (have, len(checks)))
    print('  границы: проверяется НАЛИЧИЕ файла/секции, а не то, что гейт запускается и зелёный.')

    print('\nготово.')
    return 0


if __name__ == '__main__':
    sys.exit(main())
