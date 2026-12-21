// Android-шаг релиза: сборка APK -> подпись -> загрузка в ТОТ ЖЕ GitHub Release.
//
// ПОЧЕМУ ЭТО ЖИВЁТ В ТУЛКИТЕ, А НЕ В ПРОЕКТЕ:
// `release.bat` — единый вход релиза для всех Tauri-проектов; APK обязан
// публиковаться в том же теге, что установщик Windows, иначе клиент Android
// не найдёт ассет по URL из latest.json. Проектная специфика (пути к ключу,
// команда сборки) приходит из `.build-config.json` секции `android`.
//
// ПОДПИСЬ (критично, измерено 04.12.2026):
// установленная на телефоне копия подписана debug-сертификатом
// (CN=Android Debug, SHA-256 abdb7cb1…). Android НЕ установит APK с другим
// ключом поверх существующего — «обновление по кнопке» стало бы невозможным
// с ошибкой INSTALL_FAILED_UPDATE_INCOMPATIBLE. Поэтому ключ подписи обязан
// быть ТЕМ ЖЕ, что у установленной копии; менять его можно только осознанно,
// с предупреждением пользователю о переустановке.
//
// Android сам проверяет подпись APK при установке (криптографическая граница
// платформы), поэтому minisign-подпись для APK не генерируется: поле
// `signature` в latest.json для android-записи остаётся пустым. Это не дыра —
// это единственный уровень, который платформа реально проверяет.

const fs = require('fs');
const path = require('path');
const { run, tryRun } = require('./run.cjs');
const { upsertPlatform, ANDROID_AARCH64 } = require('./latest-json.cjs');

// Имя ассета без пробелов (URL-safe): «King.Orch_26.12.1_arm64.apk».
function apkAssetName(productName, version) {
    const base = String(productName || 'App').trim().replace(/\s+/g, '.');
    return `${base}_${version}_arm64.apk`;
}

/** Каталог артефактов Gradle для universal-release APK. */
function apkOutputDir(projectRoot) {
    return path.join(
        projectRoot, 'src-tauri', 'gen', 'android', 'app', 'build', 'outputs', 'apk',
        'universal', 'release',
    );
}

/**
 * Найти собранный unsigned APK. Имя от Gradle фиксировано
 * (`app-universal-release-unsigned.apk`), но ищем по шаблону — на случай
 * смены варианта сборки, и даём точную ошибку, если артефакта нет.
 */
function findUnsignedApk(projectRoot) {
    const dir = apkOutputDir(projectRoot);
    if (!fs.existsSync(dir)) return null;
    const apk = fs.readdirSync(dir)
        .filter((f) => f.endsWith('.apk') && /unsigned/i.test(f))
        .sort()
        .pop();
    return apk ? path.join(dir, apk) : null;
}

/** Резолв build-tools: последняя установленная версия (zipalign/apksigner). */
function findBuildTools(sdkDir) {
    const bt = path.join(sdkDir, 'build-tools');
    if (!fs.existsSync(bt)) throw new Error(`Android build-tools не найдены: ${bt}`);
    const versions = fs.readdirSync(bt)
        .filter((v) => /^\d+\.\d+\.\d+$/.test(v))
        .sort((a, b) => {
            const pa = a.split('.').map(Number);
            const pb = b.split('.').map(Number);
            for (let i = 0; i < 3; i += 1) if (pa[i] !== pb[i]) return pa[i] - pb[i];
            return 0;
        });
    if (!versions.length) throw new Error(`в ${bt} нет версий build-tools`);
    return path.join(bt, versions[versions.length - 1]);
}

function toolPath(buildToolsDir, name) {
    // Порядок важен и проверен на реальном SDK (04.12.2026):
    //  - `.bat` — apksigner на Windows: это батник, а не exe;
    //  - `.exe` — zipalign на Windows: ЛЕЖИТ В КОРНЕ build-tools как zipalign.exe,
    //    и без этой ветки fs.existsSync("zipalign") не находил его вовсе —
    //    подпись падала на реальном релизе;
    //  - без расширения — Linux/macOS.
    const candidates = [
        path.join(buildToolsDir, `${name}.bat`),
        path.join(buildToolsDir, `${name}.exe`),
        path.join(buildToolsDir, name),
    ];
    for (const p of candidates) {
        if (fs.existsSync(p)) return p;
    }
    throw new Error(`не найден ${name} в ${buildToolsDir}`);
}

/** Прочитать платформенный конфиг Tauri (tauri.android.conf.json), если он есть. */
function readAndroidConfig(projectRoot) {
    const p = path.join(projectRoot, 'src-tauri', 'tauri.android.conf.json');
    if (!fs.existsSync(p)) return {};
    try {
        return JSON.parse(fs.readFileSync(p, 'utf8'));
    } catch (e) {
        throw new Error(`tauri.android.conf.json не парсится: ${e.message}`);
    }
}

