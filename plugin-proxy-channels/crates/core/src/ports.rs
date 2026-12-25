//! Порт-карта и зарезервированные порты (SSOT для Windows и Android).

use std::net::TcpListener;

pub const PAC_PORT: u16 = 7896;

/// Служебные порты стенда/бутстрапа, которые нельзя занимать каналам.
pub const SERVICE_PORTS: [u16; 6] = [7910, 9110, 7911, 10819, 7920, 9120];

/// Прозрачные relay-listener'ы перехвата (слот 0..MAX_SLOTS-1).
pub const RELAY_PORT_BASE: u16 = 58000;
pub const MAX_SLOTS: u16 = 32;

/// Исходящий пул DPI-соединений (только Windows, но диапазон исключаем
/// одинаково, чтобы конфиг был переносимым между ОС).
pub const DPI_SRC_PORT_START: u16 = 40000;
pub const DPI_SRC_PORT_END: u16 = 40999;

pub fn relay_port_for_slot(slot: u16) -> u16 {
    RELAY_PORT_BASE + slot.min(MAX_SLOTS - 1)
}

/// Порты, зарезервированные за самой платформой/хостом.
pub fn is_reserved_port(port: u16, has_mihomo_api: bool) -> Result<(), String> {
    if port < 1024 {
        return Err(format!("порт {} занят системой (нужен ≥ 1024)", port));
    }
    if has_mihomo_api && port.saturating_add(1200) > 65000 {
        return Err(format!(
            "порт {} не подходит: API-порт {} за пределами диапазона",
            port,
            port.saturating_add(1200)
        ));
    }
    if port == PAC_PORT {
        return Err(format!("порт {} занят PAC-сервером", port));
    }
    if SERVICE_PORTS.contains(&port) {
        return Err(format!("порт {} зарезервирован служебным стендом/бутстрапом", port));
    }
    let first = relay_port_for_slot(0);
    let last = relay_port_for_slot(MAX_SLOTS - 1);
    if (first..=last).contains(&port) {
        return Err(format!(
            "порт {} относится к прозрачным relay-listener ({}-{})",
            port, first, last
        ));
    }
    if (DPI_SRC_PORT_START..=DPI_SRC_PORT_END).contains(&port) {
        return Err(format!(
            "порт {} занят исходящим DPI-пулом {}-{}; выбери другой listener",
            port, DPI_SRC_PORT_START, DPI_SRC_PORT_END
        ));
    }
    Ok(())
}

/// Занят ли loopback-порт прямо сейчас (без :0-fallback).
pub fn port_is_free(port: u16) -> bool {
    TcpListener::bind(("127.0.0.1", port)).is_ok()
}

/// Свободный эфемерный loopback-порт (Android Proxy-only, слой 2).
pub fn allocate_ephemeral_loopback() -> Result<u16, String> {
    let l = TcpListener::bind(("127.0.0.1", 0)).map_err(|e| format!("bind loopback:0: {}", e))?;
    let port = l.local_addr().map_err(|e| format!("local_addr: {}", e))?.port();
    drop(l);
    if port < 1024 {
        return Err(format!("эфемерный порт {} < 1024", port));
    }
    Ok(port)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_service_and_pac_ports_rejected() {
        assert!(is_reserved_port(PAC_PORT, false).is_err());
        for p in SERVICE_PORTS {
            assert!(is_reserved_port(p, false).is_err(), "порт {} должен быть зарезервирован", p);
        }
    }

    #[test]
    fn relay_and_dpi_source_ranges_rejected() {
        assert!(is_reserved_port(RELAY_PORT_BASE, false).is_err());
        assert!(is_reserved_port(relay_port_for_slot(MAX_SLOTS - 1), false).is_err());
        assert!(is_reserved_port(DPI_SRC_PORT_START, false).is_err());
        assert!(is_reserved_port(DPI_SRC_PORT_END, false).is_err());
    }

    #[test]
    fn normal_channel_ports_accepted() {
        assert!(is_reserved_port(7904, false).is_ok());
        assert!(is_reserved_port(7897, true).is_ok());
        assert!(is_reserved_port(1023, false).is_err());
        assert!(is_reserved_port(64000, true).is_err());
    }

    #[test]
    fn ephemeral_port_is_loopback_high() {
        let p = allocate_ephemeral_loopback().expect("allocate");
        assert!(p >= 1024);
        assert!(port_is_free(p));
    }
}
