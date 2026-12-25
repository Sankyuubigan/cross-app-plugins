// Единые обёртки выполнения команд. ВСЕ spawn/execSync пакета идут только сюда
// и только с `cwd` = projectRoot (правило: операции не должны «утекать» в папку
// плагина или чужой проект).

const { execSync, spawn } = require('child_process');
const fs = require('fs');
const os = require('os');
const path = require('path');
const { resolveTargetDir } = require('./config.cjs');
const { record } = require('./timing.cjs');

function quoteArg(a) {
    const s = String(a);
    if (/[ "&|<>^()%@!]/.test(s)) return `"${s.replace(/"/g, '\\"')}"`;
    return s;
}

function buildCmd(cmd, args) {
    // Команда квотится тем же quoteArg, что и аргументы. Без этого путь к
    // исполняемому файлу с пробелом разваливался на границе cmd.exe.
    //
    // Дефект 04.12.2026 (пойман живым release.bat, не рассуждением):
    // `android.cjs::buildApk` зовёт `run(cfg, process.execPath, ...)`, а
    // process.execPath на этой машине = `C:\Program Files\nodejs\node.exe`.
    // Строка уходила в cmd как `C:\Program Files\nodejs\node.exe script.cjs`,
    // cmd.exe резал её по пробелу и пытался выполнить `C:\Program`:
    // «"C:\Program" не является внутренней или внешней командой».
    // «Сломалась Android-сборка» — не причина: сломаться мог любой вызов
    // тулкита, чья команда лежит в пути с пробелом (а node в Program Files на
    // Windows — это норма). Поэтому фикс здесь, на единой границе spawn'а, а не
    // в конкретном вызове.
    const c = Array.isArray(cmd) ? cmd.map(quoteArg).join(' ') : quoteArg(cmd);
    return args && args.length ? `${c} ${args.map(quoteArg).join(' ')}` : c;
}

// Выполнить команду. echo=true печатает команду. capture=true возвращает вывод.
// quiet=true — подавить вывод дочернего процесса (напр. taskkill с cp866-мусором).
function run(cfg, cmd, args, opts = {}) {
    const { echo = false, capture = false, quiet = false } = opts;
    const full = buildCmd(cmd, args);
    if (echo) console.log('$', full);
    const base = {
        cwd: opts.cwd || (cfg ? cfg.projectRoot : process.cwd()),
        ...(opts.env ? { env: opts.env } : {}),
    };
    const t0 = process.hrtime.bigint();
    try {
        let res;
        if (quiet) res = execSync(full, { ...base, stdio: 'ignore' });
        else if (capture) res = execSync(full, { ...base, encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] });
        else res = execSync(full, { ...base, stdio: 'inherit' });
        return capture ? String(res).trim() : undefined;
    } finally {
        // Авто-замер каждой дочерней команды — единая граница spawn'а.
        record(`[cmd] ${full}`, Number(process.hrtime.bigint() - t0) / 1e6);
    }
}

// Выполнить и вернуть вывод, либо null при ошибке (для чтения git-состояния).
function tryRun(cfg, cmd, args, opts = {}) {
    try {
        return run(cfg, cmd, args, { ...opts, capture: true });
    } catch (e) {
        return null;
    }
}

// ── Запуск приложения ВНЕ Job Object ZCode (28.11.2026) ──
//
// Диагноз «тихих вылетов» (см. repos-control tasks/28.11.26 «Тихие вылеты —
// причина и план.md»): runtime-host ZCode держит всё дерево процессов
// (включая spawn-детей) в Windows Job Object. Закрытие job при выходе/авто-
// обновлении ZCode → TerminateProcess всех членов job: приложение «тихо»
// закрывается — ни паник-хук, ни RunEvent::Exit, ни WER не получают шанса.
// DETACHED_PROCESS не выводит из job (замер: ребёнок IN_JOB);
// CREATE_BREAKAWAY_FROM_JOB запрещён job'ом (Win32 error 5).
//
// Единственный проверенный способ побега — создание процесса через WMI
// (Win32_Process.Create): процесс создаёт WmiPrvSE ВНЕ нашего job (замер:
// NO_JOB), в сессии пользователя, с окном. Механика (замерена на этой машине,
// скрипты-пробы в tasks/261128_0143-84de9331/):
//   node → powershell (EncodedCommand) →
//   [WMIClass] Win32_Process.Create(exe, cwd, startup), где
//   startup.EnvironmentVariables — env нового процесса.
//
// Два важных решения (см. global_ai_docs/desktop_rust_tauri_rules.md §"cwd"):
//   1. cwd (CurrentDirectory) = папка exe (НЕ корень репо) — иначе приложение
//      «насрёт» DLL движка в исходниках.
//   2. WEBVIEW2_USER_DATA_FOLDER — отдельный профиль для dev-инстанса,
//      ПОДПАПКА НА ПРИЛОЖЕНИЕ (webview2-dev/<appExe>). Общий webview2-dev на
//      все приложения = сломанные окна (инцидент «repos-control не собирается,
//      окна никакого нет» при запущенном king_orch).
//   3. APPDATA НЕ подменяем: app_data_dir() хоста резолвится через WinAPI
//      (SHGetKnownFolderPath), а плагины читают std::env::var_os("APPDATA").
//      Dev и релиз делят один %APPDATA%\<app>\ — это осознанно: записи
//      атомарны (json-store).
//
// Замечания по реализации:
//   - EnvironmentVariables ЗАМЕНЯЕТ весь env-блок нового процесса (проба v3:
//     процесс с урезанным набором умирает на %TEMP%) — передаём полный
//     {...process.env, ...opts.env, WEBVIEW2_USER_DATA_FOLDER}.
//   - env идёт через JSON-файл: полный env в EncodedCommand (~24 КБ base64)
//     пробил бы лимит cmd.exe 8191 символов у execSync.
//   - CreationFlags (CREATE_NO_WINDOW) не задаётся: свойство не назначается
//     через PS-адаптер (проба: «Не найдено»). Не страшно: все приложения
//     стека — GUI-подсистема (windows_subsystem=windows), консоль не
//     аллоцируется.
//   - PID приложения приходит в ответе Create ($r.ProcessId) — процесс не
//     child, поэтому живость проверяем опросом tasklist, а не событием exit.
//   - killApp не меняется: ищет по ExecutablePath в target-dir — работает и
//     для WMI-запущенных (taskkill по PID не требует родства).
const WMI_LAUNCH_ENV_PREFIX = 'rust-build-toolkit-launch-env-';

function launchViaWmi(cfg, exePath, exeDir, env) {
    return new Promise((resolve) => {
        const envFile = path.join(
            os.tmpdir(),
            `${WMI_LAUNCH_ENV_PREFIX}${Date.now()}-${process.pid}.json`,
        );
        const cleanup = () => {
            try {
                fs.unlinkSync(envFile);
            } catch (e) {
                /* файла уже нет — не ошибка */
            }
        };
        let script;
        try {
            fs.writeFileSync(envFile, JSON.stringify(env), 'utf8');
        } catch (e) {
            console.error('[run] Не удалось записать env-файл для WMI-запуска:', e.message);
            resolve({ ok: false, reason: `env file: ${e.message}` });
            return;
        }
        try {
            // PS-литерал в одинарных кавычках: экранируется только ' (удвоением);
            // бэкслеши в путях НЕ экранируются (это не cmd).
            const q = (s) => `'${String(s).replace(/'/g, "''")}'`;
            script = [
                `$pairs = ConvertFrom-Json ([IO.File]::ReadAllText(${q(envFile)}, [Text.Encoding]::UTF8))`,
                `$envArr = @($pairs.PSObject.Properties | ForEach-Object { "$($_.Name)=$($_.Value)" })`,
                `$startup = ([WMIClass]'root\\cimv2:Win32_ProcessStartup').CreateInstance()`,
                `$startup.EnvironmentVariables = [string[]]$envArr`,
                `$r = ([WMIClass]'root\\cimv2:Win32_Process').Create(${q('"' + exePath + '"')}, ${q(exeDir)}, $startup)`,
                `Write-Output ("RET=" + $r.ReturnValue)`,
                `Write-Output ("PID=" + $r.ProcessId)`,
            ].join('\n');
        } catch (e) {
            cleanup();
            console.error('[run] Не удалось собрать WMI-скрипт запуска:', e.message);
            resolve({ ok: false, reason: `script: ${e.message}` });
            return;
        }
        let out;
        try {
            out = tryRun(cfg, 'powershell', [
                '-NoProfile', '-NonInteractive', '-EncodedCommand', psEncoded(script),
            ]);
        } catch (e) {
            cleanup();
            resolve({ ok: false, reason: `powershell: ${e.message}` });
            return;
        }
        cleanup();
        if (!out) {
            resolve({ ok: false, reason: 'powershell завершился с ошибкой или пустой вывод' });
            return;
        }
        const ret = out.match(/^RET=(\d+)$/m);
        const pid = out.match(/^PID=(\d+)$/m);
        if (!ret || Number(ret[1]) !== 0 || !pid) {
            resolve({ ok: false, reason: `Win32_Process.Create ReturnValue=${ret ? ret[1] : '?'}` });
            return;
        }
        resolve({ ok: true, pid: Number(pid[1]) });
    });
}

// Проверка живости процесса по PID (процесс не child — событий exit нет).
// tasklist CSV/NH: живой → строка с "<имя>","<pid>",…; мёртвый → INFO-строка.
function pidAlive(cfg, pid) {
    const out = tryRun(cfg, 'tasklist', ['/FI', `PID eq ${pid}`, '/FO', 'CSV', '/NH']);
    if (out === null) return null; // сам опрос не удался — решение не вынесено
    return out.includes(`"${pid}"`);
}

// Старый путь: прямой spawn (fallback). Приложение остаётся в Job Object
// ZCode — используется, только если WMI-запуск недоступен.
function launchViaSpawn(exePath, exeDir, env, settleMs) {
    const p = spawn(exePath, [], { cwd: exeDir, detached: true, stdio: 'ignore', env });
    return new Promise((resolve) => {
        let settled = false;
        const finish = (ok) => {
            if (settled) return;
            settled = true;
            clearTimeout(timer);
            resolve(ok);
        };
        const timer = setTimeout(() => {
            // Процесс пережил settle-окно → успех.
            p.unref();
            console.log('Launched (spawn fallback, в job ZCode):', exePath);
            finish(true);
        }, settleMs);
        p.on('error', (err) => {
            console.error('Launch failed:', exePath, err.message);
            process.exitCode = 1;
            finish(false);
        });
        p.on('exit', (code) => {
            console.error(`App exited immediately (code=${code}):`, exePath);
            process.exitCode = 1;
            finish(false);
        });
    });
}

// Запуск приложения отвязанным процессом (build.bat не блокирует скрипт).
// Сначала WMI (вне job ZCode — главный фикс тихих вылетов), при недоступности
// WMI — fallback на прямой spawn (IN_JOB, но билд не падает). После запуска
// ждём settleMs и опрашиваем живость PID: умер в окне (PANIC на старте,
// missing DLL) — честно фиксируем фейл, а не печатаем безусловно "Launched:".
function launchApp(cfg, exePath, opts = {}) {
    if (!exePath) return Promise.resolve(false);
    const settleMs = Number(opts.settleMs) > 0 ? Number(opts.settleMs) : 2000;
    const exeDir = path.dirname(exePath);
    const env = { ...process.env, ...(opts.env || {}) };

    // WEBVIEW2_USER_DATA_FOLDER — отдельный профиль для dev-инстанса,
    // ПОДПАПКА НА ПРИЛОЖЕНИЕ (webview2-dev/<appExe>). WebView2 не поддерживает
    // user-data-folder, шареную между разными хост-приложениями — у второго
    // приложения создание среды фейлится (процесс жив, окна нет). Иначе dev и
    // установленная релизная копия делили бы один %LOCALAPPDATA%\<имя exe>.
    env.WEBVIEW2_USER_DATA_FOLDER = path.join(resolveTargetDir(cfg), 'webview2-dev', cfg.appExe || 'default');

    return launchViaWmi(cfg, exePath, exeDir, env).then((wmi) => {
        if (!wmi.ok) {
            console.warn(
                `[run] WMI-запуск не удался (${wmi.reason}) — фолбэк на прямой spawn. ` +
                `Приложение останется в Job Object ZCode и может быть убито при выходе ZCode.`,
            );
            return launchViaSpawn(exePath, exeDir, env, settleMs);
        }
        const pid = wmi.pid;
        return new Promise((resolve) => {
            setTimeout(() => {
                const alive = pidAlive(cfg, pid);
                if (alive === null) {
                    // Опрос не удался — не заваливаем запуск из-за diagnostics-тула.
                    console.warn('[run] Не удалось проверить живость PID, считаем запущенным.');
                    console.log('Launched (WMI, вне job):', exePath, `pid=${pid}`);
                    resolve(true);
                    return;
                }
                if (!alive) {
                    console.error(`App exited immediately (pid=${pid} не найден после settleMs):`, exePath);
                    process.exitCode = 1;
                    resolve(false);
                    return;
                }
                console.log('Launched (WMI, вне job):', exePath, `pid=${pid}`);
                resolve(true);
            }, settleMs);
        });
    });
}

// ── Убийство ТОЛЬКО dev-инстанса сборки, никогда не пользовательской копии ──
//
// Историческая проблема: killApp делал `taskkill /IM <app>.exe` — это убивал
// ВСЕ процессы с таким именем в системе, включая установленную рабочую копию
// (напр. D:\Programs\<vendor>\<App>\app.exe). Из-за этого нельзя
// было держать релиз открытым во время сборки, а ИИ-агенты повторяли ту же
// команду при ошибках линковки.
//
// Правило: убивать ТОЛЬКО процессы, чей ExecutablePath лежит внутри
// `src-tauri/target/**` ЭТОГО проекта. Пользовательские установленные копии
// лежат вне projectRoot и не трогаются принципиально.
//
// Второе правило (27.11.2026): убивать ТОЛЬКО сам процесс, БЕЗ `/T`.
// Дерево не добивается — см. комментарий в цикле ниже.

// Используем PowerShell -EncodedCommand, чтобы полностью исключить проблемы
// кавычек/экранирования в cmd при передаче путей с пробелами и кириллицей.
function psEncoded(script) {
    return Buffer.from(script, 'utf16le').toString('base64');
}

// Собрать список PID процессов с данным именем, чей exe внутри каталога.
function findAppPidsInDir(cfg, nameFilter, dir) {
    const script = [
        `$dir = [IO.Path]::GetFullPath('${dir.replace(/'/g, "''")}')`,
        `$root = $dir.TrimEnd('\\') + '\\'`,
        `Get-CimInstance Win32_Process -Filter "Name='${nameFilter}'" -ErrorAction SilentlyContinue |`,
        `  Where-Object { $_.ExecutablePath -and $_.ExecutablePath.StartsWith($root, [StringComparison]::OrdinalIgnoreCase) } |`,
        `  ForEach-Object { $_.ProcessId }`,
    ].join('\n');
    const out = tryRun(cfg, 'powershell', ['-NoProfile', '-NonInteractive', '-EncodedCommand', psEncoded(script)]);
    if (!out) return [];
    return out.split(/\r?\n/).map((s) => s.trim()).filter((s) => /^\d+$/.test(s));
}

// Закрытие запущенного dev-инстанса приложения (высвобождает file lock exe).
// Убивает ТОЛЬКО процессы из target/{debug,release} ЭТОГО проекта: из
// резолвнутого (общего) target-dir И из legacy-пути <projectRoot>/src-tauri/target.
function killApp(cfg, opts = {}) {
    if (!cfg.appExe) return;
    const exeName = `${cfg.appExe}.exe`;
    const targetDir = resolveTargetDir(cfg);
    const profiles = opts.profiles || ['release', 'debug'];

    // Миграционное окно общего target-dir (включён 16.11.2026): инстансы,
    // запущенные из старых <projectRoot>/src-tauri/target, обязаны гаситься
    // перед пересборкой — резолвнутый путь их не видит, и старый инстанс
    // переживал билд (репорт «repos-control не билдится, консоль пропала»).
    const dirs = [targetDir];
    const legacyDir = path.join(cfg.projectRoot, 'src-tauri', 'target');
    if (path.resolve(legacyDir) !== path.resolve(targetDir)) {
        dirs.push(legacyDir);
    }

    for (const dir of dirs) {
        for (const profile of profiles) {
            const dirProfile = path.join(dir, profile);
            let pids = [];
            try {
                pids = findAppPidsInDir(cfg, exeName, dirProfile);
            } catch (e) {
                continue;
            }
            if (!pids.length) continue;
            console.log(`killApp: ${exeName} (${dirProfile}) -> PID ${pids.join(', ')}`);
            for (const pid of pids) {
                try {
                    // БЕЗ /T (27.11.2026). `/T` убивал всё дерево процессов, а вместе с
                    // ним — шлюз cloud-routers, который по контракту плагина ОБЯЗАН
                    // переживать закрытие хоста (он обслуживает внешние IDE). DETACHED_PROCESS
                    // отвязывает у шлюза только консоль, родство в таблице процессов
                    // остаётся, поэтому /T доставал и до него. Инцидент: сборка убила
                    // работающий шлюз пользователя.
                    //
                    // Потомки хоста завершаются сами, каждый своим механизмом:
                    // llama-server — Windows Job Object с KILL_ON_JOB_CLOSE, MCP-серверы —
                    // по закрытию stdin (kill_process_tree в mcp_client.rs). Добивать
                    // дерево снаружи не нужно и опасно.
                    run(cfg, 'taskkill', ['/F', '/PID', String(pid)], { quiet: true });
                } catch (e) {
                    /* процесс уже завершился — не ошибка */
                }
            }
        }
    }

    // Диагностика: пользовательские копии (вне projectRoot) НЕ трогаем, но если
    // что-то всё же держит target-exe — говорим об этом явно.
    const stillLocked = dirs.flatMap((dir) => {
        try {
            return findAppPidsInDir(cfg, exeName, dir);
        } catch (e) {
            return [];
        }
    });
    if (stillLocked.length) {
        console.warn(
            `killApp: ВНИМАНИЕ — остались процессы в target: PID ${stillLocked.join(', ')}. ` +
            `Если сборка упадёт с "os error 32" — закрой их вручную.`
        );
    }
}

module.exports = { run, tryRun, launchApp, killApp, buildCmd, findAppPidsInDir };