/**
 * Ожидаемый versionCode APK.
 *
 * SSOT — `bundle.android.versionCode` в `tauri.android.conf.json`. Если поле не
 * задано, повторяем формулу Tauri: major*1e6 + minor*1e3 + patch.
 *
 * Зачем проверять: Android разрешает установку поверх только при
 * `after.versionCode >= before.versionCode` (AOSP `checkDowngrade`). Для отката
 * на старую versionName нужен РАВНЫЙ versionCode; случайный бамп сломал бы
 * откат, а случайное уменьшение — обычное обновление.
 */
function expectedVersionCode(projectRoot, version) {
    const conf = readAndroidConfig(projectRoot);
    const explicit = conf && conf.bundle && conf.bundle.android
        ? conf.bundle.android.versionCode
        : undefined;
    if (Number.isInteger(explicit) && explicit > 0) return explicit;
    const m = String(version || '').match(/^(\d+)\.(\d+)\.(\d+)/);
    if (!m) {
        throw new Error(
            `не удалось вычислить versionCode: version=${JSON.stringify(version)} ` +
            `и в tauri.android.conf.json нет bundle.android.versionCode`,
        );
    }
    return Number(m[1]) * 1000000 + Number(m[2]) * 1000 + Number(m[3]);
}

/**
 * Fail-closed проверка подписанного APK фактом (aapt2), а не по конфигу.
 *
 * Проверяет:
 *  - versionCode равен ожидаемому (замороженному) — иначе откат/обновление
 *    поведут себя не так, как обещает UI;
 *  - versionName равен версии релиза — иначе latest.json и APK расходятся;
 *  - в манифесте есть REQUEST_INSTALL_PACKAGES — без него системный установщик
 *    не откроется, и кнопка «Обновить/Откатить» станет мёртвой.
 */
