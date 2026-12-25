// build / prep. Единый prep (version + sync + npm + icons) используется и
// installer, и release. Dev-overrides (bundle.active=false, devWindow) — только
// для dev-сборки; npm-install и бамп версии остаются как в эталоне.

const fs = require('fs');
const path = require('path');

const { resolveTargetDir } = require('./config.cjs');
const { run: sh, launchApp, killApp } = require('./run.cjs');
const { bumpVersion, readVersion } = require('./version.cjs');
const { ensureIcons } = require('./icons.cjs');
const { syncConfiguredResources, copySyncDirsTo } = require('./sync-resources.cjs');
const { copyVcRedistIfConfigured } = require('./copy-vc-redist.cjs');
const { checkProjectEncodings } = require('./encoding-check.cjs');
const { buildGateway } = require('./gateway-build.cjs');
const { time, timeAsync } = require('./timing.cjs');
const { devFastEnv, describeDevFast } = require('./dev-profile.cjs');

const BUNDLE_DIR = (cfg) => path.join(resolveTargetDir(cfg), 'release', 'bundle');
const RELEASE_EXE = (cfg) =>
    cfg.appExe ? path.join(resolveTargetDir(cfg), 'release', `${cfg.appExe}.exe`) : null;

// Окно наблюдения за запущенным приложением (передаётся в launchApp в run()).
const LAUNCH_SETTLE_MS = 7000;

function readTauriJson(cfg) {
    const p = path.join(cfg.projectRoot, 'src-tauri', 'tauri.conf.json');
    return JSON.parse(fs.readFileSync(p, 'utf8'));
}

function writeTauriJson(cfg, obj) {
    const p = path.join(cfg.projectRoot, 'src-tauri', 'tauri.conf.json');
    fs.writeFileSync(p, JSON.stringify(obj, null, 2) + '\n', 'utf8');
}

function runNpmInstall(cfg) {
    const pkg = path.join(cfg.projectRoot, 'package.json');
    if (!fs.existsSync(pkg)) {
        console.log('package.json not found, skip npm install.');
        return;
    }
    const args = ['install', ...(cfg.npmInstallArgs || [])];
    sh(cfg, 'npm', args, { echo: true });
}

// Автосборка локальных file: плагинов перед сборкой хоста.
// Плагины подключены через "file:../cross-app-plugins/..." — npm копирует их
// в node_modules при install, но НЕ компилирует guest-js → dist-js.
// Без этого шага хост подтягивает старый скомпилированный dist-js.
function buildLocalPlugins(cfg) {
    const pkgPath = path.join(cfg.projectRoot, 'package.json');
    if (!fs.existsSync(pkgPath)) return;
    const pkg = JSON.parse(fs.readFileSync(pkgPath, 'utf8'));
    const allDeps = { ...pkg.dependencies, ...pkg.devDependencies };
    const fileDeps = Object.entries(allDeps)
        .filter(([, v]) => typeof v === 'string' && v.startsWith('file:'))
        .map(([name, v]) => ({ name, dir: path.resolve(cfg.projectRoot, v.slice(5)) }));

    for (const { name, dir } of fileDeps) {
        const pluginPkgPath = path.join(dir, 'package.json');
        if (!fs.existsSync(pluginPkgPath)) continue;
        const pluginPkg = JSON.parse(fs.readFileSync(pluginPkgPath, 'utf8'));
        const scripts = pluginPkg.scripts || {};
        if (!scripts.build && !scripts['build:global']) continue;

        console.log(`\n[plugins] Building local plugin: ${name} (${dir})`);
        if (scripts.build) {
            sh(cfg, 'npm', ['run', 'build'], { cwd: dir, echo: true });
        }
        if (scripts['build:global']) {
            sh(cfg, 'npm', ['run', 'build:global'], { cwd: dir, echo: true });
        }
        console.log(`[plugins] Plugin ${name} built.`);
    }
}

// Dev-оверрайд записывается ОТДЕЛЬНЫМ файлом и подмешивается через
// `npx tauri build --config <override>` — коммиченный tauri.conf.json не
// трогается (как в эталоне). bundle отключается только для dev; окно —
// devWindow из конфига (иначе не трогаем app.windows).
function buildDevOverride(cfg) {
    const override = { bundle: { active: false } };
    if (cfg.devWindow) {
        override.app = { windows: [cfg.devWindow] };
    }
    return override;
}

