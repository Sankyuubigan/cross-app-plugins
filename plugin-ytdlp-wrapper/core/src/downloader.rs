//! Скачивание YouTube-видео через yt-dlp subprocess с прогрессом.
//!
//! Логика перенесена из старого Python-модуля (youtube_worker.py):
//! 1. Анализ видео через --dump-json
//! 2. Скачивание с парсингом прогресса из stdout
//! 3. Поддержка отмены через kill_process_tree

use std::collections::HashSet;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use regex::Regex;

use super::net_errors;
use super::ytdlp_manager;

lazy_static::lazy_static! {
    /// Строка прогресса yt-dlp с `--newline`. Разбираем ТОЛЬКО процент:
    /// реальные строки бывают `of ~ 434.16MiB at 7.26MiB/s` (фрагменты HLS),
    /// `of 21.55MiB at Unknown B/s` (аудио) и `100% of ~ 21.55MiB in 01:32`
    /// (без `at`) — общий хвост у них разный, процент единственный стабильный.
    static ref PROGRESS_RE: Regex = Regex::new(r"^\[download\]\s+([\d.]+)%\s+of\b").unwrap();
    /// Размер: опциональная группа для текста статуса.
    static ref SIZE_RE: Regex = Regex::new(r"\bof\s+~?\s*([\d.]+)\s*(\w+)").unwrap();
    /// Скорость: опциональная группа (может быть `Unknown`).
    static ref SPEED_RE: Regex = Regex::new(r"\bat\s+([\d.]+)\s*(\w+)").unwrap();
    static ref DEST_RE: Regex = Regex::new(r"^\[download\]\s+Destination:\s+(.+)").unwrap();
}

static ACTIVE_CANCEL: AtomicBool = AtomicBool::new(false);

/// Бюджет терпения сети (инцидент 12.11.26): GGC-узлы googlevideo флапают
/// мёртвыми окнами по 10–20 с — прежние 3 ретрая укладывались в одно окно и
/// абортнули закачку целиком. 10 ретраев растягивают попытки на минуты и
/// переживают флап. Целостность файла это НЕ затрагивает:
/// `--abort-on-unavailable-fragment` остаётся в сборке args — недоступный
/// фрагмент = честный обрыв закачки, файл с дырами невозможен. Худший случай
/// мёртвого CDN поэтому ограничен ретраями ОДНОГО фрагмента
/// (10 × 30 c ≈ 5 мин до честной ошибки), а не всей закачкой.
pub(crate) const SOCKET_TIMEOUT_SECS: &str = "30";
pub(crate) const RETRIES: &str = "10";
pub(crate) const FRAGMENT_RETRIES: &str = "10";

pub fn cancel_active() {
    ACTIVE_CANCEL.store(true, Ordering::SeqCst);
}

pub fn kill_active_downloads() {
    ACTIVE_CANCEL.store(true, Ordering::SeqCst);
}

/// Событие скачивания для UI (ядро не знает про Tauri/GPUI: хост получает
/// хук и сам решает, что с ним делать — Tauri-фасад эмитит `ytdlp:download-*`).
#[derive(Debug, Clone)]
pub enum YtdlpEvent {
    /// Целый процент (0..=100) — события только при смене целого процента.
    Progress(i32),
    /// Человекочитаемый статус («Скачивание: 46.3% · 21.55 MiB»).
    Status(String),
    Cancelled,
    Error(String),
    Finished,
}

/// Тип хука событий (хост передаёт его в `start_download`).
pub type YtdlpEventHook = Arc<dyn Fn(&YtdlpEvent) + Send + Sync>;

fn no_window_command(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
}

