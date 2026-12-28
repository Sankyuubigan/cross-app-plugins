//! Общие утилиты жизненного цикла дочерних процессов движков (SSOT).
//!
//! Вынесено из `media-gen-core::engine::process_util` 17.11.2026: потребителей
//! стало двое (media-gen-core и mesh-gen-core) — по decision tree
//! `TOOL_ARCHITECTURE.md` это lib-крейт в корне воркспейса. Порт паттерна
//! llama-engine.
//!
//! `Child::kill()` на Windows завершает только прямого ребёнка — `taskkill
//! /F /T /PID` убивает всё дерево. Плюс Windows Job Object KILL_ON_JOB_CLOSE
//! как сейфет при насильственном закрытии приложения. Убийство по имени
//! образа процессу запрещено (правило хостов §0.3) — только PID/дерево.

use std::sync::Mutex;

/// Живые PID запущенных движков. Докиляются при выходе из приложения.
static ACTIVE_ENGINE_PIDS: Mutex<Vec<u32>> = Mutex::new(Vec::new());

/// Зарегистрировать PID запущенного движка.
pub fn register_engine_pid(pid: u32) {
    ACTIVE_ENGINE_PIDS.lock().unwrap().push(pid);
}

/// Снять PID завершённого движка из реестра.
pub fn unregister_engine_pid(pid: u32) {
    let mut g = ACTIVE_ENGINE_PIDS.lock().unwrap();
    if let Some(pos) = g.iter().position(|&p| p == pid) {
        g.remove(pos);
    }
}

/// Докилять все живые движки (вызывается при выходе из приложения).
pub fn kill_active_engines() {
    let pids: Vec<u32> = ACTIVE_ENGINE_PIDS.lock().unwrap().clone();
    for pid in pids {
        log::info!("Принудительная остановка движка (pid {pid}) при выходе из приложения");
        kill_pid_tree(pid);
    }
    ACTIVE_ENGINE_PIDS.lock().unwrap().clear();
}

/// Убить процесс по PID вместе со всем деревом потомков.
#[cfg(windows)]
pub fn kill_pid_tree(pid: u32) {
    let mut kill = std::process::Command::new("taskkill");
    kill.args(["/F", "/T", "/PID", &pid.to_string()]);
    // Без CREATE_NO_WINDOW taskkill мелькает чёрным консольным окном.
    {
        use std::os::windows::process::CommandExt;
        kill.creation_flags(0x0800_0000);
    }
    let _ = kill.output();
}

/// Убить процесс по PID вместе со всем деревом потомков.
///
/// Android/iOS: движки (llama-server/sd-server/trellis и т.п.) на мобильных
/// платформах не спавнятся (PRP 261128_0153 C3/C4) — реестр ACTIVE_ENGINE_PIDS
/// обязан быть пуст, kill-механик (taskkill/pkill) на платформе отсутствует.
/// Функция существует ради контрактной полноты (kill_active_engines); любой
/// вызов = аномалия состояния и логируется честно.
#[cfg(any(target_os = "android", target_os = "ios"))]
pub fn kill_pid_tree(pid: u32) {
    log::warn!(
        "[proc-util] kill_pid_tree({pid}) на мобильной платформе: движки не спавнятся — вызов аномален"
    );
}

/// Убить процесс по PID вместе со всем деревом потомков.
///
/// Настольный unix (pkill/kill). На Android/iOS выключен: cfg(unix) там
/// ИСТИННО (проверено `rustc --print cfg`), и прежний гейт `not(windows)`
/// активировал бы pkill-заглушку на мобилке.
#[cfg(all(unix, not(target_os = "android"), not(target_os = "ios")))]
pub fn kill_pid_tree(pid: u32) {
    let _ = std::process::Command::new("pkill")
        .args(["-P", &pid.to_string()])
        .output();
    let _ = std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .output();
}

/// Убить непосредственного ребёнка вместе со всем его деревом и ДОЖИДАТЬСЯ
/// его смерти (reap + гарантия, что движок отпустил файлы/порт — семантика
/// speech-копии; повторный `wait` у каллеров безвреден, llama игнорирует).
#[cfg(windows)]
pub fn kill_process_tree(child: &mut std::process::Child) {
    let pid = child.id();
    kill_pid_tree(pid);
    // Fallback, если taskkill недоступен.
    let _ = child.kill();
    let _ = child.wait();
}

/// Настольный unix: дерево через pkill.
#[cfg(all(unix, not(target_os = "android"), not(target_os = "ios")))]
pub fn kill_process_tree(child: &mut std::process::Child) {
    let pid = child.id();
    kill_pid_tree(pid);
    // Fallback, если pkill недоступен.
    let _ = child.kill();
    let _ = child.wait();
}

