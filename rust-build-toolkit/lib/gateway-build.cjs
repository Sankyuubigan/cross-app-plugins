// Сборка cloud-routers-gateway как опциональной части конвейера проекта.
//
// Включается ТОЛЬКО наличием `gatewayWorkspaceDir` в .build-config.json:
// проект без плагина cloud-routers не знает о этом модуле и не меняет
// своё поведение (тот же opt-in паттерн, что versionedResources / vcRedist).
//
// SSOT версии хоста — readVersion(cfg) ПОСЛЕ bumpVersion в prep(). Мы не
// переписываем Cargo.toml gateway: версия computed самим крейтом в build.rs
// как <GATEWAY_HOST_VERSION>+<hash исходников>. Прямая release-сборка без
// toolkit запрещена на уровне crates/gateway/build.rs (падает, а не выпускает
// бинарь с фиктивной базой `dev`).

const fs = require('fs');
const path = require('path');
const { run: sh } = require('./run.cjs');

// cargo metadata — единственный источник target_directory (учитывает
// CARGO_TARGET_DIR и общий target-dir машины, 16.11.2026).
function gatewayTargetDir(cfg, workspaceDir) {
    const out = sh(cfg, 'cargo', [
        'metadata', '--manifest-path', path.join(workspaceDir, 'Cargo.toml'),
        '--no-deps', '--format-version', '1',
    ], { capture: true, cwd: workspaceDir });
    const meta = JSON.parse(out);
    if (!meta || !meta.target_directory) {
        throw new Error(`cargo metadata did not report target_directory for ${workspaceDir}`);
    }
    return meta.target_directory;
}

// hostBase — версия хота YY.M.P, уже посчитанная prep(). env передаётся
// Dockerfile-совместимо: process.env копируется ВСЕМ дочерним процессам,
// поэтому build.rs gateway видит его без дополнительных аргументов.
function buildGateway(cfg, hostBase) {
    const workspaceDir = cfg.gatewayWorkspaceDir;
    if (!workspaceDir) return null;

    if (!fs.existsSync(path.join(workspaceDir, 'Cargo.toml'))) {
        throw new Error(`gatewayWorkspaceDir не содержит Cargo.toml: ${workspaceDir}`);
    }

    const crateDir = cfg.gatewayCrateDir
        ? (fs.existsSync(path.join(cfg.gatewayCrateDir, 'Cargo.toml')) ? cfg.gatewayCrateDir : null)
        : path.join(workspaceDir, 'plugin-cloud-routers', 'crates', 'gateway');
    if (!crateDir || !fs.existsSync(path.join(crateDir, 'Cargo.toml'))) {
        throw new Error(`gateway crate Cargo.toml не найден: ${crateDir || cfg.gatewayCrateDir}`);
    }

    const env = { ...process.env, GATEWAY_HOST_VERSION: hostBase };
    console.log(`\n[gateway] build (host-base=${hostBase})`);
    sh(cfg, 'cargo', [
        'build', '--manifest-path', path.join(workspaceDir, 'Cargo.toml'),
        '-p', 'cloud-routers-gateway', '--release',
    ], { echo: true, cwd: workspaceDir, env });

    const targetDir = gatewayTargetDir(cfg, workspaceDir);
    const src = path.join(targetDir, 'release', 'cloud-routers-gateway.exe');
    if (!fs.existsSync(src)) {
        throw new Error(`Gateway binary not found after build: ${src}`);
    }

    const destDir = path.join(cfg.projectRoot, 'src-tauri', 'resources');
    fs.mkdirSync(destDir, { recursive: true });
    const dest = path.join(destDir, 'cloud-routers-gateway.exe');
    fs.copyFileSync(src, dest);
    console.log(`[gateway] copied to ${dest}`);
    return dest;
}

// Команда `gateway`: пересобрать только бинарь шлюза под ТЕКУЩИЙ релиз хоста.
// Версия читается, но не бампается — это не новый релиз, а обновление бинаря
// внутри уже существующей версии. Ручного пути (`build-gateway.bat`) больше нет:
// единственный вход — тулкит, он же SSOT версии.
function buildGatewayOnly(cfg) {
    if (!cfg.gatewayWorkspaceDir) {
        throw new Error(
            'gatewayWorkspaceDir не задан в .build-config.json — проект не собирает шлюз'
        );
    }
    const { readVersion } = require('./version.cjs');
    const hostBase = readVersion(cfg);
    console.log(`[gateway] host version ${hostBase} (без bump)`);
    return buildGateway(cfg, hostBase);
}

module.exports = { buildGateway, buildGatewayOnly };
