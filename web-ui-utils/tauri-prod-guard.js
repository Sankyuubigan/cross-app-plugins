// Fail-closed guard сборки Tauri-фронтенда: production-бинарник обязан
// встраивать `frontendDist`, а не открывать devUrl (обычно localhost:1420).
// Если release-сборка Tauri проходит без `tauri/custom-protocol`, Tauri
// компилирует dev-режим (`EmbeddedAssets::default()`) и окно показывает
// ERR_CONNECTION_REFUSED, когда Vite dev-сервер не запущен.
//
// Проверка вызывается из `vite.config.*` при `command === 'build'` — до того,
// как `tauri build` запустит cargo. Runtime-зависимостей нет, только Node fs.

import fs from 'node:fs';
import path from 'node:path';

function featuresSection(cargoText) {
  const out = [];
  let inside = false;
  for (const line of cargoText.split(/\r?\n/)) {
    if (/^\s*\[/.test(line)) {
      inside = /^\s*\[features\]\s*(#.*)?$/.test(line);
      continue;
    }
    if (inside) out.push(line);
  }
  return out.join('\n');
}

/**
 * Проверить, что проект Tauri не сможет собрать release-бинарник, который
 * грузит devUrl вместо встроенного фронтенда.
 *
 * @param {string} [projectRoot] Корень проекта (рядом лежит `src-tauri/`).
 * @returns {{ cargoPath: string, confPath: string, frontendDist: string }}
 */
export function assertTauriProdEmbedded(projectRoot = process.cwd()) {
  const root = path.resolve(projectRoot);
  const cargoPath = path.join(root, 'src-tauri', 'Cargo.toml');
  const confPath = path.join(root, 'src-tauri', 'tauri.conf.json');

  if (!fs.existsSync(cargoPath)) {
    throw new Error(`tauri-prod-guard: не найден ${cargoPath}`);
  }
  if (!fs.existsSync(confPath)) {
    throw new Error(`tauri-prod-guard: не найден ${confPath}`);
  }

  const features = featuresSection(fs.readFileSync(cargoPath, 'utf8'));
  if (!features) {
    throw new Error(
      'tauri-prod-guard: в src-tauri/Cargo.toml нет секции [features] — ' +
        'release-сборка через cargo build откроет devUrl localhost:1420',
    );
  }

  const defaultMatch = features.match(/^\s*default\s*=\s*\[([^\]]*)\]/m);
  if (!defaultMatch || !/["']custom-protocol["']/.test(defaultMatch[1])) {
    throw new Error(
      'tauri-prod-guard: в [features] должно быть default = ["custom-protocol"] — ' +
        'иначе plain cargo build --release соберёт dev-режим с localhost:1420',
    );
  }

  const protocolMatch = features.match(/^\s*custom-protocol\s*=\s*\[([^\]]*)\]/m);
  if (!protocolMatch || !/["']tauri\/custom-protocol["']/.test(protocolMatch[1])) {
    throw new Error(
      'tauri-prod-guard: в [features] должно быть ' +
        'custom-protocol = ["tauri/custom-protocol"]',
    );
  }

  let conf;
  try {
    conf = JSON.parse(fs.readFileSync(confPath, 'utf8'));
  } catch (e) {
    throw new Error(`tauri-prod-guard: tauri.conf.json не парсится: ${e.message}`);
  }
  const frontendDist = conf?.build?.frontendDist;
  if (typeof frontendDist !== 'string' || !frontendDist.trim()) {
    throw new Error(
      'tauri-prod-guard: в tauri.conf.json не задан build.frontendDist — ' +
        'встраивать в бинарник нечего',
    );
  }

  return { cargoPath, confPath, frontendDist };
}