/// Чтение потока построчно БЕЗ жёсткой UTF-8 валидации.
///
/// `BufRead::lines()` возвращает `Err(InvalidData)` на невалидном UTF-8, а
/// вызывающий на такой ошибке рвал цикл и ронял `ChildStdout` — pipe закрывался
/// раньше времени, и yt-dlp получал EINVAL при записи в stdout. Кодировка
/// stdout у yt-dlp.exe на Windows — cp1251, поэтому кириллическое название
/// видео ломало разбор. Здесь байты декодируются через `from_utf8_lossy`
/// (эквивалент `errors="replace"`), и цикл прерывается ТОЛЬКО на реальной
/// I/O-ошибке.
fn read_stream_lossy(reader: &mut impl BufRead, on_line: &mut dyn FnMut(&str)) {
    let mut raw: Vec<u8> = Vec::new();
    loop {
        raw.clear();
        match reader.read_until(b'\n', &mut raw) {
            Ok(0) => break,
            Ok(_) => {
                let line = String::from_utf8_lossy(&raw);
                let line = line.trim_end_matches(['\r', '\n']);
                if !line.trim().is_empty() {
                    on_line(line);
                }
            }
            Err(e) => {
                log::error!("[YTDLP] Ошибка чтения потока: {e}");
                break;
            }
        }
    }
}

/// JS-рантаймы для n-sig / player challenge. Deno ставится плагином в
/// `<ytdlp>/deno/`, чего нет в PATH, поэтому путь передаётся явно.
fn js_runtimes(dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();

    let deno = ytdlp_manager::get_deno_path(dir);
    if deno.exists() {
        out.push(format!("deno:{}", deno.display()));
    }

    let (node_name, sep) = if cfg!(windows) {
        ("node.exe", ';')
    } else {
        ("node", ':')
    };
    if let Ok(paths) = std::env::var("PATH") {
        for p in paths.split(sep) {
            let candidate = Path::new(p).join(node_name);
            if candidate.exists() {
                out.push(format!("node:{}", candidate.display()));
                break;
            }
        }
    }

    out
}

/// Текст строки статуса: «Скачивание: 46.3% · 21.55 MiB · 4.37 MiB/s».
/// Размер и скорость — опциональные группы: у аудио yt-dlp пишет
/// `at  Unknown B/s`, а финальная строка вообще обходится без `at`.
fn progress_status(line: &str, pct: f64) -> String {
    let mut parts = vec![format!("Скачивание: {pct:.1}%")];
    if let Some(m) = SIZE_RE.captures(line) {
        parts.push(format!("{} {}", &m[1], &m[2]));
    }
    if let Some(m) = SPEED_RE.captures(line) {
        parts.push(format!("{} {}/s", &m[1], &m[2]));
    }
    parts.join(" · ")
}

pub fn fetch_info(dir: &Path, url: &str) -> Result<serde_json::Value, String> {
    let exe = ytdlp_manager::get_exe_path(dir);
    if !exe.exists() {
        return Err(format!(
            "yt-dlp не найден: {}\nУстановите yt-dlp в настройках.",
            exe.display()
        ));
    }

    let mut cmd = Command::new(&exe);
    cmd.args(["--dump-json", "--no-download", url]);
    no_window_command(&mut cmd);

    let output = cmd
        .output()
        .map_err(|e| format!("Ошибка запуска yt-dlp: {e}"))?;

    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        return Err(format!("yt-dlp ошибка: {err}"));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str(&stdout).map_err(|e| format!("Ошибка парсинга JSON: {e}"))
}

/// GET HLS-манифеста → первый googlevideo-хост фрагментов из m3u8.
/// reqwest::blocking в отдельном потоке: его Client нельзя дропать в
/// async-контексте, а hang сети не должен вешать error-ветку (таймаут 10с).
fn fetch_manifest_host(manifest_url: &str) -> Result<Option<String>, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .connect_timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| format!("HTTP-клиент: {e}"))?;
    let body = client
        .get(manifest_url)
        .send()
        .map_err(|e| format!("GET манифеста: {e}"))?
        .text()
        .map_err(|e| format!("Тело манифеста: {e}"))?;
    Ok(net_errors::fragment_host_from_m3u8(&body))
}

