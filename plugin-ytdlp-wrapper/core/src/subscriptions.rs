//! Список каналов подписок YouTube через `yt-dlp feed/channels`.
//!
//! Механика: один запуск yt-dlp с `--flat-playlist --dump-single-json`,
//! кукисы и прокси — из конфига хоста (передаются параметрами, ядро про Tauri
//! не знает). Значения кукисов нигде не логируются.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::ytdlp_manager;

const CHANNELS_URL: &str = "https://www.youtube.com/feed/channels";

/// Один канал из ленты подписок.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubscriptionChannel {
    pub id: String,
    pub title: String,
    pub url: String,
    pub thumbnail: Option<String>,
}

fn no_window_command(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
}

fn str_field(v: &serde_json::Value, key: &str) -> String {
    v.get(key)
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_string()
}

/// Достаёт первый URL миниатюры: `thumbnails[].url` (последняя — обычно
/// крупнее) или `thumbnail`.
fn thumbnail_of(entry: &serde_json::Value) -> Option<String> {
    if let Some(list) = entry.get("thumbnails").and_then(|v| v.as_array()) {
        for t in list.iter().rev() {
            if let Some(url) = t.get("url").and_then(|v| v.as_str()) {
                if !url.trim().is_empty() {
                    return Some(url.trim().to_string());
                }
            }
        }
    }
    entry
        .get("thumbnail")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Запрашивает подписки аккаунта.
///
/// - `cookies` — Netscape cookies.txt (без авторизации лента пустая);
/// - `proxy` — http/socks прокси (YouTube без прокси обычно режется reset'ом).
pub fn fetch_channels(
    dir: &Path,
    cookies: Option<&Path>,
    proxy: Option<&str>,
) -> Result<Vec<SubscriptionChannel>, String> {
    let exe = ytdlp_manager::get_exe_path(dir);
    if !exe.exists() {
        return Err(format!(
            "yt-dlp не найден: {}\nУстановите yt-dlp в настройках.",
            exe.display()
        ));
    }

    let mut cmd = Command::new(&exe);
    // yt-dlp после прогона ПЕРЕЗАПИСЫВАЕТ файл из --cookies своим jar'ом и
    // теряет сессионные кукисы (наблюдали пропажу LOGIN_INFO). Мастер-файл
    // должен оставаться нетронутым — отдаём yt-dlp временную копию.
    let mut cookies_tmp: Option<PathBuf> = None;
    if let Some(path) = cookies {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let tmp = std::env::temp_dir().join(format!("lbh-ytdlp-cookies-{stamp}.txt"));
        std::fs::copy(path, &tmp)
            .map_err(|e| format!("Не удалось подготовить cookies.txt для yt-dlp: {e}"))?;
        cookies_tmp = Some(tmp);
    }
    cmd.args([
        "--flat-playlist",
        "--dump-single-json",
        "--no-warnings",
        "--ignore-errors",
        "--playlist-end",
        "5000",
        // Без прокси youtube.com обычно отваливается reset/read timeout'ом:
        // ограничиваем ретраи, чтобы кнопка не висела минутами.
        "--socket-timeout",
        "20",
        "--retries",
        "1",
        "--extractor-retries",
        "1",
        CHANNELS_URL,
    ]);
    if let Some(ref tmp) = cookies_tmp {
        cmd.arg("--cookies").arg(tmp);
    }
    if let Some(proxy) = proxy {
        cmd.arg("--proxy").arg(proxy);
    }
    no_window_command(&mut cmd);
    log::info!(
        "[YTDLP] Подписки: запрос feed/channels (cookies: {}, proxy: {})",
        cookies.is_some(),
        proxy.is_some()
    );

    let output = cmd.output();
    if let Some(tmp) = cookies_tmp.as_ref() {
        let _ = std::fs::remove_file(tmp);
    }
    let output = output.map_err(|e| format!("Ошибка запуска yt-dlp: {e}"))?;

    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        let err = err.trim();
        let mut msg = format!(
            "yt-dlp не смог получить подписки: {}",
            if err.is_empty() {
                format!("код {}", output.status)
            } else {
                err.to_string()
            }
        );
        let lower = err.to_lowercase();
        if lower.contains("failed to resolve url")
            || lower.contains("cookies are no longer valid")
            || lower.contains("sign in")
        {
            msg.push_str(
                "\n\nПохоже, в сохранённых кукисах нет валидного входа в YouTube. \
                 Браузер можно не закрывать: нажми «Забрать кукисы YouTube» в расширении \
                 LocalBookmarksHub Sender. Либо войди в youtube.com, закрой браузер и нажми \
                 «Забрать кукисы». Без авторизации лента подписок недоступна.",
            );
        }
        log::error!("[YTDLP] Подписки: {msg}");
        return Err(msg);
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let value: serde_json::Value = serde_json::from_str(&stdout).map_err(|e| {
        let msg = format!("Ошибка разбора ответа yt-dlp: {e}");
        log::error!("[YTDLP] Подписки: {msg}");
        msg
    })?;
    let entries = value
        .get("entries")
        .and_then(|v| v.as_array())
        .ok_or_else(|| {
            let msg = "yt-dlp не вернул список каналов: проверьте авторизацию \
                   («Забрать кукисы») и прокси."
                .to_string();
            log::error!("[YTDLP] Подписки: {msg}");
            msg
        })?;

    let mut channels = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for entry in entries {
        if entry.is_null() {
            continue;
        }
        let id = str_field(entry, "id");
        let mut url = str_field(entry, "url");
        if url.is_empty() {
            url = str_field(entry, "webpage_url");
        }
        if url.is_empty() && !id.is_empty() {
            url = format!("https://www.youtube.com/channel/{id}");
        }
        let title = {
            let t = str_field(entry, "title");
            if t.is_empty() {
                str_field(entry, "channel")
            } else {
                t
            }
        };
        if url.is_empty() || title.is_empty() {
            continue;
        }
        if !seen.insert(url.clone()) {
            continue;
        }
        channels.push(SubscriptionChannel {
            id,
            title,
            url,
            thumbnail: thumbnail_of(entry),
        });
    }

    if channels.is_empty() {
        let msg = "Список подписок пуст: проверьте, что кукисы актуальны \
                   (кнопка «Забрать кукисы») и прокси работает.";
        log::warn!("[YTDLP] Подписки: {msg}");
        return Err(msg.to_string());
    }
    log::info!("[YTDLP] Подписки: получено {} каналов", channels.len());
    Ok(channels)
}
