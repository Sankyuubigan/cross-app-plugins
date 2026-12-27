const COMMANDS: &[&str] = &[
    "get_status",
    "start",
    "stop",
    "open_dashboard",
    "channels_list",
    "channel_import_profile",
    "channel_enable_mobile",
    "channel_delete_mobile",
    "channel_set_byedpi_profile",
    "profile_import_uri",
    "profile_import_file_b64",
    "vpn_get_state",
    "vpn_start",
    "vpn_stop",
    "installed_apps_list",
    "request_battery_exemption",
    "mobile_autostart_set",
    "logs_tail",
    "logs_clear",
];

fn main() {
    tauri_plugin::Builder::new(COMMANDS)
        .global_api_script_path("./api-iife.js")
        .android_path("android")
        .build();
}
