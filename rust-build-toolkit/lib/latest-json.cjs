// Генерация latest.json ПОСЛЕ публикации релиза (правило §3.3: жёсткие проверки).
// Endpoint всегда raw.githubusercontent.com — статический файл, БЕЗ redirect'ов
// GitHub Releases (redirect ломает клиентский апдейтер).
//
// Формат совпадает с эталоном (King Orch):
//   platforms[platform] = { signature: <СОДЕРЖИМОЕ .sig>, url: <статический URL> }.
// signature — это содержимое сигнатуры, а НЕ имя файла (так его ждёт updater).
//
// МУЛЬТИ-ПЛАТФОРМА (04.12.2026): один релиз несёт установщик Windows И APK Android.
// Раньше файл писался с единственной записью `windows-x86_64` и ПЕРЕЗАПИСЫВАЛСЯ
// целиком — android-запись, добавленная вторым шагом, молча исчезала бы.
// Теперь запись платформы МЕРЖИТСЯ в существующий latest.json: каждая платформа
// обновляет только свой ключ. Ключи платформ — контракт Tauri v2
// (`windows-x86_64`, `android-aarch64`, …), а не свободная строка.

const fs = require('fs');
const path = require('path');
const { readVersion } = require('./version.cjs');
const { resolveTargetDir } = require('./config.cjs');

// Ключ платформы Tauri v2 для Android-сборки aarch64. Именно это значение ждёт
// апдейтеры (и наш хост, и сторонние): `android-aarch64`.
const ANDROID_AARCH64 = 'android-aarch64';
const WINDOWS_X86_64 = 'windows-x86_64';

// Жёсткие проверки §3.3:
//   - имя артефакта ОБЯЗАНО содержать версию;
//   - итоговый URL обязан содержать версию (и в теге, и в имени файла);
//   - требуется config.repo (иначе нельзя построить статический URL).
function assertVersioned(fileName, version, url) {
    if (!String(fileName).toLowerCase().includes(String(version).toLowerCase())) {
        throw new Error(`artifact name "${fileName}" does not contain version "${version}"`);
    }
    if (!url.includes(version)) {
        throw new Error(`latest.json URL missing version (${version}): ${url}`);
    }
}

/** Статический URL ассета релиза (raw-независимый: downloads идут с github.com). */
function releaseAssetUrl(repo, version, fileName) {
    return `https://github.com/${repo}/releases/download/v${version}/${fileName}`;
}

/**
 * Прочитать существующий latest.json (или пустой каркас).
 *
 * Битый/отсутствующий файл — не ошибка: релиз всё равно должен опубликоваться,
 * а платформа, которой там не было, просто добавится. Но чужие платформы из
 * валидного файла ОБЯЗАНЫ сохраниться — иначе Windows-клиенты перестанут
 * видеть обновления после Android-релиза.
 */
function readExisting(latestJsonPath) {
    try {
        const raw = fs.readFileSync(latestJsonPath, 'utf8');
        const parsed = JSON.parse(raw);
        if (parsed && typeof parsed === 'object' && parsed.platforms && typeof parsed.platforms === 'object') {
            return parsed;
        }
    } catch (e) {
        // Нет файла или он битый — начинаем с чистого каркаса.
    }
    return null;
}

/**
 * Записать/обновить запись одной платформы в latest.json.
 *
 * @param {object} cfg           конфиг проекта (repo, latestJsonPath)
 * @param {object} opts
 * @param {string} opts.version  версия релиза
 * @param {string} opts.platform ключ платформы Tauri v2
 * @param {string} opts.fileName имя ассета в релизе
 * @param {string} [opts.signature] содержимое .sig (пустая строка для Android:
 *                                  подпись APK проверяет сама ОС при установке)
 * @param {string} [opts.notes]
 */
function upsertPlatform(cfg, opts) {
    const { version, platform, fileName, signature = '', notes = '' } = opts;
    const repo = cfg.repo;
    if (!fileName) throw new Error('upsertPlatform: fileName is required');
    if (!platform) throw new Error('upsertPlatform: platform is required');
    if (!repo) throw new Error('repo not set in config; cannot build latest.json URL');

    const url = releaseAssetUrl(repo, version, fileName);
    assertVersioned(fileName, version, url);

    const existing = readExisting(cfg.latestJsonPath);
    const platforms = existing && existing.platforms ? { ...existing.platforms } : {};
    platforms[platform] = { signature, url };

    // Версия манифеста — версия ТЕКУЩЕГО релиза: клиент сравнивает её со своей.
    // Платформы, которых нет в этом релизе, остаются с URL прошлого тега —
    // это честнее, чем удалить запись (иначе их клиенты вообще ничего не увидят).
    const latest = {
        version,
        notes: notes || (existing && existing.notes) || '',
        pub_date: new Date().toISOString(),
        platforms,
    };

    fs.writeFileSync(cfg.latestJsonPath, JSON.stringify(latest, null, 2) + '\n', 'utf8');
    console.log(`latest.json: платформа ${platform} → ${fileName} (версия ${version})`);
    return latest;
}

/**
 * Windows-путь (обратная совместимость): сигнатура читается из bundle/nsis.
 * Делегирует в upsertPlatform — единая точка записи манифеста.
 */
function generateLatestJson(cfg, opts = {}) {
    const version = opts.version || readVersion(cfg);
    const exeFileName = opts.exeFileName;
    const platform = opts.platform || WINDOWS_X86_64;

    if (!exeFileName) throw new Error('generateLatestJson: exeFileName is required');
    if (!cfg.repo) throw new Error(`repo not set in config; cannot build latest.json URL`);

    const sigFile = `${exeFileName}.sig`;
    const localDir = path.join(resolveTargetDir(cfg), 'release', 'bundle', 'nsis');
    const localSig = path.join(localDir, sigFile);
    if (!fs.existsSync(localSig)) {
        throw new Error(`Signature "${sigFile}" is missing next to the installer (${localSig}). Unsigned release is forbidden.`);
    }
    const signature = fs.readFileSync(localSig, 'utf8').trim();

    return upsertPlatform(cfg, {
        version,
        platform,
        fileName: exeFileName,
        signature,
        notes: opts.notes || '',
    });
}

module.exports = {
    generateLatestJson,
    upsertPlatform,
    readExisting,
    releaseAssetUrl,
    ANDROID_AARCH64,
    WINDOWS_X86_64,
};
