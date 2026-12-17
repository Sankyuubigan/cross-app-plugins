#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""Гейт аудита кода: прогоняет тулы и сверяет итог с baseline.json.

ЗАЧЕМ. Отчёт сам по себе ничего не запрещает: число дублей выросло с 20 до 30 —
и это никто не заметил. Гейт превращает измерения в проверяемое условие:
стало ХУЖЕ, чем записано в baseline → выход с кодом 1; стало лучше или так же →
выход 0. Тогда «технический долг не растёт» — факт из прогона, а не обещание.

ЧТО ЗАПУСКАЕТСЯ (каждый пункт можно отключить через --only):
  1. code_audit.py   — свой анализатор: мёртвый код, глушители #[allow(dead_code)],
                       дубли, версии пакетов, неиспользуемые экспорты/зависимости.
  2. cargo deny      — политика зависимостей Rust (уязвимости, лицензии, источники,
                       wildcard). Конфиг — deny.toml рядом с этим файлом.
  3. knip            — неиспользуемые файлы/экспорты/зависимости TypeScript.
                       Конфиг — knip.json рядом с этим файлом.
  4. jscpd           — дублированные блоки кода во фронтенде. Конфиг — jscpd.json.

ПОЧЕМУ КОНФИГИ ЛЕЖАТ ЗДЕСЬ, А НЕ В ПРОЕКТАХ. Политика (какие лицензии разрешены,
что считать дублем) должна быть одна на все репозитории. Иначе каждый проект
заводит свою редакцию и сравнение между проектами теряет смысл.

ИСПОЛЬЗОВАНИЕ:
    python -I -X utf8 code_audit_gate.py --root D:/Projects/king_orch_3
    python -I -X utf8 code_audit_gate.py --root D:/Projects/king_orch_3 --update
    python -I -X utf8 code_audit_gate.py --root D:/Projects/king_orch_3 --only code_audit,knip

    --update   записать текущие числа как новую норму (осознанное решение, не
               «чтобы гейт позеленел»: сначала объясни, почему рост допустим)
    --only     список через запятую: code_audit, deny, knip, jscpd
    --logs     куда писать полные логи тулов (по умолчанию <root>/temp/code-audit-gate)

КОДЫ ВЫХОДА: 0 — регрессий нет; 1 — есть регрессия или новый показатель без
нормы; 2 — сам гейт не смог работать (нет python-скрипта, битый baseline).