// Для installer/release: убедиться, что бамдлинг включён (dev-сборка могла его отключить).
function ensureBundleActive(cfg) {
    const conf = readTauriJson(cfg);
    if (conf.bundle && conf.bundle.active === false) {
        conf.bundle.active = true;
        writeTauriJson(cfg, conf);
        console.log('Bundle active restored (true).');
    }
}

// Папки, НЕ являющиеся входами cargo-сборки (артефакты/окружение).
const NON_INPUT_DIRS = new Set(['target', 'node_modules', 'bundle', '.git']);

// Самый свежий mtime среди входов cargo-сборки: исходники, Cargo-манифесты,
// tauri.conf.json, иконки, .cargo/config.toml. Прокси для «есть ли что
// пересобирать» — cargo сам не сообщает, было ли что-то перекомпилировано.
function newestInputMtime(cfg) {
    let newest = 0;
    const roots = [
        path.join(cfg.projectRoot, 'Cargo.toml'),
        path.join(cfg.projectRoot, 'Cargo.lock'),
        path.join(cfg.projectRoot, '.cargo'),
        path.join(cfg.projectRoot, 'crates'),
        path.join(cfg.projectRoot, 'src'),
        path.join(cfg.projectRoot, 'src-tauri'),
    ];
    const walk = (p) => {
        let st;
        try {
            st = fs.statSync(p);
        } catch {
            return;
        }
        if (st.isDirectory()) {
            if (NON_INPUT_DIRS.has(path.basename(p))) return;
            for (const e of fs.readdirSync(p)) walk(path.join(p, e));
            return;
        }
        if (st.mtimeMs > newest) newest = st.mtimeMs;
    };
    for (const r of roots) walk(r);
    return newest;
}

// Проверка exe после сборки. Легитимны два исхода: exe пересобран этим
// запуском (mtime >= начало сборки) ИЛИ cargo честно решил, что нечего
// пересобирать (без исходных изменений exe остаётся прежним — это НЕ провал).
// Провал — только когда входы сборки новее exe, а exe не обновился: значит
// сборка реально не пересобрала то, что должна была.
function checkExeFresh(cfg, buildStartMs) {
    const exe = RELEASE_EXE(cfg);
    if (!exe || !fs.existsSync(exe)) {
        throw new Error(`Built exe not found: ${exe}`);
    }
    const mtimeMs = fs.statSync(exe).mtimeMs;
    if (buildStartMs !== undefined && mtimeMs >= buildStartMs) return exe;
    if (newestInputMtime(cfg) > mtimeMs) {
        const ageSec = Math.round((Date.now() - mtimeMs) / 1000);
        throw new Error(`Built exe is stale (${ageSec}s). Inputs are newer than exe, build did not refresh it: ${exe}`);
    }
    console.log('[build] exe up-to-date (cargo: nothing to rebuild).');
    return exe;
}

function getExePath(cfg) {
    const exe = RELEASE_EXE(cfg);
    if (!exe || !fs.existsSync(exe)) return null;
    return exe;
}

// --- prep: version bump + sync resources + npm install + icons. ---
function prep(cfg, opts = {}) {
    console.log('=== prep ===');
    time('prep: checkProjectEncodings', () => checkProjectEncodings(cfg));
    const bump = opts.bump !== false;
    let hostBase;
    if (bump) {
        const oldVersion = readVersion(cfg);
        hostBase = time('prep: bumpVersion', () => bumpVersion(cfg, { syncPackageJson: cfg.syncPackageJsonVersion }));
        console.log(`Version: ${oldVersion} -> ${hostBase}`);
    } else {
        hostBase = readVersion(cfg);
        console.log(`Version: ${hostBase} (kept)`);
    }

    // Версия хоста — общая для всего билда, а не только для дочернего cargo
    // шлюза: core компилируется и в само приложение (plugin-cloud-routers
    // зависит от него), и его build.rs читает тот же env. Один SSOT на процесс
    // сборки — иначе приложение и шлюз получили бы разные базы версии.
    process.env.GATEWAY_HOST_VERSION = hostBase;

    // Gateway собирается ЗДЕСЬ, а не в .bat: prep — единственная точка, где
    // известна только что бампнутая версия хоста (GATEWAY_HOST_VERSION). Для проектов
    // без gateway ключ отсутствует и вызов — no-op.
    time('prep: gateway', () => buildGateway(cfg, hostBase));
    if (cfg.kind === 'cargo') {
        // cargo/GPUI-проекты: Tauri-ресурсов нет; syncDirs копируются рядом
        // с exe ПОСЛЕ сборки (copySyncDirsTo в run()) и в стейдж установщика
        // (stageCargoFiles в nsis.cjs) — в prep копировать нечего.
    } else {
        time('prep: syncConfiguredResources', () => syncConfiguredResources(cfg));
    }
    time('prep: buildLocalPlugins', () => buildLocalPlugins(cfg));
    time('prep: runNpmInstall', () => runNpmInstall(cfg));
    // Иконки — только Tauri (src-tauri/icons + `npx tauri icon`). Cargo/GPUI-
    // проекты встраивают .ico сами (winres в build.rs) — тулкит не лезет.
    if (cfg.kind === 'tauri') return time('prep: ensureIcons', () => ensureIcons(cfg));
    return null;
}

