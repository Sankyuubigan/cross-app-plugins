// Быстрый dev-профиль (25.12.2026).
//
// Проблема: проекты держат в Cargo.toml [profile.release] lto = true +
// codegen-units = 1 (максимум для релизного артефакта). Тулкит по историческим
// причинам собирает dev-билд и тесты через `--release`, поэтому каждая
// повседневная сборка платит минутами за fat LTO всего графа зависимостей
// (VibeBridge: 1082 пакета, ≥6 мин на сборку).
//
// Решение — НЕ менять Cargo.toml проектов: Cargo позволяет переопределить
// ключи профиля через env `CARGO_PROFILE_<PROFILE>_<KEY>` (проверено на
// cargo 1.98: `-C lto=off -C codegen-units=16` реально уходят в rustc).
// Тулкит выставляет эти env ТОЛЬКО дочернему процессу dev-сборки/тестов;
// installer и release профиль проекта не трогают — релизный бинарник
// собирается ровно так, как задано в Cargo.toml (SSOT).
//
// opt-level не переопределяем: меняется только «стоимость» оптимизации
// (LTO/параллелизм/инкрементальность), поведение и скорость бинаря близки.
// Отключается одна строка: "devFast": false в .build-config.json.

const DEV_FAST_ENV = {
    CARGO_PROFILE_RELEASE_LTO: 'off',
    CARGO_PROFILE_RELEASE_CODEGEN_UNITS: '16',
    CARGO_PROFILE_RELEASE_INCREMENTAL: 'true',
};

// env для дочернего процесса или null, если быстрый режим выключен.
// process.env сохраняется целиком — PATH/MSVC/и т.п. обязаны наследоваться.
function devFastEnv(cfg) {
    if (!cfg || cfg.devFast === false) return null;
    return { ...process.env, ...DEV_FAST_ENV };
}

function describeDevFast(fastEnv) {
    return fastEnv
        ? '[dev-fast] lto=off, codegen-units=16, incremental=true (выключить: "devFast": false)'
        : '[dev-fast] OFF — собираю с профилем из Cargo.toml';
}

module.exports = { devFastEnv, describeDevFast, DEV_FAST_ENV };
