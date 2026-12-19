// Сборка бинаря шлюза — только через rust-build-toolkit.
//
// Toolkit — SSOT версии хоста: читает её из tauri.conf.json/Cargo.toml проекта
// (lib/version.cjs → readVersion) и передаёт сюда как GATEWAY_HOST_VERSION
// (lib/gateway-build.cjs). Прямой `cargo build --release` дал бы бинарь с
// фиктивной базой `dev`, неотличимой в панели от релиза (баг 19.12.2026:
// установился vdev+4a521be2). Поэтому release-сборка без env падает здесь —
// на этапе сборки, а не врёт пользователю в UI.
//
// debug-сборка без env разрешена: она никогда не предлагается как обновление
// (gateway_installer отбрасывает profile == "debug" и не сканирует target/debug).

fn main() {
    println!("cargo:rerun-if-env-changed=GATEWAY_HOST_VERSION");

    // PROFILE выставляет cargo: "debug" для dev-профиля, "release" для --release,
    // имя профиля для кастомных. Без версии хоста допустим только debug.
    let profile = std::env::var("PROFILE").unwrap_or_default();
    if profile == "debug" {
        return;
    }

    let base = std::env::var("GATEWAY_HOST_VERSION").unwrap_or_default();
    let base = base.trim();
    if base.is_empty() {
        panic!(
            "cloud-routers-gateway: GATEWAY_HOST_VERSION не задан.\n\
             Release-бинарь шлюза собирается только через rust-build-toolkit:\n\
             \x20   node rust-build-toolkit/cli.cjs gateway --project <хост>\n\
             \x20 или штатным build.bat хоста (toolkit вызывает шлюз из prep()).\n\
             Toolkit передаёт версию хоста; прямой `cargo build --release` дал бы\n\
             фиктивную базу `dev`, которую нельзя отличить от релиза."
        );
    }
    let first = base.chars().next().unwrap_or(' ');
    if !first.is_ascii_digit() || base.contains('+') {
        panic!(
            "cloud-routers-gateway: GATEWAY_HOST_VERSION = {:?} не похож на версию \
             хоста (ожидается YY.M.P, например 26.12.7).",
            base
        );
    }
}