function verifyApk(cfg, apkPath, { version, versionCode } = {}) {
    const a = cfg.android;
    if (!a || !a.sdkDir) throw new Error('в .build-config.json нет android.sdkDir');
    if (!fs.existsSync(apkPath)) throw new Error(`APK не найден: ${apkPath}`);
    const buildTools = findBuildTools(a.sdkDir);
    const aapt2 = toolPath(buildTools, 'aapt2');

    const badging = run(cfg, aapt2, ['dump', 'badging', apkPath], { capture: true });
    const codeMatch = badging.match(/versionCode=['"](\d+)['"]/);
    const nameMatch = badging.match(/versionName=['"]([^'"]*)['"]/);
    if (!codeMatch) throw new Error(`aapt2 dump badging не отдал versionCode: ${badging.slice(0, 400)}`);
    if (!nameMatch) throw new Error(`aapt2 dump badging не отдал versionName: ${badging.slice(0, 400)}`);

    const actualCode = Number(codeMatch[1]);
    const actualName = nameMatch[1];
    const expectedCode = versionCode != null
        ? Number(versionCode)
        : expectedVersionCode(cfg.projectRoot, version);

    if (actualCode !== expectedCode) {
        throw new Error(
            `APK versionCode=${actualCode}, ожидался ${expectedCode}. ` +
            `Для Android-отката versionCode обязан быть заморожен ` +
            `(bundle.android.versionCode в tauri.android.conf.json).`,
        );
    }
    if (version && actualName !== version) {
        throw new Error(`APK versionName=${actualName}, ожидался ${version} (версия релиза)`);
    }

    const permissions = run(cfg, aapt2, ['dump', 'permissions', apkPath], { capture: true });
    if (!/REQUEST_INSTALL_PACKAGES/.test(permissions)) {
        throw new Error(
            'в APK нет android.permission.REQUEST_INSTALL_PACKAGES — ' +
            'системный установщик не откроется (проверьте scripts/stage-android-assets.cjs)',
        );
    }

    console.log(
        `[android] APK проверен: versionName=${actualName}, versionCode=${actualCode}, ` +
        `REQUEST_INSTALL_PACKAGES есть`,
    );
    return { versionCode: actualCode, versionName: actualName };
}

/**
 * Подписать APK: zipalign (обязательно ДО apksigner — иначе подпись
 * инвалидируется выравниванием) -> apksigner sign.
 *
 * @returns {string} путь к подписанному APK
 */
function signApk(cfg, unsignedPath, outPath) {
    const a = cfg.android;
    if (!a || !a.keystore) {
        throw new Error(
            'в .build-config.json нет секции android.keystore — нечем подписывать APK. ' +
            'Подпись обязана совпадать с установленной копией, иначе Android откажет в обновлении.',
        );
    }
    if (!fs.existsSync(a.keystore)) {
        throw new Error(`keystore не найден: ${a.keystore}`);
    }
    const buildTools = findBuildTools(a.sdkDir);
    const zipalign = toolPath(buildTools, 'zipalign');
    const apksigner = toolPath(buildTools, 'apksigner');

    const alignedPath = outPath.replace(/\.apk$/, '.aligned.apk');
    run(cfg, zipalign, ['-f', '-p', '4', unsignedPath, alignedPath], { echo: true });
    if (!fs.existsSync(alignedPath)) {
        throw new Error(`zipalign не создал ${alignedPath}`);
    }

    const signArgs = [
        'sign',
        '--ks', a.keystore,
        '--ks-pass', `pass:${a.storePass || 'android'}`,
        '--key-pass', `pass:${a.keyPass || a.storePass || 'android'}`,
    ];
    if (a.keyAlias) signArgs.push('--ks-key-alias', a.keyAlias);
    signArgs.push('--out', outPath, alignedPath);
    run(cfg, apksigner, signArgs, { echo: true });

    if (!fs.existsSync(outPath)) {
        throw new Error(`apksigner не создал ${outPath}`);
    }
    // Проверка фактом: apksigner verify. Неподписанный/битый APK наружу не уходит.
    run(cfg, apksigner, ['verify', '--print-certs', outPath], { echo: true });

    try { fs.unlinkSync(alignedPath); } catch (e) {}
    return outPath;
}

/**
 * Собрать APK через проектный канонический вход (`scripts/android-build.cjs`).
 *
 * Скрипт проекта — SSOT Android-сборки: он ставит GATEWAY_HOST_VERSION и
 * fail-closed проверяет версию встроенного шлюза в собранном .so. Вызывать
 * `tauri android build` напрямую из тулкита нельзя — это уже давало APK со
 * старым шлюзом (инцидент 03.12.2026, описано в самом скрипте проекта).
 */
function buildApk(cfg) {
    const a = cfg.android;
    const script = path.resolve(cfg.projectRoot, a.buildScript || 'scripts/android-build.cjs');
    if (!fs.existsSync(script)) {
        throw new Error(`скрипт сборки APK не найден: ${script}`);
    }
    const target = a.target || 'aarch64';
    const passthrough = ['--apk', 'true', '--aab', 'false', '--target', target];
    // Запускаем node-скрипт, а не сам скрипт: на Windows .cjs не исполняемый.
    run(cfg, process.execPath, [script, ...passthrough], { echo: true });
}

/**
 * Собрать и подписать APK — БЕЗ сети.
 *
 * Вызывается ДО `gh release create`: если Android-сборка упала, релиз ещё не
 * создан и повторный запуск release.bat легален. Обратный порядок (создать
 * релиз -> упасть на APK) оставил бы тег без ассета, а такой релиз гард
 * `assertNotAlreadyPartiallyPublished` не даст перезапустить.
 *
 * @returns {{apk: string, assetName: string}|null}
 *   null — проект не настроен на Android (секция android отсутствует/выключена).
 */
function prepareAndroidApk(cfg, version) {
    const a = cfg.android;
    if (!a || !a.enabled) {
        console.log('[android] секция android отсутствует/выключена — APK не собирается');
        return null;
    }

    console.log('\n=== android (APK) ===');
    buildApk(cfg);

    const unsigned = findUnsignedApk(cfg.projectRoot);
    if (!unsigned) {
        throw new Error(
            `собранный APK не найден в ${apkOutputDir(cfg.projectRoot)} — ` +
            'сборка прошла, но артефакт не на месте (проверьте --apk true --target aarch64)',
        );
    }

    const assetName = apkAssetName(cfg.productName || cfg.appExe, version);
    const outDir = path.join(cfg.projectRoot, 'temp', 'release');
    fs.mkdirSync(outDir, { recursive: true });
    const signedPath = path.join(outDir, assetName);

    signApk(cfg, unsigned, signedPath);
    verifyApk(cfg, signedPath, { version });

    const sizeMb = (fs.statSync(signedPath).size / (1024 * 1024)).toFixed(1);
    console.log(`[android] APK собран и подписан: ${assetName} (${sizeMb} MB)`);
    return { apk: signedPath, assetName };
}

/**
 * Запись android-платформы в latest.json.
 *
 * signature пустая осознанно: подпись APK проверяет ОС при установке. Отдельный
 * шаг от загрузки ассета — манифест пишется ПОСЛЕ успешного `gh release create`,
 * иначе latest.json ссылался бы на неопубликованный файл.
 */
function publishAndroidManifest(cfg, { version, assetName, notes }) {
    if (!cfg.android || !cfg.android.enabled) return null;
    return upsertPlatform(cfg, {
        version,
        platform: ANDROID_AARCH64,
        fileName: assetName,
        signature: '',
        notes: notes || `${cfg.productName || cfg.appExe} ${version}`,
    });
}

module.exports = {
    apkAssetName,
    apkOutputDir,
    findUnsignedApk,
    findBuildTools,
    toolPath,
    readAndroidConfig,
    expectedVersionCode,
    verifyApk,
    signApk,
    buildApk,
    prepareAndroidApk,
    publishAndroidManifest,
};
