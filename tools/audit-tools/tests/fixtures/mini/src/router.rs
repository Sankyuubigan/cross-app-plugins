//! Общие имена (`new`) — ловушка M3: ссылка должна быть разрешённой, не по совпадению имени.

pub struct RouterState {
    pub name: String,
}

pub fn new() -> RouterState {
    RouterState { name: String::new() }
}

pub fn set_app_data_dir_name(_name: &str) {}