// Фикстура M7: build.rs знает ОДНУ команду, а generate_handler! в lib.rs — две.
// Аудит обязан показать расхождение (set_api_key отсутствует здесь).
const COMMANDS: &[&str] = &["install_or_update"];

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let _ = COMMANDS;
}