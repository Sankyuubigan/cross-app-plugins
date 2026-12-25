// release: СЃР±РѕСЂРєР° NSIS РїРѕРґРїРёСЃРё -> gh release -> latest.json -> РєРѕРјРјРёС‚ РІРµСЂСЃРёРё.
// Р“Р°СЂРґС‹: checkRepoMatches РїРµСЂРµРґ Р›Р®Р‘Р«РњР git/gh РѕРїРµСЂР°С†РёСЏРјРё; gh release create
// РІСЃРµРіРґР° СЃ --repo; РІРµС‚РєР° вЂ” Р°РІС‚РѕРґРµС‚РµРєС‚; latest.json С‚РѕР»СЊРєРѕ РџРћРЎР›Р• РїСѓР±Р»РёРєР°С†РёРё.

const fs = require('fs');
const path = require('path');

const { run: sh, killApp } = require('./run.cjs');
const { prep, ensureBundleActive, checkExeFresh, BUNDLE_DIR } = require('./build.cjs');
const { buildCargoInstaller } = require('./nsis.cjs');
const { buildNsisInstaller } = require('./installer.cjs');
const { resolveTargetDir } = require('./config.cjs');
const { findInstallerBundle } = require('./selector.cjs');
const { setupSigningEnv, signInstaller } = require('./signing.cjs');
const { copyVcRedistTo } = require('./copy-vc-redist.cjs');
const { generateLatestJson } = require('./latest-json.cjs');
const { prepareAndroidApk, publishAndroidManifest } = require('./android.cjs');
const { readVersion } = require('./version.cjs');
const {
    checkRepoMatches,
    checkCommittedFilesNotIgnored,
    checkGhAuth,
    ghReleaseCreate,
    commitAndPush,
    gitFetchTagsForce,
    getBranch,
    releaseCommittedFiles,
    assertNotAlreadyPartiallyPublishedAsync,
} = require('./github.cjs');
const { printReleaseState } = require('./release-state.cjs');
const { time, timeAsync } = require('./timing.cjs');

function cleanupBundle(cfg) {
    const nsisDir = path.join(BUNDLE_DIR(cfg), 'nsis');
    if (!fs.existsSync(nsisDir)) return;
    for (const f of fs.readdirSync(nsisDir)) {
        if (/_(?:\d+\.){2}\d+_x64-setup\.exe(?:\.sig)?$/.test(f)) {
            try { fs.unlinkSync(path.join(nsisDir, f)); console.log('cleanup:', f); } catch (e) {}
        }
    }
}

