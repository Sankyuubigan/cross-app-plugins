use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("android") {
        return;
    }
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let abi = match arch.as_str() {
        "aarch64" => "arm64-v8a",
        "arm" => "armeabi-v7a",
        "x86_64" => "x86_64",
        "x86" => "x86",
        other => panic!("unsupported android arch: {other}"),
    };
    let jnilibs = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../android/src/main/jniLibs")
        .join(abi);
    println!("cargo:rustc-link-search=native={}", jnilibs.display());
    println!("cargo:rustc-link-lib=dylib=mihomo");
    println!("cargo:rustc-link-lib=dylib=hev-socks5-tunnel");
    println!("cargo:rustc-link-arg=-Wl,-z,max-page-size=16384");
}
