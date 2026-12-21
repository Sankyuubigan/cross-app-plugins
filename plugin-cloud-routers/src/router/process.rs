//! Процессный тулкит шлюза: порты, pid-ы, остановка дерева процессов.
//!
//! Node-часть (запуск `node.exe`, `server.json`, зеркало `server.log`) выпилена
//! вместе с 9Router 21.12.2026. Здесь осталось только то, чем пользуется
//! нативный шлюз (`gateway_process`, `gateway_supervisor`): проверка порта,
//! ожидание закрытия, сверка exe по pid и `taskkill` дерева.

use std::net::TcpStream;
use std::path::Path;
use std::time::{Duration, Instant};

/// Бюджет верификации остановки: тот же, что был у сильного пути (`stop_and_wait`
/// в `installer.rs`). Единый для кнопки и установки — два разных таймаута на одно
/// действие были нарушением SSOT.
pub const STOP_WAIT: Duration = Duration::from_secs(5);

/// Итог попытки убить процесс.
///
/// Раньше вывод `taskkill` выбрасывался (`let _ = kill.output()`), и причина отказа
/// вида «kill вызван, порт не закрылся» была неустановима в принципе. Теперь
/// результат возвращается и логируется — молчаливый отказ невозможен конструктивно.
#[derive(Debug, Clone)]
pub struct KillReport {
    pub pid: u32,
    pub succeeded: bool,
    pub detail: String,
}






fn truncate_detail(s: &str, max_chars: usize) -> String {
    let t = s.trim();
    if t.chars().count() <= max_chars {
        return t.to_string();
    }
    let skip = t.chars().count() - max_chars;
    format!("…{}", t.chars().skip(skip).collect::<String>())
}

/// Декодировать stdout/stderr **внешней консольной программы** (SSOT для всех
/// мест вставки такого вывода в журналы).
///
/// Windows-консольные утилиты (`taskkill`, `powershell`) пишут локализованные
/// сообщения в OEM-кодировке (для ru-RU — CP866). Прежний
/// `String::from_utf8_lossy` оставлял CP866-байты как есть: лог (UTF-8)
/// превращался в кракозябры, и «причина отказа» становилась нечитаемой
/// (proof 22.10.26: строки «taskkill pid …: отказ …: �訡�� …» в last_logs.txt).
/// Для не-Windows обычный UTF-8-lossy остаётся.
fn console_lossy(bytes: &[u8]) -> String {
    #[cfg(windows)]
    {
        encoding_rs::IBM866.decode(bytes).0.into_owned()
    }
    #[cfg(not(windows))]
    {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

#[cfg(windows)]
pub fn kill_pid_tree(pid: u32) -> KillReport {
    let mut kill = std::process::Command::new("taskkill");
    kill.args(["/F", "/T", "/PID", &pid.to_string()]);
    {
        use std::os::windows::process::CommandExt;
        kill.creation_flags(0x08000000);
    }
    match kill.output() {
        Ok(out) => {
            let rep = KillReport {
                pid,
                succeeded: out.status.success(),
                detail: truncate_detail(
                    &format!(
                        "{} {}",
                        console_lossy(&out.stdout),
                        console_lossy(&out.stderr)
                    ),
                    500,
                ),
            };
            if rep.succeeded {
                log::info!("taskkill pid {}: успех {}", pid, rep.detail);
            } else {
                log::warn!(
                    "taskkill pid {}: отказ ({}): {}",
                    pid,
                    out.status,
                    rep.detail
                );
            }
            rep
        }
        Err(e) => {
            log::warn!("taskkill pid {}: не запустился: {}", pid, e);
            KillReport {
                pid,
                succeeded: false,
                detail: e.to_string(),
            }
        }
    }
}

#[cfg(not(windows))]
pub fn kill_pid_tree(pid: u32) -> KillReport {
    let _ = std::process::Command::new("pkill")
        .args(["-P", &pid.to_string()])
        .output();
    match std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .output()
    {
        Ok(out) => {
            let rep = KillReport {
                pid,
                succeeded: out.status.success(),
                detail: truncate_detail(
                    &format!(
                        "{} {}",
                        console_lossy(&out.stdout),
                        console_lossy(&out.stderr)
                    ),
                    500,
                ),
            };
            if !rep.succeeded {
                log::warn!("kill -9 pid {}: отказ: {}", pid, rep.detail);
            }
            rep
        }
        Err(e) => KillReport {
            pid,
            succeeded: false,
            detail: e.to_string(),
        },
    }
}

pub fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(windows)]
    {
        port_owner::exe_path(pid).is_some()
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
        false
    }
}

pub fn port_open(port: u16, timeout: Duration) -> bool {
    let addr: std::net::SocketAddr = match format!("127.0.0.1:{}", port).parse() {
        Ok(a) => a,
        Err(_) => return false,
    };
    TcpStream::connect_timeout(&addr, timeout).is_ok()
}

