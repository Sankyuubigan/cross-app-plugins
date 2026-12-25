//! Psiphon-канал: чистая сборка/проверка mihomo-конфига с socks-outbound к
//! sidecar aether. Цепочка: mihomo mixed-port (вход) → PSIPHON socks5
//! 127.0.0.1:10818 (aether) → upstream listener 7901 (proxy: WARP) → WARP
//! masque outbound. Живой aether/Job Object живут в daemon (Windows-специфика),
//! здесь — только текст конфига и константы портов.

use crate::warp_core::WarpAccount;

/// Внутренний listener mihomo (→ WARP masque outbound): через него aether
/// ходит в интернет.
pub const LISTENER_PORT: u16 = 7901;
/// Локальный socks5 aether — сюда mihomo PSIPHON-outbound суёт трафик юзера.
pub const SOCKS_PORT: u16 = 10818;
/// Aether-регион — константа v1.
pub const REGION: &str = "DE";
/// Ожидание готовности socks-порта aether при старте канала.
pub const READY_TIMEOUT_SECS: u64 = 40;

/// Bootstrap-порты (регистрация AWG через aether): не пересекаются с боевыми.
pub const BOOT_LISTEN_PORT: u16 = 7910;
pub const BOOT_API_PORT: u16 = 9110;
pub const BOOT_LISTENER_PORT: u16 = 7911;
pub const BOOT_SOCKS_PORT: u16 = 10819;

const TEMPLATE: &str = include_str!("../defaults/psiphon_template.yaml");

/// Сборка psiphon-конфига из шаблона: `psiphon_out=true` — боевой канал
/// (+socks5-outbound PSIPHON), `false` — bootstrap (без PSIPHON-outbound).
pub fn build_psiphon_yaml(
    acct: &WarpAccount,
    listen: u16,
    api: u16,
    listener: u16,
    psiphon_out: bool,
) -> String {
    let psiphon_block = if psiphon_out {
        format!(
            "- name: \"PSIPHON\"\n    type: socks5\n    server: 127.0.0.1\n    port: {}\n    udp: false",
            SOCKS_PORT
        )
    } else {
        String::new()
    };
    let mut out = TEMPLATE
        .replace("__LISTEN_PORT__", &listen.to_string())
        .replace("__API_PORT__", &api.to_string())
        .replace("__LISTENER_PORT__", &listener.to_string())
        .replace("__SERVER__", &acct.server)
        .replace("__PRIVATE_KEY__", &acct.private_key)
        .replace("__PUBLIC_KEY__", &acct.peer_public_key)
        .replace("__IP__", &acct.ip)
        .replace("__PSIPHON_OUT__", &psiphon_block);
    // Учётка без ipv6: строку `ipv6: __IPV6__` удаляем целиком — пустой
    // плейсхолдер стал бы yaml-null, mihomo падает на парсинге.
    if acct.ipv6.trim().is_empty() {
        out = out
            .lines()
            .filter(|l| !l.contains("__IPV6__"))
            .collect::<Vec<_>>()
            .join("\n");
        out.push('\n');
    } else {
        out = out.replace("__IPV6__", &acct.ipv6);
    }
    out
}

/// Чистый bootstrap-конфиг (регистрация AWG через aether; порты 7910/9110/7911).
pub fn build_bootstrap_yaml(acct: &WarpAccount) -> String {
    build_psiphon_yaml(
        acct,
        BOOT_LISTEN_PORT,
        BOOT_API_PORT,
        BOOT_LISTENER_PORT,
        false,
    )
}

/// Финальные правила боевого Psiphon-канала: trace гарда и входящий трафик
/// собственному PSIPHON-outbound. Bootstrap (DIRECT) сюда не идёт.
pub fn apply_psiphon_rules(text: String) -> Result<String, String> {
    let mut lines: Vec<String> = text.lines().map(|l| l.to_string()).collect();
    let Some(ri) = lines.iter().position(|l| l.trim() == "rules:") else {
        return Err(String::from("Шаблон psiphon: не найдена секция rules"));
    };
    lines.truncate(ri);
    lines.push(String::from("rules:"));
    lines.push(String::from("  - DOMAIN,www.cloudflare.com,PSIPHON"));
    lines.push(String::from("  - MATCH,PSIPHON"));
    Ok(lines.join("\n") + "\n")
}