async function run(cfg) {
    checkRepoMatches(cfg);
    // Гард №3: latest.json и файлы версий не должны игнорироваться .gitignore.
    // Без этой проверки падение на `git add` случилось бы уже ПОСЛЕ публикации
    // релиза на GitHub — релиз есть, а манифеста апдейтера в репозитории нет.
    checkCommittedFilesNotIgnored(cfg); // Р“РђР Р” в„–1: РґРѕ Р»СЋР±С‹С… git/gh РѕРїРµСЂР°С†РёР№

    // ГАРД §2.6.2: частично опубликованный релиз (тег есть, release-коммит не
    // запушен) НЕ должен пройти дальше prep(): prep() бампает версию -> повтор
    // незаметно переехал бы на следующий тег и оставил незапушенный manifest.
    // Бросок ДО prep() = до траты минут на пересборку.
    await assertNotAlreadyPartiallyPublishedAsync(cfg);
    // Auth-check до prep()/многоминутной сборки: сетевые ошибки pre-check уже
    // отретраены, а просроченный gh-токен должен падать сразу.
    checkGhAuth(cfg);

    await timeAsync('prep', () => prep(cfg));

    console.log('\n=== release ===');
    time('release: cleanupBundle', () => cleanupBundle(cfg));
    time('release: killApp', () => killApp(cfg));

    time('release: setupSigningEnv', () => setupSigningEnv(cfg, { strict: true }));
    // cargo (без Tauri): tauri.conf.json нет — ensureBundleActive не применим.
    if (cfg.kind !== 'cargo') time('release: ensureBundleActive', () => ensureBundleActive(cfg));

    // VC++ runtime DLL копируются ДО сборки, чтобы попасть в NSIS-бандл.
    time('release: copyVcRedistTo', () => copyVcRedistTo(cfg, path.join(resolveTargetDir(cfg), 'release')));

    if (cfg.kind === 'cargo') {
        // cargo-ветка: cargo build --release + makensis (lib/nsis.cjs) вместо Tauri CLI.
        time('release: build (cargo + installer)', () => {
            const buildStart = Date.now();
            sh(cfg, 'cargo', ['build', '--release'], { echo: true, cwd: cfg.crateDir });
            const exe = checkExeFresh(cfg, buildStart);
            buildCargoInstaller(cfg, exe);
        });
    } else {
        // ОБЯЗАТЕЛЬНО через общую функцию, а не `npx tauri build` напрямую:
        // только она применяет версионный конфиг (resources/<version>/).
        // Прямой вызов здесь уже дал регресс 27.11.2026 — релиз 26.11.13 уехал
        // со старой раскладкой ресурсов, установленная копия получила 0 агентов.
        time('release: buildNsisInstaller', () => buildNsisInstaller(cfg));
    }

    const version = readVersion(cfg);
    let installer = findInstallerBundle(BUNDLE_DIR(cfg), version);
    if (!installer) {
        throw new Error(`Installer not found in ${BUNDLE_DIR(cfg)} for version ${version}`);
    }

    const sig = time('release: signInstaller', () => signInstaller(cfg, installer, { strict: true }));
    if (!sig) {
        throw new Error('Release requires a signed installer (strict).');
    }

    // РџСЂРѕР±РµР»С‹ РІ РёРјРµРЅРё СѓСЃС‚Р°РЅРѕРІС‰РёРєР° Р»РѕРјР°СЋС‚ URL/CLI вЂ” Р·Р°РјРµРЅСЏРµРј РЅР° С‚РѕС‡РєРё (РєР°Рє СЌС‚Р°Р»РѕРЅ).
    const dir = path.dirname(installer);
    const dottedName = path.basename(installer).replace(/\s+/g, '.');
    if (dottedName !== path.basename(installer)) {
        const renamed = path.join(dir, dottedName);
        fs.renameSync(installer, renamed);
        if (fs.existsSync(`${installer}.sig`)) fs.renameSync(`${installer}.sig`, `${renamed}.sig`);
        installer = renamed;
        console.log('Renamed installer for URL-safe asset:', dottedName);
    }

    const exeFileName = path.basename(installer);
    const tag = `v${version}`;
    const product = cfg.productName || cfg.appExe || 'app';
    const notes = (cfg.releaseNotesTemplate || 'Auto release ${product} ${tag}')
        .replace('${product}', product)
        .replace('${tag}', tag);

    checkGhAuth(cfg);

    // Android-сборка — ДО создания релиза (см. prepareAndroidApk: упавшая
    // Android-сборка не должна оставлять тег без ассета — такой релиз гард
    // assertNotAlreadyPartiallyPublished не даст перезапустить).
    const androidApk = time('release: prepareAndroidApk', () => prepareAndroidApk(cfg, version));

    // Обогащение каждой фазы общим state (§2.6.1). Печатается на обоих путях
    // (success/fail) — правдивое состояние релиза вместо голого [ERROR].
    const branch = getBranch(cfg);
    const androidEnabled = Boolean(cfg.android && cfg.android.enabled);
    const state = { published: false, latestJson: false, committed: false, pushed: false, fetchTags: false, android: false };
    try {
        ghReleaseCreate(cfg, {
            tag,
            title: tag,
            notes,
            assets: [
                installer,
                `${installer}.sig`,
                ...(androidApk ? [androidApk.apk] : []),
            ],
        });
        state.published = true;

        generateLatestJson(cfg, { version, exeFileName, notes: `${product} ${version}` });
        state.latestJson = true;

        // Манифест android-платформы пишется ПОСЛЕ публикации: latest.json не
        // должен ссылаться на ещё не загруженный APK.
        if (androidApk) {
            publishAndroidManifest(cfg, {
                version,
                assetName: androidApk.assetName,
                notes: `${product} ${version}`,
            });
            state.android = true;
        }
    } catch (e) {
        printReleaseState(state, { tag, version, branch, androidEnabled, error: e });
        throw e;
    }

    try {
        const pushSteps = await timeAsync('release: commitAndPush', () => commitAndPush(cfg, {
            // SSOT: тот же список, который проверяет гард checkCommittedFilesNotIgnored.
            files: releaseCommittedFiles(cfg),
            message: `chore(release): ${tag}`,
            branch,
        }));
        state.committed = pushSteps.committed;
        state.pushed = pushSteps.pushed;
        await timeAsync('release: gitFetchTagsForce', () => gitFetchTagsForce(cfg));
        state.fetchTags = true;
    } catch (e) {
        const extra = e.steps || {};
        state.committed = Boolean(extra.committed ?? state.committed);
        state.pushed = Boolean(extra.pushed ?? state.pushed);
        printReleaseState(state, { tag, version, branch, androidEnabled, error: e });
        throw e;
    }

    printReleaseState(state, { tag, version, branch, androidEnabled });

    // Success report: консоль не закрывается молча — печатаем итоги релиза
    // (сам шаблон release.bat делает pause после завершения).
    const releaseUrl = `https://github.com/${cfg.repo}/releases/tag/${tag}`;
    const lines = [
        ['Tag', tag],
        ['Product', product],
        ['Installer', installer],
        ...(androidApk ? [['APK (Android)', `${androidApk.assetName} (${androidApk.apk})`]] : []),
        ['Release', releaseUrl],
        ['latest.json', cfg.latestJsonPath],
        ['Branch', `${branch} (pushed)`],
    ];
    const w1 = Math.max(...lines.map(([k]) => k.length));
    const w2 = Math.max(...lines.map(([, v]) => String(v).length));
    const bar = '='.repeat(Math.max(40, w1 + w2 + 5));
    console.log('\n' + bar);
    console.log('  RELEASE SUCCESS');
    console.log(bar);
    for (const [k, v] of lines) {
        console.log(`  ${k.padEnd(w1)}  ${String(v).padEnd(w2)}`);
    }
    console.log(bar);

    console.log('\n[release] done. Tag:', tag);
}

module.exports = { run };