/// Android/iOS: userspace-убийства дерева нет (низкоуровневое гашение дерева —
/// зона Фазы E движка); гасим только непосредственного ребёнка.
#[cfg(any(target_os = "android", target_os = "ios"))]
pub fn kill_process_tree(child: &mut std::process::Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// P5 (спец, R73): убить процесс по PID+хендлу с честным различением
/// «уже вышел» от «пришлось добивать». SSOT для потребителей с хендлом.
///
/// Порядок (P5, спец B23 WP4): сначала неблокирующая проверка хендла
/// (`wait_single_object(handle, 0) == WAIT_OBJECT_0` → сразу `Ok(false)`:
/// не спавним taskkill на мёртвый процесс — лишний процесс и риск PID reuse).
/// Затем `kill_pid_tree(pid)` (дерево taskkill) → ожидание хендла 2 с →
/// если процесс ещё жив (`WAIT_TIMEOUT`), `TerminateProcess(handle, 1)` и
/// повторное ожидание. Если `TerminateProcess` вернул 0, но процесс умер
/// между ожиданием и добиванием (`wait_single_object(handle, 0)` →
/// `WAIT_OBJECT_0`) — `Ok(false)`: гонка `ERROR_ACCESS_DENIED / os error 5`
/// не ошибка (умер сам), а иначе — честная ошибка с сохранённым кодом.
///
/// Возвращает `Ok(true)`, только если понадобилось прямое добивание
/// `TerminateProcess`; `Ok(false)` — если процесс умер до добивания (вышел
/// сам или дерево успел погасить `taskkill`). Вызывающие значение не
/// используют — важен только успех/ошибка.
#[cfg(windows)]
pub fn terminate_pid_and_handle(
    pid: u32,
    handle: *mut std::ffi::c_void,
) -> Result<bool, std::io::Error> {
    const WAIT_OBJECT_0: u32 = 0x0000_0000;
    const WAIT_TIMEOUT: u32 = 0x0000_0102;
    const INFINITE: u32 = 0xFFFF_FFFF;

    // P5 (B23 WP4): не спавнить taskkill на уже вышедший процесс.
    if kill_job::wait_single_object(handle, 0) == WAIT_OBJECT_0 {
        return Ok(false);
    }
    kill_pid_tree(pid);
    let wait = kill_job::wait_single_object(handle, 2000);
    if wait == WAIT_OBJECT_0 {
        // Уже вышел: TerminateProcess не зовём — иначе это ошибка/шум на
        // мёртвом процессе (P5: WARN только при ошибке убийства живого).
        return Ok(false);
    }
    if wait != WAIT_TIMEOUT {
        return Err(std::io::Error::last_os_error());
    }
    if kill_job::terminate_process(handle, 1) == 0 {
        let err = std::io::Error::last_os_error();
        // Гонка: процесс умер между ожиданием и добиванием — ACCESS_DENIED
        // на мёртвом хендле означает «уже вышел», а не ошибку убийства.
        if kill_job::wait_single_object(handle, 0) == WAIT_OBJECT_0 {
            return Ok(false);
        }
        return Err(err);
    }
    // Добивание: дождаться фактической смерти, чтобы потребитель видел
    // «процесс погашен» без гонки.
    let wait = kill_job::wait_single_object(handle, INFINITE);
    if wait != WAIT_OBJECT_0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(true)
}

#[cfg(windows)]
mod kill_job {
    //! Windows Job Object с флагом KILL_ON_JOB_CLOSE: ОС сама убивает все
    //! назначенные процессы, когда приложение завершается.

    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    use std::ptr;
    use std::sync::Mutex;

    type HANDLE = *mut c_void;
    type BOOL = i32;
    type DWORD = u32;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct JobObjectBasicLimitInformation {
        // Раскладка Win32 x64 (diagnostic probe 28.11.26: без двух i64-полей
        // размер структуры 128 вместо 144 → SetInformationJobObject отказывает
        // «Неверный дескриптор», kill-job молча не работает):
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: DWORD,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: DWORD,
        affinity: usize,
        priority_class: DWORD,
        scheduling_class: DWORD,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct IoCounters {
        read: u64,
        write: u64,
        other: u64,
        read_ops: u64,
        write_ops: u64,
        other_ops: u64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: DWORD = 0x0000_2000;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: u32 = 9;

    extern "system" {
        fn CreateJobObjectW(lp_attributes: *mut c_void, lp_name: *const u16) -> HANDLE;
        fn AssignProcessToJobObject(h_job: HANDLE, h_process: HANDLE) -> BOOL;
        fn TerminateJobObject(h_job: HANDLE, u_exit_code: DWORD) -> BOOL;
        fn SetInformationJobObject(
            h_job: HANDLE,
            info_class: u32,
            lp_info: *mut c_void,
            cb: DWORD,
        ) -> BOOL;
        fn CloseHandle(h_object: HANDLE) -> BOOL;
        fn WaitForSingleObject(h_handle: HANDLE, dw_milliseconds: DWORD) -> DWORD;
        fn TerminateProcess(h_process: HANDLE, u_exit_code: u32) -> BOOL;
    }

    /// P5: ожидание хендла процесса (обёртка для SSOT `terminate_pid_and_handle`).
    pub(crate) fn wait_single_object(handle: *mut c_void, millis: u32) -> u32 {
        unsafe { WaitForSingleObject(handle, millis) }
    }

    /// P5: добивание живого процесса по хендлу.
    pub(crate) fn terminate_process(handle: *mut c_void, code: u32) -> BOOL {
        unsafe { TerminateProcess(handle, code) }
    }

    static KILL_JOB: Mutex<Option<isize>> = Mutex::new(None);

    /// Назначить дочерний процесс в общий kill-job. Best-effort.
    pub fn assign_child_to_kill_job(child: &std::process::Child) {
        let mut guard = KILL_JOB.lock().unwrap();
        let job = match *guard {
            Some(h) => h as HANDLE,
            None => {
                let h = unsafe { CreateJobObjectW(ptr::null_mut(), ptr::null()) };
                if h.is_null() {
                    return;
                }
                let mut info: JobObjectExtendedLimitInformation = unsafe { std::mem::zeroed() };
                info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let ok = unsafe {
                    SetInformationJobObject(
                        h,
                        JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                        &mut info as *mut _ as *mut c_void,
                        std::mem::size_of::<JobObjectExtendedLimitInformation>() as DWORD,
                    )
                };
                if ok == 0 {
                    unsafe { CloseHandle(h) };
                    return;
                }
                *guard = Some(h as isize);
                h
            }
        };
        let handle = child.as_raw_handle() as HANDLE;
        unsafe { AssignProcessToJobObject(job, handle) };
    }

    /// RAII-гард per-instance Job Object: ОС убивает всё назначенное дерево при
    /// дропе хендла (`KILL_ON_JOB_CLOSE`). В отличие от общего kill-job
    /// приложения выше, каждый [`JobGuard`] владеет СВОИМ job —
    /// [`JobGuard::terminate`] гасит только назначенного в него ребёнка
    /// (механика dialog/stt/tts speech-плагина).
    pub struct JobGuard {
        handle: HANDLE,
    }

    impl JobGuard {
        /// Создаёт job с `KILL_ON_JOB_CLOSE` и назначает ребёнка. Best-effort:
        /// неудача любого шага → `None`, тогда убийство остаётся за
        /// [`kill_process_tree`](crate::kill_process_tree).
        pub fn assign(child: &std::process::Child) -> Option<JobGuard> {
            use std::os::windows::io::AsRawHandle;

            let job = unsafe { CreateJobObjectW(ptr::null_mut(), ptr::null()) };
            if job.is_null() {
                return None;
            }
            let mut info: JobObjectExtendedLimitInformation = unsafe { std::mem::zeroed() };
            info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = unsafe {
                SetInformationJobObject(
                    job,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                    &mut info as *mut _ as *mut c_void,
                    std::mem::size_of::<JobObjectExtendedLimitInformation>() as DWORD,
                )
            };
            if ok == 0 {
                unsafe { CloseHandle(job) };
                return None;
            }
            if unsafe { AssignProcessToJobObject(job, child.as_raw_handle() as HANDLE) } == 0 {
                unsafe { CloseHandle(job) };
                return None;
            }
            Some(JobGuard { handle: job })
        }

        /// Немедленно убивает всё дерево процессов в job.
        pub fn terminate(&self) {
            unsafe { TerminateJobObject(self.handle, 1) };
        }
    }

    impl Drop for JobGuard {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.handle) };
        }
    }

    // Job-хендл — описатель ОС без разделяемого состояния: доступ сериализован
    // владением (`Mutex<Option<JobGuard>>` у каллеров), terminate принимает
    // только `&self` (TerminateJobObject потокобезопасен как системный вызов).
    unsafe impl Send for JobGuard {}
    unsafe impl Sync for JobGuard {}
}