fn decode_local_port(value: u32) -> u16 {
    u16::from_be(value as u16)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GatewayState {
    NotListening,
    OursRunning,
    ForeignOccupant(u32),
}


#[cfg(windows)]
pub(crate) fn listener_pid(port: u16) -> Option<u32> {
    port_owner::listening_pid(port)
}

#[cfg(not(windows))]
pub(crate) fn listener_pid(_port: u16) -> Option<u32> {
    None
}

#[cfg(windows)]
pub fn process_exe_matches(pid: u32, ours: &Path) -> bool {
    let Some(p) = port_owner::exe_path(pid) else {
        return false;
    };
    let ours_norm = port_owner::normalize(ours.to_string_lossy().as_ref());
    port_owner::normalize(&p).eq_ignore_ascii_case(&ours_norm)
}

#[cfg(not(windows))]
pub fn process_exe_matches(_pid: u32, _ours: &Path) -> bool {
    false
}

pub fn wait_port(port: u16, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if port_open(port, Duration::from_millis(300)) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    false
}




pub fn wait_port_closed(port: u16, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !port_open(port, Duration::from_millis(200)) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    false
}







#[cfg(windows)]
mod port_owner {
    #![allow(non_camel_case_types, dead_code)]

    use super::decode_local_port;
    use std::ffi::c_void;

    type DWORD = u32;
    type HANDLE = *mut c_void;

    const AF_INET: u32 = 2;
    const TCP_TABLE_OWNER_PID_LISTENER: u32 = 3;
    const NO_ERROR: u32 = 0;
    const MIB_TCP_STATE_LISTEN: u32 = 2;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MibTcpRowOwnerPid {
        state: u32,
        local_addr: u32,
        local_port: u32,
        remote_addr: u32,
        remote_port: u32,
        owning_pid: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MibTcpTableOwnerPid {
        num_entries: u32,
        table: [MibTcpRowOwnerPid; 1],
    }

    // GetExtendedTcpTable живёт в iphlpapi.dll. Без явного #[link] крейт
    // линковался только случайно (через windows-sys в хосте), а тестовый
    // бинарь падал с LNK2019.
    #[link(name = "iphlpapi")]
    extern "system" {
        fn GetExtendedTcpTable(
            p_tcp_table: *mut c_void,
            pdw_size: *mut DWORD,
            b_order: i32,
            ul_af: u32,
            table_class: u32,
            reserved: u32,
        ) -> u32;
        fn OpenProcess(dw_desired_access: u32, b_inherit_handle: i32, dw_process_id: u32)
            -> HANDLE;
        fn QueryFullProcessImageNameW(
            h_process: HANDLE,
            dw_flags: u32,
            lp_exe_name: *mut u16,
            lpdw_size: *mut u32,
        ) -> i32;
        fn CloseHandle(h_object: HANDLE) -> i32;
    }

    pub fn listening_pid(port: u16) -> Option<u32> {
        let mut size: u32 = 0;
        let _ = unsafe {
            GetExtendedTcpTable(
                std::ptr::null_mut(),
                &mut size,
                0,
                AF_INET,
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        if size == 0 {
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        let rc = unsafe {
            GetExtendedTcpTable(
                buf.as_mut_ptr() as *mut c_void,
                &mut size,
                0,
                AF_INET,
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        if rc != NO_ERROR {
            return None;
        }
        let table = unsafe { &*(buf.as_ptr() as *const MibTcpTableOwnerPid) };
        if table.num_entries == 0 {
            return None;
        }
        let rows =
            unsafe { std::slice::from_raw_parts(table.table.as_ptr(), table.num_entries as usize) };
        for row in rows {
            if row.state == MIB_TCP_STATE_LISTEN && decode_local_port(row.local_port) == port {
                return Some(row.owning_pid);
            }
        }
        None
    }

    pub fn exe_path(pid: u32) -> Option<String> {
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            return None;
        }
        let mut buf = [0u16; 32768];
        let mut size = buf.len() as u32;
        let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut size) };
        unsafe { CloseHandle(handle) };
        if ok == 0 || size == 0 {
            return None;
        }
        Some(String::from_utf16_lossy(&buf[..size as usize]))
    }

    pub fn normalize(p: &str) -> String {
        p.replace('/', "\\").trim_end_matches('\0').to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_local_port_decodes_network_byte_order() {
        assert_eq!(decode_local_port(20_128), 0xA04E);
        assert_ne!(decode_local_port(20_128), 20_128);
    }

    /// CP866-байты «Ошибка: Отказано в доступе.» (вывод taskkill по-русски)
    /// декодируются читаемо, а не остаются кракозябрами UTF-8-lossy.
    /// Proof 22.10.26: старый `from_utf8_lossy` давал «�訡��: ...» в last_logs.txt.
    #[test]
    fn console_lossy_decodes_cp866_taskkill_error_readably() {
        // «Ошибка: Не удалось завершить процесс ... Причина: Отказано в доступе.»
        // «Ошибка: » (О=0x8E, ш=0xE8, и=0xA8, б=0xA1, к=0xAA, а=0xA0)
        let cp866: &[u8] = &[0x8E, 0xE8, 0xA8, 0xA1, 0xAA, 0xA0, 0x3A, 0x20];
        let decoded = console_lossy(cp866);
        assert!(decoded.starts_with("Ошибка:"), "получено: {:?}", decoded);
        // На Windows байты всегда трактуются как CP866 (консольная OEM-страница),
        // поэтому сквозной UTF-8 там не ожидается; проверяем его только для
        // не-Windows ветки (там функция — from_utf8_lossy).
        if !cfg!(windows) {
            let utf8 = "шлюз остановлен ✔";
            assert_eq!(console_lossy(utf8.as_bytes()), utf8);
        }
    }



    #[test]
    fn kill_pid_tree_reports_failure_for_bogus_pid() {
        // Заведомо мёртвый pid: убивать нечего, отчёт обязан честно сказать «отказ».
        // Именно потеря этого отчёта (`let _ =`) делала причину инцидента 16.10.26
        // неустановимой. Текст не проверяем — он зависит от локали ОС.
        let rep = kill_pid_tree(u32::MAX - 7);
        assert_eq!(rep.pid, u32::MAX - 7);
        assert!(
            !rep.succeeded,
            "kill несуществующего pid обязан вернуть отказ"
        );
        assert!(!rep.detail.is_empty(), "у отказа обязана быть причина");
    }




}