// --- build (dev) ---
async function run(cfg, opts = {}) {
    const prepOnly = opts.prepOnly === true;
    const bump = opts.bump !== undefined ? opts.bump : prepOnly;

    await timeAsync('prep', () => prep(cfg, { bump }));
    if (prepOnly) {
        console.log('\n[prep] done. Run `installer` or `release` next.');
        return { skipped: true };
    }

    console.log('\n=== build (dev) ===');

    // Dev-сборка: быстрый профиль вместо тяжёлого релизного (lto=off и т.д.).
    const fastEnv = devFastEnv(cfg);
    console.log(describeDevFast(fastEnv));

    time('build: killApp', () => killApp(cfg)); // освободить file lock exe до пересборки
    const buildStart = Date.now();

    if (cfg.kind === 'cargo') {
        // Универсальная cargo-ветка (GPUI и любые Rust-приложения без Tauri):
        // прямой `cargo build --release`; exe — <target>/release/<appExe>.exe.
        // MSVC-окружение инициализирует .bat, sccache подключает ~/.cargo/config.
        time('build: cargo build --release', () => sh(
            cfg, 'cargo', ['build', '--release'],
            { echo: true, cwd: cfg.crateDir, ...(fastEnv ? { env: fastEnv } : {}) },
        ));
    } else {
        const ovrPath = path.join(cfg.projectRoot, 'src-tauri', 'tauri-dev-override.json');
        fs.writeFileSync(ovrPath, JSON.stringify(buildDevOverride(cfg), null, 2) + '\n', 'utf8');
        try {
            time('build: tauri build (dev)', () => sh(
                cfg, 'npx', ['tauri', 'build', '--config', ovrPath],
                { echo: true, ...(fastEnv ? { env: fastEnv } : {}) },
            ));
        } finally {
            fs.rmSync(ovrPath, { force: true });
        }
    }

    const exe = time('build: checkExeFresh', () => checkExeFresh(cfg, buildStart));
    time('build: copyVcRedist', () => copyVcRedistIfConfigured(cfg, exe));

    // kind=cargo: syncDirs (напр. doc/ с инструкциями) — рядом с exe, чтобы
    // dev-запуск имел файлы «рядом с exe» без подъёма по дереву проекта.
    if (cfg.kind === 'cargo') {
        time('build: copySyncDirsTo', () => copySyncDirsTo(cfg, path.dirname(exe)));
    }

    // launchApp: false → краш приложения в первые секунды (PANIC/missing DLL)
    // — фейлим билд, не молчим. 7s вместо дефолтных 2s: смерть приложения
    // ПОЗЖЕ 2s ранее давала «успешный» билд с exit 0 — pause в build.bat не
    // срабатывал и консоль закрывалась без ошибки (репорт «консоль пропадает»).
    const ok = await timeAsync('build: launchApp (проверка живости)', () => launchApp(cfg, exe, { settleMs: LAUNCH_SETTLE_MS }));
    if (ok === false) {
        console.error('\n[build] FAILED: app did not stay alive after launch.');
        process.exitCode = 1;
        return { exe, launched: false };
    }
    console.log('\n[build] done.');
    return { exe, launched: true };
}

module.exports = {
    run,
    prep,
    buildDevOverride,
    buildLocalPlugins,
    ensureBundleActive,
    checkExeFresh,
    getExePath,
    BUNDLE_DIR,
    RELEASE_EXE,
};