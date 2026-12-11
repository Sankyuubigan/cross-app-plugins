const COMMANDS: &[&str] = &[
    "get_last_logs_path",
    "get_log_file_path",
    "read_log_tail",
    "log_frontend_event",
    "track_event",
    "track_error",
    "dump_frontend_error",
    "set_reporting_enabled",
    "save_logs_file",
    "share_logs_file",
    "share_text_file",
    "logs_share_supported",
];

fn main() {
    tauri_plugin::Builder::new(COMMANDS)
        .global_api_script_path("./api-iife.js")
        .build();
}
