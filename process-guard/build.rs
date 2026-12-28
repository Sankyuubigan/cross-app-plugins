//! cfg-алиасы платформенного слоя (PRP 261128_0153, A3.2): `desktop` =
//! всё, что не Android/iOS. Босой `#[cfg(not(windows))]` на Android истинен
//! (cfg(unix)), поэтому ветки процессов пишутся либо явными
//! `all(unix, not(target_os="android"), not(target_os="ios"))`-гейтами,
//! либо этим алиасом — раскладка unix+android не соберётся.

fn main() {
    println!("cargo:rustc-check-cfg=cfg(desktop)");
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if os != "android" && os != "ios" {
        println!("cargo:rustc-cfg=desktop");
    }
}