/// Одна строка на НОВЫЙ CDN-домен из строки сетевой ошибки (дедуп на загрузку).
/// Строка сама в лог не пишется — это ретрай-спам («Got error … Retrying»):
/// пользователь получает домен одной warn-строкой, счётчик — в итоговой сводке.
fn note_error_host(
    line: &str,
    seen: &Mutex<HashSet<String>>,
    last: &Mutex<Option<String>>,
    count: &Mutex<u32>,
) {
    // Считаем КАЖДУЮ сетевую ошибку, даже без извлекаемого домена:
    // «HTTP Error 503» не содержит host='...' — хост-гейт делал счётчик вруном (0 ошибок).
    if let Ok(mut n) = count.lock() {
        *n += 1;
    }

    let Some(host) = net_errors::extract_error_host(line) else {
        return;
    };

    if let Ok(mut g) = last.lock() {
        *g = Some(host.clone());
    }

    let is_new = match seen.lock() {
        Ok(mut s) => s.insert(host.clone()),
        Err(poisoned) => poisoned.into_inner().insert(host.clone()),
    };
    if is_new {
        log::warn!("[YTDLP] {}", net_errors::host_warning(&host));
    }
}

/// Рабочая папка временных файлов yt-dlp: данные приложения, ВНЕ папки юзера.
/// Требование владельца (13.11.26): в целевой папке не должно быть временных
/// файлов и папок вообще — ни .part/.ytdl, ни staging-подпапок.
fn staging_dir(data_dir: &Path) -> Result<PathBuf, String> {
    Ok(data_dir.join("ytdlp-tmp"))
}

/// Хвост прошлого краха (kill процесса или приложения во время загрузки)
/// убрать до старта новой: yt-dlp не должен доначатливать чужие обрывки.
/// Без рабочей папки качать нельзя — ошибка честная.
fn reset_staging(path: &Path) -> Result<(), String> {
    if path.exists() {
        std::fs::remove_dir_all(path).map_err(|e| {
            format!(
                "Не удалось удалить старую рабочую папку {}: {e}",
                path.display()
            )
        })?;
    }
    std::fs::create_dir_all(path)
        .map_err(|e| format!("Не удалось создать рабочую папку {}: {e}", path.display()))
}

/// Best-effort очистка: неудача (залочено антивирусом и т.п.) — warn, не паника.
fn drop_staging(path: &Path) {
    if !path.exists() {
        return;
    }
    if let Err(e) = std::fs::remove_dir_all(path) {
        log::warn!(
            "[YTDLP] Не удалось удалить рабочую папку {}: {e}",
            path.display()
        );
    }
}

/// RAII-гард: стейджинг чистится при ЛЮБОМ выходе из start_download —
/// успех, отмена, ошибка yt-dlp, падение spawn.
struct StagingGuard(PathBuf);

