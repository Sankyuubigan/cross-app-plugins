const COMMANDS: &[&str] = &[
    "get_status",
    "install_or_update",
    "ensure_started",
    "stop",
    "set_router_dir",
    "set_start_on_launch",
    "set_auto_update",
    "get_combos",
    "set_api_key",
    "open_dashboard",
    "chat_completion",
    "check_router_update",
    "list_gateway_versions",
    "rollback_gateway",
];

fn main() {
    tauri_plugin::Builder::new(COMMANDS)
        .global_api_script_path("./api-iife.js")
        .build();
}
