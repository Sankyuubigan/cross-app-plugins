//! Проверка портов на стороне демона (исключения платформы).

use proxy_channels_core::channels::{Registry, COMBO};
use proxy_channels_core::ports;

/// Порт combo проверяется общей таблицей зарезервированных портов
/// (значение 7904 по умолчанию разрешено).
pub fn validate_daemon_port(reg: &Registry, id: &str, port: u16) -> Result<(), String> {
    if reg.kind_of(id).as_deref() == Some(COMBO) {
        ports::is_reserved_port(port, false)?;
        for (other, inst) in &reg.instances {
            if other == id {
                continue;
            }
            if inst.get("port").and_then(|v| v.as_u64()) == Some(port as u64) {
                return Err(format!("порт {} уже занят каналом «{}»", port, other));
            }
        }
        return Ok(());
    }
    reg.validate_port(id, port)
}