impl Drop for StagingGuard {
    fn drop(&mut self) {
        drop_staging(&self.0);
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn start_download(
    data_dir: PathBuf,
    dir: PathBuf,
    url: String,
    format: String,
    quality: String,
    output_dir: String,
    auth_mode: String,
    // Имя браузера больше не уходит в yt-dlp (--cookies-from-browser заменён
    // сохранённым cookies.txt) — параметр остаётся для совместимости вызова.
    _browser: Option<String>,
    cookies_file: Option<String>,
    proxy: Option<String>,
    // Хук событий UI (Tauri-фасад эмитит `ytdlp:download-*`, GPUI-хост — свой
    // обработчик). None — события идут только в log::*.
    on_event: Option<YtdlpEventHook>,
) -> Result<(), String> {
    ACTIVE_CANCEL.store(false, Ordering::SeqCst);

    let exe = ytdlp_manager::get_exe_path(&dir);
    if !exe.exists() {
        return Err(format!(
            "yt-dlp не найден: {}\nУстановите yt-dlp в настройках.",
            exe.display()
        ));
    }

    // Единая точка отправки событий UI: хук есть → событие, нет → только лог.
    let notify = move |e: YtdlpEvent| {
        if let Some(h) = &on_event {
            h(&e);
        }
    };

    // Временные файлы yt-dlp (.part/.ytdl) живут в данных приложения, не у юзера.
    let staging = staging_dir(&data_dir)?;
    reset_staging(&staging)?;
    let _staging_guard = StagingGuard(staging.clone());

    let res_str = if quality == "max" {
        String::new()
    } else {
        format!("[height<={}]", quality.replace('p', ""))
    };

    let mp4_fmt = format!(
        "bestvideo[ext=mp4]{}+bestaudio[ext=m4a]/best[ext=mp4]{}/best{}/best",
        res_str, res_str, res_str
    );
    let best_fmt = format!("bestvideo{}+bestaudio/best{}/best", res_str, res_str);

    let (fmt_args, merge_fmt): (Vec<&str>, Option<&str>) = match format.as_str() {
        "mp4" => (vec!["--format", &mp4_fmt], Some("mp4")),
        "mp3" => (
            vec![
                "--format",
                "bestaudio/best",
                "--extract-audio",
                "--audio-format",
                "mp3",
                "--audio-quality",
                "192",
            ],
            None,
        ),
        _ => (vec!["--format", &best_fmt], Some("mkv")),
    };

    let outtmpl = format!("{}/%(title)s.%(ext)s", output_dir.replace('\\', "/"));

    let mut args: Vec<String> = Vec::new();
    args.extend(fmt_args.iter().map(|s| s.to_string()));
    if let Some(mf) = merge_fmt {
        args.push("--merge-output-format".to_string());
        args.push(mf.to_string());
    }
    args.push("-o".to_string());
    args.push(outtmpl);

    // .part/.ytdl уводим в рабочую папку приложения: готовый файл yt-dlp
    // переносит в outtmpl сам (документированное поведение --paths temp:).
    args.push("--paths".to_string());
    args.push(format!(
        "temp:{}",
        staging.to_string_lossy().replace('\\', "/")
    ));
    log::info!("[YTDLP] Временные файлы: {}", staging.display());

    if let Some(ffmpeg_path) = ytdlp_manager::get_ffmpeg_path() {
        if let Some(parent) = ffmpeg_path.parent() {
            args.push("--ffmpeg-location".to_string());
            args.push(parent.to_string_lossy().to_string());
        }
    }

    args.push("--no-playlist".to_string());
    args.push("--socket-timeout".to_string());
    args.push(SOCKET_TIMEOUT_SECS.to_string());
    args.push("--retries".to_string());
    args.push(RETRIES.to_string());
    args.push("--fragment-retries".to_string());
    args.push(FRAGMENT_RETRIES.to_string());
    args.push("--abort-on-unavailable-fragment".to_string());
    args.push("--newline".to_string());
    args.push("--no-warnings".to_string());

    // Прокси из настроек плагина: yt-dlp НЕ использует системный прокси Windows
    // сам по себе — флаг нужен явно, иначе качает напрямую и упирается в блок.
    if let Some(proxy) = proxy.as_deref().filter(|p| !p.trim().is_empty()) {
        args.push("--proxy".to_string());
        args.push(proxy.to_string());
        log::info!("[YTDLP] Прокси включён (из настроек плагина)");
    }

    let runtimes = js_runtimes(&dir);
    if runtimes.is_empty() {
        log::warn!(
            "[YTDLP] JS-рантайм не найден: подпись потоков (n-sig/player challenge) может не пройти. \
             Установите Deno в настройках загрузчика."
        );
    } else {
        log::info!("[YTDLP] JS-рантаймы: {}", runtimes.join(", "));
        args.push("--js-runtimes".to_string());
        args.push(runtimes.join(","));
    }

    match auth_mode.as_str() {
        "browser" => {
            // «Из браузера» — кукисы, сохранённые кнопкой «Забрать кукисы»
            // (cookies.txt в данных юзера, rookie-захват как в dpi_gui).
            // Прежний --cookies-from-browser заменён: он ломается на App-Bound
            // Encryption (Chrome/Edge ≥127) и не умеет произвольные папки
            // User Data любых Chromium-форков.
            match &cookies_file {
                Some(cf) => {
                    args.push("--cookies".to_string());
                    args.push(cf.clone());
                    log::info!("[YTDLP] Кукисы подключены (режим «Из браузера»)");
                }
                None => {
                    return Err(
                        "Кукисы из браузера не сохранены: на вкладке Ютуб (настройки \
                         загрузчика) нажми «Забрать кукисы», затем повтори скачивание."
                            .to_string(),
                    )
                }
            }
        }
        "file" => {
            if let Some(cf) = &cookies_file {
                args.push("--cookies".to_string());
                args.push(cf.clone());
            }
        }
        _ => {}
    }

    args.push(url.clone());

    log::info!("[YTDLP] Запуск: {} {}", exe.display(), args.join(" "));

    let mut cmd = Command::new(&exe);
    cmd.args(&args);
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    no_window_command(&mut cmd);

    let mut child = cmd.spawn().map_err(|e| format!("Ошибка spawn: {e}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "у yt-dlp отсутствует stdout".to_string())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "у yt-dlp отсутствует stderr".to_string())?;

    // Общие счётчики сетевых ошибок (stdout + stderr): warn-once домена,
    // последний домен для сообщений, итоговая сводка вместо ретрай-спама.
    let seen_hosts = Arc::new(Mutex::new(HashSet::new()));
    let last_host: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let net_error_count = Arc::new(Mutex::new(0u32));
    let seen_hosts_err = seen_hosts.clone();
    let last_host_err = last_host.clone();
    let net_error_count_err = net_error_count.clone();

    // YouTube anti-bot: «ERROR: Sign in to confirm you're not a bot» в stderr —
    // не сетевая проблема, лечится кукисами (вкладка Ютуб → «Забрать кукисы»).
    let bot_check_hit = Arc::new(AtomicBool::new(false));
    let bot_check_err = bot_check_hit.clone();

    // stderr нужно читать непрерывно: буфер stderr на Windows — 64 КБ, и если
    // процесс пишет больше, он зависает НАВСЕГДА (таймаута нет). Раньше stderr
    // читался только после child.wait() — это гарантированный дедлок.
    let stderr_lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let stderr_lines_sink = stderr_lines.clone();
    let stderr_thread = std::thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        let mut sink = |line: &str| {
            // Anti-bot YouTube: строка не «Got error» — раньше уходила в общий
            // info-лог и терялась; теперь флаг + явный warn с путём лечения.
            if line.contains("Sign in to confirm you're not a bot") {
                bot_check_err.store(true, Ordering::SeqCst);
                log::warn!("[YTDLP] YouTube anti-bot: «Sign in to confirm you're not a bot» — нужны кукисы (вкладка Ютуб → «Забрать кукисы», в диалоге — режим «Из браузера»)");
            }
            // Ретрай-спам («Got error … Retrying/Giving up») в лог не пишем:
            // домен поднимается одной warn-строкой, счётчик — в итоговой сводке.
            if line.contains("Got error") {
                note_error_host(line, &seen_hosts_err, &last_host_err, &net_error_count_err);
                return;
            }
            log::info!("[YTDLP][stderr] {line}");
            match stderr_lines_sink.lock() {
                Ok(mut v) => v.push(line.to_string()),
                Err(poisoned) => poisoned.into_inner().push(line.to_string()),
            }
        };
        read_stream_lossy(&mut reader, &mut sink);
    });

    let mut reader = BufReader::new(stdout);
    let mut last_percent = -1;
    let mut merge_announced = false;
    let mut skipped_total: u32 = 0;

    let mut on_stdout_line = |line: &str| {
        if let Some(m) = PROGRESS_RE.captures(line) {
            // Процент дробный ("0.2", "10.0") — f64, потом округляем. События
            // шлём only при смене целого процента: иначе тысячи IPC-вызовов.
            let pct: f64 = m[1].parse().unwrap_or(0.0);
            let pct_int = pct.round() as i32;
            if pct_int != last_percent {
                last_percent = pct_int;
                notify(YtdlpEvent::Progress(pct_int));
                notify(YtdlpEvent::Status(progress_status(line, pct)));
            }
            if pct >= 100.0 && !merge_announced {
                merge_announced = true;
                notify(YtdlpEvent::Progress(100));
                notify(YtdlpEvent::Status("Обработка (ffmpeg)...".into()));
                log::info!("[YTDLP] Загрузка завершена. Склейка (если нужно)...");
            }
            // Прогресс — телеметрия для UI, а не запись лога: в лог он не пишется
            // (на 400 МБ это ~3000 строк, «срач» в test/last_logs.txt).
            return;
        }

        if DEST_RE.is_match(line) {
            // Новый файл (поток): у него свой прогресс с нуля.
            last_percent = -1;
        }

        if net_errors::is_skipping_fragment(line) {
            skipped_total += 1;
            // Скачки фрагментов теперь редки (abort-on-unavailable-fragment
            // обрывает загрузку на первом пропущенном), строка ценная — пишем.
            log::warn!("[YTDLP] {line} — обрываю загрузку (CDN недоступен)");
            return;
        }

        if line.contains("Got error") {
            note_error_host(line, &seen_hosts, &last_host, &net_error_count);
            return;
        }

        log::info!("[YTDLP] {line}");
    };

    let mut cancelled = false;
    let mut read_error: Option<String> = None;
    loop {
        let mut raw: Vec<u8> = Vec::new();
        let n = match reader.read_until(b'\n', &mut raw) {
            Ok(n) => n,
            Err(e) => {
                log::error!("[YTDLP] Ошибка чтения stdout: {e}");
                read_error = Some(e.to_string());
                break;
            }
        };
        if n == 0 {
            break;
        }

        if ACTIVE_CANCEL.load(Ordering::SeqCst) {
            let _ = child.kill();
            cancelled = true;
            break;
        }

        let line = String::from_utf8_lossy(&raw);
        on_stdout_line(line.trim_end_matches(['\r', '\n']));
    }

    let status = child.wait().map_err(|e| format!("Ошибка ожидания: {e}"))?;

    if stderr_thread.join().is_err() {
        log::error!("[YTDLP] Поток чтения stderr завершился аварийно");
    }

    // Итоговая сводка вместо сотен строк «Got error … Retrying»:
    // одна строка — сколько ошибок и какие домены.
    let errors_seen = match net_error_count.lock() {
        Ok(g) => *g,
        Err(poisoned) => *poisoned.into_inner(),
    };
    if errors_seen > 0 {
        let hosts = match seen_hosts.lock() {
            Ok(g) => g.iter().cloned().collect::<Vec<_>>().join(", "),
            Err(poisoned) => poisoned
                .into_inner()
                .iter()
                .cloned()
                .collect::<Vec<_>>()
                .join(", "),
        };
        if hosts.is_empty() {
            log::info!(
                "[YTDLP] Сетевых ошибок за загрузку: {errors_seen}; домен в ошибках не указан (HTTP 503/таймаут) — проверь доступность googlevideo через обход блокировок"
            );
        } else {
            log::info!("[YTDLP] Сетевых ошибок за загрузку: {errors_seen}; домены: {hosts}");
        }
    }

    if cancelled {
        notify(YtdlpEvent::Cancelled);
        return Err("Скачивание отменено".to_string());
    }

    if !status.success() {
        let collected = match stderr_lines.lock() {
            Ok(v) => v.join("\n"),
            Err(poisoned) => poisoned.into_inner().join("\n"),
        };
        let mut host = match last_host.lock() {
            Ok(g) => g.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        };
        // 503-строки не содержат домена — если ни одна строка ошибки его не дала,
        // достаём CDN-домен фрагментов из метаданных (youtube.com доступен даже
        // при заблокированном CDN). Проверено логами: extract-фаза проходит всегда.
        // Для HLS-форматов в метаданных только URL МАНИФЕСТА (он работает) —
        // хост фрагментов добираем GET'ом манифеста изнутри m3u8.
        if host.is_none() && errors_seen > 0 {
            match fetch_info(&dir, &url) {
                Ok(info) => {
                    if let Some(h) = net_errors::cdn_host_from_info(&info) {
                        log::warn!("[YTDLP] {}", net_errors::host_warning(&h));
                        host = Some(h);
                    } else if let Some(manifest_url) = net_errors::hls_manifest_url_from_info(&info)
                    {
                        log::info!(
                            "[YTDLP] В метаданных только HLS-манифест — уточняю хост фрагментов из m3u8"
                        );
                        // reqwest::blocking нельзя дропать в async-контексте —
                        // отдельный поток; hang сети не вешает error-ветку (таймаут 10с).
                        match std::thread::spawn(move || fetch_manifest_host(&manifest_url)).join()
                        {
                            Ok(Ok(Some(h))) => {
                                log::warn!("[YTDLP] {}", net_errors::host_warning(&h));
                                host = Some(h);
                            }
                            Ok(Ok(None)) => {
                                log::info!("[YTDLP] В m3u8 нет абсолютных googlevideo-URL — хост фрагментов не уточнён")
                            }
                            Ok(Err(e)) => log::info!("[YTDLP] Манифест HLS недоступен: {e}"),
                            Err(_) => log::info!("[YTDLP] Поток GET манифеста завершился аварийно"),
                        }
                    }
                }
                Err(e) => log::info!("[YTDLP] CDN-домен из метаданных не получен: {e}"),
            }
        }
        let collected_trim = collected.trim().to_string();
        let mut msg = if errors_seen > 0 {
            // Сетевые ошибки были: наверху — что случилось и что делать,
            // сырой вывод yt-dlp — ниже для деталей.
            let mut m = net_errors::abort_message(host.as_deref());
            if !collected_trim.is_empty() {
                m.push_str("\n\n");
                m.push_str(&collected_trim);
            }
            m
        } else if collected_trim.is_empty() {
            format!("yt-dlp завершился с кодом {}", status.code().unwrap_or(-1))
        } else {
            collected_trim
        };
        if let Some(h) = &host {
            if !msg.contains(h) {
                msg.push_str(&format!("\n{}", net_errors::host_warning(h)));
            }
        }
        // Anti-bot YouTube: подсказка про кукисы — ПЕРВОЙ строкой ошибки,
        // сырой вывод yt-dlp — ниже для деталей.
        if bot_check_hit.load(Ordering::SeqCst) {
            let hint = "YouTube требует подтвердить, что ты не бот (anti-bot). Лечится кукисами: вкладка Ютуб → «Кукисы» → «Забрать кукисы» (нужен залогиненный браузер), затем в диалоге скачивания — режим «Из браузера».\n\n";
            msg.insert_str(0, hint);
        }
        log::error!(
            "[YTDLP] Ошибка загрузки: код выхода {}",
            status.code().unwrap_or(-1)
        );
        notify(YtdlpEvent::Error(msg.clone()));
        return Err(msg);
    }

    if let Some(e) = read_error {
        log::error!("[YTDLP] Поток stdout прерван, но процесс завершился успешно: {e}");
    }

    if skipped_total > 0 {
        log::warn!(
            "[YTDLP] Загрузка успешна, но пропущено фрагментов: {skipped_total} (сеть нестабильна) — возможны артефакты в видео."
        );
    }

    log::info!("[YTDLP] Загрузка завершена успешно");
    notify(YtdlpEvent::Progress(100));
    notify(YtdlpEvent::Status("Готово".into()));
    notify(YtdlpEvent::Finished);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn reset_staging_clears_stale_and_creates_fresh() {
        let dir = std::env::temp_dir().join(format!("ytdlp_tst_reset_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let stale = dir.join("leftover.mp4.part");
        std::fs::write(&stale, b"x").unwrap();
        reset_staging(&dir).unwrap();
        assert!(dir.is_dir());
        assert!(!stale.exists(), "хвост прошлого краха должен быть удалён");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn drop_staging_on_missing_dir_is_noop() {
        let dir = std::env::temp_dir().join("ytdlp_tst_missing_404");
        drop_staging(&dir); // не должно паниковать
        assert!(!dir.exists());
    }

    /// Регрессия на корневую причину падения `[Errno 22] Invalid argument`:
    /// stdout yt-dlp.exe на Windows в cp1251, строгий UTF-8-разбор обрывал
    /// цикл и закрывал pipe. Поток с невалидным UTF-8 обязан быть прочитан
    /// ЦЕЛИКОМ, а не потерян после первой битой строки.
    #[test]
    fn lossy_reader_keeps_stream_with_invalid_utf8() {
        // Синтетические строки: cp1251-байты кириллицы невалидны как UTF-8.
        let mut stream: Vec<u8> = Vec::new();
        stream.extend_from_slice(b"[download] Destination: ");
        stream.extend_from_slice(&[0xCF, 0xF0, 0xE8, 0xE2, 0xE5, 0xF2]); // "Тест"
        stream.extend_from_slice(b".mp4\n");
        stream.extend_from_slice(b"[download] 100% of 10.00MiB at 1.00MiB/s\n");
        stream.extend_from_slice(b"[Merger] Merging formats into \"out.mkv\"\n");

        let mut reader = BufReader::new(std::io::Cursor::new(stream));
        let mut lines: Vec<String> = Vec::new();
        read_stream_lossy(&mut reader, &mut |line| lines.push(line.to_string()));

        assert_eq!(
            lines.len(),
            3,
            "ни одна строка не должна теряться: {lines:?}"
        );
        assert!(lines[0].starts_with("[download] Destination: "));
        assert!(
            PROGRESS_RE.is_match(&lines[1]),
            "строка прогресса: {}",
            lines[1]
        );
        assert!(lines[2].starts_with("[Merger] Merging formats into "));
    }

    /// Регрессия на пустой прогрессбар: старый регекс требовал `at <число>`
    /// сразу после размера, а реальные строки yt-dlp имеют `~ 434.16MiB`
    /// (пробел после `~`), `at  Unknown B/s` и финальную форму без `at`.
    /// Старый регекс не совпал НИ С ОДНОЙ строкой — полоса была всегда пуста.
    #[test]
    fn progress_line_matches_every_real_yt_dlp_shape() {
        let shapes = [
            "[download]   0.2% of ~ 347.66KiB at    682.43B/s ETA Unknown (frag 1/250)",
            "[download]  14.8% of ~ 435.48MiB at    4.33MiB/s ETA 01:17 (frag 36/250)",
            "[download]   0.0% of   21.55MiB at  Unknown B/s ETA Unknown",
            "[download] 100% of ~ 434.16MiB in 01:32",
            "[download] 100.0% of ~   21.55MiB at    2.10MiB/s ETA 00:10",
        ];
        for line in shapes {
            let m = PROGRESS_RE
                .captures(line)
                .unwrap_or_else(|| panic!("не распознана прогресс-строка: {line}"));
            let pct: f64 = m[1].parse().unwrap_or(-1.0);
            assert!(
                (0.0..=100.0).contains(&pct),
                "процент вне диапазона: {pct} ({line})"
            );
        }
    }

    /// Не-прогрессные строки `[download]` обязаны остаться не-прогрессными,
    /// иначе `Destination:`-веха уедет в телеметрию.
    #[test]
    fn destination_line_is_not_progress() {
        let line = "[download] Destination: E:\\Downloads\\sample.f616.mp4";
        assert!(!PROGRESS_RE.is_match(line));
        assert!(DEST_RE.is_match(line));
    }

    #[test]
    fn status_text_has_percent_and_optional_parts() {
        assert_eq!(
            progress_status(
                "[download]  46.3% of   21.55MiB at  Unknown B/s ETA Unknown",
                46.3
            ),
            "Скачивание: 46.3% · 21.55 MiB"
        );
        assert_eq!(
            progress_status(
                "[download]  14.8% of ~ 435.48MiB at    4.33MiB/s ETA 01:17",
                14.8
            ),
            "Скачивание: 14.8% · 435.48 MiB · 4.33 MiB/s"
        );
        assert_eq!(
            progress_status("[download] 100% of ~ 434.16MiB in 01:32", 100.0),
            "Скачивание: 100.0% · 434.16 MiB"
        );
    }

    #[test]
    fn lossy_reader_stops_on_real_io_error() {
        struct Failing;
        impl Read for Failing {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::Other,
                    "сломанный pipe",
                ))
            }
        }
        let mut reader = BufReader::new(Failing);
        let mut count = 0;
        read_stream_lossy(&mut reader, &mut |_| count += 1);
        assert_eq!(count, 0);
    }

    /// Бюджет терпения обязан переживать флап GGC-узла (инцидент 12.11.26:
    /// мёртвые окна 10–20 c, 3 ретрая уложились в окно → аборт закачки).
    /// Тест-инвариант против случайного отката значений.
    #[test]
    fn download_budget_survives_ggc_flap() {
        let timeout: u32 = SOCKET_TIMEOUT_SECS.parse().expect("socket-timeout — число");
        let fragments: u32 = FRAGMENT_RETRIES.parse().expect("fragment-retries — число");
        assert!(
            timeout >= 30,
            "socket-timeout меньше мёртвого окна флапа (10–20 c): {timeout}"
        );
        assert!(
            fragments >= 10,
            "fragment-retries не переживут флап: {fragments}"
        );
    }
}