ЧЕСТНЫЕ ОГРАНИЧЕНИЯ (проверено 17.12.2026):
  - Если тул не установлен, гейт печатает SKIP с причиной и НЕ считает это
    успехом: непроверенный пункт не должен выглядеть проверенным.
  - cargo deny без сети не обновляет базу уязвимостей → advisories SKIP.
    Остальные секции при этом тоже не проверяются (cargo-deny падает целиком).
  - knip не разрешает file:-ссылки на @my-tauri-plugins/* и ложно считает их
    неиспользуемыми. Класс подавлен через ignoreDependencies в knip.json —
    это признанная слепая зона, а не «ноль находок».
  - Числа code_audit зависят от порогов самого анализатора; гейт ловит
    РОСТ показателя, а не абсолютную красоту кода.
"""

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
from collections import Counter
from pathlib import Path

HERE = Path(__file__).resolve().parent
CONFIG_DENY = HERE / "deny.toml"
CONFIG_KNIP = HERE / "knip.json"
CONFIG_JSCPD = HERE / "jscpd.json"
AUDITOR = HERE / "code_audit.py"
BASELINE = HERE / "baseline.json"

ANSI = re.compile(r"\x1b\[[0-9;]*m")

# Метрики code_audit.py: человекочитаемая подпись -> регулярное выражение по
# отчёту. Регулярки сняты с реального вывода (temp/audit_gate_probe.txt),
# а не придуманы: подписи в отчёте меняются вместе с анализатором.
AUDIT_METRICS = [
    ("M1.файлы-сироты", r"^orphan:\s*(\d+)"),
    ("M2.глушители-dead_code", r"^сайтов:\s*(\d+)"),
    ("M3.pub-мёртвые", r"D1\. мёртвые:.*\((\d+)\)"),
    ("M3.pub-только-в-текстах", r"D2\. нет ссылок в коде.*\((\d+)\)"),
    ("M3.только-тесты", r"-- C\. только тесты \((\d+)\)"),
    ("M4.дубли-тел", r"-- shape \(литералы/комментарии стёрты\): кластеров (\d+)"),
    ("M5.дубли-диапазонов", r"диапазонов-дублей \(пар файлов\): (\d+)"),
    ("M6.дубли-литералов", r"литералов в >=2 файлах: (\d+)"),
    ("M9.версий-пакета-дубли", r"имён с >1 версией: (\d+)"),
    ("M10.npm-зависимости-без-упоминаний", r"без упоминаний: (\d+)"),
    ("M11.экспорты-без-импортёров", r"без импортёров: (\d+)"),
]

DENY_KINDS = [
    "vulnerability",
    "unmaintained",
    "unsound",
    "yanked",
    "rejected",
    "wildcard",
    "duplicate",
    "unlicensed",
]


def run(cmd, cwd, log_path, timeout):
    """Запуск процесса без оболочки. Возвращает (код, объединённый вывод)."""
    try:
        proc = subprocess.run(
            cmd,
            cwd=str(cwd),
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            timeout=timeout,
        )
        text = proc.stdout.decode("utf-8", errors="replace")
        code = proc.returncode
    except FileNotFoundError:
        text = "не найден: %s" % cmd[0]
        code = -1
    except subprocess.TimeoutExpired:
        text = "таймаут %s с" % timeout
        code = -2
    text = ANSI.sub("", text)
    log_path.parent.mkdir(parents=True, exist_ok=True)
    log_path.write_text(text, encoding="utf-8", errors="replace")
    return code, text


def tool_path(name):
    """Полный путь к тулу или None. На Windows это важно: npx.cmd иначе не пускается."""
    return shutil.which(name)


def detect_rust_src(root):
    for rel in ("src-tauri/src", "src"):
        if (root / rel).is_dir():
            return rel
    return None


def detect_cargo_dir(root):
    for rel in ("src-tauri", "."):
        if (root / rel / "Cargo.toml").is_file():
            return (root / rel) if rel != "." else root
    return None


def detect_ts_src(root):
    for rel in ("src", "scripts", "."):
        if (root / rel).is_dir():
            return rel
    return None


def parse_audit(text, metrics, notes):
    for label, pattern in AUDIT_METRICS:
        found = re.search(pattern, text, re.M)
        if found:
            metrics[label] = int(found.group(1))
        else:
            notes.append("code_audit: не найдена строка «%s» — показатель не проверен" % label)


def check_code_audit(root, logs, timeout, metrics, notes):
    if not AUDITOR.is_file():
        notes.append("SKIP code_audit: нет файла %s" % AUDITOR)
        return
    rust_src = detect_rust_src(root)
    if rust_src is None:
        notes.append("SKIP code_audit: не найдена папка исходников Rust (src-tauri/src или src)")
        return
    cmd = [sys.executable, "-I", "-X", "utf8", str(AUDITOR), "--root", ".", "--src", rust_src]
    code, text = run(cmd, root, logs / "code_audit.log", timeout)
    if code not in (0, 1):
        notes.append("SKIP code_audit: анализатор завершился с кодом %s (лог code_audit.log)" % code)
        return
    parse_audit(text, metrics, notes)


def check_deny(root, logs, timeout, metrics, notes):
    cargo_dir = detect_cargo_dir(root)
    if cargo_dir is None:
        notes.append("SKIP deny: нет Cargo.toml — это не Rust-репозиторий")
        return
    if tool_path("cargo") is None:
        notes.append("SKIP deny: cargo не установлен")
        return
    if not CONFIG_DENY.is_file():
        notes.append("SKIP deny: нет конфига %s" % CONFIG_DENY)
        return
    code, text = run(
        ["cargo", "deny", "--config", str(CONFIG_DENY), "check"],
        cargo_dir,
        logs / "deny.log",
        timeout,
    )
    if "failed to fetch advisory database" in text or "failed to load advisory database" in text:
        notes.append("SKIP deny: база уязвимостей не загрузилась (нет сети) — прогон не состоялся")
        return
    if "no such command" in text or "is not installed" in text:
        notes.append("SKIP deny: cargo-deny не установлен (cargo install cargo-deny)")
        return
    if code in (-1, -2):
        notes.append("SKIP deny: %s" % text.strip()[:200])
        return
    counters = Counter(re.findall(r"^(error|warning)\[([a-z-]+)\]", text, re.M))
    for kind in DENY_KINDS:
        metrics["deny.%s" % kind] = counters[("error", kind)]
        warnings = counters[("warning", kind)]
        if warnings:
            metrics["deny.предупр.%s" % kind] = warnings
    # Раздел лицензий при пустом allow-списке валит всё подряд; считаем только
    # осознанные отказы (error[rejected]), а не общее «licenses FAILED».
    metrics["deny.предупр.всего"] = sum(
        count for (level, _), count in counters.items() if level == "warning"
    )


def parse_knip(text, notes):
    """Секции knip выглядят как «Unused dependencies (1)» — берём заголовки."""
    found = {}
    for line in text.splitlines():
        matched = re.match(r"^([A-Z][A-Za-z /-]{3,60}?) \((\d+)\)$", line.strip())
        if matched:
            found[matched.group(1).strip()] = int(matched.group(2))
    if not found and "No issues found" not in text:
        notes.append("knip: ни одной секции не найдено — формат вывода изменился, показатель не проверен")
    return found


def check_knip(root, logs, timeout, metrics, notes):
    if not (root / "package.json").is_file():
        notes.append("SKIP knip: нет package.json")
        return
    npx = tool_path("npx")
    if npx is None:
        notes.append("SKIP knip: npx не установлен")
        return
    if not CONFIG_KNIP.is_file():
        notes.append("SKIP knip: нет конфига %s" % CONFIG_KNIP)
        return
    code, text = run(
        [npx, "--no-install", "knip", "--config", str(CONFIG_KNIP)],
        root,
        logs / "knip.log",
        timeout,
    )
    if "command not found" in text or "could not determine executable" in text:
        notes.append("SKIP knip: пакет knip не установлен в этом репозитории")
        return
    if code in (-1, -2):
        notes.append("SKIP knip: %s" % text.strip()[:200])
        return
    sections = parse_knip(text, notes)
    # «Configuration hints» — советы по самому конфигу, а не находки в коде:
    # в счёт долга не идут, но остаются отдельным показателем.
    metrics["knip.всего-находок"] = sum(
        count for name, count in sections.items() if "hints" not in name.lower()
    )
    for name, count in sorted(sections.items()):
        metrics["knip.%s" % name] = count


def check_jscpd(root, logs, timeout, metrics, notes):
    ts_src = detect_ts_src(root)
    if ts_src is None:
        notes.append("SKIP jscpd: нет папки с TypeScript")
        return
    npx = tool_path("npx")
    if npx is None:
        notes.append("SKIP jscpd: npx не установлен")
        return
    if not CONFIG_JSCPD.is_file():
        notes.append("SKIP jscpd: нет конфига %s" % CONFIG_JSCPD)
        return
    code, text = run(
        [npx, "--no-install", "jscpd", "--config", str(CONFIG_JSCPD), ts_src],
        root,
        logs / "jscpd.log",
        timeout,
    )
    if "command not found" in text or "could not determine executable" in text:
        notes.append("SKIP jscpd: пакет jscpd не установлен в этом репозитории")
        return
    if code in (-1, -2):
        notes.append("SKIP jscpd: %s" % text.strip()[:200])
        return
    matched = re.search(r"Found (\d+) clones", text)
    if not matched:
        notes.append("jscpd: не найдена строка «Found N clones» — показатель не проверен")
        return
    metrics["jscpd.клоны"] = int(matched.group(1))


def load_baseline():
    if not BASELINE.is_file():
        return {}
    try:
        return json.loads(BASELINE.read_text(encoding="utf-8"))
    except json.JSONDecodeError as exc:
        print("ОШИБКА: baseline.json повреждён: %s" % exc)
        sys.exit(2)


def save_baseline(data):
    BASELINE.write_text(
        json.dumps(data, ensure_ascii=False, indent=2, sort_keys=True) + "\n",
        encoding="utf-8",
    )


def key_owner(key):
    """Какой проверке принадлежит показатель: при --only сравниваем только её."""
    for prefix, owner in (("deny.", "deny"), ("knip.", "knip"), ("jscpd.", "jscpd"), ("M", "code_audit")):
        if key.startswith(prefix):
            return owner
    return "?"


def compare(repo_name, current, baseline_repo, selected):
    """Сверка. Возвращает (список строк отчёта, число регрессий).

    selected — какие проверки реально запускались: показатели остальных в этом
    прогоне не измерялись и регрессией считаться не могут.
    """
    lines = []
    regressions = 0
    keys = sorted(
        key
        for key in set(current) | set(baseline_repo)
        if key_owner(key) in selected
    )
    for key in keys:
        now = current.get(key)
        before = baseline_repo.get(key)
        if before is None:
            lines.append("  НОВЫЙ  %-38s %s (нормы нет — зафиксируй через --update)" % (key, now))
            regressions += 1
            continue
        if now is None:
            lines.append("  МОЛЧИТ %-38s было %s, сейчас не измерилось" % (key, before))
            regressions += 1
            continue
        if now > before:
            lines.append("  ХУЖЕ   %-38s %s -> %s" % (key, before, now))
            regressions += 1
        elif now < before:
            lines.append("  ЛУЧШЕ  %-38s %s -> %s" % (key, before, now))
        else:
            lines.append("  норма  %-38s %s" % (key, now))
    return lines, regressions


def main():
    parser = argparse.ArgumentParser(description="Гейт аудита кода")
    parser.add_argument("--root", required=True, help="корень проверяемого репозитория")
    parser.add_argument("--name", help="имя репозитория в baseline (по умолчанию имя папки)")
    parser.add_argument("--update", action="store_true", help="записать текущие числа как норму")
    parser.add_argument(
        "--only",
        default="code_audit,deny,knip,jscpd",
        help="какие проверки запускать (через запятую)",
    )
    parser.add_argument("--logs", help="папка для полных логов (по умолчанию <root>/temp/code-audit-gate)")
    parser.add_argument("--timeout", type=int, default=1800, help="таймаут одного тула, секунды")
    args = parser.parse_args()

    root = Path(args.root).resolve()
    if not root.is_dir():
        print("ОШИБКА: нет папки %s" % root)
        return 2
    repo_name = args.name or root.name
    logs = Path(args.logs) if args.logs else root / "temp" / "code-audit-gate"
    checks = [item.strip() for item in args.only.split(",") if item.strip()]

    metrics = {}
    notes = []
    runners = {
        "code_audit": check_code_audit,
        "deny": check_deny,
        "knip": check_knip,
        "jscpd": check_jscpd,
    }
    for name in checks:
        runner = runners.get(name)
        if runner is None:
            notes.append("SKIP: неизвестная проверка «%s»" % name)
            continue
        print("== %s ==" % name, flush=True)
        runner(root, logs, args.timeout, metrics, notes)

    baseline = load_baseline()
    if args.update:
        baseline[repo_name] = dict(sorted(metrics.items()))
        save_baseline(baseline)
        print("\nЗаписана норма для «%s» (%d показателей) в %s" % (repo_name, len(metrics), BASELINE))
        for note in notes:
            print("ВНИМАНИЕ: %s" % note)
        return 0

    if repo_name not in baseline:
        print("\nВ baseline нет записи для «%s». Первый прогон:" % repo_name)
        for key in sorted(metrics):
            print("  %-38s %s" % (key, metrics[key]))
        print("\nЗафиксируй норму: --update")
        return 1

    lines, regressions = compare(repo_name, metrics, baseline[repo_name], set(checks))
    print("\nСверка с baseline («%s»):" % repo_name)
    for line in lines:
        print(line)
    if notes:
        print("\nЧто не проверено:")
        for note in notes:
            print("  - %s" % note)

    if regressions:
        print("\nИТОГ: регрессий %d — технический долг вырос." % regressions)
        print("Полные логи: %s" % logs)
        return 1
    print("\nИТОГ: регрессий нет. Полные логи: %s" % logs)
    return 0


if __name__ == "__main__":
    sys.exit(main())