#[cfg(windows)]
pub use kill_job::{assign_child_to_kill_job, JobGuard};

#[cfg(not(windows))]
pub struct JobGuard;

#[cfg(not(windows))]
impl JobGuard {
    /// На non-Windows Job Object не применяется — зачистка только через
    /// [`kill_process_tree`](crate::kill_process_tree).
    pub fn assign(_child: &std::process::Child) -> Option<JobGuard> {
        None
    }

    /// No-op на non-Windows.
    pub fn terminate(&self) {}
}

#[cfg(not(windows))]
pub fn assign_child_to_kill_job(_child: &std::process::Child) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pid_registry_register_unregister() {
        let pid = std::process::id() + 900_000; // заведомо не наш живой pid-коллега
        register_engine_pid(pid);
        unregister_engine_pid(pid);
        // Повторное снятие — no-op (не паникует).
        unregister_engine_pid(pid);
        kill_active_engines(); // пустой реестр — no-op
    }

    /// Behavioral-гейт JobGuard: terminate гасит живого ребёнка немедленно,
    /// а не «когда-нибудь» (регресс «движок остался висеть» недопустим).
    /// Ребёнок — одиночный процесс без потомков: внук, запущенный cmd-обёрткой
    /// ДО assign, попадает в job не гарантированно (race спавна), а тест
    /// обязан проверять детерминированно одно звено.
    #[cfg(windows)]
    #[test]
    fn job_guard_terminates_child_tree() {
        use std::os::windows::process::CommandExt;

        let mut cmd = std::process::Command::new("ping");
        cmd.args(["-n", "30", "127.0.0.1"]);
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        cmd.stdout(std::process::Stdio::null());
        cmd.stderr(std::process::Stdio::null());
        let mut child = cmd.spawn().expect("spawn ping");
        let guard = JobGuard::assign(&child).expect("job создан и назначен");
        let t0 = std::time::Instant::now();
        guard.terminate();
        let status = child.wait().expect("wait");
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(5),
            "terminate обязан убить ребёнка немедленно"
        );
        assert!(!status.success(), "убитый процесс не завершается с кодом 0");
    }

    /// P5 (спец, R73): уже вышедший процесс — `Ok(false)`, без TerminateProcess
    /// и без ошибки/WARN (гонка «вышел между try_wait и kill» не шумит).
    #[cfg(windows)]
    #[test]
    fn kill_already_exited_process_emits_no_error_5() {
        use std::os::windows::io::AsRawHandle;
        use std::os::windows::process::CommandExt;

        let mut cmd = std::process::Command::new("cmd");
        cmd.args(["/C", "exit", "0"]);
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        cmd.stdout(std::process::Stdio::null());
        cmd.stderr(std::process::Stdio::null());
        let mut child = cmd.spawn().expect("spawn cmd");
        let pid = child.id();
        let handle = child.as_raw_handle() as *mut std::ffi::c_void;
        let status = child.wait().expect("wait");
        assert!(status.success(), "cmd exit 0 завершился успешно");
        let res = terminate_pid_and_handle(pid, handle)
            .expect("уже вышедший процесс не должен давать ошибку");
        assert!(!res, "уже вышедший процесс возвращает Ok(false)");
    }

    /// P5 (спец B23 WP4): живой процесс гасится без ошибки и к возврату
    /// функции он уже мёртв. Bool-исход («успел ли taskkill за 2 с» vs
    /// «добивание TerminateProcess») не фиксируем: он зависит от тайминга.
    #[cfg(windows)]
    #[test]
    fn terminate_live_process_kills_it_without_error() {
        use std::os::windows::io::AsRawHandle;
        use std::os::windows::process::CommandExt;

        let mut cmd = std::process::Command::new("ping");
        cmd.args(["-n", "30", "127.0.0.1"]);
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        cmd.stdout(std::process::Stdio::null());
        cmd.stderr(std::process::Stdio::null());
        let mut child = cmd.spawn().expect("spawn ping");
        let pid = child.id();
        let handle = child.as_raw_handle() as *mut std::ffi::c_void;
        let t0 = std::time::Instant::now();
        let killed = terminate_pid_and_handle(pid, handle)
            .expect("живой процесс гасится без ошибки");
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(5),
            "гашение живого процесса должно быть быстрым"
        );
        eprintln!("terminate_pid_and_handle: killed={killed}");
        let status = child.wait().expect("wait after terminate");
        assert!(!status.success(), "погашенный ping не завершается с кодом 0");
    }
}