/// Полный боевой профиль: шаблон + PSIPHON-outbound + правила.
pub fn render_psiphon_profile(
    acct: &WarpAccount,
    listen: u16,
    api: u16,
    listener: u16,
) -> Result<String, String> {
    apply_psiphon_rules(build_psiphon_yaml(acct, listen, api, listener, true))
}

/// Текстовый гейт перед стартом mihomo: порты SSOT, masque + socks5-outbound
/// + listener на месте, плейсхолдеров нет. Комментарии отрезаются до проверки
/// `__` (дока шаблона содержит `__...__` — инцидент 22.11.26).
pub fn check_psiphon_text(display: &str, text: &str, expected_listen: u16) -> Result<(), String> {
    let code = text
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n");
    if !code.contains(&format!("mixed-port: {}", expected_listen)) {
        return Err(format!(
            "{}: ожидался mixed-port: {} — файл не тот?",
            display, expected_listen
        ));
    }
    for marker in ["type: masque", "type: socks5", "listeners:", "proxy: WARP"] {
        if !code.contains(marker) {
            return Err(format!(
                "{}: нет маркера «{}» — конфиг не psiphon-профиля",
                display, marker
            ));
        }
    }
    if code.contains("__") {
        return Err(format!(
            "{}: остались плейсхолдеры — учётка подставилась не полностью",
            display
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_account(server: &str, ipv6: &str) -> WarpAccount {
        WarpAccount {
            private_key: "qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqq=".into(),
            peer_public_key: "bmXOC+F1FxEMF9dyiK2H5/1SUtzH0JuVo51h2wPfgyo=".into(),
            server: server.into(),
            ip: "172.16.0.2".into(),
            ipv6: ipv6.into(),
            device_id: "fixture".into(),
            token: "fixture-token".into(),
            source: "register".into(),
        }
    }

    fn assemble(server: &str) -> String {
        render_psiphon_profile(&fixture_account(server, "2606:4700:1800::1"), 7897, 9097, LISTENER_PORT)
            .expect("реальный PSIPHON-шаблон должен собираться")
    }

    #[test]
    fn runtime_rules_keep_trace_and_own_outbound() {
        let text = assemble("203.0.113.7");
        assert!(text.contains("  - DOMAIN,www.cloudflare.com,PSIPHON"));
        assert!(text.contains("  - MATCH,PSIPHON"));
        assert!(!text.contains("  - MATCH,DIRECT"));
        assert!(text.contains("type: socks5"));
    }

    #[test]
    fn runtime_rules_require_rules_section_and_leave_bootstrap_alone() {
        let err = apply_psiphon_rules(String::from("mixed-port: 7897\n")).unwrap_err();
        assert!(err.contains("rules"));
        let bootstrap = build_bootstrap_yaml(&fixture_account("203.0.113.7", ""));
        assert!(bootstrap.contains("  - MATCH,DIRECT"));
        assert!(!bootstrap.contains("  - MATCH,PSIPHON"));
        assert!(!bootstrap.contains("type: socks5"));
        // ipv6 пустой — proxy-строка с плейсхолдером удалена целиком
        // (глобальный `ipv6: false` шаблона при этом остаётся).
        assert!(!bootstrap.contains("__IPV6__"));
        assert!(!bootstrap.lines().any(|l| l.trim() == "ipv6:"));
    }

    #[test]
    fn check_psiphon_text_template_comment_does_not_fail() {
        let text = assemble("203.0.113.7");
        check_psiphon_text("тест", &text, 7897).expect("дока-комментарии не должны валить проверку");
    }

    #[test]
    fn check_psiphon_text_catches_real_placeholder() {
        let text = assemble("__SERVER__");
        let err = check_psiphon_text("тест", &text, 7897).unwrap_err();
        assert!(err.contains("плейсхолдеры"), "{}", err);
    }

    #[test]
    fn check_psiphon_text_missing_marker_and_wrong_port() {
        let text = assemble("203.0.113.7").replace("type: masque", "type: foo");
        let err = check_psiphon_text("тест", &text, 7897).unwrap_err();
        assert!(err.contains("type: masque"), "{}", err);
        let ok = assemble("203.0.113.7");
        let err = check_psiphon_text("тест", &ok, 7898).unwrap_err();
        assert!(err.contains("mixed-port: 7898"), "{}", err);
    }
}
