const COMMANDS: &[&str] = &["get_status", "start", "stop", "open_dashboard"];

fn main() {
    tauri_plugin::Builder::new(COMMANDS)
        .global_api_script_path("./api-iife.js")
        .android_path("android")
        .build();
}
