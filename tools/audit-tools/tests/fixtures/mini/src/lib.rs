//! Мини-фикстура аудита: все ловушки ТЗ v2.1 в одном крейте.
//! Намеренно не компилируется (tauri-макрос без зависимости) — важен только разбор AST.

use log::info;

pub mod island_a;
pub mod island_b;
pub mod router;

#[cfg(test)]
#[path = "test_scratch.rs"]
mod test_scratch;

/// Tier 2 «С»: реестр скрытого роутера (нормализация "9router").
pub const HIDDEN_ROUTERS: &[&str] = &["9router"];

pub enum RouterKind {
    NineRouter,
    NodeBundle,
    Desktop,
}

/// OR-паттерн + wildcard `_` (удалять ветку можно только если ОБА варианта pruned;
/// `_` не удаляется никогда).
pub fn route(kind: RouterKind) -> &'static str {
    match kind {
        RouterKind::NineRouter | RouterKind::NodeBundle => "legacy",
        RouterKind::Desktop => "desktop",
        _ => "other",
    }
}

#[allow(dead_code)]
pub fn retired_helper() -> usize {
    42
}

/// Ловушка stub-детектора: Err только в `#[cfg(mobile)]`, desktop работает.
#[cfg(mobile)]
#[tauri::command]
pub fn install_or_update() -> Result<(), String> {
    Err("mobile: not supported".into())
}

#[cfg(not(mobile))]
#[tauri::command]
pub fn install_or_update() -> Result<(), String> {
    info!("desktop install");
    Ok(())
}

/// error-only stub: все ветки безусловно Err.
#[tauri::command]
pub fn set_api_key(_key: String) -> Result<(), String> {
    Err("stub".into())
}

/// empty no-op pub (как set_app_data_dir_name в plugin-cloud-routers).
pub fn set_app_data_dir_name(_name: &str) {}

/// shadowed const param (как kv_quant_* в api/chat.rs).
pub fn render_chat(kv_quant_keys: bool) {
    let _ = kv_quant_keys;
    let kv_quant_keys = false;
    let _ = kv_quant_keys;
}

/// Регистрация команд: build.rs знает только install_or_update (расхождение M7).
pub fn handler() {
    tauri::generate_handler![install_or_update, set_api_key];
}