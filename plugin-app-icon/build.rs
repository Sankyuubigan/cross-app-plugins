const COMMANDS: &[&str] = &["app_icon_list", "app_icon_get", "app_icon_set"];

fn main() {
    tauri_plugin::Builder::new(COMMANDS)
        .global_api_script_path("./api-iife.js")
        .android_path("android")
        .build();
}
